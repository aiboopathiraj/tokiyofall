use serde::Deserialize;
use tokiyofall_core::{AxElement, Rect};

#[derive(Debug, Deserialize)]
struct UiaNode {
    #[serde(default)]
    role: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    x: f32,
    #[serde(default)]
    y: f32,
    #[serde(default)]
    w: f32,
    #[serde(default)]
    h: f32,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    secure: bool,
}

/// Parses UI Automation JSON emitted by the Windows accessibility helper into
/// normalized logical-coordinate `AxElement` records.
pub fn parse_uia_elements_json(raw: &str, backing_scale: f32, max_elements: usize) -> Vec<AxElement> {
    let scale = backing_scale.max(1.0);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let parsed: Vec<UiaNode> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).unwrap_or_default()
    } else if let Ok(single) = serde_json::from_str::<UiaNode>(trimmed) {
        vec![single]
    } else {
        Vec::new()
    };

    parsed
        .into_iter()
        .filter(|n| n.w > 2.0 && n.h > 2.0 && (!n.title.is_empty() || n.secure || n.role == "Edit"))
        .take(max_elements)
        .enumerate()
        .map(|(idx, n)| AxElement {
            id: (idx + 1) as u32,
            role: n.role,
            label: n.title,
            value: if n.secure { None } else { n.value },
            bounds: Rect::new(n.x / scale, n.y / scale, n.w / scale, n.h / scale),
            is_secure: n.secure,
            is_focused: n.focused,
        })
        .collect()
}

/// Maps human-friendly key names and macOS modifier aliases onto Win32 Virtual Key codes.
pub fn win32_vk_for_key(key: &str) -> Option<u16> {
    let k = key.trim().to_ascii_lowercase();
    match k.as_str() {
        "ctrl" | "control" | "lctrl" | "cmd" | "command" | "super" => Some(0x11), // VK_CONTROL
        "win" | "lwin" | "meta" => Some(0x5B),                                   // VK_LWIN
        "alt" | "option" | "lalt" => Some(0x12),                                 // VK_MENU
        "shift" | "lshift" => Some(0x10),                                        // VK_SHIFT
        "return" | "enter" => Some(0x0D),                                        // VK_RETURN
        "tab" => Some(0x09),                                                     // VK_TAB
        "space" | " " => Some(0x20),                                             // VK_SPACE
        "backspace" | "delete" | "back" => Some(0x08),                           // VK_BACK
        "del" | "forwarddelete" => Some(0x2E),                                   // VK_DELETE
        "escape" | "esc" => Some(0x1B),                                          // VK_ESCAPE
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "volume_mute" | "mute" => Some(0xAD),
        "volume_down" => Some(0xAE),
        "volume_up" => Some(0xAF),
        "media_play_pause" => Some(0xB3),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        "-" | "minus" => Some(0xBD),
        "=" | "equal" | "plus" => Some(0xBB),
        "[" | "lbracket" => Some(0xDB),
        "]" | "rbracket" => Some(0xDD),
        ";" => Some(0xBA),
        "'" => Some(0xDE),
        "," => Some(0xBC),
        "." => Some(0xBE),
        "/" => Some(0xBF),
        "\\" => Some(0xDC),
        _ if k.len() == 1 => {
            let ch = k.as_bytes()[0];
            if ch.is_ascii_lowercase() {
                Some((ch - b'a' + b'A') as u16)
            } else if ch.is_ascii_digit() {
                Some(ch as u16)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Normalizes spoken application names into Windows launch targets (`PATH` exe, URI, or protocol).
pub fn normalize_windows_app_target(app_name: &str) -> String {
    let trimmed = app_name.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "edge" | "microsoft edge" => "msedge".into(),
        "chrome" | "google chrome" => "chrome".into(),
        "firefox" => "firefox".into(),
        "explorer" | "file explorer" | "finder" => "explorer".into(),
        "terminal" | "windows terminal" | "iterm" => "wt".into(),
        "powershell" => "powershell".into(),
        "cmd" | "command prompt" => "cmd".into(),
        "notepad" | "notes" | "apple notes" => "notepad".into(),
        "calculator" | "calc" => "calc".into(),
        "settings" | "system settings" => "ms-settings:".into(),
        "vs code" | "vscode" | "visual studio code" | "code" => "code".into(),
        "spotify" => "spotify".into(),
        "discord" => "discord".into(),
        "steam" => "steam".into(),
        "task manager" => "taskmgr".into(),
        "paint" => "mspaint".into(),
        _ => trimmed.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uia_json_parses_scaled_bounds_and_redacts_password_values() {
        let json = r#"[
            {"role":"Button","title":"Play","value":null,"x":200,"y":100,"w":80,"h":40,"enabled":true,"focused":false,"secure":false},
            {"role":"Edit","title":"Password","value":"secret123","x":200,"y":200,"w":300,"h":40,"enabled":true,"focused":true,"secure":true}
        ]"#;
        let els = parse_uia_elements_json(json, 2.0, 20);
        assert_eq!(els.len(), 2);
        assert_eq!(els[0].bounds.x, 100.0);
        assert_eq!(els[0].bounds.width, 40.0);
        assert!(els[1].is_secure);
        assert_eq!(els[1].value, None);
    }

    #[test]
    fn win32_vk_maps_common_keys_and_aliases() {
        assert_eq!(win32_vk_for_key("cmd"), Some(0x11));
        assert_eq!(win32_vk_for_key("c"), Some(b'C' as u16));
        assert_eq!(win32_vk_for_key("f11"), Some(0x7A));
        assert_eq!(win32_vk_for_key("volume_up"), Some(0xAF));
    }

    #[test]
    fn windows_app_aliases_map_cleanly() {
        assert_eq!(normalize_windows_app_target("Finder"), "explorer");
        assert_eq!(normalize_windows_app_target("Terminal"), "wt");
        assert_eq!(normalize_windows_app_target("Microsoft Edge"), "msedge");
    }
}
