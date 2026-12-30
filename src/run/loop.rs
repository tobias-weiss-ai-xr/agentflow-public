//! Dispatch-loop internals: backoff, candidate reaping, worker pickers,
//! hot reload and the main `run_loop` orchestrator loop.

use super::cost::{
    consumed_tokens, consumed_tokens_for_task, consumed_wall_clock_s, token_budget_exhausted,
    wall_clock_budget_exhausted,
};
use super::dry_run::dry_run;
use super::recover::heal_stale_attempt;
use super::reuse::{
    apply_reuse_verdict, reuse_candidate, reuse_disabled, revalidate_archived_branch, ReuseDone,
    ReuseOutcome,
};
use super::status::board_of;
use crate::config::{Config, Settings, TaskState};
use crate::director::{campaign_spend_usd, reason, Consulted, Control};
use crate::execute::{self, ExecCtx, Outcome};
use crate::gate;
use crate::router::Router;
use crate::run::attempt_landed_on_base;
use crate::scheduler;
use crate::state::{Receipt, ReceiptIndex, Store, TaskStatus};
use crate::worktree;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub once: bool,
    pub dry_run: bool,
    pub worker_filter: Option<String>,
    pub task_filter: Option<String>,
    pub poll_secs: Option<u64>,
    /// `--no-director`: skip every director consultation for this run; the
    /// goal's done gate and exit-code contract stay in force (spec:
    /// director/director-can-be-disabled-per-run).
    pub no_director: bool,
}

/// What a dispatch sends back to the loop's reap: a finished attempt, or a
/// finished pre-dispatch re-validation (GitHub #7, gate-scheduling design
/// G1/G3). Both kinds of in-flight unit are registered in `running` — a
/// re-validation consumes a parallel slot exactly like an attempt, so
/// `AF_MAX_PARALLEL` accounts for the gate-host load — and both are reaped
/// through the SAME channel, so either kind of completion wakes the
/// dispatcher immediately instead of idling through the poll interval.
enum LoopMsg {
    /// An attempt finished: `(task id, worker name, outcome, wall-clock s)`.
    Attempt(String, String, Outcome, f64),
    /// A pre-dispatch re-validation finished. The verdict is applied by the
    /// LOOP thread in the reap (never by the gate thread: run-state writes
    /// stay single-threaded, like every other status mutation).
    Reuse(ReuseDone),
}

/// Escalating per-worker backoff state. `level` is the number of
/// consecutive infra failures; `until` is when the cooldown expires.
/// Any verdict (merged/verified/non-infra failed) resets `level` to 0
/// and clears the entry. See `backoff_secs` for the schedule.
#[derive(Clone, Debug)]
pub struct BackoffState {
    pub until: std::time::Instant,
    pub level: u32,
}

/// Run a background thread's work, mapping a PANIC to `Err(reason)`.
///
/// A panicking attempt/re-validation thread never reaches its
/// `tx.send(LoopMsg::…)`: its task and its parallel slot would stay in
/// `running` forever, and every one of the loop's terminal conditions
/// (all-done, drain, deadlock) waits for `running` to drain — the run
/// would hang with no exit and no verdict. Catching the panic here (the
/// default hook still prints the backtrace) lets the caller deliver a
/// real outcome through the same channel; the reason strings use the
/// controlled `harness:` vocabulary so `classify_failure` reads the
/// panic as the infra fault it is. Pure for testing.
pub(crate) fn catch_thread_panic<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
        p.downcast_ref::<&'static str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic payload".to_string())
    })
}

/// Cooldown seconds for a worker at `level` consecutive infra failures.
/// Level 1 → 30 s, 2 → 60 s, 3 → 120 s, 4 → 240 s, 5+ → 300 s ceiling.
/// When the pool has exactly one enabled worker, the cooldown is capped
/// at 30 s so a solo campaign is never locked out for minutes. Pure for
/// testing.
pub(crate) fn backoff_secs(level: u32, enabled_workers: usize) -> u64 {
    if level == 0 {
        return 0;
    }
    // The shift is clamped at 4 because 30 << 4 = 480 is already past the
    // 300 s ceiling, so the schedule is unchanged — and the value can never
    // overflow. `checked_shl` guards the SHIFT AMOUNT, not the result: at
    // level 64 (shift 63) it "succeeds" while every significant bit of 30
    // slides out of the u64, yielding 0 s of cooldown — the escalation
    // silently vanished exactly for a worker that had failed the longest.
    let shift = (level - 1).min(4);
    let secs = (30u64 << shift).min(300);
    if enabled_workers <= 1 {
        secs.min(30)
    } else {
        secs
    }
}

/// Fingerprint of a gate-failure reason: `(exit_code, whitespace-
/// normalized tail)`. Returns `None` for non-gate errors. Two gate
/// failures with the same fingerprint are byte-identical gate output
/// (same exit code, same failing tail after whitespace normalization),
/// which is a strong signal of a task-design defect rather than a flake.
/// Pure for testing.
pub(crate) fn gate_fingerprint(error: &str) -> Option<(String, String)> {
    const PREFIX: &str = "acceptance gate failed";
    if !error.starts_with(PREFIX) {
        return None;
    }
    let rest = &error[PREFIX.len()..]; // " (exit N): <tail>"
    let exit_code = rest
        .strip_prefix(" (exit ")
        .and_then(|s| s.split(')').next())
        .unwrap_or("-")
        .to_string();
    let tail = rest.find(": ").map(|i| &rest[i + 2..]).unwrap_or("");
    // Whitespace-normalize the tail so trivial formatting differences
    // (extra spaces, trailing whitespace) don't mask a real defect.
    let normalized = tail.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    Some((exit_code, normalized))
}

/// Whether the current gate failure is a repeated identical defect: the
/// previous AGENT-driven gate-failed attempt of the same task has the same
/// fingerprint. Gate-only reruns (wall_clock_s < 5 AND turns absent/0) are
/// skipped — only two INDEPENDENT agent runs producing byte-identical gate
/// output trigger the early stop. Pure for testing.
pub(crate) fn repeated_gate_defect(
    error: &str,
    task_id: &str,
    attempt: u32,
    receipts: &[Receipt],
) -> bool {
    let Some((exit, tail)) = gate_fingerprint(error) else {
        return false;
    };
    if attempt < 2 {
        return false;
    }
    // Prior failed gate receipts for the same task, most-recent first.
    let mut prior: Vec<&Receipt> = receipts
        .iter()
        .filter(|r| {
            r.task == task_id
                && r.attempt < attempt
                && r.outcome == "failed"
                && gate_fingerprint(r.error.as_deref().unwrap_or("")).is_some()
        })
        .collect();
    prior.sort_by_key(|a| std::cmp::Reverse(a.attempt));
    for r in prior {
        // Skip gate-only reruns: near-zero wall clock and no agent turns.
        let is_gate_only_rerun = r.wall_clock_s < 5.0 && r.turns.unwrap_or(0) == 0;
        if is_gate_only_rerun {
            continue;
        }
        // Previous AGENT-driven gate receipt found — compare fingerprints.
        let (prev_exit, prev_tail) = gate_fingerprint(r.error.as_deref().unwrap_or("")).unwrap();
        return prev_exit == exit && prev_tail == tail;
    }
    false
}

/// Compile-agnostic health rule for a turn-cap continuation candidate (spec:
/// lifecycle/turn-cap-continuation-attempt): the attempt branch carries at
/// least one commit over the base AND a non-empty diff — `git diff --quiet
/// base branch` exits 1 exactly when the two trees differ. NO cargo on this
/// path: the continuation is judged by the full acceptance gate later, so
/// eligibility must stay cheap and compile-agnostic (a loop that ran `cargo
/// check` per capped attempt would defeat the purpose of the gate). `repo`
/// is the task's repo, `base` the merge-target branch and `branch` the
/// attempt branch (`<AF_BRANCH_PREFIX>/<task>`). Any git error counts as NOT
/// healthy — fail closed: a continuation must never be dispatched on work
/// this check could not verify. Pure for testing.
pub(crate) fn continuation_health(repo: &Path, base: &str, branch: &str) -> bool {
    // At least one commit on the attempt branch beyond the base.
    match worktree::commits_ahead(repo, base, branch) {
        Ok(n) if n >= 1 => {}
        _ => return false,
    }
    let args: Vec<String> = ["diff", "--quiet", base, branch]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let env = vec![("LC_ALL".to_string(), "C".to_string())];
    let out = crate::subprocess::run(
        "git",
        &args,
        Some(repo),
        &env,
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(300),
    );
    // `git diff --quiet A B`: exit 0 = identical trees, 1 = trees differ,
    // 2+ = git error (bad refs, corrupt repo). Only the exit-1 case is a
    // non-empty diff worth a continuation.
    out.code == Some(1)
}

/// Reap finished attempts from the channel: worker busy-ness, routing
/// stats, status transitions + persistence. Shared by the main loop and
/// `--once` (single source of truth for the attempt bookkeeping).
///
/// `wait` is the wake-on-completion bound: when `Some(d)` the FIRST
/// receive blocks up to `d` (`recv_timeout`), so the dispatcher is woken
/// the moment an attempt finishes instead of idling through a poll
/// interval — a timeout still returns, so the loop's deadline
/// re-evaluation (deadlock detection, self-heal) keeps its schedule.
/// `None` keeps the drain-only semantics (`--once`'s fast 200ms poll).
///
/// The parameter list is deliberately a flat bundle of the attempt
/// bookkeeping shared verbatim by both call sites (main loop + `--once`);
/// grouping them into a context struct would cost more indirection than
/// the one extra argument saves.
#[allow(clippy::too_many_arguments)] // flat bookkeeping bundle, see above
/// What one `reap` pass produced for the director and the decision layer.
#[derive(Debug, Default)]
pub struct Reaped {
    /// Task ids that became `Failed` this reap (attempt ceiling, repeated
    /// gate defect, or a triage `give_up`): the director's
    /// `retries_exhausted` decision point (b).
    pub exhausted: Vec<String>,
    /// Tasks whose triage asks for a director consultation — point (f),
    /// reason `triage` — as `(task id, leaning)`. Only filled when a
    /// director is declared (the decision table falls back otherwise).
    pub revise: Vec<(String, String)>,
}

/// Everything the triage checkpoint (spec: decisions/failed-attempts-are-
/// triaged-only-where-the-rules-cannot-decide) needs; `decider` is `None`
/// without a `decisions` block, which turns the checkpoint off entirely.
pub struct TriageCtx<'a> {
    pub cfg: &'a Config,
    pub st: &'a Settings,
    pub decider: &'a mut Option<crate::decision::Decider>,
    pub director: bool,
}

/// Refresh the heartbeat of every in-flight attempt (spec:
/// state/interrupted-attempts-carry-a-heartbeat-bounded-duration): one call
/// per poll tick (each `reap` pass), stamping the liveness ts of each task
/// in `running` into the Store's heartbeat sidecar — the same atomic write
/// `run-state.json` uses, so a concurrent attempt-thread write is never
/// torn and a losing stamp is superseded whole by the next tick. With
/// nothing in flight this is a no-op — no load, no save.
fn refresh_heartbeats(store: &Store, running: &HashMap<String, ()>) {
    if running.is_empty() {
        return;
    }
    let now = crate::state::now_ts() as i64;
    let tasks: Vec<String> = running.keys().cloned().collect();
    let _ = store.stamp_heartbeats(&tasks, now);
}

#[allow(clippy::too_many_arguments)] // the loop's whole bookkeeping state, in one place
fn reap(
    rx: &mpsc::Receiver<LoopMsg>,
    running: &Arc<Mutex<HashMap<String, ()>>>,
    worker_busy: &Arc<Mutex<HashMap<String, usize>>>,
    worker_backoff: &Arc<Mutex<HashMap<String, BackoffState>>>,
    router: &mut Router,
    status: &mut HashMap<String, TaskStatus>,
    store: &Store,
    max_attempts: u32,
    enabled_workers: usize,
    wait: Option<Duration>,
    triage: &mut TriageCtx,
    retry_delay_s: u64,
    blocked_noted: &mut HashSet<String>,
) -> Reaped {
    // Task ids that became `Failed` (attempts exhausted / design defect /
    // triage give_up) in THIS reap: the director's `retries_exhausted`
    // decision point (b).
    let mut reaped = Reaped::default();
    let exhausted = &mut reaped.exhausted;
    let first = match wait {
        Some(d) => rx.recv_timeout(d).ok(),
        None => rx.try_recv().ok(),
    };
    for msg in first
        .into_iter()
        .chain(std::iter::from_fn(|| rx.try_recv().ok()))
    {
        let (id, worker_name, outcome, wall_s) = match msg {
            LoopMsg::Attempt(id, worker_name, outcome, wall_s) => {
                (id, worker_name, outcome, wall_s)
            }
            // A finished PRE-DISPATCH RE-VALIDATION (GitHub #7): the reuse
            // gate ran on its own thread so the dispatch loop never stalled
            // behind `accept_timeout_s`; the verdict is applied HERE, on the
            // loop thread. No worker bookkeeping: a re-validation consumes a
            // pool slot but no worker, so there is nothing to hand back to
            // `worker_busy`/`worker_backoff`/the router.
            LoopMsg::Reuse(done) => {
                running.lock().unwrap().remove(&done.task_id);
                apply_reuse_verdict(done, status, triage.st, store);
                continue;
            }
        };
        running.lock().unwrap().remove(&id);
        let mut wb = worker_busy.lock().unwrap();
        if let Some(c) = wb.get_mut(&worker_name) {
            if *c > 0 {
                *c -= 1;
            }
            if *c == 0 {
                wb.remove(&worker_name);
            }
        }
        drop(wb);
        // Every reaped attempt is a verdict (merged/failed) WITH its
        // measured wall-clock — the same span `execute_task` records on
        // the receipt — so the live duration stat matches a replay from
        // receipts. EXCEPT a failure classified `infra` (provider, timeout,
        // stall, missing binary, git/io, harness): it is not a verdict on
        // the worker, so it must not move the trust stats — exactly as the
        // startup replay excludes it via `counts_as_verdict`. The classifier
        // runs on the same reason string `execute_task` classified, so both
        // paths agree by construction.
        let infra = matches!(&outcome, Outcome::Failed(e) if crate::execute::classify_failure(e) == "infra");
        // A BLOCKED MERGE is not a worker verdict (spec:
        // worktree/a-blocked-merge-parks-the-attempt): the work was
        // gate-passing, only the environment refused the merge — like
        // `interrupted`, it must not dent the worker's trust stats, start a
        // backoff escalation, or produce a receipt (execute_task wrote
        // none). The task parks below.
        let parked = matches!(outcome, Outcome::MergeBlocked(_));
        if !parked {
            if !infra {
                router.record(
                    &worker_name,
                    matches!(outcome, Outcome::Merged | Outcome::Verified),
                    Some(wall_s),
                );
                // A verdict re-qualifies the worker immediately: any
                // one-turn infra cooldown from an earlier attempt is
                // consumed here, exactly as the startup replay's
                // last-receipt-wins rule prescribes.
                router.set_last_attempt_infra(&worker_name, false);
                // Any verdict (merged, verified, or non-infra failed) resets
                // the worker's backoff escalation to level 0.
                worker_backoff.lock().unwrap().remove(&worker_name);
            } else {
                // One-turn router cooldown: the next dispatch turn skips
                // this worker (unless it is the only enabled one), so a
                // broken provider is not handed the very next task.
                router.set_last_attempt_infra(&worker_name, true);
                // Escalating cooldown: 30 s → 60 s → 120 s → 240 s → 300 s
                // ceiling. A solo worker is capped at 30 s so the campaign
                // keeps trying instead of idling for minutes.
                let mut wb = worker_backoff.lock().unwrap();
                let state = wb.entry(worker_name.clone()).or_insert(BackoffState {
                    until: std::time::Instant::now(),
                    level: 0,
                });
                state.level += 1;
                let secs = backoff_secs(state.level, enabled_workers);
                state.until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            }
        }
        // Journal reconciliation: attempt threads persist phase boundaries
        // via load-modify-save (see `record_phase`), so this in-memory map
        // has not seen them. Copy every entry's freshest persisted boundary
        // over before the whole-map save below — otherwise reaping one task
        // would clobber a concurrent attempt's journal (or this attempt's
        // own final boundary) with the stale pre-attempt copy.
        for (k, persisted) in &store.load() {
            if let Some(s) = status.get_mut(k) {
                s.phase = persisted.phase.clone();
                // The attempt thread records the attempt's base branch the
                // same way it journals phases (load-modify-save); copy it so
                // this wholesale save cannot drop it (spec:
                // worktree/merge-target-is-pinned-per-attempt).
                s.base_branch = persisted.base_branch.clone();
            }
        }
        let s = status.entry(id.clone()).or_default();
        // A park payload only lives while THIS attempt sits parked; any
        // other outcome supersedes it (the merge landed, or a fresh attempt
        // took over after a lost park).
        if !parked && matches!(s.phase, Some(crate::state::AttemptPhase::MergeBlocked(_))) {
            s.phase = None;
        }
        // An attempt is counted by the dispatch that STARTED it (r17-
        // attempt-counted-at-dispatch): the marker names the number it
        // counted, so this attempt is already in `attempts`. Only a state
        // that predates that bookkeeping (no marker — a state file from
        // before this change, or an entry that never went through dispatch)
        // still owes the count here. Exactly once either way: the entry
        // leaves `running` with the save below, so no second observer can
        // count the same attempt.
        if s.dispatched_attempt.take().is_none() {
            s.attempts += 1;
        }
        // A failure that produced NO verdict on the work raises the ceiling
        // instead of spending the budget (spec:
        // state/failure-class-on-receipts): a gate that could not evaluate
        // the work, or an attempt an orchestrator exit interrupted. Bounded
        // at BUDGET_CREDIT_MAX so a permanently broken host cannot loop.
        if let Outcome::Failed(reason) = &outcome {
            if crate::execute::gate_infra_failure_or_none(reason) {
                let before = s.budget_credit;
                s.earn_budget_credit();
                if s.budget_credit > before {
                    println!(
                        "  ⚠ {id}: the gate could not evaluate the work (infrastructure) — \
                         retry budget credit earned ({}/{})",
                        s.budget_credit,
                        crate::state::BUDGET_CREDIT_MAX
                    );
                }
            }
        }
        match outcome {
            Outcome::Merged => {
                // The attempt branch has served its purpose (spec:
                // lifecycle/attempt-branch-deleted-after-merge): the merge
                // commit is on the base branch and the receipt records its
                // id, so the branch carries no unique provenance. Delete it
                // best-effort here — a git error never fails the run
                // (worktree::drop_branch mirrors archive_branch's
                // tolerance), and the post-merge `af clean --all` sweep is
                // the backstop for leftovers.
                if let Some(task) = triage.cfg.by_id.get(&id) {
                    let repo = triage.cfg.repo_dir_for(task, &triage.st.repo_dir);
                    let branch = format!("{}/{}", triage.st.branch_prefix, id);
                    worktree::drop_branch(&repo, &branch);
                }
                s.state = TaskState::Done;
                s.last_error = None;
                println!("  ✓ {id} done (attempt {})", s.attempts);
            }
            Outcome::Verified => {
                s.state = TaskState::Done;
                s.last_error = None;
                println!("  ✓ {id} verified (attempt {})", s.attempts);
            }
            Outcome::MergeBlocked(reason) => {
                // PARKED, not judged (spec:
                // worktree/a-blocked-merge-parks-the-attempt): no receipt
                // (execute_task wrote none), no attempt spent — the marker
                // take above found the dispatch's count, so `attempts`
                // stands — and branch + worktree stay under their own
                // names. The task keeps `running` with phase
                // `merge_blocked`; the loop retries ONLY the merge, no
                // earlier than `retry_delay_s` after this try.
                s.state = TaskState::Running;
                s.last_error = Some(format!("waiting: merge blocked ({reason})"));
                // The park payload arrived WITH the phase (the
                // reconciliation above copied the attempt thread's atomic
                // journal write). Refresh the fields only THIS side knows;
                // synthesize the minimum when the payload is missing (a
                // failed boundary write) so the loop can still retry.
                let mut p = match s.phase.take() {
                    Some(crate::state::AttemptPhase::MergeBlocked(p)) => p,
                    _ => Box::new(crate::state::ParkedMerge::default()),
                };
                p.reason = reason.clone();
                p.due_ts = crate::state::now_ts().saturating_add(retry_delay_s);
                if p.worker.is_empty() {
                    p.worker = worker_name.clone();
                }
                if p.model.is_empty() {
                    p.model = triage
                        .cfg
                        .workers
                        .iter()
                        .find(|w| w.name == worker_name)
                        .map(|w| w.model.clone())
                        .unwrap_or_default();
                }
                if p.wall_clock_s == 0.0 {
                    p.wall_clock_s = wall_s;
                }
                s.phase = Some(crate::state::AttemptPhase::MergeBlocked(p));
                // Once per distinct reason (the `dirty_noted` pattern).
                if blocked_noted.insert(reason.clone()) {
                    eprintln!(
                        "  ⏸ {id} merge blocked: {reason}; parked — no attempt spent, merge is retried"
                    );
                }
            }
            Outcome::Failed(err) => {
                // B: repeated identical gate failure stops early. Two
                // independent agent runs producing byte-identical gate
                // output (same exit code, same failing tail) is a task-
                // design defect, not a flake — stop paying for retries.
                let prior_receipts = store.load_receipts();
                if repeated_gate_defect(&err, &id, s.attempts, &prior_receipts) {
                    let tail = gate_fingerprint(&err).map(|(_, t)| t).unwrap_or_default();
                    s.state = TaskState::Failed;
                    s.last_error = Some(format!(
                        "repeated identical gate failure ({}) — task design defect",
                        tail
                    ));
                    exhausted.push(id.clone());
                    s.phase = None;
                    println!(
                        "  ⛐ {id} failed (attempt {}/{}): repeated identical gate failure",
                        s.attempts, max_attempts
                    );
                } else {
                    s.last_error = Some(err.clone());
                    if s.attempts >= s.attempt_ceiling(max_attempts) {
                        s.state = TaskState::Failed;
                        exhausted.push(id.clone());
                        s.phase = None;
                        println!(
                            "  ✗ {id} failed (attempt {}/{}): {}",
                            s.attempts, max_attempts, err
                        );
                    } else {
                        s.state = TaskState::Ready;
                        println!("  ✗ {id} attempt {} failed, retrying: {}", s.attempts, err);
                        // Turn-cap continuation (spec: lifecycle/turn-cap-
                        // continuation-attempt): a turn-capped attempt whose
                        // committed work is STILL healthy — at least one
                        // commit over base with a non-empty diff (the
                        // compile-agnostic rule; no cargo on this path) —
                        // with budget left and a worker that did not opt out
                        // (`continuation: false`) is a continuation CANDIDATE.
                        // Arming the `turn_cap_continuation` phase makes the
                        // next dispatch a fresh attempt whose prompt carries the
                        // previous attempt's transcript tail (execute.rs) and
                        // which still must pass the normal acceptance gate.
                        // The phase persists through the continuation attempt:
                        // if IT also hits the cap, the loop sees the phase and
                        // refuses a second continuation (at most one per cap).
                        if let Some(cap) = crate::harness::turn_cap_from_error(&err) {
                            let already_continuation =
                                s.phase == Some(crate::state::AttemptPhase::TurnCapContinuation);
                            let opt_out = s
                                .attempt_worker
                                .as_deref()
                                .and_then(|name| triage.cfg.workers.iter().find(|w| w.name == name))
                                .is_some_and(|w| !w.continuation);
                            if already_continuation {
                                // This attempt WAS the continuation; a cap here
                                // fails as today — no second continuation.
                                s.phase = None;
                                println!(
                                    "  ✗ {id} continuation attempt hit the turn cap; retrying plainly"
                                );
                            } else if opt_out {
                                s.phase = None;
                            } else if s.attempts < s.attempt_ceiling(max_attempts) {
                                // The attempt's OWN base: the value recorded
                                // when the worktree was cut (pinned, or
                                // observed then), falling back to the
                                // checkout's current branch for legacy runs
                                // with no record.
                                let recorded_base = s.base_branch.clone();
                                let healthy = triage
                                    .cfg
                                    .by_id
                                    .get(&id)
                                    .and_then(|task| {
                                        let repo =
                                            triage.cfg.repo_dir_for(task, &triage.st.repo_dir);
                                        let base = match recorded_base {
                                            Some(b) => b,
                                            None => worktree::current_branch(&repo).ok()?,
                                        };
                                        let branch = format!("{}/{id}", triage.st.branch_prefix);
                                        continuation_health(&repo, &base, &branch).then_some(())
                                    })
                                    .is_some();
                                if healthy {
                                    s.phase = Some(crate::state::AttemptPhase::TurnCapContinuation);
                                    println!(
                                        "  ↻ {id} turn-cap ({cap}) with healthy committed work — one continuation armed"
                                    );
                                } else {
                                    s.phase = None;
                                }
                            } else {
                                s.phase = None;
                            }
                        } else {
                            s.phase = None;
                        }
                        // Triage (ADR-18): the rules left this failure
                        // undetermined — a failed gate or a non-infra error
                        // with retries left. Only here does the decide
                        // worker get a say; the three rules above never
                        // consult it (spec: decisions/failed-attempts-are-
                        // triaged-only-where-the-rules-cannot-decide).
                        if !infra {
                            if let Some(decider) = triage.decider.as_mut() {
                                triage_failure(
                                    triage.cfg,
                                    triage.st,
                                    decider,
                                    store,
                                    s,
                                    &id,
                                    &err,
                                    &prior_receipts,
                                    triage.director,
                                    &mut reaped.revise,
                                    exhausted,
                                );
                            }
                        }
                    }
                }
            }
        }
        // Debounced whole-map save (B.3 / dogfood-r1 hot spot #1): the
        // save stays right after the journal reconciliation above — a reap
        // write must never widen the window between the attempt thread's
        // phase journal and the reap that persists the outcome — but it is
        // DEBOUNCED: a tick that reaped NOTHING never reaches here at all
        // (the old code rewrote the whole map on every single poll tick),
        // and a save whose map equals the last persisted one skips the
        // O(#tasks) serialize+temp+fsync+rename entirely. Every real write
        // still goes through the atomic temp+fsync+rename (ADR-3 /
        // arc42 6.2 crash-safety contract).
        let _ = store.save_if_changed(status);
    }
    // Heartbeat (spec: state/interrupted-attempts-carry-a-heartbeat-
    // bounded-duration): every reap pass IS the poll tick that re-checks
    // the in-flight attempts, so stamp the liveness heartbeat on each of
    // them at the END of the pass — persisted through the Store's atomic
    // write — so an attempt interrupted by an orchestrator exit carries a
    // bounded duration (`heartbeat - dispatch`) instead of the unbounded
    // "time since dispatch" upper bound. The stamp deliberately follows
    // this tick's bookkeeping save: a heartbeat write must never widen
    // the window between the attempt thread's phase journal and the
    // reap that persists the outcome (a reader must never observe a
    // parked phase without its reason).
    refresh_heartbeats(store, &running.lock().unwrap());
    reaped
}

/// PARKED-MERGE RETRY pass (spec: worktree/a-blocked-merge-parks-the-
/// attempt): retry the merge of every task parked with phase
/// `merge_blocked` whose due time has passed — merge ONLY, never an agent,
/// never a gate — by reusing the resume machinery's idempotent
/// merge-or-record. A success marks the task Done, writes the `merged`
/// receipt from the spend persisted at park time, and applies the normal
/// router success update exactly as if the merge had succeeded the first
/// time; a still-blocked merge re-parks with the new reason and a fresh due
/// time (logged once per distinct reason). Returns `(waiting, changed)`:
/// whether at least one parked task is still waiting for its due time (the
/// caller paces the loop) and whether any retry ran (the caller persists the
/// updated status — the next reap's journal reconciliation must not clobber
/// a re-park with the stale pre-retry copy).
fn retry_parked_merges(
    cfg: &Config,
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    max_attempts: u32,
    router: &mut Router,
    worker_backoff: &Arc<Mutex<HashMap<String, BackoffState>>>,
    blocked_noted: &mut HashSet<String>,
) -> (bool, bool) {
    let now = crate::state::now_ts();
    let parked: Vec<String> = status
        .iter()
        .filter(|(_, s)| {
            s.state == TaskState::Running
                && matches!(s.phase, Some(crate::state::AttemptPhase::MergeBlocked(_)))
        })
        .map(|(k, _)| k.clone())
        .collect();
    let mut waiting = false;
    let mut changed = false;
    for id in parked {
        let due = match status.get(&id).and_then(|s| s.phase.clone()) {
            Some(crate::state::AttemptPhase::MergeBlocked(p)) => p.due_ts,
            _ => 0,
        };
        if now < due {
            waiting = true;
            continue;
        }
        // Worker + wall clock for the router update on success ("exactly as
        // if the merge had succeeded the first time"), captured before the
        // resume consumes the park payload.
        let info = match status.get(&id).and_then(|s| s.phase.clone()) {
            Some(crate::state::AttemptPhase::MergeBlocked(p)) => Some(p),
            _ => None,
        };
        let resumed = super::recover::resume_merge_only(cfg, st, status, &id, max_attempts, true);
        changed = true;
        if !resumed {
            // Artifacts gone (branch AND merge commit): the startup heal's
            // RerunAgent fallback owns this case — leave the task parked
            // for the operator to restart on.
            waiting = true;
            continue;
        }
        if matches!(status.get(&id).map(|s| &s.state), Some(TaskState::Done)) {
            if let Some(p) = info {
                router.record(&p.worker, true, Some(p.wall_clock_s));
                // A success verdict re-qualifies the worker: any one-turn
                // infra cooldown is consumed here, like every other verdict.
                router.set_last_attempt_infra(&p.worker, false);
                worker_backoff.lock().unwrap().remove(&p.worker);
            }
        } else {
            // Re-parked: log each NEW distinct reason once (the reap's park
            // logged the first one).
            let reason = match status.get(&id).and_then(|s| s.phase.clone()) {
                Some(crate::state::AttemptPhase::MergeBlocked(p)) => Some(p.reason),
                _ => None,
            };
            if let Some(reason) = reason {
                if blocked_noted.insert(reason.clone()) {
                    eprintln!(
                        "  ⏸ {id} merge blocked: {reason}; parked — no attempt spent, merge is retried"
                    );
                }
            }
            waiting = true;
        }
    }
    (waiting, changed)
}

/// One triage of one failed attempt (spec: decisions/triage-asks-two-
/// bounded-questions, …triage-actions-ride-existing-rails): ask `fault`,
/// then `next`; apply the decision table. Every effect rides an existing
/// rail — `Ready` as today, `cascade_top`, `Failed` + point (b), or a
/// `triage` consult for the director — and the record is journaled once the
/// effect is known. An `infra_config` fault at the apply band prints the
/// campaign-wide warning (spec: decisions/campaign-wide-config-faults-are-
/// surfaced).
#[allow(clippy::too_many_arguments)]
fn triage_failure(
    cfg: &Config,
    st: &Settings,
    decider: &mut crate::decision::Decider,
    store: &Store,
    s: &mut TaskStatus,
    id: &str,
    err: &str,
    receipts: &[crate::state::Receipt],
    director: bool,
    revise: &mut Vec<(String, String)>,
    exhausted: &mut Vec<String>,
) {
    use crate::decision::triage::{self, FAULT_OPTIONS, NEXT_OPTIONS};
    let Some(task) = cfg.by_id.get(id) else {
        return;
    };
    let history: Vec<String> = receipts
        .iter()
        .filter(|r| r.task == id && r.task != crate::decision::DECIDE_TASK_ID)
        .map(|r| {
            let what = r
                .error
                .as_deref()
                .map(|e| e.lines().next().unwrap_or("").to_string())
                .unwrap_or_else(|| r.outcome.clone());
            format!("attempt {} on {}: {}", r.attempt, r.worker, what)
        })
        .collect();
    let accept = task.accept.clone().unwrap_or_default();
    let f = triage::Failure {
        id,
        title: &task.title,
        prose: task.acceptance_prose.as_deref().unwrap_or(""),
        accept: &accept,
        cascade: task.cascade.as_deref(),
        attempt: s.attempts,
        max_attempts: s.attempt_ceiling(cfg.defaults.max_attempts),
        worker: s.attempt_worker.as_deref().unwrap_or("?"),
        model: cfg
            .workers
            .iter()
            .find(|w| Some(w.name.as_str()) == s.attempt_worker.as_deref())
            .map(|w| w.model.as_str())
            .unwrap_or("?"),
        error: err,
        history: &history.join("\n"),
    };
    let log: &dyn Fn(&str) = &|_| {};
    let fault = decider.ask(
        st,
        store,
        "triage",
        "attempt_failed",
        Some((id, s.attempts)),
        "fault",
        &triage::fault_question(&f),
        &FAULT_OPTIONS,
        log,
    );
    // The `fault` record is complete once its warning is out.
    if fault.band == crate::decision::Band::Apply.name() && fault.top == "infra_config" {
        println!(
            "  ⚠ {id}: campaign-wide config fault suspected (p={:.2}, {}) — sibling tasks will likely fail the same way",
            fault.p, err.lines().next().unwrap_or("")
        );
    }
    let mut fault = fault;
    fault.action = Some("assessed".to_string());
    fault.applied = fault.band == crate::decision::Band::Apply.name();
    fault.note = Some("why the attempt failed; `infra_config` warns campaign-wide".to_string());
    decider.commit(&fault);
    let next = decider.ask(
        st,
        store,
        "triage",
        "attempt_failed",
        Some((id, s.attempts)),
        "next",
        &triage::next_question(&f, &fault.top, fault.p),
        &NEXT_OPTIONS,
        log,
    );
    let d = triage::decide(&next, task.cascade.is_some(), director);
    let mut next = next;
    next.action = Some(d.action.to_string());
    next.applied = d.applied;
    next.note = Some(d.note.clone());
    match d.action {
        "give_up" => {
            s.state = TaskState::Failed;
            s.last_error = Some(format!(
                "decision: give_up (p={:.2}, fault={}) — {}",
                next.p, fault.top, err
            ));
            exhausted.push(id.to_string());
            println!(
                "  ⛐ {id} gave up after attempt {} (decision model: p={:.2}, fault={})",
                s.attempts, next.p, fault.top
            );
        }
        "escalate_cascade" if d.applied => {
            s.cascade_top = true;
            println!(
                "  ↗ {id} escalating to the strongest cascade worker (decision model: p={:.2})",
                next.p
            );
        }
        _ => {}
    }
    if let Some(leaning) = d.consult {
        revise.push((id.to_string(), leaning));
    }
    decider.commit(&next);
}

/// UCB1 selection among the free, enabled, filter-matching workers.
pub fn pick_worker<'a>(
    cfg: &'a Config,
    busy: &Mutex<HashMap<String, usize>>,
    backoff: &Mutex<HashMap<String, BackoffState>>,
    router: &Router,
    filter: Option<&str>,
) -> Option<&'a crate::config::Worker> {
    let busy = busy.lock().unwrap();
    let backoff = backoff.lock().unwrap();
    let now = std::time::Instant::now();
    // The director never executes campaign tasks: it advises (spec:
    // director/director-actions-are-validated-before-they-take-effect — "the
    // director SHALL NOT be able to ... mark a task done, merge anything"),
    // and a worker that both judges and builds would blur that line. The
    // decide worker is an advisor too (spec: decisions/decide-worker-is-
    // never-routed-task-work).
    let director_worker = cfg
        .goal
        .as_ref()
        .and_then(|g| g.director.as_ref())
        .map(|d| d.worker.as_str());
    let decider_worker = cfg.decider_worker();
    let eligible: Vec<&crate::config::Worker> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled)
        .filter(|w| Some(w.name.as_str()) != director_worker)
        .filter(|w| Some(w.name.as_str()) != decider_worker)
        .filter(|w| match filter {
            Some(f) => w.name == f,
            None => true,
        })
        .filter(|w| {
            let cap = if w.max_in_flight == 0 {
                1
            } else {
                w.max_in_flight as usize
            };
            busy.get(&w.name).copied().unwrap_or(0) < cap
        })
        .filter(|w| !matches!(backoff.get(&w.name), Some(state) if state.until > now))
        .collect();
    router.pick(eligible)
}

/// Cascade (escalation) routing: the worker for a task's attempt under a
/// declared `cascade`, when one applies. `attempt` is 1-based; the cascade
/// is CHEAPEST-FIRST — enforced at load by `normalize_cascade_costs`
/// (zai-quota policy: the author declares membership, af owns the order),
/// so attempt N tries `cascade[N-1]` knowing the cheapest worker ran first. Returns `None` when
/// the task has no cascade, the attempt is past the cascade, the named
/// worker is disabled, or it is busy with another task — the caller then
/// falls back to UCB1 exactly as today. The gate remains the sole arbiter:
/// this only changes WHO is dispatched, never whether work is accepted.
pub(crate) fn cascade_worker<'a>(
    cfg: &'a Config,
    task: &crate::config::Task,
    attempt: u32,
    busy: &Mutex<HashMap<String, usize>>,
) -> Option<&'a crate::config::Worker> {
    let cascade = task.cascade.as_ref()?;
    if attempt == 0 {
        return None;
    }
    let idx = (attempt - 1) as usize;
    let name = cascade.get(idx)?;
    // The decide worker advises and is never dispatched task work, not even
    // when a cascade names it (spec: decisions/decide-worker-is-never-
    // routed-task-work).
    if Some(name.as_str()) == cfg.decider_worker() {
        return None;
    }
    let busy = busy.lock().unwrap();
    cfg.workers
        .iter()
        .find(|w| w.name == *name && w.enabled && busy.get(&w.name).copied().unwrap_or(0) == 0)
}

/// The LAST cascade entry when it is enabled and free (spec: scheduling/
/// cascade-escalation-routing — a decision-layer escalation jumps to the
/// strongest worker). `None` without a cascade, when the entry is missing
/// or busy, or when it is the decide worker.
pub(crate) fn top_cascade_worker<'a>(
    cfg: &'a Config,
    task: &crate::config::Task,
    busy: &Mutex<HashMap<String, usize>>,
) -> Option<&'a crate::config::Worker> {
    let name = task.cascade.as_ref()?.last()?;
    if Some(name.as_str()) == cfg.decider_worker() {
        return None;
    }
    let busy = busy.lock().unwrap();
    cfg.workers
        .iter()
        .find(|w| w.name == *name && w.enabled && busy.get(&w.name).copied().unwrap_or(0) == 0)
}

/// The worker for a task's next attempt: with an escalation flag set
/// (`cascade_top`, ADR-18) the strongest cascade worker wins; otherwise the
/// cascade worker when one applies (task has a `cascade` and no explicit
/// `--worker` filter), else the UCB1 pick. An explicit filter overrides
/// both — the operator's pin is a stronger constraint than the task's
/// escalation intent.
#[allow(clippy::too_many_arguments)] // every routing input, incl. the escalation flag (ADR-18)
pub fn pick_for_attempt<'a>(
    cfg: &'a Config,
    task: &crate::config::Task,
    attempt: u32,
    busy: &Mutex<HashMap<String, usize>>,
    backoff: &Mutex<HashMap<String, BackoffState>>,
    router: &Router,
    filter: Option<&str>,
    escalate_top: bool,
) -> Option<&'a crate::config::Worker> {
    if filter.is_none() {
        if escalate_top {
            if let Some(w) = top_cascade_worker(cfg, task, busy) {
                return Some(w);
            }
        }
        if let Some(w) = cascade_worker(cfg, task, attempt, busy) {
            return Some(w);
        }
    }
    pick_worker(cfg, busy, backoff, router, filter)
}

/// `af run`: parallel dispatch loop for LLM task execution.
///
/// This is the main orchestrator loop. It:
///
/// 1. **Reaps** completed attempts from the channel
/// 2. **Checks budget** against `AF_MAX_WALL_CLOCK_S`
/// 3. **Detects deadlocks** (no ready tasks but work remains)
/// 4. **Dispatches** ready tasks to free workers (UCB1 routing)
/// 5. **Auto-reuses** archived work when scope allows (pre-dispatch)
///
/// The loop uses a **poll-wake** strategy: it polls every `AF_POLL` seconds
/// (default 15s), but wakes immediately when an attempt completes, reducing
/// average dispatch latency to near-zero for busy campaigns.
///
/// **Performance**: Receipt loading is cached and updated incrementally when
/// new attempts complete, avoiding full directory scans on every iteration.
///
/// **Exit codes**:
/// - `0`: all in-scope tasks done (and the goal's done gate, when declared, passed)
/// - `2`: deadlock detected (after a declared director had its consultation)
/// - `3`: wall-clock/token budget exhausted, or a `af stop` drain
/// - `4`: goal unmet — all tasks done, the done gate failed and no director
///   action remains (goal-directed campaigns only)
///
/// **Director** (goal-directed campaigns, `openspec/specs/director`): a
/// campaign with `goal.director` is consulted ONLY at decision points —
/// (a) deadlock, (b) a task exhausted its retries, (c) all done but the done
/// gate fails, (d) the campaign spend crossed a budget quarter, (e) every
/// `check_every_rounds` dispatch rounds. Every consultation is journaled,
/// every action validated; the director can only add/revise tasks and
/// re-arm exhausted ones with a hint, never bypass a gate or merge.
// PidFile: removes the pid file on any exit path of `run_loop` (drop runs on
// normal returns AND on unwinding panics). A `kill -9` leaves it behind;
// `af stop` reports a stale pid file as a warning, never fatal.
#[derive(Default)]
pub(crate) struct PidFile(PathBuf);

impl PidFile {
    pub(crate) fn write(st: &Settings) -> Option<PidFile> {
        let p = st.state_dir.join("af.pid");
        std::fs::write(&p, format!("{}\n", std::process::id())).ok()?;
        Some(PidFile(p))
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Parallel dispatch capacity for a round, derived from the CURRENT config.
/// `AF_MAX_PARALLEL` unset/`0` (the default) means "one slot per enabled
/// worker, recomputed on every hot reload": appending a worker to
/// `workers.json` grows the pool mid-run and setting one `enabled: false`
/// shrinks it. An explicit `AF_MAX_PARALLEL=N` is a fixed ceiling that is
/// never recomputed, however the worker set changes. The capacity is always
/// at least `1`, so a malformed mid-run edit can never strand a round.
pub fn pool_capacity(st: &Settings, cfg: &Config) -> usize {
    let cap = if st.max_parallel == 0 {
        cfg.workers.iter().filter(|w| w.enabled).count()
    } else {
        st.max_parallel
    };
    cap.max(1)
}

/// The `(tasks, workers)` mtimes as of the last reload attempt. `None` until
/// the first attempt; files that vanished keep the last good config.
fn cfg_files_mtime(st: &Settings) -> Option<(std::time::SystemTime, std::time::SystemTime)> {
    Some((
        std::fs::metadata(&st.tasks_file).ok()?.modified().ok()?,
        std::fs::metadata(&st.workers_file).ok()?.modified().ok()?,
    ))
}

/// Hot-reload the task/worker config (feedback §6.2). Returns a fresh config
/// only when the files changed since the last ATTEMPT and parse cleanly; a
/// parse/validation failure warns ONCE per generation and yields `None` (the
/// caller keeps the last good config). Mtime-gated so a 15 s poll does not
/// re-parse untouched files.
pub(crate) fn hot_reload(
    st: &Settings,
    seen: &mut Option<(std::time::SystemTime, std::time::SystemTime)>,
) -> Option<crate::config::Config> {
    let mt = cfg_files_mtime(st)?;
    if Some(mt) == *seen {
        return None;
    }
    *seen = Some(mt);
    match crate::config::load_full(
        &st.tasks_file,
        &st.workers_file,
        crate::config::af_var("AF_REPOS_JSON").map(PathBuf::from),
    ) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("warning: config reload failed, keeping last good config: {e}");
            None
        }
    }
}

pub fn run_loop(cfg: &Config, st: &Settings, opts: &RunOptions) -> i32 {
    if opts.dry_run {
        return dry_run(cfg, st);
    }

    // Owned copy: the loop hot-reloads the task/worker config between rounds
    // (feedback §6.2) so an operator's scope fix reaches the next retry
    // without a process restart.
    let mut cfg = cfg.clone();

    let store = Store::new(st.state_dir.clone());
    // Remember where the config came from so `af status`/`af cost` resolve the
    // same files from any cwd (see config::read_run_meta). Best-effort.
    {
        let meta = serde_json::json!({
            "tasks": st.tasks_file.to_string_lossy(),
            "workers": st.workers_file.to_string_lossy(),
            "repo": st.repo_dir.to_string_lossy(),
        });
        let _ = std::fs::write(
            st.state_dir.join("af-run.meta"),
            serde_json::to_vec_pretty(&meta).unwrap_or_default(),
        );
    }
    // Single writer per AF_STATE_DIR: a second `af run` must not clobber
    // run-state.json. Held (and released on drop) for the whole run.
    let _lock = match store.acquire_lock() {
        Ok(g) => g,
        Err(err) => {
            eprintln!("config error: {err}");
            return 2;
        }
    };
    let poll = opts.poll_secs.unwrap_or(st.poll_secs);
    let max_attempts = cfg.defaults.max_attempts;
    let retry_delay_s = cfg.defaults.retry_delay_s;
    // --once dispatches no second attempt, so it never paces one either
    // (the wait would only delay the exit).
    let pace_retries = !opts.once;

    // --- self-heal: remove orphan worktrees from dead attempts ---
    // A corrupt ledger is an ERROR, never a fresh campaign: refusing here is
    // what stops a torn state file from silently re-buying every task.
    let mut status = match store.load_checked() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("config error: {err}");
            return 2;
        }
    };
    let stale_running: Vec<String> = status
        .iter()
        .filter(|(_, s)| s.state == TaskState::Running)
        .map(|(k, _)| k.clone())
        .collect();
    // Multi-repo (ADR-11): heal tries every configured repo + the default.
    let mut repo_list: Vec<(String, PathBuf)> = cfg
        .repos
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    repo_list.push(("(default)".to_string(), st.repo_dir.clone()));
    worktree::heal(
        &repo_list,
        &st.worktree_root,
        &st.branch_prefix,
        &stale_running,
    );
    // Effect-sandwich resume (pi-durable): for each stale `running` task,
    // finish only the effects its dead attempt had not yet committed — a
    // crash must never re-run the expensive, non-replayable agent step.
    for id in &stale_running {
        let receipt = heal_stale_attempt(&cfg, st, &mut status, id, max_attempts);
        // The reset state is durable BEFORE the interrupted receipt becomes
        // visible: an observer polling both files must never see the
        // receipt with the killed attempt's stale Running/Spawned state
        // (interrupted_r22 pins this ordering).
        let _ = store.save(&status);
        if let Some(r) = receipt {
            let _ = store.append_receipt(&r);
        }
    }

    let log_dir = store.log_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let _ = std::fs::create_dir_all(store.prompt_dir());

    // The director (spec: director/director-is-consulted-only-at-decision-
    // points): `None` without a declared `goal.director`; with
    // `--no-director` it exists but consults nothing and journals nothing,
    // so the done gate and exit codes stay exactly as declared.
    let mut director = Control::new(&cfg, st, !opts.no_director);
    if director.is_some() && opts.no_director {
        println!("director: disabled for this run (--no-director)");
    }
    // Decision layer (ADR-18): `None` without a `decisions` block — then no
    // triage, no pre-screen, nothing journaled (hard contract).
    let mut decider = crate::decision::Decider::new(&cfg, st);
    if let Some(d) = decider.as_ref() {
        println!(
            "decisions: decide worker `{}` (apply ≥ {}, escalate ≥ {})",
            d.worker_name(),
            cfg.decisions.as_ref().map(|x| x.apply_at).unwrap_or(0.0),
            cfg.decisions.as_ref().map(|x| x.escalate_at).unwrap_or(0.0)
        );
    }
    // Tasks that exhausted their retries since the last consultation
    // (coalesced into ONE decision point per reap) and the dispatch-round /
    // periodic-check bookkeeping for decision points (b) and (e).
    let mut exhausted_since_last: Vec<String> = Vec::new();
    // Triage outcomes that ask for a director consultation — point (f),
    // reason `triage` (spec: decisions/triage-actions-ride-existing-rails).
    let mut revise_since_last: Vec<(String, String)> = Vec::new();
    let mut dispatch_rounds: u32 = 0;
    let mut checked_at_round: u32 = 0;

    let (tx, rx) = mpsc::channel::<LoopMsg>();
    let merge_locks = worktree::MergeLocks::new();
    let worker_busy: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let worker_backoff: Arc<Mutex<HashMap<String, BackoffState>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let running: Arc<Mutex<HashMap<String, ()>>> = Arc::new(Mutex::new(HashMap::new()));

    let enabled = cfg.workers.iter().filter(|w| w.enabled).count();
    let mut enabled_workers = enabled;
    let max_parallel = if st.max_parallel == 0 {
        enabled
    } else {
        st.max_parallel
    }
    .max(1);

    // One gate verdict per (task, commit) per run, shared with the pre-dispatch
    // reuse path exactly like `merge_locks`.
    let gate_verdicts = crate::run::gate_verdicts::GateVerdicts::new();
    let mut ctx = ExecCtx {
        cfg: cfg.clone(),
        st: st.clone(),
        store: store.clone(),
        merge_locks: merge_locks.clone(),
        gate_verdicts: gate_verdicts.clone(),
    };

    // Cooperative stop + identity (feedback §6.3/§6.4): the pid file names
    // the orchestrator (af stop signals it); the stop flag file switches the
    // loop into drain mode. Both live in the state dir; the pid file is
    // removed on any exit path (drop guard — a hard kill leaves it behind,
    // and `af stop` reports it as stale, never fatal).
    let _pid = PidFile::write(st);
    let stop_flag = st.state_dir.join("stop");
    let mut draining = false;
    let mut last_cfg_mt = cfg_files_mtime(st);
    // Dogfood-r1 operator finding: a config path that cannot be stat'd made
    // hot_reload() early-return None on EVERY tick, silently — a run whose
    // --tasks never reached Settings stat-failed forever and 0 reloads in
    // 13 h drew no warning. Say it once, up front, where the operator sees
    // it (main.rs now propagates the CLI flags, so this only fires for
    // genuinely unstatable paths).
    if last_cfg_mt.is_none() {
        eprintln!(
            "warning: cannot stat {} (or {}) — config hot-reload is DISABLED for this run; fix the path or export AF_TASKS_JSON/AF_WORKERS_JSON",
            st.tasks_file.display(),
            st.workers_file.display()
        );
    }

    println!(
        "agentflow run: {} tasks, {enabled} enabled worker(s), max_parallel={max_parallel}",
        cfg.tasks.len()
    );

    // A --worker filter naming no enabled worker could never dispatch → hang.
    // Fail fast instead.
    if let Some(f) = &opts.worker_filter {
        let ok = cfg.workers.iter().any(|w| w.enabled && &w.name == f);
        if !ok {
            eprintln!("config error: --worker '{f}' matches no enabled worker");
            return 2;
        }
    }

    // In-scope tasks: all tasks, or only the --task filter target. Completion
    // and deadlock are judged on this scope so out-of-scope work never blocks.
    // Rebuilt after every hot-reload (the task set may change mid-run).
    macro_rules! in_scope_of {
        ($cfg:expr) => {
            $cfg.tasks
                .iter()
                .filter(|t| match &opts.task_filter {
                    Some(f) => &t.id == f,
                    None => true,
                })
                .collect::<Vec<&crate::config::Task>>()
        };
    }
    let mut in_scope: Vec<&crate::config::Task> = in_scope_of!(cfg);
    if let Some(f) = &opts.task_filter {
        if in_scope.is_empty() {
            eprintln!("config error: --task '{f}' matches no task");
            return 2;
        }
    }

    // --- dispatch loop ---
    // Pre-dispatch archived-branch reuse (r13-auto-recover): ON by default,
    // switchable off with AF_NO_REUSE=1. `reuse_considered` holds the ARCHIVE
    // BRANCH names already judged this run, so a specific archive is
    // re-validated at most once (a rejected candidate is never retried, and
    // its reason is logged at most once) while the TASK stays reconsiderable
    // for a NEWER archive — including one a failed attempt in this same run
    // just archived. The one task-id burn that remains is the gate-failure
    // fallback: after a SECOND gate failure the next attempt MUST be a fresh
    // agent run, never another re-validation of the same rejected archive.
    // Since #7 the gate itself runs on the re-validation thread, but the
    // candidate bookkeeping stays on the loop: see `reuse_candidate`.
    let reuse_enabled = !reuse_disabled();
    let mut reuse_considered: HashSet<String> = HashSet::new();
    // Dirty-merge-target pre-flight: which dirty sets were already logged.
    let mut dirty_noted: HashSet<String> = HashSet::new();
    // Pinned-branch pre-flight: which (repo, current branch) conditions were
    // already logged (one line per distinct condition, like `dirty_noted`).
    let mut branch_noted: HashSet<String> = HashSet::new();
    // Parked merges (phase `merge_blocked`): which block reasons were
    // already logged (one line per distinct reason — the reap's park and
    // the loop's re-parks share this set, spec:
    // worktree/a-blocked-merge-parks-the-attempt).
    let mut blocked_noted: HashSet<String> = HashSet::new();
    // Measured routing (ADR-12): replay receipts into per-worker stats.
    // Interrupted attempts are NOT worker verdicts (r9-interrupted): a kill
    // that says nothing about the worker must not dent its rate, so filter
    // them out at the call site before they reach the router.
    // Incremental receipts (B.3 / dogfood-r1 hot spot #2): the receipts
    // ledger is append-only, so a `ReceiptIndex` parses each receipt file
    // AT MOST ONCE for the life of the run — the startup replay below and
    // every poll's refresh only ever read NOT-YET-SEEN files, never a full
    // reparse of the whole ledger.
    let mut receipt_idx = ReceiptIndex::new();
    store.refresh_receipts(&mut receipt_idx);
    let all_receipts = receipt_idx.receipts();
    let verdicts: Vec<Receipt> = all_receipts
        .iter()
        .filter(|r| r.counts_as_verdict())
        .cloned()
        .collect();
    let mut router = Router::from_receipts(&verdicts);
    // One-turn infra cooldown (spec:
    // scheduling/the-router-cools-down-infra-failing-workers-for-one-turn):
    // the verdicts filter above STRIPS infra receipts (they are not trust
    // verdicts), so the cooldown reads the UNFILTERED list instead — a
    // worker whose LAST attempt failed with the `[infra]` classification is
    // skipped for exactly one dispatch turn, then eligible again. Trust
    // stats are untouched: the cooldown is a routing skip only, never a
    // reliability verdict (no config knob, no persistence).
    for rec in &all_receipts {
        router.set_last_attempt_infra(&rec.worker, rec.failure_class.as_deref() == Some("infra"));
    }
    // The campaign-wide assumed price joins the tie-break's cost comparison,
    // so a worker that declares nothing is comparable instead of neutral.
    router.set_assumed_price(cfg.defaults.assume_price_per_mtok_usd);
    // Performance cache: avoid re-reading receipts on every loop iteration.
    // The receipts only change when a new attempt completes (handled by
    // reap), so we update `all_receipts_cache`, `measured_cache`
    // (wall-clock), and `tokens_cache` (token spend) there.
    let mut all_receipts_cache = all_receipts;
    let mut measured_cache = consumed_wall_clock_s(&all_receipts_cache, &in_scope);
    let mut tokens_cache = consumed_tokens(&all_receipts_cache, &in_scope);
    loop {
        // Reap finished tasks — BLOCKING while attempts are in flight, so
        // a completion wakes the dispatcher immediately instead of it
        // idling through the poll interval. poll_secs stays the UPPER
        // BOUND on how long the loop may idle before re-evaluating
        // (deadlock detection, self-heal and edge cases still re-check on
        // schedule). With nothing in flight no completion can arrive (an
        // attempt is registered in `running` before its thread is
        // spawned), so drain without waiting and re-evaluate at once.
        let wait = if running.lock().unwrap().is_empty() {
            None
        } else {
            Some(Duration::from_secs(poll.max(1)))
        };
        // Reap finished attempts; the receipt index below picks up whatever
        // receipts the reap (or a recover) appended.
        let reaped = reap(
            &rx,
            &running,
            &worker_busy,
            &worker_backoff,
            &mut router,
            &mut status,
            &store,
            max_attempts,
            enabled_workers,
            wait,
            &mut TriageCtx {
                cfg: &cfg,
                st,
                decider: &mut decider,
                director: director.as_ref().is_some_and(|d| d.enabled()) && !opts.once,
            },
            retry_delay_s,
            &mut blocked_noted,
        );
        exhausted_since_last.extend(reaped.exhausted);
        revise_since_last.extend(reaped.revise);
        // Pick up receipts appended since the last poll (reap or recover
        // writes them). Incremental (B.3): the index parses ONLY the
        // not-yet-seen receipt files — a quiet poll costs a directory scan
        // and zero parses — and the derived caches are recomputed only
        // when the index actually grew.
        if store.refresh_receipts(&mut receipt_idx) {
            all_receipts_cache = receipt_idx.receipts();
            measured_cache = consumed_wall_clock_s(&all_receipts_cache, &in_scope);
            tokens_cache = consumed_tokens(&all_receipts_cache, &in_scope);
        }

        // Hot-reload (feedback §6.2): plan this round against the CURRENT
        // tasks/workers files. A reload failure keeps the last good config
        // (warn once per broken generation) — a typo must not kill a campaign.
        if let Some(fresh) = hot_reload(st, &mut last_cfg_mt) {
            enabled_workers = fresh.workers.iter().filter(|w| w.enabled).count();
            println!(
                "config reloaded: {} task(s), {} worker(s), pool capacity {}",
                fresh.tasks.len(),
                fresh.workers.len(),
                pool_capacity(st, &fresh)
            );
            cfg = fresh;
            ctx.cfg = cfg.clone();
            in_scope = in_scope_of!(cfg);
        }

        // Director decision points (spec: director/director-is-consulted-
        // only-at-decision-points). (b) retries exhausted: one consultation
        // per reap, naming every task that just gave up with its receipt
        // history. (d) budget quarter of the CAMPAIGN's spend. (e) periodic
        // check. Each runs at most once per iteration and only while the
        // run is live — never in `--once`, never while draining.
        if director.is_some() && !opts.once && !draining {
            let mut created_work = false;
            // (f) triage revision / leaning: one consultation per reap
            // naming every queued task (ADR-18). Counts as a round.
            if !revise_since_last.is_empty() {
                let queued = std::mem::take(&mut revise_since_last);
                let ids: Vec<String> = queued.iter().map(|(id, _)| id.clone()).collect();
                let explanation = queued
                    .iter()
                    .map(|(id, leaning)| {
                        let err = status
                            .get(id)
                            .and_then(|s| s.last_error.as_deref())
                            .map(|e| e.lines().next().unwrap_or("").to_string())
                            .unwrap_or_default();
                        format!("{id}: {leaning}; last failure: {err}")
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                created_work |= consult_director(
                    &mut director,
                    &mut decider,
                    reason::TRIAGE,
                    explanation,
                    &ids,
                    &cfg,
                    &mut status,
                    st,
                    &store,
                )
                .creates_work;
            }
            if !exhausted_since_last.is_empty() {
                let ids = std::mem::take(&mut exhausted_since_last);
                let errors: Vec<String> = ids
                    .iter()
                    .filter_map(|id| {
                        let s = status.get(id)?;
                        let e = s.last_error.as_deref()?;
                        Some(format!("{id}: {}", e.lines().next().unwrap_or("")))
                    })
                    .collect();
                let explanation = format!(
                    "{} exhausted {} attempt(s): {}",
                    ids.join(", "),
                    max_attempts,
                    errors.join("; ")
                );
                created_work |= consult_director(
                    &mut director,
                    &mut decider,
                    reason::RETRIES_EXHAUSTED,
                    explanation,
                    &ids,
                    &cfg,
                    &mut status,
                    st,
                    &store,
                )
                .creates_work;
            }
            let campaign_spent = campaign_spend_usd(&cfg, &all_receipts_cache);
            if let Some(why) = director
                .as_mut()
                .and_then(|d| d.cost_trigger(campaign_spent))
            {
                created_work |= consult_director(
                    &mut director,
                    &mut decider,
                    reason::BUDGET,
                    why,
                    &[],
                    &cfg,
                    &mut status,
                    st,
                    &store,
                )
                .creates_work;
            }
            if dispatch_rounds > checked_at_round
                && director
                    .as_ref()
                    .is_some_and(|d| d.periodic_due(dispatch_rounds))
            {
                checked_at_round = dispatch_rounds;
                created_work |= consult_director(
                    &mut director,
                    &mut decider,
                    reason::CHECK,
                    format!("periodic check after {dispatch_rounds} dispatch round(s)"),
                    &[],
                    &cfg,
                    &mut status,
                    st,
                    &store,
                )
                .creates_work;
            }
            // An applied action that creates work (new/revised task in
            // tasks.json, or a re-armed task) must reach the next round:
            // force the hot-reload to look again.
            if created_work {
                last_cfg_mt = None;
            }
        }

        // Cooperative stop (feedback §6.4): no NEW dispatches while draining;
        // in-flight attempts finish through their normal reap path.
        if !draining && stop_flag.exists() {
            let _ = std::fs::remove_file(&stop_flag);
            draining = true;
            println!("-- stop requested: draining in-flight attempts (no new dispatches) --");
        }
        if draining && running.lock().unwrap().is_empty() {
            println!("\nStopped (drained; in-flight attempts finished).");
            println!("{}", board_of(&cfg, &status));
            return 3;
        }

        // Terminal conditions (judged on the in-scope tasks only).
        let all_done = in_scope
            .iter()
            .all(|t| matches!(status.get(&t.id).map(|s| &s.state), Some(TaskState::Done)));
        if all_done && running.lock().unwrap().is_empty() {
            // Goal-directed campaigns (spec: director/done-gate-decides-
            // campaign-success): the done gate decides. Without a goal the
            // exit-code contract is unchanged.
            if let Some(goal) = cfg.goal.as_ref() {
                let (passed, code, text) = run_done_gate(goal, &cfg, st);
                if passed {
                    println!("goal met: done gate exited 0");
                    println!("{}", board_of(&cfg, &status));
                    print_director_line(&director);
                    return 0;
                }
                eprintln!("goal unmet: done gate `{}` exited {code}", goal.done);
                let mut created_work = false;
                let d_model = director.as_ref().map(|d| d.model_name());
                if let Some(d) = director.as_mut() {
                    d.set_done_output(&text);
                }
                if director.is_some() {
                    let d_model = d_model.unwrap_or_default();
                    // A transient director-seat failure (provider 5xx/429/timeout) must
                    // not end a continuous campaign - retry the consult, bounded, with
                    // escalating backoff. A config error (unknown model, bad key) and a
                    // deliberate no-op are respected as-is.
                    for try_n in 1..=3u32 {
                        let c = consult_director(
                            &mut director,
                            &mut decider,
                            reason::GOAL_UNMET,
                            format!("done gate `{}` exited {code}", goal.done),
                            &[],
                            &cfg,
                            &mut status,
                            st,
                            &store,
                        );
                        if c.creates_work {
                            created_work = true;
                            break;
                        }
                        if c.transient_error {
                            let why = c.error.clone().unwrap_or_default();
                            if try_n < 3 {
                                let wait = 30u64 * try_n as u64 * try_n as u64;
                                eprintln!(
                                    "director seat {d_model} down ({}); retrying in {wait}s ({try_n}/2)\n",
                                    why.lines().next().unwrap_or("?"),
                                );
                                std::thread::sleep(Duration::from_secs(wait));
                                continue;
                            }
                            eprintln!(
                                "FATAL (operator action): director seat {d_model} is down - {}\n",
                                why.lines().next().unwrap_or("?"),
                            );
                            eprintln!(
                                "  the campaign is stopping with work remaining. Restart when the seat recovers,\n  or re-launch with a healthy model (the director model is a launch-time config param)."
                            );
                        }
                        break;
                    }
                }
                if created_work {
                    println!(
                        "director: new work scheduled — the done gate re-runs once it is done"
                    );
                    last_cfg_mt = None;
                    continue;
                }
                println!("{}", board_of(&cfg, &status));
                print_director_line(&director);
                // The done gate's output is the LAST thing on stdout (spec:
                // green-board-unmet-goal).
                println!("\ndone gate output (last lines of `{}`):", goal.done);
                print!("{}", last_lines(&text, 20));
                return 4;
            }
            println!("\nAll tasks done.");
            println!("{}", board_of(&cfg, &status));
            return 0;
        }
        // Cost ceilings (r8-budget-cap + token-budget-ceiling): use cached
        // receipts for performance. Updated incrementally by reap() when new
        // receipts are appended. 0 disables either ceiling entirely.
        let measured = if st.max_wall_clock_s == 0 {
            0.0
        } else {
            measured_cache
        };
        let measured_tokens = if st.max_tokens == 0 { 0 } else { tokens_cache };
        let over_budget = wall_clock_budget_exhausted(st, measured)
            || token_budget_exhausted(st, measured_tokens);

        // PARKED-MERGE RETRY (spec: worktree/a-blocked-merge-parks-the-
        // attempt): a task parked with phase `merge_blocked` gets ONLY its
        // merge retried — never an agent, never a gate — no earlier than
        // `retry_delay_s` after the previous try, until the merge lands or
        // the run stops. Runs synchronously on the loop thread: a merge is
        // cheap and the pre-dispatch reuse path already runs whole gates
        // inline. `--once` never retries (one round only) — the parked task
        // waits for the next run's startup heal.
        if !opts.once {
            let (pace, changed) = retry_parked_merges(
                &cfg,
                st,
                &mut status,
                max_attempts,
                &mut router,
                &worker_backoff,
                &mut blocked_noted,
            );
            if changed {
                // Persist the retry's outcome (landed or re-parked) at once:
                // the next reap's journal reconciliation copies persisted
                // phases over this map, so a re-park must be on disk before
                // then or it would be rolled back to the stale pre-retry
                // copy.
                let _ = store.save(&status);
            }
            if pace && running.lock().unwrap().is_empty() {
                std::thread::sleep(Duration::from_secs(poll.max(1)));
            }
        }

        let running_ids: Vec<String> = running.lock().unwrap().keys().cloned().collect();
        // A parked merge (phase `merge_blocked`) still makes progress by
        // itself: the loop retries ONLY the merge on later passes, so a
        // board whose only open task is parked is a WAIT, not a deadlock
        // (spec: worktree/a-blocked-merge-parks-the-attempt — "until it
        // succeeds or the run stops").
        let parked_waiting = status.values().any(|s| {
            s.state == TaskState::Running
                && matches!(s.phase, Some(crate::state::AttemptPhase::MergeBlocked(_)))
        });
        if running_ids.is_empty() {
            // Nothing in flight: progress is possible only if something is
            // ready. Otherwise this is a deadlock (failed/absent deps, or a
            // --task target waiting on out-of-scope work).
            let ready_in_scope = scheduler::ready_tasks(&cfg, &status, &[], max_attempts)
                .into_iter()
                .filter(|t| in_scope.iter().any(|s| s.id == t.id))
                .count();
            // Budget stop TERMINATES here: a ready-but-undispatched task
            // would otherwise keep the "progress is possible" check happy
            // forever, spinning the loop. Completion above already won, so
            // reaching this point means work genuinely remains.
            if over_budget && ready_in_scope > 0 {
                let not_started = in_scope
                    .iter()
                    .filter(|t| {
                        matches!(
                            status.get(&t.id).map(|s| &s.state),
                            None | Some(TaskState::Ready)
                        )
                    })
                    .count();
                if token_budget_exhausted(st, measured_tokens) {
                    eprintln!(
                        "token budget exhausted: spent {measured_tokens} of {} tokens cap; {not_started} in-scope task(s) not started",
                        st.max_tokens
                    );
                } else {
                    eprintln!(
                        "wall-clock budget exhausted: spent {measured:.1}s of {}s cap; {not_started} in-scope task(s) not started",
                        st.max_wall_clock_s
                    );
                }
                return 3;
            }
            // Everything in scope finished while THIS cycle ran (e.g. a
            // parked merge landed above, after the cycle-start done check):
            // that is a completion, not a deadlock — `find_deadlock_in`
            // returns None for "nothing remaining" too, and the fallback
            // below would report the finished tasks as blocked. Fall
            // through; the next cycle's done check exits cleanly.
            let landed_mid_cycle = in_scope
                .iter()
                .all(|t| matches!(status.get(&t.id).map(|s| &s.state), Some(TaskState::Done)));
            if ready_in_scope == 0 && !parked_waiting && !landed_mid_cycle {
                let blocked = scheduler::find_deadlock_in(&cfg, &status, &[], &in_scope)
                    .unwrap_or_else(|| in_scope.iter().map(|t| t.id.clone()).collect());
                // Decision point (a): a declared, enabled director gets the
                // chance to unblock (add the missing dependency, re-arm the
                // failed one with a hint) BEFORE the run gives up; exit 2
                // is reported only after that consultation (spec:
                // scheduling/deadlock-detection). `--no-director` exits 2
                // immediately, exactly as before.
                if director.is_some() && !opts.once {
                    let created_work = consult_director(
                        &mut director,
                        &mut decider,
                        reason::DEADLOCK,
                        deadlock_explanation(&cfg, &status, &blocked),
                        &blocked,
                        &cfg,
                        &mut status,
                        st,
                        &store,
                    )
                    .creates_work;
                    if created_work {
                        println!("director: new work scheduled — re-evaluating");
                        last_cfg_mt = None;
                        continue;
                    }
                }
                eprintln!(
                    "DEADLOCK: no task can make progress. Blocked: {}",
                    blocked.join(", ")
                );
                eprintln!("{}", board_of(&cfg, &status));
                print_director_line(&director);
                return 2;
            }
        }

        // Dispatch a round — never while the ceiling is exhausted: attempts
        // already in flight are allowed to finish, only NEW ones are blocked.
        // The ceiling is RE-derivable every round: when the operator left
        // `AF_MAX_PARALLEL` to the default, the pool follows the current
        // enabled-worker count (pool_capacity over the reloaded config), so
        // adding/disabling workers mid-run grows/shrinks the pool live.
        let max_parallel = pool_capacity(st, &cfg);
        if !over_budget && !draining && running.lock().unwrap().len() < max_parallel {
            let running_now = running.lock().unwrap().keys().cloned().collect::<Vec<_>>();
            let ready = scheduler::ready_tasks(&cfg, &status, &running_now, max_attempts);
            // True when this pass parked ≥1 task for a dirty merge target.
            // With every ready task parked, nothing is in flight on the next
            // iteration, so the reap has nothing to block on and the pass
            // would hot-spin re-checking git status ([spin], fixed below).
            let mut parked_pass = false;
            let mut dispatched = 0u32;
            for t in ready {
                if let Some(f) = &opts.task_filter {
                    if &t.id != f {
                        continue;
                    }
                }
                if matches!(status.get(&t.id).map(|s| &s.state), Some(TaskState::Done)) {
                    continue;
                }
                if running.lock().unwrap().len() >= max_parallel {
                    break;
                }
                // PRE-DISPATCH REUSE (GitHub #7: off the dispatch loop): a
                // rejected attempt's work is already on disk under an
                // archived branch, so re-buying it from a fresh agent is
                // pure waste. The CANDIDATE check is cheap git bookkeeping
                // (which archive, judged at most once per run, no gate);
                // the expensive half — the acceptance gate, bounded only
                // by `accept_timeout_s` (3000 s is a configured reality) —
                // runs on a re-validation THREAD while this loop keeps
                // dispatching and reaping unrelated ready tasks. The
                // re-validation consumes a parallel slot: it registers in
                // `running` before its thread spawns (exactly like an
                // attempt), so the task can never be agent-dispatched
                // while its archive is being gated, and the pool arithmetic
                // counts the gate-host load. The verdict is applied in the
                // loop's reap, which prints the 'reuse' verdict line when
                // the gate completes. `--once` is the exception: a single
                // diagnostic round runs the gate INLINE (today's
                // behaviour), so the round still ends with every ready task
                // either dispatched or reuse-decided.
                if reuse_enabled {
                    if let Some(branch) =
                        reuse_candidate(&cfg, st, &t, &status, &mut reuse_considered)
                    {
                        // The task's recorded merge target, resolved from the
                        // loop's run-state map (the thread never reads it).
                        let base_branch = status.get(&t.id).and_then(|s| s.base_branch.clone());
                        if opts.once {
                            let outcome = revalidate_archived_branch(
                                &cfg,
                                st,
                                &merge_locks,
                                &t,
                                &branch,
                                base_branch,
                                &gate_verdicts,
                            );
                            let reused = matches!(outcome, ReuseOutcome::Reused);
                            apply_reuse_verdict(
                                ReuseDone {
                                    task_id: t.id.clone(),
                                    branch,
                                    outcome,
                                },
                                &mut status,
                                st,
                                &store,
                            );
                            if reused {
                                continue;
                            }
                            // A decline falls through to the agent dispatch
                            // in THIS pass, exactly as before #7.
                        } else {
                            running.lock().unwrap().insert(t.id.clone(), ());
                            dispatched += 1;
                            println!(
                                "  \u{21ba} {} re-validating archived branch {} (gate)",
                                t.id, branch
                            );
                            let id = t.id.clone();
                            let task = t.clone();
                            let cfg2 = cfg.clone();
                            let st2 = st.clone();
                            let locks = merge_locks.clone();
                            let verdicts = gate_verdicts.clone();
                            let tx2 = tx.clone();
                            std::thread::spawn(move || {
                                // Same discipline as the attempt thread: a
                                // panic in the gate must not swallow the
                                // verdict — an unsent Reuse message would
                                // park the task in `running` forever. An
                                // error outcome declines the reuse (the
                                // task is dispatched to an agent instead).
                                let outcome = catch_thread_panic(|| {
                                    revalidate_archived_branch(
                                        &cfg2,
                                        &st2,
                                        &locks,
                                        &task,
                                        &branch,
                                        base_branch,
                                        &verdicts,
                                    )
                                })
                                .unwrap_or_else(|m| {
                                    ReuseOutcome::Error(format!(
                                        "re-validation thread panicked: {m}"
                                    ))
                                });
                                let _ = tx2.send(LoopMsg::Reuse(ReuseDone {
                                    task_id: id,
                                    branch,
                                    outcome,
                                }));
                            });
                            continue;
                        }
                    }
                }
                // DIRTY-MERGE-TARGET PRE-FLIGHT (World-Office, 2026-11-24): a
                // gate-passing attempt could not be merged into a dirty
                // checkout, so paying a 30-minute agent run for it is pure
                // waste. Park the dispatch — no receipt, no attempt spent;
                // the loop re-checks every round and resumes by itself once
                // the operator commits/stashes. Logged once per dirty set.
                let target = cfg.repo_dir_for(&t, &st.repo_dir);
                // PINNED-BRANCH PRE-FLIGHT (spec: lifecycle/dispatch-waits-
                // for-a-clean-merge-target): with a `repos.json` object entry
                // the repository's base branch is PINNED — a worktree cut
                // while the checkout sits on another branch would build on
                // the wrong base and could only merge into the wrong branch.
                // Park the dispatch the same way the dirty check does: no
                // receipt, no attempt spent, re-checked every cycle, resumed
                // the moment the operator checks the pinned branch out.
                // An UNREADABLE branch (not a repo, missing dir) is NOT a
                // park — that is the attempt's own error to report through
                // the worktree error path, exactly like the unreadable
                // status rule below.
                if let Some(pinned) = cfg.repo_branch(&t.repo) {
                    if let Ok(cur) = worktree::current_branch(&target) {
                        // Park only when the pinned branch actually EXISTS:
                        // a typo'd pin (`branch: "nope"`) can never be checked
                        // out, so parking would spin forever on a task whose
                        // real fate is the worktree error path — the attempt
                        // dispatches and fails there, naming repo and branch.
                        if cur != pinned && worktree::branch_exists(&target, &pinned) {
                            let what = format!("{} on '{cur}'", target.display());
                            if branch_noted.insert(what) {
                                eprintln!(
                                    "  ⏸ merge target on branch '{cur}' (campaign base is '{pinned}'); dispatch parked until it is back on '{pinned}'"
                                );
                                let s = status.entry(t.id.clone()).or_default();
                                s.state = TaskState::Ready;
                                s.last_error = Some(format!(
                                    "waiting: merge target on branch '{cur}' (campaign base is '{pinned}')"
                                ));
                                let _ = store.save(&status);
                            }
                            parked_pass = true;
                            continue;
                        }
                    }
                }
                // ALREADY-LANDED PRE-DISPATCH CHECK (spec:
                // lifecycle/a-task-already-landed-on-the-base-is-done-
                // without-an-agent): before paying for an agent, check
                // whether the task's work is ALREADY on the base branch —
                // see attempt_landed_on_base in recover.rs for the decision
                // and its empty-branch guard. The goal is satisfied: mark
                // the task done WITHOUT an agent, gate, receipt or spent
                // attempt, and remove the stale attempt worktree + branch.
                {
                    let attempt_branch = format!("{}/{}", st.branch_prefix, t.id);
                    if attempt_landed_on_base(&target, &t.id, &attempt_branch) {
                        let base = worktree::current_branch(&target).unwrap_or_default();
                        worktree::remove(
                            &target,
                            &worktree::Worktree {
                                path: st.worktree_root.join(&t.id),
                                branch: attempt_branch,
                            },
                        );
                        let s = status.entry(t.id.clone()).or_default();
                        s.state = TaskState::Done;
                        s.last_error = None;
                        s.phase = None;
                        let _ = store.save(&status);
                        println!("  ✓ {} already on {base} — done (agent not re-run)", t.id);
                        continue;
                    }
                }
                // An UNREADABLE status (not a repo, missing dir) is NOT a
                // park: that is the attempt's own error to report (the
                // worktree arm fails it cleanly). Parking here would spin
                // the loop forever on a task that can never dispatch.
                if let Ok(Some(p)) = worktree::first_dirty_path(&target) {
                    let what = format!("{} ({p})", target.display());
                    // First sighting this run: log it AND persist a status
                    // entry so `af status` explains the stall (the receipt
                    // stays unwritten — no attempt was spent).
                    if dirty_noted.insert(what.clone()) {
                        eprintln!(
                            "  ⏸ merge target dirty: {what}; dispatch parked until it is clean"
                        );
                        let s = status.entry(t.id.clone()).or_default();
                        s.state = TaskState::Ready;
                        s.last_error = Some(format!("waiting: merge target dirty ({what})"));
                        let _ = store.save(&status);
                    }
                    parked_pass = true;
                    continue;
                }
                // Per-task token ceiling: a task whose receipts already total
                // at least its `max_tokens` is not dispatched — it is set to
                // `failed` with a reason, exactly as `max_attempts` exhausts
                // a task. 0 or absent = no per-task cap. This is a dispatch
                // gate, not a mid-attempt kill (the provider reports usage
                // after the round-trip). Composes with the campaign ceiling.
                if let Some(cap) = t.max_tokens {
                    if cap > 0 {
                        let spent = consumed_tokens_for_task(&all_receipts_cache, &t.id);
                        if spent >= cap {
                            let s = status.entry(t.id.clone()).or_default();
                            s.state = TaskState::Failed;
                            s.last_error = Some(format!(
                                "token budget exhausted: spent {spent} of {cap} max_tokens"
                            ));
                            exhausted_since_last.push(t.id.clone());
                            let _ = store.save(&status);
                            eprintln!(
                                "  \u{2298} {} token budget exhausted: {spent}/{cap} tokens",
                                t.id
                            );
                            continue;
                        }
                    }
                }
                // Cascade (escalation) routing: a task with a `cascade` runs
                // the CHEAPEST worker first (attempt 1 = cascade[0]) and
                // escalates to the next on each retry, so a hard task pays
                // only the escalation it needs. The gate stays the sole
                // arbiter — a cascade only changes WHO is dispatched.
                // `pick_for_attempt` consults the cascade (skipped when an
                // explicit `--worker` filter is set) and falls back to UCB1
                // when the attempt is past the cascade, the cascade worker
                // is disabled, or it is busy. The attempt number is read
                // from persisted status (next attempt = attempts + 1)
                // BEFORE worker selection.
                let next_attempt = status.get(&t.id).map(|s| s.attempts).unwrap_or(0) + 1;
                // Decision-layer escalation (ADR-18): a `cascade_top` flag
                // routes the next attempt that RUNS AN AGENT to the
                // strongest cascade worker.
                // Only an attempt that runs an agent consumes the flag:
                // a durable attempt branch makes the next attempt a
                // gate-only retry (`execute::materialize_worktree` uses
                // the same predicate).
                let gate_only_next = crate::execute::attempt_branch_is_durable(
                    &target,
                    &st.branch_prefix,
                    &t.id,
                    cfg.repo_branch(&t.repo).as_deref(),
                );
                let escalate_top =
                    status.get(&t.id).map(|s| s.cascade_top).unwrap_or(false) && !gate_only_next;
                let worker = match pick_for_attempt(
                    &cfg,
                    &t,
                    next_attempt,
                    &worker_busy,
                    &worker_backoff,
                    &router,
                    opts.worker_filter.as_deref(),
                    escalate_top,
                ) {
                    Some(w) => w.clone(),
                    None => break, // no free worker this round
                };
                // Mark Running + persist BEFORE spawning (crash-safety).
                let attempt = {
                    let s = status.entry(t.id.clone()).or_default();
                    s.state = TaskState::Running;
                    // Fresh attempt: the journal restarts at Spawned (the
                    // worker commits it before spawning the agent). A crash
                    // in that window resumes as RerunAgent — always safe.
                    // Exception: a TURN-CAP CONTINUATION keeps its armed
                    // phase — execute.rs reads the persisted phase to decide
                    // fresh-agent-with-transcript-tail vs gate-only retry,
                    // and only records Spawned for non-continuations.
                    if s.phase != Some(crate::state::AttemptPhase::TurnCapContinuation) {
                        s.phase = None;
                    }
                    // Attempt identity (r11-attempt-identity): same save,
                    // same window. A crash after this point still leaves
                    // behind WHO ran the attempt and WHEN it started, so
                    // the startup heal can name the worker and measure an
                    // upper-bound duration instead of a placeholder.
                    s.attempt_started_ts = Some(crate::state::now_ts());
                    s.attempt_worker = Some(worker.name.clone());
                    // A FRESH attempt starts WITHOUT a heartbeat: the
                    // first reap tick stamps it, and an attempt that dies
                    // before any tick keeps the legacy unbounded wording
                    // (spec: state/interrupted-attempts-carry-a-heartbeat-
                    // bounded-duration). Clearing here also keeps a
                    // previous attempt's stamp from bounding the NEW one.
                    let _ = store.clear_heartbeats(std::slice::from_ref(&t.id));
                    // The attempt starts HERE, so it is counted HERE (r17-
                    // attempt-counted-at-dispatch), in this same save that
                    // is on disk before the agent spawns: the run that buys
                    // the attempt writes its own budget line. An
                    // orchestrator that dies mid-attempt therefore leaves a
                    // ledger that already burned it — the next run's heal
                    // records the lost attempt but must not count it a
                    // second time. `reap` clears the marker; only a state
                    // without one (an older file) is still counted there or
                    // by the heal.
                    s.attempts = next_attempt;
                    s.dispatched_attempt = Some(next_attempt);
                    // The escalation flag is spent only by an attempt
                    // that RUNS AN AGENT: a gate-only retry (durable
                    // branch) keeps it for the next dispatch (ADR-18).
                    if !gate_only_next {
                        s.cascade_top = false;
                    }
                    next_attempt
                };
                // Retry ceiling for the pacing decision below: the
                // configured attempts plus any director-granted hint budget.
                let attempt_ceiling = status
                    .get(&t.id)
                    .map(|s| s.attempt_ceiling(max_attempts))
                    .unwrap_or(max_attempts);
                let _ = store.save(&status);

                *worker_busy
                    .lock()
                    .unwrap()
                    .entry(worker.name.clone())
                    .or_insert(0) += 1;
                running.lock().unwrap().insert(t.id.clone(), ());
                dispatched += 1;
                let log_path = log_dir.join(format!("{}.log", t.id));
                let tx2 = tx.clone();
                let ctx2 = ctx.clone();
                let id = t.id.clone();
                let wname = worker.name.clone();
                let wclone = worker.clone();
                let model = &worker.model;
                println!(
                    "  → {id} dispatch on {} ({model}) [attempt {attempt}]",
                    worker.name
                );
                std::thread::spawn(move || {
                    // The attempt's wall-clock, measured around the same
                    // span `execute_task` records on its receipt
                    // (`wall_clock_s`), so the router's live duration stat
                    // is the same statistic a replay from receipts would
                    // build. The retry-pacing wait below is deliberately
                    // OUTSIDE the measurement — it is post-attempt backoff,
                    // not work.
                    let t0 = std::time::Instant::now();
                    // A PANIC here must still deliver this attempt's
                    // LoopMsg (see `catch_thread_panic`): an unsent outcome
                    // would leave the task and its parallel slot in
                    // `running` forever — a hang with no exit. The panic
                    // rides the controlled `harness:` vocabulary, so reap
                    // classifies it infra (no worker-trust dent, escalating
                    // cooldown) exactly like every other harness fault.
                    let out = catch_thread_panic(|| {
                        execute::execute_task(&ctx2, &wclone, &id, attempt, &log_path)
                    })
                    .unwrap_or_else(|m| {
                        Outcome::Failed(format!("harness: attempt thread panicked: {m}"))
                    });
                    let wall_s = t0.elapsed().as_secs_f64();
                    // Retry pacing (`retry_delay_s`, default 0): after a
                    // FAILED attempt that will be retried — `attempt <
                    // max_attempts`; reap will count this attempt and send
                    // the task back to Ready — wait the configured backoff
                    // before reporting the outcome, so the next attempt
                    // cannot start until it has elapsed. The wait lives in
                    // THIS attempt's thread, on the retry path ONLY:
                    //   * a first attempt is never delayed (it starts on
                    //     dispatch, and a task that merges first try never
                    //     reaches this branch), and
                    //   * the dispatcher loop never sleeps for it — round 8
                    //     removed the global poll sleep, and a global wait
                    //     would stall every worker slot and re-introduce
                    //     that idle time. With several workers in flight
                    //     the wait belongs to the retrying task, so the
                    //     other slots keep dispatching.
                    if pace_retries
                        && retry_delay_s > 0
                        && attempt < attempt_ceiling
                        && matches!(out, Outcome::Failed(_))
                    {
                        // Observable: one clear line naming the task and
                        // the seconds, in the run log and the task's own
                        // log, so a puzzling pause is explainable.
                        println!(
                            "  \u{23f8} {id} attempt {attempt} failed — pacing retry: waiting {retry_delay_s}s (retry_delay_s)"
                        );
                        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&log_path)
                        {
                            let _ = writeln!(
                                f,
                                "af: pacing retry — waiting {retry_delay_s}s (retry_delay_s) before attempt {}",
                                attempt + 1
                            );
                        }
                        std::thread::sleep(Duration::from_secs(retry_delay_s));
                    }
                    let _ = tx2.send(LoopMsg::Attempt(id, wname, out, wall_s));
                });
            }
            if dispatched > 0 {
                dispatch_rounds += 1;
            }
            if opts.once {
                // --once: dispatch no more after this round; wait for in-flight.
                // No triage either — nothing is re-armed after this drain.
                let mut no_decider: Option<crate::decision::Decider> = None;
                while !running.lock().unwrap().is_empty() {
                    reap(
                        &rx,
                        &running,
                        &worker_busy,
                        &worker_backoff,
                        &mut router,
                        &mut status,
                        &store,
                        max_attempts,
                        enabled_workers,
                        None,
                        &mut TriageCtx {
                            cfg: &cfg,
                            st,
                            decider: &mut no_decider,
                            director: false,
                        },
                        retry_delay_s,
                        &mut blocked_noted,
                    );
                    std::thread::sleep(Duration::from_millis(200));
                }
                println!("{}", board_of(&cfg, &status));
                // `--once` never consults (no loop to act on the answer),
                // but a declared done gate still decides 0 vs 4 when the
                // one round happened to finish the board.
                if let Some(goal) = cfg.goal.as_ref() {
                    if in_scope.iter().all(|t| {
                        matches!(status.get(&t.id).map(|s| &s.state), Some(TaskState::Done))
                    }) {
                        let (passed, code, text) = run_done_gate(goal, &cfg, st);
                        if !passed {
                            eprintln!("goal unmet: done gate `{}` exited {code}", goal.done);
                            println!("\ndone gate output (last lines of `{}`):", goal.done);
                            print!("{}", last_lines(&text, 20));
                            return 4;
                        }
                    }
                }
                return 0;
            }
            // PACE-when-parked: with nothing in flight the reap blocks on
            // nothing, and a ready-but-dirty task set would otherwise spin
            // this loop at full speed re-checking git status. poll_secs is
            // the idle bound. A clean checkout picks the fix up on the very
            // next wake (re-check is live, `parked_pass` is per-pass).
            if parked_pass && running.lock().unwrap().is_empty() {
                std::thread::sleep(Duration::from_secs(poll.max(1)));
            }
        }

        // No trailing sleep: the next iteration's reap blocks on the
        // completion channel while work is in flight (waking the instant
        // an attempt finishes) and bounds its wait by poll_secs otherwise.
    }
}

/// One director consultation from the loop: logs to stdout, persists the
/// run-state when an action re-armed a task, and returns the verdict
/// summary. With no director declared (`--no-director` or no `goal`) this
/// is a no-op returning a `Consulted` that created nothing.
#[allow(clippy::too_many_arguments)]
fn consult_director(
    director: &mut Option<Control>,
    decider: &mut Option<crate::decision::Decider>,
    reason: &str,
    explanation: String,
    focus: &[String],
    cfg: &Config,
    status: &mut HashMap<String, TaskStatus>,
    st: &Settings,
    store: &Store,
) -> Consulted {
    let Some(d) = director.as_mut() else {
        return Consulted::default();
    };
    let log = |m: &str| println!("{m}");
    // CLI directors run in the state dir (spec §3.2), never in the repo:
    // the director advises, it does not touch the campaign's code.
    let res = d.at_focusing(
        reason,
        explanation,
        focus,
        cfg,
        status,
        st,
        store,
        &st.state_dir,
        decider.as_mut(),
        &log,
    );
    if res.state_changed {
        let _ = store.save(status);
    }
    res
}

fn print_director_line(director: &Option<Control>) {
    if let Some(d) = director {
        println!("{}", d.status_line());
    }
}

/// The goal's done gate (spec: director/done-gate-decides-campaign-success):
/// run from the campaign's repository root on the base branch under the
/// accept-gate environment discipline. Returns `(passed, exit code, output)`.
fn run_done_gate(goal: &crate::config::Goal, cfg: &Config, st: &Settings) -> (bool, i32, String) {
    println!("\nAll tasks done. Running done gate: {}", goal.done);
    let out = gate::run_accept(
        &goal.done,
        &st.repo_dir,
        &st.gate_env,
        Duration::from_secs(cfg.defaults.accept_timeout_s),
        false,
    );
    let text = format!("{}{}", out.stdout, out.stderr);
    (out.passed(), out.code.unwrap_or(-1), text)
}

/// Last `n` lines of a gate output, each on its own line.
fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(n);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// The deadlock explanation handed to the director: every blocked task with
/// the failed (or absent) dependencies that block it, each failed one with
/// its first error line (spec: director-request-carries-the-campaign-state
/// — "lists t3 as blocked and t1 as failed with the first line of its last
/// error").
fn deadlock_explanation(
    cfg: &Config,
    status: &HashMap<String, TaskStatus>,
    blocked: &[String],
) -> String {
    let error_of = |id: &str| {
        status
            .get(id)
            .and_then(|s| s.last_error.as_deref())
            .map(|e| e.lines().next().unwrap_or("").trim().to_string())
            .filter(|e| !e.is_empty())
    };
    let mut parts: Vec<String> = Vec::new();
    for id in blocked {
        let Some(t) = cfg.by_id.get(id) else {
            parts.push(format!("{id} blocked: absent from config"));
            continue;
        };
        let blockers: Vec<String> = t
            .deps
            .iter()
            .filter(|d| {
                !cfg.by_id.contains_key(*d)
                    || matches!(status.get(*d).map(|s| &s.state), Some(TaskState::Failed))
            })
            .map(|d| match error_of(d) {
                Some(e) => format!("{d} failed: {e}"),
                None if !cfg.by_id.contains_key(d) => format!("{d} absent"),
                None => format!("{d} failed"),
            })
            .collect();
        parts.push(format!(
            "{} blocked by {}; last error: {}",
            id,
            if blockers.is_empty() {
                "nothing dispatchable".to_string()
            } else {
                blockers.join(", ")
            },
            error_of(id).unwrap_or_else(|| "-".into())
        ));
    }
    format!("deadlock: {}", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A scratch git repo on `main` with one committed file, hermetic like
    /// the worktree tests' fixtures (per-pid temp dir; git identity set
    /// per-invocation so parallel tests never race on the process env).
    fn scratch_repo() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "af-continuation-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&dir)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        std::fs::write(dir.join("f.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        dir
    }

    /// Create the attempt branch `tf/T1` in `repo` and, when `commit_work`,
    /// advance it. `same_tree` makes that commit empty (`--allow-empty`) so
    /// the branch is ahead of base while its diff is empty.
    fn attempt_branch(repo: &Path, commit_work: bool, same_tree: bool) {
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(repo)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["branch", "tf/T1", "main"]);
        if commit_work {
            git(&["checkout", "tf/T1"]);
            if same_tree {
                git(&["commit", "--allow-empty", "-m", "no-op"]);
            } else {
                std::fs::write(repo.join("f.txt"), "changed\n").unwrap();
                git(&["add", "."]);
                git(&["commit", "-m", "work"]);
            }
            git(&["checkout", "main"]);
        }
    }

    // spec: lifecycle/turn-cap-continuation-attempt#capped-attempt-with-healthy-tree-gets-one-continuation
    #[test]
    fn continuation_health_is_true_only_for_committed_nonempty_work() {
        let repo = scratch_repo();
        attempt_branch(&repo, true, false);
        let healthy = continuation_health(&repo, "main", "tf/T1");
        assert!(healthy, ">=1 commit with a non-empty diff is healthy");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: lifecycle/turn-cap-continuation-attempt#capped-attempt-with-broken-tree-fails-as-today
    #[test]
    fn continuation_health_is_false_without_agent_commits() {
        // Branch exists but points at base: 0 commits ahead.
        let repo = scratch_repo();
        attempt_branch(&repo, false, false);
        assert!(
            !continuation_health(&repo, "main", "tf/T1"),
            "zero commits ahead = nothing to continue"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: lifecycle/turn-cap-continuation-attempt#capped-attempt-with-broken-tree-fails-as-today
    #[test]
    fn continuation_health_is_false_for_empty_diff() {
        // Ahead by a no-op commit: the tree is identical, so the work is not
        // verifiably committed content — no continuation.
        let repo = scratch_repo();
        attempt_branch(&repo, true, true);
        assert!(
            !continuation_health(&repo, "main", "tf/T1"),
            "ahead but empty diff must not be healthy"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: lifecycle/turn-cap-continuation-attempt
    #[test]
    fn continuation_health_fails_closed_on_missing_branch_and_non_repo() {
        let repo = scratch_repo();
        assert!(
            !continuation_health(&repo, "main", "tf/DOES-NOT-EXIST"),
            "missing attempt branch must fail closed"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());

        let nonrepo =
            std::env::temp_dir().join(format!("af-continuation-notrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&nonrepo);
        std::fs::create_dir_all(&nonrepo).unwrap();
        assert!(
            !continuation_health(&nonrepo, "main", "tf/T1"),
            "a non-repo must fail closed, never be treated as healthy"
        );
        let _ = std::fs::remove_dir_all(&nonrepo);
    }

    // spec: state/interrupted-attempts-carry-a-heartbeat-bounded-duration#heartbeat-tracks-liveness
    #[test]
    fn a_poll_tick_refreshes_the_heartbeat_of_every_in_flight_attempt() {
        let base = std::env::temp_dir().join(format!(
            "af-heartbeat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let store = Store::new(base.clone());
        let mut running = HashMap::new();
        running.insert("T".to_string(), ());
        running.insert("U".to_string(), ());

        // One poll tick: BOTH in-flight attempts get their liveness stamp
        // persisted through the Store; nothing else is touched.
        refresh_heartbeats(&store, &running);
        let map = store.load_heartbeats();
        let hb_t = *map.get("T").expect("the tick stamps the in-flight task");
        let hb_u = *map.get("U").expect("the tick stamps every in-flight task");
        assert!(hb_t > 0 && hb_u > 0, "the stamp is a real unix ts");

        // A later tick moves the stamps FORWARD (monotonic liveness): the
        // bounded duration may only ever grow with each tick.
        std::thread::sleep(Duration::from_secs(1));
        refresh_heartbeats(&store, &running);
        let map = store.load_heartbeats();
        assert!(
            *map.get("T").unwrap() > hb_t,
            "a later tick refreshes the stamp forward"
        );

        // With nothing in flight the tick is a no-op: no save, no stamp.
        let empty: HashMap<String, ()> = HashMap::new();
        let before = store.load_heartbeats();
        refresh_heartbeats(&store, &empty);
        assert_eq!(store.load_heartbeats(), before);

        // Dispatch clears a task's stamp: a FRESH attempt starts without
        // one, so a previous attempt's stamp can never bound it.
        store.clear_heartbeats(&["T".to_string()]).unwrap();
        assert_eq!(store.load_heartbeats().get("T"), None);
        assert_eq!(
            store.load_heartbeats().get("U"),
            Some(&map.get("U").copied().unwrap()),
            "clearing one task keeps the other's stamp"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // Pinning test: the escalation schedule keeps its documented shape for
    // EVERY level, including the levels where `30u64 << (level-1)` used to
    // silently wrap. The old `checked_shl` guarded the SHIFT AMOUNT, not the
    // value: at level 64 (shift 63) it returned Some(0) — a worker that had
    // failed 64 times in a row got 0 SECONDS of cooldown and was re-picked
    // immediately, the escalation silently gone exactly where it mattered
    // most.
    #[test]
    fn backoff_escalation_never_collapses_to_zero_at_high_levels() {
        // The documented schedule.
        assert_eq!(backoff_secs(0, 3), 0, "level 0 is the reset state");
        assert_eq!(backoff_secs(1, 3), 30);
        assert_eq!(backoff_secs(2, 3), 60);
        assert_eq!(backoff_secs(3, 3), 120);
        assert_eq!(backoff_secs(4, 3), 240);
        assert_eq!(backoff_secs(5, 3), 300, "ceiling at 300s");
        // Every higher level holds the ceiling — including the old wrap
        // points (63: `30 << 62` high bits gone; 64: `30 << 63` = 0) and the
        // shift-amount overflow range (>= 65).
        for level in [6, 32, 63, 64, 65, 100, 1000, u32::MAX] {
            assert_eq!(
                backoff_secs(level, 3),
                300,
                "level {level} must hold the 300s ceiling"
            );
        }
        // The solo-worker cap is likewise stable at every level.
        for level in [1, 2, 5, 63, 64, 100, u32::MAX] {
            assert_eq!(
                backoff_secs(level, 1),
                30,
                "solo worker level {level} must stay at the 30s cap"
            );
        }
    }

    // Pinning test: a panic in a background attempt/re-validation thread
    // must surface as a delivered outcome, never be swallowed. A dead thread
    // that sends no LoopMsg leaves its task and its parallel slot in
    // `running` forever — and every terminal condition of the loop waits for
    // `running` to drain, so the run would hang with no exit and no verdict.
    #[test]
    fn a_panicking_background_thread_still_delivers_its_outcome() {
        // Normal results pass through untouched.
        assert!(matches!(
            catch_thread_panic(|| Outcome::Merged),
            Ok(Outcome::Merged)
        ));
        // A panic comes back as an Err carrying the payload…
        let attempt_outcome = catch_thread_panic(|| -> Outcome {
            panic!("boom");
        })
        .unwrap_or_else(|m| Outcome::Failed(format!("harness: attempt thread panicked: {m}")));
        match &attempt_outcome {
            Outcome::Failed(e) => {
                assert!(e.contains("boom"), "carries the panic payload: {e}");
                // …and the controlled `harness:` vocabulary makes every
                // downstream classifier read it as the infra fault it is:
                // no worker-trust dent, escalating cooldown in reap.
                assert_eq!(crate::execute::classify_failure(e), "infra");
            }
            other => panic!("a panic must surface as Failed, got {other:?}"),
        }
        // The re-validation thread maps a panic to a reuse DECLINE: the
        // task falls through to a fresh agent dispatch instead of hanging.
        let reuse_outcome = catch_thread_panic(|| -> ReuseOutcome {
            panic!("gate exploded");
        })
        .unwrap_or_else(|m| ReuseOutcome::Error(format!("re-validation thread panicked: {m}")));
        assert!(
            matches!(reuse_outcome, ReuseOutcome::Error(_)),
            "a panicked re-validation declines (dispatch an agent) instead of hanging"
        );
        // Non-string payloads (e.g. `panic_any(7)`) still produce a reason.
        let opaque = catch_thread_panic(|| -> Outcome {
            std::panic::panic_any(7u8);
        })
        .unwrap_or_else(|m| Outcome::Failed(format!("harness: attempt thread panicked: {m}")));
        assert!(
            matches!(&opaque, Outcome::Failed(e) if e.contains("unknown panic payload")),
            "an opaque payload still yields a diagnosable reason, got {opaque:?}"
        );
    }

    // MEASUREMENT (task A.4 — numbers feed docs/audit/dogfood-r1-loop-
    // findings.md and dg-improve-perf; NOT a regression pin). Times the two
    // loop hot spots at synthetic scale, one tick-equivalent each:
    //   1. the whole-map `store.save(status)` the reap runs per completed
    //      attempt (temp + fsync + rename of O(#tasks) pretty JSON), and
    //   2. the full `store.load_receipts()` reparse every poll pass runs
    //      (read_dir + read + serde-parse of every receipt file on disk).
    // The only asserts are fixture sanity; the timings are printed.
    #[test]
    fn measure_loop_scale_times_whole_map_save_and_receipt_reparse() {
        const TASKS: usize = 1_000;
        const RECEIPTS: usize = 1_000;
        const IN_FLIGHT: usize = 100;
        let base = std::env::temp_dir().join(format!(
            "af-loop-measure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let store = Store::new(base.clone());

        // --- fixture 1: a 1,000-task run-state map with realistic fields ---
        let mut status: HashMap<String, TaskStatus> = HashMap::new();
        for i in 0..TASKS {
            let mut s = TaskStatus {
                attempts: (i % 4) as u32,
                attempt_started_ts: Some(1_700_000_000 + i as u64),
                attempt_worker: Some(format!("w{}", i % 5)),
                base_branch: Some("main".to_string()),
                ..Default::default()
            };
            match i % 3 {
                0 => {
                    s.state = TaskState::Running;
                    s.phase = Some(crate::state::AttemptPhase::Spawned);
                    s.dispatched_attempt = Some(s.attempts);
                }
                1 => {
                    s.state = TaskState::Done;
                }
                _ => {
                    s.state = TaskState::Ready;
                    s.last_error =
                        Some("acceptance gate failed (exit 1): test output tail".to_string());
                }
            }
            status.insert(format!("T{i}"), s);
        }
        let state_bytes = serde_json::to_vec_pretty(&status).unwrap().len();

        // --- tick-equivalent #1: the whole-map save (warmed once) ---
        store.save(&status).unwrap();
        let mut save: Vec<u128> = Vec::new();
        for _ in 0..5 {
            let t0 = std::time::Instant::now();
            store.save(&status).unwrap();
            save.push(t0.elapsed().as_nanos());
        }

        // --- the per-tick heartbeat stamp (second write of the tick) ---
        let in_flight: Vec<String> = (0..IN_FLIGHT).map(|i| format!("T{i}")).collect();
        store
            .stamp_heartbeats(&in_flight, crate::state::now_ts() as i64)
            .unwrap();
        let t0 = std::time::Instant::now();
        store
            .stamp_heartbeats(&in_flight, crate::state::now_ts() as i64)
            .unwrap();
        let heartbeat_ns = t0.elapsed().as_nanos();

        // --- fixture 2: 1,000 receipts on disk (same JSON the Store writes) ---
        std::fs::create_dir_all(store.receipt_dir()).unwrap();
        let now = crate::state::now_ts();
        for i in 0..RECEIPTS {
            let r = Receipt {
                task: format!("T{}", i % TASKS),
                attempt: (i % 3 + 1) as u32,
                worker: format!("w{}", i % 5),
                model: "test-model".to_string(),
                wall_clock_s: 42.5 + i as f64,
                tokens: Some(12_345),
                turns: Some(7),
                prompt_tokens: Some(9_000),
                completion_tokens: Some(3_345),
                ts: now.saturating_sub((RECEIPTS - i) as u64),
                outcome: if i % 2 == 0 { "merged" } else { "failed" }.to_string(),
                error: (i % 2 == 1).then(|| "acceptance gate failed (exit 1): boom".to_string()),
                cost_micros: Some(1_500),
                contracts: None,
                failure_class: None,
                receipt_version: 1,
                af_version: Some("measure".to_string()),
                base_commit: None,
                commit: None,
                gate: None,
            };
            let name = format!("{}-{}-{}-{:09}x.json", r.task, r.attempt, r.ts, i);
            std::fs::write(
                store.receipt_dir().join(name),
                serde_json::to_vec_pretty(&r).unwrap(),
            )
            .unwrap();
        }

        // --- tick-equivalent #2: the per-poll receipts reparse ---
        let mut load: Vec<u128> = Vec::new();
        for _ in 0..5 {
            let t0 = std::time::Instant::now();
            let receipts = store.load_receipts();
            load.push(t0.elapsed().as_nanos());
            assert_eq!(
                receipts.len(),
                RECEIPTS,
                "fixture sanity: every receipt parses"
            );
        }

        let ms = |ns: &[u128]| {
            format!(
                "min {:.2} ms / avg {:.2} ms",
                *ns.iter().min().unwrap_or(&0) as f64 / 1e6,
                ns.iter().sum::<u128>() as f64 / ns.len() as f64 / 1e6
            )
        };
        eprintln!(
            "MEASURE loop scale: {TASKS} tasks / {RECEIPTS} receipts / {IN_FLIGHT} in flight"
        );
        eprintln!(
            "MEASURE whole-map store.save: {} (run-state.json = {} KiB)",
            ms(&save),
            state_bytes / 1024
        );
        eprintln!(
            "MEASURE per-tick heartbeat stamp: {:.2} ms",
            heartbeat_ns as f64 / 1e6
        );
        eprintln!(
            "MEASURE load_receipts reparse: {} ({:.1} µs/receipt)",
            ms(&load),
            *load.iter().min().unwrap_or(&0) as f64 / 1e3 / RECEIPTS as f64
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
