//! Config: task/worker schemas + validation + `AF_*` environment overrides
//! (legacy `TF_*` names are still read; see [`af_var`]).
//!
//! Schema shapes are compatible with taskfleet's shipped config examples so
//! existing campaign configs work as the integration corpus (ADR-4).

use crate::execute::error;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

// The hand-rolled, dependency-free error enum of task dg-improve-errors
// lives in `src/error.rs`, registered by `src/execute/mod.rs` with an
// explicit `#[path]` (the same pattern `src/run/mod.rs` uses for
// `execute/runmod_testing.rs`) because this slice may not edit
// `src/lib.rs`. It is reachable as `agentflow::execute::error::Error`;
// FOLLOW-UP: hoist to a top-level `pub mod error;` in `lib.rs` once the
// scope allows it (the file location never changes, only the declaration).

// ---------------------------------------------------------------------------
// Data models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Ready,
    Running,
    Done,
    Failed,
}

impl TaskState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, TaskState::Done | TaskState::Failed)
    }
}

/// Priority rank: accepts a number or the corpus' string levels (LOW/MEDIUM/
/// HIGH/CRITICAL). Used as a tie-breaker when multiple tasks are ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Priority {
    Num(i64),
    Str(String),
}

impl Default for Priority {
    fn default() -> Self {
        Priority::Num(0)
    }
}

impl Priority {
    pub fn rank(&self) -> i64 {
        match self {
            Priority::Num(n) => *n,
            Priority::Str(s) => match s.to_uppercase().as_str() {
                "LOW" | "MINOR" => -10,
                "MEDIUM" | "NORMAL" | "MED" => 0,
                "HIGH" => 10,
                "CRITICAL" | "URGENT" => 20,
                _ => 0,
            },
        }
    }
}

/// Serde default for `Task::gate_replay`: the flag is opt-out — tasks that
/// omit it parse as `true` (the gate is assumed replay-safe).
fn default_true() -> bool {
    true
}

/// Serde default for `Worker::output`: the field is opt-in — a workers.json
/// that omits it keeps today's behaviour exactly (text mode: raw agent
/// output in the log, no token capture), no migration needed.
fn default_output() -> String {
    "text".to_string()
}

/// Worker opt-out for turn-cap continuation (spec:
/// lifecycle/turn-cap-continuation-attempt#continuation-opt-out). Default
/// true: a worker that sets `"continuation": false` never gets a
/// continuation dispatch on a capped attempt.
fn default_continuation() -> bool {
    true
}

/// Per-task context injected into the agent prompt via the `{{CONTEXT}}`
/// placeholder. A single string renders verbatim; an array renders
/// newline-joined. Empty variants are normalized to NO context at load time
/// (`de_opt_task_context`), so absent/empty is indistinguishable from unset
/// downstream — a task whose `{{#CONTEXT}}…{{/CONTEXT}}` section is dropped
/// just renders without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskContext {
    Text(String),
    Lines(Vec<String>),
}

impl TaskContext {
    /// The prompt-renderable string (newline-joined for the array form).
    pub fn rendered(&self) -> String {
        match self {
            TaskContext::Text(s) => s.clone(),
            TaskContext::Lines(ls) => ls.join("\n"),
        }
    }
}

/// Symmetric with the JSON shape so a re-serialized task keeps the form the
/// operator wrote (`"context": "…"` vs `"context": ["…"]`), never the
/// enum-variant encoding.
impl Serialize for TaskContext {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            TaskContext::Text(t) => s.serialize_str(t),
            TaskContext::Lines(ls) => ls.serialize(s),
        }
    }
}

/// Deserialize `context` into `Option<TaskContext>`, normalizing the
/// absent/null/empty-string/empty-array cases to `None` (per the task
/// schema-loading delta). A non-string, non-array value and a non-string
/// array entry are HARD loading errors — a human readable one naming the
/// expected shape — so a typo is caught at config time, not mid-attempt.
fn de_opt_task_context<'de, D>(d: D) -> Result<Option<TaskContext>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(d)? {
        None => Ok(None),
        Some(serde_json::Value::String(s)) => {
            if s.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(TaskContext::Text(s)))
            }
        }
        Some(serde_json::Value::Array(items)) => {
            let mut lines = Vec::new();
            for v in items {
                match v {
                    serde_json::Value::String(s) => lines.push(s),
                    // Object entries ({path,url,why} from campaign generators) are
                    // flattened to "path — why" instead of hard-failing: every
                    // operator hitting a new tasks.json dialect had to discover
                    // this error by hand (kb-r15, 2026-12-05).
                    serde_json::Value::Object(mut m) => {
                        let why = m
                            .remove("why")
                            .and_then(|w| w.as_str().map(str::to_string))
                            .unwrap_or_default();
                        let head = ["path", "url", "file", "name"]
                            .iter()
                            .find_map(|k| m.remove(*k).and_then(|x| x.as_str().map(str::to_string)))
                            .unwrap_or_default();
                        let line = match (head.is_empty(), why.is_empty()) {
                            (false, false) => format!("{head} — {why}"),
                            (false, true) => head,
                            (true, false) => why,
                            (true, true) => {
                                return Err(D::Error::custom(
                                    "context object entries need path|url|file|name and/or why",
                                ))
                            }
                        };
                        lines.push(line);
                    }
                    _ => {
                        return Err(D::Error::custom(
                            "context array entries must be strings or {path,url} objects",
                        ))
                    }
                }
            }
            if lines.is_empty() {
                Ok(None)
            } else {
                Ok(Some(TaskContext::Lines(lines)))
            }
        }
        Some(_) => Err(D::Error::custom(
            "task context must be a string or an array of strings",
        )),
    }
}

/// `deps` accepts a bare string or an array of strings (see `Task::deps`).
fn de_deps_lenient<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::String(s) => Ok(vec![s]),
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(|x| {
                x.as_str().map(str::to_string).ok_or_else(|| {
                    <D::Error as serde::de::Error>::custom("deps entries must be strings")
                })
            })
            .collect(),
        serde_json::Value::Null => Ok(Vec::new()),
        _ => Err(<D::Error as serde::de::Error>::custom(
            "deps must be a string or an array of strings",
        )),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
// Unknown keys are a config error: a task-level `max_attempts` used to vanish here
// while looking exactly like the (workers.json) retry budget.
#[serde(default, deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub title: String,
    /// A single dependency may be written as a plain string; one-element arrays
    /// were always the majority of real configs, and the serde error for the
    /// shorthand ("invalid type: string, expected a sequence") forced every
    /// campaign author into a JSON round-trip to find out (kb-r19/l4-r21,
    /// 2026-12-05). Multi-dependency lists are unaffected.
    #[serde(deserialize_with = "de_deps_lenient")]
    pub deps: Vec<String>,
    pub scope: Vec<String>,
    /// The files the operator BELIEVES the agent must edit (round-12).
    /// Optional and purely declarative: absent/empty = the normal case,
    /// no behaviour change at all. Its only consumer is `validate`, which
    /// REJECTS (hard error, so `af validate` exits 2) a `touch` entry that
    /// no `scope` entry covers — such a task is unpassable by construction:
    /// it must edit a file its own scope forbids, so the failure is caught
    /// at config time, before any agent is paid. Coverage is decided by
    /// the SAME matcher enforcement uses (`scheduler::scope_overlap`), so
    /// validation can never accept a config enforcement will later reject.
    #[serde(default)]
    pub touch: Vec<String>,
    pub accept: Option<String>,
    pub acceptance_prose: Option<String>,
    /// Free-text guidance from the task's author (a human's tasks.json or a
    /// campaign generator). Rendered into the prompt as `{{NOTES}}`; a template
    /// that lacks the placeholder gets the notes appended (execute.rs hardening).
    /// Campaign files have carried this field since wo-leptos-100 — until
    /// wo-finish serde dropped it silently and no worker ever saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub manual: bool,
    pub priority: Priority,
    pub repo: String,
    /// Whether the acceptance gate is replay-safe: re-running `accept` after
    /// an interruption is allowed. Defaults to `true`; declare `false` for a
    /// gate with side effects (mirrors pi-durable's `replay: "safe"` marks).
    #[serde(default = "default_true")]
    pub gate_replay: bool,
    /// Per-task turn cap for the builtin harness (`cli: "builtin"`) — the
    /// loop stops (and the attempt fails, archive-preserving) after this many
    /// LLM round-trips on THIS task. Overrides the worker's `max_turns`, then
    /// `AF_AGENT_MAX_TURNS`, then the harness default of 32. Ignored for CLI
    /// workers. Absent = no per-task override.
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Per-task token ceiling: the sum of `tokens` over this task's receipts
    /// is checked before each dispatch; when it reaches this cap the task is
    /// set to `failed` with a reason naming the spend and the cap, and no
    /// further agent is dispatched for it. 0 or absent = no per-task cap.
    /// The ceiling is a dispatch gate, not a mid-attempt kill: the provider
    /// reports usage after the round-trip, so a mid-attempt kill would need a
    /// streaming counter (a separate feature). Composes with the campaign
    /// ceiling (`AF_MAX_TOKENS`) and with `max_turns`/`max_attempts`.
    #[serde(default)]
    pub max_tokens: Option<u64>,
    /// Per-task agent timeout override (spec: config/a-task-may-override-
    /// the-agent-timeout): bounds THIS task's attempts at this many seconds,
    /// resolved as env `AF_AGENT_TIMEOUT_S` > task >
    /// `defaults.agent_timeout_s` > 3600 (see
    /// [`Settings::with_task_timeout`]). Absent = the campaign default
    /// applies, byte-identical to before. `0` is a load error naming the
    /// task (a zero-second timeout kills every attempt before the agent
    /// writes a token), and so is a value u64 cannot hold — checked on the
    /// raw JSON in `load`, because serde's own type error carries only a
    /// line/column, never the task id.
    #[serde(default)]
    pub agent_timeout_s: Option<u64>,
    /// Investigation-only task: the builtin harness rejects every `write` and
    /// `edit` tool call, and the attempt completes when the agent stops
    /// normally — no acceptance gate, no merge. Validation rejects combining
    /// `readonly` with an `accept` gate (contradictory). Default `false`.
    #[serde(default)]
    pub readonly: bool,
    /// Verify-only task: the acceptance gate is the SOLE deliverable. The
    /// agent runs and the gate must pass, but the branch is NEVER merged —
    /// it is archived instead, and the attempt records `outcome: verified`.
    /// A task that produces no committed change still passes if the gate
    /// exits 0. Validation rejects combining `verify` with `manual`,
    /// `readonly`, or a missing `accept` gate. Default `false`.
    #[serde(default)]
    pub verify: bool,
    /// Cost-first escalation chain (cascade routing): an ordered list of
    /// worker names tried CHEAPEST-FIRST across a task's attempts — attempt
    /// 1 runs `cascade[0]`, attempt 2 runs `cascade[1]`, and so on — so the
    /// cheapest capable worker gets the first shot and a harder/failing
    /// task escalates to the next worker on retry. The gate stays the sole
    /// arbiter: a cascade only changes WHO is dispatched, never whether
    /// work is accepted. When the attempt index is past the cascade, the
    /// named worker is disabled, or it is busy, the router falls back to
    /// UCB1 exactly as today. Validation SHALL reject a cascade entry that
    /// names no worker in `workers.json`, duplicate entries, and an empty
    /// array (treat as absent). Absent = no cascade (UCB1 as today).
    #[serde(default)]
    pub cascade: Option<Vec<String>>,
    /// Per-task context injected into the agent prompt: an optional free-form
    /// string, or an array of strings joined with newlines — rendered via the
    /// `{{CONTEXT}}` placeholder, with the `{{#CONTEXT}}…{{/CONTEXT}}`
    /// conditional section dropping when unset. Absent/`null`/empty string/
    /// empty array all normalize to no context (the operator's "mission" for
    /// this task beyond the acceptance prose). Purely declarative: no
    /// behaviour change when absent.
    #[serde(default, deserialize_with = "de_opt_task_context")]
    pub context: Option<TaskContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Worker {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    /// Env var holding this worker's API key; the agent child gets ONLY this
    /// key from the orchestrator environment (sandbox layer 1).
    pub api_key_env: Option<String>,
    pub enabled: bool,
    /// Agent CLI binary name; default `pi`. Passed `--provider/--model/-p @file`.
    pub cli: String,
    /// Optional full shell command template (`command`). `{prompt}` is
    /// replaced by the absolute prompt-file path; the string runs via the
    /// platform shell (`sh -c` / `cmd /C`) inside the worktree with the
    /// inherited environment (user-authored, same trust class as gates).
    /// Parity with the Go port's GOWORKER feature — this is how CLIs whose
    /// argument shape differs from `cli --provider/--model/-p @file`
    /// (e.g. `opencode run -m M "<prompt>"`) plug in. When absent, the
    /// legacy argv dispatch is used.
    #[serde(default)]
    pub command: Option<String>,
    /// Agent CLI output mode (`output`): `"text"` (the default — the
    /// legacy behaviour: raw stdout/stderr in the task log, no token
    /// capture, receipt `tokens: None`) or `"json"` (the CLI is spawned
    /// with `--mode json` and its JSON Lines transcript is parsed: the
    /// log gets a human-readable rendering and the attempt receipt
    /// carries the transcript's final `totalTokens`; see `transcript`).
    /// Any other value is rejected at load time.
    #[serde(default = "default_output")]
    pub output: String,
    /// Turn-cap continuation opt-out. Unset/true ⇒ the worker may receive
    /// one continuation attempt on an exhausted cap; false ⇒ plain retry
    /// as today (spec: lifecycle/turn-cap-continuation-attempt#continuation-opt-out).
    #[serde(default = "default_continuation")]
    pub continuation: bool,
    /// Extra arguments for the agent CLI (per worker). Appended to the
    /// argv AFTER `--model M` and BEFORE `-p @file` (see `spawn_argv`) — so
    /// a caller can reach CLI flags agentflow does not model (`--max-turns`,
    /// effort/reasoning settings, `--mode json`, cost/limit flags, …) and
    /// can override anything the earlier argv set, while the `-p @file`
    /// prompt handoff always stays last. Passed through VERBATIM — agentflow
    /// stays CLI-agnostic (ADR-1) and never interprets or whitelists the
    /// entries. Absent field ⇒ empty vector (existing `workers.json`
    /// files keep working unchanged).
    #[serde(default)]
    pub args: Vec<String>,
    /// Model size in BILLIONS of parameters — an operator-DECLARED proxy
    /// for expense, used when the provider reports no price. Absent =
    /// neutral (no opinion), so an existing workers.json keeps working
    /// unchanged. This is a declared assumption, NOT vendor data:
    /// agentflow never guesses a model's size from its name.
    #[serde(default)]
    pub params_b: Option<f64>,
    /// Real price in USD per MILLION tokens, when the operator knows it.
    /// A declared price beats the `params_b` proxy. Also a declared
    /// assumption, not vendor data; absent = neutral.
    #[serde(default)]
    pub price_per_mtok_usd: Option<f64>,
    /// Turn cap for the native harness (`cli: "builtin"`): the loop stops
    /// (and the attempt fails, archive-preserving) after this many LLM
    /// round-trips. Absent = `AF_AGENT_MAX_TURNS` if set (>0), else 32.
    /// Ignored for CLI workers (their flags live in `args`).
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Attempts to give EACH task this worker accepts. Agentflow's
    /// scheduling reads the retry budget once, globally, from the
    /// `defaults.max_attempts` block of workers.json — a value placed here
    /// (per worker) is a common footgun that serde would otherwise swallow
    /// silently, so it is parsed and rejected by `validate` with a pointer
    /// to `defaults`.
    #[serde(default)]
    pub max_attempts: Option<u32>,
    /// Per-worker concurrency cap (§2): how many tasks a single worker may
    /// run simultaneously. 0 (the default) reproduces the legacy one-at-a-time
    /// behaviour (a worker is either busy or free). A value > 1 allows a
    /// single worker to handle several tasks in parallel, which is useful
    /// when an operator wants to increase throughput on a cheap worker, but
    /// increases burst traffic to its endpoint. Leave at 0 for the safe
    /// default.
    #[serde(default)]
    pub max_in_flight: u32,
    /// spec: worker-context-memory-mcp — tri-state memory/MCP capability
    /// switch. Absent (`None`, the default) = legacy behaviour exactly: no
    /// argv change, no prompt capability section, no memory/MCP tools for
    /// builtin workers — an existing workers.json loads unchanged. `false`
    /// = capabilities explicitly off: `cli: "pi"` workers get `--no-mcp`
    /// appended (pi's documented kill switch); other CLIs are untouched
    /// (ADR-1: af never invents flags for unmodeled CLIs). `true` = the
    /// `{{#MEMORY}}` prompt section renders for this worker and builtin
    /// workers gain the native memory tools (`memory_search`/`memory_store`/
    /// `memory_stats` on the pi-memory JSON store) and the MCP stdio client
    /// (pi-compatible `mcp.json`, tools as `mcp__<server>__<tool>`).
    #[serde(default)]
    pub mcp: Option<bool>,
    // ── remote-worker host (spec: remote-worker-second-dev-host) ──────────────────
    /// An ssh target (an ssh-config name like `mac`, or `user@host`). Absent (the
    /// default) = the agent runs on the orchestrator, byte-identical to before.
    /// When set, the builtin agent loop runs ON that host; the acceptance gate and
    /// the merge stay on the orchestrator (a host may lack the gate toolchain — the
    /// gate judges the work in the orchestrator's worktree, after the branch is
    /// fetched back). This is how development is spread over several dev hosts.
    #[serde(default)]
    pub host: Option<String>,
    /// The task repo's checkout path ON the host (absolute). The host checkout must
    /// share `exchange_remote` with the orchestrator's checkout (a common git remote
    /// both can fetch/push). Absent = `host_repo` is required and the worker is
    /// rejected at validate.
    #[serde(default)]
    pub host_repo: Option<String>,
    /// The shared git remote the attempt branch is pushed to (host) and fetched
    /// from (orchestrator). Default `origin`. The branch name is the campaign's
    /// normal `<prefix>/<task>` so both sides agree on it.
    #[serde(default)]
    pub exchange_remote: Option<String>,
    /// The model gateway's base URL AS REACHABLE FROM THE HOST, when it differs
    /// from `api_base` on the orchestrator. Example: litellm bound to 0.0.0.0 on
    /// the orchestrator is `http://127.0.0.1:4000/v1` there but
    /// `http://10.42.0.7:4000/v1` from a LAN host. Absent = the host reuses
    /// `api_base` (correct when both sides share the same network view).
    #[serde(default)]
    pub host_api_base: Option<String>,
    /// The ssh command to reach `host` (default `ssh`). A leading prefix for
    /// non-default ports/keys — e.g. `ssh -p 2222 -i ~/.ssh/id_ed25519_ansible` —
    /// or an ssh-config alias (then `host` is just the alias). Whitespace-split
    /// into argv; `host` is always appended last.
    #[serde(default)]
    pub ssh_cmd: Option<String>,
    /// The agentflow binary path ON THE HOST that runs `af remote-work`. Must be
    /// a binary built FOR that host's OS/arch — never copy the orchestrator's
    /// (a Linux ELF does not run on macOS: `exec format error`). Absent = the
    /// host's PATH `af` (works when the host's PATH points at a current build).
    #[serde(default)]
    pub host_af: Option<String>,
}

impl Default for Worker {
    fn default() -> Self {
        Worker {
            name: String::new(),
            provider: String::new(),
            model: String::new(),
            api_base: None,
            api_key_env: None,
            enabled: true,
            cli: "pi".to_string(),
            command: None,
            output: default_output(),
            continuation: true,
            args: Vec::new(),
            params_b: None,
            price_per_mtok_usd: None,
            max_turns: None,
            max_attempts: None,
            max_in_flight: 0,
            mcp: None,
            host: None,
            host_repo: None,
            exchange_remote: None,
            host_api_base: None,
            ssh_cmd: None,
            host_af: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerDefaults {
    pub accept_timeout_s: u64,
    pub max_attempts: u32,
    /// Backoff BETWEEN attempts of the same task (`retry_delay_s`): after
    /// a failed attempt that will be retried, the task waits this many
    /// seconds before its next attempt starts (see run.rs's dispatch
    /// thread — the wait rides the retry path only, so first attempts,
    /// first-try merges and other workers' dispatches are never delayed).
    ///
    /// Default **0** = no delay, strictly OPT-IN: agentflow's cost is
    /// dominated by the agent run itself, so an unexplained 30s pause per
    /// retry is pure added wall-clock, and backoff only helps against
    /// provider rate limits — a campaign that wants it sets it explicitly.
    pub retry_delay_s: u64,
    pub agent_timeout_s: u64,
    /// Campaign-wide ASSUMED price in USD per million tokens, used as the
    /// LAST rung of the cost-basis ladder for a worker that declares nothing
    /// about its own expense (see [`crate::cost::effective_basis`]). Absent
    /// (the default) = no assumption, so an existing workers.json behaves
    /// exactly as before: a worker with no declared basis stays neutral.
    ///
    /// An assumption makes an undeclared worker COMPARABLE with a declared
    /// one (same variant, so [`crate::cost::compare`] orders them) instead of
    /// leaving it out of the ordering entirely. It is still an assumption and
    /// the report marks it as one. It never outranks a worker's own
    /// declaration, and a price is never converted into a parameter count.
    ///
    /// Must be finite and strictly positive when present: a NaN or a zero
    /// would silently defeat every comparison it fills in for, so it is a
    /// load-time error, not a warning.
    #[serde(default)]
    pub assume_price_per_mtok_usd: Option<f64>,
    /// Require EVERY enabled worker to have an effective cost basis (its own
    /// declaration or the assumed price above). Absent (the default) = the
    /// historical behaviour: a worker with no basis loads and only WARNS that
    /// its estimates are neutral. Set to `true` to turn that into a hard
    /// error — for a campaign whose ledger is the point, a neutral row is a
    /// config bug worth refusing at load time.
    #[serde(default)]
    pub require_cost_basis: bool,
}

impl Default for WorkerDefaults {
    fn default() -> Self {
        WorkerDefaults {
            accept_timeout_s: 600,
            max_attempts: 3,
            // Opt-in backoff (see the field doc above): 0 keeps the legacy
            // no-delay behaviour for every existing workers.json that omits
            // the field; one that SETS it keeps meaning what it says.
            retry_delay_s: 0,
            agent_timeout_s: 3600,
            assume_price_per_mtok_usd: None,
            require_cost_basis: false,
        }
    }
}

/// Zero-value guards on the `defaults` block (r1 config audit, finding 1):
/// each of these three knobs, at `0`, silently guarantees a campaign that
/// can never produce a single successful attempt — the same class as the
/// per-task `agent_timeout_s`/`max_turns` zero guards in `validate`, which
/// the defaults block did not have:
/// - `max_attempts: 0` — every task's ceiling is `0 + hint_budget +
///   credits`, so with no credits the scheduler marks the whole campaign
///   exhausted before the FIRST dispatch: zero agents ever run.
/// - `agent_timeout_s: 0` — every attempt's subprocess is killed on the
///   first poll (`elapsed() > 0`): agents die before producing a token.
/// - `accept_timeout_s: 0` — every gate subprocess is killed the same way,
///   so even a perfect commit fails its gate.
///
/// All three are hard errors naming the field, exactly like the sibling
/// guards; a campaign that wants "no workers" disables them, not zeros.
pub(crate) fn validate_defaults(defaults: &WorkerDefaults) -> Result<(), String> {
    if defaults.max_attempts == 0 {
        return Err(
            "workers.json `defaults.max_attempts` must be >= 1 — with 0 every task is exhausted before its first dispatch and the campaign runs zero agents".into(),
        );
    }
    if defaults.agent_timeout_s == 0 {
        return Err(
            "workers.json `defaults.agent_timeout_s` must be >= 1 (seconds) — 0 kills every attempt before the agent produces a token (the per-task override rejects the same zero)".into(),
        );
    }
    if defaults.accept_timeout_s == 0 {
        return Err(
            "workers.json `defaults.accept_timeout_s` must be >= 1 (seconds) — 0 times out the gate subprocess before it runs, so every attempt fails its gate".into(),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Loaded config
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct Config {
    pub tasks: Vec<Task>,
    pub workers: Vec<Worker>,
    pub defaults: WorkerDefaults,
    pub by_id: HashMap<String, Task>,
    /// The campaign goal block (spec: config/campaign-goal-block), declared
    /// at the top level of `tasks.json`. `None` = no goal: the campaign
    /// loads, validates and runs exactly as before (a hard contract, pinned
    /// by the unchanged legacy suite). `Some` adds the done gate + exit-code
    /// contract and, with a `director`, the advisory control loop.
    pub goal: Option<Goal>,
    /// The decision layer (spec: config/decision-layer-block, ADR-18): a
    /// decide worker that answers bounded questions with probabilities.
    /// `None` = feature off — no triage, no pre-screen, nothing journaled.
    pub decisions: Option<Decisions>,
    /// Named repositories (multi-repo mode, optional). Missing/empty map =
    /// single-repo mode: every task targets `AF_REPO_DIR`.
    pub repos: BTreeMap<String, PathBuf>,
    /// The base branch PINNED for a named repository (`repos.json` object
    /// form `{"path": …, "branch": …}`, spec:
    /// config/optional-repos-json-defines-named-repositories): every task
    /// on that repository is cut from the branch and merged back into it,
    /// never into whatever branch the checkout has checked out. Empty =
    /// nothing pinned (the string form and single-repo mode pin nothing).
    pub repo_branches: BTreeMap<String, String>,
    /// ADR-16: the declared module map, resolved against the tasks file's
    /// parent directory. `None` means "feature off" — the field is absent
    /// (silent) or declared-but-unreadable (a warning is pushed, never a
    /// hard error).
    pub module_map: Option<PathBuf>,
    /// Non-fatal compatibility notes (dangling deps, gate-less tasks) —
    /// taskfleet's corpus relies on these, so they warn instead of fail.
    pub warnings: Vec<String>,
}

/// The raw shape of `tasks.json` as read from disk. Public so the director's
/// `tasks.json` rewriter can re-parse its own output and refuse an
/// unloadable write (`director::actions::TasksDoc`); construct it through
/// `load`/serde, never literally.
#[derive(Debug, Clone, Default, Deserialize)]
// Same reason as `Task`: a top-level `defaults` block in tasks.json looked like
// the retry/timeout knobs and was never read.
#[serde(deny_unknown_fields)]
pub struct TasksFile {
    #[serde(default)]
    _meta: Option<serde_json::Value>,
    /// Campaign goal block (spec: config/campaign-goal-block). Absent =
    /// feature off; present = validated by `validate_goal` below.
    #[serde(default)]
    pub goal: Option<Goal>,
    /// Decision layer (spec: config/decision-layer-block). Absent = feature
    /// off; present = validated by `validate_decisions` below.
    #[serde(default)]
    pub decisions: Option<Decisions>,
    /// ADR-16 (code-graph-assisted task scoping): optional path to a static
    /// JSON module map declared by the campaign at the TOP LEVEL of
    /// tasks.json (sibling of `_meta`/`tasks`). Consumed by `af validate`;
    /// a stale map is a warning, never a hard error.
    #[serde(default)]
    module_map: Option<String>,
    #[serde(default)]
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WorkersFile {
    #[serde(default)]
    defaults: WorkerDefaults,
    #[serde(default)]
    workers: Vec<Worker>,
}

/// Per-task `agent_timeout_s` type check (spec: config/a-task-may-override-
/// the-agent-timeout): a value u64 cannot hold is a LOAD ERROR NAMING THE
/// TASK. Left to serde alone, a mistyped value (`"soon"`, `-5`, `5400.5`)
/// fails with a position-only error (`invalid type: string "soon" ... at
/// line 7 column 30`) that leaves the operator hunting for the offending
/// task in a generated file; this pre-pass reads the raw tasks array and
/// names it, exactly like `validate` names the explicit zero. A file that
/// is not valid JSON at all (or carries no tasks array) is left to the real
/// parser, whose syntax error is the canonical one.
fn validate_task_timeouts_raw(tasks_json: &str, tasks_path: &Path) -> Result<(), String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(tasks_json) else {
        return Ok(());
    };
    let Some(tasks) = v.get("tasks").and_then(|t| t.as_array()) else {
        return Ok(());
    };
    for t in tasks {
        let Some(obj) = t.as_object() else { continue };
        let Some(raw) = obj.get("agent_timeout_s") else {
            continue;
        };
        // `null` deserializes to `None` (no override) — the same shape as an
        // absent field, not an error.
        if raw.is_null() || raw.as_u64().is_some() {
            continue;
        }
        let id = obj.get("id").and_then(|i| i.as_str()).unwrap_or("(no id)");
        return Err(format!(
            "{}: task {:?}: agent_timeout_s must be a positive whole number of seconds, got {}",
            tasks_path.display(),
            id,
            raw
        ));
    }
    Ok(())
}

pub fn load(tasks_path: &Path, workers_path: &Path) -> Result<Config, String> {
    // The typed twin below (task dg-improve-errors) builds the SAME
    // messages inside `Error` variants; `to_string()` round-trips them
    // verbatim, so this public boundary keeps its historical `String`
    // error type and wording byte-identical for every existing caller.
    load_typed(tasks_path, workers_path).map_err(|e| e.to_string())
}

/// Typed-error twin of [`load`] (task dg-improve-errors, Phase B slice 2):
/// the failure classes are `execute::error::Error` variants instead of an
/// opaque `String`, so programmatic callers can match on the class while
/// the rendered message stays exactly what [`load`] has always returned.
pub fn load_typed(tasks_path: &Path, workers_path: &Path) -> error::Result<Config> {
    let tasks_json = std::fs::read_to_string(tasks_path)
        .map_err(|e| error::Error::Config(format!("read {}: {e}", tasks_path.display())))?;
    // Per-task `agent_timeout_s` type check BEFORE the real parse: serde's
    // error for a mistyped value carries a line/column but never the task
    // id, and the spec wants the task named. See `validate_task_timeouts_raw`.
    validate_task_timeouts_raw(&tasks_json, tasks_path).map_err(error::Error::Config)?;
    let mut tf: TasksFile = serde_json::from_str(&tasks_json).map_err(|e| {
        error::Error::Config(format!(
            "parse {}: {}{}",
            tasks_path.display(),
            e,
            dead_knob_hint(&e.to_string())
        ))
    })?;

    let workers_json = std::fs::read_to_string(workers_path)
        .map_err(|e| error::Error::Config(format!("read {}: {e}", workers_path.display())))?;
    let wf: WorkersFile = serde_json::from_str(&workers_json)
        .map_err(|e| error::Error::Config(format!("parse {}: {e}", workers_path.display())))?;
    validate_defaults(&wf.defaults).map_err(error::Error::Validation)?;

    let mut warnings = validate(&tf.tasks, &wf.workers).map_err(error::Error::Validation)?;
    validate_cost_basis(&wf.defaults, &wf.workers, &mut warnings)
        .map_err(error::Error::Validation)?;

    // Cascade cost policy (zai-quota lesson, 2026-12-27): the cascade is
    // CHEAPEST-FIRST no matter what order the author wrote — expensive
    // workers (glm-5.4-class) run only after the cheaper ones have failed.
    // Authors declare MEMBERSHIP; af owns the ORDER. Reorders surface as
    // warnings so scaffolds that copy an expensive-first list learn about it.
    warnings.extend(normalize_cascade_costs(&mut tf.tasks, &wf.workers));

    // Campaign goal block (spec: config/campaign-goal-block): hard errors,
    // so `af validate` exits 2 naming the broken field BEFORE any agent is
    // paid. An absent block is a no-op.
    if let Some(goal) = &tf.goal {
        validate_goal(goal, &wf.workers).map_err(error::Error::Validation)?;
    }

    // Decision layer (spec: config/decision-layer-block): hard errors so
    // `af validate` exits 2 naming the broken field before any agent is
    // paid. An absent block is a no-op.
    if let Some(decisions) = &tf.decisions {
        validate_decisions(decisions, &wf.workers).map_err(error::Error::Validation)?;
    }

    // ADR-16: the module map is declared at the top level of tasks.json.
    // Relative paths resolve against the tasks file's parent directory so a
    // campaign config stays relocatable with its map alongside it. A
    // declared-but-unreadable/invalid map degrades to None plus a warning —
    // scope-contention checks are a convenience, never a hard error. An
    // absent declaration is silent (feature off).
    let module_map = match tf.module_map.as_deref() {
        None => None,
        Some(declared) => {
            let path = resolve_module_map_path(tasks_path, Path::new(declared));
            let parsed = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    serde_json::from_str::<serde_json::Value>(&s)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                });
            match parsed {
                Ok(()) => Some(path),
                Err(_) => {
                    warnings.push(format!(
                        "module_map {}: unreadable/invalid — scope-contention checks disabled",
                        path.display()
                    ));
                    None
                }
            }
        }
    };

    let by_id: HashMap<String, Task> = tf.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect();

    // Dangling deps are non-fatal (compat: configs reference tasks merged in
    // from sibling files). Report them; deadlock detection will surface any
    // dep that truly never resolves.
    for t in &tf.tasks {
        for d in &t.deps {
            if !by_id.contains_key(d) {
                warnings.push(format!(
                    "task '{}': dep '{}' not in this file (assumed merged elsewhere)",
                    t.id, d
                ));
            }
        }
    }

    Ok(Config {
        repos: BTreeMap::new(),
        repo_branches: BTreeMap::new(),
        module_map,
        tasks: tf.tasks,
        workers: wf.workers,
        defaults: wf.defaults,
        by_id,
        warnings,
        goal: tf.goal,
        decisions: tf.decisions,
    })
}

// ---------------------------------------------------------------------------
// Campaign goal block (spec: config/campaign-goal-block)
// ---------------------------------------------------------------------------

/// The campaign goal: a `statement` of intent, a `done` shell gate that must
/// exit 0 for the campaign to count as achieved, an optional human
/// `done_prose` checklist, and an optional advisory `director`.
#[derive(Debug, Clone, Deserialize)]
pub struct Goal {
    #[serde(default)]
    pub statement: String,
    #[serde(default)]
    pub done: String,
    #[serde(default)]
    pub done_prose: Option<String>,
    #[serde(default)]
    pub director: Option<DirectorConfig>,
}

/// The advisory director's worker and hard limits. Limits are `Option` so
/// validation can tell "absent" (documented default) from "present but
/// unusable" (rejected, naming the field) — a plain `u32` field would turn
/// `-1` into an anonymous serde type error instead.
#[derive(Debug, Clone, Deserialize)]
pub struct DirectorConfig {
    /// The worker (an ENABLED entry in `workers.json`) the director is
    /// consulted through. Never dispatched task work.
    pub worker: String,
    #[serde(default, deserialize_with = "de_max_rounds")]
    pub max_rounds: Option<u32>,
    #[serde(default, deserialize_with = "de_max_new_tasks")]
    pub max_new_tasks: Option<u32>,
    #[serde(default, deserialize_with = "de_max_cost_usd")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, deserialize_with = "de_check_every_rounds")]
    pub check_every_rounds: Option<u32>,
    /// The accept gate every task the director adds gets — the author's
    /// contract for new work: the director plans WHAT (title, scope, deps),
    /// this defines what counts as done. Placeholders `{{ID}}` and `{{SCOPE}}`
    /// (the task's scope entries, space-joined). Absent: the director's own
    /// `accept` is used, as before.
    #[serde(default)]
    pub new_task_accept: Option<String>,
}

impl DirectorConfig {
    pub const DEFAULT_MAX_ROUNDS: u32 = 8;
    pub const DEFAULT_MAX_NEW_TASKS: u32 = 20;

    /// Consultation budget for the whole run (declared, else 8).
    pub fn rounds(&self) -> u32 {
        self.max_rounds.unwrap_or(Self::DEFAULT_MAX_ROUNDS)
    }

    /// How many tasks the director may add over the whole run (declared,
    /// else 20).
    pub fn new_tasks(&self) -> u32 {
        self.max_new_tasks.unwrap_or(Self::DEFAULT_MAX_NEW_TASKS)
    }

    /// Consult every N dispatch rounds; 0 (the default) = never.
    pub fn check_every(&self) -> u32 {
        self.check_every_rounds.unwrap_or(0)
    }

    /// Cost ceiling in USD for director consultations; `None` = uncapped.
    pub fn cost_cap(&self) -> Option<f64> {
        self.max_cost_usd
    }
}

/// Hard validation of the goal block. Every error names the broken field so
/// `af validate`'s exit-2 message points at the line to fix.
pub fn validate_goal(goal: &Goal, workers: &[Worker]) -> Result<(), String> {
    if goal.statement.trim().is_empty() {
        return Err("goal.statement must be a non-empty text".to_string());
    }
    if goal.done.trim().is_empty() {
        return Err(
            "goal.done must be a non-empty shell command that exits 0 once the goal is reached"
                .to_string(),
        );
    }
    if let Some(d) = &goal.director {
        if !workers.iter().any(|w| w.name == d.worker && w.enabled) {
            return Err(format!(
                "goal.director.worker '{}' names no enabled worker",
                d.worker
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Decision layer block (spec: config/decision-layer-block, ADR-18)
// ---------------------------------------------------------------------------

/// The decision layer: which worker answers decisions, and the two band
/// edges that turn a top probability into act / escalate / defer. Defaults
/// are the documented ones; every field is optional except `worker`.
#[derive(Debug, Clone, Deserialize)]
pub struct Decisions {
    /// The decide worker (an ENABLED entry of `workers.json` that defines a
    /// `command`). Never dispatched task work.
    pub worker: String,
    #[serde(default = "default_apply_at")]
    pub apply_at: f64,
    #[serde(default = "default_escalate_at")]
    pub escalate_at: f64,
    #[serde(default = "default_timeout_s")]
    pub timeout_s: u64,
}

fn default_apply_at() -> f64 {
    0.9
}
fn default_escalate_at() -> f64 {
    0.45
}
fn default_timeout_s() -> u64 {
    10
}

/// Hard validation of the decisions block. Every error names the broken
/// field so `af validate`'s exit-2 message points at the line to fix.
pub fn validate_decisions(decisions: &Decisions, workers: &[Worker]) -> Result<(), String> {
    let Some(w) = workers
        .iter()
        .find(|w| w.name == decisions.worker && w.enabled)
    else {
        return Err(format!(
            "decisions.worker '{}' names no enabled worker",
            decisions.worker
        ));
    };
    if w.command.is_none() {
        return Err(format!(
            "decisions.worker '{}' must define a `command` (the decide worker is a subprocess that answers one question per invocation)",
            decisions.worker
        ));
    }
    if !(decisions.apply_at.is_finite() && decisions.apply_at > 0.0 && decisions.apply_at < 1.0) {
        return Err(format!(
            "decisions.apply_at must be between 0 and 1 (got {})",
            decisions.apply_at
        ));
    }
    if !(decisions.escalate_at.is_finite() && decisions.escalate_at > 0.0) {
        return Err(format!(
            "decisions.escalate_at must be greater than 0 (got {})",
            decisions.escalate_at
        ));
    }
    if decisions.escalate_at >= decisions.apply_at {
        return Err(format!(
            "decisions.escalate_at ({}) must be below decisions.apply_at ({})",
            decisions.escalate_at, decisions.apply_at
        ));
    }
    if decisions.timeout_s < 1 {
        return Err(format!(
            "decisions.timeout_s must be at least 1 second (got {})",
            decisions.timeout_s
        ));
    }
    Ok(())
}

/// One optional integer limit: absent/`null` → `None`; present → a whole
/// number `>= min`, else an error naming `field`. Deserialization is where
/// the raw value is still visible, so `-1` is reported as
/// `goal.director.max_rounds` instead of serde's anonymous type error.
fn de_limit<'de, D>(d: D, field: &str, min: u64) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    match raw {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => match n.as_u64() {
            Some(u) if u >= min && u <= u32::MAX as u64 => Ok(Some(u as u32)),
            _ => Err(serde::de::Error::custom(format!(
                "{field} must be a positive whole number (got {n})"
            ))),
        },
        Some(other) => Err(serde::de::Error::custom(format!(
            "{field} must be a positive whole number (got {other})"
        ))),
    }
}

fn de_max_rounds<'de, D>(d: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_limit(d, "goal.director.max_rounds", 1)
}

fn de_max_new_tasks<'de, D>(d: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_limit(d, "goal.director.max_new_tasks", 1)
}

fn de_check_every_rounds<'de, D>(d: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // 0 is the documented "never" default, so only negatives are rejected.
    de_limit(d, "goal.director.check_every_rounds", 0)
}

fn de_max_cost_usd<'de, D>(d: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    match raw {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n))
            if n.as_f64().is_some_and(|v| v.is_finite() && v > 0.0) =>
        {
            Ok(n.as_f64())
        }
        Some(other) => Err(serde::de::Error::custom(format!(
            "goal.director.max_cost_usd must be a positive number (got {other})"
        ))),
    }
}

/// ADR-16: a `module_map` declared relative in tasks.json resolves against
/// the tasks file's parent directory (a bare filename, e.g. from a CLI cwd
/// of the config dir, resolves against `.` — no parent). Absolute
/// declarations pass through untouched.
fn resolve_module_map_path(tasks_path: &Path, declared: &Path) -> PathBuf {
    if declared.is_absolute() {
        return declared.to_path_buf();
    }
    match tasks_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(base) => base.join(declared),
        None => declared.to_path_buf(),
    }
}

/// A declared cost-basis number is usable only when finite and strictly
/// positive (the same predicate `crate::cost::is_usable` expresses): a NaN
/// or non-positive weight would silently defeat cost comparison, which is
/// why an unusable declaration is a load error rather than a warning.
fn cost_basis_is_usable(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

/// Model ids with a hard, multi-campaign failure record on agentflow fleets
/// — see `docs/workers.md` for the evidence ledger and the maintainer rule
/// (a model earns a slot only after two independent campaigns confirm the
/// failure, or an explicit operator directive; keep this list in sync with
/// that file). `af validate` warns (never errors) when an ENABLED worker
/// uses one, so a stale familiar config surfaces at load time instead of
/// burning its retry budget. Matching is a case-insensitive substring over
/// the declared model string, so prefixed route forms (`tud/kimi-k2.6`) and
/// bare ids both hit.
///
/// - `kimi` (`tud/kimi-*`, `kimi-k2.6`): operator-excluded for the wo-loop
///   fleet 2026-11-24 after drift + mid-task crashes in the OO 2.2/2.3
///   campaigns (2026-10-10).
///
/// Deliberately NOT listed: `glm-5.2-awq`'s failure record is a
/// concurrency/transport problem (self-saturation of its vLLM backend under
/// parallel load: 74 s per 12 tokens, 2026-11-25), not model quality — the
/// fix is a serialized instance (`max_in_flight: 1`), so it is a
/// CONDITIONAL worker in docs/workers.md, not an exclusion.
const KNOWN_PROBLEM_MODELS: &[&str] = &["kimi"];

/// Returns warnings (non-fatal) or a hard error.
/// serde names an unknown key; this names the knob that is real, for the two keys
/// that have been mistaken for it in practice.
fn dead_knob_hint(err: &str) -> &'static str {
    if err.contains("unknown field `defaults`") || err.contains("unknown field `max_attempts`") {
        " — the retry budget is workers.json `defaults.max_attempts` (per task: run-state hint_budget); \
         tasks.json has no defaults block and tasks have no max_attempts"
    } else {
        ""
    }
}

/// A task id is also a git branch name (`tf/<id>-…`), a worktree directory and
/// a receipt/log file name, so the charset is the one all three accept. `..` and
/// a leading `-` (option-looking) are excluded even though git tolerates most of it.
pub(crate) fn valid_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != ".."
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Cost-basis checks that need the campaign `defaults` block (which
/// [`validate`] does not receive): the assumed price must be usable, and
/// `require_cost_basis` turns a basis-less ENABLED worker into a hard error.
///
/// Kept apart from `validate`'s per-worker warning because both rules are
/// about the ASSUMPTION: an unusable assumed price would silently defeat every
/// comparison it fills in for, and `require_cost_basis: true` is the operator
/// saying a neutral row is a config bug rather than a note. `warnings` is
/// taken (not returned) so the caller's existing warning vector keeps its
/// order: the neutral-basis warning `validate` already pushed for a worker it
/// saw as basis-less stays exactly where it was.
pub(crate) fn validate_cost_basis(
    defaults: &WorkerDefaults,
    workers: &[Worker],
    _warnings: &mut Vec<String>,
) -> Result<(), String> {
    if let Some(price) = defaults.assume_price_per_mtok_usd {
        if !crate::cost::is_usable(price) {
            return Err(
                "workers.json `defaults.assume_price_per_mtok_usd` must be a finite positive number"
                    .into(),
            );
        }
    }
    let assumed = defaults
        .assume_price_per_mtok_usd
        .filter(|p| crate::cost::is_usable(*p));
    for w in workers.iter().filter(|w| w.enabled) {
        let effective = crate::cost::effective_basis(w.params_b, w.price_per_mtok_usd, assumed);
        if effective.is_some() || !defaults.require_cost_basis {
            continue;
        }
        return Err(format!(
            "worker \"{}\": no cost basis (params_b, price_per_mtok_usd, or a usable defaults.assume_price_per_mtok_usd) and defaults.require_cost_basis is true",
            w.name
        ));
    }
    Ok(())
}

/// True when `accept`'s FINAL command is a quiet grep — `grep -q`, `grep -c`,
/// their long forms, or a short-option cluster carrying q/c (`grep -qE`,
/// `-rnq`): the shape that prints nothing (or only a count) when it rejects
/// work, so the gate fails silently and the attempt dies as an
/// undiagnosable `(gate produced no output; exit N)`. Command separators are
/// cut first, so a gate that SPEAKS on failure (a trailing `|| echo why`
/// after the grep) is not flagged. Best-effort lexical scan, deliberately NOT
/// a shell parser: a quoted `|` or `;` inside a pattern can hide the true
/// last command, and a missed warning is the only cost — this feeds an
/// advisory warning, and the gate's verdict semantics are untouched.
fn quiet_grep_tail(accept: &str) -> bool {
    let last_cmd = accept
        .rsplit_once(';')
        .map(|(_, tail)| tail)
        .unwrap_or(accept);
    let last_cmd = last_cmd
        .rsplit_once("||")
        .map(|(_, tail)| tail)
        .unwrap_or(last_cmd);
    let last_cmd = last_cmd
        .rsplit_once("&&")
        .map(|(_, tail)| tail)
        .unwrap_or(last_cmd);
    let stage = last_cmd.rsplit('|').next().unwrap_or_default().trim();
    let mut tokens = stage.split_whitespace();
    if tokens.next() != Some("grep") {
        return false;
    }
    tokens.any(|t| {
        matches!(t, "--quiet" | "--silent" | "--count")
            || (t.len() > 1
                && t.starts_with('-')
                && !t.starts_with("--")
                && (t.contains('q') || t.contains('c')))
    })
}

/// Cost-order every declared cascade (zai-quota policy, 2026-12-27):
/// attempt 1 runs the CHEAPEST named worker and escalation climbs the price
/// ladder, so an expensive worker (glm-5.4-class) only ever runs after the
/// cheaper ones have failed their attempts. Authors declare membership; af
/// owns the order. A worker with no declared price ranks AFTER every priced
/// one (unknown price is not provably cheap) and keeps author order among
/// itself; the sort is stable, so price ties keep author order too. Returns
/// one warning per reordered cascade.
pub(crate) fn normalize_cascade_costs(tasks: &mut [Task], workers: &[Worker]) -> Vec<String> {
    let price = |name: &str| -> f64 {
        workers
            .iter()
            .find(|w| w.name == name)
            .and_then(|w| w.price_per_mtok_usd)
            .unwrap_or(f64::INFINITY)
    };
    let mut notes = Vec::new();
    for t in tasks.iter_mut() {
        let Some(c) = &t.cascade else { continue };
        let mut sorted = c.clone();
        sorted.sort_by(|a, b| price(a).total_cmp(&price(b)));
        if sorted != *c {
            notes.push(format!(
                "task '{}': cascade reordered cheapest-first: {} (expensive workers run only after cheaper ones fail)",
                t.id,
                sorted.join(" -> ")
            ));
            t.cascade = Some(sorted);
        }
    }
    notes
}

pub(crate) fn validate(tasks: &[Task], workers: &[Worker]) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    // unique ids
    let mut seen: HashSet<&str> = HashSet::new();
    for t in tasks {
        if t.id.is_empty() {
            return Err("task with empty id".into());
        }
        if !valid_task_id(&t.id) {
            return Err(format!(
                "task id {:?}: must match [A-Za-z0-9][A-Za-z0-9._-]* (max 64) — it becomes a branch name, worktree dir and receipt file",
                t.id
            ));
        }
        if !seen.insert(t.id.as_str()) {
            return Err(format!("duplicate task id: {}", t.id));
        }
    }

    // Native harness (`cli: "builtin"`) config-time checks: unusable combos
    // must fail here, before any agent is paid.
    for w in workers {
        if w.cli != "builtin" {
            continue;
        }
        if w.command.is_some() {
            return Err(format!(
                "worker \"{}\": command is not supported with cli \"builtin\"",
                w.name
            ));
        }
        if w.api_base.as_deref().is_none_or(|b| b.trim().is_empty()) {
            return Err(format!(
                "worker \"{}\": cli \"builtin\" requires api_base",
                w.name
            ));
        }
        if w.max_turns == Some(0) {
            return Err(format!("worker \"{}\": max_turns must be >= 1", w.name));
        }
        // A remote-worker host must name its checkout: the orchestrator cannot
        // guess where the repo lives on another machine. host_repo is the only
        // required pairing; the rest (exchange_remote, host_api_base, ssh_cmd)
        // have documented defaults.
        if w.host.is_some() && w.host_repo.as_deref().is_none_or(|v| v.trim().is_empty()) {
            return Err(format!(
                "worker \"{}\": a `host` worker requires `host_repo` (the task repo's path on that host)",
                w.name
            ));
        }
    }

    for t in tasks {
        if t.max_turns == Some(0) {
            return Err(format!("task '{}': max_turns must be >= 1", t.id));
        }
        // Per-task agent timeout (spec: config/a-task-may-override-the-agent-
        // timeout): 0 would kill every attempt before the agent produces a
        // token, so it is a load error naming the task — same shape as the
        // max_turns guard above. A value u64 cannot hold never reaches this
        // loop (serde rejects it); `load` pre-checks the raw JSON so THAT
        // error names the task too.
        if t.agent_timeout_s == Some(0) {
            return Err(format!(
                "task '{}': agent_timeout_s must be >= 1 (seconds)",
                t.id
            ));
        }
        // Per-task token ceiling: 0 is a no-op (absent), any positive value
        // is a cap. A negative value is nonsense (u64 cannot be negative, but
        // a JSON like -1 would fail to deserialize — so this guard is for the
        // explicit zero-means-unlimited convention, not a negative check).
        // No validation error: 0 and absent are both "no cap".
        // Verify checks run before the readonly+accept check so that a
        // verify+readonly task reports "verify task cannot be readonly"
        // (rather than the readonly+accept message). A verify task always
        // has an accept gate (enforced above), so this ordering is safe.
        if t.verify && t.accept.is_none() {
            return Err(format!(
                "task '{}': verify task must declare an accept gate",
                t.id
            ));
        }
        if t.verify && t.manual {
            return Err(format!("task '{}': verify task cannot be manual", t.id));
        }
        if t.verify && t.readonly {
            return Err(format!("task '{}': verify task cannot be readonly", t.id));
        }
        if t.readonly && t.accept.is_some() {
            return Err(format!(
                "task '{}': readonly task cannot declare an accept gate",
                t.id
            ));
        }
        // No gate and not manual: legacy corpus runs these gate-less; warn.
        if t.accept.is_none() && !t.manual && !t.readonly && !t.verify {
            warnings.push(format!(
                "task '{}': no acceptance gate and not manual — gate will be skipped",
                t.id
            ));
        }
        // Cascade (escalation) routing: every entry must name a real worker,
        // entries must be unique, and an empty array is a no-op (treat as
        // absent). A cascade that names a missing worker would silently
        // dispatch the wrong (UCB1) worker on escalation — the operator
        // declared an intent the config cannot honor, so it is a hard error.
        if let Some(c) = &t.cascade {
            if c.is_empty() {
                return Err(format!(
                    "task '{}': cascade is an empty array — omit it instead",
                    t.id
                ));
            }
            let mut seen_w: HashSet<&str> = HashSet::new();
            for name in c {
                if name.is_empty() {
                    return Err(format!(
                        "task '{}': cascade contains an empty worker name",
                        t.id
                    ));
                }
                if !seen_w.insert(name.as_str()) {
                    return Err(format!(
                        "task '{}': cascade lists worker '{}' more than once (escalation would repeat it)",
                        t.id, name
                    ));
                }
                if !workers.iter().any(|w| w.name == *name) {
                    return Err(format!(
                        "task '{}': cascade names worker '{}' which is not in workers.json",
                        t.id, name
                    ));
                }
            }
            if let Some(first) = c.first() {
                let enabled = workers.iter().any(|w| w.name == *first && w.enabled);
                if !enabled {
                    warnings.push(format!(
                        "task '{}': cascade starts with '{}' but that worker is disabled — every attempt will fall back to UCB1",
                        t.id, first
                    ));
                }
            }
        }
    }

    // A per-worker `max_attempts` is silently ignored (the retry budget is
    // the single `defaults.max_attempts` number), so a worker config that
    // sets it is a config bug wearing the correct-looking shape. Surface it
    // as a warning with the fix, instead of quietly running at the default.
    for w in workers {
        if let Some(ma) = w.max_attempts {
            warnings.push(format!(
                "worker '{}': max_attempts {} lives on the worker, but the retry budget is read from the top-level 'defaults' block — af ignored it (running at defaults.max_attempts). Move it: {{ \"defaults\": {{ \"max_attempts\": {} }} }}",
                w.name, ma, ma
            ));
        }
    }
    // A worker `command` template that does not contain `{prompt}` can never
    // receive the prompt file path, so the agent runs without its task
    // (Go-port legacy configs hit this). Warn instead of silently running a
    // prompt-less agent.
    for w in workers {
        if w.cli == "builtin" {
            continue;
        }
        if let Some(tpl) = &w.command {
            if !tpl.contains("{prompt}") {
                warnings.push(format!(
                    "worker '{}': command template does not contain '{{prompt}}' — the prompt file path will never be substituted; agent will run without its task. Use the af CLI contract: `--provider/--model/-p @file` (see scripts/af-opencode.sh) or include '{{prompt}}' in the template.",
                    w.name
                ));
            }
        }
    }
    // Gate/scope mismatch (World-Office lesson, 2026-10-14): a task scoped to
    // a few crates whose accept runs a whole-workspace gate (the one
    // unambiguous cargo marker is `--workspace`) fails forever on
    // out-of-scope diagnostics, no matter how good the agent is. Non-fatal:
    // some setups legitimately pair a workspace gate with a narrow write
    // scope (the workspace is already warning-clean), so this stays advice.
    for t in tasks {
        if !t.scope.is_empty()
            && !t.scope.iter().any(|s| s.starts_with("**"))
            && t.accept
                .as_deref()
                .is_some_and(|a| a.contains("--workspace"))
        {
            warnings.push(format!(
                "task '{}': accept runs a --workspace gate while scope is narrow ({}) — out-of-scope diagnostics can fail the gate forever; gate the touched crates instead or widen scope to **",
                t.id,
                t.scope.join(", ")
            ));
        }
    }
    // Launcher-template tokens in a plain bash accept (r1 SI-DOCS): braces
    // are template tokens to everything that touches a campaign between the
    // author's editor and the shell, so a hand-written accept carrying
    // `{ ... }` gets substituted/mangled into a syntax error BEFORE the gate
    // can say anything — the gate then fails with NO output, and the reason
    // used to show only `(gate produced no output; exit N)` with the actual
    // (broken) command invisible. r1 lost four attempts exactly this way.
    // Warn at load; the config still loads.
    for t in tasks {
        if let Some(a) = t.accept.as_deref() {
            if a.contains('{') || a.contains('}') {
                warnings.push(format!(
                    "task '{}': accept contains a brace ('{{' or '}}') — launcher template tokens are substituted before the shell runs the command, so a plain bash accept mangles into a syntax error and the gate fails with no output (r1 SI-DOCS lost 4 attempts to an invisible brace typo). Move brace-bearing logic into a script the accept calls.",
                    t.id
                ));
            }
        }
    }
    // A gate whose final pipeline stage is a quiet grep (`grep -q`,
    // `grep -c`) prints nothing (or only a count) when it rejects work: the
    // attempt then dies as an undiagnosable `(gate produced no output;
    // exit N)` with whatever the piped-into command actually complained
    // about swallowed by the pipe. Advice only — the verdict stays exactly
    // what the gate said (`classify_failure` is untouched).
    for t in tasks {
        if t.accept.as_deref().is_some_and(quiet_grep_tail) {
            warnings.push(format!(
                "task '{}': accept ends in a quiet grep (-q/-c) — the gate prints nothing when it rejects work, so a failure arrives as '(gate produced no output; exit N)'. End with a command that speaks on failure (e.g. append '|| echo why >&2' before the exit) or drop -q.",
                t.id
            ));
        }
    }
    // Gate preflight (r3): a task whose accept shells out to the build-host
    // gate (`scripts/af-gate-remote.sh`) cannot pass without AFGATE_HOST —
    // the script refuses to run ("AFGATE_HOST is unset", exit 2) and EVERY
    // attempt's gate then fails infra, burning the whole attempt budget
    // before any agent speaks. Same family as the api_key_env warning below:
    // advisory, not a load error (a launcher may export the variable only at
    // run time and add it to AF_AGENT_ENV_PASSTHROUGH), but it must surface
    // at validate time, where noticing costs nothing. An EMPTY value counts
    // as unset, mirroring the api_key_env check.
    for t in tasks {
        if t.accept
            .as_deref()
            .is_some_and(|a| a.contains("af-gate-remote"))
            && std::env::var("AFGATE_HOST")
                .ok()
                .is_none_or(|v| v.is_empty())
        {
            warnings.push(format!(
                "task '{}': accept runs the build-host gate (af-gate-remote.sh) but AFGATE_HOST is not set — every attempt's gate will fail infra. Export it (and add to AF_AGENT_ENV_PASSTHROUGH) before \"af run\".",
                t.id
            ));
        }
    }
    // A declared `touch` entry no `scope` entry covers is a hard error, not
    // a warning: the task would be unpassable by construction (it must edit
    // a file its own scope forbids), so it must fail at config time, before
    // any agent is paid. Coverage uses the SAME matcher as enforcement
    // (`scheduler::scope_overlap`, see `execute::scope_violations`) — never
    // a second glob implementation — so admission control and enforcement
    // agree on what "in scope" means. An EMPTY `scope` means "any file"
    // (existing semantics): every `touch` entry is covered, nothing is
    // rejected. An empty/absent `touch` is the normal case: no output
    // change at all. Tasks are visited in file order, `touch` entries in
    // declaration order, so the first offender is reported deterministically.
    for t in tasks {
        if t.scope.is_empty() {
            continue;
        }
        for entry in &t.touch {
            if !t
                .scope
                .iter()
                .any(|s| crate::scheduler::scope_overlap(entry, s))
            {
                return Err(format!(
                    "task '{}': touch entry '{}' is covered by no scope entry ({}) — widen scope or drop the entry",
                    t.id,
                    entry,
                    t.scope.join(", ")
                ));
            }
        }
    }
    detect_cycle(tasks)?;

    let mut wnames: HashSet<&str> = HashSet::new();
    let mut enabled = 0;
    for w in workers {
        if w.name.is_empty() {
            return Err("worker with empty name".into());
        }
        if w.provider.is_empty() || w.model.is_empty() {
            return Err(format!(
                "worker '{}': provider and model are required",
                w.name
            ));
        }
        // CLI-agnostic (ADR-1): entries are passed through verbatim, so the
        // only shape rule is that each is a non-empty string (an empty
        // entry is near-certainly a config typo, and would surface only as
        // a confusing agent-CLI error at dispatch time).
        if w.args.iter().any(|a| a.is_empty()) {
            return Err(format!(
                "worker '{}': args entries must be non-empty strings",
                w.name
            ));
        }
        // The output mode is a closed vocabulary — a typo ("jsn") must
        // not silently disable token capture: fail at load time, naming
        // the worker and the accepted values.
        if w.output != "text" && w.output != "json" {
            return Err(format!(
                "worker '{}': output must be one of [text, json] (got '{}')",
                w.name, w.output
            ));
        }
        if !wnames.insert(w.name.as_str()) {
            return Err(format!("duplicate worker name: {}", w.name));
        }
        if w.enabled {
            enabled += 1;
        }
        // A worker's `api_key_env` names the env var af passes to the agent
        // (ADR-10 allowlist: the ONLY credential the agent child sees). If it
        // names a variable that is unset in THIS environment, every attempt
        // will be dispatched keyless and fail auth (or hang on a key prompt)
        // before any model call — a whole campaign can burn its budget on
        // it. Surfaced at validate time as a warning (not an error: some
        // setups export the key only at dispatch time, e.g. wrapper scripts).
        if let Some(k) = &w.api_key_env {
            if std::env::var(k).ok().is_none_or(|v| v.is_empty()) {
                warnings.push(format!(
                    "worker '{}': api_key_env '{}' is not set in this environment — every builtin/allowlisted attempt runs keyless and will fail auth. Export it before \"af run\" (or set it in the dispatch shell), not inside the task.",
                    w.name, k
                ));
            }
        }
        // Declared cost basis: an UNUSABLE declared value (not finite, or
        // <= 0) is a hard error naming the worker and the field — a NaN or
        // non-positive weight would silently defeat cost comparison.
        // Absent is fine (neutral, warned below).
        for (field, value) in [
            ("params_b", &w.params_b),
            ("price_per_mtok_usd", &w.price_per_mtok_usd),
        ] {
            if let Some(v) = value {
                if !cost_basis_is_usable(*v) {
                    return Err(format!(
                        "worker \"{}\": {field} must be a finite positive number",
                        w.name
                    ));
                }
            }
        }
        // A model id with a hard, recorded exclusion (docs/workers.md).
        // Warn — never block (ADR-1 pass-through; a host may have a
        // deliberate use) — so a stale familiar config surfaces at load
        // time instead of a campaign burning its retry budget on it.
        // Disabled workers never warn.
        if w.enabled
            && KNOWN_PROBLEM_MODELS
                .iter()
                .any(|bad| w.model.to_lowercase().contains(bad))
        {
            warnings.push(format!(
                "worker \"{}\": model \"{}\" is on the excluded model list (docs/workers.md; KNOWN_PROBLEM_MODELS) — operator-directed after repeated campaign failures. Use a proven worker (zai/glm-5.3-flash, local/deepseek-v4-flash/ai1, tud/mistral-medium-3.5-128b) unless deliberate.",
                w.name, w.model
            ));
        }
        // No declared basis at all: one warning per worker, so `af
        // validate`'s warning count reflects the neutral estimate. Only
        // ENABLED workers warn — a disabled worker is never dispatched.
        if w.enabled && w.params_b.is_none() && w.price_per_mtok_usd.is_none() {
            warnings.push(format!(
                "worker \"{}\" has no cost basis (params_b or price_per_mtok_usd): cost estimates will be neutral for it",
                w.name
            ));
        }
        // Dispatch-preflight hint (kb-r19): a worker whose API key env var is
        // not set in THIS environment will fail its first attempt with
        // `missing-env`. Warn here so the operator notices before launch.
        if w.enabled {
            if let Some(var) = w.api_key_env.as_ref().filter(|s| !s.is_empty()) {
                if std::env::var(var).ok().filter(|v| !v.is_empty()).is_none() {
                    warnings.push(format!(
                        "worker \"{}\": api_key_env \"{}\" is not set in this environment — dispatches would fail with missing-env (export it or use systemd-run --setenv)",
                        w.name, var
                    ));
                }
            }
        }
    }
    if enabled == 0 {
        return Err("no enabled workers (workers.json needs at least one enabled worker)".into());
    }
    Ok(warnings)
}

/// Depth-first cycle detection over task `deps`. Returns the ids forming a cycle.
pub fn detect_cycle(tasks: &[Task]) -> Result<(), String> {
    let by_id: HashMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    const GRAY: u8 = 1;
    const BLACK: u8 = 2;
    let mut color: HashMap<&str, u8> = HashMap::new();
    let mut stack: Vec<&str> = Vec::new();

    fn visit<'a>(
        id: &'a str,
        by_id: &HashMap<&'a str, &'a Task>,
        color: &mut HashMap<&'a str, u8>,
        stack: &mut Vec<&'a str>,
    ) -> Result<(), String> {
        color.insert(id, GRAY);
        stack.push(id);
        if let Some(t) = by_id.get(id) {
            for d in &t.deps {
                match color.get(d.as_str()).copied().unwrap_or(0) {
                    BLACK => {}
                    GRAY => {
                        let pos = stack.iter().position(|x| *x == d.as_str()).unwrap_or(0);
                        let mut cyc: Vec<&str> = stack[pos..].to_vec();
                        cyc.push(d);
                        return Err(format!("dependency cycle: {}", cyc.join(" -> ")));
                    }
                    _ => visit(d, by_id, color, stack)?,
                }
            }
        }
        stack.pop();
        color.insert(id, BLACK);
        Ok(())
    }

    for t in tasks {
        if color.get(t.id.as_str()).copied().unwrap_or(0) != BLACK {
            visit(&t.id, &by_id, &mut color, &mut stack)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Environment / paths
// ---------------------------------------------------------------------------

/// Resolved runtime settings. Defaults mirror taskfleet's `TF_*` variables;
/// each can be overridden via the environment under its canonical `AF_*`
/// name (the legacy `TF_*` name still works as a fallback, with a one-time
/// deprecation notice — see [`af_var`]).
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub repo_dir: PathBuf,
    pub state_dir: PathBuf,
    pub worktree_root: PathBuf,
    pub max_parallel: usize,
    pub branch_prefix: String,
    pub poll_secs: u64,
    pub gate_env: Vec<(String, String)>,
    pub tasks_file: PathBuf,
    pub workers_file: PathBuf,
    pub prompt_file: PathBuf,
    pub agent_timeout_s: u64,
    /// Stall watchdog window for the agent CLI (`AF_AGENT_STALL_S`), in
    /// seconds. **0 = DISABLED** (the default): the agent is bounded only
    /// by `agent_timeout_s`, exactly the legacy behaviour. Any non-zero
    /// value kills an agent that has produced no output (stdout or
    /// stderr) for this many seconds — classified `CmdKind::Stalled` —
    /// so a hung agent stops burning the clock (and paid tokens) instead
    /// of sitting out the whole total timeout.
    pub agent_stall_s: u64,
    /// Global native-harness turn cap (`AF_AGENT_MAX_TURNS`). 0 = no global
    /// opinion; the worker's `max_turns` wins, else 32.
    pub agent_max_turns: u32,
    /// Campaign wall-clock spend ceiling (`AF_MAX_WALL_CLOCK_S`), in
    /// seconds. **0 = unlimited** (the default): exactly the legacy
    /// behaviour. Any non-zero value stops NEW dispatches once the receipts
    /// for the in-scope tasks already total at least this many wall-clock
    /// seconds — attempts already in flight still finish — and the run
    /// exits 3 (stopped early) instead of looping. The receipts are the
    /// ledger, so the ceiling survives restarts and composes across runs.
    pub max_wall_clock_s: u64,
    /// Campaign token spend ceiling (`AF_MAX_TOKENS`), in tokens. **0 =
    /// unlimited** (the default). Any non-zero value stops NEW dispatches
    /// once the receipts for the in-scope tasks total at least this many
    /// tokens — attempts already in flight still finish — and the run exits
    /// 3. The ceiling reads the same `tokens` field the receipt ledger
    /// already carries and `af cost` already reports, so the enforced number
    /// is the number the operator sees. Composes with `max_wall_clock_s`
    /// (either ceiling can stop dispatch) and with a per-task `max_tokens`.
    pub max_tokens: u64,
    /// Whitespace-split command prefix wrapped around the agent argv
    /// (`AF_SANDBOX_CMD`, e.g. "firejail --net=none"). Empty = no wrapper.
    pub sandbox_cmd: Vec<String>,
}

/// Resolve an env name with the `AF_*` → legacy `TF_*` fallback rule.
///
/// `AF_<suffix>` wins when set; only when it is ABSENT is `TF_<suffix>`
/// consulted, and then a deprecation notice is printed to stderr **at most
/// once per legacy name per process** (a run that reads `TF_STATE_DIR`
/// repeatedly warns a single time). A `name` without the `AF_` prefix has no
/// legacy twin and is looked up literally. `lookup` is the env accessor,
/// injected so `agent_env` can be exercised with a fake environment.
pub(crate) fn env_fallback(name: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if let Some(v) = lookup(name) {
        return Some(v);
    }
    let legacy = format!("TF_{}", name.strip_prefix("AF_")?);
    let v = lookup(&legacy)?;
    warn_legacy_env(&legacy, name);
    Some(v)
}

/// Read an `AF_*` variable from the process environment, falling back to its
/// legacy `TF_*` twin with a one-time deprecation notice — see
/// [`env_fallback`] for the exact rule.
pub fn af_var(name: &str) -> Option<String> {
    env_fallback(name, &|k| std::env::var(k).ok())
}

/// Emit the deprecation notice for a legacy `TF_*` variable, once per name.
fn warn_legacy_env(legacy: &str, af: &str) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut warned = warned.lock().unwrap_or_else(|p| p.into_inner());
    if warned.insert(legacy.to_string()) {
        eprintln!("warning: {legacy} is deprecated; use {af} instead");
    }
}

fn env_or(key: &str, default: &str) -> String {
    af_var(key).unwrap_or_else(|| default.to_string())
}

fn env_or_int(key: &str, default: u64) -> u64 {
    af_var(key).and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// The prompt-template path: `AF_PROMPT_FILE` first, then the legacy
/// `TF_PROMPT_FILE` twin (with the one-time deprecation notice), then
/// `prompts/worker.md`. Pure over an injected lookup so the precedence and
/// deprecation rules are testable without touching the process environment
/// (the race-prone pattern the `env_fallback` unit tests already avoid).
pub(crate) fn prompt_file_override(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match env_fallback("AF_PROMPT_FILE", lookup) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from("prompts/worker.md"),
    }
}

/// State-directory resolution (campaign home layout). Pure over an injected
/// lookup so the precedence rules are testable without touching the process
/// environment (the race-prone pattern the `env_fallback` unit tests avoid).
///
/// Order: an explicit, non-empty `AF_STATE_DIR` wins exactly as given
/// (relative stays relative — byte-identical to the pre-XDG behavior); else
/// `$XDG_STATE_HOME/agentflow/<repo-basename>`; `XDG_STATE_HOME` defaults to
/// `$HOME/.local/state`; with no `HOME` either (containers) a hidden dir in
/// the cwd is used so the function can never panic and never picks `.`.
pub fn resolve_state_dir(lookup: &dyn Fn(&str) -> Option<String>, repo_dir: &Path) -> PathBuf {
    if let Some(p) = lookup("AF_STATE_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    // A relative `.` is useless as a namespace (every repo would be
    // `default`): when AF_REPO_DIR is unset the operator is standing in the
    // repo they launch, so key by the cwd's real name.
    let key = if repo_dir == Path::new(".") {
        std::env::current_dir().unwrap_or_else(|_| repo_dir.to_path_buf())
    } else {
        repo_dir.to_path_buf()
    };
    xdg_dir(lookup, "XDG_STATE_HOME", "state")
        .join("agentflow")
        .join(repo_basename(&key))
}

/// `<state dir>/worktrees` unless `AF_WORKTREE_ROOT` names another root.
/// Derived from the RESOLVED state dir, so the XDG default moves worktrees
/// out of the source tree together with receipts.
pub(crate) fn worktree_root_for(
    lookup: &dyn Fn(&str) -> Option<String>,
    state_dir: &Path,
) -> PathBuf {
    match lookup("AF_WORKTREE_ROOT").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => state_dir.join("worktrees"),
    }
}

/// `$XDG_DATA_HOME` (default `$HOME/.local/share`); a relative or empty XDG
/// value is malformed per the XDG Base Dir spec and is ignored.
pub(crate) fn xdg_data_home(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    xdg_dir(lookup, "XDG_DATA_HOME", "share")
}

fn xdg_dir(lookup: &dyn Fn(&str) -> Option<String>, var: &str, leaf: &str) -> PathBuf {
    if let Some(p) = lookup(var).filter(|v| !v.is_empty()) {
        if Path::new(p.as_str()).is_absolute() {
            return PathBuf::from(p);
        }
    }
    match lookup("HOME").filter(|v| !v.is_empty()) {
        Some(h) => PathBuf::from(h).join(".local").join(leaf),
        None => PathBuf::from(".af-state"),
    }
}

/// Last meaningful path component of a repo dir; `default` for `.`, `..`,
/// `/` and empty inputs (two campaigns against an unnamed repo share that
/// namespace — the single-writer state lock keeps them apart).
pub(crate) fn repo_basename(repo_dir: &Path) -> String {
    repo_dir
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .next_back()
        .unwrap_or_else(|| "default".to_string())
}

/// Read `<state_dir>/af-run.meta` ({"tasks":…,"workers":…}) written by
/// `af run`; absent/unparsable → (None, None).
fn read_run_meta(state_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let Ok(raw) = std::fs::read(state_dir.join("af-run.meta")) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return (None, None);
    };
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(|s| PathBuf::from(s.to_string()))
    };
    (get("tasks"), get("workers"))
}

/// Number of legacy layout entries in `cwd`: a `state/` dir or any `state-*`
/// entry. Drives the one-line `af campaign migrate` hint. Zero on any read
/// error (a hint must never break a command).
pub fn legacy_state_entries(cwd: &Path) -> usize {
    if !in_git_worktree(cwd) {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(cwd) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n == "state" || n.starts_with("state-")
        })
        .count()
}

/// `true` when `dir` or an ancestor holds a `.git` entry — the "this is a
/// source tree" test the legacy hint needs (a scratch dir with a stray
/// `state-x` folder is not the problem the hint solves). No subprocess.
pub fn in_git_worktree(dir: &Path) -> bool {
    let mut cur = Some(dir.to_path_buf());
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return true;
        }
        cur = d.parent().map(|p| p.to_path_buf());
    }
    false
}

/// Whether the run's state dir came from the XDG default — i.e. neither the
/// `AF_STATE_DIR` nor the legacy `TF_STATE_DIR` name is set. Read from the
/// env names directly: `af_var` would emit the deprecation notice a second
/// time, and this predicate must stay side-effect free.
pub fn state_dir_is_xdg_default(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    lookup("AF_STATE_DIR").map(|v| v.is_empty()).unwrap_or(true)
        && lookup("TF_STATE_DIR").map(|v| v.is_empty()).unwrap_or(true)
}

impl Settings {
    pub fn from_env() -> Settings {
        let repo_dir = PathBuf::from(env_or("AF_REPO_DIR", "."));
        // `af_var`, not `std::env::var`: the legacy TF_* twins must keep
        // working (and warn) here exactly as everywhere else.
        let state_dir = resolve_state_dir(&af_var, &repo_dir);
        // Task/worker file resolution (ui-r20/l4-r21 lesson, 2026-12-05):
        // explicit AF_TASKS_JSON wins; otherwise an `af-run.meta` written by a
        // previous `af run` into the STATE DIR is consulted, so `af status`
        // works from any cwd without re-exporting the launcher env. Only then
        // fall back to the cwd defaults.
        let (meta_tasks, meta_workers) = read_run_meta(&state_dir);
        let path_or = |name: &str, meta: Option<PathBuf>, default: &str| {
            af_var(name)
                .map(PathBuf::from)
                .or(meta)
                .unwrap_or_else(|| PathBuf::from(default))
        };
        Settings {
            worktree_root: worktree_root_for(&af_var, &state_dir),
            repo_dir,
            state_dir,
            max_parallel: env_or_int("AF_MAX_PARALLEL", 0) as usize,
            branch_prefix: env_or("AF_BRANCH_PREFIX", "tf"),
            poll_secs: env_or_int("AF_POLL", 15),
            gate_env: parse_gate_env(&env_or("AF_GATE_ENV", "")),
            tasks_file: path_or("AF_TASKS_JSON", meta_tasks, "config/tasks.json"),
            workers_file: path_or("AF_WORKERS_JSON", meta_workers, "config/workers.json"),
            prompt_file: prompt_file_override(&|n| std::env::var(n).ok()),
            agent_timeout_s: env_or_int("AF_AGENT_TIMEOUT_S", 3600),
            agent_stall_s: env_or_int("AF_AGENT_STALL_S", 0),
            agent_max_turns: env_or_int("AF_AGENT_MAX_TURNS", 0) as u32,
            max_wall_clock_s: env_or_int("AF_MAX_WALL_CLOCK_S", 0),
            max_tokens: env_or_int("AF_MAX_TOKENS", 0),
            sandbox_cmd: env_or("AF_SANDBOX_CMD", "")
                .split_whitespace()
                .map(str::to_string)
                .collect(),
        }
    }
}

/// Parse `repos.json`: `{"repos": {"<name>": "<path>"}}`. Missing file →
/// empty map (single-repo mode). Relative paths resolve against the
/// repos.json file's directory.
/// Full campaign config: tasks + workers + multi-repo map (ADR-11).
/// `--repos`/`TF_REPOS_JSON` resolve in the caller; the fallback here is the
/// tasks-dir sibling `repos.json` (missing = single-repo mode). Used by the
/// CLI entry AND the run-loop hot reload so a reload sees exactly the same
/// repos map the initial load built.
pub fn load_full(
    tasks_path: &Path,
    workers_path: &Path,
    repos_override: Option<PathBuf>,
) -> Result<Config, String> {
    let mut cfg = load(tasks_path, workers_path)?;
    let repos_path = repos_override.unwrap_or_else(|| {
        tasks_path
            .parent()
            .map(|p| p.join("repos.json"))
            .unwrap_or_else(|| PathBuf::from("repos.json"))
    });
    let repos = parse_repos(&repos_path)?;
    cfg.repos = repos.paths;
    cfg.repo_branches = repos.branches;
    Ok(cfg)
}

/// One parsed `repos.json`: the named repositories and, for the object
/// form, their pinned base branches. `paths` holds EVERY entry (string and
/// object form); `branches` only the pinned ones (object entries).
#[derive(Debug, Clone, Default)]
pub struct Repos {
    /// name → repository path (both forms).
    pub paths: BTreeMap<String, PathBuf>,
    /// name → pinned base branch (object form only).
    pub branches: BTreeMap<String, String>,
}

/// Parse `repos.json`:
/// `{"repos": {"<name>": "<path>"}}` (unpinned) or
/// `{"repos": {"<name>": {"path": "<path>", "branch": "<branch>"}}}`
/// (pinned). Missing file → empty maps (single-repo mode). Relative paths
/// resolve against the repos.json file's directory. An object entry must
/// carry exactly the keys `path` and `branch`, both strings; any other key,
/// a missing key or a non-string value is an error naming the repository
/// and the offending key (spec: config/optional-repos-json-defines-named-
/// repositories#a-malformed-object-entry-is-a-config-error).
pub fn parse_repos(repos_path: &Path) -> Result<Repos, String> {
    let json = match std::fs::read_to_string(repos_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Repos::default()),
        Err(e) => return Err(format!("read {}: {e}", repos_path.display())),
    };
    #[derive(Deserialize)]
    struct ReposFile {
        #[serde(default)]
        repos: BTreeMap<String, serde_json::Value>,
    }
    let rf: ReposFile =
        serde_json::from_str(&json).map_err(|e| format!("parse {}: {e}", repos_path.display()))?;
    let base = repos_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut out = Repos::default();
    for (name, entry) in rf.repos {
        let (path, branch) = match entry {
            // String form: `"<name>": "<path>"` — registered, pins nothing.
            serde_json::Value::String(p) => (p, None),
            serde_json::Value::Object(map) => {
                for key in map.keys() {
                    if key != "path" && key != "branch" {
                        return Err(format!("repos.json: repo {name:?}: unknown key {key:?}"));
                    }
                }
                let path = match map.get("path") {
                    Some(serde_json::Value::String(p)) => p.clone(),
                    Some(_) => {
                        return Err(format!(
                            "repos.json: repo {name:?}: key \"path\" must be a string"
                        ))
                    }
                    None => return Err(format!("repos.json: repo {name:?}: missing key \"path\"")),
                };
                let branch = match map.get("branch") {
                    Some(serde_json::Value::String(b)) => b.clone(),
                    Some(_) => {
                        return Err(format!(
                            "repos.json: repo {name:?}: key \"branch\" must be a string"
                        ))
                    }
                    None => {
                        return Err(format!("repos.json: repo {name:?}: missing key \"branch\""))
                    }
                };
                (path, Some(branch))
            }
            other => {
                return Err(format!(
                    "repos.json: repo {name:?}: entry must be a path string or an object, got {other:?}"
                ))
            }
        };
        let p = PathBuf::from(&path);
        let joined = if p.is_absolute() { p } else { base.join(p) };
        out.paths.insert(name.clone(), normalize_path(joined));
        if let Some(b) = branch {
            out.branches.insert(name, b);
        }
    }
    Ok(out)
}

/// The named repositories only (the shape `Config.repos` and most callers
/// speak); see [`parse_repos`] for the pinned branches too.
pub fn load_repos(repos_path: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    parse_repos(repos_path).map(|r| r.paths)
}

/// The base branch PINNED for the repository named `repo` (spec:
/// config/optional-repos-json-defines-named-repositories): the `branch` of
/// its `repos.json` object entry, loaded onto [`Config::repo_branches`].
/// The default repository (empty name) is never pinned; a named repository
/// is pinned only when its own entry carries a `branch`.
impl Config {
    pub fn repo_branch(&self, repo: &str) -> Option<String> {
        if repo.is_empty() {
            return None;
        }
        self.repo_branches.get(repo).cloned()
    }

    /// The EFFECTIVE cost basis of a worker as loaded: its own declaration,
    /// else the campaign's assumed price, else `None` (neutral). The single
    /// place the ladder is applied, so the router, the cost report and the
    /// load-time checks can never disagree about what a worker's basis is.
    pub fn resolve_effective_basis(&self, worker: &Worker) -> Option<crate::cost::Basis> {
        crate::cost::effective_basis(
            worker.params_b,
            worker.price_per_mtok_usd,
            self.defaults.assume_price_per_mtok_usd,
        )
    }

    /// Whether a worker's effective basis comes from the campaign-wide
    /// assumption rather than its own declaration — what the cost report
    /// marks as `~<price> assumed` instead of presenting a guess as a
    /// declaration.
    pub fn basis_is_assumed(&self, worker: &Worker) -> bool {
        crate::cost::basis(worker.params_b, worker.price_per_mtok_usd).is_none()
            && self.resolve_effective_basis(worker).is_some()
    }
}

impl Settings {
    /// Apply the campaign's `defaults` block to settings loaded from the
    /// environment, for the ONE setting that is documented as a file knob and
    /// was dead until now: `agent_timeout_s`.
    ///
    /// Precedence, most specific first: an explicit `AF_AGENT_TIMEOUT_S` in
    /// the environment wins; otherwise the workers file's
    /// `defaults.agent_timeout_s` applies (itself defaulting to 3600). Before
    /// this, `Settings` read the environment ONLY, so a campaign that sized
    /// the limit where it sizes `max_attempts` silently got 3600 — the
    /// af-evidence campaign asked for 5400 and had five healthy attempts
    /// killed at the hour.
    ///
    /// `Settings::from_env` runs BEFORE the workers file loads (it needs the
    /// paths), which is why this is a separate step applied at the `run`
    /// entry rather than folded into the loader. `af status` and `af cost`
    /// never need it: the timeout bounds an ATTEMPT, and neither command runs
    /// one.
    pub fn with_config_defaults(&self, cfg: &Config) -> Settings {
        let mut out = self.clone();
        if !env_was_set("AF_AGENT_TIMEOUT_S") {
            out.agent_timeout_s = cfg.defaults.agent_timeout_s;
        }
        out
    }

    /// Per-task override (spec: config/a-task-may-override-the-agent-timeout):
    /// the full resolution ladder is env `AF_AGENT_TIMEOUT_S` > task >
    /// `defaults.agent_timeout_s` > 3600. `with_config_defaults` (applied at
    /// the `run` entry) already resolved the env-else-`defaults` rungs into
    /// `self.agent_timeout_s`; this slots the task's own declaration between
    /// them — and, like the defaults step, defers to an EXPLICIT env var
    /// (`env_was_set`, so a legacy `TF_AGENT_TIMEOUT_S` counts as explicit
    /// too). A task without the field changes nothing: the returned settings
    /// are byte-identical to `self`.
    pub fn with_task_timeout(&self, task: &Task) -> Settings {
        let mut out = self.clone();
        if !env_was_set("AF_AGENT_TIMEOUT_S") {
            if let Some(s) = task.agent_timeout_s {
                out.agent_timeout_s = s;
            }
        }
        out
    }
}

/// Whether an environment variable was set AT ALL (as opposed to set to a
/// value). The precedence rule needs the difference: `AF_AGENT_TIMEOUT_S=0`
/// is an explicit choice, while an unset variable means "use the campaign".
/// Goes through [`af_var`], so a legacy `TF_AGENT_TIMEOUT_S` also counts as
/// explicit and the deprecation notice still fires exactly once.
fn env_was_set(name: &str) -> bool {
    af_var(name).is_some()
}

/// Lexical normalization (`a/b/../c` → `a/c`) so logs and warnings show clean
/// paths; no symlink resolution, no existence check.
fn normalize_path(p: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

impl Config {
    /// The decide worker's name (spec: decisions/decide-worker-is-never-
    /// routed-task-work): excluded from every routing path exactly like the
    /// director's worker. `None` = no decision layer.
    pub fn decider_worker(&self) -> Option<&str> {
        self.decisions.as_ref().map(|d| d.worker.as_str())
    }

    /// Absolute repo dir for a task (multi-repo, ADR-11):
    /// `""` → default repo; `"main"` → repos["main"] if present, else default;
    /// other names → repos[name], falling back to the default repo (unknown
    /// names are warned about at startup, ADR-4 compat).
    pub fn repo_dir_for(&self, task: &Task, default_repo: &Path) -> PathBuf {
        match task.repo.as_str() {
            "" => default_repo.to_path_buf(),
            name => self
                .repos
                .get(name)
                .cloned()
                .unwrap_or_else(|| default_repo.to_path_buf()),
        }
    }

    /// Warn (not fail) about task repo names that resolve to the fallback.
    /// `"main"` is the canonical default name — it falls back silently
    /// (single-repo configs and the taskfleet corpus use it freely).
    pub fn repo_warnings(&self, default_repo: &Path) -> Vec<String> {
        let mut w = Vec::new();
        for t in &self.tasks {
            if !t.repo.is_empty() && t.repo != "main" && !self.repos.contains_key(&t.repo) {
                w.push(format!(
                    "task '{}': repo '{}' not in repos.json — using default repo {}",
                    t.id,
                    t.repo,
                    default_repo.display()
                ));
            }
        }
        w
    }
}

/// Load a workers file from an in-memory JSON string. Test seam + programmatic
/// use; same validation as the file path.
pub fn load_workers_str(json: &str) -> Result<Config, String> {
    let wf: WorkersFile = serde_json::from_str(json).map_err(|e| format!("parse workers: {e}"))?;
    validate_defaults(&wf.defaults)?;
    let mut warnings = validate(&[], &wf.workers)?;
    validate_cost_basis(&wf.defaults, &wf.workers, &mut warnings)?;
    Ok(Config {
        tasks: Vec::new(),
        workers: wf.workers,
        defaults: wf.defaults,
        by_id: HashMap::new(),
        repos: BTreeMap::new(),
        repo_branches: BTreeMap::new(),
        module_map: None,
        warnings,
        goal: None,
        decisions: None,
    })
}

/// Parse `AF_GATE_ENV` ("K=V K2=V2 ...") into (key, value) pairs.
pub fn parse_gate_env(s: &str) -> Vec<(String, String)> {
    s.split_whitespace()
        .filter_map(|tok| {
            let (k, v) = tok.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Resolve environment variable NAMES to `(name, value)` pairs.
///
/// The "which of these optional overrides did the operator actually set?"
/// primitive: `env_or`/`env_or_int` answer ONE name with a default baked in,
/// while this answers MANY names at once and reports only the ones that are
/// present, in the order they were asked for — absence is information for
/// the caller, not an error and not a silently injected default. The
/// returned shape is the `(String, String)` pair vec the rest of the module
/// already speaks (`Settings::gate_env`), so a resolved set can be handed to
/// any consumer of that type unchanged.
///
/// Names that are unset (or hold non-UTF-8 bytes, which `std::env::var`
/// reports as an error) are skipped silently; duplicates in `names` yield
/// duplicate pairs, because the caller's order is the contract.
pub fn env_lookup_pairs(names: &[&str]) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| ((*name).to_string(), value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ops::Deref;

    /// RAII guard for a scratch directory under std::env::temp_dir()
    /// (agentflow#10): the directory is removed when the guard drops — on
    /// success OR panic — so test runs never leak `af-*` scratch dirs that
    /// exhaust the build host's tmpfs inodes. Derefs to `PathBuf` so the
    /// returned guard transparently plays the role the old `PathBuf` did.
    pub struct TmpDirGuard {
        path: PathBuf,
    }

    impl TmpDirGuard {
        fn new(path: PathBuf) -> Self {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TmpDirGuard { path }
        }

        pub fn path(&self) -> &Path {
            &self.path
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

    // spec: lifecycle/turn-cap-continuation-attempt#continuation-opt-out
    #[test]
    fn worker_continuation_defaults_true_and_opt_out_parses_false() {
        let on = load_workers_str(
            r#"{"defaults":{"max_attempts":2},"workers":[{"name":"w","provider":"openai","model":"m","enabled":true,"cli":"sh","command":"echo {prompt}"}]}"#,
        )
        .unwrap();
        assert!(
            on.workers[0].continuation,
            "unset continuation defaults true"
        );
        let off = load_workers_str(
            r#"{"defaults":{"max_attempts":2},"workers":[{"name":"w","provider":"openai","model":"m","enabled":true,"cli":"sh","command":"echo {prompt}","continuation":false}]}"#,
        )
        .unwrap();
        assert!(
            !off.workers[0].continuation,
            "continuation:false is the opt-out"
        );
    }

    #[test]
    fn deps_accepts_bare_string_and_array() {
        let base = r#"{"id":"T1","title":"t","scope":[],"manual":false,"priority":1,"repo":"r""#;
        let t: Task = serde_json::from_str(&format!("{base},\"deps\":\"A\"}}")).unwrap();
        assert_eq!(t.deps, ["A"]);
        let t: Task = serde_json::from_str(&format!("{base},\"deps\":[]}}")).unwrap();
        assert!(t.deps.is_empty());
    }

    #[test]
    fn context_accepts_object_entries_flattened() {
        let t: Task = serde_json::from_str(
            r#"{"id":"T","title":"t","deps":[],"scope":[],"manual":false,"priority":1,"repo":"r","context":[{"path":"a/b.yaml","why":"reference"}]}"#,
        )
        .unwrap();
        match t.context {
            Some(TaskContext::Lines(l)) => assert_eq!(l, ["a/b.yaml — reference"]),
            other => panic!("unexpected {other:?}"),
        }
    }

    use super::*;
    use std::io::Write;

    #[test]
    fn worker_with_empty_name_is_rejected() {
        let err = load_workers_str(
            r#"{"defaults":{},"workers":[{"name":"","provider":"x","model":"m","enabled":true,"cli":"sh"}]}"#,
        )
        .unwrap_err();
        assert!(err.contains("empty name"), "{err}");
    }

    #[test]
    fn context_object_with_neither_head_nor_why_is_rejected() {
        // A context object carrying path/url/file/name is a head; one with
        // only `why` keeps the why; one with neither is a hard error.
        let t: Result<Task, _> = serde_json::from_str(
            r#"{"id":"T","title":"t","deps":[],"scope":[],"manual":false,"priority":1,"repo":"r","context":[{"notes":"x"}]}"#,
        );
        assert!(t.is_err(), "neither head nor why must be rejected");
        let t: Task = serde_json::from_str(
            r#"{"id":"T","title":"t","deps":[],"scope":[],"manual":false,"priority":1,"repo":"r","context":[{"why":"only why"}]}"#,
        )
        .unwrap();
        match t.context {
            Some(TaskContext::Lines(l)) => assert_eq!(l, ["only why"]),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn deps_rejects_non_string_entries() {
        let err: Result<Task, _> = serde_json::from_str(
            r#"{"id":"T","title":"t","scope":[],"manual":false,"priority":1,"repo":"r","deps":[42]}"#,
        );
        assert!(err.is_err(), "numeric deps entry must be rejected");

        // deps: null is tolerated as an empty list.
        let t: Task = serde_json::from_str(
            r#"{"id":"T","title":"t","scope":[],"manual":false,"priority":1,"repo":"r","deps":null}"#,
        )
        .unwrap();
        assert!(t.deps.is_empty());
    }

    #[test]
    fn read_run_meta_tolerates_absent_and_malformed() {
        let dir = std::env::temp_dir().join(format!("af-meta-{}", std::process::id()));
        let _guard = TmpDirGuard::new(dir);
        let dir = _guard.path();
        // Absent file: (None, None).
        assert_eq!(read_run_meta(dir), (None, None));
        // Unparsable JSON: (None, None).
        std::fs::write(dir.join("af-run.meta"), "not json{{").unwrap();
        assert_eq!(read_run_meta(dir), (None, None));
        // Valid: paths through the get closure.
        std::fs::write(
            dir.join("af-run.meta"),
            r#"{"tasks":"t.json","workers":"w.json"}"#,
        )
        .unwrap();
        let (t, w) = read_run_meta(dir);
        assert_eq!(
            t.map(|p| p.to_string_lossy().into_owned()),
            Some("t.json".into())
        );
        assert_eq!(
            w.map(|p| p.to_string_lossy().into_owned()),
            Some("w.json".into())
        );
    }

    #[test]
    fn resolve_module_map_path_handles_all_four_shapes() {
        let bare = Path::new("tasks.json");
        assert_eq!(
            resolve_module_map_path(bare, Path::new("map.json")),
            PathBuf::from("map.json"),
            "no parent: declared path as-is"
        );
        let nested = Path::new("/cfg/tasks.json");
        assert_eq!(
            resolve_module_map_path(nested, Path::new("map.json")),
            PathBuf::from("/cfg/map.json"),
            "relative resolves against the tasks file's parent"
        );
        assert_eq!(
            resolve_module_map_path(nested, &PathBuf::from("/abs/map.json")),
            PathBuf::from("/abs/map.json"),
            "absolute passes through"
        );
    }

    #[test]
    fn host_worker_without_host_repo_is_rejected() {
        let w = Worker {
            name: "remote".into(),
            provider: "openai".into(),
            model: "m".into(),
            cli: "builtin".into(),
            api_base: Some("http://localhost:9".into()),
            host: Some("some-host".into()),
            host_repo: None,
            enabled: true,
            ..Default::default()
        };
        let err = validate(&[], &[w]).unwrap_err();
        assert!(err.contains("host_repo"), "{err}");
        // And the empty-string variant is the same rejection (fresh worker to
        // avoid the move above).
        let w2 = Worker {
            name: "remote".into(),
            provider: "openai".into(),
            model: "m".into(),
            cli: "builtin".into(),
            api_base: Some("http://localhost:9".into()),
            host: Some("some-host".into()),
            host_repo: Some(" ".into()),
            enabled: true,
            ..Default::default()
        };
        let err = validate(&[], &[w2]).unwrap_err();
        assert!(err.contains("host_repo"), "{err}");
    }

    #[test]
    fn command_template_without_prompt_placeholder_is_warned() {
        let w = Worker {
            name: "cliw".into(),
            provider: "openai".into(),
            model: "m".into(),
            cli: "sh".into(),
            command: Some("run-it".into()), // no {{prompt}}
            enabled: true,
            ..Default::default()
        };
        let warnings = validate(&[], &[w]).unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("does not contain '{prompt}'")),
            "missing-placeholder warning expected: {warnings:?}"
        );
    }

    #[test]
    fn de_limit_and_max_cost_reject_non_numeric_and_explain_the_field() {
        // max_rounds/max_new_tasks/check_every_rounds share de_limit.
        let err = serde_json::from_str::<TasksFile>(
            r#"{"goal":{"statement":"x","director":{"worker":"w","max_rounds":"many"}},"tasks":[]}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("max_rounds"), "{err}");
        let err = serde_json::from_str::<TasksFile>(
            r#"{"goal":{"statement":"x","director":{"worker":"w","max_cost_usd":"free"}},"tasks":[]}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("max_cost_usd"), "{err}");
    }

    fn wt(path: &Path, s: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(s.as_bytes()).unwrap();
    }

    fn tmpdir(name: &str) -> TmpDirGuard {
        let d = std::env::temp_dir().join(format!("af-test-{name}-{}", std::process::id()));
        TmpDirGuard::new(d)
    }

    #[test]
    fn env_fallback_prefers_af_then_legacy() {
        // Injected lookup: no process-global mutation, so this is race-free.
        let env = |name: &str| -> Option<String> {
            match name {
                "AF_CONTRACT_UNIT_X" => Some("af".into()),
                "TF_CONTRACT_UNIT_X" => Some("tf".into()),
                "TF_CONTRACT_UNIT_ONLY_LEGACY" => Some("legacy".into()),
                _ => None,
            }
        };
        assert_eq!(
            env_fallback("AF_CONTRACT_UNIT_X", &env).as_deref(),
            Some("af"),
            "AF_* wins when both are set"
        );
        assert_eq!(
            env_fallback("AF_CONTRACT_UNIT_ONLY_LEGACY", &env).as_deref(),
            Some("legacy"),
            "legacy TF_* answers when AF_* is absent"
        );
        assert_eq!(env_fallback("AF_CONTRACT_UNIT_ABSENT", &env), None);
        assert_eq!(
            env_fallback("SOMETHING_ELSE", &env),
            None,
            "a name without the AF_ prefix has no legacy twin"
        );
    }

    // spec: config/environment-overrides#state-dir-defaults-to-xdg
    #[test]
    fn state_dir_defaults_to_xdg_under_repo_basename() {
        let env = |k: &str| match k {
            "XDG_STATE_HOME" => Some("/tmp/xdg-state".to_string()),
            _ => None,
        };
        let st = resolve_state_dir(&env, Path::new("/work/some-repo"));
        assert_eq!(st, PathBuf::from("/tmp/xdg-state/agentflow/some-repo"));
        assert_eq!(
            worktree_root_for(&env, &st),
            PathBuf::from("/tmp/xdg-state/agentflow/some-repo/worktrees")
        );
    }

    // spec: config/environment-overrides#xdg-unset-falls-back-to-home
    #[test]
    fn xdg_unset_falls_back_to_home() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/op".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_state_dir(&env, Path::new("/work/some-repo")),
            PathBuf::from("/home/op/.local/state/agentflow/some-repo")
        );
    }

    // spec: config/environment-overrides#explicit-state-dir-is-unchanged
    #[test]
    fn explicit_state_dir_is_unchanged() {
        let env = |k: &str| match k {
            "AF_STATE_DIR" => Some("state-legacy".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_state_dir(&env, Path::new("/work/some-repo")),
            PathBuf::from("state-legacy"),
            "an explicit relative AF_STATE_DIR stays relative"
        );
        // An empty value counts as unset ( shells export `VAR=` all too
        // often) and must not produce the cwd.
        let empty = |k: &str| match k {
            "AF_STATE_DIR" => Some(String::new()),
            "HOME" => Some("/home/op".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_state_dir(&empty, Path::new("/work/r")),
            PathBuf::from("/home/op/.local/state/agentflow/r")
        );
    }

    #[test]
    fn state_dir_falls_back_when_home_is_unset() {
        // Containers and test harnesses may run with no HOME at all: never
        // panic, never pick the bare cwd — a hidden dir inside it instead.
        let env = |_k: &str| None;
        assert_eq!(
            resolve_state_dir(&env, Path::new("/work/r")),
            PathBuf::from(".af-state/agentflow/r"),
            "no HOME: a hidden dir inside the cwd, never the bare cwd"
        );
    }

    #[test]
    fn relative_repo_dir_keys_by_the_cwd_name() {
        // `af` run from inside a repo with AF_REPO_DIR unset: the namespace
        // must be the repo's real name, not the useless `default`.
        let env = |k: &str| -> Option<String> {
            let _ = k;
            None
        };
        let cwd_name =
            repo_basename(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from("default")));
        let got = resolve_state_dir(&env, Path::new("."));
        assert_eq!(got, PathBuf::from(".af-state/agentflow").join(&cwd_name));
        // An explicit relative dir other than `.` is keyed by its own name.
        assert_eq!(
            resolve_state_dir(&env, Path::new("../other-repo")),
            PathBuf::from(".af-state/agentflow/other-repo")
        );
    }

    #[test]
    fn repo_basename_handles_edge_paths() {
        let b = |p: &str| repo_basename(Path::new(p));
        assert_eq!(b("/work/some-repo"), "some-repo");
        assert_eq!(b("/work/some-repo/"), "some-repo");
        assert_eq!(b("a/b"), "b");
        assert_eq!(b("."), "default");
        assert_eq!(b("/"), "default");
        assert_eq!(b(""), "default");
        assert_eq!(b(".."), "default");
        // NOT resolved: the last *named* component wins, whatever precedes
        // it. `../x/..` is therefore keyed as `x` (a conservative choice —
        // distinct names never share a namespace).
        assert_eq!(b("../x/.."), "x");
        assert_eq!(b("/work/./x/../y"), "y");
    }

    #[test]
    fn xdg_data_home_resolves_like_state_home() {
        let env = |k: &str| match k {
            "XDG_DATA_HOME" => Some("/tmp/xdg-data".to_string()),
            _ => None,
        };
        assert_eq!(xdg_data_home(&env), PathBuf::from("/tmp/xdg-data"));
        let home_only = |k: &str| match k {
            "HOME" => Some("/home/op".to_string()),
            _ => None,
        };
        assert_eq!(
            xdg_data_home(&home_only),
            PathBuf::from("/home/op/.local/share")
        );
        // A relative XDG value is malformed per the spec and is ignored.
        let rel = |k: &str| match k {
            "XDG_DATA_HOME" => Some("relative/x".to_string()),
            "HOME" => Some("/home/op".to_string()),
            _ => None,
        };
        assert_eq!(xdg_data_home(&rel), PathBuf::from("/home/op/.local/share"));
    }

    // spec: campaign/legacy-layout-hint#no-hint-with-an-explicit-state-dir
    #[test]
    fn xdg_default_predicate_sees_both_names() {
        let none = |_k: &str| None::<String>;
        assert!(state_dir_is_xdg_default(&none));
        let af = |k: &str| (k == "AF_STATE_DIR").then(|| "/pinned".to_string());
        assert!(!state_dir_is_xdg_default(&af));
        let tf = |k: &str| (k == "TF_STATE_DIR").then(|| "/pinned".to_string());
        assert!(!state_dir_is_xdg_default(&tf), "the legacy twin pins too");
        let empty = |k: &str| (k == "AF_STATE_DIR").then(String::new);
        assert!(state_dir_is_xdg_default(&empty), "empty = unset");
    }

    #[test]
    fn legacy_state_entries_are_counted_in_cwd_only() {
        let d = std::env::temp_dir().join(format!("af-legacy-{}", std::process::id()));
        let _guard = TmpDirGuard::new(d);
        let d = _guard.path();
        std::fs::create_dir_all(d.join("state")).unwrap();
        std::fs::create_dir_all(d.join("state-a")).unwrap();
        std::fs::write(d.join("state-b-launch.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(d.join("unrelated.txt"), "x").unwrap();
        assert_eq!(legacy_state_entries(d), 0, "not a git worktree: no hint");
        std::fs::create_dir_all(d.join(".git")).unwrap();
        assert_eq!(legacy_state_entries(d), 3);
        assert!(
            in_git_worktree(&d.join("state-a/receipts")),
            "ancestors count"
        );
        let empty = d.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(legacy_state_entries(&empty), 0);
    }

    #[test]
    fn env_fallback_warn_is_deduped_per_legacy_name() {
        // Cover warn_legacy_env directly: the second call for the same legacy
        // name must not warn again (the WARNED set dedupes it).
        warn_legacy_env("TF_CONTRACT_UNIT_WARN", "AF_CONTRACT_UNIT_WARN");
        warn_legacy_env("TF_CONTRACT_UNIT_WARN", "AF_CONTRACT_UNIT_WARN");
    }

    #[test]
    fn af_var_reads_process_env_with_af_precedence() {
        std::env::set_var("AF_CONTRACT_UNIT_PROC", "af-proc");
        std::env::set_var("TF_CONTRACT_UNIT_PROC", "tf-proc");
        std::env::remove_var("AF_CONTRACT_UNIT_PROC_LEGACY");
        std::env::set_var("TF_CONTRACT_UNIT_PROC_LEGACY", "legacy-proc");
        assert_eq!(af_var("AF_CONTRACT_UNIT_PROC").as_deref(), Some("af-proc"));
        assert_eq!(
            af_var("AF_CONTRACT_UNIT_PROC_LEGACY").as_deref(),
            Some("legacy-proc")
        );
        std::env::remove_var("AF_CONTRACT_UNIT_PROC");
        std::env::remove_var("TF_CONTRACT_UNIT_PROC");
        std::env::remove_var("TF_CONTRACT_UNIT_PROC_LEGACY");
    }

    #[test]
    fn valid_config_loads() {
        let d = tmpdir("cfg-valid");
        wt(
            &d.join("tasks.json"),
            r#"{ "_meta": { "project": "x" }, "tasks": [
                {"id":"A","title":"t1","accept":"true"},
                {"id":"B","title":"t2","deps":["A"],"accept":"true","manual":false}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"openai","model":"gpt-4o","enabled":true}]}"#,
        );
        let cfg = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert_eq!(cfg.tasks.len(), 2);
        assert!(cfg.by_id.contains_key("B"));
    }

    #[test]
    fn duplicate_id_rejected() {
        let d = tmpdir("cfg-dupid");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"true"},
                {"id":"A","title":"y","accept":"true"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("duplicate task id: A"), "{e}");
    }

    #[test]
    // A task id becomes a branch name (`tf/<id>-rejected-<ts>`), a worktree dir and a
    // receipt/log file name. wo-finish 2026-12-02: the director added 24 tasks with
    // ids like "t hosts shapes float box"; every attempt died at `git worktree add`
    // ("not a valid branch name") and the check rounds burned the whole budget.
    fn task_id_must_be_a_safe_branch_name() {
        for bad in [
            "t hosts shapes float box",
            "a/b",
            "..",
            "-lead",
            "a b",
            "x".repeat(65).as_str(),
        ] {
            let d = tmpdir(&format!("cfg-badid-{}", bad.len()));
            wt(
                &d.join("tasks.json"),
                &format!(r#"{{ "tasks": [{{"id":"{bad}","title":"x","accept":"true"}}]}}"#),
            );
            wt(
                &d.join("workers.json"),
                r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
            );
            let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
            assert!(e.contains("task id"), "{bad:?}: {e}");
        }
        for good in [
            "FLOAT-BOX",
            "t-hosts-shapes-float-box",
            "a.b_c1",
            "X".repeat(64).as_str(),
        ] {
            assert!(valid_task_id(good), "{good}");
        }
    }

    #[test]
    // Unknown keys in tasks.json used to vanish silently: a task-level `max_attempts`
    // and a top-level `defaults` block looked like the real knobs and were never read
    // (the wo-finish relaunch deadlocked on exactly that). serde now names the key and
    // the error names the knob that is real.
    fn unknown_task_keys_are_rejected_with_the_real_knob_named() {
        let d = tmpdir("cfg-unknown");
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        wt(
            &d.join("tasks.json"),
            r#"{ "defaults": {"max_attempts": 6}, "tasks": [
                {"id":"A","title":"x","accept":"true"}] }"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("unknown field `defaults`"), "{e}");
        assert!(e.contains("workers.json `defaults.max_attempts`"), "{e}");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true","max_attempts":3}] }"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("unknown field `max_attempts`"), "{e}");
        assert!(e.contains("workers.json `defaults.max_attempts`"), "{e}");
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields#readonly-parses-and-validates
    fn readonly_with_accept_rejected() {
        let d = tmpdir("cfg-readonly");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","readonly":true,"accept":"true"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("readonly task cannot declare"), "{e}");
    }

    #[test]
    fn verify_without_gate_is_rejected() {
        let d = tmpdir("cfg-verify-nogate");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [ { "id": "A", "title": "t", "verify": true } ] }"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m" } ] }"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("verify task must declare an accept gate"), "{e}");
    }

    #[test]
    fn verify_plus_manual_is_rejected() {
        let d = tmpdir("cfg-verify-manual");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [ { "id": "A", "title": "t", "verify": true, "manual": true, "accept": "true" } ] }"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m" } ] }"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("verify task cannot be manual"), "{e}");
    }

    #[test]
    fn verify_plus_readonly_is_rejected() {
        let d = tmpdir("cfg-verify-readonly");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [ { "id": "A", "title": "t", "verify": true, "readonly": true, "accept": "true" } ] }"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m" } ] }"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("verify task cannot be readonly"), "{e}");
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields
    // spec: config/per-task-turn-cap-and-readonly-task-fields#per-task-max-turns-parses-and-validates
    fn task_max_turns_zero_rejected() {
        let d = tmpdir("cfg-maxturns");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","max_turns":0}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("max_turns must be >= 1"), "{e}");
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields#per-task-max-tokens-parses
    fn task_max_tokens_parses_and_defaults_to_none() {
        let d = tmpdir("cfg-maxtokens");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","scope":["a.txt"],"accept":"true","max_tokens":5000},
                {"id":"B","title":"y","scope":["b.txt"],"accept":"true"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let cfg = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        let a = cfg.tasks.iter().find(|t| t.id == "A").unwrap();
        let b = cfg.tasks.iter().find(|t| t.id == "B").unwrap();
        assert_eq!(a.max_tokens, Some(5000));
        assert_eq!(b.max_tokens, None, "absent max_tokens stays None");
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields#per-task-max-tokens-zero-is-a-no-op
    fn task_max_tokens_zero_is_no_op() {
        let d = tmpdir("cfg-maxtokens0");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","scope":["a.txt"],"accept":"true","max_tokens":0}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let cfg = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        let a = cfg.tasks.iter().find(|t| t.id == "A").unwrap();
        assert_eq!(a.max_tokens, Some(0), "explicit 0 loads as Some(0)");
        assert_eq!(cfg.workers.len(), 1);
    }

    #[test]
    fn dangling_dep_rejected() {
        let d = tmpdir("cfg-dangling");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","deps":["NOPE"],"accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            c.warnings.iter().any(|w| w.contains("NOPE")),
            "dangling dep should warn, not fail: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/gate-scope-mismatch-warning-at-validate-time
    // spec: config/gate-scope-mismatch-warning-at-validate-time#narrow-scope-with-workspace-gate-warns
    // spec: config/gate-scope-mismatch-warning-at-validate-time#unscoped-tasks-never-warn
    fn gate_scope_mismatch_warns_on_workspace_gate_with_narrow_scope() {
        let d = tmpdir("cfg-mismatch");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","scope":["core/crates/wo-wopi/**"],"accept":"cargo clippy --workspace --all-targets"},
                {"id":"B","title":"y","scope":[],"accept":"cargo clippy --workspace --all-targets"},
                {"id":"C","title":"z","scope":["**"],"accept":"cargo clippy --workspace --all-targets"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("task 'A'") && w.contains("--workspace gate")),
            "narrow scope + workspace gate should warn: {:?}",
            c.warnings
        );
        assert!(
            !c.warnings.iter().any(|w| w.contains("task 'B'")),
            "empty scope = any file, no mismatch: {:?}",
            c.warnings
        );
        assert!(
            !c.warnings.iter().any(|w| w.contains("task 'C'")),
            "** scope = whole repo, no mismatch: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/task-schema-loading#a-brace-in-a-plain-bash-accept-warns
    fn a_brace_in_a_plain_bash_accept_warns_and_still_loads() {
        // r1 SI-DOCS: four attempts burned on an accept carrying literal
        // `{ ... }` launcher-template tokens — substituted before the shell
        // ran it, the command became a syntax error and the gate failed with
        // NO output, so the typo stayed invisible. The warning must fire at
        // config load, name the task, and never block the load.
        let d = tmpdir("cfg-brace-accept");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"make docs && diff -r {{ target }} docs/"},
                {"id":"B","title":"y","accept":"awk '{print $1}' build.log | grep -c FAIL"},
                {"id":"C","title":"z","accept":"cargo test --quiet"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json"))
            .expect("a brace in an accept warns, it does not fail the load");
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("task 'A'") && w.contains("brace")),
            "the double-brace accept warns: {:?}",
            c.warnings
        );
        // A single brace (stray or inside a quoted awk program) warns too:
        // the launcher cannot tell a token from a typo.
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("task 'B'") && w.contains("brace")),
            "any brace in an accept warns: {:?}",
            c.warnings
        );
        assert!(
            !c.warnings.iter().any(|w| w.contains("task 'C'")),
            "a brace-free accept never warns: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/task-schema-loading#a-quiet-grep-gate-warns-about-silent-failure
    fn a_quiet_grep_gate_warns_about_silent_failure() {
        // `... | grep -q PATTERN` prints nothing when it rejects work: the
        // attempt dies as `(gate produced no output; exit N)` with the real
        // complaint swallowed by the pipe. Advisory only — the load succeeds
        // and the gate's verdict semantics are untouched.
        let d = tmpdir("cfg-quiet-grep");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"cargo test | grep -q ALL-PASS"},
                {"id":"B","title":"y","accept":"make lint --silent | grep -cE '^WARN'"},
                {"id":"C","title":"z","accept":"grep FAIL build.log"},
                {"id":"D","title":"w","accept":"cargo test 2>&1 | tail -5"},
                {"id":"E","title":"v","accept":"cat build.log | grep -q FAIL || echo build.log has failures >&2"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json"))
            .expect("a quiet-grep gate warns, it does not fail the load");
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("task 'A'") && w.contains("quiet grep")),
            "grep -q tail warns: {:?}",
            c.warnings
        );
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("task 'B'") && w.contains("quiet grep")),
            "grep -cE tail warns: {:?}",
            c.warnings
        );
        for silent_free in ["C", "D", "E"] {
            assert!(
                !c.warnings
                    .iter()
                    .any(|w| w.contains(&format!("task '{silent_free}'"))
                        && w.contains("quiet grep")),
                "task {silent_free} does not end in a quiet grep: {:?}",
                c.warnings
            );
        }
    }

    #[test]
    fn quiet_grep_tail_is_a_last_stage_scan() {
        // Direct edge cases of the advisory detector: quoted pipes, long
        // flags, non-grep last stages, a bare `grep -q` gate.
        assert!(quiet_grep_tail("grep -q PATTERN file"));
        assert!(quiet_grep_tail("make test | grep -q ALL-PASS"));
        assert!(quiet_grep_tail("make test|grep -qE PASS"));
        assert!(quiet_grep_tail("make test | grep --count OK"));
        assert!(quiet_grep_tail("make test | grep -rnq FAIL"));
        assert!(!quiet_grep_tail("make test | tail -5"));
        assert!(!quiet_grep_tail("grep FAIL build.log"));
        assert!(!quiet_grep_tail("cat log | grep -q FAIL || echo why >&2"));
        // A quoted `|` inside the pattern hides the last stage from the
        // lexical scan — a missed WARNING is the only cost.
        assert!(!quiet_grep_tail("grep -q 'a|b' file && make test"));
        // Task-less / empty accepts never warn.
        assert!(!quiet_grep_tail(""));
        assert!(!quiet_grep_tail("   "));
    }

    #[test]
    fn no_gate_and_not_manual_warns() {
        let d = tmpdir("cfg-nogate");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("gate will be skipped")),
            "gate-less task should warn, not fail: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/api-key-env-unset-warns-at-validate-time
    // world-office lesson (2026-11-23): a worker whose api_key_env names a
    // variable that is unset in the dispatch environment runs every attempt
    // keyless — the wo-port1000 loop burned its whole 1092-run budget that
    // way (`No API key found for openai.` on every agent, zero merges).
    // Detectable before dispatch, so flag it at validate time.
    fn api_key_env_unset_warns() {
        let d = tmpdir("cfg-keyset");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"litellm","model":"m","api_key_env":"AF_TEST_KEY_THAT_IS_UNSET_987654321"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            c.warnings
                .iter()
                .any(|w| w.contains("api_key_env") && w.contains("not set in this environment")),
            "unset api_key_env should warn at validate time: {:?}",
            c.warnings
        );
    }

    #[test]
    fn api_key_env_set_does_not_warn() {
        // Guard: a worker whose api_key_env is set in the environment must
        // NOT trigger the unset warning (as opposed to failing closed and
        // warning on every valid config).
        let d = tmpdir("cfg-keyset2");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        std::env::set_var("AF_TEST_KEY_SET_123456789", "sk-test");
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"litellm","model":"m","api_key_env":"AF_TEST_KEY_SET_123456789"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            !c.warnings
                .iter()
                .any(|w| w.contains("not set in this environment")),
            "set api_key_env should not warn: {:?}",
            c.warnings
        );
        std::env::remove_var("AF_TEST_KEY_SET_123456789");
    }

    #[test]
    // spec: config/worker-validation-warns-on-excluded-model-ids
    // spec: config/worker-validation-warns-on-excluded-model-ids#enabled-worker-on-an-excluded-model-warns
    // spec: config/worker-validation-warns-on-excluded-model-ids#prefixed-route-and-mixed-case-also-match
    // world-office: Kimi is operator-excluded (2026-11-24 directive) after
    // drift + mid-task crashes (OO 2.2/2.3, 2026-10-10) — docs/workers.md
    // and KNOWN_PROBLEM_MODELS. The warning exists so a stale familiar
    // workers.json surfaces at validate time instead of a campaign burning
    // its retry budget on it.
    // NOTE: tud/glm-5.2-awq is intentionally NOT here — its stalls are
    // backend self-saturation under parallel load, handled by defaulting it
    // to max_in_flight: 1 (CONDITIONAL in docs/workers.md), not exclusion.
    fn known_problem_model_warns_on_enabled_worker() {
        for model in ["tud/kimi-k2.6", "kimi"] {
            let d = tmpdir("cfg-badmodel");
            wt(
                &d.join("tasks.json"),
                r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
            );
            wt(
                &d.join("workers.json"),
                &format!(
                    r#"{{ "workers": [{{"name":"w1","provider":"litellm","model":"{model}"}}] }}"#
                ),
            );
            let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
            assert!(
                c.warnings.iter().any(|w| {
                    w.contains("excluded model list")
                        && w.contains("docs/workers.md")
                        && w.contains("w1")
                }),
                "excluded model '{model}' should warn: {:?}",
                c.warnings
            );
        }
    }

    #[test]
    // spec: config/worker-validation-warns-on-excluded-model-ids#prefixed-route-and-mixed-case-also-match
    fn known_problem_model_matches_case_insensitively() {
        let d = tmpdir("cfg-badmodel-case");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"litellm","model":"tud/Kimi-K2.6"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            c.warnings.iter().any(|w| w.contains("excluded model list")),
            "mixed-case Kimi route should warn: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/worker-validation-warns-on-excluded-model-ids#a-saturation-prone-model-is-not-excluded
    fn glm_52_awq_does_not_warn() {
        let d = tmpdir("cfg-awq");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"litellm","model":"tud/glm-5.2-awq","max_in_flight":1}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            !c.warnings.iter().any(|w| w.contains("excluded model list")),
            "awq is conditionally usable (serialized), not excluded: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/worker-validation-warns-on-excluded-model-ids#disabled-worker-on-an-excluded-model-does-not-warn
    fn known_problem_model_does_not_warn_when_disabled() {
        let d = tmpdir("cfg-badmodel-disabled");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"litellm","model":"tud/kimi-k2.6","enabled":false},{"name":"w2","provider":"litellm","model":"zai/glm-5.3-flash"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            !c.warnings.iter().any(|w| w.contains("excluded model list")),
            "disabled worker must not warn: {:?}",
            c.warnings
        );
    }

    #[test]
    // spec: config/worker-validation-warns-on-excluded-model-ids
    fn proven_worker_never_warns() {
        let d = tmpdir("cfg-goodmodel");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"litellm","model":"zai/glm-5.3-flash"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert!(
            !c.warnings.iter().any(|w| w.contains("excluded model list")),
            "proven model must never warn: {:?}",
            c.warnings
        );
    }

    #[test]
    fn priority_accepts_number_and_string() {
        let d = tmpdir("cfg-prio");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"a","priority":3,"accept":"true"},
                {"id":"B","title":"b","priority":"CRITICAL","accept":"true"},
                {"id":"C","title":"c","accept":"true"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let c = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        assert_eq!(c.by_id["A"].priority.rank(), 3);
        assert_eq!(c.by_id["B"].priority.rank(), 20);
        assert_eq!(c.by_id["C"].priority.rank(), 0);
    }

    #[test]
    fn zero_enabled_workers_rejected() {
        let d = tmpdir("cfg-noworkers");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","accept":"true"}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m","enabled":false}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("no enabled workers"), "{e}");
    }

    #[test]
    fn cycle_detected() {
        let d = tmpdir("cfg-cycle");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","deps":["B"],"accept":"true"},
                {"id":"B","deps":["A"],"accept":"true"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(e.contains("dependency cycle"), "{e}");
    }

    #[test]
    fn manual_task_without_gate_is_ok() {
        let d = tmpdir("cfg-manual");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [{"id":"A","title":"x","manual":true}]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
    }

    #[test]
    fn parse_gate_env_pairs() {
        let pairs = parse_gate_env("A=1 FOO=bar baz=hello world");
        assert_eq!(
            pairs,
            vec![
                ("A".to_string(), "1".to_string()),
                ("FOO".to_string(), "bar".to_string()),
                ("baz".to_string(), "hello".to_string())
            ]
        );
    }

    #[test]
    // spec: config/task-schema-loading#task-context-parses-as-a-string
    fn task_context_string_parses() {
        let d = tmpdir("cfg-ctx-str");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"true","context":"read docs/CONVENTIONS.md first"}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let cfg = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        let a = cfg.tasks.iter().find(|t| t.id == "A").unwrap();
        assert_eq!(
            a.context,
            Some(TaskContext::Text("read docs/CONVENTIONS.md first".into()))
        );
        assert_eq!(
            a.context.as_ref().unwrap().rendered(),
            "read docs/CONVENTIONS.md first"
        );
    }

    #[test]
    // spec: config/task-schema-loading#task-context-parses-as-an-array
    fn task_context_array_parses_and_joins() {
        let d = tmpdir("cfg-ctx-arr");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"true","context":["invariant: zero runtime deps","gate is replay-safe: keep it that way"]}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let cfg = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        let a = cfg.tasks.iter().find(|t| t.id == "A").unwrap();
        assert_eq!(
            a.context,
            Some(TaskContext::Lines(vec![
                "invariant: zero runtime deps".into(),
                "gate is replay-safe: keep it that way".into()
            ]))
        );
        assert_eq!(
            a.context.as_ref().unwrap().rendered(),
            "invariant: zero runtime deps\ngate is replay-safe: keep it that way"
        );
    }

    #[test]
    // spec: config/task-schema-loading#empty-or-absent-context-is-a-no-op
    fn task_context_empty_absent_and_null_is_none() {
        let d = tmpdir("cfg-ctx-none");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"true"},
                {"id":"B","title":"y","accept":"true","context":""},
                {"id":"C","title":"z","accept":"true","context":[]},
                {"id":"D","title":"w","accept":"true","context":null}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let cfg = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap();
        for t in &cfg.tasks {
            assert_eq!(
                t.context, None,
                "task {} should normalize to no context",
                t.id
            );
        }
    }

    #[test]
    fn task_context_serialize_round_trips_the_json_shape() {
        // The manual Serialize impl must reproduce what the operator wrote
        // (string vs array), never the enum-variant encoding. Round-trip
        // through the LOADER's field deserializer closes the loop (the
        // field deserializer owns parsing, not the type itself).
        assert_eq!(
            serde_json::to_string(&TaskContext::Text("hi".into())).unwrap(),
            r#""hi""#
        );
        assert_eq!(
            serde_json::to_string(&TaskContext::Lines(vec!["a".into(), "b".into()])).unwrap(),
            r#"["a","b"]"#
        );
        let json = r#"{"context":"round"}"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let ctx_json = serde_json::to_string(&v["context"]).unwrap();
        let mut d = serde_json::Deserializer::from_str(&ctx_json);
        let de: Option<TaskContext> = de_opt_task_context(&mut d).unwrap();
        assert_eq!(de, Some(TaskContext::Text("round".into())));
    }

    #[test]
    fn task_context_wrong_type_is_rejected() {
        let d = tmpdir("cfg-ctx-bad");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"true","context":{"a":1}}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(
            e.contains("task context must be a string or an array of strings"),
            "unexpected error: {e}"
        );
    }

    #[test]
    fn task_context_array_with_non_string_entry_is_rejected() {
        let d = tmpdir("cfg-ctx-nonstr");
        wt(
            &d.join("tasks.json"),
            r#"{ "tasks": [
                {"id":"A","title":"x","accept":"true","context":["ok", 42]}
            ]}"#,
        );
        wt(
            &d.join("workers.json"),
            r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        );
        let e = load(&d.join("tasks.json"), &d.join("workers.json")).unwrap_err();
        assert!(
            e.contains("context array entries must be strings"),
            "unexpected error: {e}"
        );
    }

    #[test]
    // spec: config/environment-overrides#prompt-template-is-selectable-per-campaign
    fn prompt_file_override_prefers_af_then_legacy_then_default() {
        // Injected lookup — no process-global mutation, race-free (the same
        // pattern as `env_fallback_prefers_af_then_legacy`).
        let both = |name: &str| -> Option<String> {
            match name {
                "AF_PROMPT_FILE" => Some("/srv/wo/template.md".into()),
                "TF_PROMPT_FILE" => Some("/legacy.md".into()),
                _ => None,
            }
        };
        assert_eq!(
            prompt_file_override(&both),
            PathBuf::from("/srv/wo/template.md"),
            "AF_* wins when both are set"
        );
        let legacy = |name: &str| -> Option<String> {
            match name {
                "TF_PROMPT_FILE" => Some("/legacy.md".into()),
                _ => None,
            }
        };
        assert_eq!(
            prompt_file_override(&legacy),
            PathBuf::from("/legacy.md"),
            "legacy TF_* answers when AF_* is absent"
        );
        let none = |_: &str| None;
        assert_eq!(
            prompt_file_override(&none),
            PathBuf::from("prompts/worker.md"),
            "default when unset"
        );
    }
    // r1 config audit (finding 1): the three `defaults` knobs whose zero
    // value silently guarantees a campaign that can never succeed must be
    // rejected at load, naming the field — the same shape as the per-task
    // zero guards in `validate`.
    #[test]
    fn zero_defaults_are_rejected_naming_the_field() {
        let with = |d: &str| {
            format!(
                r#"{{ "defaults": {{ {d} }}, "workers": [{{"name":"w1","provider":"p","model":"m","enabled":true,"cli":"pi"}}] }}"#
            )
        };
        let err = load_workers_str(&with(r#""max_attempts": 0"#)).unwrap_err();
        assert!(err.contains("max_attempts"), "unexpected error: {err}");
        let err = load_workers_str(&with(r#""agent_timeout_s": 0"#)).unwrap_err();
        assert!(err.contains("agent_timeout_s"), "unexpected error: {err}");
        let err = load_workers_str(&with(r#""accept_timeout_s": 0"#)).unwrap_err();
        assert!(err.contains("accept_timeout_s"), "unexpected error: {err}");
        // Positive values still load, and absent knobs keep their defaults.
        let cfg = load_workers_str(&with(
            r#""max_attempts": 1, "agent_timeout_s": 60, "accept_timeout_s": 10"#,
        ))
        .expect("positive defaults must load");
        assert_eq!(cfg.defaults.max_attempts, 1);
        assert_eq!(cfg.defaults.agent_timeout_s, 60);
        assert_eq!(cfg.defaults.accept_timeout_s, 10);
        assert!(load_workers_str(&with(r#""retry_delay_s": 0"#)).is_ok());
    }

    // The file path (`load`) runs the same guard, not just the test seam.
    #[test]
    fn zero_default_max_attempts_is_rejected_through_load() {
        let d = tmpdir("zero-defaults");
        let tp = d.join("tasks.json");
        let wp = d.join("workers.json");
        wt(&tp, r#"{"tasks":[{"id":"A","accept":"exit 0"}]}"#);
        wt(
            &wp,
            r#"{"defaults":{"max_attempts":0},"workers":[{"name":"w1","provider":"p","model":"m","enabled":true,"cli":"pi"}]}"#,
        );
        let err = load(&tp, &wp).unwrap_err();
        assert!(err.contains("max_attempts"), "unexpected error: {err}");
    }
}

#[cfg(test)]
mod repo_tests {
    use super::*;
    use std::ops::Deref;
    use std::path::PathBuf;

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

        pub fn path(&self) -> &Path {
            &self.path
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

    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn missing_repos_json_is_single_repo_mode() {
        let d = std::env::temp_dir().join(format!("af-repos-{}", std::process::id()));
        let _guard = TmpDirGuard::new(d);
        let map = load_repos(&_guard.path().join("config").join("repos.json")).unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn relative_repo_paths_resolve_against_the_file() {
        let base = std::env::temp_dir().join(format!("af-repos-rel-{}", std::process::id()));
        let _guard = TmpDirGuard::new(base);
        let base = _guard.path();
        // Absolute paths pass through on both platforms.
        let abs = if cfg!(windows) {
            "C:/abs/path"
        } else {
            "/abs/path"
        };
        let body =
            format!(r#"{{"repos": {{"main": "..", "docs": "../docs-site", "abs": "{abs}"}}}}"#);
        let p = write(&base.join("config"), "repos.json", &body);
        let map = load_repos(&p).unwrap();
        assert_eq!(map["main"], base);
        assert_eq!(map["docs"], base.join("docs-site"));
        assert_eq!(map["abs"], PathBuf::from(abs));
    }

    // spec: config/optional-repos-json-defines-named-repositories#an-object-entry-pins-the-base-branch
    #[test]
    fn an_object_entry_pins_the_base_branch() {
        let base = std::env::temp_dir().join(format!("af-repos-pin-{}", std::process::id()));
        let _guard = TmpDirGuard::new(base);
        let base = _guard.path();
        let p = write(
            &base.join("config"),
            "repos.json",
            r#"{"repos": {"site": {"path": "../site", "branch": "main"}}}"#,
        );
        let repos = parse_repos(&p).unwrap();
        assert_eq!(repos.paths["site"], base.join("site"));
        assert_eq!(repos.branches["site"], "main");
        // A pinned repo and an unpinned one coexist; `Config::repo_branch`
        // answers
        // per repository exactly like `repo_dir_for` answers paths, against
        // the campaign's tasks file (the sibling repos.json is the one read).
        let p2 = write(
            &base.join("config2"),
            "repos.json",
            r#"{"repos": {"site": {"path": "../site", "branch": "main"}, "docs": "../docs"}}"#,
        );
        let repos = parse_repos(&p2).unwrap();
        assert_eq!(repos.branches.len(), 1, "string entries pin nothing");
        // The per-repository lookup answers off the Config the campaign
        // loaded (the sibling repos.json is read once at load), exactly like
        // `repo_dir_for` answers paths.
        let cfg = Config {
            repo_branches: repos.branches,
            ..Default::default()
        };
        assert_eq!(cfg.repo_branch("site").as_deref(), Some("main"));
        assert_eq!(cfg.repo_branch("docs"), None);
        assert_eq!(cfg.repo_branch(""), None, "default repo unpinned");
    }

    // spec: config/optional-repos-json-defines-named-repositories
    // A malformed repos.json is a LOAD error: `load_full` refuses the
    // campaign (the operator's typo surfaces at startup, not at the first
    // dispatch). A missing repos.json still loads as single-repo mode.
    #[test]
    fn load_full_populates_pins_and_refuses_a_malformed_file() {
        let base = std::env::temp_dir().join(format!("af-repos-load-{}", std::process::id()));
        let _guard = TmpDirGuard::new(base);
        let base = _guard.path();
        let config = base.join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("tasks.json"),
            r#"{"tasks": [{"id":"A","title":"t","accept":"true"}]}"#,
        )
        .unwrap();
        std::fs::write(
            config.join("workers.json"),
            r#"{"workers": [{"name":"w1","provider":"p","model":"m"}]}"#,
        )
        .unwrap();
        // Missing repos.json: loads, pins nothing.
        let cfg = load_full(
            &config.join("tasks.json"),
            &config.join("workers.json"),
            None,
        )
        .unwrap();
        assert!(
            cfg.repo_branches.is_empty(),
            "single-repo mode pins nothing"
        );
        // Object entry: the pin rides the Config.
        std::fs::write(
            config.join("repos.json"),
            r#"{"repos": {"site": {"path": "../site", "branch": "main"}}}"#,
        )
        .unwrap();
        let cfg = load_full(
            &config.join("tasks.json"),
            &config.join("workers.json"),
            None,
        )
        .unwrap();
        assert_eq!(cfg.repo_branch("site").as_deref(), Some("main"));
        // Malformed repos.json: the load fails.
        std::fs::write(
            config.join("repos.json"),
            r#"{"repos": {"site": {"path": "../site", "branch": main}}}"#,
        )
        .unwrap();
        assert!(
            load_full(
                &config.join("tasks.json"),
                &config.join("workers.json"),
                None
            )
            .is_err(),
            "a malformed repos.json is a config error"
        );
    }

    // spec: config/optional-repos-json-defines-named-repositories#a-malformed-object-entry-is-a-config-error
    #[test]
    fn a_malformed_object_entry_is_a_config_error() {
        let base = std::env::temp_dir().join(format!("af-repos-bad-{}", std::process::id()));
        let _guard = TmpDirGuard::new(base);
        let base = _guard.path();
        // An unknown key is rejected, naming the repository AND the key.
        let p = write(
            &base.join("a"),
            "repos.json",
            r#"{"repos": {"site": {"path": "../site", "branch": "main", "extra": 1}}}"#,
        );
        let err = parse_repos(&p).unwrap_err();
        assert!(
            err.contains("site") && err.contains("extra"),
            "error names repo and key: {err}"
        );
        // A missing `path` is rejected too.
        let p = write(
            &base.join("b"),
            "repos.json",
            r#"{"repos": {"site": {"branch": "main"}}}"#,
        );
        let err = parse_repos(&p).unwrap_err();
        assert!(
            err.contains("site") && err.contains("path"),
            "error names repo and key: {err}"
        );
        // A non-string value is rejected, naming the offending key.
        let p = write(
            &base.join("c"),
            "repos.json",
            r#"{"repos": {"site": {"path": "../site", "branch": 3}}}"#,
        );
        let err = parse_repos(&p).unwrap_err();
        assert!(
            err.contains("site") && err.contains("branch"),
            "error names repo and key: {err}"
        );
        // A scalar entry is neither form.
        let p = write(&base.join("d"), "repos.json", r#"{"repos": {"site": 3}}"#);
        assert!(parse_repos(&p).is_err(), "scalar entry is an error");
    }

    // spec: config/optional-repos-json-defines-named-repositories#string-entries-are-unchanged
    #[test]
    fn string_entries_are_unchanged_and_pin_nothing() {
        let base = std::env::temp_dir().join(format!("af-repos-str-{}", std::process::id()));
        let _guard = TmpDirGuard::new(base);
        let base = _guard.path();
        let p = write(
            &base.join("config"),
            "repos.json",
            r#"{"repos": {"main": "..", "docs": "../docs-site"}}"#,
        );
        let repos = parse_repos(&p).unwrap();
        assert_eq!(repos.paths["docs"], base.join("docs-site"));
        assert!(
            repos.branches.is_empty(),
            "the string form pins nothing: {:?}",
            repos.branches
        );
        // load_repos keeps its shape for existing callers.
        let map = load_repos(&p).unwrap();
        assert_eq!(map["main"], base);
    }

    #[test]
    fn repo_dir_for_resolution_matrix() {
        let default = PathBuf::from("/default/repo");
        let mut cfg = Config {
            tasks: vec![],
            workers: vec![],
            defaults: WorkerDefaults::default(),
            by_id: HashMap::new(),
            repos: BTreeMap::new(),
            repo_branches: BTreeMap::new(),
            module_map: None,
            warnings: vec![],
            goal: None,
            decisions: None,
        };
        let mk = |repo: &str| Task {
            id: "t".into(),
            title: "t".into(),
            repo: repo.into(),
            ..Default::default()
        };
        // No repos.json: "" and "main" → default; unknown → default.
        assert_eq!(cfg.repo_dir_for(&mk(""), &default), default);
        assert_eq!(cfg.repo_dir_for(&mk("main"), &default), default);
        assert_eq!(cfg.repo_dir_for(&mk("docs"), &default), default);
        // With repos.json: named + "main" resolve; "" stays default.
        cfg.repos.insert("main".into(), PathBuf::from("/r/main"));
        cfg.repos.insert("docs".into(), PathBuf::from("/r/docs"));
        assert_eq!(
            cfg.repo_dir_for(&mk("main"), &default),
            PathBuf::from("/r/main")
        );
        assert_eq!(
            cfg.repo_dir_for(&mk("docs"), &default),
            PathBuf::from("/r/docs")
        );
        assert_eq!(cfg.repo_dir_for(&mk(""), &default), default);
    }

    #[test]
    fn repo_warnings_flag_unknown_but_not_main_or_empty() {
        let default = PathBuf::from("/default/repo");
        let mut cfg = Config {
            tasks: vec![
                Task {
                    id: "a".into(),
                    title: "a".into(),
                    repo: "".into(),
                    ..Default::default()
                },
                Task {
                    id: "b".into(),
                    title: "b".into(),
                    repo: "main".into(),
                    ..Default::default()
                },
                Task {
                    id: "c".into(),
                    title: "c".into(),
                    repo: "docs".into(),
                    ..Default::default()
                },
            ],
            workers: vec![],
            defaults: WorkerDefaults::default(),
            by_id: HashMap::new(),
            repos: BTreeMap::new(),
            repo_branches: BTreeMap::new(),
            module_map: None,
            warnings: vec![],
            goal: None,
            decisions: None,
        };
        cfg.by_id = cfg
            .tasks
            .iter()
            .map(|t| (t.id.clone(), t.clone()))
            .collect();
        let w = cfg.repo_warnings(&default);
        assert_eq!(w.len(), 1, "only 'docs' warns: {w:?}");
        assert!(w[0].contains("task 'c'") && w[0].contains("docs"));
    }

    fn cascade_task(id: &str) -> Task {
        Task {
            id: id.into(),
            cascade: Some(vec!["cheap".into(), "pro".into()]),
            ..Default::default()
        }
    }

    fn named_worker(name: &str) -> Worker {
        Worker {
            name: name.into(),
            provider: "openai".into(),
            model: format!("model-{name}"),
            ..Default::default()
        }
    }

    #[test]
    fn cascade_validation_accepts_matching_workers() {
        let tasks = vec![cascade_task("T1")];
        let workers = vec![named_worker("cheap"), named_worker("pro")];
        let warnings = validate(&tasks, &workers).unwrap();
        assert!(
            !warnings.iter().any(|w| w.contains("cascade")),
            "no cascade warnings: {warnings:?}"
        );
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields#cascade-must-name-real-workers
    fn cascade_validation_rejects_unknown_worker() {
        let tasks = vec![cascade_task("T1")];
        let err = validate(&tasks, &[named_worker("cheap")]).unwrap_err();
        assert!(
            err.contains("cascade names worker 'pro'") && err.contains("not in workers.json"),
            "unexpected error: {err}"
        );
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields#cascade-entries-must-be-unique
    fn cascade_validation_rejects_duplicate_entries() {
        let mut t = cascade_task("T1");
        t.cascade = Some(vec!["cheap".into(), "cheap".into()]);
        let err = validate(&[t], &[named_worker("cheap"), named_worker("pro")]).unwrap_err();
        assert!(
            err.contains("cascade lists worker 'cheap' more than once"),
            "unexpected error: {err}"
        );
    }

    fn priced_worker(name: &str, price: f64) -> Worker {
        Worker {
            price_per_mtok_usd: Some(price),
            ..named_worker(name)
        }
    }

    // zai-quota policy: the cascade order is af's, not the author's — an
    // expensive-first list is silently reordered cheapest-first and warns.
    #[test]
    fn cascade_reordered_cheapest_first_with_warning() {
        let mut t = cascade_task("T1");
        t.cascade = Some(vec!["pro".into(), "cheap".into()]);
        let workers = vec![
            priced_worker("cheap", 0.000_35),
            priced_worker("pro", 0.003),
        ];
        let mut tasks = vec![t];
        let notes = normalize_cascade_costs(&mut tasks, &workers);
        assert_eq!(
            tasks[0].cascade.as_deref(),
            Some(["cheap".to_string(), "pro".to_string()].as_slice())
        );
        assert!(
            notes.len() == 1 && notes[0].contains("reordered cheapest-first: cheap -> pro"),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn cascade_already_cheapest_first_is_untouched() {
        let t = cascade_task("T1");
        let workers = vec![
            priced_worker("cheap", 0.000_35),
            priced_worker("pro", 0.003),
        ];
        let mut tasks = vec![t.clone()];
        assert!(normalize_cascade_costs(&mut tasks, &workers).is_empty());
        assert_eq!(tasks[0].cascade, t.cascade);
    }

    // No declared price = not provably cheap: ranks after every priced
    // worker, author order preserved among unpriced workers themselves.
    #[test]
    fn cascade_unpriced_workers_rank_last_keeps_their_author_order() {
        let mut t = cascade_task("T1");
        t.cascade = Some(vec!["m1".into(), "pro".into(), "m2".into(), "cheap".into()]);
        let workers = vec![
            named_worker("m1"),
            named_worker("m2"),
            priced_worker("cheap", 0.000_35),
            priced_worker("pro", 0.003),
        ];
        let mut tasks = vec![t];
        normalize_cascade_costs(&mut tasks, &workers);
        assert_eq!(
            tasks[0].cascade.as_deref(),
            Some(
                ["cheap", "pro", "m1", "m2"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );
    }

    // Price ties keep author order (stable sort).
    #[test]
    fn cascade_price_ties_keep_author_order() {
        let mut t = cascade_task("T1");
        t.cascade = Some(vec!["b".into(), "a".into()]);
        let workers = vec![priced_worker("a", 0.001), priced_worker("b", 0.001)];
        let mut tasks = vec![t];
        normalize_cascade_costs(&mut tasks, &workers);
        assert_eq!(
            tasks[0].cascade.as_deref(),
            Some(["b".to_string(), "a".to_string()].as_slice())
        );
    }

    #[test]
    // spec: config/per-task-turn-cap-and-readonly-task-fields#empty-cascade-is-rejected
    fn cascade_validation_rejects_empty_array() {
        let t = Task {
            id: "T1".into(),
            cascade: Some(vec![]),
            ..Default::default()
        };
        let err = validate(&[t], &[]).unwrap_err();
        assert!(
            err.contains("cascade is an empty array"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn cascade_validation_ignores_disabled_first_rung() {
        let mut cheap = named_worker("cheap");
        cheap.enabled = false;
        let tasks = vec![cascade_task("T1")];
        let workers = vec![cheap, named_worker("pro")];
        let warnings = validate(&tasks, &workers).unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("cascade starts with 'cheap'") && w.contains("disabled")),
            "warning expected: {warnings:?}"
        );
    }
}
