use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokiyofall_core::config::{ProvidersConfig, RoutingMode};
use tokiyofall_core::ProviderKind;

use crate::agy::AgyQuotaSummary;

/// Sentinel telling the OpenCode runtime to use whatever default model the user
/// configured in `opencode`, rather than forcing an external model override.
pub const OPENCODE_DEFAULT_MODEL: &str = "opencode/default";

pub fn is_likely_vision_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower == OPENCODE_DEFAULT_MODEL
        || lower.contains("vl")
        || lower.contains("vision")
        || lower.contains("llava")
        || lower.contains("gemini")
        || lower.contains("claude")
        || lower.contains("4o")
        || lower.contains("gpt-4.1")
        || lower.contains("gpt-5")
        || lower.contains("scout")
        || lower.contains("mimo")
        || lower.contains("hy4")
        || lower.contains("nemotron")
        || lower.contains("pixtral")
}

fn is_preferred_fast_or_free(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower.contains("free")
        || lower.contains("flash")
        || lower.contains("mini")
        || lower.contains("nano")
        || lower.contains("lite")
        || lower.contains("haiku")
        || lower.contains("scout")
        || lower.contains("big-pickle")
        || lower.contains("deepseek")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskTier {
    /// Tier 0 handled locally in Rust without calling any provider.
    Tier0LocalReflex,
    /// Tier 1 routine UI action (low thinking effort / direct fast endpoint).
    Tier1FastActor,
    /// Tier 2 complex planning or multi-failure recovery (higher thinking effort).
    Tier2DeepPlanner,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSlot {
    pub provider: ProviderKind,
    pub model: String,
    pub supports_vision: bool,
    pub zero_retention: bool,
}

#[derive(Debug, Clone)]
pub struct RouterSelection {
    pub slot: ModelSlot,
    pub effort: &'static str,
    pub tier: TaskTier,
}

/// Stateful multi-provider quota router with per-model cooldown circuit breaking,
/// quota-aware deprioritization and hybrid vision/text task splitting.
///
/// Quota exhaustion never permanently disables a provider: exhausted providers are
/// demoted behind healthy ones (`deprioritized`) so the assistant keeps working on
/// other free routes, then automatically returns to the front once quota recovers.
pub struct ProviderRouter {
    config: ProvidersConfig,
    agy_available: bool,
    opencode_available: bool,
    base_vision_pool: Vec<ModelSlot>,
    base_text_pool: Vec<ModelSlot>,
    vision_pool: Vec<ModelSlot>,
    text_pool: Vec<ModelSlot>,
    cooldowns: HashMap<String, Instant>,
    consecutive_failures: u32,
    agy_deprioritized: bool,
    agy_low_quota: bool,
}

impl ProviderRouter {
    pub fn new(
        config: ProvidersConfig,
        agy_available: bool,
        opencode_available: bool,
    ) -> Self {
        let mut base_vision_pool = Vec::new();
        let mut base_text_pool = Vec::new();

        let agy_default = ModelSlot {
            provider: ProviderKind::Agy,
            model: config.agy.default_model.clone(),
            supports_vision: true,
            zero_retention: true,
        };
        let agy_fallback = ModelSlot {
            provider: ProviderKind::Agy,
            model: config.agy.fallback_model.clone(),
            supports_vision: true,
            zero_retention: true,
        };

        let oc_vision: Vec<ModelSlot> = config
            .opencode
            .vision_pool
            .iter()
            .map(|m| ModelSlot {
                provider: ProviderKind::OpenCode,
                model: m.clone(),
                supports_vision: true,
                zero_retention: is_known_zero_retention(m),
            })
            .collect();

        let oc_text: Vec<ModelSlot> = config
            .opencode
            .text_pool
            .iter()
            .map(|m| ModelSlot {
                provider: ProviderKind::OpenCode,
                model: m.clone(),
                supports_vision: false,
                zero_retention: is_known_zero_retention(m),
            })
            .collect();

        match config.routing_mode {
            RoutingMode::Hybrid => {
                // Prefer agy Gemini Helium for vision, interleave OpenCode vision-free models,
                // and offload AX-only / text planning to OpenCode text-free models first.
                base_vision_pool.push(agy_default.clone());
                base_vision_pool.extend(oc_vision.clone());
                base_vision_pool.push(agy_fallback.clone());

                base_text_pool.extend(oc_text);
                base_text_pool.push(agy_default);
                base_text_pool.extend(oc_vision);
                base_text_pool.push(agy_fallback);
            }
            RoutingMode::AgyFirst => {
                base_vision_pool.push(agy_default.clone());
                base_vision_pool.push(agy_fallback.clone());
                base_vision_pool.extend(oc_vision.clone());

                base_text_pool.push(agy_default);
                base_text_pool.push(agy_fallback);
                base_text_pool.extend(oc_text);
            }
            RoutingMode::OpenCodeFirst => {
                base_vision_pool.extend(oc_vision.clone());
                base_vision_pool.push(agy_default.clone());
                base_vision_pool.push(agy_fallback.clone());

                base_text_pool.extend(oc_text);
                base_text_pool.extend(oc_vision);
                base_text_pool.push(agy_default);
                base_text_pool.push(agy_fallback);
            }
        }

        if config.prefer_zero_retention {
            // Stable-sort keeping zero-retention slots ahead within same preference
            base_vision_pool.sort_by_key(|s| !s.zero_retention);
            base_text_pool.sort_by_key(|s| !s.zero_retention);
        }

        let mut router = Self {
            config,
            agy_available,
            opencode_available,
            base_vision_pool,
            base_text_pool,
            vision_pool: Vec::new(),
            text_pool: Vec::new(),
            cooldowns: HashMap::new(),
            consecutive_failures: 0,
            agy_deprioritized: false,
            agy_low_quota: false,
        };
        if opencode_available {
            router.append_opencode_default_fallback();
        }
        router.rebuild_pools();
        router
    }

    fn append_opencode_default_fallback(&mut self) {
        let slot = ModelSlot {
            provider: ProviderKind::OpenCode,
            model: OPENCODE_DEFAULT_MODEL.to_string(),
            supports_vision: true,
            zero_retention: true,
        };
        if !self
            .base_vision_pool
            .iter()
            .any(|s| s.model == OPENCODE_DEFAULT_MODEL)
        {
            self.base_vision_pool.push(slot.clone());
        }
        if !self
            .base_text_pool
            .iter()
            .any(|s| s.model == OPENCODE_DEFAULT_MODEL)
        {
            self.base_text_pool.push(slot);
        }
    }

    /// Merges live models discovered from `opencode models` or ACP `session/new`.
    /// Verified configured models stay ahead; newly discovered fast/free models
    /// and OpenCode's native default (`opencode/default`) are prioritized ahead of
    /// unverified hardcoded defaults so authenticated providers never hit dead slugs.
    pub fn merge_discovered_opencode_models(
        &mut self,
        discovered: &[String],
        current_default: Option<&str>,
    ) {
        if !self.opencode_available {
            return;
        }
        let mut norm_discovered: Vec<String> = Vec::new();
        if let Some(cur) = current_default {
            let t = cur.trim();
            if !t.is_empty() {
                norm_discovered.push(t.to_string());
            }
        }
        for m in discovered {
            let t = m.trim();
            if !t.is_empty() && !norm_discovered.iter().any(|x| x == t) {
                norm_discovered.push(t.to_string());
            }
        }
        if norm_discovered.is_empty() {
            self.append_opencode_default_fallback();
            self.rebuild_pools();
            return;
        }

        let refine_pool = |pool: &mut Vec<ModelSlot>, vision_mode: bool| {
            let non_oc: Vec<ModelSlot> = pool
                .iter()
                .filter(|s| s.provider != ProviderKind::OpenCode)
                .cloned()
                .collect();
            let existing_oc: Vec<ModelSlot> = pool
                .iter()
                .filter(|s| s.provider == ProviderKind::OpenCode && s.model != OPENCODE_DEFAULT_MODEL)
                .cloned()
                .collect();

            // 1. Existing configured models that are verified present
            let mut verified_oc: Vec<ModelSlot> = existing_oc
                .iter()
                .filter(|s| norm_discovered.iter().any(|d| d == &s.model))
                .cloned()
                .collect();

            // 2. Discovered models not already listed, fast/free first, filtering by vision capability
            let mut extra_fast: Vec<ModelSlot> = Vec::new();
            let mut extra_other: Vec<ModelSlot> = Vec::new();
            for m in &norm_discovered {
                if verified_oc.iter().any(|s| &s.model == m) {
                    continue;
                }
                let is_vis = is_likely_vision_model(m);
                if vision_mode && !is_vis {
                    continue;
                }
                let slot = ModelSlot {
                    provider: ProviderKind::OpenCode,
                    model: m.clone(),
                    supports_vision: is_vis,
                    zero_retention: is_known_zero_retention(m),
                };
                if current_default == Some(m.as_str()) || is_preferred_fast_or_free(m) {
                    extra_fast.push(slot);
                } else {
                    extra_other.push(slot);
                }
            }
            if !vision_mode {
                // Keep non-vision text models ahead of heavy multimodal ones when vision isn't needed
                extra_fast.sort_by_key(|s| s.supports_vision);
            }

            let unverified_oc: Vec<ModelSlot> = existing_oc
                .into_iter()
                .filter(|s| !norm_discovered.iter().any(|d| d == &s.model))
                .collect();

            let mut new_oc = Vec::new();
            new_oc.append(&mut verified_oc);
            new_oc.append(&mut extra_fast);
            new_oc.push(ModelSlot {
                provider: ProviderKind::OpenCode,
                model: OPENCODE_DEFAULT_MODEL.to_string(),
                supports_vision: true,
                zero_retention: true,
            });
            new_oc.append(&mut extra_other);
            new_oc.extend(unverified_oc);

            // Reassemble: keep non-OpenCode relative position vs OpenCode depending on RoutingMode
            let mut combined = Vec::with_capacity(non_oc.len() + new_oc.len());
            if matches!(self.config.routing_mode, RoutingMode::OpenCodeFirst) {
                combined.extend(new_oc);
                combined.extend(non_oc);
            } else {
                // Insert OpenCode group right where the first OpenCode slot previously sat
                let first_oc_idx = pool
                    .iter()
                    .position(|s| s.provider == ProviderKind::OpenCode)
                    .unwrap_or(pool.len());
                let mut before = Vec::new();
                let mut after = Vec::new();
                for (i, s) in pool.iter().enumerate() {
                    if s.provider != ProviderKind::OpenCode {
                        if i < first_oc_idx {
                            before.push(s.clone());
                        } else {
                            after.push(s.clone());
                        }
                    }
                }
                combined.extend(before);
                combined.extend(new_oc);
                combined.extend(after);
            }
            *pool = combined;
        };

        refine_pool(&mut self.base_vision_pool, true);
        refine_pool(&mut self.base_text_pool, false);
        self.rebuild_pools();
    }

    pub fn has_available_slot_for(&self, provider: ProviderKind, requires_vision: bool) -> bool {
        if !self.is_provider_enabled(provider) {
            return false;
        }
        let now = Instant::now();
        let pool = if requires_vision {
            &self.vision_pool
        } else {
            &self.text_pool
        };
        pool.iter().any(|s| {
            s.provider == provider && self.cooldowns.get(&s.model).is_none_or(|t| *t <= now)
        })
    }

    fn rebuild_pools(&mut self) {
        let prefer_non_agy = self.agy_low_quota || self.agy_deprioritized;
        self.vision_pool = ordered_pool(&self.base_vision_pool, prefer_non_agy);
        self.text_pool = ordered_pool(&self.base_text_pool, prefer_non_agy);
    }

    pub fn record_step_outcome(&mut self, succeeded: bool) {
        if succeeded {
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures += 1;
        }
    }

    pub fn current_tier(&self) -> TaskTier {
        if self.consecutive_failures >= 2 {
            TaskTier::Tier2DeepPlanner
        } else {
            TaskTier::Tier1FastActor
        }
    }

    pub fn select(&mut self, requires_vision: bool) -> Option<RouterSelection> {
        self.select_inner(requires_vision, false)
    }

    /// Last-resort selection that also considers deprioritized providers (for example
    /// `agy` whose quota was reported as exhausted but may have reset since).
    pub fn select_last_resort(&mut self, requires_vision: bool) -> Option<RouterSelection> {
        self.select_inner(requires_vision, true)
    }

    fn select_inner(
        &mut self,
        requires_vision: bool,
        allow_deprioritized_agy: bool,
    ) -> Option<RouterSelection> {
        let now = Instant::now();
        self.cooldowns.retain(|_, until| *until > now);

        let pool = if requires_vision {
            &self.vision_pool
        } else {
            &self.text_pool
        };

        let slot = pool
            .iter()
            .find(|s| {
                self.is_provider_enabled(s.provider)
                    && !(s.provider == ProviderKind::Agy
                        && self.agy_deprioritized
                        && !allow_deprioritized_agy)
                    && !self.cooldowns.contains_key(&s.model)
            })
            .cloned()?;

        let tier = self.current_tier();
        let effort = match tier {
            TaskTier::Tier2DeepPlanner => "high",
            _ => "low",
        };

        Some(RouterSelection { slot, effort, tier })
    }

    pub fn mark_rate_limited(&mut self, model: &str) {
        let until = Instant::now() + Duration::from_secs(self.config.model_cooldown_secs.max(5));
        self.cooldowns.insert(model.to_string(), until);
    }

    pub fn disable_provider(&mut self, provider: ProviderKind) {
        match provider {
            ProviderKind::Agy => self.agy_available = false,
            ProviderKind::OpenCode => self.opencode_available = false,
            ProviderKind::LocalFallback => {}
        }
    }

    /// True when `agy` quota was reported as exhausted and its slots are only used
    /// as a last resort (other providers and compat fallbacks are tried first).
    pub fn agy_deprioritized(&self) -> bool {
        self.agy_deprioritized
    }

    /// Preserves `agy` weekly/5h quota by automatically letting other providers take
    /// priority when `agy` drops below 15% remaining, and demoting it to last resort
    /// (without permanently disabling it) when it reaches 0%.
    pub fn apply_agy_quota(&mut self, quota: &AgyQuotaSummary) {
        let Some(min_rem) = quota.min_remaining else {
            return;
        };
        self.agy_low_quota = min_rem < 0.15;
        self.agy_deprioritized = min_rem <= 0.001;
        self.rebuild_pools();
    }

    fn is_provider_enabled(&self, p: ProviderKind) -> bool {
        match p {
            ProviderKind::Agy => self.agy_available,
            ProviderKind::OpenCode => self.opencode_available,
            ProviderKind::LocalFallback => !self.config.local_fallback_model.is_empty(),
        }
    }
}

fn ordered_pool(base: &[ModelSlot], prefer_non_agy: bool) -> Vec<ModelSlot> {
    let mut out = base.to_vec();
    if prefer_non_agy {
        // Stable partition: keep ordering within each group, move agy slots behind
        // every other provider.
        out.sort_by_key(|s| s.provider == ProviderKind::Agy);
    }
    out
}

fn is_known_zero_retention(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower.contains("deepseek") || lower.contains("hy4") || lower.contains("mimo")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokiyofall_core::TokiyoConfig;

    fn quota(min: f64) -> AgyQuotaSummary {
        AgyQuotaSummary {
            weekly_remaining: Some(min),
            five_hour_remaining: Some(1.0),
            min_remaining: Some(min),
        }
    }

    #[test]
    fn router_rotates_around_cooldowns_and_scales_effort() {
        let cfg = TokiyoConfig::default();
        let mut router = ProviderRouter::new(cfg.providers, true, true);

        // Hybrid vision starts with agy gemini-helium at low effort
        let s1 = router.select(true).unwrap();
        assert_eq!(s1.slot.provider, ProviderKind::Agy);
        assert_eq!(s1.slot.model, "gemini-helium");
        assert_eq!(s1.effort, "low");

        // Rate-limit helium -> instantly rotates to an opencode vision model
        router.mark_rate_limited("gemini-helium");
        let s2 = router.select(true).unwrap();
        assert_eq!(s2.slot.provider, ProviderKind::OpenCode);
        assert!(s2.slot.supports_vision);

        // Rate-limit that model -> rotates to the next available slot (never the same one)
        let first_oc = s2.slot.model.clone();
        router.mark_rate_limited(&first_oc);
        let s3 = router.select(true).unwrap();
        assert_ne!(s3.slot.model, first_oc);
        assert_ne!(s3.slot.model, "gemini-helium");

        // 2 consecutive step failures escalate effort to high
        router.record_step_outcome(false);
        router.record_step_outcome(false);
        let s4 = router.select(true).unwrap();
        assert_eq!(s4.effort, "high");
        assert_eq!(s4.tier, TaskTier::Tier2DeepPlanner);

        // Text-only / AX-delta turns prefer zero-retention opencode text pool in Hybrid mode
        let txt = router.select(false).unwrap();
        assert_eq!(txt.slot.provider, ProviderKind::OpenCode);
        assert!(!txt.slot.supports_vision);
    }

    #[test]
    fn low_agy_quota_prefers_opencode_automatically() {
        let cfg = TokiyoConfig::default();
        let mut router = ProviderRouter::new(cfg.providers, true, true);
        router.apply_agy_quota(&quota(0.08));
        let sel = router.select(true).unwrap();
        assert_eq!(sel.slot.provider, ProviderKind::OpenCode);
        let txt = router.select(false).unwrap();
        assert_eq!(txt.slot.provider, ProviderKind::OpenCode);
    }

    #[test]
    fn zero_agy_quota_demotes_instead_of_disabling_and_falls_back_to_opencode() {
        let cfg = TokiyoConfig::default();
        let mut router = ProviderRouter::new(cfg.providers.clone(), true, true);
        router.apply_agy_quota(&quota(0.0));

        assert!(router.agy_deprioritized());
        // Normal selection skips exhausted agy entirely -> OpenCode gets picked.
        let sel = router.select(true).unwrap();
        assert_eq!(sel.slot.provider, ProviderKind::OpenCode);

        // Once every OpenCode slot is cooling down, normal selection returns None so
        // the caller can run compat fallbacks before touching exhausted agy.
        for m in cfg
            .providers
            .opencode
            .vision_pool
            .iter()
            .chain(cfg.providers.opencode.text_pool.iter())
            .chain(std::iter::once(&OPENCODE_DEFAULT_MODEL.to_string()))
        {
            router.mark_rate_limited(m);
        }
        assert!(router.select(true).is_none());

        // Last-resort selection can still try agy (quota may have reset since probe).
        let last = router.select_last_resort(true).unwrap();
        assert_eq!(last.slot.provider, ProviderKind::Agy);

        // Quota recovery restores agy to the front of the pool automatically.
        router.apply_agy_quota(&quota(0.60));
        assert!(!router.agy_deprioritized());
        let recovered = router.select(true).unwrap();
        assert_eq!(recovered.slot.provider, ProviderKind::Agy);
    }

    #[test]
    fn discovered_opencode_models_prioritize_verified_over_unverified_slugs() {
        let cfg = TokiyoConfig::default();
        let mut router = ProviderRouter::new(cfg.providers, false, true);
        router.merge_discovered_opencode_models(
            &[
                "google/gemini-2.5-flash".to_string(),
                "opencode/big-pickle".to_string(),
            ],
            Some("google/gemini-2.5-flash"),
        );

        let vis = router.select(true).unwrap();
        assert_eq!(vis.slot.provider, ProviderKind::OpenCode);
        assert_eq!(vis.slot.model, "google/gemini-2.5-flash");

        router.mark_rate_limited("google/gemini-2.5-flash");
        let vis_next = router.select(true).unwrap();
        assert_eq!(vis_next.slot.model, OPENCODE_DEFAULT_MODEL);

        let txt = router.select(false).unwrap();
        assert_eq!(txt.slot.model, "opencode/big-pickle");
    }
}
