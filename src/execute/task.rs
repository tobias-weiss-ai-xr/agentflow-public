//! Task-level driver: `execute_task` turns one attempt into a receipt
//! (outcome, spend, provenance, failure class) plus its bookkeeping helpers.

use super::attempt::execute_attempt;
use super::env::remove_agent_home;
use super::gate::{gate_error_tail, outcome_name};
use super::{AttemptProvenance, ExecCtx, Outcome};
use crate::config::Worker;
use crate::state::{now_ts, AttemptPhase, ContractVerdict, ParkedMerge, Receipt};
use crate::version;
use std::path::Path;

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
pub(crate) fn parse_accept_report(wt_path: &Path) -> Option<Vec<ContractVerdict>> {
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
pub(crate) fn failure_context(receipts: &[Receipt], task_id: &str, attempt: u32) -> Option<String> {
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
pub(crate) fn kept_work_context(kept: Option<(&str, bool)>) -> Option<String> {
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

/// Turn-cap escalation (World-Office lesson, 2026-10-14): a turn-cap failure
/// is a BUDGET signal, not a quality signal. If any earlier failed attempt of
/// this task died at `harness: turn cap N reached`, the retry runs with
/// `2 × max(N)`, clamped to [`TURN_CAP_CEILING`]; otherwise the configured
/// base passes through unchanged. Evidence comes from persisted receipts, so
/// it survives crash/resume/state-dir reuse. Pure for testing.
pub(crate) fn escalate_turns(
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
pub(crate) fn record_phase(ctx: &ExecCtx, id: &str, phase: AttemptPhase) {
    let mut m = ctx.store.load();
    m.entry(id.to_string()).or_default().phase = Some(phase);
    let _ = ctx.store.save(&m);
}

/// Persist a BLOCKED MERGE: the `merge_blocked` phase with its park payload
/// AND the `waiting: merge blocked (<reason>)` last_error, in ONE atomic
/// save. The loop thread writes the byte-identical string when it reaps the
/// outcome (run/loop.rs), so this is not a second source of truth — but the
/// phase alone (plain `record_phase`) left a window where `af status` and
/// any state poller saw `merge_blocked` with an EMPTY last_error for up to a
/// loop poll cycle: the reconciliation runs only after the outcome is reaped,
/// and under load that gap is observable (the r2 gate's own e2e poll caught
/// it). A parked attempt must be diagnosable the moment it is parked.
pub(crate) fn record_merge_blocked(ctx: &ExecCtx, id: &str, reason: &str, park: ParkedMerge) {
    let mut m = ctx.store.load();
    let s = m.entry(id.to_string()).or_default();
    s.phase = Some(AttemptPhase::MergeBlocked(Box::new(park)));
    s.last_error = Some(format!("waiting: merge blocked ({reason})"));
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
pub(crate) fn record_base_branch(ctx: &ExecCtx, id: &str, branch: &str) {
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
pub(crate) struct Spend {
    pub(crate) tokens: Option<u64>,
    pub(crate) turns: Option<u32>,
    pub(crate) prompt_tokens: Option<u64>,
    pub(crate) completion_tokens: Option<u64>,
    pub(crate) cost_micros: Option<u64>,
}

/// One attempt's outcome plus what it spent (tokens and the provider's
/// own reported cost), captured from the agent CLI's JSON transcript.
/// Operator opt-out of reusing persisted work (`AF_NO_REUSE=1`, with the
/// legacy `TF_NO_REUSE` twin) — mirrors `run::reuse::reuse_disabled`, which
/// execute cannot reach (the `run::reuse` module is private to `run`). Used
/// by the attempt path so a PLAIN fresh attempt under the opt-out stays
/// genuinely fresh from the pinned base instead of being cut at an archive
/// (GitHub #12); a turn-cap CONTINUATION ignores the opt-out and always
/// seeds, because it is the same paid run finishing, not a new purchase.
pub(crate) fn reuse_opted_out() -> bool {
    matches!(
        crate::config::af_var("AF_NO_REUSE").as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}
