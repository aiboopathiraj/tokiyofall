use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::Result;
use tokiyofall_core::{AuditLogger, AxElement, CursorSpeed, MouseButton, Point, Step, TokiyoConfig};
use tokiyofall_mcp::{ConfirmCallback, DesktopToolEngine};
use tokiyofall_overlay::OverlayController;
use tokiyofall_platform::PlatformBackend;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstantIntent {
    OpenApp(String),
    OpenUrl(String),
    OpenAppAndUrl { app: String, url: String },
    WebSearch(String),
    TypeText { text: String, submit: bool },
    Hotkey(Vec<String>),
    Scroll { dy: i32 },
    MediaKey(&'static str),
    TellTime,
    TellDate,
}

fn primary_mod() -> String {
    if cfg!(target_os = "macos") {
        "cmd".into()
    } else {
        "ctrl".into()
    }
}

fn open_system_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(url).status()?;
    #[cfg(target_os = "windows")]
    let status = Command::new("cmd").args(["/C", "start", "", url]).status()?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = Command::new("xdg-open").arg(url).status()?;
    if !status.success() {
        anyhow::bail!("Failed to open URL {}", url);
    }
    Ok(())
}

/// Strips conversational filler phrases from voice transcripts ("can you please open Safari" -> "open Safari")
/// while preserving the case of the remainder when slicing from `raw`.
fn strip_conversational_framing(raw: &str) -> (&str, String) {
    let mut slice = raw.trim().trim_end_matches(&['.', '!', '?'][..]).trim();
    const PREFIXES: &[&str] = &[
        "hey tokiyo ", "hey jarvis ", "hey skydive ", "please ", "can you ", "could you ",
        "would you ", "will you ", "now ", "just ",
    ];
    loop {
        let lower = slice.to_ascii_lowercase();
        let mut matched = false;
        for p in PREFIXES {
            if lower.starts_with(p) {
                slice = slice[p.len()..].trim();
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }
    for suffix in [" please", " for me"] {
        if slice.to_ascii_lowercase().ends_with(suffix) && slice.len() > suffix.len() {
            slice = slice[..slice.len() - suffix.len()].trim();
        }
    }
    (slice, slice.to_ascii_lowercase())
}

fn known_web_destination(name: &str) -> Option<&'static str> {
    match name {
        "youtube" | "you tube" => Some("https://www.youtube.com"),
        "gmail" | "google mail" => Some("https://mail.google.com"),
        "github" => Some("https://github.com"),
        "google" => Some("https://www.google.com"),
        "chatgpt" | "chat gpt" => Some("https://chatgpt.com"),
        "claude" => Some("https://claude.ai"),
        "reddit" => Some("https://www.reddit.com"),
        "linkedin" => Some("https://www.linkedin.com"),
        "google docs" => Some("https://docs.google.com"),
        "google drive" => Some("https://drive.google.com"),
        _ => None,
    }
}

/// Parses common voice/text desktop commands that should execute natively in
/// <30 ms without paying an LLM round-trip.
pub fn parse_instant_intent(raw: &str) -> Option<InstantIntent> {
    let (clean_orig, lower) = strip_conversational_framing(raw);
    if lower.is_empty() {
        return None;
    }

    // YouTube direct search / play ("search youtube for rust", "play lofi on youtube")
    if let Some(rest) = strip_any_prefix(&lower, &["search youtube for ", "youtube search "]) {
        if !rest.is_empty() {
            let orig = extract_suffix_preserving_case(clean_orig, rest.len());
            return Some(InstantIntent::OpenUrl(format!(
                "https://www.youtube.com/results?search_query={}",
                percent_encode(&orig)
            )));
        }
    }
    if lower.starts_with("play ") && lower.ends_with(" on youtube") {
        let mid_len = lower.len() - "play ".len() - " on youtube".len();
        if mid_len > 0 {
            let q = clean_orig["play ".len().."play ".len() + mid_len].trim();
            return Some(InstantIntent::OpenUrl(format!(
                "https://www.youtube.com/results?search_query={}",
                percent_encode(q)
            )));
        }
    }

    // Compound direct fast-path ("open safari and search rust" / "open chrome and go to github.com")
    if let Some((left, right)) = lower.split_once(" and then ").or_else(|| lower.split_once(" and ")) {
        let left = left.trim();
        let right = right.trim();
        if let Some(app_raw) = strip_any_prefix(left, &["open ", "launch ", "switch to "]) {
            let app_clean = app_raw.trim_start_matches("the ").trim_end_matches(" app").trim();
            let app = normalize_macos_app_name(app_clean);
            if !app_clean.is_empty() && !app_clean.contains('.') {
                if let Some(q) = strip_any_prefix(right, &["search for ", "google ", "search "]) {
                    if !q.is_empty() {
                        let orig_q = extract_suffix_preserving_case(clean_orig, q.len());
                        return Some(InstantIntent::OpenAppAndUrl {
                            app,
                            url: format!("https://www.google.com/search?q={}", percent_encode(&orig_q)),
                        });
                    }
                }
                if let Some(u) = strip_any_prefix(right, &["open url ", "go to ", "visit ", "open "]) {
                    if let Some(known) = known_web_destination(u) {
                        return Some(InstantIntent::OpenAppAndUrl {
                            app,
                            url: known.to_string(),
                        });
                    }
                    if u.contains('.') && !u.contains(' ') {
                        let url = if u.starts_with("http://") || u.starts_with("https://") {
                            u.to_string()
                        } else {
                            format!("https://{}", u)
                        };
                        return Some(InstantIntent::OpenAppAndUrl { app, url });
                    }
                }
            }
        }
    }

    // Remaining multi-clause prompts go to Tier-0.5 / AI planner
    if lower.contains(" and ")
        || lower.contains(" then ")
        || lower.contains(" after ")
        || lower.contains(" summarize ")
        || lower.contains(" click ")
        || lower.contains(" tap ")
        || lower.contains(" fill ")
    {
        return None;
    }

    // 1. Direct URL, site alias, or Google search
    if let Some(rest) = strip_any_prefix(&lower, &["search for ", "google ", "search "]) {
        if !rest.is_empty()
            && !rest.contains(" in ")
            && !rest.contains(" into ")
            && !rest.contains(" on ")
        {
            let orig = extract_suffix_preserving_case(clean_orig, rest.len());
            return Some(InstantIntent::WebSearch(orig));
        }
    }
    if let Some(rest) = strip_any_prefix(&lower, &["open url ", "go to ", "visit "]) {
        if let Some(known) = known_web_destination(rest) {
            return Some(InstantIntent::OpenUrl(known.to_string()));
        }
        if rest.contains('.') && !rest.contains(' ') {
            let url = if rest.starts_with("http://") || rest.starts_with("https://") {
                rest.to_string()
            } else {
                format!("https://{}", rest)
            };
            return Some(InstantIntent::OpenUrl(url));
        }
    }

    // 2. Open / launch / switch to app or web shortcut
    if let Some(rest) = strip_any_prefix(
        &lower,
        &[
            "open ",
            "launch ",
            "start ",
            "switch to ",
            "focus ",
            "show ",
        ],
    ) {
        let app_clean = rest
            .trim_start_matches("the ")
            .trim_end_matches(" app")
            .trim();
        if let Some(known) = known_web_destination(app_clean) {
            return Some(InstantIntent::OpenUrl(known.to_string()));
        }
        if !app_clean.is_empty() && app_clean.split_whitespace().count() <= 3 {
            if app_clean.contains('.') && !app_clean.contains(' ') {
                let url = if app_clean.starts_with("http://") || app_clean.starts_with("https://")
                {
                    app_clean.to_string()
                } else {
                    format!("https://{}", app_clean)
                };
                return Some(InstantIntent::OpenUrl(url));
            }
            return Some(InstantIntent::OpenApp(normalize_macos_app_name(app_clean)));
        }
    }

    // Direct typing into currently focused field (unless targeting a named field via Tier-0.5)
    if let Some(rest) = strip_any_prefix(&lower, &["type ", "write "]) {
        if !rest.is_empty()
            && !rest.contains(" in ")
            && !rest.contains(" into ")
            && !rest.contains(" on ")
        {
            let orig = extract_suffix_preserving_case(clean_orig, rest.len());
            // Keep risky strings out of blind Tier-0 bypass
            let rlow = orig.to_ascii_lowercase();
            if !rlow.contains("sudo") && !rlow.contains("rm -rf") && !rlow.contains("delete") {
                return Some(InstantIntent::TypeText {
                    text: orig,
                    submit: false,
                });
            }
        }
    }

    // 3. Fast keyboard/navigation/scroll/system intents
    match lower.as_str() {
        "press enter" | "hit enter" | "press return" | "hit return" => {
            Some(InstantIntent::Hotkey(vec!["return".into()]))
        }
        "press escape" | "hit escape" | "press esc" => {
            Some(InstantIntent::Hotkey(vec!["escape".into()]))
        }
        "press tab" | "next field" => Some(InstantIntent::Hotkey(vec!["tab".into()])),
        "new tab" | "open new tab" => Some(InstantIntent::Hotkey(vec![primary_mod(), "t".into()])),
        "close tab" | "close window" => Some(InstantIntent::Hotkey(vec![primary_mod(), "w".into()])),
        "minimize" | "minimize window" => {
            Some(InstantIntent::Hotkey(vec![primary_mod(), "m".into()]))
        }
        "hide" | "hide window" => Some(InstantIntent::Hotkey(vec![primary_mod(), "h".into()])),
        "fullscreen" | "full screen" | "toggle fullscreen" => {
            if cfg!(target_os = "macos") {
                Some(InstantIntent::Hotkey(vec![
                    "ctrl".into(),
                    "cmd".into(),
                    "f".into(),
                ]))
            } else {
                Some(InstantIntent::Hotkey(vec!["f11".into()]))
            }
        }
        "spotlight" | "open spotlight" => {
            Some(InstantIntent::Hotkey(vec![primary_mod(), "space".into()]))
        }
        "reopen tab" | "reopen closed tab" => {
            Some(InstantIntent::Hotkey(vec![primary_mod(), "shift".into(), "t".into()]))
        }
        "refresh" | "reload" | "reload page" => {
            Some(InstantIntent::Hotkey(vec![primary_mod(), "r".into()]))
        }
        "copy" | "copy that" => Some(InstantIntent::Hotkey(vec![primary_mod(), "c".into()])),
        "cut" | "cut that" => Some(InstantIntent::Hotkey(vec![primary_mod(), "x".into()])),
        "paste" | "paste it" => Some(InstantIntent::Hotkey(vec![primary_mod(), "v".into()])),
        "undo" | "undo that" => Some(InstantIntent::Hotkey(vec![primary_mod(), "z".into()])),
        "redo" | "redo that" => {
            Some(InstantIntent::Hotkey(vec![primary_mod(), "shift".into(), "z".into()]))
        }
        "select all" => Some(InstantIntent::Hotkey(vec![primary_mod(), "a".into()])),
        "save" | "save file" => Some(InstantIntent::Hotkey(vec![primary_mod(), "s".into()])),
        "go back" | "back" => {
            if cfg!(target_os = "macos") {
                Some(InstantIntent::Hotkey(vec!["cmd".into(), "[".into()]))
            } else {
                Some(InstantIntent::Hotkey(vec!["alt".into(), "left".into()]))
            }
        }
        "go forward" | "forward" => {
            if cfg!(target_os = "macos") {
                Some(InstantIntent::Hotkey(vec!["cmd".into(), "]".into()]))
            } else {
                Some(InstantIntent::Hotkey(vec!["alt".into(), "right".into()]))
            }
        }
        "switch window" | "next window" | "switch app" => {
            if cfg!(target_os = "macos") {
                Some(InstantIntent::Hotkey(vec!["cmd".into(), "tab".into()]))
            } else {
                Some(InstantIntent::Hotkey(vec!["alt".into(), "tab".into()]))
            }
        }
        "next tab" | "switch tab" => {
            Some(InstantIntent::Hotkey(vec!["ctrl".into(), "tab".into()]))
        }
        "previous tab" | "prev tab" => {
            Some(InstantIntent::Hotkey(vec!["ctrl".into(), "shift".into(), "tab".into()]))
        }
        "zoom in" | "bigger" => Some(InstantIntent::Hotkey(vec![primary_mod(), "=".into()])),
        "zoom out" | "smaller" => Some(InstantIntent::Hotkey(vec![primary_mod(), "-".into()])),
        "reset zoom" | "actual size" => Some(InstantIntent::Hotkey(vec![primary_mod(), "0".into()])),
        "scroll down" | "page down" => Some(InstantIntent::Scroll { dy: -420 }),
        "scroll up" | "page up" => Some(InstantIntent::Scroll { dy: 420 }),
        "scroll to top" | "go to top" | "top of page" => {
            if cfg!(target_os = "macos") {
                Some(InstantIntent::Hotkey(vec!["cmd".into(), "up".into()]))
            } else {
                Some(InstantIntent::Hotkey(vec!["ctrl".into(), "home".into()]))
            }
        }
        "scroll to bottom" | "go to bottom" | "bottom of page" => {
            if cfg!(target_os = "macos") {
                Some(InstantIntent::Hotkey(vec!["cmd".into(), "down".into()]))
            } else {
                Some(InstantIntent::Hotkey(vec!["ctrl".into(), "end".into()]))
            }
        }
        "mute" | "mute volume" | "mute audio" | "mute sound" => {
            Some(InstantIntent::MediaKey("mute"))
        }
        "unmute" | "unmute volume" | "unmute audio" | "unmute sound" => {
            Some(InstantIntent::MediaKey("unmute"))
        }
        "volume up" | "louder" | "turn up volume" | "turn up the volume" | "turn volume up"
        | "increase volume" | "raise volume" => Some(InstantIntent::MediaKey("vol_up")),
        "volume down" | "quieter" | "turn down volume" | "turn down the volume"
        | "turn volume down" | "decrease volume" | "lower volume" => {
            Some(InstantIntent::MediaKey("vol_down"))
        }
        "what time is it" | "what is the time" | "what's the time" | "tell me the time"
        | "time" | "current time" => Some(InstantIntent::TellTime),
        "what is the date" | "what's the date" | "what is today's date" | "today's date"
        | "current date" | "date" => Some(InstantIntent::TellDate),
        _ => None,
    }
}

pub async fn execute_instant_intent(
    platform: &dyn PlatformBackend,
    intent: &InstantIntent,
) -> Result<String> {
    match intent {
        InstantIntent::OpenApp(app) => {
            platform.open_app(app)?;
            Ok(format!("Opened {}.", app))
        }
        InstantIntent::OpenUrl(url) => {
            open_system_url(url)?;
            Ok(format!("Opened {}.", url))
        }
        InstantIntent::OpenAppAndUrl { app, url } => {
            #[cfg(target_os = "macos")]
            {
                let status = Command::new("open").args(["-a", app, url]).status()?;
                if !status.success() {
                    platform.open_app(app)?;
                    open_system_url(url)?;
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = platform.open_app(app);
                open_system_url(url)?;
            }
            Ok(format!("Opened {} in {}.", url, app))
        }
        InstantIntent::WebSearch(query) => {
            let encoded = percent_encode(query);
            let url = format!("https://www.google.com/search?q={}", encoded);
            open_system_url(&url)?;
            Ok(format!("Searching Google for \"{}\".", query))
        }
        InstantIntent::TypeText { text, submit } => {
            platform.type_text(text).await?;
            if *submit {
                platform.press_hotkey(&["return".into()]).await?;
            }
            Ok(format!("Typed \"{}\".", text))
        }
        InstantIntent::Hotkey(keys) => {
            platform.press_hotkey(keys).await?;
            Ok(format!("Pressed {}.", keys.join("+")))
        }
        InstantIntent::Scroll { dy } => {
            let disp = platform.display_info().unwrap_or_default();
            let center = Point::new(disp.logical_width as f32 / 2.0, disp.logical_height as f32 / 2.0);
            platform.move_cursor(center, CursorSpeed::Instant).await?;
            platform.scroll(center, 0.0, *dy as f32).await?;
            Ok(if *dy < 0 { "Scrolled down." } else { "Scrolled up." }.into())
        }
        InstantIntent::MediaKey(kind) => {
            #[cfg(target_os = "macos")]
            {
                let script = match *kind {
                    "mute" => "set volume with output muted",
                    "unmute" => "set volume without output muted",
                    "vol_up" => "set volume output volume ((output volume of (get volume settings)) + 12)",
                    "vol_down" => "set volume output volume ((output volume of (get volume settings)) - 12)",
                    _ => "",
                };
                if !script.is_empty() {
                    let _ = Command::new("osascript").args(["-e", script]).status()?;
                }
            }
            #[cfg(target_os = "windows")]
            {
                let key = match *kind {
                    "mute" | "unmute" => "volume_mute",
                    "vol_up" => "volume_up",
                    "vol_down" => "volume_down",
                    _ => "",
                };
                if !key.is_empty() {
                    platform.press_hotkey(&[key.to_string()]).await?;
                }
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let delta = match *kind {
                    "mute" | "unmute" => "set-sink-mute @DEFAULT_SINK@ toggle",
                    "vol_up" => "set-sink-volume @DEFAULT_SINK@ +10%",
                    "vol_down" => "set-sink-volume @DEFAULT_SINK@ -10%",
                    _ => "",
                };
                if !delta.is_empty() {
                    let args: Vec<&str> = delta.split_whitespace().collect();
                    let _ = Command::new("pactl").args(&args).status();
                }
            }
            Ok(format!("Adjusted audio ({}).", kind))
        }
        InstantIntent::TellTime => {
            let t = chrono::Local::now().format("%I:%M %p").to_string();
            Ok(format!("It is {}.", t))
        }
        InstantIntent::TellDate => {
            use chrono::Datelike;
            let now = chrono::Local::now();
            Ok(format!(
                "Today is {}, {} {}, {}.",
                now.format("%A"),
                now.format("%B"),
                now.day(),
                now.format("%Y")
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AxReflexIntent {
    Click { target: String },
    TypeIn { text: String, target: String, submit: bool },
}

fn parse_ax_reflex_intent(raw: &str) -> Option<AxReflexIntent> {
    let (clean_orig, lower) = strip_conversational_framing(raw);
    if lower.is_empty() || lower.contains(" and ") || lower.contains(" then ") {
        return None;
    }

    // 1. "type/write/enter/search <text> in/into/on <target>"
    for verb in ["search ", "type ", "write ", "enter ", "input "] {
        if let Some(after_verb) = lower.strip_prefix(verb) {
            for prep in [" into the ", " into ", " inside the ", " inside ", " in the ", " in ", " on the ", " on "] {
                if let Some(idx) = after_verb.rfind(prep) {
                    let text_len = idx;
                    let target_raw = after_verb[idx + prep.len()..].trim();
                    if text_len > 0 && !target_raw.is_empty() && target_raw.split_whitespace().count() <= 4 {
                        let start = clean_orig.len().saturating_sub(lower.len()) + verb.len();
                        let text = clean_orig
                            .get(start..start + text_len)
                            .unwrap_or(after_verb[..text_len].trim())
                            .trim()
                            .trim_matches('"')
                            .to_string();
                        if !text.is_empty() {
                            return Some(AxReflexIntent::TypeIn {
                                text,
                                target: clean_ax_target(target_raw),
                                submit: verb == "search ",
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. "click/tap/press/select/focus <target>"
    if let Some(rest) = strip_any_prefix(
        &lower,
        &["click on ", "click ", "tap on ", "tap ", "press ", "select ", "choose ", "focus on ", "focus "],
    ) {
        let target = clean_ax_target(rest);
        if !target.is_empty() && target.split_whitespace().count() <= 5 {
            return Some(AxReflexIntent::Click { target });
        }
    }

    None
}

fn clean_ax_target(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim();
    for pre in ["the ", "a ", "an "] {
        if let Some(r) = s.strip_prefix(pre) {
            s = r.trim();
        }
    }
    for suf in [" button", " link", " tab", " field", " box", " input", " icon", " menu", " item"] {
        if let Some(r) = s.strip_suffix(suf) {
            s = r.trim();
        }
    }
    s.to_string()
}

fn score_ax_element(el: &AxElement, target: &str, want_text_input: bool) -> i32 {
    if el.is_secure {
        return 0;
    }
    let raw_label = if !el.label.trim().is_empty() {
        el.label.trim()
    } else {
        el.value.as_deref().unwrap_or("").trim()
    };
    if raw_label.is_empty() {
        return 0;
    }
    let lbl = raw_label.to_ascii_lowercase();
    let base = if lbl == target {
        100
    } else if lbl.starts_with(target) {
        86
    } else if lbl.contains(target) {
        74
    } else {
        let t_words: Vec<&str> = target.split_whitespace().collect();
        if t_words.is_empty() {
            return 0;
        }
        let l_words: Vec<&str> = lbl.split_whitespace().collect();
        let hits = t_words
            .iter()
            .filter(|w| l_words.iter().any(|lw| lw.contains(*w) || *w == lw))
            .count();
        if hits == 0 {
            return 0;
        }
        (hits * 68 / t_words.len()) as i32
    };
    if base < 65 {
        return 0;
    }
    let role_bonus = if want_text_input {
        match el.role.as_str() {
            "AXTextField" | "AXSearchField" | "AXTextArea" | "AXComboBox" => 18,
            _ => -10,
        }
    } else {
        match el.role.as_str() {
            "AXButton" | "AXLink" | "AXTab" | "AXMenuItem" | "AXCheckBox" | "AXRadioButton" => 14,
            _ => 0,
        }
    };
    base + role_bonus
}

fn best_ax_match<'a>(
    elements: &'a [AxElement],
    target: &str,
    want_text_input: bool,
) -> Option<&'a AxElement> {
    let mut scored: Vec<(i32, &AxElement)> = elements
        .iter()
        .filter_map(|el| {
            let s = score_ax_element(el, target, want_text_input);
            if s >= 65 {
                Some((s, el))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    let (best_score, best_el) = scored.first().copied()?;
    if let Some((second_score, _)) = scored.get(1) {
        if best_score < 95 && best_score - *second_score < 12 {
            return None;
        }
    }
    Some(best_el)
}

/// Tier-0.5 Native Accessibility Reflex (< 50 ms, 0 LLM tokens).
/// Resolves explicit `"click <label>"` and `"type <text> in <field>"` directly against
/// live macOS AXUIElement labels, obeying SafetyPolicy + overlays cleanly.
pub async fn try_live_ax_reflex(
    platform: &Arc<dyn PlatformBackend>,
    cfg: &TokiyoConfig,
    overlay: &Arc<dyn OverlayController>,
    confirm_cb: &Arc<dyn ConfirmCallback>,
    audit: Option<Arc<AuditLogger>>,
    aborted: &Arc<AtomicBool>,
    raw_goal: &str,
) -> Result<Option<String>> {
    let Some(intent) = parse_ax_reflex_intent(raw_goal) else {
        return Ok(None);
    };

    let elements = platform.extract_ax_tree(80)?;
    if elements.is_empty() {
        return Ok(None);
    }

    let (steps, summary) = match intent {
        AxReflexIntent::Click { target } => {
            let Some(el) = best_ax_match(&elements, &target, false) else {
                return Ok(None);
            };
            let label = if el.label.trim().is_empty() {
                target
            } else {
                el.label.clone()
            };
            let step = Step::Click {
                element_id: Some(el.id),
                x: None,
                y: None,
                button: MouseButton::Left,
                count: 1,
            };
            (vec![step], format!("Clicked \"{}\".", label))
        }
        AxReflexIntent::TypeIn {
            text,
            target,
            submit,
        } => {
            let Some(el) = best_ax_match(&elements, &target, true) else {
                return Ok(None);
            };
            let label = if el.label.trim().is_empty() {
                target
            } else {
                el.label.clone()
            };
            let step = Step::Type {
                text: text.clone(),
                element_id: Some(el.id),
                submit,
            };
            let verb = if submit { "Searched" } else { "Typed" };
            (vec![step], format!("{} \"{}\" in \"{}\".", verb, text, label))
        }
    };

    let engine = DesktopToolEngine::new(
        platform.clone(),
        cfg.clone(),
        overlay.clone(),
        confirm_cb.clone(),
        audit,
        aborted.clone(),
    );
    engine.seed_cached_elements(elements);
    let _ = engine.execute_batch(steps, false).await?;
    Ok(Some(summary))
}

fn strip_any_prefix<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for p in prefixes {
        if let Some(rest) = s.strip_prefix(p) {
            return Some(rest.trim());
        }
    }
    None
}

fn extract_suffix_preserving_case(original: &str, suffix_len: usize) -> String {
    let trimmed = original.trim().trim_end_matches(&['.', '!', '?'][..]).trim();
    if trimmed.len() >= suffix_len {
        trimmed[trimmed.len() - suffix_len..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_macos_app_name(lower: &str) -> String {
    match lower {
        "safari" => "Safari".into(),
        "chrome" | "google chrome" => "Google Chrome".into(),
        "notes" | "apple notes" => "Notes".into(),
        "finder" => "Finder".into(),
        "terminal" => "Terminal".into(),
        "calculator" | "calc" => "Calculator".into(),
        "calendar" => "Calendar".into(),
        "messages" => "Messages".into(),
        "mail" => "Mail".into(),
        "music" | "apple music" => "Music".into(),
        "spotify" => "Spotify".into(),
        "vscode" | "vs code" | "visual studio code" => "Visual Studio Code".into(),
        "system settings" | "settings" | "system preferences" => "System Preferences".into(),
        other => other
            .split_whitespace()
            .map(|w| {
                let mut ch = w.chars();
                match ch.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + ch.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_intents_parse_fast_os_and_nav_commands() {
        assert_eq!(
            parse_instant_intent("Open Safari!"),
            Some(InstantIntent::OpenApp("Safari".into()))
        );
        assert_eq!(
            parse_instant_intent("open google chrome"),
            Some(InstantIntent::OpenApp("Google Chrome".into()))
        );
        assert_eq!(
            parse_instant_intent("Search Rust 1.89 features"),
            Some(InstantIntent::WebSearch("Rust 1.89 features".into()))
        );
        assert_eq!(
            parse_instant_intent("Scroll down"),
            Some(InstantIntent::Scroll { dy: -420 })
        );
        assert_eq!(
            parse_instant_intent("turn up the volume"),
            Some(InstantIntent::MediaKey("vol_up"))
        );
        assert_eq!(
            parse_instant_intent("what's the time"),
            Some(InstantIntent::TellTime)
        );
        assert_eq!(
            parse_instant_intent("can you please open Safari"),
            Some(InstantIntent::OpenApp("Safari".into()))
        );
        assert_eq!(
            parse_instant_intent("open safari and search rust"),
            Some(InstantIntent::OpenAppAndUrl {
                app: "Safari".into(),
                url: "https://www.google.com/search?q=rust".into()
            })
        );
        assert_eq!(
            parse_instant_intent("play lofi on youtube"),
            Some(InstantIntent::OpenUrl(
                "https://www.youtube.com/results?search_query=lofi".into()
            ))
        );
        assert_eq!(
            parse_instant_intent("Open Safari and summarize the first article"),
            None
        );
    }

    #[tokio::test]
    async fn live_ax_reflex_clicks_matching_button() {
        use tokiyofall_overlay::TerminalOverlay;
        use tokiyofall_platform::mock::{MockPlatform, RecordedAction};

        let mock = Arc::new(MockPlatform::default());
        let platform: Arc<dyn PlatformBackend> = mock.clone();
        let cfg = TokiyoConfig::default();
        let overlay: Arc<dyn OverlayController> = TerminalOverlay::new();
        let confirm: Arc<dyn ConfirmCallback> = Arc::new(tokiyofall_mcp::tools::AutoApproveConfirm);
        let aborted = Arc::new(AtomicBool::new(false));
        let res = try_live_ax_reflex(
            &platform,
            &cfg,
            &overlay,
            &confirm,
            None,
            &aborted,
            "please click search button",
        )
        .await
        .unwrap();
        assert_eq!(res.as_deref(), Some("Clicked \"Search\"."));
        assert!(matches!(mock.actions.lock()[0], RecordedAction::Click { .. }));
    }
}
