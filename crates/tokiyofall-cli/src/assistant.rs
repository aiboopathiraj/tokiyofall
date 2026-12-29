use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokiyofall_core::{
    AuditLogger, ContextWindow, Point, ProviderKind, RecipeStore, Rect, RunState, SafetyPolicy,
    Step, TokiyoConfig,
};
use tokiyofall_mcp::{ConfirmCallback, DesktopToolEngine};
use tokiyofall_overlay::{HudStatus, OverlayController};
use tokiyofall_platform::{InputGuardHandle, PlatformBackend};
use tokiyofall_providers::{
    call_compat_chat, discover_compat_endpoints, is_auth_or_unavailable_error,
    is_model_unavailable_error, is_quota_or_rate_limit_error, probe_agy, probe_opencode,
    transcribe_wav_file, AcpClient, AcpEvent, AcpMcpServerSpec, AcpPromptBlock, AgyProbe,
    CompatEndpoint, OpenCodeProbe, ProviderRouter, OPENCODE_DEFAULT_MODEL,
};
use tokiyofall_vision::{prepare_observation, PreparedObservation};

use crate::tier0::{execute_instant_intent, parse_instant_intent, try_live_ax_reflex};

#[derive(Clone, Copy)]
pub enum ProviderChoice {
    Auto,
    Agy,
    OpenCode,
}

impl ProviderChoice {
    pub fn from_str(s: &str) -> Self {
        match s {
            "agy" => Self::Agy,
            "opencode" => Self::OpenCode,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantOut {
    Status {
        screen_recording: bool,
        accessibility: bool,
        display_width: u32,
        display_height: u32,
        agy: Value,
        opencode: Value,
        compat: Vec<String>,
    },
    State {
        state: String,
        provider: String,
        model: String,
        caption: String,
    },
    Delta {
        text: String,
    },
    Tool {
        title: String,
        status: String,
    },
    OverlayHighlight {
        rect: Rect,
        label: String,
        duration_ms: u64,
    },
    OverlayClick {
        x: f32,
        y: f32,
        label: String,
    },
    ConfirmRequest {
        id: String,
        reason: String,
    },
    Done {
        summary: String,
        provider: String,
        model: String,
    },
    Transcribed {
        id: String,
        text: String,
        source: String,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AssistantIn {
    Doctor,
    Transcribe {
        id: String,
        wav_path: String,
        #[serde(default)]
        fallback_text: String,
        #[serde(default)]
        prompt_hint: String,
    },
    Prompt {
        text: String,
        #[serde(default = "default_auto")]
        provider: String,
        #[serde(default)]
        auto_approve: bool,
        /// Conversation/thread id. Each distinct id gets its own warm ACP session so
        /// follow-ups stay smart (full context) and different threads never pollute or
        /// re-pay for each other's tokens.
        #[serde(default)]
        session_id: Option<String>,
    },
    /// Shut down the warm ACP process belonging to a closed conversation thread.
    EndSession {
        session_id: String,
    },
    Cancel,
    ConfirmReply {
        id: String,
        approved: bool,
    },
    Quit,
}

fn default_auto() -> String {
    "auto".to_string()
}

pub fn normalize_session_key(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.chars().take(96).collect()
    }
}

pub trait GoalSink: Send + Sync {
    fn on_state(&self, state: &str, provider: &str, model: &str, caption: &str);
    fn on_delta(&self, text: &str);
    fn on_tool(&self, title: &str, status: &str);
}

pub struct StdoutSink;

impl GoalSink for StdoutSink {
    fn on_state(&self, state: &str, provider: &str, model: &str, caption: &str) {
        eprintln!("[{}] ({}:{}) {}", state, provider, model, caption);
    }

    fn on_delta(&self, text: &str) {
        print!("{}", text);
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }

    fn on_tool(&self, title: &str, status: &str) {
        eprintln!("\n[Tool] {} ({})", title, status);
    }
}

struct JsonLineSink {
    tx: mpsc::UnboundedSender<AssistantOut>,
}

impl GoalSink for JsonLineSink {
    fn on_state(&self, state: &str, provider: &str, model: &str, caption: &str) {
        let _ = self.tx.send(AssistantOut::State {
            state: state.into(),
            provider: provider.into(),
            model: model.into(),
            caption: caption.into(),
        });
    }

    fn on_delta(&self, text: &str) {
        let _ = self.tx.send(AssistantOut::Delta { text: text.into() });
    }

    fn on_tool(&self, title: &str, status: &str) {
        let _ = self.tx.send(AssistantOut::Tool {
            title: title.into(),
            status: status.into(),
        });
    }
}

pub struct SocketOverlay {
    sock_path: PathBuf,
}

impl SocketOverlay {
    pub fn new(sock_path: PathBuf) -> Arc<Self> {
        Arc::new(Self { sock_path })
    }

    fn send_fire_and_forget(&self, payload: Value) {
        let path = self.sock_path.clone();
        tokio::spawn(async move {
            if let Ok(mut stream) = UnixStream::connect(&path).await {
                if let Ok(line) = serde_json::to_string(&payload) {
                    let _ = stream.write_all(line.as_bytes()).await;
                    let _ = stream.write_all(b"\n").await;
                }
            }
        });
    }
}

impl OverlayController for SocketOverlay {
    fn show_highlight(&self, rect: Rect, label: &str, duration_ms: u64) {
        self.send_fire_and_forget(json!({
            "type": "overlay_highlight",
            "rect": rect,
            "label": label,
            "duration_ms": duration_ms
        }));
    }

    fn show_click_ripple(&self, at: Point, label: &str) {
        self.send_fire_and_forget(json!({
            "type": "overlay_click",
            "x": at.x,
            "y": at.y,
            "label": label
        }));
    }

    fn update_status(&self, status: HudStatus) {
        self.send_fire_and_forget(json!({
            "type": "state",
            "state": format!("{:?}", status.state).to_ascii_lowercase(),
            "provider": status.provider,
            "model": status.model,
            "caption": status.caption
        }));
    }

    fn clear(&self) {}
}

pub struct SocketConfirm {
    sock_path: PathBuf,
    auto_approve: bool,
}

impl SocketConfirm {
    pub fn new(sock_path: PathBuf, auto_approve: bool) -> Self {
        Self {
            sock_path,
            auto_approve,
        }
    }
}

#[async_trait]
impl ConfirmCallback for SocketConfirm {
    async fn confirm(&self, reason: &str) -> bool {
        if self.auto_approve {
            return true;
        }
        let Ok(mut stream) = UnixStream::connect(&self.sock_path).await else {
            return false;
        };
        let id = uuid::Uuid::new_v4().to_string();
        let req = json!({
            "type": "confirm_request",
            "id": id,
            "reason": reason
        });
        let Ok(raw) = serde_json::to_string(&req) else {
            return false;
        };
        if stream.write_all(raw.as_bytes()).await.is_err()
            || stream.write_all(b"\n").await.is_err()
        {
            return false;
        }
        let mut reader = BufReader::new(stream).lines();
        match tokio::time::timeout(Duration::from_secs(60), reader.next_line()).await {
            Ok(Ok(Some(line))) => serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| v.get("approved").and_then(|b| b.as_bool()))
                .unwrap_or(false),
            _ => false,
        }
    }
}

struct PendingConfirms {
    map: StdMutex<HashMap<String, oneshot::Sender<bool>>>,
}

impl PendingConfirms {
    fn new() -> Self {
        Self {
            map: StdMutex::new(HashMap::new()),
        }
    }

    fn insert(&self, id: String, tx: oneshot::Sender<bool>) {
        self.map.lock().expect("confirm lock").insert(id, tx);
    }

    fn resolve(&self, id: &str, approved: bool) {
        if let Some(tx) = self.map.lock().expect("confirm lock").remove(id) {
            let _ = tx.send(approved);
        }
    }
}

#[derive(Clone)]
struct CachedProbes {
    agy: AgyProbe,
    opencode: OpenCodeProbe,
    checked_at: Instant,
}

/// The single in-flight turn on an ACP engine. The event pump routes
/// `session/update` chunks by `sessionId` so independent conversations sharing
/// one warm process never leak text into each other.
struct ActiveTurn {
    acp_session_id: String,
    sink: Arc<dyn GoalSink>,
    text: String,
    input_guard: Option<Arc<dyn InputGuardHandle>>,
}

/// Clean scratch directory for ACP servers (`opencode acp`, `agy acp`) so coding
/// agents never index or scan `$HOME` when running desktop voice tasks.
fn acp_workspace_dir() -> String {
    let dir = std::env::temp_dir().join("tokiyofall-acp-workspace");
    let _ = std::fs::create_dir_all(&dir);
    dir.to_string_lossy().into_owned()
}

/// One warm ACP child process shared by many logical conversation sessions.
/// Spawning a process is the expensive cold start; `session/new` on an already
/// warm process is cheap, so conversations get isolated contexts without paying
/// for a new process or re-sending unrelated history.
struct AcpEngine {
    id: String,
    provider: ProviderKind,
    client: Arc<AcpClient>,
    supports_image: bool,
    discovered_models: Arc<StdMutex<(Option<String>, Vec<String>)>>,
    active_turn: Arc<StdMutex<Option<ActiveTurn>>>,
    /// Serializes `session/prompt` turns on the shared process.
    turn_lock: Mutex<()>,
}

#[derive(Clone)]
struct ConversationSession {
    engine_id: String,
    acp_session_id: String,
    turns_used: usize,
    model: String,
    effort: String,
}

/// Shared warm runtime used by `assistant-stdio` to eliminate CLI cold-start
/// and per-turn probe latency, while keeping everything in one continuous session.
pub struct WarmRuntime {
    probes: Mutex<Option<CachedProbes>>,
    engines: Mutex<HashMap<ProviderKind, Arc<AcpEngine>>>,
    sessions: Mutex<HashMap<String, ConversationSession>>,
    model_cooldowns: Mutex<HashMap<String, Instant>>,
    compat_history: Mutex<HashMap<String, Vec<(String, String)>>>,
    prewarming: AtomicBool,
    prewarm_done: Notify,
}

impl WarmRuntime {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            probes: Mutex::new(None),
            engines: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            model_cooldowns: Mutex::new(HashMap::new()),
            compat_history: Mutex::new(HashMap::new()),
            prewarming: AtomicBool::new(false),
            prewarm_done: Notify::new(),
        })
    }

    async fn invalidate_probes(&self) {
        *self.probes.lock().await = None;
    }

    async fn record_model_cooldown(&self, model: &str, cooldown_secs: u64) {
        let mut map = self.model_cooldowns.lock().await;
        map.insert(
            model.to_string(),
            Instant::now() + Duration::from_secs(cooldown_secs.max(5)),
        );
    }

    async fn apply_cached_cooldowns(&self, router: &mut ProviderRouter) {
        let now = Instant::now();
        let mut map = self.model_cooldowns.lock().await;
        map.retain(|_, until| *until > now);
        for model in map.keys() {
            router.mark_rate_limited(model);
        }
    }

    async fn append_compat_turn(&self, conversation_key: &str, user: &str, assistant: &str) {
        let mut map = self.compat_history.lock().await;
        let entry = map.entry(conversation_key.to_string()).or_default();
        entry.push((user.to_string(), assistant.to_string()));
        if entry.len() > 8 {
            let excess = entry.len() - 8;
            entry.drain(0..excess);
        }
    }

    async fn format_compat_history(&self, conversation_key: &str) -> String {
        let map = self.compat_history.lock().await;
        let Some(turns) = map.get(conversation_key) else {
            return String::new();
        };
        if turns.is_empty() {
            return String::new();
        }
        let mut out = String::from("Conversation so far in this session:\n");
        for (u, a) in turns {
            out.push_str(&format!("User: {}\nAssistant: {}\n", u, a));
        }
        out
    }

    pub fn spawn_background_prewarm(
        self: &Arc<Self>,
        provider: ProviderKind,
        cfg: TokiyoConfig,
        sock_path: Option<PathBuf>,
    ) {
        if self
            .prewarming
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let rt = self.clone();
        tokio::spawn(async move {
            match spawn_engine(provider, &cfg).await {
                Ok(engine) => {
                    let eng = {
                        let mut engines = rt.engines.lock().await;
                        engines.entry(provider).or_insert(engine).clone()
                    };
                    // Also pre-create the single `"main"` ACP session in the background
                    // so the first voice command pays zero `session/new` / MCP boot latency.
                    let _turn_guard = eng.turn_lock.lock().await;
                    let warm_model = if provider == ProviderKind::OpenCode {
                        OPENCODE_DEFAULT_MODEL
                    } else {
                        cfg.providers.agy.default_model.as_str()
                    };
                    if let Err(e) = rt
                        .ensure_conversation_session(
                            &eng,
                            "main",
                            warm_model,
                            "low",
                            false,
                            sock_path.as_ref(),
                            cfg.vision.session_rollover_turns,
                        )
                        .await
                    {
                        tracing::debug!("background session prewarm skipped: {}", e);
                    }
                }
                Err(e) => {
                    tracing::warn!("background ACP prewarm failed for {:?}: {}", provider, e);
                }
            }
            rt.prewarming.store(false, Ordering::SeqCst);
            rt.prewarm_done.notify_waiters();
        });
    }

    async fn get_probes(&self, cfg: &TokiyoConfig, force_refresh: bool) -> (AgyProbe, OpenCodeProbe) {
        if !force_refresh {
            if let Some(cached) = self.probes.lock().await.as_ref() {
                if cached.checked_at.elapsed() < Duration::from_secs(90) {
                    return (cached.agy.clone(), cached.opencode.clone());
                }
            }
        }
        let (agy, opencode) = tokio::join!(
            probe_agy(&cfg.providers.agy.binary),
            probe_opencode(&cfg.providers.opencode.binary, &cfg.providers.opencode.serve_url)
        );
        *self.probes.lock().await = Some(CachedProbes {
            agy: agy.clone(),
            opencode: opencode.clone(),
            checked_at: Instant::now(),
        });
        (agy, opencode)
    }

    async fn acquire_engine(
        &self,
        provider: ProviderKind,
        cfg: &TokiyoConfig,
    ) -> Result<Arc<AcpEngine>> {
        if let Some(engine) = self.engines.lock().await.get(&provider) {
            return Ok(engine.clone());
        }
        if self.prewarming.load(Ordering::SeqCst) {
            // Register the waiter before re-checking so a completing prewarm cannot be missed.
            let notified = self.prewarm_done.notified();
            if self.prewarming.load(Ordering::SeqCst) {
                let _ = tokio::time::timeout(Duration::from_secs(6), notified).await;
            }
        }
        let mut engines = self.engines.lock().await;
        if let Some(engine) = engines.get(&provider) {
            return Ok(engine.clone());
        }
        let engine = spawn_engine(provider, cfg).await?;
        engines.insert(provider, engine.clone());
        Ok(engine)
    }

    async fn evict_engine(&self, provider: ProviderKind, engine_id: &str) {
        let removed = {
            let mut engines = self.engines.lock().await;
            if engines
                .get(&provider)
                .map(|e| e.id == engine_id)
                .unwrap_or(false)
            {
                engines.remove(&provider)
            } else {
                None
            }
        };
        {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, s| s.engine_id != engine_id);
        }
        if let Some(engine) = removed {
            engine.client.shutdown().await;
        }
    }

    async fn ensure_conversation_session(
        &self,
        engine: &AcpEngine,
        conversation_key: &str,
        model: &str,
        effort: &str,
        auto_approve: bool,
        ui_sock: Option<&PathBuf>,
        _rollover_turns: usize,
    ) -> Result<String> {
        let existing = {
            let sessions = self.sessions.lock().await;
            sessions.get(conversation_key).and_then(|s| {
                if s.engine_id == engine.id {
                    Some((
                        s.acp_session_id.clone(),
                        s.model.clone(),
                        s.effort.clone(),
                    ))
                } else {
                    None
                }
            })
        };

        if let Some((sid, prev_model, prev_effort)) = existing {
            if engine.provider == ProviderKind::OpenCode {
                if prev_model != model {
                    if model == OPENCODE_DEFAULT_MODEL {
                        let native_default = {
                            engine
                                .discovered_models
                                .lock()
                                .expect("discovered models lock")
                                .0
                                .clone()
                        };
                        if let Some(def) = native_default {
                            let _ = engine
                                .client
                                .set_config_option_for(&sid, "model", &def)
                                .await;
                        }
                        let mut sessions = self.sessions.lock().await;
                        if let Some(s) = sessions.get_mut(conversation_key) {
                            s.model = model.to_string();
                        }
                    } else {
                        match engine
                            .client
                            .set_config_option_for(&sid, "model", model)
                            .await
                        {
                            Ok(_) => {
                                let mut sessions = self.sessions.lock().await;
                                if let Some(s) = sessions.get_mut(conversation_key) {
                                    s.model = model.to_string();
                                }
                            }
                            Err(e) => {
                                let emsg = e.to_string();
                                if !emsg.contains("-32601")
                                    && !emsg.to_ascii_lowercase().contains("method not found")
                                {
                                    return Err(e);
                                }
                                tracing::warn!("failed to set ACP model '{}': {}", model, emsg);
                            }
                        }
                    }
                }
                if prev_effort != effort {
                    if let Err(e) = engine
                        .client
                        .set_config_option_for(&sid, "effort", effort)
                        .await
                    {
                        tracing::warn!("failed to set ACP effort '{}': {}", effort, e);
                    } else {
                        let mut sessions = self.sessions.lock().await;
                        if let Some(s) = sessions.get_mut(conversation_key) {
                            s.effort = effort.to_string();
                        }
                    }
                }
            }
            return Ok(sid);
        }

        // New conversation or rolled-over session: create a fresh logical ACP
        // session on the already-warm process (no process cold start).
        let cwd = acp_workspace_dir();
        let self_exe = std::env::current_exe()?.to_string_lossy().into_owned();
        let mut mcp_env = Vec::new();
        if auto_approve {
            mcp_env.push(tokiyofall_providers::acp::AcpEnvVar {
                name: "TOKIYOFALL_AUTO_APPROVE".into(),
                value: "1".into(),
            });
        }
        if let Some(sock) = ui_sock {
            mcp_env.push(tokiyofall_providers::acp::AcpEnvVar {
                name: "TOKIYOFALL_UI_SOCK".into(),
                value: sock.to_string_lossy().into_owned(),
            });
        }
        let mcp = vec![AcpMcpServerSpec {
            name: "tokiyofall".into(),
            command: self_exe,
            args: vec!["mcp-stdio".into()],
            env: mcp_env,
        }];
        let info = engine.client.create_session_with_info(&cwd, mcp).await?;
        let sid = info.session_id.clone();
        if info.current_model.is_some() || !info.available_models.is_empty() {
            let mut guard = engine
                .discovered_models
                .lock()
                .expect("discovered models lock");
            *guard = (info.current_model.clone(), info.available_models.clone());
        }

        if engine.provider == ProviderKind::OpenCode {
            if model != OPENCODE_DEFAULT_MODEL {
                if let Err(e) = engine
                    .client
                    .set_config_option_for(&sid, "model", model)
                    .await
                {
                    let emsg = e.to_string();
                    tracing::warn!("failed to set ACP model '{}': {}", model, emsg);
                    if !emsg.contains("-32601")
                        && !emsg.to_ascii_lowercase().contains("method not found")
                    {
                        // Store the initialized session with OpenCode's native default first,
                        // then surface the model error so the router can pick OPENCODE_DEFAULT_MODEL
                        // or another verified model without recreating the session!
                        let fallback_label = info
                            .current_model
                            .clone()
                            .unwrap_or_else(|| OPENCODE_DEFAULT_MODEL.to_string());
                        let mut sessions = self.sessions.lock().await;
                        sessions.insert(
                            conversation_key.to_string(),
                            ConversationSession {
                                engine_id: engine.id.clone(),
                                acp_session_id: sid,
                                turns_used: 0,
                                model: fallback_label,
                                effort: effort.to_string(),
                            },
                        );
                        return Err(e);
                    }
                }
            }
            if let Err(e) = engine
                .client
                .set_config_option_for(&sid, "effort", effort)
                .await
            {
                tracing::debug!("failed to set ACP effort '{}': {}", effort, e);
            }
        }

        let mut sessions = self.sessions.lock().await;
        sessions.insert(
            conversation_key.to_string(),
            ConversationSession {
                engine_id: engine.id.clone(),
                acp_session_id: sid.clone(),
                turns_used: 0,
                model: model.to_string(),
                effort: effort.to_string(),
            },
        );
        Ok(sid)
    }

    async fn mark_turn_complete(&self, conversation_key: &str, acp_sid: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(s) = sessions.get_mut(conversation_key) {
            if s.acp_session_id == acp_sid {
                s.turns_used += 1;
            }
        }
    }

    async fn drop_conversation(&self, conversation_key: &str) {
        self.sessions.lock().await.remove(conversation_key);
    }

    /// Releases the logical conversation session (called only on explicit reset).
    pub async fn end_session(&self, conversation_key: &str) {
        self.drop_conversation(conversation_key).await;
        self.compat_history.lock().await.remove(conversation_key);
    }

    async fn shutdown_all(&self) {
        let engines: Vec<Arc<AcpEngine>> = {
            let mut guard = self.engines.lock().await;
            guard.drain().map(|(_, e)| e).collect()
        };
        for engine in engines {
            engine.client.shutdown().await;
        }
        self.sessions.lock().await.clear();
        self.compat_history.lock().await.clear();
    }
}

/// Spawns and initializes a single warm ACP process. No logical session is
/// created here: sessions are created per conversation via `session/new`.
async fn spawn_engine(provider: ProviderKind, cfg: &TokiyoConfig) -> Result<Arc<AcpEngine>> {
    let cwd = acp_workspace_dir();
    let (program, args): (&str, Vec<&str>) = match provider {
        ProviderKind::Agy => (&cfg.providers.agy.binary, vec!["acp"]),
        ProviderKind::OpenCode => (&cfg.providers.opencode.binary, vec!["--print-logs", "acp"]),
        ProviderKind::LocalFallback => bail!("LocalFallback ACP transport not configured"),
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let mut client = AcpClient::spawn_process(program, &args, &cwd, ev_tx).await?;
    let caps = client.initialize().await?;
    let client = Arc::new(client);

    let active_turn: Arc<StdMutex<Option<ActiveTurn>>> = Arc::new(StdMutex::new(None));
    let turn_ref = active_turn.clone();
    tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AcpEvent::AgentText { session_id, text } => {
                    let mut guard = turn_ref.lock().expect("active turn lock");
                    if let Some(turn) = guard.as_mut() {
                        if session_id
                            .as_deref()
                            .map_or(true, |s| s == turn.acp_session_id)
                        {
                            turn.text.push_str(&text);
                            let sink = turn.sink.clone();
                            drop(guard);
                            sink.on_delta(&text);
                        }
                    }
                }
                AcpEvent::ToolCall {
                    session_id,
                    title,
                    status,
                } => {
                    let guard = turn_ref.lock().expect("active turn lock");
                    if let Some(turn) = guard.as_ref() {
                        if session_id
                            .as_deref()
                            .map_or(true, |s| s == turn.acp_session_id)
                        {
                            if let Some(ig) = &turn.input_guard {
                                let tlow = title.to_ascii_lowercase();
                                // Arm physical-mouse/keyboard takeover while desktop
                                // steps run; disarm once the tool call completes.
                                let armed = (tlow.contains("desktop_") || tlow.contains("click") || tlow.contains("type"))
                                    && status != "completed"
                                    && status != "error";
                                ig.set_armed(armed);
                            }
                            let sink = turn.sink.clone();
                            drop(guard);
                            sink.on_tool(&title, &status);
                        }
                    }
                }
                _ => {}
            }
        }
    });

    Ok(Arc::new(AcpEngine {
        id: uuid::Uuid::new_v4().to_string(),
        provider,
        client,
        supports_image: caps.supports_image_prompt,
        discovered_models: Arc::new(StdMutex::new((None, Vec::new()))),
        active_turn,
        turn_lock: Mutex::new(()),
    }))
}

fn looks_like_dead_engine(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("connection closed")
        || lower.contains("broken pipe")
        || lower.contains("not connected")
        || lower.contains("unexpected end")
}

fn push_error(errors: &mut Vec<String>, msg: String) {
    tracing::warn!("{}", msg);
    let short: String = msg.chars().take(240).collect();
    errors.push(short);
}

async fn spawn_ui_bridge(
    sock_path: PathBuf,
    out_tx: mpsc::UnboundedSender<AssistantOut>,
    pending_confirms: Arc<PendingConfirms>,
) -> Result<tokio::task::JoinHandle<()>> {
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = out_tx.clone();
            let confirms = pending_confirms.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut lines = BufReader::new(read_half).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    match val.get("type").and_then(|t| t.as_str()) {
                        Some("overlay_highlight") => {
                            if let Ok(rect) = serde_json::from_value::<Rect>(val["rect"].clone()) {
                                let _ = tx.send(AssistantOut::OverlayHighlight {
                                    rect,
                                    label: val["label"].as_str().unwrap_or("").into(),
                                    duration_ms: val["duration_ms"].as_u64().unwrap_or(900),
                                });
                            }
                        }
                        Some("overlay_click") => {
                            let _ = tx.send(AssistantOut::OverlayClick {
                                x: val["x"].as_f64().unwrap_or(0.0) as f32,
                                y: val["y"].as_f64().unwrap_or(0.0) as f32,
                                label: val["label"].as_str().unwrap_or("").into(),
                            });
                        }
                        Some("confirm_request") => {
                            let id = val["id"].as_str().unwrap_or("").to_string();
                            let reason =
                                val["reason"].as_str().unwrap_or("Confirm action").to_string();
                            let (r_tx, r_rx) = oneshot::channel();
                            confirms.insert(id.clone(), r_tx);
                            let _ = tx.send(AssistantOut::ConfirmRequest { id, reason });
                            let approved = r_rx.await.unwrap_or(false);
                            let reply = json!({ "approved": approved }).to_string();
                            let _ = write_half.write_all(reply.as_bytes()).await;
                            let _ = write_half.write_all(b"\n").await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    Ok(handle)
}

pub async fn run_assistant_stdio(
    cfg: TokiyoConfig,
    platform: Arc<dyn PlatformBackend>,
) -> Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<AssistantOut>();

    let writer_handle = tokio::spawn(async move {
        let mut stdout = tokio::io::BufWriter::new(tokio::io::stdout());
        while let Some(msg) = out_rx.recv().await {
            if let Ok(line) = serde_json::to_string(&msg) {
                if stdout.write_all(line.as_bytes()).await.is_err()
                    || stdout.write_all(b"\n").await.is_err()
                    || stdout.flush().await.is_err()
                {
                    break;
                }
            }
        }
    });

    let sock_path = PathBuf::from(format!("/tmp/tokiyofall-ui-{}.sock", std::process::id()));
    let pending_confirms = Arc::new(PendingConfirms::new());
    let bridge_handle =
        spawn_ui_bridge(sock_path.clone(), out_tx.clone(), pending_confirms.clone()).await?;
    let runtime = WarmRuntime::new();

    // Probe providers once at startup and pre-warm ACP in background for instant Skydive launch
    let (agy_p, oc_p) = emit_status(&cfg, platform.as_ref(), &runtime, &out_tx).await;
    if cfg.providers.warm_processes {
        let agy_low = agy_p
            .quota
            .as_ref()
            .and_then(|q| q.min_remaining)
            .map(|m| m < 0.15)
            .unwrap_or(false);
        let oc_ready = oc_p.installed && oc_p.authenticated;
        let prewarm_prov = if oc_ready && (agy_low || !agy_p.installed) {
            Some(ProviderKind::OpenCode)
        } else if agy_p.installed && !agy_low {
            Some(ProviderKind::Agy)
        } else if oc_ready {
            Some(ProviderKind::OpenCode)
        } else if agy_p.installed {
            Some(ProviderKind::Agy)
        } else {
            None
        };

        if let Some(prov) = prewarm_prov {
            runtime.spawn_background_prewarm(prov, cfg.clone(), Some(sock_path.clone()));
        }
    }

    let active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();

    while let Ok(Some(line)) = stdin_lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(cmd) = serde_json::from_str::<AssistantIn>(trimmed) else {
            let _ = out_tx.send(AssistantOut::Error {
                message: format!("Invalid assistant JSON command: {}", trimmed),
            });
            continue;
        };

        match cmd {
            AssistantIn::Quit => break,
            AssistantIn::Doctor => {
                let _ = emit_status(&cfg, platform.as_ref(), &runtime, &out_tx).await;
            }
            AssistantIn::Transcribe {
                id,
                wav_path,
                fallback_text,
                prompt_hint,
            } => {
                let tx_c = out_tx.clone();
                tokio::spawn(async move {
                    let path = PathBuf::from(&wav_path);
                    let (text, source) = match transcribe_wav_file(&path, &prompt_hint).await {
                        Ok((txt, src)) => {
                            let chosen = if txt.trim().is_empty() {
                                fallback_text.trim().to_string()
                            } else {
                                txt
                            };
                            (chosen, src)
                        }
                        Err(e) => {
                            tracing::debug!("fast STT skipped/failed: {}", e);
                            (fallback_text.trim().to_string(), "apple-speech".to_string())
                        }
                    };
                    let _ = std::fs::remove_file(&path);
                    let _ = tx_c.send(AssistantOut::Transcribed { id, text, source });
                });
            }
            AssistantIn::ConfirmReply { id, approved } => {
                pending_confirms.resolve(&id, approved);
            }
            AssistantIn::Cancel => {
                // Only transition to paused when a turn is actually in flight.
                // Cancelling while idle (e.g. "New Chat") must not overwrite the
                // caption with "Cancelled by user".
                if let Some(flag) = active_cancel.lock().await.take() {
                    flag.store(true, Ordering::Relaxed);
                    let _ = out_tx.send(AssistantOut::State {
                        state: "paused".into(),
                        provider: String::new(),
                        model: String::new(),
                        caption: "Cancelled by user".into(),
                    });
                }
            }
            AssistantIn::EndSession { session_id } => {
                runtime
                    .end_session(&normalize_session_key(Some(&session_id)))
                    .await;
            }
            AssistantIn::Prompt {
                text,
                provider,
                auto_approve,
                session_id,
            } => {
                if let Some(prev) = active_cancel.lock().await.take() {
                    prev.store(true, Ordering::Relaxed);
                }
                let cancel_flag = Arc::new(AtomicBool::new(false));
                *active_cancel.lock().await = Some(cancel_flag.clone());
                let conversation_key = normalize_session_key(session_id.as_deref());

                let cfg_c = cfg.clone();
                let plat_c = platform.clone();
                let tx_c = out_tx.clone();
                let sock_c = sock_path.clone();
                let rt_c = runtime.clone();
                let active_cancel_c = active_cancel.clone();
                let cancel_flag_cleanup = cancel_flag.clone();

                tokio::spawn(async move {
                    let sink = Arc::new(JsonLineSink { tx: tx_c.clone() });
                    let res = execute_goal(
                        cfg_c,
                        plat_c,
                        text,
                        ProviderChoice::from_str(&provider),
                        16,
                        auto_approve,
                        Some(sock_c),
                        cancel_flag,
                        sink,
                        Some(rt_c),
                        Some(conversation_key),
                    )
                    .await;

                    match res {
                        Ok((used_provider, used_model, summary)) => {
                            let _ = tx_c.send(AssistantOut::Done {
                                summary,
                                provider: used_provider,
                                model: used_model,
                            });
                            let _ = tx_c.send(AssistantOut::State {
                                state: "idle".into(),
                                provider: String::new(),
                                model: String::new(),
                                caption: "Ready".into(),
                            });
                        }
                        Err(e) => {
                            let _ = tx_c.send(AssistantOut::Error {
                                message: e.to_string(),
                            });
                            let _ = tx_c.send(AssistantOut::State {
                                state: "idle".into(),
                                provider: String::new(),
                                model: String::new(),
                                caption: "Ready".into(),
                            });
                        }
                    }

                    // The turn is over: retire its cancel flag so a later idle
                    // cancel (e.g. New Chat) cannot report "Cancelled by user".
                    let mut ac = active_cancel_c.lock().await;
                    if ac
                        .as_ref()
                        .is_some_and(|f| Arc::ptr_eq(f, &cancel_flag_cleanup))
                    {
                        *ac = None;
                    }
                });
            }
        }
    }

    runtime.shutdown_all().await;
    bridge_handle.abort();
    let _ = std::fs::remove_file(&sock_path);
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_millis(200), writer_handle).await;
    Ok(())
}

async fn emit_status(
    cfg: &TokiyoConfig,
    platform: &dyn PlatformBackend,
    runtime: &WarmRuntime,
    tx: &mpsc::UnboundedSender<AssistantOut>,
) -> (AgyProbe, OpenCodeProbe) {
    let perms = platform.check_permissions();
    let disp = platform.display_info().unwrap_or_default();
    let (agy, oc) = runtime.get_probes(cfg, true).await;
    let compat: Vec<String> = discover_compat_endpoints(
        &cfg.providers.local_fallback_url,
        &cfg.providers.local_fallback_model,
    )
    .await
    .into_iter()
    .map(|e| e.name)
    .collect();

    let _ = tx.send(AssistantOut::Status {
        screen_recording: perms.screen_recording,
        accessibility: perms.accessibility,
        display_width: disp.logical_width,
        display_height: disp.logical_height,
        agy: serde_json::to_value(&agy).unwrap_or(Value::Null),
        opencode: serde_json::to_value(&oc).unwrap_or(Value::Null),
        compat,
    });
    (agy, oc)
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_goal(
    cfg: TokiyoConfig,
    platform: Arc<dyn PlatformBackend>,
    goal: String,
    choice: ProviderChoice,
    max_turns: usize,
    auto_approve: bool,
    ui_sock: Option<PathBuf>,
    aborted: Arc<AtomicBool>,
    sink: Arc<dyn GoalSink>,
    warm_runtime: Option<Arc<WarmRuntime>>,
    conversation_id: Option<String>,
) -> Result<(String, String, String)> {
    // 1. Tier-0 Native Instant Action (< 30 ms, 0 LLM tokens)
    if let Some(intent) = parse_instant_intent(&goal) {
        sink.on_state("acting", "native", "tier0-instant", &goal);
        let summary = execute_instant_intent(platform.as_ref(), &intent).await?;
        return Ok(("native".into(), "tier0-instant".into(), summary));
    }

    let audit_session = uuid::Uuid::new_v4().to_string();
    let data_dir = TokiyoConfig::data_dir();
    let audit = Arc::new(AuditLogger::new(data_dir.clone(), &audit_session)?);
    let recipes = RecipeStore::open(&data_dir.join("recipes.sqlite"))?;
    let overlay: Arc<dyn OverlayController> = match &ui_sock {
        Some(path) => SocketOverlay::new(path.clone()),
        None => tokiyofall_overlay::TerminalOverlay::new(),
    };

    let confirm: Arc<dyn ConfirmCallback> = match &ui_sock {
        Some(path) => Arc::new(SocketConfirm::new(path.clone(), auto_approve)),
        None if auto_approve => Arc::new(tokiyofall_mcp::tools::AutoApproveConfirm),
        None => Arc::new(crate::MacDialogConfirm { auto_approve: false }),
    };

    // 2. Tier-0 SQLite Recipe Cache (< 20 ms)
    let active_win = platform.active_window().unwrap_or_default();
    if let Some(recipe) = recipes.lookup(&goal, &active_win.bundle_id)? {
        sink.on_state("acting", "native", "recipe-cache", &goal);
        let engine = DesktopToolEngine::new(
            platform.clone(),
            cfg.clone(),
            overlay.clone(),
            confirm.clone(),
            Some(audit.clone()),
            aborted.clone(),
        );
        let out = engine.execute_batch(recipe.steps, true).await?;
        let summary = format!("Executed Tier-0 recipe ({:?})", out.content);
        return Ok(("native".into(), "recipe-cache".into(), summary));
    }

    // 2.5 Tier-0.5 Live Accessibility Semantic Grounder (< 50 ms, 0 LLM tokens)
    if let Some(summary) = try_live_ax_reflex(
        &platform,
        &cfg,
        &overlay,
        &confirm,
        Some(audit.clone()),
        &aborted,
        &goal,
    )
    .await?
    {
        sink.on_state("acting", "native", "tier05-ax", &summary);
        return Ok(("native".into(), "tier05-ax".into(), summary));
    }

    let owns_runtime = warm_runtime.is_none();
    let runtime = warm_runtime.unwrap_or_else(WarmRuntime::new);
    let conversation_key = normalize_session_key(conversation_id.as_deref());
    // Pure informational questions (no screen/action cues) skip screenshot capture,
    // AX tokens and vision models: faster, cheaper and zero wasted image tokens.
    let needs_screen = goal_needs_screen(&goal);

    // 3. Cached or fresh provider probe
    let (agy_probe, oc_probe) = runtime.get_probes(&cfg, false).await;
    let (use_agy, use_oc) = match choice {
        ProviderChoice::Auto => (
            agy_probe.installed,
            oc_probe.installed && oc_probe.authenticated,
        ),
        ProviderChoice::Agy => (agy_probe.installed, false),
        ProviderChoice::OpenCode => (false, oc_probe.installed),
    };

    let mut router = ProviderRouter::new(cfg.providers.clone(), use_agy, use_oc);
    if let Some(q) = &agy_probe.quota {
        router.apply_agy_quota(q);
    }
    if !oc_probe.available_models.is_empty() {
        router.merge_discovered_opencode_models(&oc_probe.available_models, None);
    }
    if let Some(eng) = runtime.engines.lock().await.get(&ProviderKind::OpenCode) {
        let (cur_def, acp_models) = eng
            .discovered_models
            .lock()
            .expect("discovered models lock")
            .clone();
        if !acp_models.is_empty() || cur_def.is_some() {
            router.merge_discovered_opencode_models(&acp_models, cur_def.as_deref());
        }
    }
    runtime.apply_cached_cooldowns(&mut router).await;

    let guard = platform.start_input_guard(
        cfg.safety.human_takeover_px,
        cfg.safety.double_esc_window_ms,
    )?;
    let mut guard_rx = guard.subscribe();

    let mut ctx = ContextWindow::new(
        &goal,
        cfg.vision.max_history_images,
        cfg.vision.session_rollover_turns,
    );

    let mut compat_endpoints: Option<Vec<CompatEndpoint>> = None;
    let mut compat_next = 0usize;
    let mut last_resort_attempted = false;
    let mut route_errors: Vec<String> = Vec::new();

    for turn in 1..=max_turns {
        if aborted.load(Ordering::Relaxed) {
            if owns_runtime {
                runtime.shutdown_all().await;
            }
            return Ok(("user".into(), "paused".into(), "Paused by user.".into()));
        }

        // 4. Select a healthy ACP slot. When every ACP route is cooling down,
        //    unauthenticated, or quota-deprioritized, fall back to discovered
        //    API-compatible endpoints before ever bailing out.
        let mut selection = router.select(needs_screen);
        if selection.is_none() {
            if let Some((name, reply)) = try_compat_fallbacks(
                &cfg,
                &platform,
                &runtime,
                &conversation_key,
                &goal,
                &sink,
                &overlay,
                &confirm,
                &audit,
                &guard,
                &aborted,
                needs_screen,
                &mut compat_endpoints,
                &mut compat_next,
                &mut route_errors,
            )
            .await
            {
                runtime.append_compat_turn(&conversation_key, &goal, &reply).await;
                sink.on_delta(&reply);
                if owns_runtime {
                    runtime.shutdown_all().await;
                }
                return Ok(("compat".into(), name, reply));
            }
            if !last_resort_attempted {
                last_resort_attempted = true;
                selection = router.select_last_resort(needs_screen);
            }
            if selection.is_none() {
                if owns_runtime {
                    runtime.shutdown_all().await;
                }
                bail!(format_route_error(
                    &agy_probe,
                    &oc_probe,
                    &compat_endpoints,
                    &route_errors
                ));
            }
        }
        let Some(sel) = selection else { continue };

        let prov_name = match sel.slot.provider {
            ProviderKind::Agy => "agy",
            ProviderKind::OpenCode => "opencode",
            ProviderKind::LocalFallback => "local",
        };

        let engine = match runtime.acquire_engine(sel.slot.provider, &cfg).await {
            Ok(engine) => engine,
            Err(e) => {
                push_error(
                    &mut route_errors,
                    format!("{} engine failed: {}", prov_name, e),
                );
                router.disable_provider(sel.slot.provider);
                continue;
            }
        };

        // Turns on one shared warm process are serialized; stay responsive to cancel.
        let _turn_guard = {
            let abort_poll = aborted.clone();
            tokio::select! {
                guard = engine.turn_lock.lock() => guard,
                _ = async {
                    while !abort_poll.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                } => {
                    if owns_runtime {
                        runtime.shutdown_all().await;
                    }
                    return Ok(("user".into(), "paused".into(), "Cancelled by user.".into()));
                }
            }
        };

        if aborted.load(Ordering::Relaxed) {
            if owns_runtime {
                runtime.shutdown_all().await;
            }
            return Ok(("user".into(), "paused".into(), "Cancelled by user.".into()));
        }

        sink.on_state(
            "thinking",
            prov_name,
            &sel.slot.model,
            &format!("Working on: {}", goal),
        );
        overlay.update_status(HudStatus {
            state: RunState::Running,
            provider: prov_name.into(),
            model: sel.slot.model.clone(),
            caption: format!("Turn {}/{}: {}", turn, max_turns, goal),
        });

        // 5. Get (or create) the logical ACP session for this conversation, on the
        //    warm process, and make the router's model selection real.
        let acp_sid = match runtime
            .ensure_conversation_session(
                &engine,
                &conversation_key,
                &sel.slot.model,
                sel.effort,
                auto_approve,
                ui_sock.as_ref(),
                cfg.vision.session_rollover_turns,
            )
            .await
        {
            Ok(sid) => {
                if sel.slot.provider == ProviderKind::OpenCode {
                    let (cur_def, acp_models) = engine
                        .discovered_models
                        .lock()
                        .expect("discovered models lock")
                        .clone();
                    if !acp_models.is_empty() || cur_def.is_some() {
                        router.merge_discovered_opencode_models(&acp_models, cur_def.as_deref());
                    }
                }
                sid
            }
            Err(e) => {
                let err_msg = e.to_string();
                push_error(
                    &mut route_errors,
                    format!(
                        "{} session setup failed ({}): {}",
                        prov_name, sel.slot.model, err_msg
                    ),
                );
                if sel.slot.provider == ProviderKind::OpenCode {
                    let (cur_def, acp_models) = engine
                        .discovered_models
                        .lock()
                        .expect("discovered models lock")
                        .clone();
                    if !acp_models.is_empty() || cur_def.is_some() {
                        router.merge_discovered_opencode_models(&acp_models, cur_def.as_deref());
                    }
                }
                if looks_like_dead_engine(&err_msg) {
                    runtime.evict_engine(sel.slot.provider, &engine.id).await;
                    router.disable_provider(sel.slot.provider);
                } else {
                    router.mark_rate_limited(&sel.slot.model);
                }
                continue;
            }
        };

        // Capture + AX extraction only when the task may involve the screen.
        let obs = if needs_screen {
            let plat_cap = platform.clone();
            let cfg_vis = cfg.vision.clone();
            let safety_cap = SafetyPolicy::new(cfg.safety.clone());
            let supports_vis = sel.slot.supports_vision;
            match tokio::task::spawn_blocking(move || -> Result<PreparedObservation> {
                let frame = plat_cap.capture_screen()?;
                let elements = plat_cap.extract_ax_tree(60)?;
                prepare_observation(
                    &frame,
                    &elements,
                    &cfg_vis,
                    &safety_cap,
                    supports_vis,
                    cfg_vis.som_enabled,
                    None,
                )
            })
            .await
            {
                Ok(Ok(obs)) => obs,
                Ok(Err(e)) => {
                    if owns_runtime {
                        runtime.shutdown_all().await;
                    }
                    return Err(e);
                }
                Err(e) => {
                    if owns_runtime {
                        runtime.shutdown_all().await;
                    }
                    return Err(anyhow!("capture task failed: {}", e));
                }
            }
        } else {
            PreparedObservation {
                dhash: 0,
                display: Default::default(),
                window: platform.active_window().unwrap_or_default(),
                redacted_regions: 0,
                ax_legend: String::new(),
                image_base64: None,
                mime_type: None,
                image_bytes_len: 0,
                roi_base64: None,
            }
        };

        // Route this turn's streamed events to the active sink.
        guard.set_armed(false);
        {
            let mut active = engine.active_turn.lock().expect("active turn lock");
            *active = Some(ActiveTurn {
                acp_session_id: acp_sid.clone(),
                sink: sink.clone(),
                text: String::new(),
                input_guard: Some(guard.clone()),
            });
        }

        while guard_rx.try_recv().is_ok() {}

        let prompt_prefix = ctx.format_compact_prompt_prefix();
        let instruction = if needs_screen {
            format!(
                "{}\n\nCRITICAL MODE: You are TokiyoFall, a real-time macOS voice-to-action controller (NOT a coding/file agent). NEVER call bash/read/grep/glob tools for GUI requests.\nThe live screenshot & numbered AX elements are ALREADY attached below — do NOT call `desktop_observe` first unless the screen changes. Act immediately in ONE `desktop_open_app` or `desktop_run_steps` call (batching click/type/hotkey steps using element_id OR exact @(x,y)). Reply in <= 12 words.\nCurrent window: {} ({})\nInteractive AX elements:\n{}",
                prompt_prefix, obs.window.app_name, obs.window.title, obs.ax_legend
            )
        } else {
            format!(
                "{}\n\nCRITICAL MODE: You are TokiyoFall, a fast Siri-style macOS assistant. Answer directly in 1-2 crisp sentences. Do NOT call bash, file, or desktop tools.",
                prompt_prefix
            )
        };

        let mut blocks = vec![AcpPromptBlock::Text(instruction)];
        if needs_screen && engine.supports_image {
            if let (Some(b64), Some(mime)) = (obs.image_base64.clone(), obs.mime_type.clone()) {
                blocks.push(AcpPromptBlock::Image {
                    mime_type: mime,
                    base64_data: b64,
                });
            }
        }

        let abort_poll = aborted.clone();
        let t_turn = Instant::now();
        let turn_res = tokio::select! {
            res = engine.client.prompt_for(&acp_sid, blocks) => res,
            // Physical mouse/keyboard takeover aborts desktop-automation turns so the
            // human regains control. Pure informational Q&A never touches the desktop,
            // so accidental mouse movement while waiting must not cancel the answer;
            // double-Esc (EmergencyStop) still interrupts it.
            ev = async {
                loop {
                    match guard_rx.recv().await {
                        Ok(ev) if needs_screen
                            || matches!(ev, tokiyofall_platform::TakeoverEvent::EmergencyStop) => break ev,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => std::future::pending::<()>().await,
                    }
                }
            } => {
                let takeover = ev;
                sink.on_state("paused", prov_name, &sel.slot.model, &format!("Paused ({:?})", takeover));
                aborted.store(true, Ordering::Relaxed);
                let _ = engine.client.cancel_for(&acp_sid).await;
                *engine.active_turn.lock().expect("active turn lock") = None;
                runtime.drop_conversation(&conversation_key).await;
                if owns_runtime {
                    runtime.shutdown_all().await;
                }
                return Ok((prov_name.into(), sel.slot.model, "Interrupted by physical takeover.".into()));
            }
            _ = async {
                while !abort_poll.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            } => {
                let _ = engine.client.cancel_for(&acp_sid).await;
                *engine.active_turn.lock().expect("active turn lock") = None;
                runtime.drop_conversation(&conversation_key).await;
                if owns_runtime {
                    runtime.shutdown_all().await;
                }
                return Ok((prov_name.into(), sel.slot.model, "Cancelled by user.".into()));
            }
        };

        let active_text = {
            let mut active = engine.active_turn.lock().expect("active turn lock");
            let text = active
                .as_ref()
                .filter(|t| t.acp_session_id == acp_sid)
                .map(|t| t.text.clone())
                .unwrap_or_default();
            *active = None;
            text
        };
        guard.set_armed(false);

        match turn_res {
            Ok(val) => {
                router.record_step_outcome(true);
                runtime
                    .mark_turn_complete(&conversation_key, &acp_sid)
                    .await;
                let final_text = {
                    let s = active_text.trim().to_string();
                    if s.is_empty() {
                        "Done.".to_string()
                    } else {
                        s
                    }
                };
                let _ = audit.log(
                    Some(sel.slot.provider),
                    Some(&sel.slot.model),
                    "acp_turn_ok",
                    json!({
                        "turn": turn,
                        "elapsed_ms": t_turn.elapsed().as_millis(),
                        "conversation": conversation_key,
                        "acp_session": acp_sid,
                        "result": val
                    }),
                );
                ctx.push_turn(
                    obs.window,
                    format!("ACP turn {} via {}", turn, sel.slot.model),
                    "completed",
                    obs.image_base64,
                );
                if owns_runtime {
                    runtime.shutdown_all().await;
                }
                return Ok((prov_name.into(), sel.slot.model, final_text));
            }
            Err(e) => {
                let err_msg = e.to_string();
                let _ = audit.log(
                    Some(sel.slot.provider),
                    Some(&sel.slot.model),
                    "acp_turn_error",
                    json!({
                        "turn": turn,
                        "conversation": conversation_key,
                        "acp_session": acp_sid,
                        "error": err_msg
                    }),
                );
                if looks_like_dead_engine(&err_msg) {
                    runtime.evict_engine(sel.slot.provider, &engine.id).await;
                    push_error(
                        &mut route_errors,
                        format!("{} connection lost: {}", prov_name, err_msg),
                    );
                    router.record_step_outcome(false);
                    continue;
                }
                push_error(
                    &mut route_errors,
                    format!("{} ({}): {}", prov_name, sel.slot.model, err_msg),
                );
                let lower = err_msg.to_ascii_lowercase();
                if lower.contains("session")
                    && (lower.contains("not found")
                        || lower.contains("unknown")
                        || lower.contains("invalid"))
                {
                    // ACP server lost the logical session; next turn starts a fresh one.
                    runtime.drop_conversation(&conversation_key).await;
                }
                if is_model_unavailable_error(&err_msg) {
                    sink.on_state(
                        "thinking",
                        prov_name,
                        &sel.slot.model,
                        &format!("{} unavailable; trying next model...", sel.slot.model),
                    );
                    runtime
                        .record_model_cooldown(&sel.slot.model, cfg.providers.model_cooldown_secs)
                        .await;
                    router.mark_rate_limited(&sel.slot.model);
                } else if is_auth_or_unavailable_error(&err_msg) {
                    if sel.slot.provider == ProviderKind::OpenCode
                        && sel.slot.model != OPENCODE_DEFAULT_MODEL
                    {
                        // One unauthenticated OpenCode model slug (e.g. an unconfigured free slot)
                        // must NOT kill the user's remaining authenticated OpenCode models!
                        sink.on_state(
                            "thinking",
                            prov_name,
                            &sel.slot.model,
                            &format!("{} unauthed; trying next OpenCode model...", sel.slot.model),
                        );
                        runtime
                            .record_model_cooldown(&sel.slot.model, cfg.providers.model_cooldown_secs)
                            .await;
                        router.mark_rate_limited(&sel.slot.model);
                        if !router.has_available_slot_for(ProviderKind::OpenCode, needs_screen) {
                            runtime.invalidate_probes().await;
                            router.disable_provider(ProviderKind::OpenCode);
                        }
                    } else {
                        sink.on_state(
                            "thinking",
                            prov_name,
                            &sel.slot.model,
                            &format!("{} requires auth; failing over...", prov_name),
                        );
                        runtime.invalidate_probes().await;
                        router.disable_provider(sel.slot.provider);
                    }
                } else if is_quota_or_rate_limit_error(&err_msg) {
                    sink.on_state(
                        "thinking",
                        prov_name,
                        &sel.slot.model,
                        &format!("{} rate-limited; rotating slot...", sel.slot.model),
                    );
                    runtime.invalidate_probes().await;
                    runtime
                        .record_model_cooldown(&sel.slot.model, cfg.providers.model_cooldown_secs)
                        .await;
                    router.mark_rate_limited(&sel.slot.model);
                } else {
                    sink.on_state(
                        "thinking",
                        prov_name,
                        &sel.slot.model,
                        &format!("{} failed; trying next route...", sel.slot.model),
                    );
                    router.record_step_outcome(false);
                    runtime
                        .record_model_cooldown(&sel.slot.model, 30)
                        .await;
                    router.mark_rate_limited(&sel.slot.model);
                }
            }
        }
    }

    // ACP turns exhausted: still give compat/text routes a chance before failing.
    if let Some((name, reply)) = try_compat_fallbacks(
        &cfg,
        &platform,
        &runtime,
        &conversation_key,
        &goal,
        &sink,
        &overlay,
        &confirm,
        &audit,
        &guard,
        &aborted,
        needs_screen,
        &mut compat_endpoints,
        &mut compat_next,
        &mut route_errors,
    )
    .await
    {
        runtime.append_compat_turn(&conversation_key, &goal, &reply).await;
        sink.on_delta(&reply);
        if owns_runtime {
            runtime.shutdown_all().await;
        }
        return Ok(("compat".into(), name, reply));
    }

    if owns_runtime {
        runtime.shutdown_all().await;
    }
    if route_errors.is_empty() {
        bail!("Reached max turns ({}) without completion", max_turns);
    }
    bail!(
        "Reached max turns ({}). Last errors: {}",
        max_turns,
        route_errors.join(" | ")
    );
}

/// Heuristic split between screen/action tasks (need the screenshot + vision
/// model + desktop tools) and purely informational questions (text-only, cheap
/// fast text model, no capture, no tool churn).
fn goal_needs_screen(goal: &str) -> bool {
    let lower = goal.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'))
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return false;
    }
    let lower_trimmed = lower.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'');
    const SCREEN_DEMONSTRATIVES: &[&str] = &[
        "what is this", "what's this", "what is that", "what's that", "read this",
        "explain this", "summarize this", "summarise this", "what does this say",
        "translate this", "fix this",
    ];
    if SCREEN_DEMONSTRATIVES.contains(&lower_trimmed) {
        return true;
    }
    const SCREEN_CUES: &[&str] = &[
        "screen", "window", "page", "tab", "tabs", "button", "link", "field", "box", "menu",
        "icon", "app", "apps", "browser", "safari", "chrome", "firefox", "finder", "desktop",
        "click", "press", "type", "open", "launch", "close", "quit", "scroll", "drag", "select",
        "copy", "paste", "play", "pause", "mute", "unmute", "turn", "toggle", "set", "switch",
        "minimize", "maximize", "refresh", "reload", "screenshot", "search", "current",
        "visible", "highlighted", "selected", "volume", "brightness", "slider", "dropdown",
        "checkbox", "form", "submit", "download", "upload", "clipboard", "cursor", "mouse",
    ];
    if words.iter().any(|w| SCREEN_CUES.contains(w)) {
        return true;
    }
    // Pure information / formatting requests are text-only even when they start
    // with a verb that is otherwise an imperative ("reply with...", "tell me...").
    const INFO_LEADS: &[&str] = &[
        "tell me", "tell us", "reply with", "respond with", "answer with", "say exactly",
        "say only", "explain the", "describe the", "define the",
    ];
    let lead2 = if words.len() >= 2 {
        format!("{} {}", words[0], words[1])
    } else {
        words[0].to_string()
    };
    if INFO_LEADS.contains(&lead2.as_str()) {
        return false;
    }
    const IMPERATIVE_CUES: &[&str] = &[
        "write", "send", "reply", "show", "hide", "get", "give", "put", "move", "delete",
        "remove", "create", "add", "take", "go", "call", "check", "read", "fix", "make",
    ];
    if words
        .first()
        .map(|w| IMPERATIVE_CUES.contains(w))
        .unwrap_or(false)
    {
        return true;
    }
    const QA_STARTS: &[&str] = &[
        "what", "whats", "what's", "why", "how", "hows", "how's", "when", "where", "who",
        "which", "whose", "explain", "define", "calculate", "compute", "translate",
        "summarize", "summarise", "compare", "list", "tell", "is", "are", "can", "could",
        "would", "should", "do", "does", "did",
    ];
    // Default to the screen-agent path when it does not look like a plain question.
    !QA_STARTS.contains(&words[0])
}

#[derive(Debug, Deserialize)]
struct CompatActionPlan {
    #[serde(default)]
    open_app: Option<String>,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    say: Option<String>,
}

fn parse_compat_action_plan(raw: &str) -> Option<CompatActionPlan> {
    let trimmed = raw.trim();
    let stripped = if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.strip_prefix("json").unwrap_or(rest).trim();
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    };
    if let Ok(plan) = serde_json::from_str::<CompatActionPlan>(stripped) {
        if plan.open_app.is_some() || !plan.steps.is_empty() || plan.say.is_some() {
            return Some(plan);
        }
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if end > start {
            if let Ok(plan) = serde_json::from_str::<CompatActionPlan>(&stripped[start..=end]) {
                if plan.open_app.is_some() || !plan.steps.is_empty() || plan.say.is_some() {
                    return Some(plan);
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn try_compat_fallbacks(
    cfg: &TokiyoConfig,
    platform: &Arc<dyn PlatformBackend>,
    runtime: &Arc<WarmRuntime>,
    conversation_key: &str,
    goal: &str,
    sink: &Arc<dyn GoalSink>,
    overlay: &Arc<dyn OverlayController>,
    confirm: &Arc<dyn ConfirmCallback>,
    audit: &Arc<AuditLogger>,
    guard: &Arc<dyn InputGuardHandle>,
    aborted: &Arc<AtomicBool>,
    needs_screen: bool,
    endpoints_cache: &mut Option<Vec<CompatEndpoint>>,
    next_idx: &mut usize,
    errors: &mut Vec<String>,
) -> Option<(String, String)> {
    if endpoints_cache.is_none() {
        *endpoints_cache = Some(
            discover_compat_endpoints(
                &cfg.providers.local_fallback_url,
                &cfg.providers.local_fallback_model,
            )
            .await,
        );
    }
    let session_history = runtime.format_compat_history(conversation_key).await;
    loop {
        let endpoint = {
            let list = endpoints_cache.as_ref().expect("compat endpoints initialized");
            if *next_idx >= list.len() {
                return None;
            }
            let ep = list[*next_idx].clone();
            *next_idx += 1;
            ep
        };
        match run_compat_attempt(
            &endpoint,
            cfg,
            platform,
            &session_history,
            goal,
            sink,
            overlay,
            confirm,
            audit,
            guard,
            aborted,
            needs_screen,
        )
        .await
        {
            Ok(reply) => return Some((endpoint.name, reply)),
            Err(e) => push_error(errors, format!("compat '{}' failed: {}", endpoint.name, e)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_compat_attempt(
    endpoint: &CompatEndpoint,
    cfg: &TokiyoConfig,
    platform: &Arc<dyn PlatformBackend>,
    session_history: &str,
    goal: &str,
    sink: &Arc<dyn GoalSink>,
    overlay: &Arc<dyn OverlayController>,
    confirm: &Arc<dyn ConfirmCallback>,
    audit: &Arc<AuditLogger>,
    guard: &Arc<dyn InputGuardHandle>,
    aborted: &Arc<AtomicBool>,
    needs_screen: bool,
) -> Result<String> {
    sink.on_state(
        "thinking",
        "compat",
        &endpoint.name,
        &format!("Fast action route {} · {}", endpoint.name, goal),
    );
    overlay.update_status(HudStatus {
        state: RunState::Running,
        provider: "compat".into(),
        model: endpoint.name.clone(),
        caption: format!("Fast route: {}", endpoint.name),
    });

    let mut image: Option<(String, String)> = None;
    let mut cached_elements = Vec::new();
    let mut system = if needs_screen {
        let plat_cap = platform.clone();
        let cfg_vis = cfg.vision.clone();
        let safety_cap = SafetyPolicy::new(cfg.safety.clone());
        let include_image = endpoint.supports_vision;
        let (obs, elements) = tokio::task::spawn_blocking(move || -> Result<(PreparedObservation, Vec<tokiyofall_core::AxElement>)> {
            let frame = plat_cap.capture_screen()?;
            let elements = plat_cap.extract_ax_tree(60)?;
            let obs = prepare_observation(
                &frame,
                &elements,
                &cfg_vis,
                &safety_cap,
                include_image,
                cfg_vis.som_enabled,
                None,
            )?;
            Ok((obs, elements))
        })
        .await
        .map_err(|e| anyhow!("capture task failed: {}", e))??;
        cached_elements = elements;
        if endpoint.supports_vision {
            if let (Some(b64), Some(mime)) = (obs.image_base64, obs.mime_type) {
                image = Some((b64, mime));
            }
        }
        format!(
            "You are TokiyoFall, a real-time macOS computer-use voice assistant.\n\
If the user asks you to ACT on screen (click, type, open, hotkey, scroll), respond with ONLY a JSON object:\n\
{{\"open_app\":\"optional app name\",\"steps\":[{{\"action\":\"click\",\"element_id\":1}},{{\"action\":\"type\",\"text\":\"hi\",\"submit\":true}},{{\"action\":\"hotkey\",\"keys\":[\"cmd\",\"l\"]}},{{\"action\":\"scroll\",\"x\":700,\"y\":450,\"dx\":0,\"dy\":-300}}],\"say\":\"Short 1-sentence confirmation\"}}\n\
Each step supports: click (`element_id` or `x`,`y`), type (`text`,`element_id` optional,`submit`), hotkey (`keys`), scroll (`x`,`y`,`dx`,`dy`).\n\
If it's purely a visual question (no UI action needed), reply in 1-2 crisp sentences of plain text (or JSON with `say` only).\n\
Current window: {} ({})\nInteractive AX elements:\n{}",
            obs.window.app_name, obs.window.title, obs.ax_legend
        )
    } else {
        "You are TokiyoFall, a fast, precise macOS assistant. Answer the user's question directly in 1-2 crisp sentences.".to_string()
    };
    if !session_history.is_empty() {
        system.push_str("\n\n");
        system.push_str(session_history);
    }
    let image_ref = image
        .as_ref()
        .map(|(b64, mime)| (b64.as_str(), mime.as_str()));
    let raw_reply = call_compat_chat(endpoint, &system, goal, image_ref).await?;
    let trimmed = raw_reply.trim();
    if trimmed.is_empty() {
        bail!("{} returned an empty reply", endpoint.name);
    }

    if needs_screen {
        if let Some(plan) = parse_compat_action_plan(trimmed) {
            sink.on_state("acting", "compat", &endpoint.name, goal);
            if let Some(app) = &plan.open_app {
                let t = app.trim();
                if !t.is_empty() {
                    platform.open_app(t)?;
                    tokio::time::sleep(Duration::from_millis(220)).await;
                }
            }
            if !plan.steps.is_empty() {
                let engine = DesktopToolEngine::new(
                    platform.clone(),
                    cfg.clone(),
                    overlay.clone(),
                    confirm.clone(),
                    Some(audit.clone()),
                    aborted.clone(),
                );
                engine.attach_input_guard(guard.clone());
                engine.seed_cached_elements(cached_elements);
                let _ = engine.execute_batch(plan.steps, false).await?;
            }
            if let Some(say) = plan.say {
                let s = say.trim().to_string();
                if !s.is_empty() {
                    return Ok(s);
                }
            }
            return Ok("Done.".to_string());
        }
    }

    Ok(trimmed.to_string())
}

fn format_route_error(
    agy: &AgyProbe,
    oc: &OpenCodeProbe,
    compat: &Option<Vec<CompatEndpoint>>,
    errors: &[String],
) -> String {
    let mut msg = String::from("No free provider route could complete the request. ");
    msg.push_str(&format!(
        "agy: installed={} quota_left={:?}; opencode: installed={} authenticated={}; ",
        agy.installed,
        agy.quota.as_ref().and_then(|q| q.min_remaining),
        oc.installed,
        oc.authenticated
    ));
    match compat {
        Some(list) if !list.is_empty() => {
            msg.push_str(&format!(
                "compat endpoints tried: {}",
                list.iter()
                    .map(|e| e.name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        _ => {
            msg.push_str(
                "no compat fallback endpoints configured (set OPENROUTER_API_KEY / GEMINI_API_KEY / GROQ_API_KEY / OPENCODE_API_KEY / ANTHROPIC_API_KEY, or run a local Ollama model)",
            );
        }
    }
    if !errors.is_empty() {
        msg.push_str(&format!(". Errors: {}", errors.join(" | ")));
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_keys_normalize_safely() {
        assert_eq!(normalize_session_key(None), "default");
        assert_eq!(normalize_session_key(Some("   ")), "default");
        assert_eq!(normalize_session_key(Some(" chat-123 ")), "chat-123");
        let long = "x".repeat(200);
        assert_eq!(normalize_session_key(Some(&long)).len(), 96);
    }

    #[test]
    fn compat_action_plan_parses_raw_and_fenced_json() {
        let fenced = "```json\n{\"open_app\":\"Safari\",\"steps\":[{\"action\":\"click\",\"element_id\":3}],\"say\":\"Clicking Search.\"}\n```";
        let plan = parse_compat_action_plan(fenced).unwrap();
        assert_eq!(plan.open_app.as_deref(), Some("Safari"));
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.say.as_deref(), Some("Clicking Search."));
    }

    #[test]
    fn goal_screen_heuristics_split_actions_from_plain_questions() {
        assert!(goal_needs_screen("Open Safari and search for rust"));
        assert!(goal_needs_screen("click the save button"));
        assert!(goal_needs_screen("what is on my screen right now?"));
        assert!(goal_needs_screen("reply to mom that I'll be late"));
        assert!(goal_needs_screen("turn up the volume"));
        assert!(!goal_needs_screen("what did I just ask you?"));
        assert!(!goal_needs_screen("explain how quicksort works"));
        assert!(!goal_needs_screen("calculate 17 * 23"));
        assert!(!goal_needs_screen("what is the capital of France?"));
        assert!(!goal_needs_screen("Reply with exactly: alpha"));
        assert!(!goal_needs_screen(
            "What single word did I ask you to reply with in this conversation?"
        ));
        assert!(!goal_needs_screen("Tell me a joke"));
        assert!(goal_needs_screen("What's this?"));
        assert!(goal_needs_screen("summarize this"));
    }
}
