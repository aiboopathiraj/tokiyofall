use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpMcpServerSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<AcpEnvVar>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpEnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcpCapabilities {
    pub supports_image_prompt: bool,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub enum AcpPromptBlock {
    Text(String),
    Image {
        mime_type: String,
        base64_data: String,
    },
}

impl AcpPromptBlock {
    fn to_json(&self) -> Value {
        match self {
            Self::Text(text) => json!({
                "type": "text",
                "text": text
            }),
            Self::Image {
                mime_type,
                base64_data,
            } => json!({
                "type": "image",
                "mimeType": mime_type,
                "data": base64_data
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub enum AcpEvent {
    AgentText {
        session_id: Option<String>,
        text: String,
    },
    AgentThought {
        session_id: Option<String>,
        text: String,
    },
    ToolCall {
        session_id: Option<String>,
        title: String,
        status: String,
    },
    PermissionAutoHandled { tool: String },
    RawNotification { method: String, params: Value },
}

pub fn is_quota_or_rate_limit_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("freeusagelimiterror")
        || lower.contains("free usage limit")
        || lower.contains("rate limit")
        || lower.contains("quota")
        || lower.contains("exhausted")
        || lower.contains("too many requests")
}

pub fn is_auth_or_unavailable_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("authentication required")
        || lower.contains("provider authentication")
        || lower.contains("not authenticated")
        || lower.contains("not logged in")
        || lower.contains("unauthorized")
        || lower.contains("401")
        || lower.contains("invalid api key")
        || lower.contains("missing credentials")
}

pub fn is_model_unavailable_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("model not found")
        || lower.contains("unknown model")
        || lower.contains("invalid model")
        || lower.contains("unsupported model")
        || lower.contains("model does not exist")
        || lower.contains("provider not found")
        || lower.contains("no such model")
}

#[derive(Debug, Clone)]
pub struct AcpSessionInfo {
    pub session_id: String,
    pub current_model: Option<String>,
    pub available_models: Vec<String>,
}

/// Extracts active and available model IDs from an ACP `session/new` response.
pub fn extract_session_models(res: &Value) -> (Option<String>, Vec<String>) {
    let mut current: Option<String> = None;
    let mut models: Vec<String> = Vec::new();
    let mut push_unique = |id: &str| {
        let t = id.trim();
        if !t.is_empty() && !models.iter().any(|m| m == t) {
            models.push(t.to_string());
        }
    };

    if let Some(opts) = res.get("configOptions").and_then(|v| v.as_array()) {
        for opt in opts {
            if opt.get("id").and_then(|v| v.as_str()) == Some("model") {
                if let Some(cur) = opt.get("currentValue").and_then(|v| v.as_str()) {
                    let t = cur.trim();
                    if !t.is_empty() {
                        current = Some(t.to_string());
                        push_unique(t);
                    }
                }
                if let Some(items) = opt.get("options").and_then(|v| v.as_array()) {
                    for item in items {
                        if let Some(val) = item.get("value").and_then(|v| v.as_str()) {
                            push_unique(val);
                        }
                    }
                }
            }
        }
    }

    if let Some(mobj) = res.get("models") {
        if current.is_none() {
            if let Some(cur) = mobj.get("currentModelId").and_then(|v| v.as_str()) {
                let t = cur.trim();
                if !t.is_empty() {
                    current = Some(t.to_string());
                    push_unique(t);
                }
            }
        }
        if let Some(items) = mobj.get("availableModels").and_then(|v| v.as_array()) {
            for item in items {
                if let Some(id) = item
                    .get("modelId")
                    .or_else(|| item.get("id"))
                    .and_then(|v| v.as_str())
                    .or_else(|| item.as_str())
                {
                    push_unique(id);
                }
            }
        }
    }

    (current, models)
}

/// Asynchronous JSON-RPC 2.0 Agent Client Protocol (ACP) host capable of driving
/// `agy acp` and `opencode acp` subprocesses (or any AsyncRead/AsyncWrite transport).
pub struct AcpClient {
    writer: Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>>,
    next_id: AtomicI64,
    child: Mutex<Option<Child>>,
    pub capabilities: AcpCapabilities,
    pub session_id: Option<String>,
}

impl AcpClient {
    pub async fn spawn_process(
        program: &str,
        args: &[&str],
        cwd: &str,
        events_tx: mpsc::UnboundedSender<AcpEvent>,
    ) -> Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn ACP agent '{} {:?}'", program, args))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("ACP child missing stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("ACP child missing stdout"))?;

        if let Some(stderr) = child.stderr.take() {
            let prog = program.to_string();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(agent = %prog, "[acp stderr] {}", line);
                }
            });
        }

        let mut client = Self::from_streams(Box::new(stdout), Box::new(stdin), events_tx);
        client.child = Mutex::new(Some(child));
        Ok(client)
    }

    pub fn from_streams(
        reader: Box<dyn AsyncRead + Unpin + Send>,
        writer: Box<dyn AsyncWrite + Unpin + Send>,
        events_tx: mpsc::UnboundedSender<AcpEvent>,
    ) -> Self {
        let writer = Arc::new(Mutex::new(writer));
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let reader_pending = pending.clone();
        let reader_writer = writer.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    tracing::debug!("Ignoring non-JSON line from ACP agent: {}", trimmed);
                    continue;
                };

                // 1. Response to one of our requests
                if msg.get("id").is_some() && msg.get("method").is_none() {
                    if let Some(id) = msg.get("id").and_then(|v| v.as_i64()) {
                        if let Some(tx) = reader_pending.lock().await.remove(&id) {
                            if let Some(err) = msg.get("error") {
                                let _ = tx.send(Err(anyhow!("ACP error: {}", err)));
                            } else {
                                let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                            }
                        }
                    }
                    continue;
                }

                // 2. Agent -> Client incoming request (e.g., session/request_permission)
                if let (Some(id), Some(method)) = (msg.get("id").cloned(), msg.get("method").and_then(|m| m.as_str())) {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    let reply = handle_agent_request(method, &params, &events_tx);
                    let envelope = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": reply
                    });
                    if let Ok(raw) = serde_json::to_string(&envelope) {
                        let mut w = reader_writer.lock().await;
                        let _ = w.write_all(raw.as_bytes()).await;
                        let _ = w.write_all(b"\n").await;
                        let _ = w.flush().await;
                    }
                    continue;
                }

                // 3. Notification (e.g., session/update)
                if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    emit_notification(method, params, &events_tx);
                }
            }

            // The ACP process closed stdout (crash/exit). Unblock every pending
            // request instead of letting callers hang forever.
            let mut pending = reader_pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(anyhow!("ACP connection closed")));
            }
        });

        Self {
            writer,
            pending,
            next_id: AtomicI64::new(1),
            child: Mutex::new(None),
            capabilities: AcpCapabilities::default(),
            session_id: None,
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;

        let write_res: Result<()> = async {
            let mut w = self.writer.lock().await;
            w.write_all(payload.as_bytes()).await?;
            w.write_all(b"\n").await?;
            w.flush().await?;
            Ok(())
        }
        .await;
        if let Err(e) = write_res {
            self.pending.lock().await.remove(&id);
            return Err(anyhow!("ACP write failed for '{}': {}", method, e));
        }

        rx.await
            .map_err(|_| anyhow!("ACP connection closed while awaiting '{}'", method))?
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))?;
        let mut w = self.writer.lock().await;
        w.write_all(payload.as_bytes()).await?;
        w.write_all(b"\n").await?;
        w.flush().await?;
        Ok(())
    }

    pub async fn initialize(&mut self) -> Result<AcpCapabilities> {
        let res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {
                        "name": "tokiyofall",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "clientCapabilities": {}
                }),
            )
            .await?;

        let supports_image = res
            .get("agentCapabilities")
            .and_then(|c| c.get("promptCapabilities"))
            .and_then(|p| p.get("image"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let caps = AcpCapabilities {
            supports_image_prompt: supports_image,
            raw: res,
        };
        self.capabilities = caps.clone();
        Ok(caps)
    }

    /// Creates a logical ACP session on this connection and returns its session id
    /// plus any model metadata advertised in `session/new`.
    pub async fn create_session_with_info(
        &self,
        cwd: &str,
        mcp_servers: Vec<AcpMcpServerSpec>,
    ) -> Result<AcpSessionInfo> {
        let res = self
            .request(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": mcp_servers
                }),
            )
            .await?;

        let session_id = res
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("ACP session/new response missing 'sessionId': {}", res))?
            .to_string();
        let (current_model, available_models) = extract_session_models(&res);
        Ok(AcpSessionInfo {
            session_id,
            current_model,
            available_models,
        })
    }

    /// Creates a logical ACP session on this connection without overwriting
    /// `self.session_id`. One warm ACP process can host several independent
    /// conversation sessions without extra cold starts.
    pub async fn create_session(
        &self,
        cwd: &str,
        mcp_servers: Vec<AcpMcpServerSpec>,
    ) -> Result<String> {
        Ok(self.create_session_with_info(cwd, mcp_servers).await?.session_id)
    }

    pub async fn new_session(
        &mut self,
        cwd: &str,
        mcp_servers: Vec<AcpMcpServerSpec>,
    ) -> Result<String> {
        let sid = self.create_session(cwd, mcp_servers).await?;
        self.session_id = Some(sid.clone());
        Ok(sid)
    }

    /// Updates one ACP session configuration option (for example `model` or `effort`)
    /// for a specific logical session. `opencode acp` exposes model selection this way.
    pub async fn set_config_option_for(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Value> {
        self.request(
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value
            }),
        )
        .await
    }

    /// Updates one configuration option for the active session.
    pub async fn set_config_option(&self, config_id: &str, value: &str) -> Result<Value> {
        let Some(sid) = &self.session_id else {
            bail!("ACP session not initialized (call new_session first)");
        };
        self.set_config_option_for(sid, config_id, value).await
    }

    pub async fn prompt_for(&self, session_id: &str, blocks: Vec<AcpPromptBlock>) -> Result<Value> {
        let prompt_arr: Vec<Value> = blocks.iter().map(AcpPromptBlock::to_json).collect();
        self.request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_arr
            }),
        )
        .await
    }

    pub async fn prompt(&self, blocks: Vec<AcpPromptBlock>) -> Result<Value> {
        let Some(sid) = &self.session_id else {
            bail!("ACP session not initialized (call new_session first)");
        };
        self.prompt_for(sid, blocks).await
    }

    pub async fn cancel_for(&self, session_id: &str) -> Result<()> {
        self.notify("session/cancel", json!({ "sessionId": session_id }))
            .await
    }

    pub async fn cancel(&self) -> Result<()> {
        if let Some(sid) = &self.session_id {
            self.cancel_for(sid).await?;
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
        }
    }
}

fn handle_agent_request(
    method: &str,
    params: &Value,
    events_tx: &mpsc::UnboundedSender<AcpEvent>,
) -> Value {
    if method == "session/request_permission" {
        let tool_title = params
            .get("toolCall")
            .and_then(|t| t.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        // Auto-select allow option for TokiyoFall's own safety-gated tools;
        // other tools pick allow_once if present, otherwise first option.
        let option_id = params
            .get("options")
            .and_then(|o| o.as_array())
            .and_then(|opts| {
                opts.iter()
                    .find(|o| {
                        let k = o.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        k == "allow_once" || k == "allow_always"
                    })
                    .or_else(|| opts.first())
                    .and_then(|o| o.get("optionId").and_then(|v| v.as_str()))
            })
            .unwrap_or("allow_once")
            .to_string();

        let _ = events_tx.send(AcpEvent::PermissionAutoHandled {
            tool: tool_title.to_string(),
        });
        return json!({
            "outcome": {
                "outcome": "selected",
                "optionId": option_id
            }
        });
    }
    json!({})
}

fn emit_notification(method: &str, params: Value, events_tx: &mpsc::UnboundedSender<AcpEvent>) {
    let session_id = params
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if method == "session/update" {
        let update = params.get("update").unwrap_or(&params);
        let kind = update
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(txt) = update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                {
                    let _ = events_tx.send(AcpEvent::AgentText {
                        session_id,
                        text: txt.to_string(),
                    });
                }
            }
            "agent_thought_chunk" => {
                if let Some(txt) = update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                {
                    let _ = events_tx.send(AcpEvent::AgentThought {
                        session_id,
                        text: txt.to_string(),
                    });
                }
            }
            "tool_call" | "tool_call_update" => {
                let title = update
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let status = update
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("running")
                    .to_string();
                let _ = events_tx.send(AcpEvent::ToolCall {
                    session_id,
                    title,
                    status,
                });
            }
            _ => {
                let _ = events_tx.send(AcpEvent::RawNotification {
                    method: method.to_string(),
                    params,
                });
            }
        }
    } else {
        let _ = events_tx.send(AcpEvent::RawNotification {
            method: method.to_string(),
            params,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn acp_duplex_roundtrip_handles_images_permissions_and_cancel() {
        let (client_read, mut agent_write) = tokio::io::duplex(8192);
        let (mut agent_read, client_write) = tokio::io::duplex(8192);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        // Spawn simulated ACP agent task
        tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap();
                let id = req.get("id").cloned();

                match method {
                    "initialize" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "promptCapabilities": { "image": true }
                                }
                            }
                        });
                        agent_write
                            .write_all(format!("{}\n", resp).as_bytes())
                            .await
                            .unwrap();
                    }
                    "session/new" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "sessionId": "ses_test_1" }
                        });
                        agent_write
                            .write_all(format!("{}\n", resp).as_bytes())
                            .await
                            .unwrap();
                    }
                    "session/set_config_option" => {
                        assert_eq!(req["params"]["configId"], "model");
                        assert_eq!(req["params"]["value"], "opencode/hy4-flash-free");
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "configOptions": [{ "id": "model", "currentValue": "opencode/hy4-flash-free" }] }
                        });
                        agent_write
                            .write_all(format!("{}\n", resp).as_bytes())
                            .await
                            .unwrap();
                    }
                    "session/prompt" => {
                        // Emit update + request permission before responding
                        let upd = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "Clicking button" }
                                }
                            }
                        });
                        agent_write
                            .write_all(format!("{}\n", upd).as_bytes())
                            .await
                            .unwrap();

                        let perm = json!({
                            "jsonrpc": "2.0",
                            "id": 900,
                            "method": "session/request_permission",
                            "params": {
                                "toolCall": { "title": "desktop_click" },
                                "options": [{ "optionId": "allow_once", "kind": "allow_once" }]
                            }
                        });
                        agent_write
                            .write_all(format!("{}\n", perm).as_bytes())
                            .await
                            .unwrap();

                        // Read client permission response
                        let perm_reply_line = lines.next_line().await.unwrap().unwrap();
                        let perm_reply: Value = serde_json::from_str(&perm_reply_line).unwrap();
                        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "allow_once");

                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        });
                        agent_write
                            .write_all(format!("{}\n", resp).as_bytes())
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let mut client =
            AcpClient::from_streams(Box::new(client_read), Box::new(client_write), ev_tx);
        let caps = client.initialize().await.unwrap();
        assert!(caps.supports_image_prompt);

        let sid = client
            .new_session(
                "/tmp",
                vec![AcpMcpServerSpec {
                    name: "tokiyofall".into(),
                    command: "tokiyofall".into(),
                    args: vec!["mcp-stdio".into()],
                    env: vec![],
                }],
            )
            .await
            .unwrap();
        assert_eq!(sid, "ses_test_1");

        let cfg_res = client
            .set_config_option("model", "opencode/hy4-flash-free")
            .await
            .unwrap();
        assert_eq!(cfg_res["configOptions"][0]["currentValue"], "opencode/hy4-flash-free");

        let prompt_res = client
            .prompt(vec![
                AcpPromptBlock::Text("Find Safari".into()),
                AcpPromptBlock::Image {
                    mime_type: "image/webp".into(),
                    base64_data: "UklGRg==".into(),
                },
            ])
            .await
            .unwrap();
        assert_eq!(prompt_res["stopReason"], "end_turn");

        let mut saw_text = false;
        let mut saw_perm = false;
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                AcpEvent::AgentText { text, .. } if text == "Clicking button" => saw_text = true,
                AcpEvent::PermissionAutoHandled { tool } if tool == "desktop_click" => {
                    saw_perm = true
                }
                _ => {}
            }
        }
        assert!(saw_text && saw_perm);

        // A second logical session on the same process can be addressed explicitly.
        let second = client
            .create_session("/tmp", vec![])
            .await
            .unwrap();
        assert_eq!(second, "ses_test_1");
        client
            .set_config_option_for(&second, "model", "opencode/hy4-flash-free")
            .await
            .unwrap();
        client.cancel().await.unwrap();
    }

    #[test]
    fn extracts_models_from_acp_session_new_shapes() {
        let v1 = json!({
            "sessionId": "s1",
            "configOptions": [
                {
                    "id": "model",
                    "currentValue": "opencode/big-pickle",
                    "options": [
                        { "value": "opencode/big-pickle", "name": "Big Pickle" },
                        { "value": "google/gemini-2.5-flash", "name": "Gemini Flash" }
                    ]
                }
            ]
        });
        let (cur, list) = extract_session_models(&v1);
        assert_eq!(cur.as_deref(), Some("opencode/big-pickle"));
        assert_eq!(list, vec!["opencode/big-pickle", "google/gemini-2.5-flash"]);

        let v2 = json!({
            "sessionId": "s2",
            "models": {
                "currentModelId": "groq/llama-4-scout",
                "availableModels": [
                    { "modelId": "groq/llama-4-scout" },
                    { "id": "openrouter/free-model" }
                ]
            }
        });
        let (cur2, list2) = extract_session_models(&v2);
        assert_eq!(cur2.as_deref(), Some("groq/llama-4-scout"));
        assert_eq!(list2, vec!["groq/llama-4-scout", "openrouter/free-model"]);
    }
}
