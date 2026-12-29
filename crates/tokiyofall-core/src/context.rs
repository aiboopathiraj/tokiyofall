use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::types::{ProviderKind, WindowInfo};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextTurn {
    pub turn_index: usize,
    pub window: WindowInfo,
    pub action_summary: String,
    pub outcome_summary: String,
    pub has_image: bool,
    pub image_bytes_len: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffSnapshot {
    pub goal: String,
    pub total_turns: usize,
    pub recent_steps: Vec<String>,
    pub active_window: WindowInfo,
    pub reason: String,
}

/// Maintains a sliding-window visual context so screenshot base64 payloads never
/// bloat free-tier token quotas across long desktop workflows.
pub struct ContextWindow {
    goal: String,
    max_history_images: usize,
    rollover_turns: usize,
    total_turns: usize,
    turns_since_rollover: usize,
    recent_turns: VecDeque<ContextTurn>,
    retained_images: VecDeque<(usize, String)>,
}

impl ContextWindow {
    pub fn new(
        goal: impl Into<String>,
        max_history_images: usize,
        rollover_turns: usize,
    ) -> Self {
        Self {
            goal: goal.into(),
            max_history_images: max_history_images.max(1),
            rollover_turns: rollover_turns.max(4),
            total_turns: 0,
            turns_since_rollover: 0,
            recent_turns: VecDeque::with_capacity(32),
            retained_images: VecDeque::with_capacity(max_history_images.max(1)),
        }
    }

    pub fn goal(&self) -> &str {
        &self.goal
    }

    pub fn total_turns(&self) -> usize {
        self.total_turns
    }

    pub fn push_turn(
        &mut self,
        window: WindowInfo,
        action_summary: impl Into<String>,
        outcome_summary: impl Into<String>,
        image_base64: Option<String>,
    ) {
        self.total_turns += 1;
        self.turns_since_rollover += 1;

        let image_len = image_base64.as_ref().map(|s| s.len()).unwrap_or(0);
        let has_image = image_base64.is_some();

        if let Some(img) = image_base64 {
            while self.retained_images.len() >= self.max_history_images {
                self.retained_images.pop_front();
            }
            self.retained_images.push_back((self.total_turns, img));
        }

        if self.recent_turns.len() >= 24 {
            self.recent_turns.pop_front();
        }
        self.recent_turns.push_back(ContextTurn {
            turn_index: self.total_turns,
            window,
            action_summary: action_summary.into(),
            outcome_summary: outcome_summary.into(),
            has_image,
            image_bytes_len: image_len,
        });
    }

    pub fn retained_image_count(&self) -> usize {
        self.retained_images.len()
    }

    pub fn needs_rollover(&self) -> bool {
        self.turns_since_rollover >= self.rollover_turns
    }

    pub fn mark_rolled_over(&mut self) {
        self.turns_since_rollover = 0;
    }

    pub fn build_handoff(
        &self,
        from: Option<ProviderKind>,
        to: ProviderKind,
        reason: impl Into<String>,
        active_window: WindowInfo,
    ) -> HandoffSnapshot {
        let recent_steps = self
            .recent_turns
            .iter()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|t| format!("#{} [{}] {} -> {}", t.turn_index, t.window.app_name, t.action_summary, t.outcome_summary))
            .collect();

        HandoffSnapshot {
            goal: self.goal.clone(),
            total_turns: self.total_turns,
            recent_steps,
            active_window,
            reason: format!(
                "{} (from={:?}, to={:?})",
                reason.into(),
                from,
                to
            ),
        }
    }

    pub fn format_compact_prompt_prefix(&self) -> String {
        if self.recent_turns.is_empty() {
            return format!("Goal: {}", self.goal);
        }
        let history: Vec<String> = self
            .recent_turns
            .iter()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|t| format!("- Step {}: {} => {}", t.turn_index, t.action_summary, t.outcome_summary))
            .collect();
        format!(
            "Goal: {}\nRecent steps (turn {}):\n{}",
            self.goal,
            self.total_turns,
            history.join("\n")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_caps_retained_images_and_triggers_rollover() {
        let mut ctx = ContextWindow::new("Open Safari", 2, 4);
        let win = WindowInfo::default();
        for i in 0..5 {
            ctx.push_turn(win.clone(), format!("act {i}"), "ok", Some(format!("img_{i}")));
        }
        assert_eq!(ctx.retained_image_count(), 2);
        assert!(ctx.needs_rollover());
        ctx.mark_rolled_over();
        assert!(!ctx.needs_rollover());
    }
}
