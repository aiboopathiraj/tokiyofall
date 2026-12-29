use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeProbe {
    pub installed: bool,
    pub version: Option<String>,
    pub authenticated: bool,
    pub serve_reachable: bool,
    pub proxy_warning: Option<String>,
    pub note: Option<String>,
    #[serde(default)]
    pub available_models: Vec<String>,
}

pub fn parse_opencode_models(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let cleaned = line.trim();
        if cleaned.is_empty()
            || cleaned.starts_with('#')
            || cleaned.starts_with('─')
            || cleaned.starts_with("Provider")
            || cleaned.starts_with("Model")
        {
            continue;
        }
        // Take first whitespace-delimited token matching `provider/model`
        for tok in cleaned.split_whitespace() {
            let tok = tok.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '`'));
            if tok.contains('/') && !tok.starts_with("http://") && !tok.starts_with("https://") {
                if !out.iter().any(|existing| existing == tok) {
                    out.push(tok.to_string());
                }
                break;
            }
        }
    }
    out
}

pub fn parse_opencode_auth_list(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" || trimmed == "{}" || trimmed == "null" {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("no credentials")
        || lower.contains("no auth")
        || lower.contains("none configured")
        || lower.contains("0 providers")
    {
        return false;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(arr) = val.as_array() {
            return !arr.is_empty();
        }
        if let Some(obj) = val.as_object() {
            return !obj.is_empty();
        }
    }
    // Check for at least one non-header line / provider entry
    trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("─") && !l.starts_with("Provider"))
        .count()
        > 0
}

pub async fn probe_opencode(binary: &str, serve_url: &str) -> OpenCodeProbe {
    let proxy_warning = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .map(|_| {
            "Proxy env var detected; shared proxies/VPNs can trigger OpenCode FreeUsageLimitError"
                .to_string()
        });

    let ver_out = crate::provider_command(binary)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    let serve_reachable = check_serve_health(serve_url).await;

    let Ok(ver) = ver_out else {
        return OpenCodeProbe {
            installed: false,
            version: None,
            authenticated: false,
            serve_reachable,
            proxy_warning,
            note: Some(format!(
                "'{}' not found in PATH (install OpenCode v2.x and run `opencode auth login`)",
                binary
            )),
            available_models: Vec::new(),
        };
    };

    let version = if ver.status.success() {
        Some(String::from_utf8_lossy(&ver.stdout).trim().to_string())
    } else {
        None
    };

    let auth_out = crate::provider_command(binary)
        .args(["auth", "list", "--format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    let authenticated = match auth_out {
        Ok(out) if out.status.success() => {
            parse_opencode_auth_list(&String::from_utf8_lossy(&out.stdout))
        }
        _ => {
            // Fallback to plain `opencode auth list`
            match crate::provider_command(binary)
                .args(["auth", "list"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
            {
                Ok(out) if out.status.success() => {
                    parse_opencode_auth_list(&String::from_utf8_lossy(&out.stdout))
                }
                _ => false,
            }
        }
    };

    let available_models = if authenticated {
        match tokio::time::timeout(
            Duration::from_millis(1000),
            crate::provider_command(binary)
                .arg("models")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        {
            Ok(Ok(out)) if out.status.success() => {
                parse_opencode_models(&String::from_utf8_lossy(&out.stdout))
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let mut notes: Vec<String> = Vec::new();
    if let Some(v) = version.as_deref() {
        if v.starts_with('1') || v.starts_with("v1") {
            notes.push("OpenCode v1.x detected; upgrade to OpenCode v2.x for free-tier routing".into());
        }
    }
    if !authenticated {
        notes.push("Not authenticated: run `opencode auth login` (or `/connect` inside opencode)".into());
    }

    OpenCodeProbe {
        installed: true,
        version,
        authenticated,
        serve_reachable,
        proxy_warning,
        note: if notes.is_empty() {
            None
        } else {
            Some(notes.join(" | "))
        },
        available_models,
    }
}

async fn check_serve_health(serve_url: &str) -> bool {
    let client = OpenCodeServeClient::new(serve_url, None);
    matches!(
        tokio::time::timeout(Duration::from_millis(350), client.get_raw("/doc")).await,
        Ok(Ok((status, _))) if (200..300).contains(&status)
    )
}

fn parse_http_host_port(base_url: &str) -> Result<(String, String)> {
    let stripped = base_url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("OpenCodeServeClient only supports local http:// URLs, got '{}'", base_url))?;
    let (host_port, base_path) = match stripped.split_once('/') {
        Some((hp, rest)) => (hp.to_string(), format!("/{}", rest.trim_end_matches('/'))),
        None => (stripped.to_string(), String::new()),
    };
    let normalized = if host_port.contains(':') {
        host_port
    } else {
        format!("{}:80", host_port)
    };
    Ok((normalized, base_path))
}

/// Lightweight HTTP/1.1 client for a local `opencode serve` instance
/// (`http://127.0.0.1:4096`) to eliminate CLI cold-start overhead.
pub struct OpenCodeServeClient {
    base_url: String,
    basic_auth_header: Option<String>,
}

impl OpenCodeServeClient {
    pub fn new(base_url: impl Into<String>, basic_auth_header: Option<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            basic_auth_header,
        }
    }

    pub async fn create_session(&self, title: &str) -> Result<String> {
        let res = self
            .post_json("/session", json!({ "title": title }))
            .await?;
        res.get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("opencode serve /session missing 'id': {}", res))
    }

    pub async fn send_message(
        &self,
        session_id: &str,
        model_id: &str,
        prompt_text: &str,
        image_data_url: Option<&str>,
    ) -> Result<Value> {
        let mut parts = vec![json!({ "type": "text", "text": prompt_text })];
        if let Some(url) = image_data_url {
            parts.push(json!({
                "type": "file",
                "mime": "image/webp",
                "url": url
            }));
        }

        let (provider_id, model_name) = model_id
            .split_once('/')
            .unwrap_or(("opencode", model_id));

        self.post_json(
            &format!("/session/{}/message", session_id),
            json!({
                "model": {
                    "providerID": provider_id,
                    "modelID": model_name
                },
                "parts": parts
            }),
        )
        .await
    }

    pub async fn get_raw(&self, path: &str) -> Result<(u16, String)> {
        self.request_http("GET", path, None).await
    }

    async fn post_json(&self, path: &str, body: Value) -> Result<Value> {
        let payload = serde_json::to_string(&body)?;
        let (status, text) = self.request_http("POST", path, Some(&payload)).await?;
        if !(200..300).contains(&status) {
            bail!("opencode serve {} returned {}: {}", path, status, text);
        }
        Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text })))
    }

    async fn request_http(&self, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String)> {
        let (addr, base_path) = parse_http_host_port(&self.base_url)?;
        let full_path = format!("{}{}", base_path, path);
        let stream = TcpStream::connect(&addr).await?;
        self.request_over_stream(stream, &addr, method, &full_path, body)
            .await
    }

    pub async fn request_over_stream<S>(
        &self,
        mut stream: S,
        host: &str,
        method: &str,
        full_path: &str,
        body: Option<&str>,
    ) -> Result<(u16, String)>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            method, full_path, host
        );
        if let Some(auth) = &self.basic_auth_header {
            req.push_str(&format!("Authorization: {}\r\n", auth));
        }
        if let Some(b) = body {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
            req.push_str("\r\n");
            req.push_str(b);
        } else {
            req.push_str("\r\n");
        }

        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        let text = String::from_utf8_lossy(&raw);
        let (head, resp_body) = text
            .split_once("\r\n\r\n")
            .ok_or_else(|| anyhow!("Malformed HTTP response from opencode serve"))?;
        let status_line = head.lines().next().unwrap_or("");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(500);
        Ok((status, resp_body.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn serve_client_formats_http_and_parses_json_response() {
        let (client_stream, mut server_stream) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let n = server_stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /session/ses_oc_1/message HTTP/1.1"));
            assert!(req.contains("hy4-flash-free"));
            assert!(req.contains("Click Safari"));

            let body = r#"{"ok":true,"id":"msg_1"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            server_stream.write_all(resp.as_bytes()).await.unwrap();
            server_stream.shutdown().await.unwrap();
        });

        let client = OpenCodeServeClient::new("http://127.0.0.1:4096", None);
        let payload = json!({
            "model": { "providerID": "opencode", "modelID": "hy4-flash-free" },
            "parts": [{ "type": "text", "text": "Click Safari" }]
        })
        .to_string();
        let (status, resp_body) = client
            .request_over_stream(
                client_stream,
                "127.0.0.1:4096",
                "POST",
                "/session/ses_oc_1/message",
                Some(&payload),
            )
            .await
            .unwrap();
        assert_eq!(status, 200);
        let val: Value = serde_json::from_str(&resp_body).unwrap();
        assert_eq!(val["ok"], true);
    }

    #[test]
    fn detects_empty_vs_populated_opencode_auth() {
        assert!(!parse_opencode_auth_list(""));
        assert!(!parse_opencode_auth_list("[]"));
        assert!(!parse_opencode_auth_list("No credentials configured"));
        assert!(parse_opencode_auth_list(r#"[{"provider":"opencode"}]"#));
    }

    #[test]
    fn parses_opencode_models_output() {
        let raw = "\
Provider  Model
opencode/big-pickle
google/gemini-2.5-flash  (free)
https://ignore.example.com/foo
opencode/big-pickle
";
        assert_eq!(
            parse_opencode_models(raw),
            vec!["opencode/big-pickle", "google/gemini-2.5-flash"]
        );
    }
}
