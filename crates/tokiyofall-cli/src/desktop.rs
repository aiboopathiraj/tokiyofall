use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Result;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokiyofall_core::{Rect, TokiyoConfig};
use tokiyofall_platform::PlatformBackend;
use tokiyofall_providers::transcribe_wav_file;

use crate::assistant::{AssistantHub, AssistantIn, AssistantOut};

/// Shared Siri-style orb + multitasking glass dashboard UI embedded cleanly into
/// every binary build (macOS, Windows, Linux) so `tokiyofall desktop` runs zero-asset.
const DESKTOP_HTML: &str = include_str!("../../../apps/macos/ui/index.html");

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct LatestSnapshot {
    status_json: Option<String>,
    ram_json: Option<String>,
}

#[derive(Debug)]
struct HttpRequestHead {
    method: String,
    path: String,
    query: String,
    content_length: usize,
}

/// Runs the cross-platform localhost Desktop HTTP/SSE server and launches a sleek
/// frameless Chromium/Edge app window (or default browser) unless `--no-browser`.
pub async fn run_desktop_server(
    cfg: TokiyoConfig,
    platform: Arc<dyn PlatformBackend>,
    port: u16,
    no_browser: bool,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let bound_port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{}", bound_port);

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<AssistantOut>();
    let (sse_tx, _) = broadcast::channel::<String>(256);
    let snapshot = Arc::new(StdMutex::new(LatestSnapshot::default()));
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

    let sse_tx_fwd = sse_tx.clone();
    let snap_fwd = snapshot.clone();
    let forward_handle = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Ok(line) = serde_json::to_string(&msg) {
                match &msg {
                    AssistantOut::Status { .. } => {
                        if let Ok(mut guard) = snap_fwd.lock() {
                            guard.status_json = Some(line.clone());
                        }
                    }
                    AssistantOut::RamStatus { .. } => {
                        if let Ok(mut guard) = snap_fwd.lock() {
                            guard.ram_json = Some(line.clone());
                        }
                    }
                    _ => {}
                }
                let _ = sse_tx_fwd.send(line);
            }
        }
    });

    let hub = Arc::new(AssistantHub::start(cfg, platform, out_tx.clone()).await?);
    println!("TOKIYOFALL_DESKTOP_URL={}", url);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    tracing::info!("TokiyoFall Desktop listening on {}", url);

    if !no_browser {
        let launch_url = url.clone();
        std::thread::spawn(move || open_desktop_window(&launch_url));
    }

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                let (stream, _) = match accept_res {
                    Ok(pair) => pair,
                    Err(_) => continue,
                };
                let hub_c = hub.clone();
                let sse_tx_c = sse_tx.clone();
                let snap_c = snapshot.clone();
                let shut_c = shutdown_tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_http_connection(stream, hub_c, sse_tx_c, snap_c, shut_c).await {
                        tracing::debug!("desktop HTTP connection closed: {}", e);
                    }
                });
            }
            _ = shutdown_rx.recv() => {
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
        }
    }

    forward_handle.abort();
    match Arc::try_unwrap(hub) {
        Ok(owned_hub) => owned_hub.shutdown().await,
        Err(shared_hub) => {
            let _ = shared_hub.dispatch(AssistantIn::Cancel { task_id: None }).await;
            shared_hub.runtime.shutdown_all().await;
        }
    }
    Ok(())
}

async fn handle_http_connection(
    mut stream: TcpStream,
    hub: Arc<AssistantHub>,
    sse_tx: broadcast::Sender<String>,
    snapshot: Arc<StdMutex<LatestSnapshot>>,
    shutdown_tx: mpsc::Sender<()>,
) -> Result<()> {
    let (head, body) = match read_http_request(&mut stream).await? {
        Some(req) => req,
        None => return Ok(()),
    };

    if head.method.eq_ignore_ascii_case("OPTIONS") {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                DESKTOP_HTML.as_bytes(),
            )
            .await?;
        }
        ("GET", "/api/health") => {
            let disp = hub.platform.display_info().unwrap_or_default();
            let body_json = json!({
                "ok": true,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "display_width": disp.logical_width,
                "display_height": disp.logical_height,
                "sock": hub.sock_path.to_string_lossy(),
            })
            .to_string();
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json",
                body_json.as_bytes(),
            )
            .await?;
        }
        ("GET", "/api/events") => {
            serve_sse_stream(stream, hub, sse_tx, snapshot).await?;
        }
        ("POST", "/api/action") => {
            let raw = String::from_utf8_lossy(&body);
            match serde_json::from_str::<AssistantIn>(&raw) {
                Ok(cmd) => {
                    let keep_going = hub.dispatch(cmd).await;
                    if !keep_going {
                        let _ = shutdown_tx.try_send(());
                    }
                    write_http_response(&mut stream, "200 OK", "application/json", br#"{"ok":true}"#)
                        .await?;
                }
                Err(e) => {
                    let err_body = json!({"ok": false, "error": e.to_string()}).to_string();
                    write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        err_body.as_bytes(),
                    )
                    .await?;
                }
            }
        }
        ("POST", "/api/transcribe") => {
            let id = decode_query_param(&head.query, "id")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let fallback = decode_query_param(&head.query, "fallback").unwrap_or_default();
            let hint = decode_query_param(&head.query, "hint").unwrap_or_default();

            if body.len() < 44 {
                let err_body = json!({"id": id, "text": fallback.trim(), "source": "web-speech"})
                    .to_string();
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    err_body.as_bytes(),
                )
                .await?;
                return Ok(());
            }

            let wav_path =
                std::env::temp_dir().join(format!("tokiyofall-web-{}.wav", uuid::Uuid::new_v4()));
            tokio::fs::write(&wav_path, &body).await?;
            let (text, source) = match transcribe_wav_file(&wav_path, &hint).await {
                Ok((txt, src)) => {
                    let chosen = if txt.trim().is_empty() {
                        fallback.trim().to_string()
                    } else {
                        txt
                    };
                    (chosen, src)
                }
                Err(e) => {
                    tracing::debug!("desktop web WAV STT skipped/failed: {}", e);
                    (fallback.trim().to_string(), "web-speech".to_string())
                }
            };
            let _ = tokio::fs::remove_file(&wav_path).await;
            let resp_json = json!({
                "id": id,
                "text": text,
                "source": source,
            })
            .to_string();
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json",
                resp_json.as_bytes(),
            )
            .await?;
        }
        ("POST", "/api/overlay-test") => {
            let _ = hub.out_tx.send(AssistantOut::OverlayHighlight {
                rect: Rect::new(120.0, 120.0, 220.0, 56.0),
                label: "Desktop Overlay Ready".into(),
                duration_ms: 900,
            });
            write_http_response(&mut stream, "200 OK", "application/json", br#"{"ok":true}"#)
                .await?;
        }
        _ => {
            write_http_response(&mut stream, "404 Not Found", "text/plain", b"Not Found").await?;
        }
    }

    Ok(())
}

async fn serve_sse_stream(
    mut stream: TcpStream,
    hub: Arc<AssistantHub>,
    sse_tx: broadcast::Sender<String>,
    snapshot: Arc<StdMutex<LatestSnapshot>>,
) -> Result<()> {
    let mut rx = sse_tx.subscribe();
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n: connected\n\n";
    stream.write_all(headers.as_bytes()).await?;

    let initial = {
        let guard = snapshot.lock().expect("snapshot lock");
        vec![guard.status_json.clone(), guard.ram_json.clone()]
    };
    for item in initial.into_iter().flatten() {
        let frame = format_sse_event(&item);
        stream.write_all(frame.as_bytes()).await?;
    }
    stream.flush().await?;

    // Also request a fresh live probe snapshot asynchronously so RAM & quota refresh immediately.
    tokio::spawn(async move {
        hub.emit_snapshot().await;
    });

    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    heartbeat.tick().await;
    loop {
        tokio::select! {
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(line) => {
                        let frame = format_sse_event(&line);
                        if stream.write_all(frame.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = heartbeat.tick() => {
                if stream.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

pub fn format_sse_event(json_line: &str) -> String {
    format!("data: {}\n\n", json_line)
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        status,
        content_type,
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<(HttpRequestHead, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            anyhow::bail!("HTTP headers exceeded {} bytes", MAX_HEADER_BYTES);
        }
        let n = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut tmp)).await??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let (head, body_offset) = parse_http_head(&buf[..header_end + 4])?;
    if head.content_length > MAX_BODY_BYTES {
        anyhow::bail!("HTTP body too large ({} bytes)", head.content_length);
    }

    let mut body = Vec::with_capacity(head.content_length);
    if buf.len() > body_offset {
        let take = (buf.len() - body_offset).min(head.content_length);
        body.extend_from_slice(&buf[body_offset..body_offset + take]);
    }
    while body.len() < head.content_length {
        let remaining = head.content_length - body.len();
        let to_read = remaining.min(tmp.len());
        let n =
            tokio::time::timeout(Duration::from_secs(15), stream.read(&mut tmp[..to_read])).await??;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Ok(Some((head, body)))
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_head(raw_headers: &[u8]) -> Result<(HttpRequestHead, usize)> {
    let end = find_double_crlf(raw_headers)
        .ok_or_else(|| anyhow::anyhow!("Missing HTTP header terminator"))?;
    let text = std::str::from_utf8(&raw_headers[..end])?;
    let mut lines = text.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("Empty HTTP request"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_ascii_uppercase();
    let raw_target = parts.next().unwrap_or("/");
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };

    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    Ok((
        HttpRequestHead {
            method,
            path,
            query,
            content_length,
        },
        end + 4,
    ))
}

pub fn decode_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &input[i + 1..i + 3];
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn open_desktop_window(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let app_flag = format!("--app={}", url);
        let candidates = [
            std::env::var("ProgramFiles(x86)")
                .map(|p| format!(r"{}\Microsoft\Edge\Application\msedge.exe", p))
                .ok(),
            std::env::var("ProgramFiles")
                .map(|p| format!(r"{}\Microsoft\Edge\Application\msedge.exe", p))
                .ok(),
            std::env::var("LOCALAPPDATA")
                .map(|p| format!(r"{}\Microsoft\Edge\Application\msedge.exe", p))
                .ok(),
            std::env::var("ProgramFiles")
                .map(|p| format!(r"{}\Google\Chrome\Application\chrome.exe", p))
                .ok(),
            std::env::var("LOCALAPPDATA")
                .map(|p| format!(r"{}\Google\Chrome\Application\chrome.exe", p))
                .ok(),
        ];
        for candidate in candidates.into_iter().flatten() {
            if std::path::Path::new(&candidate).exists() {
                if std::process::Command::new(&candidate)
                    .args([&app_flag, "--window-size=440,620"])
                    .spawn()
                    .is_ok()
                {
                    return;
                }
            }
        }
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let app_flag = format!("--app={}", url);
        for bin in [
            "microsoft-edge",
            "google-chrome",
            "chromium",
            "chromium-browser",
        ] {
            if std::process::Command::new(bin)
                .args([&app_flag, "--window-size=440,620"])
                .spawn()
                .is_ok()
            {
                return;
            }
        }
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_request_head_with_query_and_length() {
        let raw = b"POST /api/transcribe?id=req-1&fallback=open%20safari HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\n\r\nhello";
        let (head, offset) = parse_http_head(raw).unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/api/transcribe");
        assert_eq!(head.query, "id=req-1&fallback=open%20safari");
        assert_eq!(head.content_length, 5);
        assert_eq!(&raw[offset..], b"hello");
    }

    #[test]
    fn decodes_percent_encoded_query_params() {
        let q = "id=tx-7&hint=TokiyoFall%2C+Safari&fallback=hello%20world";
        assert_eq!(decode_query_param(q, "id").as_deref(), Some("tx-7"));
        assert_eq!(
            decode_query_param(q, "hint").as_deref(),
            Some("TokiyoFall, Safari")
        );
        assert_eq!(
            decode_query_param(q, "fallback").as_deref(),
            Some("hello world")
        );
        assert_eq!(decode_query_param(q, "missing"), None);
    }

    #[test]
    fn formats_sse_frames_cleanly() {
        assert_eq!(
            format_sse_event(r#"{"type":"status"}"#),
            "data: {\"type\":\"status\"}\n\n"
        );
    }
}
