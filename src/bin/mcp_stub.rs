//! A deterministic offline MCP stdio server for tests and operator
//! smoke-checks (spec: worker-context-memory-mcp). Speaks newline-delimited
//! JSON-RPC 2.0 over stdin/stdout:
//!
//! - `initialize` → protocol/server info
//! - `tools/list` → two tools: `echo` (returns "ECHO:<message>") and
//!   `fail` (an MCP error result), plus `slow` (sleeps 2s — for timeouts)
//! - `tools/call` → dispatch to the above
//!
//! Usage: `mcp_stub` — no arguments, no network, no state.

use serde_json::{json, Value};
use std::io::{BufRead, Write};

fn main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue, // ignore non-JSON lines, keep serving
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        // Notifications (no id) get no response.
        let id = match id {
            Some(i) if !i.is_null() => i,
            _ => continue,
        };
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mcp_stub", "version": env!("CARGO_PKG_VERSION")}
            }),
            "tools/list" => json!({"tools": [
                {
                    "name": "echo",
                    "description": "Echo the given message back with an ECHO: prefix.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"message": {"type": "string"}},
                        "required": ["message"]
                    }
                },
                {
                    "name": "fail",
                    "description": "Always returns an MCP error result.",
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "slow",
                    "description": "Sleeps ~2s then replies — for client timeout tests.",
                    "inputSchema": {"type": "object", "properties": {}}
                }
            ]}),
            "tools/call" => {
                let name = msg
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match name {
                    "echo" => {
                        let message = msg
                            .pointer("/params/arguments/message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        json!({"content": [{"type": "text", "text": format!("ECHO:{message}")}]})
                    }
                    "fail" => json!({
                        "isError": true,
                        "content": [{"type": "text", "text": "stub boom"}]
                    }),
                    "slow" => {
                        std::thread::sleep(std::time::Duration::from_millis(2000));
                        json!({"content": [{"type": "text", "text": "finally"}]})
                    }
                    other => json!({
                        "isError": true,
                        "content": [{"type": "text", "text": format!("unknown tool {other}")}]
                    }),
                }
            }
            other => json!({"isError": true, "content": [
                {"type": "text", "text": format!("unknown method {other}")}
            ]}),
        };
        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let _ = writeln!(stdout, "{resp}");
        let _ = stdout.flush();
    }
}
