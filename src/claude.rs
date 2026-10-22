//! A long-lived headless `claude` session speaking stream-json on stdio, the
//! same protocol the Agent SDKs use. It runs with no user settings, only
//! simplr's MCP server, and one built-in tool: `SendMessage`, so other Claude
//! sessions on this machine can ask it things (it shows up as `simplr`).

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

use crate::app::AppEvent;

#[derive(Debug)]
pub enum ClaudeEvent {
    Ready {
        model: String,
    },
    /// A new assistant message started streaming.
    MessageStart,
    TextDelta(String),
    ToolUse {
        name: String,
    },
    TurnDone {
        cost_usd: f64,
        error: Option<String>,
    },
    /// Predicted next user prompt, offered after a turn.
    Suggestion(String),
    /// Another Claude session messaged this one; a turn answering it follows.
    PeerMessage {
        from: String,
        text: String,
    },
    /// Reply to `set_model`, the only control request we send.
    ModelSet {
        error: Option<String>,
    },
    Exited(String),
}

pub struct Claude {
    stdin: ChildStdin,
    _child: Child,
}

impl Claude {
    /// `session` tags every event this process sends, so the app can ignore a
    /// replaced one winding down.
    pub fn spawn(
        session: u64,
        model: &str,
        system_prompt: &str,
        socket: &Path,
        tx: mpsc::UnboundedSender<AppEvent>,
    ) -> Result<Self> {
        let exe = std::env::current_exe()?;
        let mcp = json!({
            "mcpServers": {
                "simplr": {
                    "command": exe,
                    "args": ["mcp-bridge", socket],
                },
            },
        });
        let mut child = Command::new("claude")
            .args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--prompt-suggestions",
                // Echoes user messages, which is how peer messages show up.
                "--replay-user-messages",
                "--name",
                "simplr",
                "--tools",
                "SendMessage",
                "--strict-mcp-config",
                "--allowedTools",
                "mcp__simplr,SendMessage",
                "--setting-sources",
                "",
                "--no-session-persistence",
                "--model",
                model,
                "--system-prompt",
                system_prompt,
                "--mcp-config",
            ])
            .arg(mcp.to_string())
            // A handful of tools: load them up front rather than via tool search.
            .env("ENABLE_TOOL_SEARCH", "false")
            // Keep it out of any project dir so no CLAUDE.md gets picked up.
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting `claude` (is Claude Code installed and on PATH?)")?;

        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stdin = child.stdin.take().unwrap();

        let err_tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let tail = err_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let mut t = tail.lock().unwrap();
                t.push_str(&l);
                t.push('\n');
                if t.len() > 4000 {
                    let cut = t.len() - 4000;
                    *t = t[cut..].to_string();
                }
            }
        });

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                for ev in parse(&v) {
                    if tx.send(AppEvent::Claude(session, ev)).is_err() {
                        return;
                    }
                }
            }
            let tail = err_tail.lock().unwrap().trim().to_string();
            let _ = tx.send(AppEvent::Claude(session, ClaudeEvent::Exited(tail)));
        });

        Ok(Self { stdin, _child: child })
    }

    pub async fn send(&mut self, text: &str) -> Result<()> {
        self.write(&json!({ "type": "user", "message": { "role": "user", "content": text } }))
            .await
    }

    /// Switches model for the following turns, keeping the conversation.
    /// The CLI checks the name; the answer comes back as `ModelSet`.
    pub async fn set_model(&mut self, model: &str) -> Result<()> {
        self.write(&json!({
            "type": "control_request",
            "request_id": "set_model",
            "request": { "subtype": "set_model", "model": model },
        }))
        .await
    }

    async fn write(&mut self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        self.stdin.write_all(&line).await?;
        self.stdin.flush().await?;
        Ok(())
    }
}

fn parse(v: &Value) -> Vec<ClaudeEvent> {
    match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" => {
            vec![ClaudeEvent::Ready {
                model: v["model"].as_str().unwrap_or("?").to_string(),
            }]
        }
        Some("stream_event") => {
            let ev = &v["event"];
            match ev["type"].as_str() {
                Some("message_start") => vec![ClaudeEvent::MessageStart],
                Some("content_block_delta") if ev["delta"]["type"] == "text_delta" => {
                    vec![ClaudeEvent::TextDelta(
                        ev["delta"]["text"].as_str().unwrap_or("").to_string(),
                    )]
                }
                _ => vec![],
            }
        }
        // Text already arrived via deltas; full messages only matter for tool calls.
        Some("assistant") => v["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| {
                let name = b["name"].as_str().unwrap_or("?");
                ClaudeEvent::ToolUse {
                    name: name.strip_prefix("mcp__simplr__").unwrap_or(name).to_string(),
                }
            })
            .collect(),
        // Our own messages and tool results are echoed too; only peer messages matter.
        Some("user") => v["message"]["content"].as_str().map(peer_messages).unwrap_or_default(),
        Some("prompt_suggestion") => v["suggestion"]
            .as_str()
            .map(|s| vec![ClaudeEvent::Suggestion(s.trim().to_string())])
            .unwrap_or_default(),
        Some("control_response") => vec![ClaudeEvent::ModelSet {
            error: (v["response"]["subtype"] != "success")
                .then(|| v["response"]["error"].as_str().unwrap_or("failed").to_string()),
        }],
        Some("result") => vec![ClaudeEvent::TurnDone {
            cost_usd: v["total_cost_usd"].as_f64().unwrap_or(0.0),
            error: (v["is_error"] == true).then(|| v["result"].as_str().unwrap_or("error").to_string()),
        }],
        _ => vec![],
    }
}

/// Pulls `<cross-session-message from-name="..">text</cross-session-message>`
/// blocks out of a user message the CLI injected for a peer.
fn peer_messages(content: &str) -> Vec<ClaudeEvent> {
    let mut out = vec![];
    let mut rest = content;
    while let Some(start) = rest.find("<cross-session-message ") {
        rest = &rest[start..];
        let (Some(open_end), Some(close)) = (rest.find('>'), rest.find("</cross-session-message>")) else {
            break;
        };
        let tag = &rest[..open_end];
        let from = tag
            .split_once("from-name=\"")
            .and_then(|(_, r)| r.split_once('"'))
            .map_or("another session", |(name, _)| name);
        out.push(ClaudeEvent::PeerMessage {
            from: from.to_string(),
            text: rest[open_end + 1..close].trim().to_string(),
        });
        rest = &rest[close..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_peer_message() {
        let v = json!({ "type": "user", "message": { "role": "user", "content":
            "Another Claude session sent a message:\n<cross-session-message from=\"uds:/run/x.sock\" from-name=\"simplr-51\" from-mode=\"prompting\">\nWhat is SUB-12 about?\n</cross-session-message>\n\nThis came from another Claude session." } });
        let evs = parse(&v);
        assert!(matches!(&evs[..], [ClaudeEvent::PeerMessage { from, text }]
            if from == "simplr-51" && text == "What is SUB-12 about?"));
    }

    #[test]
    fn ignores_own_messages() {
        let v = json!({ "type": "user", "message": { "role": "user", "content": "[simplr context]\nhi" } });
        assert!(parse(&v).is_empty());
    }
}
