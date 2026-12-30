//! Gate/failure vocabulary: failure classification, infra detection and
//! gate-output tailing shared by the attempt path, the run loop and reuse.

use super::Outcome;
use crate::subprocess::CmdOut;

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
pub(crate) fn outcome_name(o: &Outcome) -> &'static str {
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
        // Transport vocabulary CLI agents print on the way down (World-Office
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
        // exits 1: the 164-death World-Office incident was literally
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
    // A silent gate's reason carries the verbatim accept command after
    // `ACCEPT_ECHO_MARKER` (SI-SILENT-GATE diagnostics). The echo is
    // operator config, not gate output: a log-scanning gate like
    // `! grep -q "command not found" build.log` must not flip its own
    // silent verdict to infra because its TEXT matches a host-fault
    // signal, so the scan below sees only what the gate itself printed —
    // nothing, in the echo case. Classification semantics are locked.
    let body = match body.split_once(ACCEPT_ECHO_MARKER) {
        Some((gate_text, _)) => gate_text,
        None => body,
    };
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

/// The class of a failed attempt, as a typed value: `Infra` when the
/// infrastructure failed (a gate that could not evaluate the work —
/// StorageFull, `command not found`, a kill or the accept timeout — or any
/// other infra signal), `Agent` when the work itself was judged wrong or
/// missing (an ordinary gate verdict, a scope violation, …). `Gate` is not a
/// separate arm: an ordinary gate verdict IS `Agent` (the gate's words never
/// override its verdict), and a gate that could not evaluate IS `Infra` —
/// the same two-class vocabulary the receipts persist.
///
/// ADDITIVE twin of [`classify_failure`], which remains the single source of
/// truth: `of` re-derives the class through it, and `as_str` returns the
/// byte-identical receipt strings, so the typed and string forms can never
/// drift. Consumers that would otherwise string-match `"infra"` (status
/// board tags, budget-credit bookkeeping, reuse-salvage eligibility) match
/// this enum instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The infrastructure failed — never a verdict on the work or the worker.
    /// A gate-infrastructure failure additionally does not spend the task's
    /// retry budget (see `gate_infra_failure_or_none`) and keeps its kept
    /// work salvage-eligible.
    Infra,
    /// The work itself was judged wrong or missing (a gate verdict, a scope
    /// violation, a merge-verification failure, …).
    Agent,
}

impl FailureClass {
    /// Classify a failed attempt's reason exactly as [`classify_failure`]
    /// does — one decision, two carriers.
    pub fn of(error: &str) -> FailureClass {
        match classify_failure(error) {
            "infra" => FailureClass::Infra,
            _ => FailureClass::Agent,
        }
    }

    /// The receipt string form (`"infra"`/`"agent"`), byte-identical to what
    /// [`classify_failure`] returns.
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::Infra => "infra",
            FailureClass::Agent => "agent",
        }
    }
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
pub(crate) fn gate_error_tail(error: &str) -> Option<String> {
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
    // The verbatim accept echo (silent gates, SI-SILENT-GATE) is
    // diagnostics appended AFTER the gate's output, not gate output itself:
    // split it off so the 200-char tail fold cannot cut it, and re-render it
    // whole below (the echo is pre-truncated by `gate_failure_reason`). The
    // echo only ever accompanies an EMPTY gate output, so a gate that spoke
    // keeps its byte-identical historical tail.
    let (gate_text, echo) = match combined.split_once(ACCEPT_ECHO_MARKER) {
        Some((gate_out, accept)) => (gate_out, Some(accept)),
        None => (combined, None),
    };
    let body_text = match echo {
        Some(accept) => format!(
            "(gate produced no output; exit {}){ACCEPT_ECHO_MARKER}{}",
            exit_code, accept
        ),
        None => {
            let tail = tail_of_gate_output(gate_text.trim());
            if tail.is_empty() {
                format!("(gate produced no output; exit {})", exit_code)
            } else {
                tail
            }
        }
    };
    Some(format!(
        "acceptance gate failed (exit {}): {}",
        exit_code, body_text
    ))
}

/// Marker appended to a SILENT gate-failure reason before the verbatim
/// accept command (SI-SILENT-GATE). When a gate writes nothing, the reason
/// used to carry only `(gate produced no output; exit N)` — the command
/// that produced the verdict stayed invisible, which is exactly how r1
/// SI-DOCS burned four attempts on a mangled accept nobody could see.
/// `; `-prefixed like the `; work kept on branch` retry metadata, so the
/// existing suffix handling keeps working.
pub(crate) const ACCEPT_ECHO_MARKER: &str = "; accept command: ";

/// Upper bound for the verbatim accept echo, in chars. A gate command can be
/// arbitrarily long; the echo is diagnostics, not a transcript.
pub(crate) const ACCEPT_ECHO_MAX_CHARS: usize = 200;

/// The verbatim accept command for a silent-gate reason, truncated to
/// [`ACCEPT_ECHO_MAX_CHARS`] chars on a char boundary (never mid-codepoint)
/// with an explicit marker when cut. The accept is config, not process
/// output, so no environment secret can enter here.
pub(crate) fn truncate_accept_echo(accept: &str) -> String {
    if accept.chars().count() <= ACCEPT_ECHO_MAX_CHARS {
        return accept.to_string();
    }
    let cut: String = accept.chars().take(ACCEPT_ECHO_MAX_CHARS).collect();
    format!("{cut}…(truncated)")
}

/// The failure reason for a failed acceptance gate — the ONE constructor,
/// shared by the post-agent gate and the zero-commit already-satisfied check
/// so both render identically: `acceptance gate failed (exit N): <combined
/// output>`. When the gate wrote NOTHING (a `grep -q` chain prints nothing
/// when it rejects work), the body is the historical
/// `(gate produced no output; exit N)` marker AND the verbatim accept
/// command rides after [`ACCEPT_ECHO_MARKER`], so the receipt, the retry
/// prompt and the postmortem all show the command that was actually run —
/// while the verdict itself stays untouched (`gate_infra_failure` still
/// classifies the silent case as a REAL `agent` verdict; the echo is
/// deliberately excluded from that scan). A gate that produced output is
/// byte-identical to the historical reason: its words are the verdict and
/// must not be garnished.
pub(crate) fn gate_failure_reason(
    accept: Option<&str>,
    code: Option<i32>,
    combined: &str,
    kept: &str,
) -> String {
    let code_s = code.map(|c| c.to_string()).unwrap_or_else(|| "-".into());
    let body = combined.trim();
    if !body.is_empty() {
        return format!("acceptance gate failed (exit {code_s}): {body}{kept}");
    }
    let echo = accept
        .map(|a| format!("{}{}", ACCEPT_ECHO_MARKER, truncate_accept_echo(a)))
        .unwrap_or_default();
    format!(
        "acceptance gate failed (exit {code_s}): (gate produced no output; exit {code_s}){echo}{kept}"
    )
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
