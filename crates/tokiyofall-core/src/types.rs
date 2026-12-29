use serde::{Deserialize, Serialize};

/// Logical display point coordinates (1:1 with OS logical points, independent of Retina scale).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn distance_to(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }
}

/// Logical display rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn center(self) -> Point {
        Point {
            x: self.x + self.width / 2.0,
            y: self.y + self.height / 2.0,
        }
    }

    pub fn is_valid(self) -> bool {
        self.width > 1.0 && self.height > 1.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub logical_width: u32,
    pub logical_height: u32,
    pub backing_scale: f32,
}

impl Default for DisplayInfo {
    fn default() -> Self {
        Self {
            logical_width: 1440,
            logical_height: 900,
            backing_scale: 2.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub app_name: String,
    pub bundle_id: String,
    pub title: String,
    pub pid: i32,
}

impl Default for WindowInfo {
    fn default() -> Self {
        Self {
            app_name: "Unknown".to_string(),
            bundle_id: String::new(),
            title: String::new(),
            pid: 0,
        }
    }
}

/// Accessibility element extracted from the OS UI tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxElement {
    pub id: u32,
    pub role: String,
    pub label: String,
    pub value: Option<String>,
    pub bounds: Rect,
    pub is_secure: bool,
    pub is_focused: bool,
}

impl AxElement {
    pub fn format_compact(&self) -> String {
        let c = self.bounds.center();
        let label = if self.label.is_empty() {
            self.value.as_deref().unwrap_or("")
        } else {
            self.label.as_str()
        };
        let sanitized: String = label.chars().take(48).collect();
        format!(
            "[{}] {} {:?} @({:.0},{:.0})",
            self.id, self.role, sanitized, c.x, c.y
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl Default for MouseButton {
    fn default() -> Self {
        Self::Left
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorSpeed {
    Instant,
    Fast,
    Normal,
    Slow,
}

impl Default for CursorSpeed {
    fn default() -> Self {
        Self::Fast
    }
}

impl CursorSpeed {
    pub fn move_duration_ms(self) -> u64 {
        match self {
            Self::Instant => 0,
            Self::Fast => 90,
            Self::Normal => 220,
            Self::Slow => 450,
        }
    }
}

/// Target can reference a Set-of-Marks element ID or explicit logical coordinates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetRef {
    pub element_id: Option<u32>,
    pub x: Option<f32>,
    pub y: Option<f32>,
}

/// Deterministic desktop action primitive used by single tools and `desktop_run_steps`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Step {
    Click {
        #[serde(default)]
        element_id: Option<u32>,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    Type {
        text: String,
        #[serde(default)]
        element_id: Option<u32>,
        #[serde(default)]
        submit: bool,
    },
    Hotkey {
        keys: Vec<String>,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    WaitSettle {
        #[serde(default = "default_settle_ms")]
        timeout_ms: u64,
    },
    Sleep {
        ms: u64,
    },
}

fn default_click_count() -> u8 {
    1
}

fn default_settle_ms() -> u64 {
    1200
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    Agy,
    OpenCode,
    LocalFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Idle,
    Running,
    PausedByUser,
    AwaitingConfirmation,
    Aborted,
}
