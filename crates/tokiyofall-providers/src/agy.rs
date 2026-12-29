use std::process::Stdio;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyQuotaSummary {
    pub weekly_remaining: Option<f64>,
    pub five_hour_remaining: Option<f64>,
    pub min_remaining: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyProbe {
    pub installed: bool,
    pub version: Option<String>,
    pub quota: Option<AgyQuotaSummary>,
    pub usage_json: Option<Value>,
    pub note: Option<String>,
}

pub fn parse_agy_quota(usage: &Value) -> Option<AgyQuotaSummary> {
    let groups = usage
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())?;

    let mut weekly: Option<f64> = None;
    let mut five_hour: Option<f64> = None;
    let mut min_rem: Option<f64> = None;

    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(|b| b.as_array()) else {
            continue;
        };
        for b in buckets {
            let Some(frac) = b.get("remaining_fraction").and_then(|f| f.as_f64()) else {
                continue;
            };
            min_rem = Some(min_rem.map_or(frac, |m| m.min(frac)));
            match b.get("window").and_then(|w| w.as_str()) {
                Some("weekly") => weekly = Some(weekly.map_or(frac, |w| w.min(frac))),
                Some("5h") => five_hour = Some(five_hour.map_or(frac, |h| h.min(frac))),
                _ => {}
            }
        }
    }

    if min_rem.is_none() {
        return None;
    }

    Some(AgyQuotaSummary {
        weekly_remaining: weekly,
        five_hour_remaining: five_hour,
        min_remaining: min_rem,
    })
}

pub async fn probe_agy(binary: &str) -> AgyProbe {
    let ver_out = crate::provider_command(binary)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    let Ok(ver) = ver_out else {
        return AgyProbe {
            installed: false,
            version: None,
            quota: None,
            usage_json: None,
            note: Some(format!("'{}' binary not found in PATH", binary)),
        };
    };

    let version = if ver.status.success() {
        Some(String::from_utf8_lossy(&ver.stdout).trim().to_string())
    } else {
        None
    };

    let usage_out = crate::provider_command(binary)
        .args(["usage", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    let (usage_json, note) = match usage_out {
        Ok(out) if out.status.success() => {
            let txt = String::from_utf8_lossy(&out.stdout);
            match serde_json::from_str::<Value>(txt.trim()) {
                Ok(v) => (Some(v), None),
                Err(_) => (None, Some(format!("non-JSON usage output: {}", txt.trim()))),
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            (
                None,
                Some(if err.is_empty() {
                    "agy usage returned non-zero status (check `agy login` or sandbox permissions)".into()
                } else {
                    err.lines().last().unwrap_or(&err).to_string()
                }),
            )
        }
        Err(e) => (None, Some(e.to_string())),
    };

    let quota = usage_json.as_ref().and_then(parse_agy_quota);

    AgyProbe {
        installed: true,
        version,
        quota,
        usage_json,
        note,
    }
}

/// Runs a fast single-turn headless `agy -p` command using `stream-json` input/output
/// (supports multimodal base64 images directly when ACP is not used).
pub async fn run_agy_print_json(
    binary: &str,
    model: &str,
    effort: &str,
    prompt_text: &str,
    image_base64: Option<(&str, &str)>,
    sandbox: bool,
) -> Result<Vec<Value>> {
    let mut cmd = crate::provider_command(binary);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--model",
        model,
        "--effort",
        effort,
    ]);
    if sandbox {
        cmd.arg("--sandbox");
    }

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to launch '{} -p'", binary))?;

    let mut content = vec![json!({ "type": "text", "text": prompt_text })];
    if let Some((mime, b64)) = image_base64 {
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": mime,
                "data": b64
            }
        }));
    }

    let msg = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content
        }
    });

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(format!("{}\n", msg).as_bytes())
            .await?;
        stdin.shutdown().await?;
    }

    let out = child.wait_with_output().await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("agy -p exited with {}: {}", out.status, stderr);
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut events = Vec::new();
    for line in stdout.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            events.push(v);
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_usage_json_buckets() {
        let sample = json!({
            "command": {
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [
                            { "window": "weekly", "remaining_fraction": 0.0836 },
                            { "window": "5h", "remaining_fraction": 0.8271 }
                        ]
                    }]
                }
            }
        });
        let parsed = parse_agy_quota(&sample).unwrap();
        assert!((parsed.weekly_remaining.unwrap() - 0.0836).abs() < 1e-6);
        assert!((parsed.five_hour_remaining.unwrap() - 0.8271).abs() < 1e-6);
        assert!((parsed.min_remaining.unwrap() - 0.0836).abs() < 1e-6);
    }
}
