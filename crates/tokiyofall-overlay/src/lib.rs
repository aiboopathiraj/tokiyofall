use std::sync::Arc;

use parking_lot_stub::*;
use tokiyofall_core::{Point, Rect, RunState};

#[derive(Debug, Clone)]
pub struct HudStatus {
    pub state: RunState,
    pub provider: String,
    pub model: String,
    pub caption: String,
}

/// Abstracts the click-through overlay + floating command pill so CLI/tests run
/// cleanly headless while desktop daemon renders visual reticles and highlights.
pub trait OverlayController: Send + Sync {
    fn show_highlight(&self, rect: Rect, label: &str, duration_ms: u64);
    fn show_click_ripple(&self, at: Point, label: &str);
    fn update_status(&self, status: HudStatus);
    fn clear(&self);
}

#[derive(Default)]
pub struct TerminalOverlay {
    last_status: Mutex<Option<HudStatus>>,
}

impl TerminalOverlay {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn last_status(&self) -> Option<HudStatus> {
        self.last_status.lock().clone()
    }
}

impl OverlayController for TerminalOverlay {
    fn show_highlight(&self, rect: Rect, label: &str, _duration_ms: u64) {
        tracing::info!(
            x = rect.x,
            y = rect.y,
            w = rect.width,
            h = rect.height,
            "[HUD highlight] {}",
            label
        );
    }

    fn show_click_ripple(&self, at: Point, label: &str) {
        tracing::info!(x = at.x, y = at.y, "[HUD click] {}", label);
    }

    fn update_status(&self, status: HudStatus) {
        tracing::info!(
            state = ?status.state,
            provider = %status.provider,
            model = %status.model,
            "[HUD] {}",
            status.caption
        );
        *self.last_status.lock() = Some(status);
    }

    fn clear(&self) {
        tracing::debug!("[HUD] cleared");
    }
}

mod parking_lot_stub {
    pub use std::sync::{Mutex as StdMutex, MutexGuard};
    #[derive(Default)]
    pub struct Mutex<T>(StdMutex<T>);
    impl<T> Mutex<T> {
        pub fn lock(&self) -> MutexGuard<'_, T> {
            self.0.lock().expect("hud mutex poisoned")
        }
    }
}
