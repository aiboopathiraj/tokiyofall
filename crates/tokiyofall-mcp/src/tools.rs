use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokiyofall_core::{
    AuditLogger, AxElement, MouseButton, Point, Rect, SafetyPolicy, Step, TokiyoConfig,
};
use tokiyofall_overlay::OverlayController;
use tokiyofall_platform::{InputGuardHandle, PlatformBackend};
use tokiyofall_vision::{prepare_observation, wait_for_visual_settle};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolOutput {
    pub content: Vec<McpContent>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
}

impl McpToolOutput {
    pub fn text(s: impl Into<String>) -> Self {
        Self {
            content: vec![McpContent::Text { text: s.into() }],
            is_error: false,
        }
    }

    pub fn err(s: impl Into<String>) -> Self {
        Self {
            content: vec![McpContent::Text { text: s.into() }],
            is_error: true,
        }
    }
}

#[async_trait]
pub trait ConfirmCallback: Send + Sync {
    async fn confirm(&self, reason: &str) -> bool;
}

pub struct DenyAllConfirm;

#[async_trait]
impl ConfirmCallback for DenyAllConfirm {
    async fn confirm(&self, _reason: &str) -> bool {
        false
    }
}

pub struct AutoApproveConfirm;

#[async_trait]
impl ConfirmCallback for AutoApproveConfirm {
    async fn confirm(&self, _reason: &str) -> bool {
        true
    }
}

pub struct DesktopToolEngine {
    platform: Arc<dyn PlatformBackend>,
    config: TokiyoConfig,
    safety: SafetyPolicy,
    overlay: Arc<dyn OverlayController>,
    confirm_cb: Arc<dyn ConfirmCallback>,
    audit: Option<Arc<AuditLogger>>,
    cached_elements: Mutex<Vec<AxElement>>,
    last_dhash: Mutex<Option<u64>>,
    aborted: Arc<AtomicBool>,
    input_guard: Mutex<Option<Arc<dyn InputGuardHandle>>>,
}

impl DesktopToolEngine {
    pub fn new(
        platform: Arc<dyn PlatformBackend>,
        config: TokiyoConfig,
        overlay: Arc<dyn OverlayController>,
        confirm_cb: Arc<dyn ConfirmCallback>,
        audit: Option<Arc<AuditLogger>>,
        aborted: Arc<AtomicBool>,
    ) -> Self {
        let safety = SafetyPolicy::new(config.safety.clone());
        Self {
            platform,
            config,
            safety,
            overlay,
            confirm_cb,
            audit,
            cached_elements: Mutex::new(Vec::new()),
            last_dhash: Mutex::new(None),
            aborted,
            input_guard: Mutex::new(None),
        }
    }

    pub fn attach_input_guard(&self, guard: Arc<dyn InputGuardHandle>) {
        *self.input_guard.lock().expect("input guard lock") = Some(guard);
    }

    /// Seed the cached AX element list (e.g., from an initial observation) so
    /// Element ID steps can resolve immediately without a second observe round-trip.
    pub fn seed_cached_elements(&self, elements: Vec<AxElement>) {
        *self.cached_elements.lock().expect("ax cache") = elements;
    }

    pub fn abort_flag(&self) -> Arc<AtomicBool> {
        self.aborted.clone()
    }

    pub fn tool_definitions() -> Value {
        json!([
            {
                "name": "desktop_observe",
                "description": "Capture current desktop state: redacted screenshot (WebP/JPEG), Accessibility Tree element IDs, and active window metadata. Set include_image=false for fast AX-only delta turns.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "include_image": { "type": "boolean", "default": true },
                        "include_ax": { "type": "boolean", "default": true },
                        "som_marks": { "type": "boolean", "default": true },
                        "roi": {
                            "type": "object",
                            "properties": {
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "width": { "type": "number" },
                                "height": { "type": "number" }
                            }
                        }
                    }
                }
            },
            {
                "name": "desktop_run_steps",
                "description": "Execute a deterministic batch of 1-6 UI actions (click, type, hotkey, scroll, wait_settle, sleep) atomically with inline window-change and human-takeover safety guards. Prefer this to reduce LLM round-trips.",
                "inputSchema": {
                    "type": "object",
                    "required": ["steps"],
                    "properties": {
                        "steps": { "type": "array", "items": { "type": "object" } },
                        "stop_on_window_change": { "type": "boolean", "default": true }
                    }
                }
            },
            {
                "name": "desktop_click",
                "description": "Click an AX element_id or logical (x, y) point on screen.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "element_id": { "type": "integer" },
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                        "count": { "type": "integer", "default": 1 }
                    }
                }
            },
            {
                "name": "desktop_type",
                "description": "Optionally focus an element and type text, optionally pressing Return.",
                "inputSchema": {
                    "type": "object",
                    "required": ["text"],
                    "properties": {
                        "text": { "type": "string" },
                        "element_id": { "type": "integer" },
                        "submit": { "type": "boolean", "default": false }
                    }
                }
            },
            {
                "name": "desktop_hotkey",
                "description": "Press a keyboard shortcut chord, e.g. [\"cmd\", \"l\"] or [\"cmd\", \"space\"].",
                "inputSchema": {
                    "type": "object",
                    "required": ["keys"],
                    "properties": {
                        "keys": { "type": "array", "items": { "type": "string" } }
                    }
                }
            },
            {
                "name": "desktop_scroll",
                "description": "Scroll at a screen coordinate.",
                "inputSchema": {
                    "type": "object",
                    "required": ["x", "y", "dy"],
                    "properties": {
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "dx": { "type": "number", "default": 0 },
                        "dy": { "type": "number" }
                    }
                }
            },
            {
                "name": "desktop_wait",
                "description": "Wait locally using frame diff settle detection without burning LLM tokens.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "ms": { "type": "integer" },
                        "wait_for_change": { "type": "boolean", "default": true },
                        "timeout_ms": { "type": "integer", "default": 1400 }
                    }
                }
            },
            {
                "name": "desktop_open_app",
                "description": "Fast-launch or focus a macOS application by name (e.g. 'Safari', 'Notes') without Spotlight pixel clicking.",
                "inputSchema": {
                    "type": "object",
                    "required": ["app_name"],
                    "properties": {
                        "app_name": { "type": "string" }
                    }
                }
            },
            {
                "name": "desktop_overlay",
                "description": "Draw a temporary visual highlight box and caption on the user overlay HUD.",
                "inputSchema": {
                    "type": "object",
                    "required": ["rect", "label"],
                    "properties": {
                        "rect": {
                            "type": "object",
                            "required": ["x", "y", "width", "height"],
                            "properties": {
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "width": { "type": "number" },
                                "height": { "type": "number" }
                            }
                        },
                        "label": { "type": "string" },
                        "duration_ms": { "type": "integer", "default": 1200 }
                    }
                }
            },
            {
                "name": "desktop_confirm",
                "description": "Request explicit human confirmation before a sensitive or destructive step.",
                "inputSchema": {
                    "type": "object",
                    "required": ["action_summary"],
                    "properties": {
                        "action_summary": { "type": "string" },
                        "risk_level": { "type": "string", "enum": ["medium", "high"], "default": "high" }
                    }
                }
            }
        ])
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> McpToolOutput {
        match self.dispatch_inner(name, args).await {
            Ok(out) => out,
            Err(e) => McpToolOutput::err(format!("Tool '{}' failed: {}", name, e)),
        }
    }

    async fn dispatch_inner(&self, name: &str, args: Value) -> Result<McpToolOutput> {
        if self.aborted.load(Ordering::Relaxed) && name != "desktop_observe" {
            return Ok(McpToolOutput::err(
                "Execution paused/aborted by user physical takeover or emergency stop",
            ));
        }

        match name {
            "desktop_observe" => self.handle_observe(args).await,
            "desktop_run_steps" => self.handle_run_steps(args).await,
            "desktop_click" => {
                let step = Step::Click {
                    element_id: args.get("element_id").and_then(|v| v.as_u64()).map(|n| n as u32),
                    x: args.get("x").and_then(|v| v.as_f64()).map(|f| f as f32),
                    y: args.get("y").and_then(|v| v.as_f64()).map(|f| f as f32),
                    button: args
                        .get("button")
                        .and_then(|v| serde_json::from_value::<MouseButton>(v.clone()).ok())
                        .unwrap_or_default(),
                    count: args.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u8,
                };
                self.execute_batch(vec![step], false).await
            }
            "desktop_type" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing 'text'"))?
                    .to_string();
                let step = Step::Type {
                    text,
                    element_id: args.get("element_id").and_then(|v| v.as_u64()).map(|n| n as u32),
                    submit: args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false),
                };
                self.execute_batch(vec![step], false).await
            }
            "desktop_hotkey" => {
                let keys: Vec<String> = serde_json::from_value(
                    args.get("keys")
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("missing 'keys'"))?,
                )?;
                self.execute_batch(vec![Step::Hotkey { keys }], false).await
            }
            "desktop_scroll" => {
                let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(400.0) as f32;
                let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(400.0) as f32;
                let dx = args.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                let dy = args.get("dy").and_then(|v| v.as_f64()).unwrap_or(-200.0) as f32;
                self.execute_batch(vec![Step::Scroll { x, y, dx, dy }], false)
                    .await
            }
            "desktop_wait" => {
                if let Some(ms) = args.get("ms").and_then(|v| v.as_u64()) {
                    tokio::time::sleep(Duration::from_millis(ms.min(10_000))).await;
                    return Ok(McpToolOutput::text(
                        json!({ "waited_ms": ms, "mode": "sleep" }).to_string(),
                    ));
                }
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(self.config.vision.settle_timeout_ms);
                let baseline = *self.last_dhash.lock().expect("dhash lock");
                let settle = wait_for_visual_settle(
                    self.platform.as_ref(),
                    baseline,
                    self.config.vision.settle_poll_ms,
                    timeout_ms,
                    self.config.vision.diff_threshold,
                )
                .await;
                *self.last_dhash.lock().expect("dhash lock") = Some(settle.final_dhash);
                Ok(McpToolOutput::text(
                    json!({
                        "settled": settle.settled,
                        "changed": settle.changed_from_baseline,
                        "elapsed_ms": settle.elapsed_ms,
                    })
                    .to_string(),
                ))
            }
            "desktop_open_app" => {
                let app_name = args
                    .get("app_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing 'app_name'"))?;
                self.platform.open_app(app_name)?;
                tokio::time::sleep(Duration::from_millis(220)).await;
                let win = self.platform.active_window()?;
                Ok(McpToolOutput::text(
                    json!({ "opened": app_name, "active_window": win }).to_string(),
                ))
            }
            "desktop_overlay" => {
                let rect: Rect = serde_json::from_value(
                    args.get("rect")
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("missing 'rect'"))?,
                )?;
                let label = args
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Target");
                let dur = args
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1200);
                self.overlay.show_highlight(rect, label, dur);
                Ok(McpToolOutput::text(
                    json!({ "highlighted": label, "rect": rect }).to_string(),
                ))
            }
            "desktop_confirm" => {
                let summary = args
                    .get("action_summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Sensitive desktop action");
                let approved = self.confirm_cb.confirm(summary).await;
                Ok(McpToolOutput::text(
                    json!({ "approved": approved, "summary": summary }).to_string(),
                ))
            }
            _ => bail!("Unknown MCP tool '{}'", name),
        }
    }

    async fn handle_observe(&self, args: Value) -> Result<McpToolOutput> {
        let include_image = args
            .get("include_image")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let include_ax = args
            .get("include_ax")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let som_marks = args
            .get("som_marks")
            .and_then(|v| v.as_bool())
            .unwrap_or(self.config.vision.som_enabled);
        let roi: Option<Rect> = args
            .get("roi")
            .and_then(|v| serde_json::from_value(v.clone()).ok());

        let frame = self.platform.capture_screen()?;
        let elements = if include_ax {
            self.platform.extract_ax_tree(60)?
        } else {
            Vec::new()
        };

        *self.cached_elements.lock().expect("ax cache") = elements.clone();

        let obs = prepare_observation(
            &frame,
            &elements,
            &self.config.vision,
            &self.safety,
            include_image,
            som_marks,
            roi,
        )?;
        *self.last_dhash.lock().expect("dhash lock") = Some(obs.dhash);

        let meta_text = format!(
            "App: {} ({}) | Window: {:?} | Logical: {}x{} (scale {:.1}x) | Redacted: {}\nElements:\n{}",
            obs.window.app_name,
            obs.window.bundle_id,
            obs.window.title,
            obs.display.logical_width,
            obs.display.logical_height,
            obs.display.backing_scale,
            obs.redacted_regions,
            obs.ax_legend
        );

        let mut content = vec![McpContent::Text { text: meta_text }];
        if let (Some(data), Some(mime_type)) = (obs.image_base64, obs.mime_type) {
            content.push(McpContent::Image { data, mime_type });
        }
        if let Some(roi_b64) = obs.roi_base64 {
            content.push(McpContent::Image {
                data: roi_b64,
                mime_type: format!("image/{}", self.config.vision.image_format),
            });
        }

        Ok(McpToolOutput {
            content,
            is_error: false,
        })
    }

    async fn handle_run_steps(&self, args: Value) -> Result<McpToolOutput> {
        let steps: Vec<Step> = serde_json::from_value(
            args.get("steps")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing 'steps'"))?,
        )?;
        let stop_on_window_change = args
            .get("stop_on_window_change")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        self.execute_batch(steps, stop_on_window_change).await
    }

    pub async fn execute_batch(
        &self,
        steps: Vec<Step>,
        stop_on_window_change: bool,
    ) -> Result<McpToolOutput> {
        let _arm = ArmGuard::enter(&self.input_guard);

        // If caller referenced an element_id directly (e.g. from the initial prompt's
        // AX legend) without a prior `desktop_observe` in this MCP process, populate
        // `cached_elements` lazily so element_id steps never fail on an empty cache.
        let needs_ax_cache = steps.iter().any(|s| {
            matches!(
                s,
                Step::Click {
                    element_id: Some(_),
                    ..
                } | Step::Type {
                    element_id: Some(_),
                    ..
                }
            )
        });
        if needs_ax_cache && self.cached_elements.lock().expect("ax cache").is_empty() {
            if let Ok(els) = self.platform.extract_ax_tree(80) {
                *self.cached_elements.lock().expect("ax cache") = els;
            }
        }

        let initial_win = self.platform.active_window()?;
        let baseline_hash = *self.last_dhash.lock().expect("dhash lock");
        let speed = self.config.safety.cursor_speed;
        let mut completed = 0usize;
        let mut stop_reason: Option<String> = None;

        for step in &steps {
            if self.aborted.load(Ordering::Relaxed) {
                stop_reason = Some("aborted_by_user".into());
                break;
            }

            let cur_win = self.platform.active_window()?;
            if stop_on_window_change
                && completed > 0
                && (cur_win.bundle_id != initial_win.bundle_id || cur_win.pid != initial_win.pid)
            {
                stop_reason = Some(format!(
                    "window_changed_to:{}",
                    cur_win.app_name
                ));
                break;
            }

            let target_el = self.resolve_element_for_step(step);
            let assessment = self
                .safety
                .assess_step(step, target_el.as_ref(), &cur_win);
            if assessment.requires_confirmation {
                let reason = assessment
                    .reason
                    .unwrap_or_else(|| "High-risk desktop step".into());
                if !self.confirm_cb.confirm(&reason).await {
                    if let Some(audit) = &self.audit {
                        let _ = audit.log(None, None, "step_denied", json!({ "reason": reason }));
                    }
                    stop_reason = Some(format!("confirmation_denied:{}", reason));
                    break;
                }
            }

            self.run_single_step(step, target_el.as_ref(), speed).await?;
            if let Some(audit) = &self.audit {
                let _ = audit.log(None, None, "step_executed", serde_json::to_value(step)?);
            }
            completed += 1;
        }

        let settle = wait_for_visual_settle(
            self.platform.as_ref(),
            baseline_hash,
            self.config.vision.settle_poll_ms,
            self.config.vision.settle_timeout_ms,
            self.config.vision.diff_threshold,
        )
        .await;
        *self.last_dhash.lock().expect("dhash lock") = Some(settle.final_dhash);
        let final_win = self.platform.active_window().unwrap_or(initial_win);

        Ok(McpToolOutput::text(
            json!({
                "completed_steps": completed,
                "total_steps": steps.len(),
                "stop_reason": stop_reason,
                "settled": settle.settled,
                "visual_changed": settle.changed_from_baseline,
                "settle_ms": settle.elapsed_ms,
                "active_window": final_win,
            })
            .to_string(),
        ))
    }

    fn resolve_element_for_step(&self, step: &Step) -> Option<AxElement> {
        let eid = match step {
            Step::Click { element_id, .. } | Step::Type { element_id, .. } => *element_id,
            _ => None,
        }?;
        self.cached_elements
            .lock()
            .expect("ax cache")
            .iter()
            .find(|e| e.id == eid)
            .cloned()
    }

    fn resolve_point(
        &self,
        element: Option<&AxElement>,
        x: Option<f32>,
        y: Option<f32>,
    ) -> Result<Point> {
        if let Some(el) = element {
            return Ok(el.bounds.center());
        }
        match (x, y) {
            (Some(px), Some(py)) => Ok(Point::new(px, py)),
            _ => bail!("Step requires either a valid cached 'element_id' or explicit (x, y)"),
        }
    }

    async fn run_single_step(
        &self,
        step: &Step,
        target_el: Option<&AxElement>,
        speed: tokiyofall_core::CursorSpeed,
    ) -> Result<()> {
        match step {
            Step::Click {
                x, y, button, count, ..
            } => {
                let pt = self.resolve_point(target_el, *x, *y)?;
                let label = target_el
                    .map(|e| e.label.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("click");
                if let Some(el) = target_el {
                    self.overlay.show_highlight(el.bounds, label, 500);
                }
                self.overlay.show_click_ripple(pt, label);
                self.platform.click(pt, *button, *count, speed).await?;
            }
            Step::Type { text, submit, .. } => {
                if let Some(el) = target_el {
                    let pt = el.bounds.center();
                    self.overlay.show_highlight(el.bounds, "type", 450);
                    self.platform.click(pt, MouseButton::Left, 1, speed).await?;
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
                self.platform.type_text(text).await?;
                if *submit {
                    self.platform.press_hotkey(&["return".into()]).await?;
                }
            }
            Step::Hotkey { keys } => {
                self.platform.press_hotkey(keys).await?;
            }
            Step::Scroll { x, y, dx, dy } => {
                self.platform.scroll(Point::new(*x, *y), *dx, *dy).await?;
            }
            Step::WaitSettle { timeout_ms } => {
                let baseline = *self.last_dhash.lock().expect("dhash lock");
                let _ = wait_for_visual_settle(
                    self.platform.as_ref(),
                    baseline,
                    self.config.vision.settle_poll_ms,
                    *timeout_ms,
                    self.config.vision.diff_threshold,
                )
                .await;
            }
            Step::Sleep { ms } => {
                tokio::time::sleep(Duration::from_millis((*ms).min(10_000))).await;
            }
        }
        Ok(())
    }
}

struct ArmGuard {
    guard: Option<Arc<dyn InputGuardHandle>>,
}

impl ArmGuard {
    fn enter(slot: &Mutex<Option<Arc<dyn InputGuardHandle>>>) -> Self {
        let guard = slot.lock().expect("input guard lock").clone();
        if let Some(g) = &guard {
            g.set_armed(true);
        }
        Self { guard }
    }
}

impl Drop for ArmGuard {
    fn drop(&mut self) {
        if let Some(g) = &self.guard {
            g.set_armed(false);
        }
    }
}
