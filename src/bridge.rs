//! Claude reaches simplr's tools through MCP. `claude` spawns
//! `simplr mcp-bridge <socket>`, which just pipes stdio to a Unix socket the
//! TUI listens on. The TUI speaks the (line-delimited JSON-RPC) MCP protocol
//! itself, so tool calls run inside the app that owns the state.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::app::AppEvent;
use crate::tools;

/// The `mcp-bridge` subcommand: stdin -> socket, socket -> stdout.
pub async fn run_bridge(socket: &str) -> Result<()> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("connecting to simplr at {socket}"))?;
    let (mut rd, mut wr) = stream.into_split();
    let up = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut tokio::io::stdin(), &mut wr).await;
    });
    let down = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut rd, &mut tokio::io::stdout()).await;
    });
    // Either side closing means the session is over.
    tokio::select! { _ = up => {}, _ = down => {} }
    Ok(())
}

pub fn listen(path: &Path, tx: mpsc::UnboundedSender<AppEvent>) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, tx.clone()));
        }
    });
    Ok(())
}

async fn serve(stream: UnixStream, tx: mpsc::UnboundedSender<AppEvent>) {
    let (rd, wr) = stream.into_split();
    let wr = std::sync::Arc::new(tokio::sync::Mutex::new(wr));
    let mut lines = BufReader::new(rd).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else { continue }; // notifications need no reply
        let tx = tx.clone();
        let wr = wr.clone();
        // Tool calls can take a while (API round-trips); don't block the next request.
        tokio::spawn(async move {
            let reply = match handle(&msg, &tx).await {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err((code, message)) => {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
                }
            };
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            let _ = wr.lock().await.write_all(&out).await;
        });
    }
}

async fn handle(msg: &Value, tx: &mpsc::UnboundedSender<AppEvent>) -> Result<Value, (i64, String)> {
    let params = &msg["params"];
    match msg["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "simplr", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools::definitions() })),
        "tools/call" => {
            let (reply, rx) = oneshot::channel();
            let name = params["name"].as_str().unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            tx.send(AppEvent::ToolCall { name, args, reply })
                .map_err(|_| (-32603, "simplr is shutting down".to_string()))?;
            let (text, is_error) = match rx.await {
                Ok(Ok(text)) => (text, false),
                Ok(Err(e)) => (format!("{e:#}"), true),
                Err(_) => ("simplr dropped the request".to_string(), true),
            };
            Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
        }
        other => Err((-32601, format!("method not found: {other}"))),
    }
}
