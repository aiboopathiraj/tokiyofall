pub mod mock;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

pub mod windows_support;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use image::RgbaImage;
use tokio::sync::broadcast;
use tokiyofall_core::{AxElement, CursorSpeed, DisplayInfo, MouseButton, Point, WindowInfo};

#[derive(Debug, Clone)]
pub struct ScreenFrame {
    pub image: RgbaImage,
    pub display: DisplayInfo,
    pub window: WindowInfo,
    pub captured_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct PermissionStatus {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeoverEvent {
    PhysicalMouse,
    PhysicalKeyboard,
    EmergencyStop,
}

pub trait InputGuardHandle: Send + Sync {
    fn subscribe(&self) -> broadcast::Receiver<TakeoverEvent>;
    fn is_active(&self) -> bool;
    /// Arms/disarms mouse & keyboard takeover events (EmergencyStop Double-Esc
    /// always stays armed). Arm only while injecting desktop input so trackpad
    /// movement during cloud LLM thinking never aborts a pending command.
    fn set_armed(&self, _armed: bool) {}
}

#[async_trait]
pub trait PlatformBackend: Send + Sync {
    fn check_permissions(&self) -> PermissionStatus;
    fn display_info(&self) -> Result<DisplayInfo>;
    fn capture_screen(&self) -> Result<ScreenFrame>;
    /// Fast low-res frame for visual settle diff polling (defaults to full capture).
    fn capture_settle_frame(&self) -> Result<ScreenFrame> {
        self.capture_screen()
    }
    fn active_window(&self) -> Result<WindowInfo>;
    fn extract_ax_tree(&self, max_elements: usize) -> Result<Vec<AxElement>>;
    async fn move_cursor(&self, to: Point, speed: CursorSpeed) -> Result<()>;
    async fn click(&self, at: Point, button: MouseButton, count: u8, speed: CursorSpeed) -> Result<()>;
    async fn type_text(&self, text: &str) -> Result<()>;
    async fn press_hotkey(&self, keys: &[String]) -> Result<()>;
    async fn scroll(&self, at: Point, dx: f32, dy: f32) -> Result<()>;
    fn open_app(&self, app_name: &str) -> Result<()>;
    fn start_input_guard(
        &self,
        takeover_px: f32,
        double_esc_ms: u64,
    ) -> Result<Arc<dyn InputGuardHandle>>;
}

pub fn default_platform() -> Arc<dyn PlatformBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacPlatform::new())
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsPlatform::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Arc::new(mock::MockPlatform::default())
    }
}
