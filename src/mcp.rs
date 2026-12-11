//! Minimal MCP (Model Context Protocol) stdio client for builtin workers
//! (spec: worker-context-memory-mcp, lifecycle/mcp-tool-access).
//!
//! Scope, by design: **stdio servers only**. af spawns each configured
//! server per attempt, performs the JSON-RPC 2.0 handshake (initialize →
//! tools/list), exposes the server's tools as `mcp__<server>__<tool>`
//! functions, forwards `tools/call` per invocation, and kills the child
//! when the attempt ends. Remote (`url`) entries are skipped with a
//! warning — a builtin worker's network trust surface stays empty unless
//! the operator says otherwise via explicit binaries.
//!
//! Configuration is pi-compatible: the first existing file of
//! `AF_MCP_JSON` (override), `<HOME>/.pi/agent/mcp.json`,
//! `<repo>/.pi/mcp.json`, parsed as `{"mcpServers": {name: entry}}`.
//! `${VAR}` placeholders in entry `env` values are expanded from the
//! orchestrator environment (unset ⇒ empty string); the child gets the
//! system basics plus its declared env — never the orchestrator's full
//! environment (sandbox spec).
//!
//! Failure philosophy: a dead server disables its tools, never the
//! attempt. Every failure surfaces as an error result for the tool call.

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::Duration;

const PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_TIMEOUT_S: u64 = 60;

/// One stdio MCP server entry from `mcp.json` (pi-compatible fields).
#[derive(Debug, Clone)]
pub struct ServerEntry {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub timeout_s: u64,
}

/// Parsed mcp.json: the stdio servers af will connect, in declaration
/// order (schema order is the map's insertion order in practice).
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub servers: Vec<ServerEntry>,
}

/// Expand `${VAR}` (and a bare `$VAR`) from `lookup`; unset or empty ⇒
/// empty string. Unknown syntax passes through untouched.
fn expand(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(braced) = after.strip_prefix('{') {
            if let Some(end) = braced.find('}') {
                let name = &braced[..end];
                out.push_str(&lookup(name).unwrap_or_default());
                rest = &braced[end + 1..];
                continue;
            }
            out.push('$');
            rest = after;
            continue;
        }
        let name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            out.push('$');
            rest = after;
        } else {
            out.push_str(&lookup(&name).unwrap_or_default());
            rest = &after[name.len()..];
        }
    }
    out.push_str(rest);
    out
}

/// Parse an `mcp.json` body. Remote (`url`) and `enabled: false` entries
/// are skipped (the former with a warning through `warn`); malformed
/// entries are warned about and skipped — one bad entry must not disable
/// the others.
pub fn parse_config(
    body: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    warn: &dyn Fn(&str),
) -> Result<Config, String> {
    #[derive(Deserialize)]
    struct RawFile {
        #[serde(default = "default_servers_key", rename = "mcpServers")]
        mcp_servers: serde_json::Map<String, Value>,
        #[serde(default, rename = "servers")]
        plain_servers: serde_json::Map<String, Value>,
    }
    fn default_servers_key() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }
    let raw: RawFile = serde_json::from_str(body).map_err(|e| format!("mcp.json: {e}"))?;
    let mut config = Config::default();
    for (name, entry) in raw.mcp_servers.into_iter().chain(raw.plain_servers) {
        let enabled = entry
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        if entry.get("url").is_some() {
            warn(&format!(
                "af: mcp: skipping remote server {name:?} (url) — stdio only"
            ));
            continue;
        }
        let command = match entry.get("command").and_then(Value::as_str) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => {
                warn(&format!("af: mcp: skipping server {name:?} — no command"));
                continue;
            }
        };
        let args: Vec<String> = entry
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut env = Vec::new();
        if let Some(map) = entry.get("env").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(val) = v.as_str() {
                    env.push((k.clone(), expand(val, lookup)));
                }
            }
        }
        let cwd = entry
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty());
        let timeout_s = entry
            .get("timeout")
            .and_then(Value::as_u64)
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_TIMEOUT_S);
        config.servers.push(ServerEntry {
            name,
            command,
            args,
            env,
            cwd,
            timeout_s,
        });
    }
    Ok(config)
}

/// Discovery order per spec: `AF_MCP_JSON` override →
/// `<HOME>/.pi/agent/mcp.json` → `<repo>/.pi/mcp.json`. A missing chain
/// yields an empty config (no servers, no error).
pub fn discover(
    repo_dir: &std::path::Path,
    lookup: &dyn Fn(&str) -> Option<String>,
    warn: &dyn Fn(&str),
) -> Config {
    let candidates: Vec<PathBuf> = if let Some(p) = lookup("AF_MCP_JSON").filter(|s| !s.is_empty())
    {
        vec![PathBuf::from(p)]
    } else {
        let home = lookup("HOME")
            .or_else(|| lookup("USERPROFILE"))
            .unwrap_or_default();
        vec![
            PathBuf::from(home)
                .join(".pi")
                .join("agent")
                .join("mcp.json"),
            repo_dir.join(".pi").join("mcp.json"),
        ]
    };
    for path in candidates {
        if let Ok(body) = std::fs::read_to_string(&path) {
            match parse_config(&body, lookup, warn) {
                Ok(cfg) => return cfg,
                Err(e) => {
                    warn(&format!("af: mcp: {path:?}: {e}"));
                    return Config::default();
                }
            }
        }
    }
    Config::default()
}

/// One connected server: child process + request plumbing.
pub struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    next_id: u64,
    pub timeout_s: u64,
    pub tools: Vec<Tool>,
}

/// A tool advertised by a server.
#[derive(Debug, Clone, Deserialize)]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema", default)]
    pub input_schema: Value,
}

impl Client {
    /// Spawn + handshake + tools/list. Any failure here aborts the
    /// constructor — the caller turns it into "server unavailable".
    pub fn spawn(entry: &ServerEntry) -> Result<Client, String> {
        let mut cmd = Command::new(&entry.command);
        cmd.args(&entry.args)
            .env_clear()
            .envs(basic_env())
            .envs(entry.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = &entry.cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("mcp: spawn {:?}: {e}", entry.command))?;
        let stdout = child.stdout.take().ok_or("mcp: no child stdout")?;
        let stdin = child.stdin.take().ok_or("mcp: no child stdin")?;
        // Reader thread: newline-delimited JSON-RPC → channel.
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let mut client = Client {
            child,
            stdin,
            rx,
            next_id: 0,
            timeout_s: entry.timeout_s,
            tools: Vec::new(),
        };
        client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "af", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .map_err(|e| format!("mcp: initialize: {e}"))?;
        // Notification: no response expected.
        let _ = client.write_line(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        client.tools = client
            .request("tools/list", json!({}))
            .map_err(|e| format!("mcp: tools/list: {e}"))
            .and_then(|v| {
                serde_json::from_value::<Vec<Tool>>(v.get("tools").cloned().unwrap_or(json!([])))
                    .map_err(|e| format!("mcp: tools/list shape: {e}"))
            })
            .unwrap_or_default();
        Ok(client)
    }

    fn write_line(&mut self, v: Value) -> Result<(), String> {
        let mut line = v.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .map_err(|e| format!("mcp: write: {e}"))?;
        self.stdin.flush().map_err(|e| format!("mcp: flush: {e}"))
    }

    /// Send a request and wait for the response with the matching id,
    /// skipping intervening messages. Timeout ⇒ error; the client stays
    /// usable for later calls (a hung server will eventually die with the
    /// attempt).
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(self.timeout_s);
        loop {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or_else(|| format!("mcp: {method} timed out after {}s", self.timeout_s))?;
            let line = match self.rx.recv_timeout(remaining) {
                Ok(l) => l,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("mcp: {method} timed out after {}s", self.timeout_s))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("mcp: server closed the stream".to_string())
                }
            };
            let v: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue, // non-JSON line: ignore, keep waiting
            };
            if v.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // a notification or another response: skip
            }
            if let Some(err) = v.get("error") {
                return Err(format!(
                    "mcp: {method} error: {}",
                    err.get("message").and_then(Value::as_str).unwrap_or("?")
                ));
            }
            return Ok(v.get("result").cloned().unwrap_or(json!({})));
        }
    }

    /// `tools/call`: join the text content items; `isError` (or an empty
    /// result) surfaces as an error string.
    pub fn call_tool(&mut self, tool: &str, args: &Value) -> Result<String, String> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": args}))?;
        let texts: Vec<String> = result
            .get("content")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.get("text").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let text = texts.join("\n");
        if result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(if text.is_empty() {
                format!("mcp: {tool} signalled an error")
            } else {
                text
            });
        }
        if text.is_empty() {
            return Err(format!("mcp: {tool} returned no content"));
        }
        Ok(text)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The system-basics env every MCP child gets (sandbox spec): PATH, HOME,
/// temp/system dirs. Nothing else — declared entry env is layered on top,
/// and the orchestrator's full environment never passes through.
fn basic_env() -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for k in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMFILES",
        "LANG",
        "LC_ALL",
    ] {
        if let Ok(v) = std::env::var(k) {
            if !v.is_empty() {
                out.push((k, v));
            }
        }
    }
    out
}

/// All servers of a config, connected lazily-strictly: every spawn failure
/// is recorded (its tools simply won't exist; a call to them returns the
/// spawn error). Lives for one attempt; `Drop` kills all children.
pub struct Registry {
    clients: HashMap<String, Result<Client, String>>,
    /// OpenAI tool schemas for the harness request: mcp__server__tool.
    schemas: Vec<Value>,
}

impl Registry {
    /// A registry with no servers (legacy worker surface).
    pub fn empty() -> Registry {
        Registry {
            clients: HashMap::new(),
            schemas: Vec::new(),
        }
    }

    /// Connect every configured server; collect advertised tools into
    /// schemas. Never panics, never fails — per-server errors degrade.
    pub fn start(cfg: &Config, log: &dyn Fn(&str)) -> Registry {
        let mut clients = HashMap::new();
        let mut schemas = Vec::new();
        for entry in &cfg.servers {
            match Client::spawn(entry) {
                Ok(client) => {
                    log(&format!(
                        "mcp: server {:?} up — {} tool(s)",
                        entry.name,
                        client.tools.len()
                    ));
                    for tool in &client.tools {
                        schemas.push(json!({
                            "type": "function",
                            "function": {
                                "name": format!("mcp__{}__{}", entry.name, tool.name),
                                "description": if tool.description.is_empty() {
                                    format!("MCP tool {tool:?} of server {:?}", entry.name)
                                } else {
                                    tool.description.clone()
                                },
                                "parameters": if tool.input_schema.is_object() {
                                    tool.input_schema.clone()
                                } else {
                                    json!({"type": "object", "properties": {}})
                                }
                            }
                        }));
                    }
                    clients.insert(entry.name.clone(), Ok(client));
                }
                Err(e) => {
                    log(&format!("mcp: server {:?} unavailable: {e}", entry.name));
                    clients.insert(entry.name.clone(), Err(e));
                }
            }
        }
        Registry { clients, schemas }
    }

    pub fn schemas(&self) -> &[Value] {
        &self.schemas
    }

    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty()
    }

    /// Route `mcp__<server>__<tool>` to the server; unknown/dead servers
    /// return error strings (the attempt continues).
    pub fn call(&mut self, name: &str, args: &Value, log: &dyn Fn(&str)) -> Result<String, String> {
        let rest = name
            .strip_prefix("mcp__")
            .ok_or_else(|| format!("unknown tool: {name}"))?;
        let (server, tool) = rest
            .split_once("__")
            .ok_or_else(|| format!("mcp tool name must be mcp__<server>__<tool>: {name}"))?;
        let client = match self.clients.get_mut(server) {
            Some(Ok(c)) => c,
            Some(Err(e)) => return Err(format!("mcp server {server:?} unavailable: {e}")),
            None => return Err(format!("mcp server {server:?} not connected")),
        };
        log(&format!("mcp: {server:?}.{tool}"));
        client.call_tool(tool, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    // spec: lifecycle/mcp-tool-access-for-builtin-workers#remote-and-disabled-entries-are-skipped
    fn parse_config_skips_remote_and_disabled_entries() {
        let warnings = std::sync::Mutex::new(Vec::new());
        let lk = lookup(&[("HOME", "/home/u")]);
        let cfg = parse_config(
            r#"{"mcpServers": {
                "remote": {"url": "https://x.example/mcp"},
                "off": {"command": "true", "enabled": false},
                "local": {"command": "bun", "args": ["run", "server"], "timeout": 5},
                "broken": {"args": ["no-command"]}
            }}"#,
            &lk,
            &|w| warnings.lock().unwrap().push(w.to_string()),
        )
        .expect("parses");
        assert_eq!(cfg.servers.len(), 1, "only the stdio entry: {cfg:?}");
        assert_eq!(cfg.servers[0].name, "local");
        assert_eq!(cfg.servers[0].command, "bun");
        assert_eq!(cfg.servers[0].args, ["run", "server"]);
        assert_eq!(cfg.servers[0].timeout_s, 5, "entry timeout honoured");
        assert!(
            warnings
                .lock()
                .unwrap()
                .iter()
                .any(|w| w.contains("remote")),
            "url skip is warned: {:?}",
            warnings.lock().unwrap()
        );
    }

    #[test]
    // spec: sandbox/mcp-and-memory-server-child-environment#mcp-child-env-is-minimal-and-declared
    // spec: sandbox/mcp-and-memory-server-child-environment#unset-expansion-is-empty-not-an-error
    fn parse_config_expands_env_from_lookup() {
        let lk = lookup(&[("HOME", "/home/u"), ("CACHE", "cache")]);
        let cfg = parse_config(
            r#"{"mcpServers": {"s": {"command": "x", "env": {"DIR": "${HOME}/cache", "EMPTY": "${MISSING}", "BARE": "$CACHE"}}}}"#,
            &lk,
            &|_| {},
        )
        .unwrap();
        let env = &cfg.servers[0].env;
        assert!(env.contains(&("DIR".to_string(), "/home/u/cache".to_string())));
        assert!(env.contains(&("EMPTY".to_string(), String::new())));
        assert!(env.contains(&("BARE".to_string(), "cache".to_string())));
    }

    #[test]
    // spec: sandbox/mcp-and-memory-server-child-environment#unset-expansion-is-empty-not-an-error
    fn parse_config_expansion_handles_unclosed_and_bare_dollar() {
        let lk = lookup(&[]);
        // An unclosed `${...` keeps the `$` literally; a bare `$` before a
        // non-name is left as-is — neither may panic or loop.
        let cfg = parse_config(
            r#"{"mcpServers": {"s": {"command": "x", "env": {"A": "${UNCLOSED", "B": "literal$", "C": "$x"}}}}"#,
            &lk,
            &|_| {},
        )
        .unwrap();
        let env = &cfg.servers[0].env;
        assert!(env.contains(&("A".to_string(), "${UNCLOSED".to_string())));
        assert!(env.contains(&("B".to_string(), "literal$".to_string())));
        assert!(env.contains(&("C".to_string(), String::new())));
    }

    #[test]
    fn parse_config_skips_non_string_env_values() {
        let cfg = parse_config(
            r#"{"mcpServers":{"s":{"command":"c","env":{"OK":"x","NUM":42,"OBJ":{}}}}}"#,
            &lookup(&[]),
            &|_: &str| {},
        )
        .unwrap();
        assert_eq!(cfg.servers.len(), 1);
        let env = &cfg.servers[0].env;
        assert!(env.contains(&("OK".to_string(), "x".to_string())));
        assert!(
            env.iter().all(|(k, _)| k != "NUM" && k != "OBJ"),
            "non-string env values dropped: {env:?}"
        );
    }

    #[test]
    // spec: lifecycle/mcp-tool-access-for-builtin-workers#config-discovery-order
    fn discover_prefers_af_mcp_json_then_home_then_repo() {
        let dir = std::env::temp_dir().join(format!("af-mcp-disc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let home = dir.join("home");
        let repo = dir.join("repo");
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        std::fs::create_dir_all(repo.join(".pi")).unwrap();
        std::fs::write(
            home.join(".pi/agent/mcp.json"),
            r#"{"mcpServers":{"home-s":{"command":"h"}}}"#,
        )
        .unwrap();
        std::fs::write(
            repo.join(".pi/mcp.json"),
            r#"{"mcpServers":{"repo-s":{"command":"r"}}}"#,
        )
        .unwrap();

        let warn = |_: &str| {};
        // No override: HOME wins over repo.
        let cfg = discover(&repo, &lookup(&[("HOME", home.to_str().unwrap())]), &warn);
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "home-s");

        // Override wins over both.
        let over = dir.join("over.json");
        std::fs::write(&over, r#"{"mcpServers":{"over-s":{"command":"o"}}}"#).unwrap();
        let cfg = discover(
            &repo,
            &lookup(&[
                ("HOME", home.to_str().unwrap()),
                ("AF_MCP_JSON", over.to_str().unwrap()),
            ]),
            &warn,
        );
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "over-s");

        // AF_MCP_JSON naming a MALFORMED file: warning + empty config.
        let warned: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        let cfg = discover(
            &repo,
            &lookup(&[
                ("HOME", home.to_str().unwrap()),
                ("AF_MCP_JSON", bad.to_str().unwrap()),
            ]),
            &|w: &str| warned.borrow_mut().push(w.to_string()),
        );
        assert!(
            cfg.servers.is_empty(),
            "malformed override degrades: {cfg:?}"
        );
        assert!(
            warned.borrow().iter().any(|w| w.contains("bad.json")),
            "parse failure is warned: {:?}",
            warned.borrow()
        );

        // Missing chain: empty config, no error.
        let cfg = discover(
            &dir.join("nope"),
            &lookup(&[("HOME", dir.join("empty-home").to_str().unwrap())]),
            &warn,
        );
        assert!(cfg.servers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/mcp-tool-access-for-builtin-workers#dead-server-degrades-gracefully
    fn registry_degrades_on_dead_server() {
        let cwd = std::env::temp_dir().join(format!("af-mcp-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let cfg = parse_config(
            &format!(
                r#"{{"mcpServers": {{"dead": {{"command": "false", "cwd": "{}"}}}}}}"#,
                cwd.to_string_lossy()
            ),
            &lookup(&[]),
            &|_| {},
        )
        .unwrap();
        assert_eq!(cfg.servers[0].cwd.as_deref(), Some(cwd.as_path()));
        let mut reg = Registry::start(&cfg, &|_| {});
        assert!(reg.schemas().is_empty(), "dead server contributes no tools");
        let err = reg
            .call("mcp__dead__anything", &json!({}), &|_| {})
            .unwrap_err();
        assert!(err.contains("unavailable"), "{err}");
        assert!(reg.call("notmcp", &json!({}), &|_| {}).is_err());
        assert!(reg.call("mcp__noform", &json!({}), &|_| {}).is_err());
        assert!(reg.call("mcp__ghost__t", &json!({}), &|_| {}).is_err());
    }
}
