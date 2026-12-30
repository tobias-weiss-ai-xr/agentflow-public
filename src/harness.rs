//! Native agent harness (`cli: "builtin"`): af owns the LLM loop.
//! ADR-14 amends ADR-1 narrowly: the orchestrator may originate an agent
//! loop, but only inside this worker mode. CLI workers keep the ADR-1
//! subprocess contract unchanged.
//!
//! Wire format: OpenAI `POST {api_base}/chat/completions` with `tools` —
//! the ONE format every af worker target (litellm, zai, vLLM) speaks.
//! Tools: bash (platform shell via `gate::shell`), write, edit. Every tool
//! call is logged to the attempt log; tool side effects run under the same
//! env allowlist as a CLI agent child (sandbox layer 1), so native mode is
//! strictly tighter than CLI mode.
//!
//! Example turn structure — turn 1 MUST carry a user message (strict
//! gateways such as z.ai error 1214 reject a system-only array), then the
//! model drives the loop with the three builtin tools until it answers in
//! plain text:
//! ```text
//! messages = [system, user]                       // SYSTEM_PROMPT + task prompt
//! model -> { tool_calls: [bash{command}, write{path,content}, edit{path,old,new}] }
//!        -> run each tool, append its result, repeat until a text reply
//!        -> no tool_calls  =>  Stop::Normal
//! ```

use crate::config::{Settings, Worker};
use crate::subprocess::{self, CmdKind, EnvMode};
use serde_json::{json, Value};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Memory/MCP capability surface for one attempt (spec:
/// worker-context-memory-mcp). `Some` when the worker has `mcp: true` —
/// otherwise the worker sees neither the memory tools nor MCP servers and
/// the harness behaves exactly as before.
struct MemoryAccess {
    /// pi-memory store directory (`experiences.json` lives here).
    dir: PathBuf,
    /// Default `project` for stored entries: the campaign repo's basename.
    project: String,
}

/// Worker `cli` value that selects this harness.
pub const BUILTIN: &str = "builtin";

const DEFAULT_MAX_TURNS: u32 = 32;
/// Per-tool-call hard timeout. A hung `bash` call stops burning the clock
/// without dragging the whole attempt down with it.
const TOOL_TIMEOUT: Duration = Duration::from_secs(300);
/// Tool output is truncated into the tool result (chars, not bytes — never
/// split a UTF-8 char) so one noisy command cannot blow the context.
const TOOL_OUTPUT_MAX: usize = 16 * 1024;

/// Why the loop stopped. `Normal` = the model answered with text and no
/// tool calls; everything else maps onto the existing failure classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Normal,
    TurnCap,
    Timeout,
    ProviderError,
}

impl Stop {
    /// CmdKind classification for the synthetic CmdOut handed to the
    /// unchanged downstream failure machinery.
    pub fn cmd_kind(self) -> CmdKind {
        match self {
            Stop::Normal => CmdKind::Success,
            Stop::TurnCap => CmdKind::Stalled,
            Stop::Timeout => CmdKind::Timeout,
            Stop::ProviderError => CmdKind::NonZero,
        }
    }
}

/// One harness run's result. `total_tokens` is the accumulated
/// `usage.total_tokens` across all round-trips (first-class receipt data,
/// no transcript parsing).
#[derive(Debug)]
pub struct Output {
    pub final_text: String,
    pub total_tokens: u64,
    /// Prompt/completion split when the provider reports it (every
    /// round-trip's `usage` accumulates into both).
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// Provider-reported cost, accumulated in MICRO-USD across round-trips.
    /// Accepted from either provider shape: litellm's root-level `cost`
    /// (USD float) or OpenAI-style `usage.cost.total`. `None` when the
    /// provider reports no cost anywhere — a missing or `0` value is "not
    /// tracked", never "free" (same rule as the transcript parser).
    pub cost_micros: Option<u64>,
    pub turns: u32,
    pub stop: Stop,
    /// Machine-readable failure reason for the receipt (`harness: …`).
    pub error: Option<String>,
}

/// Effective turn cap: per-task override wins, then worker field, then
/// AF_AGENT_MAX_TURNS (>0), then 32.
pub(crate) fn effective_max_turns(worker: &Worker, st: &Settings, task: Option<u32>) -> u32 {
    task.or(worker
        .max_turns
        .or((st.agent_max_turns > 0).then_some(st.agent_max_turns)))
        .unwrap_or(DEFAULT_MAX_TURNS)
}

/// The exact failure reason the native loop stops a turn-capped attempt with:
/// `harness: turn cap N reached` (spec: lifecycle/turn-cap-continuation-
/// attempt). One source of truth for the string, so the run loop and the
/// continuation classifier can recognise a turn-cap stop without re-pasting
/// the literal (and so a wording change can never silently desync them).
pub fn turn_cap_error(max_turns: u32) -> String {
    format!("harness: turn cap {max_turns} reached")
}

/// Parse `N` out of a failure reason that is the native harness's turn-cap
/// stop (`harness: turn cap N reached`). `None` for any other reason — a
/// timeout, a provider error, a gate failure or an agent exit must NOT be
/// mistaken for a turn-cap stop (only a turn-cap stop with healthy committed
/// work may ever be continued). Pure for testing.
pub fn turn_cap_from_error(error: &str) -> Option<u32> {
    error
        .strip_prefix("harness: turn cap ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u32>().ok())
}

/// Lexical path containment: reject absolute paths and any `..` that would
/// climb out of the worktree. `ponytail:` lexical only — a symlink inside
/// the worktree pointing out is not detected; tighten if agents start
/// creating symlinks (none do today).
fn resolve_inside(wt: &Path, p: &str) -> Result<PathBuf, String> {
    if p.is_empty() {
        return Err("empty path".into());
    }
    let rel = Path::new(p);
    if rel.is_absolute()
        // Windows-only: `/etc/passwd` is root-relative, not absolute —
        // `is_absolute()` is false, yet it resolves outside the worktree.
        // Reject any RootDir first component so containment holds on both OSes.
        || matches!(rel.components().next(), Some(std::path::Component::RootDir))
    {
        return Err(format!("absolute path not allowed: {p}"));
    }
    let mut norm = wt.to_path_buf();
    for c in rel.components() {
        match c {
            std::path::Component::ParentDir => {
                if !norm.pop() || !norm.starts_with(wt) {
                    return Err(format!("path escapes worktree: {p}"));
                }
            }
            std::path::Component::CurDir => {}
            // Drive-relative paths like `C:foo` are neither absolute nor
            // RootDir, yet pushing a Prefix component replaces the base and
            // escapes the worktree.
            std::path::Component::Prefix(_) => return Err(format!("path escapes worktree: {p}")),
            other => norm.push(other.as_os_str()),
        }
    }
    // Cheap invariant: containment must still hold after the loop (catches
    // any future component type that escapes).
    if !norm.starts_with(wt) {
        return Err(format!("path escapes worktree: {p}"));
    }
    Ok(norm)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn tool_write(wt: &Path, path: &str, content: &str) -> Result<String, String> {
    let full = resolve_inside(wt, path)?;
    std::fs::write(&full, content).map_err(|e| format!("write {path}: {e}"))?;
    Ok(format!("wrote {} ({} bytes)", path, content.len()))
}

fn tool_edit(wt: &Path, path: &str, old: &str, new: &str) -> Result<String, String> {
    let full = resolve_inside(wt, path)?;
    let s = std::fs::read_to_string(&full).map_err(|e| format!("read {path}: {e}"))?;
    let n = s.matches(old).count();
    if n == 0 {
        return Err(format!("edit {path}: old string not found"));
    }
    if n > 1 {
        return Err(format!(
            "edit {path}: old string not unique ({n} occurrences)"
        ));
    }
    std::fs::write(&full, s.replacen(old, new, 1)).map_err(|e| format!("write {path}: {e}"))?;
    Ok(format!("edited {path}"))
}

fn tool_bash(
    wt: &Path,
    command: &str,
    env: &[(String, String)],
    env_allow: &[String],
) -> Result<String, String> {
    let (shell, flag) = crate::gate::shell();
    let out = subprocess::run_with_stall(
        shell,
        &[flag.to_string(), command.to_string()],
        Some(wt),
        env,
        EnvMode::Allowlist(env_allow.to_vec()),
        TOOL_TIMEOUT,
        None,
    );
    let body = truncate_chars(&out.combined(), TOOL_OUTPUT_MAX);
    Ok(format!(
        "exit {}\n{}",
        out.code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into()),
        body
    ))
}

/// Fail-fast scope probe for bash-origin changes: after a bash tool
/// call, run `git status --porcelain -uall` and flag any uncommitted
/// out-of-scope paths immediately (the write/edit tools are already
/// pre-guarded, and CLI workers are unreachable here). Git errors (no
/// repo or not available) are ignored so absent git doesn't break things.
fn scope_probe(wt: &Path, scope: &[String], log: &dyn Fn(&str)) -> Result<(), String> {
    if scope.is_empty() {
        return Ok(());
    }
    let out = match std::process::Command::new("git")
        .arg("-C")
        .arg(wt)
        .arg("status")
        .arg("--porcelain")
        .arg("-uall")
        .output()
    {
        Ok(out) => out,
        Err(_) => return Ok(()), // git not available — skip silently
    };
    if !out.status.success() {
        return Ok(());
    }
    let mut paths: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        // Porcelain: XY<space>path  where XY is 2 chars (?? for untracked).
        if line.len() >= 3 && line.chars().nth(2) == Some(' ') {
            let rest = &line[3..];
            let path = if rest.starts_with('"') && rest.ends_with('"') {
                // Git quotes filenames with special chars
                rest[1..rest.len() - 1].to_string()
            } else {
                rest.to_string()
            };
            paths.push(path.replace('\\', "/"));
        }
        // renames include a score tab then paths — we only need the second
        // path here; simpler to accept miss on complex — the end check
        // still has the exact solution.
        // "R099\told\tnew" — we detect one of the names.
    }
    let violations = crate::execute::scope_violations(&paths, scope);
    if !violations.is_empty() {
        let list = violations.join(", ");
        log(&format!(
            "scope-probe: bash created out-of-scope file(s): {}",
            list
        ));
        return Err(format!(
            "bash created out-of-scope files: {} — revert/delete and retry (allowed: {})",
            list,
            scope.join(", ")
        ));
    }
    Ok(())
}

/// Tool-time path guard for `write`/`edit`: a readonly task allows no
/// writes at all; otherwise the resolved (worktree-relative) path must be
/// covered by the task scope when one is declared. Fail-fast — the model
/// sees the error as the tool result and can correct course instead of
/// burning the attempt; the end-of-attempt scope check stays as the
/// backstop for `bash`-tool writes and CLI workers.
fn guard_path(wt: &Path, path: &str, scope: &[String], readonly: bool) -> Result<(), String> {
    if readonly {
        return Err(
            "readonly task: write/edit are disabled (investigation only — read via bash)".into(),
        );
    }
    let full = resolve_inside(wt, path)?;
    if scope.is_empty() {
        return Ok(());
    }
    let rel = full
        .strip_prefix(wt)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    // Same matcher as enforcement (`execute::scope_violations` -> the
    // scheduler glob matcher) so admission and enforcement always agree.
    if !crate::execute::scope_violations(std::slice::from_ref(&rel), scope).is_empty() {
        return Err(format!(
            "path outside task scope: {rel} (allowed: {}) — reads via bash are allowed",
            scope.join(", ")
        ));
    }
    Ok(())
}

/// Dispatch one tool call to a fully resolved, scope-guarded path.
/// Memory tools (when `mem` is `Some`) are exempt from scope guards —
/// they never touch worktree files.
#[allow(clippy::too_many_arguments)]
fn run_tool(
    name: &str,
    args: &str,
    wt: &Path,
    env: &[(String, String)],
    env_allow: &[String],
    scope: &[String],
    readonly: bool,
    mem: Option<&MemoryAccess>,
    log: &dyn Fn(&str),
) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(args).unwrap_or_else(|_| json!({}));
    let field = |k: &str| parsed.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let req_field = |k: &str, tool: &str| {
        field(k).ok_or_else(|| format!("{tool}: missing or non-string '{k}'"))
    };
    let result = match name {
        "bash" => {
            let cmd = field("command")
                .filter(|c| !c.is_empty())
                .ok_or_else(|| "bash: missing command".to_string())?;
            let out = tool_bash(wt, &cmd, env, env_allow)?;
            if let Err(e) = scope_probe(wt, scope, log) {
                Err(e)
            } else {
                Ok(out)
            }
        }
        "write" => match (req_field("path", "write"), req_field("content", "write")) {
            (Ok(path), Ok(content)) => match guard_path(wt, &path, scope, readonly) {
                Ok(()) => tool_write(wt, &path, &content),
                Err(e) => Err(e),
            },
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        "edit" => match (
            req_field("path", "edit"),
            req_field("old", "edit"),
            req_field("new", "edit"),
        ) {
            (Ok(path), Ok(old), Ok(new)) => match guard_path(wt, &path, scope, readonly) {
                Ok(()) => tool_edit(wt, &path, &old, &new),
                Err(e) => Err(e),
            },
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
        },
        "memory_search" if mem.is_some() => memory_tool(
            &mem.expect("guard").dir,
            &mem.expect("guard").project,
            "search",
            &parsed,
            log,
        ),
        "memory_store" if mem.is_some() => memory_tool(
            &mem.expect("guard").dir,
            &mem.expect("guard").project,
            "store",
            &parsed,
            log,
        ),
        "memory_stats" if mem.is_some() => memory_tool(
            &mem.expect("guard").dir,
            &mem.expect("guard").project,
            "stats",
            &parsed,
            log,
        ),
        other => Err(format!("unknown tool: {other}")),
    };
    result
        .map(|s| {
            log(&format!("  -> {s}"));
            s
        })
        .map_err(|e| {
            log(&format!("  -> ERROR {e}"));
            e
        })
}

/// Execute a memory tool against the pi-memory store (spec:
/// worker-context-memory-mcp, lifecycle/worker-memory-access). A corrupt
/// or missing store degrades to empty results; a bad invocation is an
/// error result for the model, never a panic.
fn memory_tool(
    dir: &Path,
    default_project: &str,
    op: &str,
    args: &Value,
    log: &dyn Fn(&str),
) -> Result<String, String> {
    let _ = log;
    let field = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let num = |k: &str| args.get(k).and_then(|v| v.as_f64());
    match op {
        "search" => {
            let query = field("query")
                .filter(|q| !q.is_empty())
                .ok_or("memory_search: missing 'query'")?;
            let limit = num("limit")
                .map(|l| l as usize)
                .filter(|l| *l > 0)
                .unwrap_or(5);
            let category = field("category").filter(|c| !c.is_empty());
            let entries = crate::memory::load(&crate::memory::store_file(dir));
            let hits = crate::memory::search(&entries, &query, category.as_deref(), limit);
            Ok(serde_json::to_string(&hits).unwrap_or_else(|_| "[]".to_string()))
        }
        "store" => {
            let entry = crate::memory::Entry {
                category: field("category").unwrap_or_default(),
                project: field("project")
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| default_project.to_string()),
                topic: field("topic").unwrap_or_default(),
                content: field("content").unwrap_or_default(),
                tags: args
                    .get("tags")
                    .and_then(|t| {
                        if let Some(arr) = t.as_array() {
                            Some(
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect(),
                            )
                        } else {
                            t.as_str().map(|s| {
                                s.split(',')
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty())
                                    .map(str::to_string)
                                    .collect()
                            })
                        }
                    })
                    .unwrap_or_default(),
                importance: num("importance")
                    .filter(|i| *i >= 1.0 && *i <= 5.0)
                    .unwrap_or(3.0),
                ..Default::default()
            };
            let stored = crate::memory::append(dir, entry)?;
            Ok(serde_json::json!({
                "stored": true,
                "id": stored.id,
                "project": stored.project,
            })
            .to_string())
        }
        "stats" => {
            let entries = crate::memory::load(&crate::memory::store_file(dir));
            Ok(crate::memory::stats(&entries))
        }
        other => Err(format!("memory_tool: unknown op {other}")),
    }
}

/// Tool schemas sent as `tools` on the request (static per attempt). The
/// three filesystem tools are always present; memory tools ride along only
/// for `mcp: true` workers (spec: worker-context-memory-mcp), followed by
/// the connected MCP servers' tools.
fn tool_schemas(memory: bool, mcp: &crate::mcp::Registry) -> Value {
    let mut tools = vec![
        json!({"type":"function","function":{"name":"bash","description":"Run a shell command with the worktree as cwd. Use it for git, builds, tests, and reading files.","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}),
        json!({"type":"function","function":{"name":"write","description":"Create or overwrite a file inside the worktree.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}}),
        json!({"type":"function","function":{"name":"edit","description":"Replace the FIRST UNIQUE occurrence of a string in a worktree file. Errors when the string is missing or appears more than once.","parameters":{"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"}},"required":["path","old","new"]}}}),
    ];
    if memory {
        tools.push(json!({"type":"function","function":{"name":"memory_search","description":"Search the persistent experiential memory store for prior learnings (insights, patterns, decisions, warnings) about a topic. Call before starting unfamiliar work.","parameters":{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"},"category":{"type":"string","enum":["insight","pattern","decision","warning","todo","session"]}},"required":["query"]}}}));
        tools.push(json!({"type":"function","function":{"name":"memory_store","description":"Store a durable learning in the persistent memory store for future campaigns/tasks. topic + content + category are required; tags help retrieval; importance 1-5.","parameters":{"type":"object","properties":{"topic":{"type":"string"},"content":{"type":"string"},"category":{"type":"string","enum":["insight","pattern","decision","warning","todo","session"]},"tags":{"type":"string"},"importance":{"type":"number"},"project":{"type":"string"}},"required":["topic","content","category"]}}}));
        tools.push(json!({"type":"function","function":{"name":"memory_stats","description":"Entry counts of the persistent memory store (total, live, by category).","parameters":{"type":"object","properties":{}}}}));
    }
    tools.extend(mcp.schemas().iter().cloned());
    Value::Array(tools)
}

/// The worker-visible pi-memory store directory (env-driven, same override
/// as pi-memory itself).
fn project_store_dir() -> PathBuf {
    crate::memory::store_dir(&|k| std::env::var(k).ok())
}

/// Campaign project name for memory entries: `AF_MEMORY_PROJECT` when the
/// operator names one, else the repo dir's basename. The override matters
/// because a checkout's directory name is not the project: `server-leptos-port`
/// is a worktree of the `world-office` project, and memory filed under the
/// basename is invisible to every session (and director) that knows the
/// project by its name. Both the workers' `memory_store` and the director's
/// snippet lookup go through here, so they always agree.
pub(crate) fn project_name(st: &Settings) -> String {
    if let Some(named) = crate::config::af_var("AF_MEMORY_PROJECT") {
        let named = named.trim();
        if !named.is_empty() {
            return named.to_string();
        }
    }
    st.repo_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| st.repo_dir.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------------
// Provider HTTP — one wire format, hand-rolled (ADR-14): every worker target
// speaks OpenAI chat/completions, so a framework would only add tokio.
// ---------------------------------------------------------------------------

/// Per-turn output cap sent as max_tokens. Comfortably below every fleet
/// provider's limit; bounds a model that would otherwise ramble.
const MAX_OUTPUT_TOKENS: u32 = 32_768;

/// Provider-blip retry policy (onlyoffice-hunt-r1/r2: three attempts died on
/// one 502 blinker each). Transient = transport-level or 5xx/429; everything
/// else (4xx auth/bad-request, parse errors) stays fatal — the old behaviour.
const PROVIDER_RETRY_BASE: u64 = 5;
const PROVIDER_RETRY_MAX: u64 = 60;
/// Hard cap for ONE provider round-trip. r2 harvest: the global timeout rode
/// the full remaining deadline, so a dead socket froze the loop until
/// agent_timeout_s (42-min silence, zero sockets). A hung request is
/// transient — surface it in <= 3 min and let the retry policy decide.
const REQUEST_TIMEOUT_MAX: Duration = Duration::from_secs(180);

fn is_transient(e: &str) -> bool {
    let l = e.to_ascii_lowercase();
    l.contains("transport")
        || l.contains("connection refused")
        || l.contains("reset by peer")
        || l.contains("timed out")
        || l.contains("timedout")
        || l.contains("eof")
        || l.contains("socket")
        || l.contains(" 502")
        || l.contains(" 503")
        || l.contains(" 500")
        || l.contains(" 429")
        || l.contains("overloaded")
}

/// Role instructions for the builtin loop. Kept minimal on purpose: it is
/// re-sent on every turn and every turn is billed.
const SYSTEM_PROMPT: &str = "You are a coding agent working inside a git worktree. \
Complete the user's task using the bash, write, and edit tools. \
Run the task's acceptance command with bash before you finish; the result is \
merged only if the acceptance command passes. Finish with a short summary.";

/// What the knowledge tools are FOR. A model handed extra function schemas it was
/// never told about ignores them (wo-finish: 66 turns, zero graph calls) — the
/// base prompt names bash/write/edit and nothing else, so the memory and MCP
/// tools were orphans. One sentence, present only when the tools are.
const KNOWLEDGE_TOOLS_PROMPT: &str = " You also have memory_search and memory_store \
(the persistent experiential memory) and the mcp__<server>__<tool> functions, which reach \
the project's knowledge tools such as its knowledge graph. Search them BEFORE you plan: \
they hold what earlier campaigns learned about this codebase, including the failure \
modes that got work reverted. Store a durable learning with memory_store when you are done.";

fn system_prompt(knowledge_tools: bool) -> String {
    if knowledge_tools {
        format!("{SYSTEM_PROMPT}{KNOWLEDGE_TOOLS_PROMPT}")
    } else {
        SYSTEM_PROMPT.to_string()
    }
}

fn chat_once(
    agent: &ureq::Agent,
    url: &str,
    key: Option<&str>,
    body: &Value,
) -> Result<(Value, Option<u64>), String> {
    let mut req = agent.post(url).header("Content-Type", "application/json");
    if let Some(k) = key {
        req = req.header("Authorization", &format!("Bearer {k}"));
    }
    match req.send_json(body) {
        Ok(resp) => {
            // ureq 3.4 `Error::StatusCode` carries no body, so the agent is
            // built with http_status_as_error(false): non-2xx arrives as a
            // response here and the body head is read ourselves (contract:
            // non-2xx -> error carrying status + body head).
            let code = resp.status().as_u16();
            // litellm reports the measured cost in this response header
            // (1.82.x: the body carries no cost at all). Strictly-positive
            // only, like every measured-cost source.
            let header_cost = resp
                .headers()
                .get("x-litellm-response-cost")
                .and_then(|v| v.to_str().ok())
                .and_then(header_cost_micros);
            // Cap guards against hostile/runaway bodies; an oversized response
            // exceeds any legitimate chat reply and fails JSON parse with its
            // head in the error.
            let mut text = String::new();
            resp.into_body()
                .into_reader()
                .take(1 << 20)
                .read_to_string(&mut text)
                .map_err(|e| format!("provider read: {e}"))?;
            if !(200..300).contains(&code) {
                return Err(format!(
                    "provider http {code}: {}",
                    truncate_chars(&text, 512)
                ));
            }
            let json = serde_json::from_str(&text).map_err(|e| {
                format!("provider json: {e} (head: {})", truncate_chars(&text, 512))
            })?;
            Ok((json, header_cost))
        }
        Err(ureq::Error::StatusCode(code)) => Err(format!("provider http {code}")),
        Err(e) => Err(format!("provider transport: {e}")),
    }
}

/// Extract (assistant-message, tool_calls) from a chat response.
/// One response's provider-reported cost, in MICRO-USD. Both provider
/// shapes: litellm's root-level `cost` (USD float — what that gateway emits
/// when cost tracking is on) or OpenAI-style `usage.cost.total`. Strictly
/// positive and finite only: a reported `0` is "not tracked", never
/// "free", and a missing/malformed value is no measurement at all
/// (mirrors transcript::cost_micros_from).
fn round_cost_micros(resp: &Value) -> Option<u64> {
    let usd = resp
        .get("cost")
        .or_else(|| resp.pointer("/usage/cost/total"))?
        .as_f64()?;
    let micros = (usd * 1_000_000.0).round();
    (micros.is_finite() && micros > 0.0).then_some(micros as u64)
}

/// The `x-litellm-response-cost` header value (USD, may be scientific
/// notation like `2.764e-05`) to MICRO-USD. Strictly positive and finite
/// only — `0` is "not tracked/free-tier", never a measurement.
fn header_cost_micros(v: &str) -> Option<u64> {
    let usd: f64 = v.trim().parse().ok()?;
    let micros = (usd * 1_000_000.0).round();
    (micros.is_finite() && micros > 0.0).then_some(micros as u64)
}

fn parse_message(resp: &Value) -> Result<(Value, Vec<Value>), String> {
    let msg = resp
        .pointer("/choices/0/message")
        .cloned()
        .ok_or_else(|| "provider response has no choices[0].message".to_string())?;
    let calls = msg
        .get("tool_calls")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    Ok((msg, calls))
}

/// A message with no signal: absent/null/empty content AND no usable
/// tool_calls. The provider answering with neither text nor tool calls is a
/// protocol error, not a normal answer.
fn is_empty_response(msg: &Value) -> bool {
    let no_text = !msg
        .get("content")
        .and_then(|c| c.as_str())
        .is_some_and(|c| !c.is_empty());
    let no_calls = !msg
        .get("tool_calls")
        .and_then(|t| t.as_array())
        .is_some_and(|c| !c.is_empty());
    no_text && no_calls
}

fn tool_call_fields(call: &Value) -> (String, String, String) {
    let id = call
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let name = call
        .pointer("/function/name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // `arguments` is a JSON-encoded STRING in the OpenAI format; tolerate
    // providers that inline an object instead.
    let args = match call.pointer("/function/arguments") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "{}".into(),
    };
    (id, name, args)
}

/// Run the full agent loop for one attempt. Logs every round-trip and tool
/// call through `log` (the attempt log). Tool errors feed back to the model
/// as content; only turn-cap / deadline / provider errors stop the loop.
// ponytail: 8 args are the resolved task context; a params struct would
// only move the call site. Revisit if a 9th ever lands.
#[allow(clippy::too_many_arguments)]
pub fn run(
    worker: &Worker,
    prompt: &str,
    wt: &Path,
    st: &Settings,
    task_max_turns: Option<u32>,
    task_scope: &[String],
    readonly: bool,
    log: &dyn Fn(&str),
    // The per-attempt scratch home (spec:
    // lifecycle/agent-homes-are-per-attempt-scratch), injected so the
    // harness's own tool calls see the agent's private home instead of the
    // orchestrator's. `None` = the opt-out (`AF_AGENT_HOME=orchestrator`).
    agent_home: Option<(String, String)>,
) -> Output {
    let max_turns = effective_max_turns(worker, st, task_max_turns);
    let deadline = Instant::now() + Duration::from_secs(st.agent_timeout_s);
    let url = format!(
        "{}/chat/completions",
        worker
            .api_base
            .as_deref()
            .unwrap_or("")
            .trim_end_matches('/')
    );
    let key = worker
        .api_key_env
        .as_ref()
        .and_then(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty());
    // Preflight (kb-r19, 2026-12-05): a declared api_key_env that is unset in
    // the orchestrator environment used to surface as an opaque provider 401
    // HTML page and burned whole attempts. Fail the attempt IMMEDIATELY with
    // an infra-classified reason ("API key" matches classify_failure's
    // credential vocabulary) so the receipt names the missing variable.
    if key.is_none() && worker.api_base.is_some() {
        if let Some(var) = worker.api_key_env.as_ref().filter(|s| !s.is_empty()) {
            return Output {
                final_text: String::new(),
                total_tokens: 0,
                prompt_tokens: None,
                completion_tokens: None,
                cost_micros: None,
                turns: 0,
                stop: Stop::ProviderError,
                error: Some(format!(
                    "missing-env: worker '{}' API key env '{}' is not set in the orchestrator environment",
                    worker.name, var
                )),
            };
        }
    }

    // Turn 1 MUST be [system, user]: strict gateways (z.ai error 1214,
    // academiccloud "No user query found in messages") reject a system-only
    // messages array. Role instructions live in system; the task itself is
    // the user query.
    let mut messages = vec![
        json!({"role": "system", "content": system_prompt(worker.mcp == Some(true))}),
        json!({"role": "user", "content": prompt}),
    ];
    let (mut total_tokens, mut turns) = (0u64, 0u32);
    let (mut prompt_tokens, mut completion_tokens) = (None::<u64>, None::<u64>);
    let mut cost_micros: Option<u64> = None;
    let mut final_text = String::new();

    let (env_pairs, env_allow) = crate::execute::agent_env(worker, &|k| std::env::var(k).ok());
    let mut env_pairs: Vec<(String, String)> = env_pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    // Per-attempt scratch home: the same injection the CLI spawn path does,
    // so the harness's bash/write/edit tools see the agent's private home.
    if let Some(pair) = agent_home {
        env_pairs.push(pair);
    }

    // spec: worker-context-memory-mcp — mcp:true unlocks the memory tools
    // (native pi-memory access) and the MCP stdio clients for THIS attempt.
    // Everything else keeps the legacy surface byte-for-byte.
    let memory_enabled = worker.mcp == Some(true);
    let mem = memory_enabled.then(|| MemoryAccess {
        dir: project_store_dir(),
        project: project_name(st),
    });
    let mut mcp_registry = if memory_enabled {
        let warn = |w: &str| log(w);
        let cfg = crate::mcp::discover(&st.repo_dir, &|k| std::env::var(k).ok(), &warn);
        crate::mcp::Registry::start(&cfg, &log)
    } else {
        crate::mcp::Registry::empty()
    };
    if !mcp_registry.is_empty() {
        log("mcp: registry active for this attempt");
    }

    // Loop yields (stop, error) on every exit; no dead sentinel init needed.
    let (stop, error) = loop {
        if turns >= max_turns {
            break (Stop::TurnCap, Some(turn_cap_error(max_turns)));
        }
        // Deadline is enforced at turn boundaries; a single tool call may
        // overshoot by up to TOOL_TIMEOUT.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break (
                Stop::Timeout,
                Some(format!(
                    "harness: exceeded agent_timeout_s ({}s)",
                    st.agent_timeout_s
                )),
            );
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(left.min(REQUEST_TIMEOUT_MAX)))
            .http_status_as_error(false)
            .build()
            .new_agent();
        turns += 1;
        log(&format!("harness: turn {turns}/{max_turns}"));
        let body = json!({
            "model": worker.model,
            "messages": messages,
            "tools": tool_schemas(memory_enabled, &mcp_registry),
            "tool_choice": "auto",
            // Strict gateways reject a request without max_tokens (litellm
            // assumes the full context window as output and errors with
            // ContextWindowExceededError). 32k bounds runaway outputs, too.
            "max_tokens": MAX_OUTPUT_TOKENS,
        });
        // Provider blips are retried IN-ATTEMPT (onlyoffice-hunt-r1/r2 lesson:
        // a 502/refused blinker burned the whole attempt budget on a task that
        // was otherwise fine). Transient = transport-level or 5xx/429; a 4xx
        // (bad request/auth) is fatal and keeps the old fast-fail behaviour.
        // Deadline is the outer bound: never sleep past the agent timeout.
        let (resp, header_cost) = match chat_once(&agent, &url, key.as_deref(), &body) {
            Ok((r, hc)) => (r, hc),
            Err(e) => {
                if !is_transient(&e) {
                    log(&format!("harness: {e}"));
                    break (Stop::ProviderError, Some(format!("harness: {e}")));
                }
                let mut delay = PROVIDER_RETRY_BASE;
                let mut attempt = 0u32;
                let mut got: Option<(Value, Option<u64>)> = None;
                loop {
                    attempt += 1;
                    let slept = delay.min(left.as_secs().saturating_sub(1));
                    std::thread::sleep(Duration::from_secs(slept.max(1)));
                    let agent2 = ureq::Agent::config_builder()
                        .timeout_global(Some(
                            left.saturating_sub(Duration::from_secs(slept))
                                .min(REQUEST_TIMEOUT_MAX),
                        ))
                        .http_status_as_error(false)
                        .build()
                        .new_agent();
                    log(&format!(
                        "harness: transient {e} — retry {attempt} in {slept}s"
                    ));
                    match chat_once(&agent2, &url, key.as_deref(), &body) {
                        Ok((r, hc)) => {
                            got = Some((r, hc));
                            break;
                        }
                        Err(e2) => {
                            if !is_transient(&e2) || slept < delay {
                                log(&format!("harness: {e2}"));
                                break;
                            }
                            delay = (delay * 2).min(PROVIDER_RETRY_MAX);
                        }
                    }
                }
                match got {
                    Some((r, hc)) => (r, hc),
                    None => {
                        break (
                            Stop::ProviderError,
                            Some(
                                "harness: provider exhausted after in-attempt retries".to_string(),
                            ),
                        )
                    }
                }
            }
        };
        if let Some(u) = resp.pointer("/usage/total_tokens").and_then(|t| t.as_u64()) {
            total_tokens = total_tokens.saturating_add(u);
        }
        // Split accumulation: a provider reporting either side opts in;
        // missing sides keep the pair partial-but-accumulated (Some only
        // once seen, so a split-less provider stays None).
        if let Some(p) = resp
            .pointer("/usage/prompt_tokens")
            .and_then(|t| t.as_u64())
        {
            prompt_tokens = Some(prompt_tokens.map_or(p, |acc: u64| acc.saturating_add(p)));
        }
        if let Some(c) = resp
            .pointer("/usage/completion_tokens")
            .and_then(|t| t.as_u64())
        {
            completion_tokens = Some(completion_tokens.map_or(c, |acc: u64| acc.saturating_add(c)));
        }
        // Cost accumulation (dogfood-r1 ledger defect: the builtin path never
        // extracted cost, so `cost_micros` was None in every receipt and the
        // ledger ran estimate-only). Both provider shapes: litellm's
        // root-level `cost` (USD float, what that gateway emits when cost
        // tracking is on) or OpenAI-style `usage.cost.total`. Strictly
        // positive and finite only — a reported 0 is "not tracked", never
        // "free" (mirrors transcript::cost_micros_from).
        if let Some(m) = header_cost.or_else(|| round_cost_micros(&resp)) {
            cost_micros = Some(cost_micros.map_or(m, |acc| acc.saturating_add(m)));
        }
        let (msg, calls) = match parse_message(&resp) {
            Ok(m) => m,
            Err(e) => break (Stop::ProviderError, Some(format!("harness: {e}"))),
        };
        final_text = msg
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        if calls.is_empty() {
            // Spec §8: no text and no tool_calls is a provider error, not a
            // normal answer.
            if is_empty_response(&msg) {
                log("harness: provider empty response (no text, no tool_calls)");
                break (
                    Stop::ProviderError,
                    Some("harness: provider empty response (no text, no tool_calls)".to_string()),
                );
            }
            log(&format!(
                "harness: done after {turns} turn(s), {total_tokens} tokens"
            ));
            break (Stop::Normal, None);
        }
        messages.push(msg);
        for call in &calls {
            let (id, name, args) = tool_call_fields(call);
            log(&format!("tool {name} {}", truncate_chars(&args, 512)));
            // MCP-routed names bypass run_tool entirely — they talk to the
            // per-attempt server registry, never the worktree.
            let tool_result = if name.starts_with("mcp__") {
                let parsed: Value = serde_json::from_str(&args).unwrap_or(json!({}));
                mcp_registry.call(&name, &parsed, &log)
            } else {
                run_tool(
                    &name,
                    &args,
                    wt,
                    &env_pairs,
                    &env_allow,
                    task_scope,
                    readonly,
                    mem.as_ref(),
                    log,
                )
            };
            let content = match tool_result {
                Ok(s) => s,
                Err(e) => format!("ERROR: {e}"),
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": content,
            }));
        }
    };

    Output {
        final_text,
        total_tokens,
        prompt_tokens,
        completion_tokens,
        cost_micros,
        turns,
        stop,
        error,
    }
}

/// One tool-less completion for the director transport (spec:
/// director/director-request-carries-the-campaign-state): `[system, user]`
/// — the same turn-1 shape the loop uses, because strict gateways reject a
/// system-only array — with NO tools, NO MCP registry and NO worktree. The
/// model can only answer in text; every action it proposes is validated by
/// `director::actions` afterwards. Builtin workers only (`cli: "builtin"`);
/// CLI workers go through `execute::consult_cli`.
pub fn complete_once(
    worker: &Worker,
    st: &Settings,
    system: &str,
    user: &str,
    log: &dyn Fn(&str),
) -> Output {
    let url = format!(
        "{}/chat/completions",
        worker
            .api_base
            .as_deref()
            .unwrap_or("")
            .trim_end_matches('/')
    );
    let key = worker
        .api_key_env
        .as_ref()
        .and_then(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty());
    // Preflight (kb-r19, 2026-12-05): a declared api_key_env that is unset in
    // the orchestrator environment used to surface as an opaque provider 401
    // HTML page and burned whole attempts. Fail the attempt IMMEDIATELY with
    // an infra-classified reason ("API key" matches classify_failure's
    // credential vocabulary) so the receipt names the missing variable.
    if key.is_none() && worker.api_base.is_some() {
        if let Some(var) = worker.api_key_env.as_ref().filter(|s| !s.is_empty()) {
            return Output {
                final_text: String::new(),
                total_tokens: 0,
                prompt_tokens: None,
                completion_tokens: None,
                cost_micros: None,
                turns: 0,
                stop: Stop::ProviderError,
                error: Some(format!(
                    "missing-env: worker '{}' API key env '{}' is not set in the orchestrator environment",
                    worker.name, var
                )),
            };
        }
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(st.agent_timeout_s)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let body = json!({
        "model": worker.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "max_tokens": MAX_OUTPUT_TOKENS,
    });
    log("harness: director consultation (single turn, no tools)");
    let resp = match chat_once(&agent, &url, key.as_deref(), &body) {
        Ok((r, _hc)) => r,
        Err(e) => {
            log(&format!("harness: {e}"));
            return Output {
                final_text: String::new(),
                total_tokens: 0,
                prompt_tokens: None,
                completion_tokens: None,
                cost_micros: None,
                turns: 1,
                stop: Stop::ProviderError,
                error: Some(format!("harness: {e}")),
            };
        }
    };
    let total_tokens = resp
        .pointer("/usage/total_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let pick = |p: &str| resp.pointer(p).and_then(|t| t.as_u64());
    let (prompt_tokens, completion_tokens) = (
        pick("/usage/prompt_tokens"),
        pick("/usage/completion_tokens"),
    );
    let (msg, calls) = match parse_message(&resp) {
        Ok(m) => m,
        Err(e) => {
            log(&format!("harness: {e}"));
            return Output {
                final_text: String::new(),
                total_tokens,
                prompt_tokens,
                completion_tokens,
                cost_micros: None,
                turns: 1,
                stop: Stop::ProviderError,
                error: Some(format!("harness: {e}")),
            };
        }
    };
    let final_text = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    // A tool call is not an answer here: no tools were offered, so a
    // model that emits one anyway (or answers nothing) is a protocol error.
    if !calls.is_empty() || is_empty_response(&msg) {
        let reason = if calls.is_empty() {
            "provider empty response (no text, no tool_calls)"
        } else {
            "provider answered with tool calls although none were offered"
        };
        log(&format!("harness: {reason}"));
        return Output {
            final_text,
            total_tokens,
            prompt_tokens,
            completion_tokens,
            cost_micros: None,
            turns: 1,
            stop: Stop::ProviderError,
            error: Some(format!("harness: {reason}")),
        };
    }
    log(&format!(
        "harness: director answered ({total_tokens} tokens)"
    ));
    Output {
        final_text,
        total_tokens,
        prompt_tokens,
        completion_tokens,
        cost_micros: None,
        turns: 1,
        stop: Stop::Normal,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Deref;

    /// RAII guard for a scratch directory under std::env::temp_dir()
    /// (agentflow#10): the directory is removed when the guard drops — on
    /// success OR panic — so test runs never leak `af-*` scratch dirs.
    pub struct TmpDirGuard {
        path: PathBuf,
    }

    impl TmpDirGuard {
        fn new(path: PathBuf) -> Self {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TmpDirGuard { path }
        }
    }

    impl Deref for TmpDirGuard {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.path
        }
    }

    impl AsRef<Path> for TmpDirGuard {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TmpDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Without the sentence the memory/MCP tools are orphans: the base prompt names
    /// bash/write/edit and a model never discovers the rest (wo-finish, attempt 2).
    #[test]
    fn system_prompt_names_the_knowledge_tools_only_when_they_are_present() {
        let plain = system_prompt(false);
        let aware = system_prompt(true);
        assert!(plain.starts_with(SYSTEM_PROMPT) && !plain.contains("mcp__"));
        assert!(aware.starts_with(SYSTEM_PROMPT) && aware.contains("mcp__<server>__<tool>"));
        assert!(aware.contains("memory_store") && aware.contains("BEFORE you plan"));
    }

    // spec: cost/measured-cost-outranks-declared (dogfood-r1 ledger defect:
    // cost_micros was None in every builtin-harness receipt because this
    // path never extracted cost — the ledger silently ran estimate-only).
    #[test]
    fn round_cost_micros_accepts_both_provider_shapes_and_rejects_nonmeasurements() {
        let usd = |v: serde_json::Value| serde_json::json!({ "cost": v });
        let usage_cost = |v: serde_json::Value| serde_json::json!({ "usage": { "total_tokens": 30, "cost": { "total": v } } });
        // litellm root shape (what a litellm gateway emits when cost tracking
        // is on) and OpenAI-style usage.cost.total both count.
        assert_eq!(
            round_cost_micros(&usd(serde_json::json!(0.000123))),
            Some(123)
        );
        assert_eq!(
            round_cost_micros(&usage_cost(serde_json::json!(1.5))),
            Some(1_500_000)
        );
        // A reported 0 is "not tracked", never "free" — no measurement.
        assert_eq!(round_cost_micros(&usd(serde_json::json!(0))), None);
        assert_eq!(round_cost_micros(&usage_cost(serde_json::json!(0))), None);
        // Negative, string, null, missing — none is a measurement.
        assert_eq!(round_cost_micros(&usd(serde_json::json!(-0.5))), None);
        assert_eq!(round_cost_micros(&usd(serde_json::json!("0.1"))), None);
        assert_eq!(round_cost_micros(&usd(serde_json::Value::Null)), None);
        assert_eq!(round_cost_micros(&serde_json::json!({})), None);
        // Sub-micro costs round to 0 and are then not a measurement (never
        // a fake 1 µUSD floor).
        assert_eq!(round_cost_micros(&usd(serde_json::json!(0.0000001))), None);
    }

    // spec: cost/measured-cost-outranks-declared — litellm 1.82.x reports
    // the measured cost ONLY in the `x-litellm-response-cost` header (the
    // body carries no cost at all); measured live against a litellm 1.82.x
    // (groq 200: `x-litellm-response-cost: 2.764e-05`).
    #[test]
    fn header_cost_micros_parses_litellm_scientific_notation_and_rejects_zero() {
        // Live-observed values.
        assert_eq!(header_cost_micros("2.764e-05"), Some(28));
        assert_eq!(header_cost_micros("0.0000123"), Some(12));
        assert_eq!(header_cost_micros(" 1.5 "), Some(1_500_000));
        // Free-tier / not-tracked values are not measurements.
        assert_eq!(header_cost_micros("0"), None);
        assert_eq!(header_cost_micros("0.0"), None);
        assert_eq!(header_cost_micros("-1e-05"), None);
        assert_eq!(header_cost_micros("abc"), None);
        assert_eq!(header_cost_micros(""), None);
        assert_eq!(header_cost_micros("nan"), None);
    }

    /// A checkout's directory name is not the project: without the override,
    /// `server-leptos-port` files its memory where no `world-office` session
    /// (nor a director filtering on the project) will ever look.
    #[test]
    fn project_name_honours_the_named_project_over_the_dirname() {
        let st = Settings {
            repo_dir: PathBuf::from("/repos/server-leptos-port"),
            ..Settings::from_env()
        };
        assert_eq!(project_name(&st), "server-leptos-port");
        std::env::set_var("AF_MEMORY_PROJECT", " world-office ");
        assert_eq!(project_name(&st), "world-office");
        std::env::set_var("AF_MEMORY_PROJECT", "   ");
        assert_eq!(project_name(&st), "server-leptos-port");
        std::env::remove_var("AF_MEMORY_PROJECT");
    }

    fn wt() -> TmpDirGuard {
        // Parallel tests share one process, hence one pid: without a unique
        // suffix they clobber each other's temp dir (remove_dir_all in one
        // test deletes f.txt another test is mid-write).
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "af-harness-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        TmpDirGuard::new(d)
    }

    #[test]
    fn resolve_inside_rejects_absolute_and_escaping() {
        let d = wt();
        assert!(resolve_inside(&d, "/etc/passwd").is_err());
        assert!(resolve_inside(&d, "../outside.txt").is_err());
        assert!(resolve_inside(&d, "a/../../outside.txt").is_err());
        assert!(resolve_inside(&d, "").is_err());
        // Windows drive-relative path: neither absolute nor RootDir, but a
        // Prefix push replaces the base — must be rejected.
        #[cfg(windows)]
        {
            assert!(resolve_inside(&d, "C:foo").is_err());
            assert!(resolve_inside(&d, r"C:\temp\x").is_err());
        }
        // On non-Windows these are ordinary relative names and stay contained.
        #[cfg(not(windows))]
        {
            assert!(resolve_inside(&d, "C:foo").is_ok());
            assert!(resolve_inside(&d, r"C:\temp\x").is_ok());
        }
        assert_eq!(
            resolve_inside(&d, "src/a.txt").unwrap(),
            d.join("src").join("a.txt")
        );
        assert_eq!(resolve_inside(&d, "a/../b.txt").unwrap(), d.join("b.txt"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_creates_file_and_edit_replaces_first_unique() {
        let d = wt();
        tool_write(&d, "f.txt", "alpha beta alpha").unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("f.txt")).unwrap(),
            "alpha beta alpha"
        );
        tool_edit(&d, "f.txt", "beta", "BETA").unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("f.txt")).unwrap(),
            "alpha BETA alpha"
        );
        // not unique now
        let err = tool_edit(&d, "f.txt", "alpha", "x").unwrap_err();
        assert!(err.contains("not unique"), "{err}");
        // not found
        let err = tool_edit(&d, "f.txt", "missing", "x").unwrap_err();
        assert!(err.contains("not found"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#memory-tools-work-through-run-tool
    fn memory_tools_dispatch_when_enabled() {
        let d = wt();
        let store = d.parent().unwrap().join("mem-store");
        let _ = std::fs::remove_dir_all(&store);
        let log = |_: &str| {};
        let mem = MemoryAccess {
            dir: store.clone(),
            project: "agentflow".into(),
        };
        // Store (project defaults to the campaign repo basename).
        let out = run_tool(
            "memory_store",
            r#"{"topic":"coverage gate","content":"never lower the floor","category":"decision","tags":"agentflow,ci"}"#,
            &d, &[], &[], &[], false, Some(&mem), &log,
        )
        .expect("store works");
        assert!(out.contains("\"stored\":true"), "{out}");
        assert!(out.contains("\"project\":\"agentflow\""), "{out}");
        // Search finds it.
        let out = run_tool(
            "memory_search",
            r#"{"query":"coverage gate"}"#,
            &d,
            &[],
            &[],
            &[],
            false,
            Some(&mem),
            &log,
        )
        .expect("search works");
        assert!(out.contains("never lower the floor"), "{out}");
        // Stats counts it.
        let out = run_tool(
            "memory_stats",
            "{}",
            &d,
            &[],
            &[],
            &[],
            false,
            Some(&mem),
            &log,
        )
        .expect("stats works");
        assert!(out.contains("\"total\":1"), "{out}");
        // Bad category is an error result, not a panic.
        let err = run_tool(
            "memory_store",
            r#"{"topic":"t","content":"c","category":"drama"}"#,
            &d,
            &[],
            &[],
            &[],
            false,
            Some(&mem),
            &log,
        )
        .unwrap_err();
        assert!(err.contains("category"), "{err}");
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn memory_tools_cover_stats_empty_and_array_tags() {
        let d = wt();
        let store = d.parent().unwrap().join("mem-store-2");
        let _ = std::fs::remove_dir_all(&store);
        let log = |_: &str| {};
        let mem = MemoryAccess {
            dir: store.clone(),
            project: "agentflow".into(),
        };
        // stats on a store file that does not exist yet must not panic —
        // the memory store is lazily created on first append.
        let out = run_tool(
            "memory_stats",
            "{}",
            &d,
            &[],
            &[],
            &[],
            false,
            Some(&mem),
            &log,
        )
        .expect("stats on empty store");
        assert!(out.contains("\"total\":0"), "{out}");
        // tags accepted as an array (not only the comma-string form).
        let out = run_tool(
            "memory_store",
            r#"{"topic":"t","content":"c","category":"insight","tags":["x","y"]}"#,
            &d,
            &[],
            &[],
            &[],
            false,
            Some(&mem),
            &log,
        )
        .expect("store with array tags");
        assert!(out.contains("\"stored\":true"), "{out}");
        // An unknown op is an error result naming it, never a panic.
        let log = |_: &str| {};
        let err = memory_tool(&store, "agentflow", "frobnicate", &json!({}), &log)
            .expect_err("unknown op errors");
        assert!(err.contains("unknown op"), "{err}");
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#memory-tools-are-gated-on-worker-mcp
    // spec: lifecycle/worker-memory-access-pi-memory#memory-tools-registered-only-when-enabled
    fn memory_tools_unknown_when_disabled_and_exempt_from_guards() {
        let d = wt();
        let log = |_: &str| {};
        // Disabled worker: the tool names simply don't exist.
        let err = run_tool(
            "memory_search",
            r#"{"query":"x"}"#,
            &d,
            &[],
            &[],
            &[],
            false,
            None,
            &log,
        )
        .unwrap_err();
        assert!(err.contains("unknown tool"), "{err}");
        // Enabled + readonly + out-of-scope worktree: memory still works —
        // it never touches worktree files, so scope guards don't apply.
        let store = d.parent().unwrap().join("mem-store-ro");
        let _ = std::fs::remove_dir_all(&store);
        let mem = MemoryAccess {
            dir: store.clone(),
            project: "p".into(),
        };
        run_tool(
            "memory_store",
            r#"{"topic":"t","content":"c","category":"insight"}"#,
            &d,
            &[],
            &[],
            &["src/".to_string()],
            true,
            Some(&mem),
            &log,
        )
        .expect("memory ignores readonly + scope guards");
        assert!(!d.join(".pi").exists(), "store lives outside the worktree");
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn run_tool_reports_errors_as_content_not_panic() {
        let d = wt();
        let logged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lg = logged.clone();
        let log = move |s: &str| lg.lock().unwrap().push(s.to_string());
        let err = run_tool("nope", "{}", &d, &[], &[], &[], false, None, &log).unwrap_err();
        assert!(err.contains("unknown tool"), "{err}");
        let err = run_tool("edit", "not json", &d, &[], &[], &[], false, None, &log).unwrap_err();
        assert!(!err.is_empty(), "{err}");
        let err = run_tool(
            "write",
            r#"{"path":"x.txt","content":123}"#,
            &d,
            &[],
            &[],
            &[],
            false,
            None,
            &log,
        )
        .unwrap_err();
        assert!(!err.is_empty(), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    // spec: lifecycle/write-time-scope-guard-for-builtin-workers
    // spec: lifecycle/write-time-scope-guard-for-builtin-workers#out-of-scope-write-rejected-at-call-time
    // spec: lifecycle/write-time-scope-guard-for-builtin-workers#in-scope-write-allowed
    // spec: lifecycle/readonly-attempt-completion#readonly-write-rejected-by-the-harness
    fn write_guard_flags_out_of_scope_and_readonly() {
        let d = wt();
        std::fs::create_dir_all(d.join("src")).unwrap();
        let scope = vec!["src/**".to_string()];
        // Out of scope: rejected at tool-call time, model sees the message.
        let logged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lg = logged.clone();
        let log = move |s: &str| lg.lock().unwrap().push(s.to_string());
        let err = run_tool(
            "write",
            r#"{"path":"README.md","content":"x"}"#,
            &d,
            &[],
            &[],
            &scope,
            false,
            None,
            &log,
        )
        .unwrap_err();
        assert!(err.contains("outside task scope"), "{err}");
        assert!(err.contains("src/**"), "{err}");
        assert!(!d.join("README.md").exists());
        // In scope: allowed.
        let out = run_tool(
            "write",
            r#"{"path":"src/lib.rs","content":"fn x() {}"}"#,
            &d,
            &[],
            &[],
            &scope,
            false,
            None,
            &log,
        )
        .unwrap();
        assert!(out.starts_with("wrote"), "{out}");
        // Edit out of scope: rejected.
        let err = run_tool(
            "edit",
            r#"{"path":"README.md","old":"a","new":"b"}"#,
            &d,
            &[],
            &[],
            &scope,
            false,
            None,
            &log,
        )
        .unwrap_err();
        assert!(err.contains("outside task scope"), "{err}");
        // Readonly: every write/edit rejected regardless of scope.
        let scope_empty: Vec<String> = Vec::new();
        let err = run_tool(
            "write",
            r#"{"path":"any.txt","content":"x"}"#,
            &d,
            &[],
            &[],
            &scope_empty,
            true,
            None,
            &log,
        )
        .unwrap_err();
        assert!(err.contains("readonly"), "{err}");
        assert!(!d.join("any.txt").exists());
        let err = run_tool(
            "edit",
            r#"{"path":"src/lib.rs","old":"a","new":"b"}"#,
            &d,
            &[],
            &[],
            &scope,
            true,
            None,
            &log,
        )
        .unwrap_err();
        assert!(err.contains("readonly"), "{err}");
        // Empty scope means any file is allowed.
        let out = run_tool(
            "write",
            r#"{"path":"notes.md","content":"x"}"#,
            &d,
            &[],
            &[],
            &scope_empty,
            false,
            None,
            &log,
        )
        .unwrap();
        assert!(out.starts_with("wrote"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn truncate_chars_counts_chars_not_bytes() {
        let mut s = String::new();
        // 'é' is 2 bytes in UTF-8; exceed the char budget with multibyte chars.
        while s.chars().count() <= TOOL_OUTPUT_MAX {
            s.push('é');
        }
        assert_eq!(
            truncate_chars(&s, TOOL_OUTPUT_MAX).chars().count(),
            TOOL_OUTPUT_MAX
        );
    }

    #[test]
    fn turn_cap_resolution_prefers_task_then_worker_then_env_then_default() {
        let mut w = Worker {
            max_turns: Some(7),
            ..Worker::default()
        };
        let mut st = Settings::from_env();
        st.agent_max_turns = 9;
        assert_eq!(effective_max_turns(&w, &st, Some(3)), 3);
        assert_eq!(effective_max_turns(&w, &st, None), 7);
        w.max_turns = None;
        assert_eq!(effective_max_turns(&w, &st, None), 9);
        st.agent_max_turns = 0;
        assert_eq!(effective_max_turns(&w, &st, None), DEFAULT_MAX_TURNS);
        assert_eq!(effective_max_turns(&w, &st, Some(128)), 128);
    }

    #[test]
    fn stop_maps_to_cmd_kinds() {
        assert_eq!(Stop::Normal.cmd_kind(), CmdKind::Success);
        assert_eq!(Stop::TurnCap.cmd_kind(), CmdKind::Stalled);
        assert_eq!(Stop::Timeout.cmd_kind(), CmdKind::Timeout);
        assert_eq!(Stop::ProviderError.cmd_kind(), CmdKind::NonZero);
    }

    #[test]
    fn is_transient_completes_the_vocabulary() {
        assert!(is_transient("provider transport: connection refused"));
        assert!(is_transient("provider transport: reset by peer"));
        assert!(is_transient("timed out waiting"));
        assert!(is_transient("eof before request body"));
        assert!(is_transient("connection socket error"));
        assert!(is_transient("provider http 502: upstream"));
        assert!(is_transient("provider http 503: overloaded"));
        assert!(is_transient("provider http 500"));
        assert!(is_transient("provider http 429: rate"));
        assert!(!is_transient("provider http 401: bad key"));
        assert!(!is_transient("harness: turn cap 8 reached"));
        assert!(!is_transient("accept gate failed for A"));
    }

    #[test]
    fn tool_schemas_include_memory_tools_only_when_enabled() {
        let reg = crate::mcp::Registry::empty();
        let plain = tool_schemas(false, &reg);
        let names: Vec<String> = plain
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(names, ["bash", "write", "edit"]);
        let with_mem = tool_schemas(true, &reg);
        let names: Vec<String> = with_mem
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            names.contains(&"memory_search".to_string())
                && names.contains(&"memory_store".to_string()),
            "{names:?}"
        );
    }

    #[test]
    fn run_preflights_a_declared_but_unset_api_key_env() {
        // A worker that declares api_key_env which the orchestrator env does
        // not contain must fail the attempt instantly with a `missing-env`
        // ProviderError (kb-r19), not burn time on a 401.
        let d = wt();
        let st = Settings {
            repo_dir: d.clone(),
            state_dir: d.clone(),
            worktree_root: d.join("wt"),
            agent_timeout_s: 10,
            ..Settings::default()
        };
        let w = Worker {
            name: "w1".into(),
            provider: "openai".into(),
            model: "gpt-4o".into(),
            api_base: Some("http://127.0.0.1:9".into()), // unreachable
            api_key_env: Some("AF_TEST_NO_SUCH_KEY".into()), // unset
            ..Worker::default()
        };
        let out = run(&w, "do it", &d, &st, None, &[], false, &|_| {}, None);
        assert_eq!(out.stop, Stop::ProviderError);
        let e = out.error.unwrap_or_default();
        assert!(
            e.contains("missing-env") && e.contains("AF_TEST_NO_SUCH_KEY"),
            "{e}"
        );
        assert_eq!(out.turns, 0);
        // complete_once uses the same preflight.
        let out = complete_once(&w, &st, "sys", "user", &|_| {});
        assert_eq!(out.stop, Stop::ProviderError);
        assert!(out.error.unwrap_or_default().contains("missing-env"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn turn_cap_error_is_the_exact_stop_reason_and_round_trips() {
        // The error string and the classifier must agree with the byte the
        // loop actually stops with — a mismatch would make a continuation
        // impossible to recognise (the loop uses turn_cap_error, so this is
        // a round-trip guarantee).
        assert_eq!(turn_cap_error(8), "harness: turn cap 8 reached");
        assert_eq!(turn_cap_from_error(&turn_cap_error(8)), Some(8));
        assert_eq!(turn_cap_from_error(&turn_cap_error(128)), Some(128));
    }

    #[test]
    fn turn_cap_classifier_rejects_every_nonturncap_stop() {
        // Timeout, provider and normal stops must never classify as a
        // turn-cap stop — a timeout is NOT a budget signal worth a
        // continuation (the work is not verifiably committed).
        assert_eq!(
            turn_cap_from_error("harness: exceeded agent_timeout_s (3600s)"),
            None
        );
        assert_eq!(
            turn_cap_from_error("harness: provider empty response (no text, no tool_calls)"),
            None
        );
        assert_eq!(
            turn_cap_from_error("acceptance gate failed (exit 1): boom"),
            None
        );
        assert_eq!(turn_cap_from_error(""), None);
        // A turn-cap-shaped prefix WITHOUT a parseable number is not a turn
        // cap (defensive: never continue on an ambiguous reason).
        assert_eq!(turn_cap_from_error("harness: turn cap reached"), None);
        assert_eq!(turn_cap_from_error("harness: turn cap nope reached"), None);
        // A suffix (e.g. "; work kept on branch …") must not break parsing.
        assert_eq!(
            turn_cap_from_error(
                "harness: turn cap 16 reached; work kept on branch tf/A-rejected-1-1"
            ),
            Some(16)
        );
    }

    #[test]
    fn parse_message_extracts_calls_and_tool_args() {
        let resp: Value = serde_json::from_str(
            r#"{"choices":[{"message":{"role":"assistant","content":null,
               "tool_calls":[{"id":"c1","type":"function",
               "function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]}}],
               "usage":{"total_tokens":15}}"#,
        )
        .unwrap();
        let (msg, calls) = parse_message(&resp).unwrap();
        assert_eq!(calls.len(), 1);
        let (id, name, args) = tool_call_fields(&calls[0]);
        assert_eq!((id.as_str(), name.as_str()), ("c1", "bash"));
        assert!(args.contains("ls"));
        assert!(msg.get("tool_calls").is_some());

        let empty =
            parse_message(&serde_json::json!({"choices":[{"message":{"content":"hi"}}]})).unwrap();
        assert!(empty.1.is_empty());
    }

    #[test]
    fn parse_message_rejects_malformed() {
        assert!(parse_message(&serde_json::json!({})).is_err());
    }

    #[test]
    fn is_empty_response_classifies_no_signal_messages() {
        assert!(is_empty_response(&serde_json::json!({ "content": null })));
        assert!(is_empty_response(&serde_json::json!({})));
        assert!(is_empty_response(&serde_json::json!({ "content": "" })));
        assert!(!is_empty_response(&serde_json::json!({ "content": "hi" })));
        assert!(!is_empty_response(&serde_json::json!(
            { "tool_calls": [{ "id": "c1", "function": { "name": "bash", "arguments": "{}" } }] }
        )));
    }

    #[test]
    fn scope_probe_detects_out_of_scope_bash_file() {
        let d = wt();
        std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&d)
            .status()
            .ok();
        std::process::Command::new("git")
            .arg("config")
            .arg("user.email")
            .arg("t@t.t")
            .current_dir(&d)
            .status()
            .ok();
        std::process::Command::new("git")
            .arg("config")
            .arg("user.name")
            .arg("t")
            .current_dir(&d)
            .status()
            .ok();
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/main.rs"), "fn main(){}").unwrap();
        std::fs::write(d.join("out.txt"), "bad").unwrap();
        let err = scope_probe(&d, &["src/**".to_string()], &|_| {})
            .expect_err("should flag out-of-scope out.txt");
        assert!(err.contains("out.txt"));
        assert!(err.contains("src/**"));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn scope_probe_allows_in_scope_bash_file() {
        let d = wt();
        std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&d)
            .status()
            .ok();
        std::process::Command::new("git")
            .arg("config")
            .arg("user.email")
            .arg("t@t.t")
            .current_dir(&d)
            .status()
            .ok();
        std::process::Command::new("git")
            .current_dir(&d)
            .arg("config")
            .arg("user.name")
            .arg("t")
            .status()
            .ok();
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/main.rs"), "fn main(){}").unwrap();
        scope_probe(&d, &["src/**".to_string()], &|_| {}).expect("src/main.rs should be in scope");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn scope_probe_empty_scope_allows_any() {
        let d = wt();
        std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&d)
            .status()
            .ok();
        std::fs::write(d.join("anywhere.txt"), "ok").unwrap();
        scope_probe(&d, &[], &|_| {}).expect("empty scope allows all");
        std::fs::remove_dir_all(&d).ok();
    }
}
