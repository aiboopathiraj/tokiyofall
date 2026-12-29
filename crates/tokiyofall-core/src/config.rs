use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::types::CursorSpeed;

const EMBEDDED_DEFAULT_TOML: &str = include_str!("../../../config/default.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutingMode {
    Hybrid,
    AgyFirst,
    OpenCodeFirst,
}

impl Default for RoutingMode {
    fn default() -> Self {
        Self::Hybrid
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokiyoConfig {
    pub providers: ProvidersConfig,
    pub vision: VisionConfig,
    pub safety: SafetyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub routing_mode: RoutingMode,
    #[serde(default = "default_true")]
    pub warm_processes: bool,
    #[serde(default = "default_cooldown")]
    pub model_cooldown_secs: u64,
    #[serde(default = "default_true")]
    pub prefer_zero_retention: bool,
    #[serde(default)]
    pub local_fallback_url: String,
    #[serde(default)]
    pub local_fallback_model: String,
    pub agy: AgyConfig,
    pub opencode: OpenCodeConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyConfig {
    #[serde(default = "default_agy_bin")]
    pub binary: String,
    #[serde(default = "default_agy_model")]
    pub default_model: String,
    #[serde(default = "default_agy_fallback")]
    pub fallback_model: String,
    #[serde(default = "default_low")]
    pub routine_effort: String,
    #[serde(default = "default_high")]
    pub planner_effort: String,
    #[serde(default)]
    pub sandbox: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeConfig {
    #[serde(default = "default_opencode_bin")]
    pub binary: String,
    #[serde(default = "default_serve_url")]
    pub serve_url: String,
    #[serde(default)]
    pub vision_pool: Vec<String>,
    #[serde(default)]
    pub text_pool: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisionConfig {
    #[serde(default = "default_max_w")]
    pub max_width: u32,
    #[serde(default = "default_max_h")]
    pub max_height: u32,
    #[serde(default = "default_img_fmt")]
    pub image_format: String,
    #[serde(default = "default_quality")]
    pub jpeg_quality: u8,
    #[serde(default = "default_roi")]
    pub roi_size: u32,
    #[serde(default = "default_poll")]
    pub settle_poll_ms: u64,
    #[serde(default = "default_timeout")]
    pub settle_timeout_ms: u64,
    #[serde(default = "default_diff_thresh")]
    pub diff_threshold: u32,
    #[serde(default = "default_true")]
    pub som_enabled: bool,
    #[serde(default = "default_max_hist_imgs")]
    pub max_history_images: usize,
    #[serde(default = "default_rollover")]
    pub session_rollover_turns: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyConfig {
    #[serde(default = "default_takeover_px")]
    pub human_takeover_px: f32,
    #[serde(default = "default_esc_ms")]
    pub double_esc_window_ms: u64,
    #[serde(default)]
    pub cursor_speed: CursorSpeed,
    #[serde(default = "default_true")]
    pub confirm_high_risk: bool,
    #[serde(default = "default_true")]
    pub redact_secure_fields: bool,
    #[serde(default)]
    pub blocked_bundle_ids: Vec<String>,
    #[serde(default)]
    pub risky_keywords: Vec<String>,
}

impl Default for TokiyoConfig {
    fn default() -> Self {
        toml::from_str(EMBEDDED_DEFAULT_TOML)
            .expect("embedded config/default.toml must always be valid TOML")
    }
}

impl TokiyoConfig {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        toml::from_str(&content)
            .with_context(|| format!("failed to parse TOML config at {}", path.display()))
    }

    pub fn load_or_default(explicit_path: Option<&Path>) -> Result<Self> {
        if let Some(p) = explicit_path {
            return Self::load_from_path(p);
        }
        if let Some(user_path) = Self::default_user_config_path() {
            if user_path.exists() {
                return Self::load_from_path(&user_path);
            }
        }
        let local_default = Path::new("config/default.toml");
        if local_default.exists() {
            return Self::load_from_path(local_default);
        }
        Ok(Self::default())
    }

    pub fn default_user_config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("tokiyofall").join("config.toml"))
    }

    pub fn data_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("tokiyofall")
    }
}

fn default_true() -> bool {
    true
}
fn default_cooldown() -> u64 {
    900
}
fn default_agy_bin() -> String {
    "agy".to_string()
}
fn default_agy_model() -> String {
    "gemini-helium".to_string()
}
fn default_agy_fallback() -> String {
    "gemini-hydrogen".to_string()
}
fn default_low() -> String {
    "low".to_string()
}
fn default_high() -> String {
    "high".to_string()
}
fn default_opencode_bin() -> String {
    "opencode".to_string()
}
fn default_serve_url() -> String {
    "http://127.0.0.1:4096".to_string()
}
fn default_max_w() -> u32 {
    1280
}
fn default_max_h() -> u32 {
    800
}
fn default_img_fmt() -> String {
    "jpeg".to_string()
}
fn default_quality() -> u8 {
    75
}
fn default_roi() -> u32 {
    512
}
fn default_poll() -> u64 {
    45
}
fn default_timeout() -> u64 {
    550
}
fn default_diff_thresh() -> u32 {
    4
}
fn default_max_hist_imgs() -> usize {
    2
}
fn default_rollover() -> usize {
    18
}
fn default_takeover_px() -> f32 {
    18.0
}
fn default_esc_ms() -> u64 {
    600
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_loads_and_has_dual_providers() {
        let cfg = TokiyoConfig::default();
        assert_eq!(cfg.providers.routing_mode, RoutingMode::Hybrid);
        assert_eq!(cfg.providers.agy.default_model, "gemini-helium");
        assert!(!cfg.providers.opencode.vision_pool.is_empty());
        assert!(!cfg.providers.opencode.text_pool.is_empty());
        assert!(cfg.safety.confirm_high_risk);
    }
}
