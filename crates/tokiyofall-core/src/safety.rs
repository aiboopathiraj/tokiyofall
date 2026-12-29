use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::SafetyConfig;
use crate::types::{AxElement, ProviderKind, Step, WindowInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Safe,
    Medium,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskAssessment {
    pub level: RiskLevel,
    pub reason: Option<String>,
    pub requires_confirmation: bool,
}

pub struct SafetyPolicy {
    config: SafetyConfig,
}

impl SafetyPolicy {
    pub fn new(config: SafetyConfig) -> Self {
        Self { config }
    }

    pub fn is_blocked_window(&self, window: &WindowInfo) -> bool {
        let bundle = window.bundle_id.to_ascii_lowercase();
        self.config
            .blocked_bundle_ids
            .iter()
            .any(|b| bundle == b.to_ascii_lowercase() || bundle.starts_with(&b.to_ascii_lowercase()))
    }

    pub fn assess_step(&self, step: &Step, target_element: Option<&AxElement>, window: &WindowInfo) -> RiskAssessment {
        if self.is_blocked_window(window) {
            return RiskAssessment {
                level: RiskLevel::High,
                reason: Some(format!("Window belongs to protected app '{}'", window.bundle_id)),
                requires_confirmation: true,
            };
        }

        let mut haystack = String::new();
        match step {
            Step::Type { text, .. } => {
                haystack.push_str(text);
            }
            Step::Hotkey { keys } => {
                let joined = keys.join("+").to_ascii_lowercase();
                if joined.contains("q") && (joined.contains("cmd") || joined.contains("command")) {
                    return RiskAssessment {
                        level: RiskLevel::Medium,
                        reason: Some(format!("Application quit hotkey: {}", joined)),
                        requires_confirmation: self.config.confirm_high_risk,
                    };
                }
            }
            Step::Click { .. } => {}
            Step::Scroll { .. } | Step::WaitSettle { .. } | Step::Sleep { .. } => {
                return RiskAssessment {
                    level: RiskLevel::Safe,
                    reason: None,
                    requires_confirmation: false,
                };
            }
        }

        if let Some(el) = target_element {
            if el.is_secure {
                return RiskAssessment {
                    level: RiskLevel::High,
                    reason: Some("Target element is a secure/password field".to_string()),
                    requires_confirmation: true,
                };
            }
            haystack.push(' ');
            haystack.push_str(&el.label);
            if let Some(v) = &el.value {
                haystack.push(' ');
                haystack.push_str(v);
            }
        }

        let lower = haystack.to_ascii_lowercase();
        for kw in &self.config.risky_keywords {
            let kw_lower = kw.to_ascii_lowercase();
            if lower.contains(&kw_lower) {
                return RiskAssessment {
                    level: RiskLevel::High,
                    reason: Some(format!("Matched high-risk action keyword '{}'", kw)),
                    requires_confirmation: self.config.confirm_high_risk,
                };
            }
        }

        RiskAssessment {
            level: RiskLevel::Safe,
            reason: None,
            requires_confirmation: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp: DateTime<Utc>,
    pub session_id: String,
    pub provider: Option<ProviderKind>,
    pub model: Option<String>,
    pub event: String,
    pub detail: serde_json::Value,
}

pub struct AuditLogger {
    path: PathBuf,
    session_id: String,
}

impl AuditLogger {
    pub fn new(base_dir: PathBuf, session_id: impl Into<String>) -> Result<Self> {
        let session_id = session_id.into();
        let dir = base_dir.join("sessions").join(&session_id);
        fs::create_dir_all(&dir)?;
        Ok(Self {
            path: dir.join("events.jsonl"),
            session_id,
        })
    }

    pub fn log(
        &self,
        provider: Option<ProviderKind>,
        model: Option<&str>,
        event: impl Into<String>,
        detail: serde_json::Value,
    ) -> Result<()> {
        let entry = AuditEntry {
            timestamp: Utc::now(),
            session_id: self.session_id.clone(),
            provider,
            model: model.map(str::to_string),
            event: event.into(),
            detail,
        };
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(f, "{}", serde_json::to_string(&entry)?)?;
        Ok(())
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TokiyoConfig;
    use crate::types::Rect;

    #[test]
    fn risky_keywords_and_blocked_apps_trigger_confirmation() {
        let cfg = TokiyoConfig::default();
        let policy = SafetyPolicy::new(cfg.safety);

        let safe_win = WindowInfo {
            app_name: "Safari".into(),
            bundle_id: "com.apple.Safari".into(),
            title: "Docs".into(),
            pid: 100,
        };

        let safe_click = Step::Click {
            element_id: Some(1),
            x: None,
            y: None,
            button: Default::default(),
            count: 1,
        };
        let el_ok = AxElement {
            id: 1,
            role: "AXButton".into(),
            label: "Search".into(),
            value: None,
            bounds: Rect::new(10.0, 10.0, 50.0, 24.0),
            is_secure: false,
            is_focused: false,
        };
        assert!(!policy.assess_step(&safe_click, Some(&el_ok), &safe_win).requires_confirmation);

        let el_danger = AxElement {
            label: "Empty Trash".into(),
            ..el_ok.clone()
        };
        let assessed = policy.assess_step(&safe_click, Some(&el_danger), &safe_win);
        assert_eq!(assessed.level, RiskLevel::High);
        assert!(assessed.requires_confirmation);

        let blocked_win = WindowInfo {
            app_name: "1Password".into(),
            bundle_id: "com.1password.1password".into(),
            title: "Vault".into(),
            pid: 101,
        };
        assert!(policy.is_blocked_window(&blocked_win));
        assert!(policy.assess_step(&safe_click, Some(&el_ok), &blocked_win).requires_confirmation);
    }
}
