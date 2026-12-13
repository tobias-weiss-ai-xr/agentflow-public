//! Execute: one task attempt — worktree → prompt → agent → gate → merge
//! (spec: lifecycle). Retries & status transitions are decided by the run
//! loop (`run.rs`); this module performs a single attempt and reports the
//! outcome.

use crate::config::{Config, Settings, Worker};
use crate::state::{now_ts, AttemptPhase, ContractVerdict, GateProof, ParkedMerge, Receipt, Store};
use crate::subprocess::CmdOut;
use crate::{gate, version, worktree};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Merged,
    Verified,
    Failed(String),
    /// The gate passed but the merge was refused for a NON-conflict reason
    /// (spec: worktree/a-blocked-merge-parks-the-attempt): the attempt is
    /// PARKED, not judged — no receipt, no attempt spent, branch + worktree
    /// kept — and the loop retries ONLY the merge. The payload is the merge
    /// error (git's own message where there is one).
    MergeBlocked(String),
}

/// Provenance of ONE attempt, captured where each event happens inside
/// `execute_attempt` and attached to the attempt's receipt by `execute_task`
/// (spec: state/receipt-provenance). Every field starts `None`: the receipt
/// stays honest about what never happened (no attempt branch, no gate run,
/// no merge).
#[derive(Default)]
struct AttemptProvenance {
    /// The merge-target commit the attempt branch was cut from (merge base,
    /// taken before the merge).
    base_commit: Option<String>,
    /// Proof of the acceptance-gate run, when a gate ran at all.
    gate: Option<GateProof>,
    /// The merge commit `worktree::merge` created — merged attempts only.
    commit: Option<String>,
}

#[derive(Clone)]
pub struct ExecCtx {
    pub cfg: Config,
    pub st: Settings,
    pub store: Store,
    pub merge_locks: worktree::MergeLocks,
    /// One gate verdict per (task, commit) per run (spec:
    /// lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run). The
    /// pre-dispatch reuse path RECORDS what the gate answered; this attempt
    /// path CONSULTS before it gates, so a commit already judged this run is
    /// not judged twice.
    pub gate_verdicts: crate::run::gate_verdicts::GateVerdictsRef,
}

/// System env keys the agent child needs to function (PATH, temp dirs, OS
/// loader bits). Everything else in the orchestrator env is withheld.
const AGENT_ENV_BASE: &[&str] = &[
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
    // Commit identity for the agent's own git commits (standard git env).
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    // llvm-cov (coverage-gate.sh) sets this so the instrumented test process
    // writes its .profraw to the coverage output dir. It must reach the agent
    // child too: an instrumented stub that loses it falls back to writing
    // `default_*.profraw` into its current directory — the WORKTREE — which
    // becomes an uncommitted edit the orchestrator (correctly) commits and the
    // scope check rightly flags. Inheritance (the `%p` per-pid pattern) keeps
    // coverage out of the worktree without concurrent-writer collisions.
    "LLVM_PROFILE_FILE",
];

/// Sandbox policy for the agent child (ADR-10): env allowlist that exposes
/// ONLY this worker's `api_key_env` (+ optional passthrough), plus git
/// hygiene pairs (no credential prompts/helpers). `lookup` abstracts env
/// access for testing.
pub fn agent_env(
    worker: &Worker,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> (Vec<(&'static str, &'static str)>, Vec<String>) {
    let mut allow: Vec<String> = AGENT_ENV_BASE.iter().map(|&s| s.to_string()).collect();
    if let Some(k) = &worker.api_key_env {
        allow.push(k.clone());
    }
    if let Some(p) = crate::config::env_fallback("AF_AGENT_ENV_PASSTHROUGH", lookup) {
        for k in p.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            allow.push(k.to_string());
        }
    }
    // Performance: use &'static str to avoid String allocations for git hygiene pairs
    let pairs = vec![
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "credential.helper"),
        ("GIT_CONFIG_VALUE_0", ""),
    ];
    (pairs, allow)
}

/// The per-attempt scratch home for an agent's tool calls (spec:
/// lifecycle/agent-homes-are-per-attempt-scratch).
///
/// The env allowlist withholds ENVIRONMENT VARIABLES; it does not withhold the
/// FILESYSTEM. An allowlisted `HOME` that pointed at the orchestrator's real
/// home would hand an untrusted agent its SSH keys, cloud credentials, shell
/// history and every other campaign's state — the scope check guards writes
/// inside the worktree, not reads outside it. Pointing `HOME` at a per-attempt
/// scratch directory under the state dir closes that: the agent's `$HOME` is
/// its own, and the real home is outside its view.
///
/// This is the local equivalent of the discipline a remote-agent wrapper
/// applies with `env -i` plus a clean per-host `HOME`. `AF_AGENT_HOME=
/// orchestrator` opts out for the rare worker that genuinely needs the
/// operator's credentials; the opt-out is logged on every attempt that uses it.
///
/// Returns the `HOME` pair to inject, or `None` when the opt-out is in effect
/// (the orchestrator's real HOME then flows through the allowlist unchanged).
pub fn agent_home(st: &Settings, task_id: &str, attempt: u32) -> Option<(String, String)> {
    if crate::config::env_fallback("AF_AGENT_HOME", &|k| std::env::var(k).ok())
        .is_some_and(|v| v == "orchestrator")
    {
        eprintln!("  ⚠ {task_id}: AF_AGENT_HOME=orchestrator — the agent sees the orchestrator's real home (opt-out logged)");
        return None;
    }
    let dir = st
        .state_dir
        .join("homes")
        .join(format!("{task_id}-{attempt}"));
    // Best-effort: a home that cannot be created is worse than none, but the
    // attempt must not fail over it — fall back to the scratch path anyway and
    // let the agent's own tools report the missing directory.
    let _ = std::fs::create_dir_all(&dir);
    Some(("HOME".to_string(), dir.to_string_lossy().into_owned()))
}

/// Remove a per-attempt scratch home (spec:
/// lifecycle/agent-homes-are-per-attempt-scratch). Best-effort, like the
/// worktree cleanup it rides with.
pub fn remove_agent_home(st: &Settings, task_id: &str, attempt: u32) {
    let _ = std::fs::remove_dir_all(
        st.state_dir
            .join("homes")
            .join(format!("{task_id}-{attempt}")),
    );
}

/// Execute a single task attempt: create worktree, spawn agent, run gate, merge or archive.
///
/// This is the top-level entry point for task execution. It implements the full
/// effect sandwich (pi-durable) with durable checkpoints at each boundary:
///
/// 1. **Spawned**: worktree created, agent about to spawn
/// 2. **AgentDone**: agent exited 0, changes committed to attempt branch
/// 3. **GatePassed**: acceptance gate passed
///
/// On success: work is merged to base branch.
/// On failure: work is archived (never destroyed) and can be recovered.
///
/// The function returns:
/// - `Outcome::Merged` on gate pass + successful merge
/// - `Outcome::Failed(reason)` on any failure (scope, gate, merge, timeout, etc.)
/// - `Outcome::MergeBlocked(reason)` when the gate passed but the merge was
///   refused for a non-conflict reason: the attempt parks (no receipt, no
///   attempt spent, branch + worktree kept) and only the merge is retried
///   (spec: worktree/a-blocked-merge-parks-the-attempt)
///
/// Map an `Outcome` to its persisted receipt string. `MergeBlocked` never
/// reaches a receipt — `execute_task` writes NO receipt for it (nothing was
/// judged) — the arm exists for exhaustiveness only.
fn outcome_name(o: &Outcome) -> &'static str {
    match o {
        Outcome::Merged => "merged",
        Outcome::Verified => "verified",
        Outcome::Failed(_) => "failed",
        Outcome::MergeBlocked(_) => "merge_blocked",
    }
}

/// Classify a failed attempt's reason into a failure class, so receipts can
/// distinguish "the worker was wrong" (`agent`) from "the infrastructure
/// failed" (`infra`). Every failure reason agentflow produces has a
/// controlled prefix; the classification matches those signals. `Some("infra")`
/// for a harness/transport/environment/budget wall (provider error, timeout,
/// stall, missing binary, kill, git/io error, harness failure incl. turn cap);
/// `Some("agent")` for everything else where the work itself was judged
/// wrong or missing (non-zero exit, gate failure, scope violation, zero
/// commits, merge verification failure). `None` for a non-failure (the
/// caller passes only failed reasons).
///
/// This is the single source of truth: `execute_task` classifies the
/// persisted receipt, and `reap` classifies the LIVE router update from the
/// same reason string with the same function, so replay and runtime always
/// agree.
pub fn classify_failure(error: &str) -> &'static str {
    // TIER 2 first: an acceptance-gate failure is judged by the GATE'S OWN
    // evidence, never by the 22 signals below. See `gate_infra_failure`.
    if let Some(class) = gate_infra_failure(error) {
        return class;
    }
    let e = error.to_ascii_lowercase();
    const INFRA: [&str; 22] = [
        "worktree",   // `worktree add failed`: the environment broke before the agent started
        "harness",    // native harness failures incl. `turn cap`, provider error, `stop=Timeout`
        "timeout",    // total agent timeout
        "stall",      // stall watchdog
        "missing",    // binary not found
        "kill",       // killed by us / orchestration
        "cannot",     // git/io errors: cannot write prompt, cannot commit, cannot compute diff
        "provider",   // explicit provider errors
        "connection", // transport
        // Transport vocabulary CLI agents print on the way down (long-running campaign
        // receipt forensics, 2026-11-24: `Request was aborted` alone was 160
        // of 167 "agent" failures). Only reachable once the agent's last
        // output line is on the reason — see `last_output_line`.
        "aborted",
        "empty response",
        "rate limit",
        "429",
        "503",
        "overloaded",
        "socket",
        "eof",
        "reset by peer",
        "dns",
        "no output", // silent death: nothing on either pipe
        // Credential/config faults the CLI reports as a plain message and
        // exits 1: the 164-death incident was literally
        // `No API key found for openai.` — classified "agent" for a day.
        "api key",
        "not found for provider",
    ];
    for sig in INFRA {
        if e.contains(sig) {
            return "infra";
        }
    }
    "agent"
}

/// The prefix every acceptance-gate failure carries.
const GATE_PREFIX: &str = "acceptance gate failed";

/// Signals that the GATE ITSELF could not evaluate the work — as opposed to
/// the gate having run and REJECTED it. Short and explicit on purpose: a long
/// list would start matching the work's own compile errors, which is exactly
/// the bug this replaces (af-evidence ISSUE-4 flipped a real verdict to
/// `infra` because the gate's tail contained `cannot`, and ISSUE-5B stayed
/// `agent` because its gate died on `StorageFull`).
const GATE_INFRA: [&str; 4] = [
    "no space left on device",
    "storagefull",
    "os error 28",
    "command not found",
];

/// Classify an acceptance-gate failure by the gate's OWN evidence.
///
/// `Some("infra")` when the gate could not evaluate the work at all:
///
/// * its output tail names a host fault ([`GATE_INFRA`]);
/// * its exit status is one the GATE BINARY could not produce by rejecting
///   work — 126 (not executable), 127 (not found) or 128+ (killed by a
///   signal, or a git-style fatal);
/// * it has NO exit status at all: the accept timeout killed it, which the
///   reason renders as `exit -`.
///
/// `Some("agent")` when the gate ran and produced a verdict — including the
/// silent case `(gate produced no output; exit 1)`: a chain of `grep -q`
/// behaves exactly so, and a quiet failing grep IS that marker. That was
/// af-evidence EV-5-DOCS, where five attempts were lost to an
/// undiagnosable rejection that was in fact a real verdict.
///
/// `None` for anything that is not a gate failure, so the caller falls
/// through to the signal table.
pub fn gate_infra_failure(error: &str) -> Option<&'static str> {
    let rest = error.strip_prefix(GATE_PREFIX)?;
    // "acceptance gate failed (exit N): <body>" — parse the status, then the
    // body. A missing or unparsable status is the timeout's `exit -`.
    let Some(open) = rest.find('(') else {
        return Some("agent");
    };
    let Some(close) = rest.find(')') else {
        return Some("agent");
    };
    let status = &rest[open + 1..close];
    let body = rest[close + 1..].trim_start();
    let code: Option<i32> = status.trim().strip_prefix("exit ")?.trim().parse().ok();
    // No exit status at all: killed by the accept timeout, never a verdict.
    let Some(code) = code else {
        return Some("infra");
    };
    if code == 126 || code == 127 || code >= 128 {
        return Some("infra");
    }
    let lower = body.to_ascii_lowercase();
    if GATE_INFRA.iter().any(|sig| lower.contains(sig)) {
        return Some("infra");
    }
    // The gate ran with an ordinary status: whatever it printed is a verdict.
    Some("agent")
}

/// Whether a failed attempt's reason says the gate could not EVALUATE the
/// work (as opposed to rejecting it). Used where a verdict must not be spent:
/// the pre-dispatch fallback and the retry-budget credit.
pub fn gate_infra_failure_or_none(error: &str) -> bool {
    gate_infra_failure(error) == Some("infra")
}

/// The agent's own diagnosis: the LAST non-empty line of its combined
/// output, ANSI escapes stripped, capped at 160 chars. `None` when the agent
/// wrote nothing (the caller names the silent death instead). This is what
/// makes a CLI transport abort classifiable — the exit wrapper says only
/// `NonZero (code 1)`; the agent says `Request was aborted`.
pub fn last_output_line(out: &CmdOut) -> Option<String> {
    let strip = |s: &str| -> String {
        // ponytail: CSI sequences only (ESC [ ... final-byte); enough for
        // colour codes, which is all agents emit on a crash line.
        let mut it = s.chars().peekable();
        let mut o = String::new();
        while let Some(c) = it.next() {
            if c == '\u{1b}' && it.peek() == Some(&'[') {
                it.next();
                for f in it.by_ref() {
                    if f.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                o.push(c);
            }
        }
        o
    };
    let combined = out.combined();
    let lines: Vec<&str> = combined
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // Prefer the FIRST line that names a cause over the literal last line:
    // CLIs follow the cause (`No API key found for openai.`) with remediation
    // hints (`Use /login … API key … <docs path>`); the cause comes first.
    lines
        .iter()
        .find(|l| classify_failure(l) == "infra")
        .or_else(|| lines.last())
        .map(|l| strip(l).chars().take(160).collect())
}

/// Truncate a gate-failure reason to the TAIL of the gate's combined
/// output (last ≤200 chars, on line boundaries) so retry prompts and
/// `af status` show why the gate rejected the work, not the banner's
/// first line. Returns `None` for non-gate errors (the caller keeps the
/// first-line rule).
///
/// The `; work kept on branch <name>` suffix appended by
/// `preserve_and_note` is retry metadata, not gate output — it is stripped
/// before the tail is taken. When the gate wrote nothing, the marker
/// `(gate produced no output; exit N)` replaces the empty body.
fn gate_error_tail(error: &str) -> Option<String> {
    const PREFIX: &str = "acceptance gate failed";
    if !error.starts_with(PREFIX) {
        return None;
    }
    // Parse "acceptance gate failed (exit N): <body>"
    let rest = &error[PREFIX.len()..]; // " (exit N): <body>"
    let exit_code = rest
        .strip_prefix(" (exit ")
        .and_then(|s| s.split(')').next())
        .unwrap_or("-");
    // The body is everything after ": ". It may end with a
    // "; work kept on branch <name>" suffix (from preserve_and_note)
    // that is NOT gate output — strip it before taking the tail.
    let body = rest.find(": ").map(|i| &rest[i + 2..]).unwrap_or("");
    let combined = body
        .rsplit_once("; work kept on branch ")
        .map(|(head, _)| head)
        .unwrap_or(body);
    let tail = tail_of_gate_output(combined.trim());
    let body_text = if tail.is_empty() {
        format!("(gate produced no output; exit {})", exit_code)
    } else {
        tail
    };
    Some(format!(
        "acceptance gate failed (exit {}): {}",
        exit_code, body_text
    ))
}

/// Last ≤200 chars of the gate's combined output, folded to whole lines.
/// Empty input returns an empty string (the caller substitutes the marker).
/// `pub(crate)` so the pre-dispatch reuse decline carries the SAME bounded
/// tail as a failed attempt (design D1: one tail, three consumers).
pub(crate) fn tail_of_gate_output(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 200 {
        return s.to_string();
    }
    // Last 200 chars, then drop the partial first line.
    let start = chars.len() - 200;
    let tail: String = chars[start..].iter().collect();
    if let Some(pos) = tail.find('\n') {
        tail[pos + 1..].to_string()
    } else {
        // No newline in the last 200 chars — use as-is (a single very long line).
        tail
    }
}

pub fn execute_task(
    ctx: &ExecCtx,
    worker: &Worker,
    id: &str,
    attempt: u32,
    log_path: &Path,
) -> Outcome {
    let start = std::time::Instant::now();
    let mut prov = AttemptProvenance::default();
    let (outcome, spend, contracts) =
        execute_attempt(ctx, worker, id, attempt, log_path, &mut prov);
    // A BLOCKED MERGE writes NO receipt (spec:
    // worktree/a-blocked-merge-parks-the-attempt): nothing was judged and
    // no attempt is spent. The attempt parks — its spend and provenance
    // were journaled WITH the `merge_blocked` phase inside
    // `execute_attempt` and become the complete `merged` receipt when the
    // merge-only retry lands.
    if matches!(outcome, Outcome::MergeBlocked(_)) {
        return outcome;
    }
    // The per-attempt scratch home dies with the attempt (spec:
    // lifecycle/agent-homes-are-per-attempt-scratch). A parked attempt keeps
    // its home — it resumes into the same attempt number.
    remove_agent_home(&ctx.st, id, attempt);
    // Receipt for EVERY attempt (merged + failed) — routing/cost substrate.
    let outcome_name = outcome_name(&outcome);
    let error = match &outcome {
        Outcome::Failed(e) => Some(gate_error_tail(e).unwrap_or_else(|| {
            e.lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>()
        })),
        Outcome::Merged | Outcome::Verified | Outcome::MergeBlocked(_) => None,
    };
    // Failure class (infra vs agent) from the FULL reason before truncation,
    // so the receipt and the live router (`reap`) classify the same attempt
    // identically (`classify_failure` is the single source of truth).
    let failure_class = match &outcome {
        Outcome::Failed(e) => Some(crate::execute::classify_failure(e).to_string()),
        Outcome::Merged | Outcome::Verified | Outcome::MergeBlocked(_) => None,
    };
    let _ = ctx.store.append_receipt(&Receipt {
        task: id.to_string(),
        attempt,
        worker: worker.name.clone(),
        model: worker.model.clone(),
        wall_clock_s: start.elapsed().as_secs_f64(),
        tokens: spend.tokens,
        turns: spend.turns,
        prompt_tokens: spend.prompt_tokens,
        completion_tokens: spend.completion_tokens,
        ts: now_ts(),
        outcome: outcome_name.to_string(),
        error,
        cost_micros: spend.cost_micros,
        contracts,
        failure_class,
        // Provenance (spec: state/receipt-provenance): every receipt af
        // writes is version 1 and names the orchestrator build that ran the
        // attempt; branch/gate/merge facts ride along when they happened.
        receipt_version: 1,
        af_version: Some(version::current()),
        base_commit: prov.base_commit,
        commit: prov.commit,
        gate: prov.gate,
    });
    outcome
}

/// Best-effort per-contract acceptance report (verify AND merged tasks). Reads
/// `accept_report.json` from the worktree root (the gate's cwd). The file is
/// an object `{"C-M1":"pass","C-M2":"fail",...}`. Missing, empty (an empty
/// object `{}` or an empty file), or unparseable reports yield `None` and NEVER
/// fail the task — the gate's exit code is the sole pass/fail authority; the
/// report only adds per-contract detail.
fn parse_accept_report(wt_path: &Path) -> Option<Vec<ContractVerdict>> {
    let raw = std::fs::read_to_string(wt_path.join("accept_report.json")).ok()?;
    let map: std::collections::BTreeMap<String, String> = serde_json::from_str(&raw).ok()?;
    if map.is_empty() {
        return None;
    }
    Some(
        map.into_iter()
            .map(|(contract, verdict)| ContractVerdict { contract, verdict })
            .collect(),
    )
}

/// Prefix of the reuse-decline verdict the pre-dispatch reuse path
/// (`src/run/reuse.rs`) records in a READY task's `last_error` (GitHub #6).
/// Lives here because `run::reuse` is a private module and `run` may not
/// gain surface; `reuse.rs` references it through `crate::execute`. The
/// prefix deliberately does NOT contain `acceptance gate failed` — that
/// phrase is the gate-failure fallback's trigger and a decline must never
/// fire it.
pub(crate) const REUSE_DECLINE_PREFIX: &str = "reuse rejected ";

/// Episodic retry memory (ADR-13): prior failed attempts of this task, as a
/// prompt block. None for first attempts. Pure for testing.
/// ponytail: per-task only — cross-task episode recall needs task types.
fn failure_context(receipts: &[Receipt], task_id: &str, attempt: u32) -> Option<String> {
    if attempt < 2 {
        return None;
    }
    let prior: Vec<&Receipt> = receipts
        .iter()
        .filter(|r| r.task == task_id && r.attempt < attempt && r.outcome == "failed")
        .collect();
    if prior.is_empty() {
        return None;
    }
    let mut out =
        String::from("\n\n## Previous attempts on this task (avoid repeating these failures)\n");
    for r in prior {
        let why = r.error.as_deref().unwrap_or("(unknown failure)");
        out.push_str(&format!("- attempt {}: {}\n", r.attempt, why));
        if let Some(cs) = &r.contracts {
            let failing: Vec<&str> = cs
                .iter()
                .filter(|c| c.verdict != "pass")
                .map(|c| c.contract.as_str())
                .collect();
            if !failing.is_empty() {
                out.push_str(&format!("  - failing contracts: {}\n", failing.join(", ")));
            }
        }
    }
    Some(out)
}

/// The KEPT-WORK section of a retry prompt, or `None` when there is nothing
/// to say. Three cases (spec: lifecycle/kept-work-is-named-in-the-retry-prompt):
///
/// * the attempt's worktree was CUT at an archive (the commits are already
///   present) — say so and name the branch, with NO restore instruction;
/// * kept work exists but was not seeded (out of the task's current scope, or
///   the attempt path cannot seed it) — name the branch and give the restore
///   command, because the worktree starts WITHOUT it;
/// * nothing kept — no section at all, so attempt 1 and a genuinely fresh
///   retry read exactly as before.
///
/// The instruction is advice, never a shortcut: the acceptance gate judges
/// whatever the agent does.
fn kept_work_context(kept: Option<(&str, bool)>) -> Option<String> {
    let (branch, seeded) = kept?;
    if seeded {
        Some(format!(
            "\n\n## Work already in your worktree\n\n             A previous attempt of this task committed work that is ALREADY              present in your worktree: your branch was cut from the archived              branch `{branch}`. Continue from it — do not restart from              scratch and do not re-derive what is already committed.\n"
        ))
    } else {
        Some(format!(
            "\n\n## Work kept from a previous attempt\n\n             A previous attempt of this task committed work that your              worktree does NOT contain. It is preserved on the archived              branch `{branch}`. Restore it before continuing — \n             `git cherry-pick <oldest>^..{branch}` or `git checkout {branch} -- .`              — then finish the task. Never restart from scratch when this              branch has the work.\n"
        ))
    }
}

/// Hard ceiling for turn-cap escalation. The point is that a turn-cap death
/// must never repeat at the SAME cap; a config knob for higher ceilings is
/// speculative. ponytail: env knob only if long-horizon tasks ever need >128.
const TURN_CAP_CEILING: u32 = 128;

/// Turn-cap escalation (long-running campaign lesson, 2026-10-14): a turn-cap failure
/// is a BUDGET signal, not a quality signal. If any earlier failed attempt of
/// this task died at `harness: turn cap N reached`, the retry runs with
/// `2 × max(N)`, clamped to [`TURN_CAP_CEILING`]; otherwise the configured
/// base passes through unchanged. Evidence comes from persisted receipts, so
/// it survives crash/resume/state-dir reuse. Pure for testing.
fn escalate_turns(
    receipts: &[Receipt],
    task_id: &str,
    attempt: u32,
    base: Option<u32>,
) -> Option<u32> {
    let reached = receipts
        .iter()
        .filter(|r| r.task == task_id && r.attempt < attempt && r.outcome == "failed")
        .filter_map(|r| r.error.as_deref())
        .filter_map(|e| e.strip_prefix("harness: turn cap "))
        .filter_map(|rest| rest.split_whitespace().next())
        .filter_map(|n| n.parse::<u32>().ok())
        .max();
    // The bound sits above the worker's own cap: an "escalation" below the
    // configured max_turns hands the retry less than the attempt that died.
    let bound = TURN_CAP_CEILING.max(base.unwrap_or(0).saturating_mul(2));
    reached.map(|cap| cap.saturating_mul(2).min(bound)).or(base)
}

/// Effect-sandwich journal (pi-durable): persist one attempt-phase boundary
/// for `id` so a crashed run can resume without re-running the expensive,
/// non-replayable agent step.
///
/// Writes ONLY this task's entry via load-modify-save on the Store (atomic
/// temp+rename). The orchestrator process is the single writer (per-state-dir
/// lock), so the small race window is only against sibling attempt threads'
/// boundary writes and the run loop's whole-map saves — both atomic renames,
/// so a losing write is superseded whole, never torn. Worst case one stale
/// boundary survives a crash, which `resume_action` maps to a safe re-run
/// (e.g. gate re-runs instead of merge-only). Never the reverse.
fn record_phase(ctx: &ExecCtx, id: &str, phase: AttemptPhase) {
    let mut m = ctx.store.load();
    m.entry(id.to_string()).or_default().phase = Some(phase);
    let _ = ctx.store.save(&m);
}

/// Persist the base branch the attempt's worktree was cut from (spec:
/// worktree/merge-target-is-pinned-per-attempt) in the task's run-state
/// entry, so a restart's resume merge targets exactly that branch.
/// Load-modify-save like [`record_phase`], best effort: a failed write
/// costs only the restart's pin memory (every reader falls back to the
/// checkout's current branch), never the attempt. The loop-side reap
/// reconciliation copies `base_branch` out of the persisted entries
/// alongside `phase`, so a concurrent wholesale status save cannot drop it.
fn record_base_branch(ctx: &ExecCtx, id: &str, branch: &str) {
    let mut m = ctx.store.load();
    m.entry(id.to_string()).or_default().base_branch = Some(branch.to_string());
    let _ = ctx.store.save(&m);
}

/// What one attempt spent, lifted out of the agent CLI's JSON transcript
/// (`None` per field in text mode, on gate-only retries, and whenever the
/// stream yielded no telemetry — missing telemetry never fails an
/// attempt). Carried on EVERY failure path after the agent ran: a failed
/// attempt still spent its tokens and its money, and the receipt is the
/// cost ledger.
#[derive(Debug, Clone, Copy, Default)]
struct Spend {
    tokens: Option<u64>,
    turns: Option<u32>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cost_micros: Option<u64>,
}

/// One attempt's outcome plus what it spent (tokens and the provider's
/// own reported cost), captured from the agent CLI's JSON transcript.
fn execute_attempt(
    ctx: &ExecCtx,
    worker: &Worker,
    id: &str,
    attempt: u32,
    log_path: &Path,
    prov: &mut AttemptProvenance,
) -> (Outcome, Spend, Option<Vec<ContractVerdict>>) {
    // Attempt start: the no-change failure names how long the attempt ran.
    let attempt_start = std::time::Instant::now();
    let task = match ctx.cfg.by_id.get(id) {
        Some(t) => t,
        None => {
            return (
                Outcome::Failed(format!("unknown task {id}")),
                Spend::default(),
                None,
            )
        }
    };

    // Multi-repo (ADR-11): worktree, branch, and merge target the task's repo.
    let repo = ctx.cfg.repo_dir_for(task, &ctx.st.repo_dir);
    // Turn-cap continuation (spec: lifecycle/turn-cap-continuation-attempt):
    // the run loop arms this phase on a healthy capped attempt; the next
    // dispatch is a FRESH agent run whose prompt carries the prior attempt's
    // transcript tail. It must not degrade into a gate-only retry of the
    // durable capped branch (that would never invoke the agent). Keeping the
    // phase (instead of overwriting it with Spawned) also marks the
    // continuation attempt itself: if IT hits the cap, the loop sees the
    // phase and refuses a second continuation. RerunAgent resume semantics
    // are identical for both phases.
    let persisted = ctx.store.load();
    let is_continuation = persisted
        .get(id)
        .and_then(|s| s.phase.clone())
        .is_some_and(|p| p == AttemptPhase::TurnCapContinuation);
    let prior_context = if is_continuation {
        let raw = fs::read_to_string(log_path.with_extension("jsonl")).ok();
        raw.and_then(|s| {
            crate::transcript::previous_attempt_context(
                &s,
                crate::transcript::MAX_CONTINUATION_TURNS,
            )
        })
    } else {
        None
    };
    // Cost fix (gate flakes must not discard paid agent work): when the
    // agent's committed work is still durable on the attempt branch — a
    // previous attempt of this task failed ONLY at the gate — attach to
    // that branch and re-run just the gate. The agent is never invoked
    // again for work it already committed. A continuation is the exception:
    // it is a fresh agent run in a fresh worktree (spec).
    // The attempt's base branch start point: the branch pinned for the
    // task's repository (`repos.json` object form) when there is one, else
    // the checkout's current HEAD (spec: worktree/merge-target-is-pinned-
    // per-attempt). A pinned branch that does not exist fails the attempt
    // right here, through the worktree error path.
    let pinned = ctx.cfg.repo_branch(&task.repo);
    // Kept work (spec: lifecycle/turn-cap-continuation-attempt,
    // lifecycle/interrupted-work-is-kept-and-resumed): when the task has an
    // archive whose committed work the CURRENT scope covers, the attempt
    // branch starts at ITS TIP, so the paid work is present in the worktree
    // instead of being re-derived. Scope-gated, never pre-gated (the
    // acceptance gate judges the result like any other commit).
    let seed = seed_from_archives(
        &repo,
        &ctx.st.branch_prefix,
        id,
        &task.scope,
        pinned.as_deref(),
    );
    let seed_start = seed.as_ref().map(|s| s.branch.as_str());
    let (wt, reused) = if is_continuation {
        match worktree::create_from(
            &repo,
            &ctx.st.worktree_root,
            id,
            &ctx.st.branch_prefix,
            seed_start.or(pinned.as_deref()),
        ) {
            Ok(w) => (w, false),
            Err(e) => return (Outcome::Failed(e), Spend::default(), None),
        }
    } else {
        match materialize_worktree(
            &repo,
            &ctx.st.worktree_root,
            id,
            &ctx.st.branch_prefix,
            pinned.as_deref(),
        ) {
            Ok(w) => w,
            Err(e) => return (Outcome::Failed(e), Spend::default(), None),
        }
    };
    let wt_path = &wt.path;
    // Base branch of THIS attempt (spec: worktree/merge-target-is-pinned-
    // per-attempt): the pinned branch, else the checkout's current branch
    // observed when the worktree was cut. Recorded in the task's run-state
    // entry (`base_branch`) BEFORE the agent spawns, so a restart's resume
    // merge targets exactly this branch. A gate-only retry keeps the
    // recorded value — its branch was cut from it; only the gate re-runs.
    let base_branch = match (
        reused,
        ctx.store.load().get(id).and_then(|s| s.base_branch.clone()),
    ) {
        (true, Some(b)) => b,
        _ => match attempt_base_branch(&ctx.cfg, task, &repo) {
            Ok(b) => {
                record_base_branch(ctx, id, &b);
                b
            }
            Err(e) => {
                cleanup(&repo, &wt);
                return (Outcome::Failed(e), Spend::default(), None);
            }
        },
    };
    // Provenance (spec: state/receipt-provenance): the merge-target commit
    // the attempt branch was cut from — the merge base, taken BEFORE the
    // merge. Recorded whether the attempt later merges, fails at the gate,
    // or fails earlier: the branch existed, so its base is known.
    prov.base_commit = merge_base(wt_path, &base_branch);
    // Token usage lifted out of the agent's JSON transcript, when the
    // worker opted into json output mode. Every failure path that did not
    // run the agent reports `None`.
    // What the attempt spent, parsed from the CLI's JSON transcript
    // (json output mode). Once the agent has run, this is the cost ledger's
    // record of the attempt, so EVERY failure from here on must carry it: a
    // scope violation, a gate failure or a merge conflict still spent it —
    // and those are the most expensive failures of all.
    let mut spend = Spend::default();
    // Effect sandwich, boundary 1 (commit intent BEFORE the effect): the
    // attempt is live — worktree ready, agent about to spawn. A crash from
    // here resumes as RerunAgent (the agent's outcome is not durable yet).
    if !is_continuation {
        record_phase(ctx, id, AttemptPhase::Spawned);
    }

    let log = std::cell::RefCell::new(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| e.to_string()),
    );
    // RefCell keeps `append` a plain `Fn`, so the native harness can log
    // through it (`harness::run` takes `&dyn Fn(&str)`). `Fn` ⇒ `FnMut`,
    // so every existing `&mut append` call site below is unchanged.
    let mut append = |s: &str| {
        if let Ok(f) = log.borrow_mut().as_mut() {
            let _ = writeln!(f, "{s}");
        }
    };
    append(&format!(
        "== attempt {attempt} on worker {} ({}) ==",
        worker.name, worker.model
    ));

    if reused {
        // Gate-only retry: the agent's committed work on the attempt branch
        // IS the durable AgentDone evidence (journaled below) — the agent
        // step is skipped entirely so a gate flake never re-pays for it.
        append("-- gate-only retry on committed agent work --");
    } else {
        // 1) Render + write prompt.
        let mut prompt = {
            let mut context = failure_context(&ctx.store.load_receipts(), id, attempt);
            // Reuse-decline verdict (GitHub #6): a pre-dispatch reuse that
            // declines the archived branch records its evidence — gate exit
            // status + bounded tail — in the READY task's `last_error` with
            // the `reuse rejected` prefix and NO receipt (no attempt was
            // spent). Surface that recorded verdict in the dispatched
            // prompt's previous-error section, so the agent that replaces
            // the declined archive sees WHY the kept work was rejected.
            // Receipt-derived context wins when an earlier attempt already
            // provides the block; the decline then rides the next render.
            if context.is_none() {
                if let Some(declined) = ctx
                    .store
                    .load()
                    .get(id)
                    .and_then(|s| s.last_error.as_deref())
                    .filter(|e| e.starts_with(REUSE_DECLINE_PREFIX))
                {
                    context = Some(format!(
                        "\n\n## Why the archived work was declined\n{declined}\n"
                    ));
                }
            }
            // Kept work: the seed cut this worktree (the work is present),
            // or an archive exists that this worktree does NOT contain (the
            // agent must restore it). Either way the prompt says so. Owned
            // here so the borrowed &str below outlives the render call.
            let owned_kept = match seed.as_ref() {
                Some(s) => Some((s.branch.clone(), s.seeded)),
                None => {
                    // Not seeded: name the newest archive anyway, so the
                    // agent is told the work exists instead of restarting.
                    let branches = worktree::archived_branches(&repo, &ctx.st.branch_prefix);
                    worktree::newest_archived_branch(&branches, &ctx.st.branch_prefix, id)
                        .map(|b| (b, false))
                }
            };
            let kept = owned_kept.as_ref().map(|(b, seeded)| (b.as_str(), *seeded));
            render_prompt_with_kept_work(
                &ctx.st,
                task,
                worker,
                context.as_deref(),
                attempt,
                ctx.cfg.defaults.max_attempts,
                kept,
            )
        };
        if let Some(c) = prior_context.as_deref() {
            prompt.push_str("\n\n");
            prompt.push_str(c);
        }
        // Absolute: the prompt path crosses the process boundary into the
        // agent's cwd (a worktree) — a relative state_dir would point at a
        // path that doesn't exist there (gitignored state, e.g.).
        let prompt_path = std::path::absolute(ctx.store.prompt_dir().join(format!("{id}.md")))
            .unwrap_or_else(|_| ctx.store.prompt_dir().join(format!("{id}.md")));
        let _ = fs::create_dir_all(ctx.store.prompt_dir());
        if let Err(e) = fs::write(&prompt_path, &prompt) {
            cleanup(&repo, &wt);
            return (
                Outcome::Failed(format!("cannot write prompt: {e}")),
                Spend::default(),
                None,
            );
        }

        // 2) Agent CLI dispatch — two shapes:
        //    a) worker.command set (GOWORKER parity): `{prompt}` → absolute
        //       prompt path, run via the platform shell inside the worktree
        //       with the inherited environment (user-authored template,
        //       same trust class as acceptance gates).
        //    b) legacy argv: cli --provider P --model M [-m json] [args]
        //       -p @file, allowlisted env (sandbox layer 1).
        let using_command = worker.command.is_some();
        let native = worker.cli == crate::harness::BUILTIN;
        let (agent_cmd, agent_args) = match &worker.command {
            Some(tpl) => command_argv(tpl, &prompt_path),
            None => {
                let mut argv = spawn_argv(&ctx.st, worker, &prompt_path).into_iter();
                let c = argv.next().unwrap_or_default();
                (c, argv.collect())
            }
        };
        let (env_pairs_static, env_allow) = agent_env(worker, &|k| std::env::var(k).ok());
        // Convert static pairs to owned for subprocess compatibility
        let mut env_pairs: Vec<(String, String)> = env_pairs_static
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        // Per-attempt scratch home (spec: lifecycle/agent-homes-are-per-attempt-
        // scratch): the agent's $HOME is its own directory, not the
        // orchestrator's. Injected as a VALUE pair so it overrides whatever
        // the allowlist would have read from the orchestrator's environment.
        if let Some(pair) = agent_home(&ctx.st, id, attempt) {
            env_pairs.push(pair);
        }
        // The command template path runs a shell, which needs PATH (it
        // resolves the configured binary by name) — and it is trusted
        // user-authored config, so it rides the inherited environment.
        let env_mode = if using_command {
            crate::subprocess::EnvMode::Inherit
        } else {
            crate::subprocess::EnvMode::Allowlist(env_allow)
        };
        append("-- agent --");
        // Native harness (ADR-14): the loop runs INSIDE af; every tool call
        // is logged by the harness itself. Its outcome synthesizes the SAME
        // CmdKind contract as a CLI child, so all downstream handling
        // (work integrity, gate, merge, retry memory) is byte-identical.
        //
        // Remote host (spec: remote-worker-second-dev-host): a native worker
        // with `host` set runs the SAME agent loop on another machine over
        // ssh (`af remote-work`). The worktree, acceptance gate and merge
        // stay on the orchestrator; the attempt branch travels via the
        // worker's `exchange_remote` (a git remote both sides share). The
        // host is only required to run the agent loop: git, cargo and the
        // model gateway. This is how development spreads over several hosts.
        let agent_out = if native && worker.host.is_some() {
            let ro = dispatch_remote_worker(
                ctx,
                worker,
                task,
                id,
                attempt,
                &prompt,
                &repo,
                &wt,
                &mut append,
            );
            match ro {
                Ok((out, remote_spend)) => {
                    spend.tokens = remote_spend.tokens;
                    spend.turns = remote_spend.turns;
                    spend.prompt_tokens = remote_spend.prompt_tokens;
                    spend.completion_tokens = remote_spend.completion_tokens;
                    out
                }
                Err(reason) => {
                    let kept =
                        preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                    cleanup_after_preserved(&repo, &wt, &kept);
                    return (
                        Outcome::Failed(format!("remote host: {reason}{kept}")),
                        spend,
                        None,
                    );
                }
            }
        } else if native {
            let out = crate::harness::run(
                worker,
                &prompt,
                wt_path,
                &ctx.st,
                escalate_turns(
                    &ctx.store.load_receipts(),
                    id,
                    attempt,
                    // The cap this attempt would get WITHOUT escalation (worker
                    // or task): the bound must sit above it, not above None.
                    Some(crate::harness::effective_max_turns(
                        worker,
                        &ctx.st,
                        task.max_turns,
                    )),
                ),
                &task.scope,
                task.readonly,
                &append,
                // The per-attempt scratch home, so the harness's own tool
                // calls see the agent's private home (spec:
                // lifecycle/agent-homes-are-per-attempt-scratch).
                agent_home(&ctx.st, id, attempt),
            );
            append(&format!(
                "harness: stop={:?} turns={} tokens={}",
                out.stop, out.turns, out.total_tokens
            ));
            spend.tokens = Some(out.total_tokens);
            spend.turns = Some(out.turns);
            spend.prompt_tokens = out.prompt_tokens;
            spend.completion_tokens = out.completion_tokens;
            crate::subprocess::CmdOut {
                kind: out.stop.cmd_kind(),
                code: if out.stop == crate::harness::Stop::Normal {
                    Some(0)
                } else {
                    None
                },
                stdout: out.final_text,
                stderr: out.error.unwrap_or_default(),
            }
        } else {
            // Stall watchdog (agent CLI ONLY — git and gate calls stay on plain
            // `run`: a silent gate is not necessarily a stalled one, and their
            // timeout contracts are pinned by tests): 0 = disabled, exactly the
            // legacy total-timeout-only behaviour.
            let stall = if ctx.st.agent_stall_s == 0 {
                None
            } else {
                Some(Duration::from_secs(ctx.st.agent_stall_s))
            };
            crate::subprocess::run_with_stall(
                &agent_cmd,
                &agent_args,
                Some(wt_path),
                &env_pairs,
                env_mode,
                Duration::from_secs(ctx.st.agent_timeout_s),
                stall,
            )
        };
        // Native failures return early with the PRECISE reason (`harness: …`)
        // on the receipt, reusing the same preserve-and-note machinery: the
        // paid-for work lands on the archive branch exactly like a CLI
        // failure. T-AF-PRESERVE: when that archive reported work kept, the
        // attempt branch itself is left durable too (only the worktree dir
        // goes), so the next attempt attaches as a gate-only retry and never
        // re-pays the agent. The legacy `agent exited …` message below stays
        // byte-identical for CLI workers.
        if native && !agent_out.passed() {
            let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
            cleanup_after_preserved(&repo, &wt, &kept);
            let reason = if agent_out.stderr.is_empty() {
                format!("harness failed ({:?})", agent_out.kind)
            } else {
                agent_out.stderr.clone()
            };
            return (Outcome::Failed(format!("{reason}{kept}")), spend, None);
        }
        // JSON output mode (r9-token-capture): the stream is telemetry,
        // not the log — render it for the human and lift the token usage
        // out of it. Text mode keeps the raw combined stream, byte-identical
        // to the legacy behaviour.
        let body = if worker.output == "json" {
            // The raw JSONL transcript is what a turn-cap continuation reads
            // for its `previous-attempt-context` tail (the log is the RENDERED
            // stream, deliberately not re-parsed as JSON).
            let _ = fs::write(log_path.with_extension("jsonl"), &agent_out.stdout);
            let t = crate::transcript::parse(&agent_out.stdout);
            if let Some(u) = t.usage {
                spend.tokens = Some(u.total_tokens);
                spend.cost_micros = u.cost_micros;
            }
            json_log_body(&t, &agent_out.stdout, &agent_out.stderr)
        } else {
            agent_out.combined()
        };
        if !body.is_empty() {
            append(&body);
        }
        if !agent_out.passed() {
            // A non-zero exit is NOT proof of no work: the agent may have
            // committed its finished edits and then died on the LAST model
            // request (transport failures — e.g. vllm "Duplicate tool call
            // id" — crash the agent after its work is already durable).
            // The acceptance gate is the judge, not the exit code. Only a
            // zero-commit exit is a real failure. Committed work falls
            // through to the normal commit_all/ahead/scope/gate/merge path
            // below; a gate failure then keeps the branch for a gate-only
            // retry (existing behaviour), so nothing is lost. The base is
            // the attempt's own (`base_branch`), not whatever the checkout
            // is on now.
            let committed_ahead = worktree::commits_ahead(&repo, &base_branch, &wt.branch)
                .ok()
                .unwrap_or(0)
                > 0;
            if !committed_ahead {
                // Preserve the paid-for committed (and any dirty) work before
                // the cleanup that follows this failure: a stall-watchdog kill,
                // the total timeout, and any non-zero exit land here, and a
                // worker that committed before it stalled must not lose its
                // work. Best-effort — `None` leaves the message unchanged.
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                // Same single failure path, distinct diagnosis: a stall names
                // the configured window (it is a different disease than "ran
                // out of total time"); a silent agent is named as such; every
                // other failure keeps the historical "agent exited …" shape
                // that callers match on, now carrying the agent's LAST output
                // line so `classify_failure` sees the real cause (`Request
                // was aborted`) rather than the exit wrapper alone.
                let reason = if agent_out.kind == crate::subprocess::CmdKind::Stalled {
                    format!(
                        "agent stalled: produced no output for {}s (stall window, AF_AGENT_STALL_S={}); killed before agent_timeout_s={}",
                        ctx.st.agent_stall_s,
                        ctx.st.agent_stall_s,
                        ctx.st.agent_timeout_s
                    )
                } else {
                    let exit = agent_out
                        .code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".into());
                    match last_output_line(&agent_out) {
                        // ponytail: Stalled/Timeout kills snapshot output
                        // best-effort; `last_output_line` is still honest
                        // (whatever was captured) for those kinds too.
                        Some(line) => format!(
                            "agent exited {:?} (code {exit}); last output: {line}",
                            agent_out.kind
                        ),
                        None => format!(
                            "agent produced no output (exit {exit}) after {}s",
                            attempt_start.elapsed().as_secs()
                        ),
                    }
                };
                // The spend was real (and captured) even though the attempt
                // failed — the receipt is the cost ledger.
                return (Outcome::Failed(format!("{reason}{kept}")), spend, None);
            }
            append(&format!(
                "-- agent exited non-zero but committed work ahead of {base_branch:?}; judging committed work --"
            ));
        }
    }

    // Readonly tasks: investigation-only — the deliverable is the agent's
    // normal stop itself. No acceptance gate, no merge, no "no change"
    // failure (a readonly agent produces no committed task work by
    // construction; for a CLI worker any committed work stays on the
    // attempt branch). Anything the agent left is preserved by the standard
    // archive path before cleanup.
    if task.readonly {
        append("-- readonly task: agent stopped normally; done without gate or merge --");
        let _ = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (Outcome::Merged, spend, None);
    }

    // 2a) WORK INTEGRITY (r13): make the agent's work durable BEFORE it is
    // judged, then refuse to call a zero-commit attempt "merged".
    //
    // An agent that exits 0 without committing leaves its edit in the dirty
    // worktree only: `changed_paths` (three-dot diff) sees nothing, so the
    // scope check passes vacuously; the gate runs in the worktree and sees
    // the dirty file; but the merge command `git merge --no-ff <branch>`
    // answers "Already up to date" (the branch tip IS the base) and exits 0
    // — a FALSE GREEN that reports a merge which carried nothing, after
    // which cleanup destroys the agent's work. Committing here first means
    // the scope check, the gate and the merge all judge EXACTLY the same
    // committed tree instead of the gate judging the worktree while the
    // merge carries nothing. The same fix closes the scope-enforcement
    // bypass: an uncommitted out-of-scope edit is now visible to the check.
    // The base every check measures against is the ATTEMPT's base branch
    // (pinned, or observed at worktree-cut time) — never whatever the
    // checkout happens to be on now (spec: worktree/merge-target-is-pinned-
    // per-attempt).
    {
        // Durable first. A commit failure (e.g. a pre-commit hook rejected
        // the work) fails the attempt rather than judging a tree we could
        // not make durable. No `--no-verify`: the operator's hooks are
        // theirs to run.
        if let Err(e) = worktree::commit_all(
            wt_path,
            &format!("af: {id} attempt {attempt} — agent left uncommitted work"),
        ) {
            let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
            cleanup(&repo, &wt);
            return (
                Outcome::Failed(format!(
                    "cannot commit the agent's uncommitted work: {e}{kept}"
                )),
                spend,
                None,
            );
        }
        // NO CHANGE IS NOT SUCCESS. `Merged` is the harness's claim that the
        // base now contains the agent's work; with zero commits beyond the
        // base there is nothing to contain. Whether the goal is ALREADY
        // satisfied is the acceptance gate's call, not the commit count's —
        // the zero-commit arm below runs it in the untouched worktree (spec:
        // lifecycle/an-attempt-that-produces-no-change-is-not-merged). A task
        // that genuinely needs no change is a `manual: true` task; the
        // "already merged by an earlier attempt whose Done was lost" case
        // with the work IN the base is additionally caught before dispatch
        // (the loop's already-landed check), so it usually never reaches
        // here at all.
        let ahead = match worktree::commits_ahead(&repo, &base_branch, &wt.branch) {
            Ok(n) => n,
            Err(e) => {
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                return (Outcome::Failed(format!("{e}{kept}")), spend, None);
            }
        };
        if ahead == 0 && !task.verify {
            // NO CHANGE IS NOT SUCCESS — but the GATE, not the commit count,
            // decides whether the goal is already satisfied (spec:
            // lifecycle/an-attempt-that-produces-no-change-is-not-merged).
            // The untouched worktree is byte-identical to the base, so the
            // gate judged here judges the BASE. Pass: the task is done
            // WITHOUT a merge — outcome `Verified` (a `verified` receipt
            // with `commit: None` and the gate proof) and a log line naming
            // the base as already satisfied. Fail: the zero-commit reason
            // followed by the gate's failure tail, exactly like an ordinary
            // gate failure. A gateless task (manual, or no `accept`) keeps
            // the historical no-change failure — there is nothing left to
            // verify the base with.
            record_phase(ctx, id, AttemptPhase::AgentDone);
            let zero_commit = format!(
                "agent produced no change: 0 commits ahead of {base_branch} after {}s",
                attempt_start.elapsed().as_secs()
            );
            append(&format!("-- {zero_commit}"));
            match run_acceptance_gate(ctx, task, wt_path, prov, &mut append) {
                Some(gate_out) if gate_out.passed() => {
                    append(&format!(
                        "-- agent produced no change: gate passes on {base_branch} — already satisfied"
                    ));
                    // Effect sandwich, boundary 3: the gate passed; nothing
                    // is merged (there is nothing TO merge), so this is the
                    // last boundary before the `Verified` outcome.
                    record_phase(ctx, id, AttemptPhase::GatePassed);
                    cleanup(&repo, &wt);
                    return (Outcome::Verified, spend, None);
                }
                Some(gate_out) => {
                    cleanup(&repo, &wt);
                    return (
                        Outcome::Failed(format!(
                            "{zero_commit}; acceptance gate failed (exit {}): {}",
                            gate_out
                                .code
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| "-".into()),
                            gate_out.combined().trim()
                        )),
                        spend,
                        None,
                    );
                }
                // No gate to run (manual / gateless task): a zero-commit
                // attempt cannot prove the goal satisfied — the
                // historical failure stands.
                None => {
                    cleanup(&repo, &wt);
                    return (Outcome::Failed(zero_commit), spend, None);
                }
            }
        }
    }

    // 2b) Scope enforcement: the prompt's "do not touch files outside the
    // allowed scope" is now an enforced contract. The agent's committed
    // change must stay within `task.scope` (empty scope means any file).
    // Checked BEFORE the durable AgentDone boundary and BEFORE merge, so a
    // violating change can never reach the base branch AND a crash after the
    // check cannot resume into a merge that skips it. Runs on BOTH paths —
    // reused work must re-prove its scope before it can merge. Diffed
    // against the ATTEMPT's base branch (pinned, or observed at cut time).
    {
        let changed = match changed_paths(wt_path, &base_branch) {
            Ok(c) => c,
            Err(e) => {
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                return (Outcome::Failed(format!("{e}{kept}")), spend, None);
            }
        };
        let violations = scope_violations(&changed, &task.scope);
        if !violations.is_empty() {
            append(&format!(
                "-- scope violation: {} (allowed: {})",
                violations.join(", "),
                task.scope.join(", ")
            ));
            // Preserve the paid-for committed work under an archived name
            // before the cleanup that follows this failure — the receipt
            // names exactly what was saved. Archiving is a courtesy: when it
            // yields `None` the message is unchanged.
            let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
            cleanup(&repo, &wt);
            return (
                Outcome::Failed(format!(
                    "attempt edited files out of scope: {} (allowed: {}){kept}",
                    violations.join(", "),
                    task.scope.join(", ")
                )),
                spend,
                None,
            );
        }
    }

    // Effect sandwich, boundary 2 (commit outcome AFTER the effect): the
    // agent exited 0, its change is committed on the attempt branch, and it
    // is within scope. From here on, a resume must NEVER re-invoke the agent.
    record_phase(ctx, id, AttemptPhase::AgentDone);

    // 3) Acceptance gate (skipped for manual tasks).
    if let Some(gate_out) = run_acceptance_gate(ctx, task, wt_path, prov, &mut append) {
        if !gate_out.passed() {
            let mut kept = String::new();
            if reused {
                // The reused agent work failed the gate a SECOND time:
                // drop the branch so the NEXT attempt is a full agent
                // run. This bounds the optimisation to at most one
                // cheap gate re-run, so genuinely wrong agent work is
                // still recoverable. The work the retry was built to
                // preserve is archived BEFORE it is dropped — the
                // receipt names exactly where it survives.
                kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
            } else {
                // The agent succeeded and its change is committed
                // (AgentDone above); a gate failure may be a flake.
                // Remove ONLY the worktree dir — the branch keeps the
                // paid-for work durable for a gate-only retry.
                append("-- gate failed; keeping committed branch for gate-only retry --");
                worktree::remove_worktree_only(&repo, &wt);
            }
            return (
                Outcome::Failed(format!(
                    "acceptance gate failed (exit {}): {}{kept}",
                    gate_out
                        .code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".into()),
                    gate_out.combined().trim()
                )),
                spend,
                None,
            );
        }
        // Effect sandwich, boundary 3 (commit outcome AFTER the gate
        // effect): only the merge remains — resume re-runs it
        // idempotently without touching agent or gate.
        record_phase(ctx, id, AttemptPhase::GatePassed);
    }

    // 4) Merge (serialized per repo; never force-push).
    if task.verify {
        // Verify task: the gate already passed (or the agent stopped and
        // produced no committed change). The branch is NEVER merged — it is
        // archived under `<branch>-rejected-<now>` so the work survives for
        // recovery while the base branch stays clean. The receipt outcome is
        // `verified`, and per-contract verdicts from an optional
        // `accept_report.json` ride the receipt.
        append("-- verify passed; archiving branch (no merge) --");
        let contracts = parse_accept_report(wt_path);
        if let Some(c) = &contracts {
            append(&format!(
                "-- accept_report: {} --",
                c.iter()
                    .map(|v| format!("{}={}", v.contract, v.verdict))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let _ = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (Outcome::Verified, spend, contracts);
    }
    let msg = format!("af: {} — {}", task.id, task.title);
    let merge_commit =
        match worktree::merge_onto(&repo, &wt.branch, &base_branch, &ctx.merge_locks, &msg) {
            Ok(commit) => commit,
            Err(e) => {
                if !worktree::merge_conflict(&e) {
                    // BLOCKED MERGE (spec:
                    // worktree/a-blocked-merge-parks-the-attempt): a
                    // non-conflict refusal — dirty target, checkout on
                    // another branch, untracked collision, hook refusal —
                    // is not a verdict on the work. Park it: journal the
                    // phase WITH the park payload (worker, model, spend,
                    // wall clock, provenance, per-contract verdicts —
                    // everything the eventual `merged` receipt needs, in
                    // ONE atomic save), keep branch AND worktree under
                    // their own names (no `rejected-` archive, no
                    // cleanup), spend no attempt. `execute_task` writes NO
                    // receipt; the loop retries ONLY the merge.
                    let contracts = parse_accept_report(wt_path);
                    record_phase(
                        ctx,
                        id,
                        AttemptPhase::MergeBlocked(Box::new(ParkedMerge {
                            worker: worker.name.clone(),
                            model: worker.model.clone(),
                            tokens: spend.tokens,
                            turns: spend.turns,
                            prompt_tokens: spend.prompt_tokens,
                            completion_tokens: spend.completion_tokens,
                            cost_micros: spend.cost_micros,
                            wall_clock_s: attempt_start.elapsed().as_secs_f64(),
                            base_commit: prov.base_commit.clone(),
                            gate: prov.gate.clone(),
                            contracts,
                            reason: e.clone(),
                            // The merge retry is due no earlier than
                            // `retry_delay_s` after THIS try (the loop
                            // refreshes the due time at every re-park).
                            due_ts: now_ts().saturating_add(ctx.cfg.defaults.retry_delay_s),
                        })),
                    );
                    append(&format!(
                        "-- merge blocked: {e}; parked — no attempt spent, merge is retried"
                    ));
                    return (Outcome::MergeBlocked(e), spend, None);
                }
                append(&format!("-- merge failed: {e}"));
                // The agent's committed work is real even though the merge failed;
                // keep a copy under an archived name before the cleanup removes the
                // branch. The receipt names exactly what was preserved. Archiving is
                // a courtesy: when it yields `None` the message is unchanged.
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                return (Outcome::Failed(format!("{e}{kept}")), spend, None);
            }
        };
    // BELT AND BRACES (r13): `Merged` is a claim that the base contains the
    // attempt's work. Prove the branch tip really is an ancestor of the
    // base before making the claim; a discrepancy is reported as a failure
    // rather than a merge that did not happen. Verified BEFORE cleanup,
    // which deletes the branch being checked. The branch still carries the
    // work, so it is preserved exactly like every other failure path.
    if !crate::run::branch_merged_into_head(&repo, &wt.branch) {
        let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (
            Outcome::Failed(format!(
                "merge of {} reported success but the base does not contain it{kept}",
                wt.branch
            )),
            spend,
            None,
        );
    }
    // The check above compares against HEAD, which is only meaningful when HEAD is a
    // branch OTHER than the task's own. Parked-checkout lesson (2026-12-11): a worker left
    // the main checkout on `tf/<task>`, so HEAD == the merged branch, the ancestor check
    // passed tautologically, and the campaign's real base never advanced — an operator
    // later saw `git push origin main` report "Everything up-to-date". Say so plainly
    // instead of claiming a merge the base did not receive.
    if crate::run::branch_is_task_branch(&repo, &wt.branch) {
        let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (
            Outcome::Failed(format!(
                "merged into the checkout's own task branch {} — the main checkout is not on \
                 the campaign base, so the base did NOT advance and a later `git push` of it \
                 would report up-to-date. Check the checkout onto the base and re-run.{kept}",
                wt.branch
            )),
            spend,
            None,
        );
    }
    append("-- merged --");
    // Provenance (spec: state/receipt-provenance): the merge commit that
    // brought the attempt's work into the merge target.
    prov.commit = Some(merge_commit);
    // Per-contract verdicts ride the merged receipt too: the gate wrote
    // accept_report.json in the worktree root; read it BEFORE cleanup (which
    // deletes the worktree dir). Absent/unparseable report -> None, exactly
    // like the verify path - the file is optional detail, never authority.
    let contracts = parse_accept_report(wt_path);
    cleanup(&repo, &wt);
    (Outcome::Merged, spend, contracts)
}

/// Dispatch a native worker's agent loop to its `host` over ssh (the
/// remote-worker second-dev-host path). Returns the same `(CmdOut, Spend)`
/// contract a local `harness::run` synthesizes, so every downstream step
/// (work integrity, gate, merge, retry memory) is byte-identical.
///
/// The host runs `af remote-work` with the prompt on stdin: it checks out the
/// attempt branch at the shared base, runs the same agent loop, commits, and
/// pushes the branch to `exchange_remote`. We then fetch that branch into our
/// own worktree and fast-forward it; the gate and merge run here, on the
/// orchestrator, exactly as for a local worker. The host only needs the agent
/// loop's toolchain (git, cargo, the model gateway) — not the gate's.
#[allow(clippy::too_many_arguments)] // flat attempt transport bundle, see `execute_attempt`
fn dispatch_remote_worker(
    ctx: &ExecCtx,
    worker: &Worker,
    task: &crate::config::Task,
    id: &str,
    attempt: u32,
    prompt: &str,
    repo: &Path,
    wt: &worktree::Worktree,
    append: &mut dyn FnMut(&str),
) -> Result<(crate::subprocess::CmdOut, Spend), String> {
    use crate::subprocess::{run_with_stall_input, CmdOut, EnvMode};
    use std::time::Duration;

    let host = worker.host.clone().unwrap_or_default();
    let host_repo = worker
        .host_repo
        .clone()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("worker {} has a host but no host_repo", worker.name))?;
    let exchange = worker
        .exchange_remote
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "origin".to_string());
    // The model gateway as addressed FROM the host (the orchestrator's local
    // gateway is 127.0.0.1 locally but a LAN IP from a second box).
    let host_api_base = worker
        .host_api_base
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| worker.api_base.clone())
        .unwrap_or_default();
    // The base the host builds its worktree from: the branch pinned for the
    // task's repository when there is one, else the orchestrator's current
    // checkout branch (the same ref the local worktree would fork from).
    let base = attempt_base_branch(&ctx.cfg, task, repo)
        .map_err(|e| format!("cannot determine base branch: {e}"))?;

    // The ssh argv: `ssh [prefix] <host> af remote-work --task ...`. ssh_cmd is
    // a whitespace-split prefix (for non-default ports/keys); the prompt rides
    // stdin, so nothing here is quote-sensitive.
    let ssh_prefix: Vec<String> = worker
        .ssh_cmd
        .clone()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.split_whitespace().map(str::to_string).collect())
        .unwrap_or_else(|| vec!["ssh".to_string()]);
    // ssh_prefix[0] is the binary (run below via cmd); the rest are its
    // options (-p/-i/...), then the host, then the remote command.
    // The remote command travels to ssh as a SINGLE argv string (the remote
    // shell parses it). ssh argv = [ssh options..., host, "<full command>"].
    // Match the local native path exactly: the remote agent gets the ESCALATED
    // turn cap (escalate_turns reads prior receipts) so a turn-capped retry
    // re-paid for the same work still escalates, byte-identical to local.
    let max_turns = escalate_turns(
        &ctx.store.load_receipts(),
        id,
        attempt,
        Some(crate::harness::effective_max_turns(
            worker,
            &ctx.st,
            task.max_turns,
        )),
    )
    .unwrap_or_else(|| crate::harness::effective_max_turns(worker, &ctx.st, task.max_turns));
    // ssh does NOT forward arbitrary env to the remote shell (SendEnv is off by
    // default), so the API key must ride the remote command string itself - a
    // shell `export` in front of the command, quoted with Rust {:?} so the
    // value survives the remote shell's word-splitting. Only the declared key
    // is ever forwarded (same sandbox discipline as a local spawn).
    let key_prefix = match worker.api_key_env.as_ref() {
        Some(k) => match std::env::var(k) {
            // Single-quoted for the REMOTE shell: an API key must not be
            // word-split or glob-expanded; the only character that breaks a
            // single-quoted shell literal is a single quote (keys do not
            // contain one; a key that did would need the ''\x27'' escape,
            // which we refuse to guess at).
            Ok(v) if !v.is_empty() => format!("export {k}='{}'; ", v),
            _ => String::new(),
        },
        None => String::new(),
    };
    // The agentflow binary on the host (must be built FOR the host OS — never
    // copied across; host_af names the path, default the host's PATH `af`).
    let host_af = worker
        .host_af
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "af".to_string());
    let mut remote_cmd = format!("{}{} remote-work --task {id} --branch {} --base {} --exchange {} --repo {} --api-base {} --model {} --max-turns {} --timeout {}", key_prefix, host_af, wt.branch, base, exchange, host_repo, host_api_base, worker.model, max_turns, ctx.st.agent_timeout_s);
    if let Some(k) = worker.api_key_env.clone() {
        remote_cmd.push_str(&format!(" --api-key-env {}", k));
    }
    if task.readonly {
        remote_cmd.push_str(" --readonly");
    }
    for sc in &task.scope {
        remote_cmd.push_str(&format!(" --scope {}", sc));
    }
    let mut args: Vec<String> = ssh_prefix[1..].to_vec();
    args.push(host.clone());
    args.push(remote_cmd);
    let ssh_bin = ssh_prefix
        .first()
        .cloned()
        .unwrap_or_else(|| "ssh".to_string());
    let timeout = Duration::from_secs(ctx.st.agent_timeout_s + 300);
    let stall = if ctx.st.agent_stall_s == 0 {
        None
    } else {
        Some(Duration::from_secs(ctx.st.agent_stall_s))
    };
    // Forward ONLY the API key env the worker declared (sandbox layer 1, same
    // as a local spawn): the host's af reads it for harness::run.
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(k) = worker.api_key_env.clone() {
        if let Ok(v) = std::env::var(&k) {
            if !v.is_empty() {
                env.push((k, v));
            }
        }
    }
    let out = run_with_stall_input(
        &ssh_bin,
        &args,
        None,
        &env,
        EnvMode::Inherit,
        timeout,
        stall,
        Some(prompt.as_bytes()),
    );
    let body = out.combined();
    if !body.is_empty() {
        append(&body);
    }

    if !out.passed() {
        // Parse the verdict detail if the host got far enough to emit one.
        let detail = body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("REMOTE_VERDICT:"))
            .next_back()
            .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
            .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("ssh exited {:?} ({:?})", out.code, out.kind));
        return Err(format!("remote agent unreachable/failed: {detail}"));
    }

    // Fetch the host's attempt branch into a TEMP ref (fetching into the
    // local branch would target the checked-out branch - git refuses that),
    // then fast-forward the worktree to it. The local worktree was created at
    // the same base, so the fetched tip is strictly ahead; ff-only is the
    // safety check (never clobber local work).
    let branch = wt.branch.clone();
    // dst is a refs/ namespace (never a checked-out branch, never under
    // refs/remotes where git enforces fast-forward on branch-tracking refs).
    // Drop any stale ref first so the fetch is always a fresh placement.
    let fetch_ref = format!("refs/wo/remote-fetch/{branch}");
    let _ = std::process::Command::new("git")
        .args(["update-ref", "-d", &fetch_ref])
        .current_dir(repo)
        .output();
    let fetch = std::process::Command::new("git")
        .args(["fetch", &exchange, &format!("{branch}:{fetch_ref}")])
        .current_dir(repo)
        .output()
        .map_err(|e| format!("fetch into {fetch_ref} failed: {e}"))?;
    if !fetch.status.success() {
        return Err(format!(
            "git fetch into {fetch_ref} failed: {}",
            String::from_utf8_lossy(&fetch.stderr)
        ));
    }
    // The worktree branch was just created at the shared base (or re-created
    // this attempt); the host's tip is the authoritative attempt result.
    // reset --hard adopts it (a ff-only merge would refuse if a prior attempt
    // left a divergent commit at the same position).
    let ff = std::process::Command::new("git")
        .args(["reset", "--hard", &fetch_ref])
        .current_dir(&wt.path)
        .output()
        .map_err(|e| format!("reset worktree to {fetch_ref} failed: {e}"))?;
    if !ff.status.success() {
        return Err(format!(
            "reset worktree to {fetch_ref} failed: {}",
            String::from_utf8_lossy(&ff.stderr)
        ));
    }

    // Parse the host verdict (its last REMOTE_VERDICT: line).
    let verdict = body
        .lines()
        .filter_map(|l| l.trim().strip_prefix("REMOTE_VERDICT:"))
        .next_back()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok());

    // Synthesize the SAME CmdOut contract the local native path produces, so the
    // downstream `committed_ahead` fall-through judges this remote work exactly as
    // it judges local: a turn-capped agent that PUSHED its work is not a failure -
    // the acceptance gate is the judge, not the exit code. Only a genuinely broken
    // transport (no verdict at all) returns here as an Err (the branch was never
    // pushed, so there is nothing for the gate to see).
    let verdict = verdict.ok_or_else(|| {
        "no REMOTE_VERDICT from the host - the ssh session died before the agent finished (nothing was pushed)".to_string()
    })?;
    let pushed = verdict
        .get("pushed")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    if !pushed {
        return Err(format!(
            "remote agent did not push its branch ({}): {}",
            verdict.get("stop").and_then(|s| s.as_str()).unwrap_or("?"),
            verdict
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("no error detail")
        ));
    }
    let (tokens, turns, pt, ct) = (
        verdict.get("total_tokens").and_then(|x| x.as_u64()),
        verdict
            .get("turns")
            .and_then(|x| x.as_u64())
            .map(|x| x as u32),
        verdict.get("prompt_tokens").and_then(|x| x.as_u64()),
        verdict.get("completion_tokens").and_then(|x| x.as_u64()),
    );
    let stop = match verdict.get("stop").and_then(|s| s.as_str()) {
        Some(s) if s.starts_with("Normal") => crate::harness::Stop::Normal,
        Some(s) if s.starts_with("TurnCap") => crate::harness::Stop::TurnCap,
        Some(s) if s.starts_with("Timeout") => crate::harness::Stop::Timeout,
        Some(s) if s.starts_with("ProviderError") => crate::harness::Stop::ProviderError,
        _ => crate::harness::Stop::Normal,
    };
    append(&format!(
        "harness (remote): stop={:?} turns={} tokens={}",
        stop,
        turns.unwrap_or(0),
        tokens.unwrap_or(0)
    ));
    let sp = Spend {
        tokens,
        turns,
        prompt_tokens: pt,
        completion_tokens: ct,
        cost_micros: None,
    };
    Ok((
        CmdOut {
            kind: stop.cmd_kind(),
            code: if stop == crate::harness::Stop::Normal {
                Some(0)
            } else {
                None
            },
            stdout: String::new(),
            stderr: verdict
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        sp,
    ))
}

/// Run the task's acceptance gate in `wt_path` — the ONE place that knows
/// the env (`st.gate_env`), the timeout (`accept_timeout_s`) and the replay
/// flag. Shared by the post-agent gate and the zero-commit
/// already-satisfied check so both judge the worktree identically (spec:
/// lifecycle/an-attempt-that-produces-no-change-is-not-merged). Logs
/// `-- gate --` plus the gate's combined output through `append`, and
/// records the proof of THIS gate run on `prov` (spec:
/// state/receipt-provenance) whether the gate passes or fails. Returns
/// `None` when the task has no gate to run (`manual`, or no `accept`
/// command): the caller keeps its no-gate behaviour.
fn run_acceptance_gate(
    ctx: &ExecCtx,
    task: &crate::config::Task,
    wt_path: &Path,
    prov: &mut AttemptProvenance,
    append: &mut dyn FnMut(&str),
) -> Option<CmdOut> {
    if task.manual {
        return None;
    }
    let accept = task.accept.as_deref()?;
    append("-- gate --");
    // One verdict per commit per run (spec:
    // lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run): the
    // pre-dispatch reuse path may already have judged THIS commit, and asking
    // again has no new information in it. The remembered answer is rendered
    // exactly as a fresh gate would be, so the receipt, the failure class and
    // the prompt are unchanged — only the wall-clock differs. The reuse path
    // records and never consults, so a flaky gate is never frozen here.
    let sha = crate::worktree::head_sha(wt_path).ok();
    let remembered = sha
        .as_ref()
        .and_then(|sha| ctx.gate_verdicts.get(&task.id, sha));
    let gate_out = match remembered {
        Some(hit) => {
            append(&format!(
                "-- gate verdict remembered for {} (exit {}): --",
                sha.as_deref().unwrap_or("?"),
                hit.exit
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "-".into())
            ));
            if !hit.tail.is_empty() {
                append(&hit.tail);
            }
            CmdOut {
                kind: if hit.passed() {
                    crate::subprocess::CmdKind::Success
                } else {
                    crate::subprocess::CmdKind::NonZero
                },
                code: hit.exit,
                stdout: String::new(),
                stderr: hit.tail.clone(),
            }
        }
        None => {
            let out = gate::run_accept(
                accept,
                wt_path,
                &ctx.st.gate_env,
                Duration::from_secs(ctx.cfg.defaults.accept_timeout_s),
                task.gate_replay,
            );
            // NOT recorded: an attempt's own gate is the judgment for ITS
            // commit, and a flaky gate can answer differently the next time
            // the same commit is asked about. Only the pre-dispatch reuse
            // path records (see `reuse_archived_branch`), which is the one
            // case where a later question is provably the same question.
            out
        }
    };
    // Provenance (spec: state/receipt-provenance): the proof of THIS gate
    // run rides the receipt whether the gate passes or fails.
    prov.gate = Some(gate::gate_proof(&gate_out));
    let out_lines = gate_out.combined();
    if !out_lines.is_empty() {
        append(&out_lines);
    }
    Some(gate_out)
}

fn cleanup(repo: &Path, wt: &worktree::Worktree) {
    worktree::remove(repo, wt);
}

/// T-AF-PRESERVE: cleanup for a NATIVE agent failure that has already run
/// [`preserve_and_note`]. When the archive reported work kept (`kept` is
/// non-empty — the agent really committed before dying at the turn cap /
/// timeout / provider error), remove ONLY the worktree dir so the attempt
/// branch and its commits stay durable for the next attempt: the retry
/// attaches to it as a gate-only retry (`materialize_worktree` detects the
/// durable branch) and never re-pays the agent. When preservation found
/// nothing to keep, drop branch + worktree exactly as before. The
/// at-most-one-cheap-gate-rerun bound is enforced upstream: a second gate
/// failure on reused work (the `reused` flag) archives the branch and runs
/// full `cleanup`, so genuinely wrong work still gets a fresh agent.
fn cleanup_after_preserved(repo: &Path, wt: &worktree::Worktree, kept: &str) {
    if kept.is_empty() {
        cleanup(repo, wt);
    } else {
        worktree::remove_worktree_only(repo, wt);
    }
}

/// Preserve an attempt's work before the cleanup that follows a failure:
/// commit any uncommitted change (a stall or a killed agent can leave a real
/// edit dirty) so it is durable on the attempt branch, then archive a COPY of
/// the branch tip under `<branch>-rejected-<now>` when the branch carries work
/// beyond the base branch. Returns the archived branch name, or `None` when
/// there is nothing to keep (no branch, zero commits ahead, detached HEAD) or
/// git refuses. Best-effort by construction: a failure here never replaces the
/// attempt's own failure reason. Shared by every failure arm so "the work
/// survives" holds on all of them.
fn preserve_work(
    repo: &Path,
    wt: &worktree::Worktree,
    base_branch: &str,
    id: &str,
    attempt: u32,
) -> Option<String> {
    let _ = worktree::commit_all(
        &wt.path,
        &format!("af: {id} attempt {attempt} — work preserved before cleanup"),
    );
    if !matches!(
        worktree::commits_ahead(repo, base_branch, &wt.branch),
        Ok(n) if n > 0
    ) {
        return None;
    }
    worktree::archive_branch(repo, &wt.branch, Some(attempt), now_ts())
}

/// Preserve an attempt's work and name it in the log, returning the failure
/// reason suffix `"; work kept on branch <name>"` (empty when there is
/// nothing to keep). Callers append it to their own reason after `cleanup`,
/// so a preserved attempt is discoverable from the receipt while a
/// preservation that yields `None` leaves the message byte-identical.
fn preserve_and_note(
    repo: &Path,
    wt: &worktree::Worktree,
    base_branch: &str,
    id: &str,
    attempt: u32,
    append: &mut impl FnMut(&str),
) -> String {
    match preserve_work(repo, wt, base_branch, id, attempt) {
        Some(name) => {
            append(&format!("-- work kept on branch {name}"));
            format!("; work kept on branch {name}")
        }
        None => String::new(),
    }
}

/// Log body for a JSON-mode agent run: the RENDERED transcript (raw JSONL
/// in the log would be a debuggability regression — the log is how a human
/// debugs an attempt), falling back to the raw stdout when nothing parsed
/// (a CLI that ignored `--mode json` stays visible), with stderr appended
/// verbatim — stderr is never parsed, it rides along exactly as the legacy
/// combined stream carried it. Pure for testing.
fn json_log_body(t: &crate::transcript::Transcript, stdout: &str, stderr: &str) -> String {
    let mut body = if t.rendered.trim().is_empty() {
        stdout.trim_end()
    } else {
        t.rendered.trim_end()
    }
    .to_string();
    if !stderr.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(stderr);
    }
    body
}

/// Worktree + mode for one attempt. `(wt, true)` = gate-only retry: the
/// agent's committed work is DURABLE on the attempt branch — the branch
/// exists AND carries at least one commit beyond the base branch (e.g. a
/// previous attempt of this task failed only at the gate, whose cleanup
/// keeps the branch) — so the attempt attaches to that branch and skips
/// the agent entirely. `(wt, false)` = fresh branch via `worktree::create`
/// (which drops any stale branch first) — a full agent run, exactly the
/// pre-retry behavior. A branch that is absent or carries no work beyond
/// the base is NEVER treated as durable: legitimacy over cleverness, a
/// missing artifact must not silently skip the agent.
fn materialize_worktree(
    repo: &Path,
    wt_root: &Path,
    id: &str,
    prefix: &str,
    pinned: Option<&str>,
) -> Result<(worktree::Worktree, bool), String> {
    if attempt_branch_is_durable(repo, prefix, id, pinned) {
        return worktree::attach(repo, wt_root, id, prefix).map(|w| (w, true));
    }
    worktree::create_from(repo, wt_root, id, prefix, pinned).map(|w| (w, false))
}

/// The base branch a fresh attempt is cut from (spec:
/// worktree/merge-target-is-pinned-per-attempt): the branch pinned for the
/// task's repository in `repos.json` when there is one, else the checkout's
/// current branch observed right here. `Err` = the attempt fails through
/// the worktree error path (an unpinned checkout on a detached HEAD has no
/// nameable base to record or merge into).
fn attempt_base_branch(
    cfg: &crate::config::Config,
    task: &crate::config::Task,
    repo: &Path,
) -> Result<String, String> {
    match cfg.repo_branch(&task.repo) {
        Some(b) => Ok(b),
        None => worktree::current_branch(repo),
    }
}

/// Does the task's attempt branch carry committed work (exists and is ahead
/// of the base)? Then the next attempt is a gate-only retry on that work
/// (`materialize_worktree` attaches instead of creating) — and no agent
/// runs, so decision-layer routing never applies to it (ADR-18). The base
/// is the attempt's own: the repository's pinned branch when there is one,
/// else the checkout's current branch.
pub(crate) fn attempt_branch_is_durable(
    repo: &Path,
    prefix: &str,
    id: &str,
    pinned: Option<&str>,
) -> bool {
    let branch = format!("{prefix}/{id}");
    let base = match pinned {
        Some(b) => b.to_string(),
        // Cannot even name the base branch → prove nothing, run the agent.
        None => match worktree::current_branch(repo) {
            Ok(b) => b,
            Err(_) => return false,
        },
    };
    worktree::branch_exists(repo, &branch)
        && matches!(worktree::commits_ahead(repo, &base, &branch), Ok(n) if n > 0)
}

/// The merge-target commit the attempt branch was cut from: `git
/// merge-base <merge target> HEAD`, run in the attempt worktree BEFORE the
/// merge (spec: state/receipt-provenance). Trusted git op (af's own), so
/// the full environment is inherited — same invocation style as
/// [`changed_paths`]. `None` when git cannot answer (the receipt stays
/// honest rather than inventing a commit).
fn merge_base(wt_path: &Path, base_branch: &str) -> Option<String> {
    let out = crate::subprocess::run(
        "git",
        &[
            "merge-base".to_string(),
            base_branch.to_string(),
            "HEAD".to_string(),
        ],
        Some(wt_path),
        &[],
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(300),
    );
    if !out.passed() {
        return None;
    }
    Some(out.stdout.trim().to_string())
}

/// Paths changed on the attempt branch relative to the base branch's
/// merge-base (three-dot diff, so concurrent base advances are ignored).
/// Trusted git op (af's own), so the full environment is inherited.
/// `pub(crate)` so `af recover` re-validates an archived branch's scope
/// through the SAME helper the attempt path uses.
pub(crate) fn changed_paths(wt_path: &Path, base_branch: &str) -> Result<Vec<String>, String> {
    let out = crate::subprocess::run(
        "git",
        &[
            "diff".to_string(),
            "--name-only".to_string(),
            format!("{base_branch}...HEAD"),
        ],
        Some(wt_path),
        &[],
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(300),
    );
    if !out.passed() {
        return Err(format!(
            "cannot compute attempt diff ({base_branch}...HEAD): {}",
            out.combined().trim()
        ));
    }
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Changed paths no scope entry allows. An empty `scope` means "any file"
/// (current semantics). Uses the SAME matcher as the scheduler
/// (`crate::scheduler::scope_overlap`) so admission control and enforcement
/// agree on what "in scope" means. `pub(crate)` so `af recover` re-validates
/// an archived branch's scope against the scheduler's glob matcher.
pub(crate) fn scope_violations(changed: &[String], scope: &[String]) -> Vec<String> {
    if scope.is_empty() {
        return Vec::new();
    }
    changed
        .iter()
        .filter(|p| !scope.iter().any(|s| crate::scheduler::scope_overlap(p, s)))
        .cloned()
        .collect()
}

/// What a previous attempt of THIS task left behind that the next attempt
/// can start from, and whether that work is already in the worktree.
///
/// A capped or interrupted attempt archives its committed work on a
/// `<prefix>/<id>-rejected-…` branch and then has that branch (and its
/// worktree) cleared. Without this, the next attempt starts from an empty
/// tree and re-derives work it already paid for — the single largest waste
/// in the af-evidence campaign (ISSUE-5A attempt 1 hit the turn cap with
/// five healthy wip commits; the continuation re-derived them).
///
/// Seeding is decided WITHOUT the acceptance gate: the gate runs at the end
/// of the attempt like any other work, and a seed is judged by it like any
/// other commit. Scope decides seedability — an archive whose changed paths
/// the task's CURRENT `scope` does not cover is never seeded, because
/// seeding it would put out-of-scope work into the attempt (the same rule
/// pre-dispatch reuse applies, through the same [`scope_violations`]
/// matcher the scheduler enforces with).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seed {
    /// The archive to start the attempt branch at.
    pub branch: String,
    /// `true` when the worktree was CUT at that branch (the commits are
    /// already present, so the prompt must not tell the agent to restore
    /// them); `false` when the archive exists but was NOT seeded (the agent
    /// has to restore it by hand).
    pub seeded: bool,
}

/// The newest archive of `id` whose committed work the task's CURRENT scope
/// covers, as a seed for a FRESH worktree. `None` when there is no archive
/// or none of them is in scope.
///
/// `base` is the branch the archive's changed paths are measured against —
/// the same base the attempt's own scope check uses, so a path that is in
/// scope for the attempt is in scope for the seed. Best-effort: a git error
/// yields `None` (no seed), never a failed attempt — losing a seed costs
/// time, losing an attempt costs money.
pub fn seed_from_archives(
    repo: &Path,
    prefix: &str,
    id: &str,
    scope: &[String],
    base: Option<&str>,
) -> Option<Seed> {
    let branches = worktree::archived_branches(repo, prefix);
    let archive = worktree::newest_archived_branch(&branches, prefix, id)?;
    let base = base.unwrap_or("HEAD");
    // The archive's own changed paths, measured against the attempt's base.
    // A branch with no commits beyond base has nothing to seed.
    let ahead = git_ahead(repo, base, &archive)?;
    if ahead == 0 {
        return None;
    }
    let changed = changed_paths_of_branch(repo, base, &archive)?;
    if !scope_violations(&changed, scope).is_empty() {
        return None;
    }
    Some(Seed {
        branch: archive,
        seeded: true,
    })
}

/// Run one read-only git query against `repo` and return its trimmed stdout.
/// `None` on any git failure: every caller here treats a seed as a courtesy,
/// so a git error costs an opportunity, never an attempt.
fn git_query(repo: &Path, args: &[&str]) -> Option<String> {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = crate::subprocess::run(
        "git",
        &owned,
        Some(repo),
        // LC_ALL=C, like every other git call here: a de_DE orchestrator
        // must not change what these queries return.
        &[("LC_ALL".to_string(), "C".to_string())],
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(60),
    );
    if !out.passed() {
        return None;
    }
    Some(out.stdout.trim().to_string())
}

/// Commits `branch` has beyond `base` (0 when it has none). `None` on a git
/// error.
fn git_ahead(repo: &Path, base: &str, branch: &str) -> Option<u32> {
    git_query(repo, &["rev-list", "--count", &format!("{base}..{branch}")])?
        .parse()
        .ok()
}

/// Paths `branch` changes relative to `base` — the archive equivalent of
/// [`changed_paths`], which reads a checked-out worktree.
fn changed_paths_of_branch(repo: &Path, base: &str, branch: &str) -> Option<Vec<String>> {
    git_query(
        repo,
        &["diff", "--name-only", &format!("{base}...{branch}")],
    )
    .map(|out| {
        out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
}

/// Full agent child argv: optional sandbox wrapper prefix, then the CLI and
/// its arguments (sandbox layer 3; pure for testing).
/// Director consultation through a CLI worker (spec:
/// director/director-request-carries-the-campaign-state): the request
/// prompt is written to `<state dir>/prompts/director.md` and the worker
/// is spawned EXACTLY like a task attempt — command template or argv,
/// `sandbox_cmd`, agent env allowlist, `agent_timeout_s`, stall watchdog —
/// but with the repository root as cwd and NO worktree, gate or merge. The
/// model can only answer in text. Returns the raw `CmdOut`; lifting the
/// answer out of a `--mode json` stream is the caller's job
/// (`transcript::parse`).
#[allow(clippy::too_many_arguments)] // same consult plumbing, one more label
pub(crate) fn consult_cli(
    st: &Settings,
    store: &Store,
    worker: &Worker,
    label: &str,
    prompt: &str,
    round: u32,
    cwd: &Path,
    log: &dyn Fn(&str),
) -> CmdOut {
    // One prompt file per consultation (spec §3.2): `<label>-<n>.md` —
    // `director-<round>.md` for the director, `decide-<n>.md` for the
    // decision layer's decide worker (ADR-18).
    let name = format!("{label}-{round}.md");
    let prompt_path = std::path::absolute(store.prompt_dir().join(&name))
        .unwrap_or_else(|_| store.prompt_dir().join(&name));
    if let Some(parent) = prompt_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(&prompt_path, prompt) {
        log(&format!("director: write prompt: {e}"));
        return CmdOut {
            kind: crate::subprocess::CmdKind::NonZero,
            code: None,
            stdout: String::new(),
            stderr: format!("director: write prompt: {e}"),
        };
    }
    let using_command = worker.command.is_some();
    let (cmd, args) = match &worker.command {
        Some(tpl) => command_argv(tpl, &prompt_path),
        None => {
            let mut argv = spawn_argv(st, worker, &prompt_path).into_iter();
            let c = argv.next().unwrap_or_default();
            (c, argv.collect())
        }
    };
    let (env_pairs_static, env_allow) = agent_env(worker, &|k| std::env::var(k).ok());
    let env_pairs: Vec<(String, String)> = env_pairs_static
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let env_mode = if using_command {
        crate::subprocess::EnvMode::Inherit
    } else {
        crate::subprocess::EnvMode::Allowlist(env_allow)
    };
    let stall = (st.agent_stall_s > 0).then(|| Duration::from_secs(st.agent_stall_s));
    log(&format!("-- director worker {} --", worker.name));
    crate::subprocess::run_with_stall(
        &cmd,
        &args,
        Some(cwd),
        &env_pairs,
        env_mode,
        Duration::from_secs(st.agent_timeout_s),
        stall,
    )
}

fn spawn_argv(st: &Settings, worker: &Worker, prompt_path: &Path) -> Vec<String> {
    let mut argv = st.sandbox_cmd.clone();
    argv.push(worker.cli.clone());
    argv.push("--provider".to_string());
    argv.push(worker.provider.clone());
    argv.push("--model".to_string());
    argv.push(worker.model.clone());
    // JSON output mode (r9-token-capture): ask the agent CLI for its JSON
    // Lines transcript so token usage can be captured (see `transcript`).
    // Placed with the other built-in flags — BEFORE the worker's own
    // `args` (same last-wins rule: a worker can still override the mode)
    // and never after the `-p @file` handoff. Text mode adds nothing, so
    // its argv stays byte-identical to the legacy one.
    if worker.output == "json" {
        argv.push("--mode".to_string());
        argv.push("json".to_string());
    }
    // spec: worker-context-memory-mcp — mcp:false is an explicit opt-OUT:
    // pi (af's first-class CLI) documents `--no-mcp`, so it rides with the
    // built-in flags — after `--model`/`--mode`, BEFORE the worker's own
    // `args` (same last-wins rule) and never after the `-p @file` handoff.
    // Other CLIs are untouched (ADR-1: af never invents flags for unmodeled
    // CLIs); absent/true add nothing, so legacy argv stays byte-identical.
    if worker.mcp == Some(false) && worker.cli == "pi" {
        argv.push("--no-mcp".to_string());
    }
    // STABLE POSITION (do not move silently): the worker's extra `args` go
    // AFTER `--model M` and BEFORE `-p @file`. After the built-in flags so a
    // caller can override anything the earlier argv set (most CLIs take the
    // last occurrence of a repeated flag); before `-p` so the prompt
    // handoff always stays LAST — no extra arg can displace or swallow the
    // prompt file the orchestrator rendered. Entries are passed through
    // verbatim (CLI-agnostic per ADR-1).
    argv.extend(worker.args.iter().cloned());
    argv.push("-p".to_string());
    argv.push(format!("@{}", prompt_path.display()));
    argv
}

/// Full agent argv for the `command` template path: `{prompt}` → absolute
/// prompt-file path, then run via the platform shell (`sh -c` / `cmd /C`).
/// Pure for testing.
fn command_argv(tpl: &str, prompt_path: &Path) -> (String, Vec<String>) {
    let rendered = tpl.replace("{prompt}", &prompt_path.display().to_string());
    let (shell, flag) = crate::gate::shell();
    (shell.to_string(), vec![flag, rendered])
}

/// Read the configured prompt template. A miss is reported, not swallowed: a
/// launcher started `af run` from a different checkout, the legacy relative
/// path `prompts/worker.md` did not exist there, and every attempt then
/// warned that "the template omits {{NOTES}}" — describing the built-in
/// fallback, never saying the author's file was never read.
fn read_prompt_template(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| {
        let cwd = std::env::current_dir()
            .map(|c| c.display().to_string())
            .unwrap_or_else(|_| "?".into());
        format!(
            "prompt template {} not readable ({e}; cwd {cwd}) — using the built-in template; \
             set AF_PROMPT_FILE or run from the af repo",
            path.display()
        )
    })
}

/// Built-in prompt template used when `Settings.prompt_file` is unset
/// (missing/unreadable file ⇒ this constant). Carries every placeholder
/// (`{{TASK_ID}}`, `{{TASK_TITLE}}`, `{{SCOPE}}`, `{{ACCEPTANCE}}`,
/// `{{ACCEPT_CMD}}`, `{{MODEL}}`, `{{PROVIDER}}`) so a default-prompt agent
/// still sees its scope and the exact acceptance gate command. The native
/// harness (`cli: "builtin"` in `harness.rs`) exposes three builtin tools —
/// `bash` (platform shell via `gate::shell`), `write`, and `edit` — but the
/// template body stays tool-agnostic: CLI workers speak their own CLI, and
/// the builtin harness layers its own `SYSTEM_PROMPT` (which names those
/// tools) on top, so the tool surface lives in the harness, not here.
const DEFAULT_PROMPT: &str = r#"You are an autonomous coding agent working in a git worktree.

TASK ID: {{TASK_ID}}
TITLE: {{TASK_TITLE}}
ATTEMPT: {{ATTEMPT}} of {{MAX_ATTEMPTS}}
{{#SCOPE}}
Files you are allowed to modify:
{{SCOPE}}
{{/SCOPE}}
Acceptance criteria:
{{ACCEPTANCE}}

Acceptance gate command (run verbatim to verify this task):
{{ACCEPT_CMD}}

Work on TASK_ID only. Do not touch files outside the allowed scope.
{{#CONTEXT}}Task context:
{{CONTEXT}}
{{/CONTEXT}}
{{#NOTES}}Notes from the task's author:
{{NOTES}}
{{/NOTES}}
{{#MEMORY}}Persistent memory: use the memory_search/memory_store/memory_stats
tools to consult prior learnings before starting and to record durable
insights before finishing.
{{/MEMORY}}
{{#CONFLICT}}This is a merge-conflict retry: your earlier work is preserved on this
branch. Run `git rebase main`, resolve the conflicts named in the error
below (keep both sides), re-run the acceptance gate, and commit.
{{/CONFLICT}}{{PREVIOUS_ERROR}}
When done, make sure the acceptance criteria hold and your changes are
committed on the current branch."#;

/// Render the agent prompt for one task from the configured template
/// (missing file ⇒ built-in `DEFAULT_PROMPT`). Public as the pinned
/// contract surface for `tests/contract_prompt.rs` — every render path
/// must surface scope, id/title, and the exact gate command.
pub fn render_prompt(
    st: &Settings,
    task: &crate::config::Task,
    worker: &Worker,
    context: Option<&str>,
    attempt: u32,
    max_attempts: u32,
) -> String {
    render_prompt_with_kept_work(st, task, worker, context, attempt, max_attempts, None)
}

/// [`render_prompt`] plus the kept-work fact: `Some((branch, seeded))` when
/// the task has work preserved from an earlier attempt, where `seeded` says
/// whether the worktree was CUT at that branch (the work is present) or not
/// (the agent must restore it). `None` — every existing caller and the
/// default — renders no kept-work section at all.
pub fn render_prompt_with_kept_work(
    st: &Settings,
    task: &crate::config::Task,
    worker: &Worker,
    context: Option<&str>,
    attempt: u32,
    max_attempts: u32,
    kept_work: Option<(&str, bool)>,
) -> String {
    // A configured template wins; if it is unreadable/missing we fall back
    // to the built-in DEFAULT_PROMPT (which carries every placeholder).
    let custom = match read_prompt_template(&st.prompt_file) {
        Ok(t) => Some(t),
        Err(warning) => {
            eprintln!("af: warning: {warning}");
            None
        }
    };
    let template = custom.as_deref().unwrap_or(DEFAULT_PROMPT);
    let scope = if task.scope.is_empty() {
        "*".to_string()
    } else {
        task.scope.join("\n")
    };
    let acceptance = task
        .acceptance_prose
        .as_deref()
        .unwrap_or("(declared acceptance gate command)");
    // The EXACT shell command the acceptance gate will run (gate.rs) — the
    // agent must see it verbatim, not a prose paraphrase.
    let accept_cmd = task
        .accept
        .as_deref()
        .unwrap_or("(no acceptance gate command — manual task)");
    // Per-task crafted context (the operator's "mission" beyond the
    // acceptance prose): replaces `{{CONTEXT}}`; empty when the task
    // declares none. The `{{#CONTEXT}}…{{/CONTEXT}}` conditional section
    // drops entirely when unset.
    let task_context = task
        .context
        .as_ref()
        .map(crate::config::TaskContext::rendered);
    let has_context = task_context.as_ref().is_some_and(|c| !c.is_empty());
    // ADR-13 retry memory: the previous-attempts block. When the template
    // carries `{{PREVIOUS_ERROR}}` it is substituted INTO the token;
    // otherwise the block is appended at the end (legacy placement).
    // Attempt 1 has no block, so the token renders empty.
    let previous_error = context.unwrap_or("");
    // Kept work (spec: lifecycle/kept-work-is-named-in-the-retry-prompt):
    // rendered next to the previous-error block so a retry is told about the
    // archived work whether or not the error text mentions it.
    let kept_work = kept_work_context(kept_work).unwrap_or_default();
    // spec: worker-context-memory-mcp — attempt facts and capability
    // conditionals. `{{ATTEMPT}}`/`{{MAX_ATTEMPTS}}` orient a retry; the
    // `{{#CONFLICT}}` rebase section renders ONLY for a merge-conflict
    // retry (git's CONFLICT marker in the previous error — gate failures
    // and first attempts never see it); the `{{#MEMORY}}` capability
    // section renders ONLY for workers with `mcp: true`.
    let attempt_facts = attempt.to_string();
    let max_attempts_facts = max_attempts.to_string();
    let has_conflict = previous_error.contains("CONFLICT");
    let has_memory = worker.mcp == Some(true);
    let map = [
        ("{{TASK_ID}}", task.id.as_str()),
        ("{{TASK_TITLE}}", task.title.as_str()),
        ("{{SCOPE}}", &scope),
        ("{{ACCEPTANCE}}", acceptance),
        ("{{ACCEPT_CMD}}", accept_cmd),
        ("{{MODEL}}", worker.model.as_str()),
        ("{{PROVIDER}}", worker.provider.as_str()),
        ("{{CONTEXT}}", task_context.as_deref().unwrap_or("")),
        ("{{PREVIOUS_ERROR}}", previous_error),
        ("{{KEPT_WORK}}", kept_work.as_str()),
        ("{{ATTEMPT}}", attempt_facts.as_str()),
        ("{{MAX_ATTEMPTS}}", max_attempts_facts.as_str()),
        ("{{NOTES}}", task.notes.as_deref().unwrap_or("")),
    ];
    let mut out = template.to_string();
    for (k, v) in map {
        out = out.replace(k, v);
    }
    out = render_conditional_section(&out, "CONTEXT", has_context);
    out = render_conditional_section(&out, "CONFLICT", has_conflict);
    out = render_conditional_section(&out, "MEMORY", has_memory);
    let has_notes = task.notes.as_ref().is_some_and(|n| !n.trim().is_empty());
    out = render_conditional_section(&out, "NOTES", has_notes);
    out = strip_scope_markers(&out);

    // Hardening: a configured template that omits a placeholder would
    // silently drop the agent's file scope or acceptance gate (the exact
    // failure mode of the stray foreign template removed in f961ffe). Warn
    // on stderr and append the missing sections so scope/acceptance — and
    // the verbatim gate command — can never be silently dropped.
    if let Some(tpl) = &custom {
        let missing = |ph: &str| !tpl.contains(ph);
        if missing("{{SCOPE}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{SCOPE}}}} — appending file scope",
                st.prompt_file.display()
            );
            out.push_str(&format!("\n\n## File scope (auto-appended)\n{scope}\n"));
        }
        if missing("{{ACCEPTANCE}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{ACCEPTANCE}}}} — appending acceptance criteria",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Acceptance criteria (auto-appended)\n{acceptance}\n"
            ));
        }
        if missing("{{ACCEPT_CMD}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{ACCEPT_CMD}}}} — appending gate command",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Acceptance gate command (auto-appended)\n{accept_cmd}\n"
            ));
        }
        if has_notes && missing("{{NOTES}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{NOTES}}}} — appending task notes",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Notes (auto-appended)\n{}\n",
                task.notes.as_deref().unwrap_or("")
            ));
        }
        if has_context && !tpl.contains("{{CONTEXT}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{CONTEXT}}}} — appending task context",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Task context (auto-appended)\n{}\n",
                task_context.as_deref().unwrap_or("")
            ));
        }
    }

    // PREVIOUS_ERROR fallback: a template WITHOUT the token (including the
    // built-in historical behaviour) still gets the failure block appended
    // at the end — attempt 1 has no block, so nothing is appended.
    if !previous_error.is_empty()
        && custom
            .as_ref()
            .is_none_or(|t| !t.contains("{{PREVIOUS_ERROR}}"))
    {
        out.push_str(previous_error);
    }

    // KEPT_WORK fallback: same rule — a template without the token still gets
    // the section appended, and a template with nothing kept gets nothing.
    if !kept_work.is_empty() && custom.as_ref().is_none_or(|t| !t.contains("{{KEPT_WORK}}")) {
        out.push_str(&kept_work);
    }

    out
}

/// Remove the literal `{{#SCOPE}}` / `{{/SCOPE}}` conditional markers from
/// a rendered prompt — they are template punctuation, not agent-visible
/// content, and used to leak verbatim into the rendered text. Lines that
/// consist solely of a marker are dropped entirely; inline occurrences are
/// replaced with the empty string. A trailing newline is preserved.
fn strip_scope_markers(rendered: &str) -> String {
    let mut out = rendered
        .lines()
        .filter(|l| {
            let t = l.trim();
            t != "{{#SCOPE}}" && t != "{{/SCOPE}}"
        })
        .map(|l| l.replace("{{#SCOPE}}", "").replace("{{/SCOPE}}", ""))
        .collect::<Vec<_>>()
        .join("\n");
    if rendered.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Fold a `{{#NAME}}…{{/NAME}}` conditional section of a rendered prompt.
/// When `active` the two marker tokens are removed and the section's
/// content kept (the image of `strip_scope_markers` for an extra marker);
/// when `inactive` the WHOLE region — markers and content — is dropped, so
/// a code path that has nothing to contribute cannot leave a half-empty
/// labelled section (e.g. a task declaring no context still renders a
/// clean `{{CONTEXT}}`-less prompt). Applied to the rendered text AFTER
/// placeholder substitution, so the map-replaced `{{CONTEXT}}` value is
/// what the section contains (or empty). An unbalanced marker pair keeps
/// the remainder verbatim minus the opening marker — a hostile template
/// must never crash the renderer.
fn render_conditional_section(rendered: &str, name: &str, active: bool) -> String {
    let open = format!("{{{{#{name}}}}}");
    let close = format!("{{{{/{name}}}}}");
    if active {
        rendered
            .lines()
            .filter(|l| {
                let t = l.trim();
                t != open && t != close
            })
            .map(|l| l.replace(&open, "").replace(&close, ""))
            .collect::<Vec<_>>()
            .join("\n")
            + if rendered.ends_with('\n') { "\n" } else { "" }
    } else {
        let mut out = String::new();
        let mut rest = rendered;
        loop {
            match rest.find(&open) {
                None => {
                    out.push_str(rest);
                    break;
                }
                Some(i) => {
                    out.push_str(&rest[..i]);
                    rest = &rest[i + open.len()..];
                    match rest.find(&close) {
                        // Unbalanced: keep everything after the open marker.
                        None => {
                            out.push_str(rest);
                            break;
                        }
                        Some(j) => {
                            // Consume through the END of the close marker's
                            // line (whole-line sections and inline ones
                            // both collapse cleanly to the next line).
                            let after = &rest[j + close.len()..];
                            rest = match after.find('\n') {
                                Some(k) => &after[k + 1..],
                                None => "",
                            };
                        }
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Settings, Task};
    use crate::subprocess::CmdKind;
    use std::path::PathBuf;

    fn worker(api_key_env: Option<&str>) -> Worker {
        Worker {
            name: "w".into(),
            provider: "p".into(),
            model: "m".into(),
            api_key_env: api_key_env.map(str::to_string),
            output: "text".into(),
            args: Vec::new(),
            params_b: None,
            price_per_mtok_usd: None,
            ..Default::default()
        }
    }

    // spec: sandbox/agent-environment-allowlist#the-allowlisted-home-is-the-scratch-home
    #[test]
    fn agent_home_is_a_per_attempt_scratch_dir() {
        let dir = std::env::temp_dir().join(format!("af-home-{}", std::process::id()));
        let st = Settings {
            state_dir: dir.clone(),
            ..Default::default()
        };
        std::env::remove_var("AF_AGENT_HOME");
        let pair = agent_home(&st, "A", 3).expect("scratch home by default");
        assert_eq!(pair.0, "HOME");
        assert!(
            pair.1.ends_with("homes/A-3"),
            "the home is per-attempt: {}",
            pair.1
        );
        assert!(
            std::path::Path::new(&pair.1).is_dir(),
            "the scratch home is created"
        );
        remove_agent_home(&st, "A", 3);
        assert!(
            !std::path::Path::new(&pair.1).exists(),
            "the scratch home is removed with the attempt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: lifecycle/agent-homes-are-per-attempt-scratch#the-opt-out-is-explicit-and-logged
    #[test]
    fn agent_home_opt_out_is_explicit() {
        let dir = std::env::temp_dir().join(format!("af-home-opt-{}", std::process::id()));
        let st = Settings {
            state_dir: dir.clone(),
            ..Default::default()
        };
        std::env::set_var("AF_AGENT_HOME", "orchestrator");
        assert_eq!(
            agent_home(&st, "A", 1),
            None,
            "the opt-out sees the orchestrator's real home"
        );
        std::env::remove_var("AF_AGENT_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_env_exposes_only_worker_key_plus_git_hygiene() {
        let w = worker(Some("AF_TEST_KEY"));
        let lookup = |k: &str| match k {
            "AF_AGENT_ENV_PASSTHROUGH" => Some("A,B".into()),
            _ => None,
        };
        let (pairs, allow) = agent_env(&w, &lookup);
        // pairs is now Vec<(&'static str, &'static str)>
        assert!(pairs
            .iter()
            .any(|(k, v)| *k == "GIT_TERMINAL_PROMPT" && *v == "0"));
        assert!(pairs
            .iter()
            .any(|(k, v)| *k == "GIT_CONFIG_KEY_0" && *v == "credential.helper"));
        assert!(pairs
            .iter()
            .any(|(k, v)| *k == "GIT_CONFIG_VALUE_0" && v.is_empty()));
        assert!(
            allow.contains(&"AF_TEST_KEY".to_string()),
            "worker api key allowlisted"
        );
        assert!(allow.contains(&"PATH".to_string()));
        assert!(allow.contains(&"A".to_string()) && allow.contains(&"B".to_string()));
        assert!(!allow.contains(&"AF_OTHER_SECRET".to_string()));
    }

    #[test]
    fn agent_env_reads_legacy_tf_passthrough_as_fallback() {
        // The legacy name still works when the AF_* twin is unset.
        let lookup = |k: &str| match k {
            "TF_AGENT_ENV_PASSTHROUGH" => Some("C".to_string()),
            _ => None,
        };
        let (_pairs, allow) = agent_env(&worker(None), &lookup);
        assert!(
            allow.contains(&"C".to_string()),
            "legacy TF_AGENT_ENV_PASSTHROUGH passthrough applies"
        );
    }

    #[test]
    fn agent_env_without_api_key_has_no_key_slot() {
        let (pairs, allow) = agent_env(&worker(None), &|_| None);
        assert!(!allow.iter().any(|k| k.starts_with("AF_")));
        assert_eq!(pairs.len(), 4);
    }

    #[test]
    fn command_argv_substitutes_prompt_and_uses_platform_shell() {
        let (cmd, args) = command_argv(
            "opencode run -m m \"$(cat {prompt})\"",
            &PathBuf::from("/abs/state/prompts/A.md"),
        );
        let joined = format!("{cmd} {}", args.join(" "));
        assert!(joined.contains("/abs/state/prompts/A.md"), "{joined}");
        assert!(
            !joined.contains("{prompt}"),
            "placeholder replaced: {joined}"
        );
    }

    #[test]
    fn worker_command_field_parses_from_json() {
        let w: Worker = serde_json::from_str(
            r#"{"name":"w","provider":"p","model":"m","cli":"pi","command":"x {prompt}"}"#,
        )
        .unwrap();
        assert_eq!(w.command.as_deref(), Some("x {prompt}"));
        // Absent → None (legacy argv dispatch stays the default).
        let w2: Worker =
            serde_json::from_str(r#"{"name":"w","provider":"p","model":"m","cli":"pi"}"#).unwrap();
        assert!(w2.command.is_none());
    }

    #[test]
    fn spawn_argv_prepends_sandbox_wrapper() {
        let mut st = Settings::from_env();
        st.sandbox_cmd = vec!["echo".into(), "wrapped".into()];
        let argv = spawn_argv(&st, &worker(None), &PathBuf::from("p.md"));
        assert_eq!(&argv[..2], &["echo".to_string(), "wrapped".to_string()]);
        assert_eq!(argv[2], "pi");
        assert!(argv.contains(&"-p".to_string()) && argv.contains(&"@p.md".to_string()));

        st.sandbox_cmd.clear();
        let argv = spawn_argv(&st, &worker(None), &PathBuf::from("p.md"));
        assert_eq!(argv[0], "pi", "unset wrapper is a no-op");
    }

    // spec: config/worker-schema-loading#mcp-false-adds-the-pi-kill-switch
    // spec: config/worker-schema-loading#mcp-false-leaves-other-clis-untouched
    #[test]
    fn spawn_argv_no_mcp_only_for_pi_worker_with_mcp_false() {
        let mut st = Settings::from_env();
        st.sandbox_cmd = vec![];
        // spec: worker-context-memory-mcp — mcp:false + cli:"pi" appends
        // --no-mcp with the built-in flags, before args and always before
        // the -p @file handoff.
        let mut pi_off = worker(None);
        pi_off.cli = "pi".into();
        pi_off.mcp = Some(false);
        pi_off.args = vec!["--flag".into()];
        let argv = spawn_argv(&st, &pi_off, &PathBuf::from("p.md"));
        let nomcp = argv
            .iter()
            .position(|a| a == "--no-mcp")
            .expect("--no-mcp present");
        let model = argv.iter().position(|a| a == "--model").unwrap();
        let flag = argv.iter().position(|a| a == "--flag").unwrap();
        let p = argv.iter().position(|a| a == "-p").unwrap();
        assert!(nomcp > model, "--no-mcp follows --model: {argv:?}");
        assert!(flag > nomcp, "worker args follow --no-mcp: {argv:?}");
        assert_eq!(p, argv.len() - 2, "-p @file stays LAST: {argv:?}");

        // mcp:false on a non-pi CLI: no invented flags (ADR-1).
        let mut oc_off = worker(None);
        oc_off.cli = "opencode".into();
        oc_off.mcp = Some(false);
        let argv = spawn_argv(&st, &oc_off, &PathBuf::from("p.md"));
        assert!(!argv.contains(&"--no-mcp".to_string()), "{argv:?}");

        // mcp absent (legacy) and mcp true: byte-identical legacy argv.
        for mut w in [worker(None), worker(None)] {
            w.cli = "pi".into();
            let argv = spawn_argv(&st, &w, &PathBuf::from("p.md"));
            assert!(!argv.contains(&"--no-mcp".to_string()), "{argv:?}");
            w.mcp = Some(true);
            let argv = spawn_argv(&st, &w, &PathBuf::from("p.md"));
            assert!(!argv.contains(&"--no-mcp".to_string()), "{argv:?}");
        }
    }

    #[test]
    fn spawn_argv_adds_mode_json_only_in_json_output_mode() {
        let mut st = Settings::from_env();
        st.sandbox_cmd = vec![];
        // json mode: `--mode json` rides with the built-in flags — after
        // `--model M`, before the worker's own `args`, never after `-p`.
        let mut w = worker(None);
        w.output = "json".into();
        w.args = vec!["--flag".into()];
        let argv = spawn_argv(&st, &w, &PathBuf::from("p.md"));
        let mode = argv
            .iter()
            .position(|a| a == "--mode")
            .expect("--mode present in json mode");
        assert_eq!(argv[mode + 1], "json");
        let model = argv.iter().position(|a| a == "--model").unwrap();
        assert!(mode > model, "--mode follows --model: {argv:?}");
        let flag = argv.iter().position(|a| a == "--flag").unwrap();
        assert!(flag > mode, "worker args follow --mode: {argv:?}");
        let p = argv.iter().position(|a| a == "-p").unwrap();
        assert_eq!(p, argv.len() - 2, "-p @file stays LAST: {argv:?}");

        // text mode (the default): the legacy argv, byte-identical — no
        // --mode anywhere.
        let text = spawn_argv(&st, &worker(None), &PathBuf::from("p.md"));
        assert!(!text.contains(&"--mode".to_string()), "{text:?}");
        assert_eq!(text.last().unwrap(), "@p.md");
    }

    #[test]
    fn json_log_body_renders_appends_stderr_and_falls_back_to_raw() {
        let t = crate::transcript::parse(
            "{\"type\":\"message_end\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"usage\":{\"input\":1,\"output\":1,\"totalTokens\":2}}}\n",
        );
        // Rendered transcript + stderr appended verbatim.
        assert_eq!(
            json_log_body(&t, "RAW", "a warning on stderr"),
            "assistant: hi\nusage: 1 in, 1 out, 2 total\na warning on stderr"
        );
        // Nothing parsed: the raw stdout stays visible so a CLI that
        // ignored `--mode json` is still debuggable from the log.
        let empty = crate::transcript::Transcript::default();
        assert_eq!(
            json_log_body(&empty, "plain text output", ""),
            "plain text output"
        );
        // Nothing at all: nothing appended (the caller skips empty bodies).
        assert_eq!(json_log_body(&empty, "", ""), "");
    }

    fn receipt_of(task: &str, attempt: u32, outcome: &str, error: Option<&str>) -> Receipt {
        Receipt {
            task: task.into(),
            attempt,
            worker: "w".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: outcome.into(),
            error: error.map(|e| e.into()),
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        }
    }

    #[test]
    fn scope_violations_empty_scope_allows_any_file() {
        let changed = vec!["src/a.rs".to_string(), "docs/b.md".to_string()];
        assert!(scope_violations(&changed, &[]).is_empty());
    }

    #[test]
    fn scope_violations_flags_paths_no_entry_matches() {
        let changed = vec!["in_scope.txt".to_string(), "out_of_scope.txt".to_string()];
        let scope = vec!["in_scope.txt".to_string()];
        assert_eq!(
            scope_violations(&changed, &scope),
            vec!["out_of_scope.txt".to_string()]
        );
    }

    #[test]
    fn scope_violations_honors_glob_prefix_like_the_scheduler() {
        let changed = vec!["src/execute.rs".to_string(), "tests/x.rs".to_string()];
        let scope = vec!["src/*".to_string()];
        assert_eq!(
            scope_violations(&changed, &scope),
            vec!["tests/x.rs".to_string()]
        );
    }

    // spec: lifecycle/kept-work-is-named-in-the-retry-prompt
    // spec: lifecycle/kept-work-is-named-in-the-retry-prompt#a-seeded-attempt-says-the-work-is-present
    #[test]
    fn kept_work_names_the_seeded_branch_without_a_restore_instruction() {
        let out = kept_work_context(Some(("tf/A-rejected-3-100", true))).unwrap();
        assert!(
            out.contains("tf/A-rejected-3-100"),
            "names the branch: {out}"
        );
        assert!(out.contains("ALREADY"), "says the work is present: {out}");
        assert!(
            !out.contains("cherry-pick") && !out.contains("git checkout"),
            "a seeded attempt gets NO restore instruction: {out}"
        );
    }

    // spec: lifecycle/kept-work-is-named-in-the-retry-prompt#retry-prompt-names-the-kept-branch
    #[test]
    fn kept_work_gives_a_restore_instruction_when_not_seeded() {
        let out = kept_work_context(Some(("tf/A-rejected-3-100", false))).unwrap();
        assert!(
            out.contains("tf/A-rejected-3-100"),
            "names the branch: {out}"
        );
        assert!(
            out.contains("git cherry-pick <oldest>^..tf/A-rejected-3-100"),
            "gives the cherry-pick form: {out}"
        );
        assert!(
            out.contains("git checkout tf/A-rejected-3-100 -- ."),
            "gives the checkout form: {out}"
        );
        assert!(
            out.contains("does NOT contain"),
            "says the worktree lacks it: {out}"
        );
    }

    // spec: lifecycle/turn-cap-continuation-attempt#continuation-without-kept-work-starts-fresh
    #[test]
    fn kept_work_is_absent_when_nothing_was_kept() {
        assert_eq!(kept_work_context(None), None);
    }

    #[test]
    fn render_prompt_substitutes_the_kept_work_token() {
        let st = Settings::default();
        let task = Task {
            id: "A".into(),
            title: "t".into(),
            ..Default::default()
        };
        let worker = Worker {
            name: "w".into(),
            ..Default::default()
        };
        // Without the fact: no section at all.
        let plain = render_prompt(&st, &task, &worker, None, 2, 3);
        assert!(
            !plain.contains("## Work kept") && !plain.contains("## Work already"),
            "nothing kept renders no section: {plain}"
        );
        // Seeded: the work-is-present section.
        let seeded = render_prompt_with_kept_work(
            &st,
            &task,
            &worker,
            None,
            2,
            3,
            Some(("tf/A-rejected-1-5", true)),
        );
        assert!(seeded.contains("## Work already in your worktree"));
        assert!(seeded.contains("tf/A-rejected-1-5"));
        // Not seeded: the restore section.
        let unseeded = render_prompt_with_kept_work(
            &st,
            &task,
            &worker,
            None,
            2,
            3,
            Some(("tf/A-rejected-1-5", false)),
        );
        assert!(unseeded.contains("## Work kept from a previous attempt"));
        assert!(unseeded.contains("git cherry-pick"));
    }

    #[test]
    fn render_prompt_appends_kept_work_for_a_template_without_the_token() {
        let dir = std::env::temp_dir().join(format!("af-kept-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(&tpl, "TASK {{TASK_ID}}").unwrap();
        let st = Settings {
            prompt_file: tpl.clone(),
            ..Default::default()
        };
        let task = Task {
            id: "A".into(),
            title: "t".into(),
            ..Default::default()
        };
        let worker = Worker {
            name: "w".into(),
            ..Default::default()
        };
        let out = render_prompt_with_kept_work(
            &st,
            &task,
            &worker,
            None,
            2,
            3,
            Some(("tf/A-rejected-1-5", false)),
        );
        assert!(
            out.contains("git cherry-pick"),
            "a template without the token still gets the section: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_context_first_attempt_has_no_block() {
        assert!(failure_context(&[], "A", 1).is_none());
    }

    #[test]
    fn failure_context_lists_only_earlier_failures_of_this_task() {
        let rs = vec![
            receipt_of("A", 1, "failed", Some("agent exited NonZero (code 7)")),
            receipt_of("B", 1, "failed", Some("other task")),
            receipt_of("A", 2, "failed", Some("gate failed (exit 1)")),
            receipt_of("A", 3, "merged", None),
        ];
        let ctx = failure_context(&rs, "A", 3).unwrap();
        assert!(ctx.contains("attempt 1: agent exited NonZero (code 7)"));
        assert!(ctx.contains("attempt 2: gate failed (exit 1)"));
        assert!(!ctx.contains("other task"), "other tasks excluded");
        assert!(!ctx.contains("merged"), "merged attempts excluded");
    }

    #[test]
    // spec: lifecycle/retry-prompts-reuse-the-gate-failure-receipt#retry-prompt-shows-the-gate-s-failing-line
    fn failure_context_shows_gate_failing_tail() {
        // A gate-failure receipt carries the failing tail (change A), and
        // the retry prompt's "Previous attempts" block quotes it verbatim.
        let rs = vec![receipt_of(
            "A",
            1,
            "failed",
            Some("acceptance gate failed (exit 1): YAML-FAIL k8s/demo/deploy-drawio.yaml"),
        )];
        let ctx = failure_context(&rs, "A", 2).unwrap();
        assert!(
            ctx.contains("YAML-FAIL k8s/demo/deploy-drawio.yaml"),
            "retry prompt shows the gate's failing line: {ctx}"
        );
        assert!(
            ctx.contains("acceptance gate failed (exit 1)"),
            "retry prompt shows the gate exit code: {ctx}"
        );
    }

    #[test]
    // spec: lifecycle/retry-prompts-reuse-the-gate-failure-receipt#first-attempt-and-non-gate-failures-are-unchanged
    fn failure_context_first_attempt_has_no_block_for_gate_failure() {
        // A first attempt renders no "Previous attempts" block at all,
        // even when the failure is a gate failure.
        let rs = vec![receipt_of(
            "A",
            1,
            "failed",
            Some("acceptance gate failed (exit 1): YAML-FAIL"),
        )];
        assert!(
            failure_context(&rs, "A", 1).is_none(),
            "first attempt renders no previous-attempts block"
        );
    }

    fn receipt_with_contracts(
        task: &str,
        attempt: u32,
        outcome: &str,
        contracts: &[(&str, &str)],
    ) -> Receipt {
        Receipt {
            task: task.into(),
            attempt,
            worker: "w".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: outcome.into(),
            error: None,
            cost_micros: None,
            contracts: Some(
                contracts
                    .iter()
                    .map(|(name, verdict)| ContractVerdict {
                        contract: name.to_string(),
                        verdict: verdict.to_string(),
                    })
                    .collect(),
            ),
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        }
    }

    #[test]
    fn failure_context_appends_failing_contracts_from_prior_receipts() {
        let rs = vec![
            receipt_with_contracts("A", 1, "failed", &[("C-M1", "fail"), ("C-M2", "fail")]),
            receipt_with_contracts("B", 1, "failed", &[("C-OTHER", "fail")]),
        ];
        let ctx = failure_context(&rs, "A", 2).unwrap();
        assert!(ctx.contains("C-M1"), "failing contract seeded: {ctx}");
        assert!(ctx.contains("C-M2"), "failing contract seeded: {ctx}");
        assert!(
            !ctx.contains("C-OTHER"),
            "other task's contracts excluded: {ctx}"
        );
    }

    #[test]
    fn failure_context_skips_pass_contracts_and_omits_empty_failing_list() {
        let rs = vec![receipt_with_contracts(
            "A",
            1,
            "failed",
            &[("C-M1", "pass"), ("C-M2", "pass")],
        )];
        let ctx = failure_context(&rs, "A", 2).unwrap();
        assert!(
            !ctx.contains("failing contracts:"),
            "no failing line when all pass: {ctx}"
        );
        let rs2 = vec![receipt_with_contracts(
            "A",
            1,
            "failed",
            &[("C-M1", "pass"), ("C-M2", "fail")],
        )];
        let ctx2 = failure_context(&rs2, "A", 2).unwrap();
        assert!(ctx2.contains("C-M2"), "failing contract seeded: {ctx2}");
        assert!(!ctx2.contains("C-M1"), "passing contract excluded: {ctx2}");
    }

    #[test]
    fn outcome_name_maps_verified_to_verified_string() {
        // The production outcome→receipt-string mapping must treat a verified
        // attempt as "verified" (exercises the real `outcome_name` fn).
        assert_eq!(outcome_name(&Outcome::Verified), "verified");
        assert_eq!(outcome_name(&Outcome::Merged), "merged");
        assert_eq!(outcome_name(&Outcome::Failed("x".into())), "failed");
    }

    #[test]
    // spec: state/failure-class-on-receipts#provider-signal-reasons-classify-as-infra
    fn classify_failure_tags_infra_signals() {
        let infra = [
            "agent exited Timeout (code -)",
            "agent stalled: produced no output for 30s (stall window, AF_AGENT_STALL_S=30); killed before agent_timeout_s=3600",
            "agent exited Missing (code -)",
            "agent exited Killed (code -)",
            "harness: turn cap 12 reached",
            "harness: HTTP 429 Too Many Requests",
            "harness failed (ProviderError)",
            "cannot write prompt: read-only file system",
            "cannot commit the agent's uncommitted work: index.lock exists",
            "cannot compute attempt diff (main...HEAD): fatal: bad revision",
            // 2026-12-02: 24 tasks whose ids were not branch names died
            // here before any agent ran — and were booked as 24 verdicts against
            // the WORKER. The environment failed; the agent never started.
            "worktree add failed (NonZero): Preparing worktree (new branch 'tf/t hosts ai client')",
        ];
        for e in infra {
            assert_eq!(classify_failure(e), "infra", "expected infra for: {e}");
        }
    }

    #[test]
    // spec: state/failure-class-on-receipts#work-judgement-reasons-classify-as-agent
    fn classify_failure_tags_agent_signals() {
        let agent = [
            "agent exited NonZero (code 7)",
            "gate failed (exit 1): test -f DONE.txt",
            "scope violation: src/lib.rs outside scope [\"src/**\"]",
            "zero commits: attempt branch carries no commits beyond main; use the wildcard for empty scope if intended",
            "merge of tf/A-1-123 reported success but the base does not contain it",
            "no change produced",
        ];
        for e in agent {
            assert_eq!(classify_failure(e), "agent", "expected agent for: {e}");
        }
    }

    // spec: state/failure-class-on-receipts#a-gate-verdict-is-never-reclassified-by-its-own-output
    #[test]
    fn a_gate_verdict_is_never_reclassified_by_its_own_output() {
        // The af-evidence bug: the 22 signals ran against the WHOLE reason,
        // gate tail included, so a gate that merely PRINTED one of those
        // words while rejecting the work flipped a real verdict to `infra`.
        let verdicts = [
            "acceptance gate failed (exit 1): error[E0425]: cannot find value `x`",
            "acceptance gate failed (exit 1): error: unable to find missing dependency",
            "acceptance gate failed (exit 1): test timed out waiting for the service",
            "acceptance gate failed (exit 1): connection refused by the fixture",
            "acceptance gate failed (exit 1): worktree mismatch in the checkout",
            "acceptance gate failed (exit 1): killed by the test harness",
        ];
        for e in verdicts {
            assert_eq!(
                classify_failure(e),
                "agent",
                "a gate verdict stays a verdict, whatever it printed: {e}"
            );
        }
    }

    // spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#a-gate-infrastructure-failure-keeps-the-archive-salvageable
    // spec: state/failure-class-on-receipts#a-gate-infrastructure-failure-does-not-spend-the-budget
    // spec: state/failure-class-on-receipts#a-gate-that-could-not-run-is-infrastructure
    #[test]
    fn a_gate_that_could_not_run_is_infrastructure() {
        let infra = [
            // af-evidence ISSUE-5B attempt 3: every test panicked on a full
            // filesystem — the gate evaluated NOTHING and cost 3,079 s.
            "acceptance gate failed (exit 1): thread 'main' panicked at StorageFull",
            "acceptance gate failed (exit 1): No space left on device",
            "acceptance gate failed (exit 1): os error 28 (No space left on device)",
            // The gate binary could not start.
            "acceptance gate failed (exit 127): scripts/af-gate-remote.sh: command not found",
            "acceptance gate failed (exit 126): permission denied",
            // Killed by a signal / the accept timeout (no status at all).
            "acceptance gate failed (exit 137): (killed)",
            "acceptance gate failed (exit -): (accept timeout)",
        ];
        for e in infra {
            assert_eq!(
                classify_failure(e),
                "infra",
                "a gate that could not evaluate the work is infrastructure: {e}"
            );
            assert!(gate_infra_failure_or_none(e), "salvageable: {e}");
        }
    }

    // spec: state/failure-class-on-receipts#a-silent-gate-is-still-a-verdict
    #[test]
    fn a_silent_gate_is_still_a_verdict() {
        // af-evidence EV-5-DOCS: an acceptance command built from `grep -q`
        // printed NOTHING when it failed, so five attempts were lost to an
        // undiagnosable `(gate produced no output; exit 1)`. That marker is a
        // REAL verdict — a quiet failing grep is the gate rejecting the work —
        // so it must not be reclassified as infrastructure.
        let e = "acceptance gate failed (exit 1): (gate produced no output; exit 1)";
        assert_eq!(
            classify_failure(e),
            "agent",
            "a silent gate rejected the work"
        );
        assert!(
            !gate_infra_failure_or_none(e),
            "and it does not earn a budget credit"
        );
    }

    #[test]
    fn a_non_gate_reason_falls_through_to_the_signal_table() {
        // The gate rules apply ONLY to gate reasons; everything else keeps
        // the 22-signal classification untouched.
        assert_eq!(gate_infra_failure("agent exited Timeout (code -)"), None);
        assert_eq!(classify_failure("agent exited Timeout (code -)"), "infra");
        assert_eq!(gate_infra_failure("scope violation: x outside scope"), None);
        assert_eq!(classify_failure("scope violation: x"), "agent");
    }

    #[test]
    // spec: state/failure-class-on-receipts#a-cli-transport-abort-is-infra
    // spec: state/failure-class-on-receipts#a-silent-cli-death-is-named
    // receipt forensics (2026-11-24): 160 of 167 "agent"
    // failures were 5–7s transport aborts whose cause lived only in the
    // per-task log. With the last output line on the reason, the same
    // single classifier sees the real signal.
    fn classify_failure_reads_the_agents_last_output_line() {
        let infra = [
            "agent exited NonZero (code 1); last output: Request was aborted",
            "agent exited NonZero (code 1); last output: Error: socket hang up ECONNRESET",
            "agent exited NonZero (code 1); last output: 429 Too Many Requests",
            "agent exited NonZero (code 1); last output: provider empty response (no text, no tool_calls)",
            "agent produced no output (exit 1) after 5s",
            // The verbatim last line of the 164-death incident.
            "agent exited NonZero (code 1); last output: No API key found for openai.",
            "agent exited NonZero (code 1); last output: Error: Model \"tud/x\" not found for provider \"openai\"",
        ];
        for e in infra {
            assert_eq!(classify_failure(e), "infra", "expected infra for: {e}");
        }
        let agent = [
            "agent exited NonZero (code 1); last output: Error: file not found: foo.rs",
            "agent exited NonZero (code 1); last output: error: expected 3 arguments, found 2",
        ];
        for e in agent {
            assert_eq!(classify_failure(e), "agent", "expected agent for: {e}");
        }
    }

    #[test]
    // spec: state/failure-class-on-receipts#a-cli-crash-report-with-a-trailing-docs-pointer-names-the-cause
    fn last_output_line_picks_last_nonempty_line_strips_ansi_and_caps() {
        let mk = |s: &str, e: &str| CmdOut {
            kind: CmdKind::NonZero,
            code: Some(1),
            stdout: s.into(),
            stderr: e.into(),
        };
        // stderr after stdout wins (combined order); blank lines skipped.
        assert_eq!(
            last_output_line(&mk("step 1\nstep 2\n", "\nRequest was aborted\n")),
            Some("Request was aborted".into())
        );
        // ANSI colour escapes are stripped so the classifier sees words.
        assert_eq!(
            last_output_line(&mk("", "\u{1b}[31mError: socket hang up\u{1b}[0m")),
            Some("Error: socket hang up".into())
        );
        // Long lines are capped at 160 chars so the receipt stays readable.
        let long = "x".repeat(400);
        assert_eq!(last_output_line(&mk("", &long)).map(|l| l.len()), Some(160));
        // No output at all → None (caller emits the silent-death reason).
        assert_eq!(last_output_line(&mk("", " \n")), None);
        // The verbatim pi crash report of the 164-death incident:
        // the real cause sits ABOVE a trailing docs pointer. The cause wins
        // over the literal last line — this is the whole point of the fix.
        let incident = "Warning: Model \"tud/x\" not found for provider \"openai\". Using custom model id.\n\
                       No API key found for openai.\n\nUse /login to log into a provider via OAuth or API key. See:\n  \
                       /home/u/.bun/install/global/node_modules/pi/docs/providers.md\n  \
                       /home/u/.bun/install/global/node_modules/pi/docs/models.md";
        let line = last_output_line(&mk("", incident)).unwrap();
        // Either cause line is right; the trailing docs pointer is wrong.
        assert!(
            line.contains("No API key") || line.contains("not found for provider"),
            "got a non-cause line: {line}"
        );
        assert_eq!(
            classify_failure(&format!(
                "agent exited NonZero (code 1); last output: {line}"
            )),
            "infra"
        );
    }

    #[test]
    // spec: lifecycle/turn-cap-escalation-on-retry#non-cap-retries-keep-the-configured-cap
    fn escalate_turns_no_prior_cap_failure_passes_base_through() {
        let rs = vec![
            receipt_of("A", 1, "failed", Some("agent exited NonZero (code 7)")),
            receipt_of("A", 2, "failed", Some("gate failed (exit 1)")),
        ];
        assert_eq!(escalate_turns(&rs, "A", 3, Some(12)), Some(12));
        assert_eq!(escalate_turns(&rs, "A", 3, None), None);
    }

    #[test]
    // spec: lifecycle/turn-cap-escalation-on-retry
    // spec: lifecycle/turn-cap-escalation-on-retry#retry-after-turn-cap-death-doubles-the-budget
    // spec: lifecycle/turn-cap-escalation-on-retry#escalation-survives-resume
    fn escalate_turns_doubles_after_cap_death() {
        let rs = vec![receipt_of(
            "A",
            1,
            "failed",
            Some("harness: turn cap 12 reached"),
        )];
        assert_eq!(escalate_turns(&rs, "A", 2, Some(12)), Some(24));
        // even when the config said None, the evidence drives the budget
        assert_eq!(escalate_turns(&rs, "A", 2, None), Some(24));
    }

    #[test]
    // spec: lifecycle/turn-cap-escalation-on-retry#escalation-is-bounded
    fn escalate_turns_takes_the_max_and_clamps_at_ceiling() {
        let rs = vec![
            receipt_of("A", 1, "failed", Some("harness: turn cap 12 reached")),
            receipt_of("A", 2, "failed", Some("harness: turn cap 128 reached")),
        ];
        assert_eq!(escalate_turns(&rs, "A", 3, Some(12)), Some(128));
    }

    #[test]
    // The bound must sit ABOVE the worker's own cap: with max_turns 160 and a
    // prior cap of 160, "escalation" clamped to 128 and gave the retry LESS
    // than the attempt that died (2026-12-02 line-item, attempt 4).
    fn escalate_turns_never_goes_below_the_configured_cap() {
        let rs = vec![receipt_of(
            "A",
            2,
            "failed",
            Some("harness: turn cap 160 reached"),
        )];
        assert_eq!(escalate_turns(&rs, "A", 5, Some(160)), Some(320));
    }

    #[test]
    fn escalate_turns_ignores_other_tasks_and_other_errors() {
        let rs = vec![
            receipt_of("B", 1, "failed", Some("harness: turn cap 64 reached")),
            receipt_of("A", 1, "merged", Some("harness: turn cap 64 reached")),
        ];
        assert_eq!(escalate_turns(&rs, "A", 2, Some(12)), Some(12));
    }

    #[test]
    fn render_prompt_uses_custom_template_when_configured() {
        let dir = std::env::temp_dir().join(format!("af-prompt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(
            &tpl,
            "# {{TASK_ID}}: {{TASK_TITLE}}
scope: {{SCOPE}}
accept: {{ACCEPTANCE}}
model {{MODEL}}/{{PROVIDER}}
",
        )
        .unwrap();
        let st = crate::config::Settings {
            repo_dir: dir.clone(),
            state_dir: dir.clone(),
            worktree_root: dir.clone(),
            max_parallel: 1,
            branch_prefix: "tf".into(),
            poll_secs: 1,
            agent_max_turns: 0,
            gate_env: vec![],
            tasks_file: dir.join("t.json"),
            workers_file: dir.join("w.json"),
            prompt_file: tpl.clone(),
            agent_timeout_s: 60,
            agent_stall_s: 0,
            max_wall_clock_s: 0,
            max_tokens: 0,
            sandbox_cmd: vec![],
        };
        let task = crate::config::Task {
            id: "X1".into(),
            title: "do things".into(),
            scope: vec!["a.md".into(), "b.md".into()],
            acceptance_prose: Some("test -f done".into()),
            ..Default::default()
        };
        let worker = crate::config::Worker {
            name: "w".into(),
            provider: "openai".into(),
            model: "gpt-x".into(),
            enabled: true,
            cli: "c".into(),
            output: "text".into(),
            args: Vec::new(),
            params_b: None,
            price_per_mtok_usd: None,
            ..Default::default()
        };
        let out = render_prompt(
            &st,
            &task,
            &worker,
            Some(
                "

## Previous attempts on this task
- attempt 1: boom
",
            ),
            1,
            3,
        );
        assert!(out.contains("# X1: do things"));
        assert!(
            out.contains(
                "a.md
b.md"
            ),
            "scope list joined"
        );
        assert!(out.contains("test -f done"));
        assert!(out.contains("gpt-x/openai"));
        assert!(out.contains("attempt 1: boom"), "context appended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_accept_report_reads_verdict_map_sorted_by_key() {
        let dir = std::env::temp_dir().join(format!("af-accept-rep-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(
            dir.join("accept_report.json"),
            r#"{"C-M2":"fail","C-M1":"pass","C-A1":"pass"}"#,
        )
        .unwrap();
        let got = parse_accept_report(&dir).unwrap();
        // Sorted by contract key: C-A1, C-M1, C-M2.
        let keys: Vec<&str> = got.iter().map(|c| c.contract.as_str()).collect();
        assert_eq!(keys, vec!["C-A1", "C-M1", "C-M2"]);
        assert_eq!(got[0].verdict, "pass");
        assert_eq!(got[1].verdict, "pass");
        assert_eq!(got[2].verdict, "fail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_accept_report_missing_file_returns_none() {
        let dir = std::env::temp_dir().join(format!("af-accept-miss-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        assert!(
            parse_accept_report(&dir).is_none(),
            "missing report is best-effort"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_accept_report_bad_json_returns_none() {
        let dir = std::env::temp_dir().join(format!("af-accept-bad-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("accept_report.json"), "not json").unwrap();
        assert!(parse_accept_report(&dir).is_none(), "bad report is ignored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_accept_report_non_string_value_returns_none() {
        let dir = std::env::temp_dir().join(format!("af-accept-nonstr-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("accept_report.json"), r#"{"C-M1":1}"#).unwrap();
        assert!(
            parse_accept_report(&dir).is_none(),
            "non-string verdict is ignored"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_accept_report_empty_object_returns_none() {
        let dir = std::env::temp_dir().join(format!("af-accept-empty-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("accept_report.json"), r#"{}"#).unwrap();
        assert!(
            parse_accept_report(&dir).is_none(),
            "empty report is ignored"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn settings_with_prompt_file(prompt_file: PathBuf) -> Settings {
        let mut st = Settings::from_env();
        st.prompt_file = prompt_file;
        st
    }

    /// A task's `notes` reach the agent: through `{{NOTES}}` when the template
    /// has it, appended when a custom template omits it (the hardening contract
    /// every other placeholder gets). Before this, serde dropped the field.
    #[test]
    fn missing_prompt_template_is_reported_not_swallowed() {
        let d = std::env::temp_dir().join(format!("af-prompt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let e = read_prompt_template(&d.join("prompts/worker.md")).unwrap_err();
        assert!(e.contains("not readable"), "{e}");
        assert!(e.contains("using the built-in template"), "{e}");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("t.md"), "hi {{NOTES}}").unwrap();
        assert_eq!(
            read_prompt_template(&d.join("t.md")).unwrap(),
            "hi {{NOTES}}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn prompt_carries_task_notes_and_appends_when_the_template_omits_the_placeholder() {
        let base = crate::config::Task {
            id: "N1".into(),
            title: "noted".into(),
            notes: Some("Consult the graph before planning.".into()),
            ..Default::default()
        };
        // Built-in template: the NOTES section renders, nothing is appended.
        let out = render_prompt(&Settings::default(), &base, &worker(None), None, 1, 3);
        assert!(out.contains("Consult the graph before planning."), "{out}");
        assert!(
            !out.contains("{{#NOTES}}") && !out.contains("{{NOTES}}"),
            "{out}"
        );
        // Custom template without the placeholder: appended, so notes are never
        // silently dropped.
        let dir = std::env::temp_dir().join(format!("af-notes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("worker.md");
        std::fs::write(
            &path,
            "T: {{TASK_ID}}\n{{SCOPE}}\n{{ACCEPTANCE}}\n{{ACCEPT_CMD}}\n",
        )
        .unwrap();
        let out = render_prompt(
            &settings_with_prompt_file(path.clone()),
            &base,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            out.contains("## Notes (auto-appended)\nConsult the graph before planning."),
            "{out}"
        );
        // No notes: no section, no append.
        let bare = crate::config::Task {
            notes: None,
            ..base.clone()
        };
        let out = render_prompt(
            &settings_with_prompt_file(path),
            &bare,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(!out.contains("Notes"), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prompt_includes_accept_command() {
        let task = crate::config::Task {
            id: "G1".into(),
            title: "gate task".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("cargo test --all-features --locked".into()),
            ..Default::default()
        };
        // Default template (configured prompt file does not exist).
        let st = settings_with_prompt_file(PathBuf::from("no-such-default-template.md"));
        let out = render_prompt(&st, &task, &worker(None), None, 1, 3);
        assert!(
            out.contains("cargo test --all-features --locked"),
            "default prompt must embed the task's exact accept gate command"
        );
        // Custom template using the {{ACCEPT_CMD}} placeholder.
        let dir = std::env::temp_dir().join(format!("af-accept-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(&tpl, "run this: {{ACCEPT_CMD}}\n").unwrap();
        let out = render_prompt(
            &settings_with_prompt_file(tpl.clone()),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            out.contains("cargo test --all-features --locked"),
            "custom template must embed the task's exact accept gate command"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_prompt_strips_scope_conditional_markers() {
        let task = crate::config::Task {
            id: "S1".into(),
            title: "strip markers".into(),
            scope: vec!["a.rs".into()],
            accept: Some("true".into()),
            ..Default::default()
        };
        // DEFAULT_PROMPT itself contains the markers — they must not survive.
        assert!(DEFAULT_PROMPT.contains("{{#SCOPE}}"));
        let st = settings_with_prompt_file(PathBuf::from("no-such-default-template.md"));
        let out = render_prompt(&st, &task, &worker(None), None, 1, 3);
        assert!(!out.contains("{{#SCOPE}}"), "opening marker stripped");
        assert!(!out.contains("{{/SCOPE}}"), "closing marker stripped");
        assert!(out.contains("Files you are allowed to modify:"));
        assert!(out.contains("a.rs"), "scope content survives the strip");
    }

    #[test]
    fn render_prompt_appends_missing_scope_and_acceptance_for_custom_template() {
        let dir = std::env::temp_dir().join(format!("af-missing-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // Template carries NO {{SCOPE}}, {{ACCEPTANCE}} or {{ACCEPT_CMD}} —
        // the f961ffe failure mode: placeholders silently unsubstituted.
        let tpl = dir.join("bare.md");
        std::fs::write(&tpl, "Task {{TASK_ID}}: {{TASK_TITLE}}\n").unwrap();
        let task = crate::config::Task {
            id: "M1".into(),
            title: "missing placeholders".into(),
            scope: vec!["src/one.rs".into(), "src/two.rs".into()],
            accept: Some("cargo test --test cli".into()),
            acceptance_prose: Some("cli suite green".into()),
            ..Default::default()
        };
        let out = render_prompt(
            &settings_with_prompt_file(tpl.clone()),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            out.contains("src/one.rs\nsrc/two.rs"),
            "scope appended even though template omits {{SCOPE}}"
        );
        assert!(
            out.contains("cli suite green"),
            "acceptance appended even though template omits {{ACCEPTANCE}}"
        );
        assert!(
            out.contains("cargo test --test cli"),
            "gate command appended even though template omits {{ACCEPT_CMD}}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/prompt-rendering#task-context-is-injected
    fn render_prompt_injects_task_context() {
        use crate::config::TaskContext;
        let task = crate::config::Task {
            id: "C1".into(),
            title: "context task".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            context: Some(TaskContext::Text("read docs/CONVENTIONS.md first".into())),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-ctx-inj-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(&tpl, "## Context\n{{CONTEXT}}\n").unwrap();
        let out = render_prompt(
            &settings_with_prompt_file(tpl),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            out.contains("read docs/CONVENTIONS.md first"),
            "{{CONTEXT}} must be replaced by the task's context"
        );
        assert!(!out.contains("{{CONTEXT}}"), "no placeholder may leak");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/prompt-rendering#conditional-context-section-vanishes-when-unset
    fn render_prompt_conditional_context_section_drops_when_unset() {
        let task = crate::config::Task {
            id: "C2".into(),
            title: "no context".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            // context deliberately absent
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-ctx-drop-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(
            &tpl,
            "Task header\n{{#CONTEXT}}Remember:{{CONTEXT}}{{/CONTEXT}}\ntail\n",
        )
        .unwrap();
        let out = render_prompt(
            &settings_with_prompt_file(tpl),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            !out.contains("{{#CONTEXT}}"),
            "opening conditional marker must not leak"
        );
        assert!(
            !out.contains("{{/CONTEXT}}"),
            "closing conditional marker must not leak"
        );
        assert!(
            !out.contains("Remember:"),
            "the whole section drops when the task declares no context"
        );
        assert!(
            out.contains("Task header") && out.contains("tail"),
            "rest preserved"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/prompt-rendering#conditional-context-section-vanishes-when-unset
    fn render_prompt_conditional_context_section_stays_when_set() {
        use crate::config::TaskContext;
        let task = crate::config::Task {
            id: "C3".into(),
            title: "with context".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            context: Some(TaskContext::Text("read CONVENTIONS".into())),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-ctx-keep-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(&tpl, "{{#CONTEXT}}Remember:{{CONTEXT}}{{/CONTEXT}}\n").unwrap();
        let out = render_prompt(
            &settings_with_prompt_file(tpl),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            out.contains("Remember:read CONVENTIONS"),
            "active section keeps its content with the context substituted"
        );
        assert!(
            !out.contains("{{#CONTEXT}}") && !out.contains("{{/CONTEXT}}"),
            "markers stripped when active"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/prompt-rendering#a-task-context-template-that-omits-the-placeholder-is-repaired
    fn render_prompt_appends_task_context_when_template_omits_placeholder() {
        use crate::config::TaskContext;
        let task = crate::config::Task {
            id: "C4".into(),
            title: "context task".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            context: Some(TaskContext::Text("no placeholder here".into())),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-ctx-append-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // Template carries NO {{CONTEXT}} — the context must not be dropped.
        let tpl = dir.join("bare.md");
        std::fs::write(&tpl, "Task {{TASK_ID}}: {{TASK_TITLE}}\n").unwrap();
        let out = render_prompt(
            &settings_with_prompt_file(tpl.clone()),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            out.contains("## Task context") && out.contains("no placeholder here"),
            "context appended as a Task context section"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/prompt-rendering#retry-prompt-names-the-earlier-failure
    fn render_prompt_previous_error_substitutes_into_token() {
        let task = crate::config::Task {
            id: "P1".into(),
            title: "retry".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-prev-inj-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        // Token SITS in the middle of the template: substitution must land
        // THERE, not be double-appended at the end.
        std::fs::write(&tpl, "Head\n{{PREVIOUS_ERROR}}\nFoot\n").unwrap();
        let block = "\n## Previous attempts\n- attempt 1: gate boom\n";
        let out = render_prompt(
            &settings_with_prompt_file(tpl),
            &task,
            &worker(None),
            Some(block),
            1,
            3,
        );
        assert!(out.contains("Head\n"), "head preserved");
        assert!(out.contains("attempt 1: gate boom"), "block substituted");
        assert!(out.contains("\nFoot\n"), "foot preserved after the block");
        assert!(!out.contains("{{PREVIOUS_ERROR}}"), "no token may leak");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    // spec: lifecycle/prompt-rendering#first-attempt-has-no-history-block
    fn render_prompt_previous_error_renders_empty_on_first_attempt() {
        let task = crate::config::Task {
            id: "P2".into(),
            title: "first try".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-prev-none-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tpl = dir.join("tpl.md");
        std::fs::write(&tpl, "Head\n{{PREVIOUS_ERROR}}\nFoot\n").unwrap();
        // Attempt 1: no failure block at all (None).
        let out = render_prompt(
            &settings_with_prompt_file(tpl),
            &task,
            &worker(None),
            None,
            1,
            3,
        );
        assert!(
            !out.contains("{{PREVIOUS_ERROR}}"),
            "token renders empty on attempt 1"
        );
        assert!(!out.contains("Previous attempts"), "no history block");
        assert!(out.contains("Head\n\nFoot\n") || out.contains("Head") && out.contains("Foot"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- gate_error_tail (A: receipt tail) ---

    #[test]
    // spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
    fn gate_error_tail_returns_last_line_of_gate_output() {
        let banner =
            "warning: ".to_string() + &"x".repeat(120) + "\n" + "warning: " + &"y".repeat(120);
        let combined = format!("{banner}\nYAML-FAIL k8s/demo/deploy-drawio.yaml");
        let err = format!("acceptance gate failed (exit 1): {}", combined);
        let tail = gate_error_tail(&err).expect("gate failure");
        assert!(
            tail.starts_with("acceptance gate failed (exit 1):"),
            "prefix preserved: {tail}"
        );
        assert!(
            tail.ends_with("YAML-FAIL k8s/demo/deploy-drawio.yaml"),
            "tail is the last line, not the banner: {tail}"
        );
        assert!(!tail.contains("warning: xxxxx"), "banner dropped");
    }

    #[test]
    // spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
    fn gate_error_tail_folds_to_200_chars_on_line_boundaries() {
        let line = "x".repeat(80);
        let combined = format!("{line}\n{line}\n{line}\nYAML-FAIL final");
        let err = format!("acceptance gate failed (exit 1): {}", combined);
        let tail = gate_error_tail(&err).expect("gate failure");
        let body = tail
            .strip_prefix("acceptance gate failed (exit 1): ")
            .unwrap();
        assert!(
            body.chars().count() <= 200,
            "body ≤200 chars: {}",
            body.chars().count()
        );
        assert!(
            body.starts_with('x'),
            "folded to a line boundary, not mid-line"
        );
        assert!(body.ends_with("YAML-FAIL final"), "last line preserved");
    }

    #[test]
    // spec: state/cost-receipts#silent-gate-failure-names-the-missing-output
    fn gate_error_tail_returns_marker_for_empty_output() {
        let err = "acceptance gate failed (exit 1):";
        let tail = gate_error_tail(err).expect("gate failure");
        assert_eq!(
            tail,
            "acceptance gate failed (exit 1): (gate produced no output; exit 1)"
        );
    }

    #[test]
    fn gate_error_tail_returns_none_for_non_gate() {
        assert!(gate_error_tail("harness: turn cap 16 reached").is_none());
        assert!(gate_error_tail("provider error: 429 rate limit").is_none());
        assert!(gate_error_tail("").is_none());
    }

    #[test]
    fn gate_error_tail_strips_work_kept_suffix() {
        let combined = "YAML-FAIL k8s/demo/deploy-drawio.yaml";
        let err = format!(
            "acceptance gate failed (exit 1): {}; work kept on branch tf/T1-3",
            combined
        );
        let tail = gate_error_tail(&err).expect("gate failure");
        assert!(
            tail.ends_with("YAML-FAIL k8s/demo/deploy-drawio.yaml"),
            "kept suffix stripped, tail is the gate output: {tail}"
        );
        assert!(
            !tail.contains("work kept on branch"),
            "kept suffix not in tail"
        );
    }

    #[test]
    // spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
    fn gate_error_tail_preserves_exit_code_dash() {
        let err = "acceptance gate failed (exit -): something went wrong";
        let tail = gate_error_tail(err).expect("gate failure");
        assert!(
            tail.starts_with("acceptance gate failed (exit -):"),
            "dash exit code preserved: {tail}"
        );
    }

    // ── spec: worker-context-memory-mcp — attempt facts / CONFLICT / MEMORY ──

    fn render_tpl(tpl: &str, context: Option<&str>, mcp: Option<bool>) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "af-ctxm-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tpl.md");
        std::fs::write(&path, tpl).unwrap();
        let task = crate::config::Task {
            id: "CM1".into(),
            title: "context task".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            ..Default::default()
        };
        let mut w = worker(None);
        w.mcp = mcp;
        let out = render_prompt(&settings_with_prompt_file(path), &task, &w, context, 2, 4);
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    // spec: lifecycle/prompt-rendering#attempt-facts-render-on-every-attempt
    fn render_prompt_attempt_facts_substitute() {
        let out = render_tpl("A={{ATTEMPT}} M={{MAX_ATTEMPTS}}\n", None, None);
        assert!(
            out.contains("A=2 M=4"),
            "attempt facts substituted: {out:?}"
        );
        assert!(!out.contains("{{"), "no token leaks: {out:?}");
    }

    #[test]
    // spec: lifecycle/prompt-rendering#conflict-guidance-only-for-merge-conflict-retries
    fn render_prompt_conflict_section_only_for_conflict_retries() {
        let tpl = "{{#CONFLICT}}REBASE-NOW{{/CONFLICT}}\n";
        let first = render_tpl(tpl, None, None);
        assert!(!first.contains("REBASE-NOW"), "first attempt drops section");
        let gate_fail = render_tpl(
            tpl,
            Some("- attempt 1: acceptance gate failed (exit 1): boom\n"),
            None,
        );
        assert!(
            !gate_fail.contains("REBASE-NOW"),
            "gate-failure retry drops section"
        );
        let conflict = render_tpl(
            tpl,
            Some("- attempt 1: merge of tf/CM1 failed: CONFLICT (content): src/lib.rs\n"),
            None,
        );
        assert!(
            conflict.contains("REBASE-NOW"),
            "conflict retry keeps section"
        );
    }

    #[test]
    // spec: lifecycle/prompt-rendering#memory-guidance-only-for-memory-enabled-workers
    fn render_prompt_memory_section_gated_on_worker_mcp() {
        let tpl = "{{#MEMORY}}MEM-GUIDE{{/MEMORY}}\n";
        assert!(
            render_tpl(tpl, None, Some(true)).contains("MEM-GUIDE"),
            "mcp:true renders"
        );
        assert!(
            !render_tpl(tpl, None, None).contains("MEM-GUIDE"),
            "absent drops"
        );
        assert!(
            !render_tpl(tpl, None, Some(false)).contains("MEM-GUIDE"),
            "false drops"
        );
    }

    #[test]
    // spec: lifecycle/prompt-rendering#memory-guidance-only-for-memory-enabled-workers
    fn shipped_worker_md_renders_all_conditionals_both_states() {
        // The shipped template must render clean in every state: no
        // conditional markers leak, and the MEMORY section appears only
        // for mcp-enabled workers.
        let task = crate::config::Task {
            id: "CM2".into(),
            title: "shipped template".into(),
            scope: vec!["src/lib.rs".into()],
            accept: Some("true".into()),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("af-shipped-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let conflict_ctx = "\n## Previous attempts\n- attempt 1: merge of tf/CM2 failed: CONFLICT (content): src/lib.rs\n";
        for (mcp, ctx) in [
            (None, None),
            (None, Some(conflict_ctx)),
            (Some(true), None),
            (Some(false), Some(conflict_ctx)),
        ] {
            let mut w = worker(None);
            w.mcp = mcp;
            let out = render_prompt(
                &settings_with_prompt_file(PathBuf::from("prompts/worker.md")),
                &task,
                &w,
                ctx,
                1,
                3,
            );
            assert!(!out.contains("{{"), "no marker leak (mcp={mcp:?}): {out:?}");
            assert_eq!(
                out.contains("memory_search"),
                mcp == Some(true),
                "memory guidance gating"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
