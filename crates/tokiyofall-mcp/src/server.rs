use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::tools::DesktopToolEngine;

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

pub async fn run_stdio_mcp_server(engine: Arc<DesktopToolEngine>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();
    let mut writer = tokio::io::BufWriter::new(stdout);

    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_mcp_line(engine.as_ref(), trimmed).await {
            let serialized = serde_json::to_string(&resp)?;
            writer.write_all(serialized.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

pub async fn handle_mcp_line(engine: &DesktopToolEngine, raw_line: &str) -> Option<Value> {
    let req: JsonRpcRequest = match serde_json::from_str(raw_line) {
        Ok(r) => r,
        Err(e) => {
            return Some(
                serde_json::to_value(JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {}", e),
                    }),
                })
                .unwrap(),
            );
        }
    };

    // Notifications (no id) do not receive a JSON-RPC response
    let id = req.id?;

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "tokiyofall-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            error: None,
        },
        "ping" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({})),
            error: None,
        },
        "tools/list" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({
                "tools": DesktopToolEngine::tool_definitions()
            })),
            error: None,
        },
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let out = engine.call_tool(name, args).await;
            JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(serde_json::to_value(out).unwrap()),
                error: None,
            }
        }
        other => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("Method not found: {}", other),
            }),
        },
    };

    Some(serde_json::to_value(resp).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokiyofall_core::{TokiyoConfig, WindowInfo};
    use tokiyofall_overlay::TerminalOverlay;
    use tokiyofall_platform::mock::{MockPlatform, RecordedAction};

    use crate::tools::{AutoApproveConfirm, DenyAllConfirm};

    #[tokio::test]
    async fn mcp_observe_and_batch_steps_work_end_to_end() {
        let platform = Arc::new(MockPlatform::default());
        let engine = DesktopToolEngine::new(
            platform.clone(),
            TokiyoConfig::default(),
            TerminalOverlay::new(),
            Arc::new(AutoApproveConfirm),
            None,
            Arc::new(AtomicBool::new(false)),
        );

        let init = handle_mcp_line(
            &engine,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "tokiyofall-mcp");

        let obs = handle_mcp_line(
            &engine,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"include_image":true,"som_marks":true}}}"#,
        )
        .await
        .unwrap();
        let content = obs["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "image");

        // Batch click element 1 + type + submit
        let batch = handle_mcp_line(
            &engine,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_run_steps","arguments":{"steps":[{"action":"click","element_id":1},{"action":"type","text":"rust 1.89","submit":true}]}}}"#,
        )
        .await
        .unwrap();
        assert_eq!(batch["result"]["isError"], false);

        let recorded = platform.actions.lock();
        assert!(matches!(recorded[0], RecordedAction::Click { .. }));
        assert!(matches!(recorded[1], RecordedAction::Type(ref s) if s == "rust 1.89"));
        assert!(matches!(recorded[2], RecordedAction::Hotkey(_)));
    }

    #[tokio::test]
    async fn safety_gate_denies_high_risk_step_in_batch() {
        let platform = Arc::new(MockPlatform::default());
        let engine = DesktopToolEngine::new(
            platform.clone(),
            TokiyoConfig::default(),
            TerminalOverlay::new(),
            Arc::new(DenyAllConfirm),
            None,
            Arc::new(AtomicBool::new(false)),
        );

        let batch = handle_mcp_line(
            &engine,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"desktop_run_steps","arguments":{"steps":[{"action":"type","text":"sudo rm -rf /tmp/demo"}]}}}"#,
        )
        .await
        .unwrap();
        let text = batch["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["completed_steps"], 0);
        assert!(parsed["stop_reason"]
            .as_str()
            .unwrap()
            .starts_with("confirmation_denied:"));
        assert!(platform.actions.lock().is_empty());

        // Ensure window-change test also resets cleanly without breaking compilation
        *platform.window.lock() = WindowInfo {
            app_name: "Notes".into(),
            bundle_id: "com.apple.Notes".into(),
            title: "Note".into(),
            pid: 99,
        };
    }
}
