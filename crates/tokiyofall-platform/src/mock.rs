use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use async_trait::async_trait;
use image::{Rgba, RgbaImage};
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokiyofall_core::{AxElement, CursorSpeed, DisplayInfo, MouseButton, Point, Rect, WindowInfo};

use crate::{InputGuardHandle, PermissionStatus, PlatformBackend, ScreenFrame, TakeoverEvent};

#[derive(Debug, Clone)]
pub enum RecordedAction {
    Move(Point),
    Click {
        at: Point,
        button: MouseButton,
        count: u8,
    },
    Type(String),
    Hotkey(Vec<String>),
    Scroll {
        at: Point,
        dx: f32,
        dy: f32,
    },
    OpenApp(String),
}

pub struct MockGuard {
    tx: broadcast::Sender<TakeoverEvent>,
    active: AtomicBool,
}

impl Default for MockGuard {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(16);
        Self {
            tx,
            active: AtomicBool::new(true),
        }
    }
}

impl MockGuard {
    pub fn emit(&self, ev: TakeoverEvent) {
        let _ = self.tx.send(ev);
    }
}

impl InputGuardHandle for MockGuard {
    fn subscribe(&self) -> broadcast::Receiver<TakeoverEvent> {
        self.tx.subscribe()
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }
}

pub struct MockPlatform {
    pub display: DisplayInfo,
    pub window: Mutex<WindowInfo>,
    pub elements: Mutex<Vec<AxElement>>,
    pub frame: Mutex<RgbaImage>,
    pub actions: Mutex<Vec<RecordedAction>>,
    pub guard: Arc<MockGuard>,
}

impl Default for MockPlatform {
    fn default() -> Self {
        let mut img = RgbaImage::from_pixel(1280, 800, Rgba([24, 28, 36, 255]));
        // Draw a distinct bright button region for vision tests
        for y in 100..140 {
            for x in 200..340 {
                img.put_pixel(x, y, Rgba([64, 156, 255, 255]));
            }
        }
        Self {
            display: DisplayInfo {
                logical_width: 1280,
                logical_height: 800,
                backing_scale: 1.0,
            },
            window: Mutex::new(WindowInfo {
                app_name: "Safari".into(),
                bundle_id: "com.apple.Safari".into(),
                title: "Start Page".into(),
                pid: 4242,
            }),
            elements: Mutex::new(vec![
                AxElement {
                    id: 1,
                    role: "AXButton".into(),
                    label: "Search".into(),
                    value: None,
                    bounds: Rect::new(200.0, 100.0, 140.0, 40.0),
                    is_secure: false,
                    is_focused: false,
                },
                AxElement {
                    id: 2,
                    role: "AXSecureTextField".into(),
                    label: "Password".into(),
                    value: Some("secret".into()),
                    bounds: Rect::new(200.0, 200.0, 240.0, 32.0),
                    is_secure: true,
                    is_focused: false,
                },
            ]),
            frame: Mutex::new(img),
            actions: Mutex::new(Vec::new()),
            guard: Arc::new(MockGuard::default()),
        }
    }
}

#[async_trait]
impl PlatformBackend for MockPlatform {
    fn check_permissions(&self) -> PermissionStatus {
        PermissionStatus {
            screen_recording: true,
            accessibility: true,
            notes: vec!["mock platform active".into()],
        }
    }

    fn display_info(&self) -> Result<DisplayInfo> {
        Ok(self.display.clone())
    }

    fn capture_screen(&self) -> Result<ScreenFrame> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Ok(ScreenFrame {
            image: self.frame.lock().clone(),
            display: self.display.clone(),
            window: self.window.lock().clone(),
            captured_at_ms: now,
        })
    }

    fn active_window(&self) -> Result<WindowInfo> {
        Ok(self.window.lock().clone())
    }

    fn extract_ax_tree(&self, max_elements: usize) -> Result<Vec<AxElement>> {
        let els = self.elements.lock();
        Ok(els.iter().take(max_elements).cloned().collect())
    }

    async fn move_cursor(&self, to: Point, _speed: CursorSpeed) -> Result<()> {
        self.actions.lock().push(RecordedAction::Move(to));
        Ok(())
    }

    async fn click(
        &self,
        at: Point,
        button: MouseButton,
        count: u8,
        _speed: CursorSpeed,
    ) -> Result<()> {
        self.actions
            .lock()
            .push(RecordedAction::Click { at, button, count });
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        self.actions.lock().push(RecordedAction::Type(text.into()));
        Ok(())
    }

    async fn press_hotkey(&self, keys: &[String]) -> Result<()> {
        self.actions
            .lock()
            .push(RecordedAction::Hotkey(keys.to_vec()));
        Ok(())
    }

    async fn scroll(&self, at: Point, dx: f32, dy: f32) -> Result<()> {
        self.actions
            .lock()
            .push(RecordedAction::Scroll { at, dx, dy });
        Ok(())
    }

    fn open_app(&self, app_name: &str) -> Result<()> {
        self.actions
            .lock()
            .push(RecordedAction::OpenApp(app_name.into()));
        Ok(())
    }

    fn start_input_guard(
        &self,
        _takeover_px: f32,
        _double_esc_ms: u64,
    ) -> Result<Arc<dyn InputGuardHandle>> {
        Ok(self.guard.clone())
    }
}
