use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompatVendor {
    Groq,
    GeminiApi,
    OpenRouter,
    OpenCodeDirect,
    Ollama,
    Anthropic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompatEndpoint {
    pub vendor: CompatVendor,
    pub name: String,
    pub chat_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub supports_vision: bool,
    /// Send `Authorization: Bearer` in addition to (or instead of) `x-api-key`.
    #[serde(default)]
    pub bearer: bool,
}

/// Loads simple KEY=VALUE lines from `.env` files (without overwriting existing env vars)
/// so `TokiyoFall.app` launched from Finder sees free API keys automatically.
/// Ensure common user-installed tool directories are on `PATH`.
///
/// A Finder/`open`-launched app inherits a minimal PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin`) that omits `~/.local/bin`,
/// `~/.npm-global/bin`, etc. Without this, `opencode` / `agy` look "missing"
/// inside the desktop app even though they work in a terminal.
pub fn augment_path_env() {
    let mut extra: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        for rel in [
            ".opencode/bin",
            ".local/bin",
            ".npm-global/bin",
            ".bun/bin",
            ".cargo/bin",
            ".volta/bin",
            ".nvm/current/bin",
        ] {
            extra.push(home.join(rel));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            extra.push(PathBuf::from(&appdata).join("npm"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            extra.push(PathBuf::from(&local).join("Programs").join("OpenCode"));
            extra.push(PathBuf::from(&local).join("Programs").join("agy"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        extra.push(PathBuf::from("/opt/homebrew/bin"));
        extra.push(PathBuf::from("/usr/local/bin"));
    }

    let current = std::env::var_os("PATH").unwrap_or_default();
    let parts: Vec<PathBuf> = std::env::split_paths(&current).collect();

    let mut prefix: Vec<PathBuf> = Vec::new();
    for dir in extra {
        if dir.is_dir() && !parts.iter().any(|p| p == &dir) && !prefix.contains(&dir) {
            prefix.push(dir);
        }
    }
    if prefix.is_empty() {
        return;
    }
    prefix.extend(parts);
    if let Ok(joined) = std::env::join_paths(prefix) {
        std::env::set_var("PATH", joined);
    }
}

pub fn load_dotenv_candidates() {
    let mut candidates = Vec::new();
    if let Some(cfg_dir) = dirs::config_dir() {
        candidates.push(cfg_dir.join("tokiyofall").join(".env"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".tokiyofall.env"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(".env"));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join(".env"));
        }
    }
    // A bundled app launched from Finder has cwd=~. Also look beside the
    // executable and up to a few ancestors (works for `dist/TokiyoFall.app`
    // and `target/release` layouts during development).
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(Path::to_path_buf);
        for _ in 0..7 {
            let Some(d) = dir else { break };
            candidates.push(d.join(".env"));
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    for path in candidates {
        load_dotenv_file(&path);
    }
}

fn load_dotenv_file(path: &Path) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let t = t.strip_prefix("export ").unwrap_or(t).trim();
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || std::env::var_os(key).is_some() {
            continue;
        }
        let val = v
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if !val.is_empty() {
            std::env::set_var(key, val);
        }
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_or(key: &str, default: &str) -> String {
    env_nonempty(key).unwrap_or_else(|| default.to_string())
}

fn anthropic_messages_url(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{}/messages", trimmed)
    } else {
        format!("{}/v1/messages", trimmed)
    }
}

/// Discovers optional OpenAI/Anthropic-compatible fallback endpoints from environment
/// variables, `.env` files and a local Ollama daemon. Ordered cheapest/local first.
pub async fn discover_compat_endpoints(
    local_url: &str,
    local_model: &str,
) -> Vec<CompatEndpoint> {
    let mut out = Vec::new();

    // 1. Local LLM (Ollama / LM Studio) — zero cost, zero network.
    if !local_model.trim().is_empty() && !local_url.trim().is_empty() {
        out.push(CompatEndpoint {
            vendor: CompatVendor::Ollama,
            name: "local-llm".into(),
            chat_url: format!("{}/chat/completions", local_url.trim_end_matches('/')),
            model: local_model.trim().to_string(),
            api_key: None,
            supports_vision: is_vision_model_name(local_model),
            bearer: false,
        });
    } else if let Some(ollama_model) = probe_ollama_model().await {
        out.push(CompatEndpoint {
            vendor: CompatVendor::Ollama,
            name: "ollama".into(),
            chat_url: "http://127.0.0.1:11434/v1/chat/completions".into(),
            model: ollama_model.clone(),
            api_key: None,
            supports_vision: is_vision_model_name(&ollama_model),
            bearer: false,
        });
    }

    // 2. Google AI Studio free tier (OpenAI-compatible endpoint).
    if let Some(key) = env_nonempty("GEMINI_API_KEY").or_else(|| env_nonempty("GOOGLE_API_KEY")) {
        out.push(CompatEndpoint {
            vendor: CompatVendor::GeminiApi,
            name: "gemini-api".into(),
            chat_url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
                .into(),
            model: env_or("GEMINI_MODEL", "gemini-2.5-flash"),
            api_key: Some(key),
            supports_vision: true,
            bearer: false,
        });
    }

    // 3. Groq free tier.
    if let Some(key) = env_nonempty("GROQ_API_KEY") {
        out.push(CompatEndpoint {
            vendor: CompatVendor::Groq,
            name: "groq".into(),
            chat_url: "https://api.groq.com/openai/v1/chat/completions".into(),
            model: env_or("GROQ_MODEL", "meta-llama/llama-4-scout-17b-16e-instruct"),
            api_key: Some(key),
            supports_vision: true,
            bearer: false,
        });
    }

    // 4. OpenCode Zen / direct inference key.
    if let Some(key) = env_nonempty("OPENCODE_API_KEY") {
        out.push(CompatEndpoint {
            vendor: CompatVendor::OpenCodeDirect,
            name: "opencode-api".into(),
            chat_url: "https://opencode.ai/inference/openai/v1/chat/completions".into(),
            model: env_or("OPENCODE_API_MODEL", "opencode/hy4-flash-free"),
            api_key: Some(key),
            supports_vision: true,
            bearer: false,
        });
    }

    // 5. OpenRouter free-tier key.
    if let Some(key) = env_nonempty("OPENROUTER_API_KEY") {
        out.push(CompatEndpoint {
            vendor: CompatVendor::OpenRouter,
            name: "openrouter".into(),
            chat_url: "https://openrouter.ai/api/v1/chat/completions".into(),
            model: env_or("OPENROUTER_MODEL", "nvidia/nemotron-3.5-super-vl:free"),
            api_key: Some(key),
            supports_vision: true,
            bearer: false,
        });
    }

    // 6. Anthropic Messages API (official key or an Anthropic-compatible proxy such as
    //    ANTHROPIC_BASE_URL). This is the route OpenCode/Claude tooling on the machine uses.
    let anthropic_key = env_nonempty("ANTHROPIC_API_KEY");
    let anthropic_token = env_nonempty("ANTHROPIC_AUTH_TOKEN");
    let anthropic_base = env_nonempty("ANTHROPIC_BASE_URL");
    if let Some(key) = anthropic_key.or_else(|| anthropic_token.clone()) {
        let base = anthropic_base
            .clone()
            .unwrap_or_else(|| "https://api.anthropic.com".to_string());
        let model = env_or("ANTHROPIC_MODEL", "claude-sonnet-4-5");
        let name = if anthropic_base.is_some() {
            "anthropic-proxy"
        } else {
            "anthropic"
        };
        out.push(CompatEndpoint {
            vendor: CompatVendor::Anthropic,
            name: name.into(),
            chat_url: anthropic_messages_url(&base),
            model,
            api_key: Some(key),
            supports_vision: true,
            bearer: anthropic_token.is_some(),
        });
    }

    out
}

fn is_vision_model_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("vl")
        || lower.contains("vision")
        || lower.contains("llava")
        || lower.contains("gemini")
        || lower.contains("scout")
        || lower.contains("4o")
        || lower.contains("claude")
}

async fn probe_ollama_model() -> Option<String> {
    let out = tokio::time::timeout(
        std::time::Duration::from_millis(350),
        Command::new("curl")
            .args(["-sf", "--max-time", "0.3", "http://127.0.0.1:11434/api/tags"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    let models = val.get("models")?.as_array()?;
    // Prefer a vision model if pulled, else first available local model
    models
        .iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .find(|n| is_vision_model_name(n))
        .or_else(|| {
            models
                .first()
                .and_then(|m| m.get("name").and_then(|n| n.as_str()).map(str::to_string))
        })
}

/// Calls any OpenAI-compatible or Anthropic Messages API endpoint via system `curl`
/// (native macOS SecureTransport/LibreSSL TLS, zero extra offline crate dependencies).
pub async fn call_compat_chat(
    endpoint: &CompatEndpoint,
    system_prompt: &str,
    user_text: &str,
    image_b64_and_mime: Option<(&str, &str)>,
) -> Result<String> {
    let is_anthropic = endpoint.vendor == CompatVendor::Anthropic;
    let image = if endpoint.supports_vision {
        image_b64_and_mime
    } else {
        None
    };

    let body = if is_anthropic {
        let mut content = vec![json!({ "type": "text", "text": user_text })];
        if let Some((b64, mime)) = image {
            content.push(json!({
                "type": "image",
                "source": { "type": "base64", "media_type": mime, "data": b64 }
            }));
        }
        json!({
            "model": endpoint.model,
            "temperature": 0.1,
            "max_tokens": 500,
            "system": system_prompt,
            "messages": [{ "role": "user", "content": content }]
        })
    } else {
        let user_content = match image {
            Some((b64, mime)) => json!([
                { "type": "text", "text": user_text },
                { "type": "image_url", "image_url": { "url": format!("data:{};base64,{}", mime, b64) } }
            ]),
            None => json!(user_text),
        };
        json!({
            "model": endpoint.model,
            "temperature": 0.1,
            "max_tokens": 500,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_content }
            ]
        })
    };

    let payload = serde_json::to_vec(&body)?;
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--max-time",
        "25",
        "-w",
        "\n%{http_code}",
        "-X",
        "POST",
        &endpoint.chat_url,
    ])
    .args(["-H", "Content-Type: application/json"]);
    if let Some(key) = &endpoint.api_key {
        if is_anthropic {
            cmd.args(["-H", &format!("x-api-key: {}", key)]);
            cmd.args(["-H", "anthropic-version: 2023-06-01"]);
            if endpoint.bearer {
                cmd.args(["-H", &format!("Authorization: Bearer {}", key)]);
            }
        } else {
            cmd.args(["-H", &format!("Authorization: Bearer {}", key)]);
        }
    }
    cmd.args(["--data-binary", "@-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        // Ignore EPIPE here; curl's stderr/stdout will report the real error (e.g. bad URL).
        let _ = stdin.write_all(&payload).await;
        let _ = stdin.shutdown().await;
    }

    let output = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("{} request timed out", endpoint.name))??;

    if !output.status.success() {
        bail!(
            "{} curl failed: {}",
            endpoint.name,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (resp_body, status_str) = raw.rsplit_once('\n').unwrap_or((&raw, "500"));
    let status: u16 = status_str.trim().parse().unwrap_or(500);
    if !(200..300).contains(&status) {
        let snippet: String = resp_body.trim().chars().take(240).collect();
        bail!("{} HTTP {}: {}", endpoint.name, status, snippet);
    }

    let val: Value = serde_json::from_str(resp_body)
        .map_err(|e| anyhow!("{} returned non-JSON response: {}", endpoint.name, e))?;

    if is_anthropic {
        if let Some(content) = val.get("content").and_then(|c| c.as_array()) {
            let text: String = content
                .iter()
                .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("");
            if !text.is_empty() {
                return Ok(text);
            }
        }
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            bail!("{} error: {}", endpoint.name, msg);
        }
        bail!(
            "{} response missing content[].text: {}",
            endpoint.name,
            val.to_string().chars().take(200).collect::<String>()
        );
    }

    let content = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            val.get("choices")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("text"))
                .and_then(|v| v.as_str())
        })
        .ok_or_else(|| anyhow!("{} response missing choices[0].message.content", endpoint.name))?;

    Ok(content.to_string())
}

/// Filters common Whisper silence hallucinations while extracting transcribed text.
pub fn parse_whisper_json(raw: &str) -> Result<String> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| anyhow!("STT returned non-JSON response: {}", e))?;
    if let Some(msg) = val
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        bail!("STT error: {}", msg);
    }
    let text = val
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let norm = text
        .to_ascii_lowercase()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != ' ')
        .trim()
        .to_string();
    if norm.is_empty()
        || matches!(
            norm.as_str(),
            "thank you"
                | "thanks"
                | "thanks for watching"
                | "thank you for watching"
                | "and we'll see you next time"
                | "and well see you next time"
                | "and now i'll see you next time"
                | "and now ill see you next time"
                | "we'll see you next time"
                | "see you next time"
                | "thanks for tuning in"
                | "like and subscribe"
                | "subscribe"
                | "subscribe now"
                | "all right"
                | "alright"
                | "you"
                | "bye"
                | "blank audio"
                | "silence"
        )
        || norm.starts_with("subtitles by")
        || norm.starts_with("and we'll see you")
        || norm.starts_with("and now i'll see you")
        || is_repeated_noise_token(&norm)
    {
        return Ok(String::new());
    }
    Ok(text)
}

fn is_repeated_noise_token(norm: &str) -> bool {
    let words: Vec<&str> = norm
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() < 2 {
        return false;
    }
    let first = words[0];
    let all_same = words.iter().all(|w| *w == first);
    all_same && matches!(first, "click" | "ruh" | "uh" | "um" | "hmm" | "tap")
}

/// Transcribes a 16kHz mono WAV file using ultra-fast Groq Whisper (`whisper-large-v3-turbo`),
/// OpenAI Whisper, or a local `whisper-cli` binary if available.
pub async fn transcribe_wav_file(wav_path: &Path, hint_prompt: &str) -> Result<(String, String)> {
    let prompt = if hint_prompt.trim().is_empty() {
        "TokiyoFall, OpenCode, Safari, Chrome, Gmail, GitHub, Spotify, VS Code, Terminal, Finder"
    } else {
        hint_prompt.trim()
    };

    let mut routes: Vec<(&str, &str, &str, String)> = Vec::new();
    if let Some(key) = env_nonempty("GROQ_API_KEY") {
        routes.push((
            "groq-whisper-v3-turbo",
            "https://api.groq.com/openai/v1/audio/transcriptions",
            "whisper-large-v3-turbo",
            key,
        ));
    }
    if let Some(key) = env_nonempty("OPENAI_API_KEY") {
        routes.push((
            "openai-whisper-1",
            "https://api.openai.com/v1/audio/transcriptions",
            "whisper-1",
            key,
        ));
    }

    let mut last_err = String::new();
    for (route_name, url, model, key) in routes {
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            Command::new("curl")
                .args(["-sS", "--max-time", "3.5", "-X", "POST", url])
                .args(["-H", &format!("Authorization: Bearer {}", key)])
                .args(["-F", &format!("file=@{}", wav_path.to_string_lossy())])
                .args(["-F", &format!("model={}", model)])
                .args(["-F", "language=en"])
                .args(["-F", "temperature=0"])
                .args(["-F", "response_format=json"])
                .args(["-F", &format!("prompt={}", prompt)])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output(),
        )
        .await;

        match out {
            Ok(Ok(res)) if res.status.success() => {
                let raw = String::from_utf8_lossy(&res.stdout);
                match parse_whisper_json(&raw) {
                    Ok(txt) => return Ok((txt, route_name.to_string())),
                    Err(e) => last_err = e.to_string(),
                }
            }
            Ok(Ok(res)) => {
                last_err = format!(
                    "{}: {}",
                    route_name,
                    String::from_utf8_lossy(&res.stderr).trim()
                );
            }
            Ok(Err(e)) => last_err = format!("{}: {}", route_name, e),
            Err(_) => last_err = format!("{} timed out", route_name),
        }
    }

    if last_err.is_empty() {
        bail!("No fast STT API key (GROQ_API_KEY / OPENAI_API_KEY) configured");
    }
    bail!("{}", last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dotenv_lines_without_clobbering_existing_vars() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".env");
        std::fs::write(
            &p,
            "# comment\nTOKIYOFALL_TEST_ENV_KEY=\"abc123\"\nexport TOKIYOFALL_TEST_ENV_TWO='xyz'\n",
        )
        .unwrap();
        load_dotenv_file(&p);
        assert_eq!(std::env::var("TOKIYOFALL_TEST_ENV_KEY").unwrap(), "abc123");
        assert_eq!(std::env::var("TOKIYOFALL_TEST_ENV_TWO").unwrap(), "xyz");
        std::env::remove_var("TOKIYOFALL_TEST_ENV_KEY");
        std::env::remove_var("TOKIYOFALL_TEST_ENV_TWO");
    }

    #[test]
    fn anthropic_messages_url_normalizes_v1_suffix() {
        assert_eq!(
            anthropic_messages_url("https://api.example.com"),
            "https://api.example.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.example.com/v1/"),
            "https://api.example.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://proxy.example.com/claude/v1"),
            "https://proxy.example.com/claude/v1/messages"
        );
    }

    #[test]
    fn vision_model_detection_covers_common_free_models() {
        assert!(is_vision_model_name("opencode/nemotron-3.5-super-vl-free"));
        assert!(is_vision_model_name("nvidia/nemotron-3.5-super-vl:free"));
        assert!(is_vision_model_name("claude-opus-4-8"));
        assert!(!is_vision_model_name("opencode/deepseek-v4.1-flash-free"));
        assert!(!is_vision_model_name("llama3.2:latest"));
    }

    #[test]
    fn filters_whisper_noise_hallucinations_and_parses_json() {
        assert_eq!(parse_whisper_json(r#"{"text":"Thank you."}"#).unwrap(), "");
        assert_eq!(
            parse_whisper_json(r#"{"text":"And we'll see you next time."}"#).unwrap(),
            ""
        );
        assert_eq!(
            parse_whisper_json(r#"{"text":"And now I'll see you next time."}"#).unwrap(),
            ""
        );
        assert_eq!(
            parse_whisper_json(r#"{"text":"click, click, click, click, click."}"#).unwrap(),
            ""
        );
        assert_eq!(
            parse_whisper_json(r#"{"text":"Ruh, Ruh, Ruh"}"#).unwrap(),
            ""
        );
        assert_eq!(
            parse_whisper_json(r#"{"text":"Open Safari and search Rust"}"#).unwrap(),
            "Open Safari and search Rust"
        );
    }
}
