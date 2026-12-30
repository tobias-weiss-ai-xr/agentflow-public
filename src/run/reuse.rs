//! Pre-dispatch archived-branch reuse: validate an archived rejected
//! branch against the CURRENT scope + gate and merge it when it passes,
//! so `af run` never re-buys work that is already durable on disk.
//!
//! GitHub #7 (gate-scheduling): the gate half runs OFF the dispatch loop,
//! on the re-validation thread the loop spawns — `accept_timeout_s` can be
//! 3000 s, and running that inline stalled every unrelated ready task for
//! the gate's whole wall-clock. The loop-side half ([`reuse_candidate`]) is
//! deliberately CHEAP (git only); the expensive half
//! ([`revalidate_archived_branch`]) is pure re-validation work a thread can
//! do while the loop keeps dispatching; the verdict
//! ([`apply_reuse_verdict`]) is applied by the LOOP thread, so run-state
//! writes stay single-threaded exactly as before.

use super::UNKNOWN_WORKER;
use crate::config::{Config, Settings, TaskState};
use crate::execute;
use crate::gate;
use crate::state::{AttemptPhase, GateProof, Receipt, Store, TaskStatus, OUTCOME_RECOVERED};
use crate::worktree;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

/// Operator escape hatch for pre-dispatch reuse: `AF_NO_REUSE=1` (also
/// accepts `true`/`yes`) makes `af run` buy fresh agent work even when a
/// scope-compatible archived branch exists, for an operator who wants a
/// clean re-run. Anything else (including unset) leaves reuse ON — that is
/// the point of the optimisation.
pub(crate) fn reuse_disabled() -> bool {
    matches!(
        crate::config::af_var("AF_NO_REUSE").as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Why a pre-dispatch reuse candidate did not let the run skip the agent.
/// Every outcome except `Reused` falls through to the normal dispatch; the
/// variants exist so the loop can log the decision without re-deriving it.
pub(crate) enum ReuseOutcome {
    /// The archived branch re-passed scope + gate and is now merged.
    Reused,
    /// The newest archived branch changes files the CURRENT scope forbids.
    /// Carries the offending paths so the decline line names them (the
    /// requirement's scope-decline scenario).
    OutOfScope(Vec<String>),
    /// The newest archived branch failed the acceptance gate. Carries the
    /// gate's evidence — its exit status and the same bounded output tail a
    /// failed attempt stores in `last_error` (design D1: one tail, three
    /// consumers) — so the decline can name WHY the kept work was rejected
    /// instead of dropping the gate's output on the floor (GitHub #6).
    GateFailed {
        exit_code: Option<i32>,
        tail: String,
    },
    /// A git/worktree error prevented re-validation.
    Error(String),
}

/// Record the `recovered` receipt for an archived rejected branch that
/// `af recover` or pre-dispatch reuse just merged (`r14-recovery-ledger`).
///
/// The marker carries the ARCHIVED ATTEMPT's number parsed from the branch
/// name so `af cost` can pair it with the failed receipt it reclaims, names
/// the failed receipt's worker and model when that receipt is still on disk
/// (`unknown` otherwise, never inventing history), and measures 0.0s — no
/// agent ran, so recovery spends no new time. `commit` is the merge commit
/// the recovery performed and `gate` the proof of the gate it re-ran
/// (`None` when the task is manual/gateless) — spec: state/receipt-
/// provenance. The outcome is a NON-VERDICT: `counts_as_verdict` is false
/// for it, so it never enters `WINS/TOTAL` or `MEAN_S`. Nothing here
/// rewrites or deletes the failed receipt; the marker is a new, separate
/// record and history stays append-only.
pub(crate) fn append_recovered_receipt(
    store: &Store,
    st: &Settings,
    task_id: &str,
    branch: &str,
    commit: Option<String>,
    gate: Option<GateProof>,
) {
    // `attempt == 0` for a legacy archive whose name carries no attempt; such
    // a marker can pair with nothing, but it is still honest about the merge.
    let attempt = worktree::parse_archived_branch(branch, &st.branch_prefix)
        .map(|a| a.attempt)
        .unwrap_or(0);
    let failed = store
        .load_receipts()
        .into_iter()
        .find(|r| r.task == task_id && r.attempt == attempt && r.outcome == "failed");
    let (worker, model) = match failed {
        Some(r) => (r.worker, r.model),
        None => (UNKNOWN_WORKER.to_string(), UNKNOWN_WORKER.to_string()),
    };
    let _ = store.append_receipt(&Receipt {
        task: task_id.to_string(),
        attempt,
        worker,
        model,
        wall_clock_s: 0.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts: crate::state::now_ts(),
        outcome: OUTCOME_RECOVERED.to_string(),
        error: None,
        cost_micros: None,
        contracts: None,
        failure_class: None,
        // Provenance (spec: state/receipt-provenance): a recovery names the
        // merge it performed and the gate proof that re-validated the work.
        receipt_version: 1,
        af_version: Some(crate::version::current()),
        base_commit: None,
        commit,
        gate,
    });
}

/// Re-validate ONE archived rejected branch against the task's CURRENT scope
/// and gate and merge it when it passes — the pre-dispatch twin of
/// [`recover`]. The gate remains the SOLE arbiter, so this can only ever save
/// money, never accept work a fresh attempt would have had to redo.
///
/// Runs on the re-validation THREAD the dispatch loop spawns (GitHub #7), so
/// it touches NOTHING the loop owns in memory: the merge-target branch comes
/// from `base_branch_hint` (the value the loop's run-state map holds for the
/// task), and the run-state change a success requires is RETURNED as data for
/// [`apply_reuse_verdict`] to apply on the loop thread — a thread must never
/// write the run-state map a concurrent whole-map save could clobber. On
/// success the task's `Done`/`GatePassed` marking therefore happens in the
/// loop's reap, the archived branch is consumed here, and a non-verdict
/// `recovered` receipt is appended so `af cost` can pair it with the failed
/// attempt it reclaims. On every failure the temporary worktree is removed
/// but the archived branch is LEFT ALONE for `af clean` or a later
/// `af recover`, and no receipt is written (nothing was merged).
pub(crate) fn revalidate_archived_branch(
    cfg: &Config,
    st: &Settings,
    merge_locks: &worktree::MergeLocks,
    task: &crate::config::Task,
    branch: &str,
    base_branch_hint: Option<String>,
    gate_verdicts: &super::gate_verdicts::GateVerdictsRef,
) -> ReuseOutcome {
    let repo = cfg.repo_dir_for(task, &st.repo_dir);
    // The archived branch was cut from the base recorded for the attempt
    // (the repository's pinned branch, or the branch observed at cut time),
    // so that is the base it is diffed against and merged into (spec:
    // worktree/merge-target-is-pinned-per-attempt). With no record — a
    // branch archived by a legacy run — the repository's pin wins, else the
    // checkout's current branch, exactly as before.
    let base_branch = match base_branch_hint {
        Some(b) => b,
        None => match cfg.repo_branch(&task.repo) {
            Some(p) => p,
            None => match worktree::current_branch(&repo) {
                Ok(b) => b,
                Err(e) => return ReuseOutcome::Error(e),
            },
        },
    };
    let wt = match worktree::attach_existing(&repo, &st.worktree_root, &task.id, branch) {
        Ok(w) => w,
        Err(e) => return ReuseOutcome::Error(e),
    };
    // (a) SCOPE: every path the archived branch changes relative to the merge
    // base must be covered by the task's CURRENT scope (the operator widened
    // it). Reuses the SAME helpers the attempt path enforces with.
    let changed = match execute::changed_paths(&wt.path, &base_branch) {
        Ok(c) => c,
        Err(e) => {
            worktree::remove_worktree_only(&repo, &wt);
            return ReuseOutcome::Error(e);
        }
    };
    let violations = execute::scope_violations(&changed, &task.scope);
    if !violations.is_empty() {
        worktree::remove_worktree_only(&repo, &wt);
        return ReuseOutcome::OutOfScope(violations);
    }
    // (b) GATE: unless the task is manual, re-run the acceptance gate exactly
    // as the attempt path does (including the task's `gate_replay`). Nothing
    // is merged that the CURRENT gate does not pass.
    let mut gate_proof: Option<GateProof> = None;
    if !task.manual {
        if let Some(accept) = &task.accept {
            // The gate RUNS here, always: this path is the judgment being
            // sought, and answering it from a remembered verdict would freeze
            // a flaky gate's first answer for the whole run (a gate that fails
            // once and passes on a retry is a real, observed pattern — see
            // `gate_flake_retry_does_not_rerun_the_agent`). What it DOES
            // record is the answer, so an attempt that later attaches to the
            // same commit is not gated a second time for the same question.
            let sha = worktree::head_sha(&wt.path).ok();
            let gate_out = gate::run_accept(
                accept,
                &wt.path,
                &st.gate_env,
                Duration::from_secs(cfg.defaults.accept_timeout_s),
                task.gate_replay,
            );
            if let Some(sha) = &sha {
                gate_verdicts.record(
                    &task.id,
                    sha,
                    super::gate_verdicts::Verdict {
                        exit: gate_out.code,
                        tail: super::gate_verdicts::bounded_tail(&gate_out),
                    },
                );
            }
            // Provenance: the proof of THIS gate run rides the recovered
            // receipt whether the gate passes or fails.
            gate_proof = Some(gate::gate_proof(&gate_out));
            if !gate_out.passed() {
                // GitHub #6: the gate's evidence is IN HAND here — keep the
                // exit status and the same bounded tail the attempt path
                // stores in `last_error`, instead of dropping the output.
                let exit_code = gate_out.code;
                let tail = gate_decline_tail(&gate_out, exit_code);
                worktree::remove_worktree_only(&repo, &wt);
                return ReuseOutcome::GateFailed { exit_code, tail };
            }
        }
    }
    // Success: merge with the standard message, consume the archived branch
    // (its content now lives in the base), and append the non-verdict
    // `recovered` receipt. The `Done`/`GatePassed` marking is DATA for the
    // loop thread's `apply_reuse_verdict` — this function runs on the
    // re-validation thread and must not write the run-state map.
    let msg = format!("af: {} \u{2014} {}", task.id, task.title);
    let commit = match worktree::merge_onto(&repo, branch, &base_branch, merge_locks, &msg) {
        Ok(commit) => commit,
        Err(e) => {
            worktree::remove_worktree_only(&repo, &wt);
            return ReuseOutcome::Error(e);
        }
    };
    let store = Store::new(st.state_dir.clone());
    append_recovered_receipt(&store, st, &task.id, branch, Some(commit), gate_proof);
    worktree::remove(&repo, &wt);
    ReuseOutcome::Reused
}

/// The bounded gate-output tail a decline carries: the SAME helper the
/// attempt path applies to a failed gate's `last_error` (design D1: one
/// bounded tail, three consumers), over the gate's combined output (stdout
/// and stderr) trimmed the way the attempt path trims it. A gate that wrote
/// nothing gets the attempt path's no-output marker as the body.
fn gate_decline_tail(out: &crate::subprocess::CmdOut, exit_code: Option<i32>) -> String {
    let tail = execute::tail_of_gate_output(out.combined().trim());
    if tail.is_empty() {
        format!("(gate produced no output; exit {})", exit_code_s(exit_code))
    } else {
        tail
    }
}

/// The gate's exit status for log/error text: `-` when the gate died without
/// one (timeout, kill), exactly like the attempt path's rendering.
fn exit_code_s(code: Option<i32>) -> String {
    code.map(|c| c.to_string()).unwrap_or_else(|| "-".into())
}

/// Record the decline verdict on the READY task and persist it BEFORE the
/// agent is dispatched (design D2): `last_error` reads
/// `reuse rejected <branch>: gate exit <code>: <tail>`. The prefix is chosen
/// so it (a) is distinguishable from an attempt's own
/// `acceptance gate failed` line and (b) does NOT contain that phrase — the
/// gate-failure fallback's trigger — so a declined reuse never burns the
/// fresh-attempt fallback. The text flows into the dispatched prompt's
/// previous-error section (execute.rs reads the persisted status). No
/// receipt, no attempt: nothing was judged against the attempt budget.
fn record_reuse_decline(
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    task_id: &str,
    branch: &str,
    code: &str,
    tail: &str,
) {
    status.entry(task_id.to_string()).or_default().last_error = Some(format!(
        "{}{branch}: gate exit {code}: {tail}",
        execute::REUSE_DECLINE_PREFIX
    ));
    let _ = Store::new(st.state_dir.clone()).save(status);
}

/// Does an archived rejected branch carry af's "work preserved before
/// cleanup" commit — i.e. an attempt that died at the turn cap / timeout /
/// provider error with UNCOMMITTED files, which [`execute::preserve_work`]
/// committed before archiving (`af: <id> attempt <n> — work preserved before
/// cleanup`)?
///
/// Such an archive is KNOWN to be INCOMPLETE by construction: the agent never
/// finished, its last edits were only made durable by the cleanup, and the
/// work was never meant to satisfy the acceptance gate yet. A full
/// pre-dispatch gate on it is pure waste (it fails on the wip and the task
/// dispatches a fresh agent anyway), so reuse skips the gate and goes
/// STRAIGHT to the seeded continuation. Conversely, an archive whose commits
/// are the agent's OWN (committed before the death — e.g. a turn-cap death
/// after a clean `git commit`) may be gate-worthy, so T-AF-REUSE keeps
/// re-validating it.
fn archive_known_incomplete(repo: &Path, branch: &str) -> bool {
    let args: Vec<String> = [
        "log".to_string(),
        "--format=%s".to_string(),
        branch.to_string(),
    ]
    .into_iter()
    .collect();
    let env = vec![("LC_ALL".to_string(), "C".to_string())];
    let out = crate::subprocess::run(
        "git",
        &args,
        Some(repo),
        &env,
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(60),
    );
    if !out.passed() {
        return false;
    }
    out.stdout
        .lines()
        .any(|l| l.contains("work preserved before cleanup"))
}

/// Pre-dispatch reuse CANDIDATE for one ready task: the archive branch the
/// run should re-validate, or `None` when the task must take the normal
/// dispatch path. This is the CHEAP, loop-side half of the pre-dispatch
/// reuse decision (GitHub #7: the expensive half — the gate — runs on the
/// re-validation thread, never on the dispatch loop); it performs git reads
/// only, no gate, so a pass over the ready list never stalls.
///
/// A SPECIFIC archive is judged at most once per run (an out-of-scope or
/// gate-failing candidate is never re-judged in a loop, and its WHY line is
/// logged once), but the TASK stays reconsiderable whenever a NEWER archive
/// appears in the same run — in particular an archive produced by a failed
/// attempt in this very run (a native failure archives its work before
/// cleanup, and the retry re-dispatch must re-validate it instead of
/// re-buying the work from a fresh agent). The one exception is a task whose
/// LAST attempt died at the acceptance gate: that work was already judged
/// by the gate this run, so revalidating its archive would loop the same
/// rejected work through the gate and starve the fresh-attempt fallback
/// (scheduling spec) — the task's same-run consideration is burned and a
/// fresh agent spawns instead (see the gate check below).
pub(crate) fn reuse_candidate(
    cfg: &Config,
    st: &Settings,
    task: &crate::config::Task,
    status: &HashMap<String, TaskStatus>,
    considered: &mut HashSet<String>,
) -> Option<String> {
    if matches!(
        status.get(&task.id).map(|s| &s.state),
        Some(TaskState::Done)
    ) {
        // Defensive: a done task is never re-dispatched or reused.
        return None;
    }
    // GATE-FAILURE FALLBACK (scheduling spec — regression canary): align the
    // reason the LAST attempt failed with the reuse decision. A task whose
    // last_error names the acceptance gate died at the GATE; its work was
    // already judged (and rejected) by the gate this run, so revalidating
    // the same-run archive it left behind would re-judge the same rejected
    // work in a loop and starve the fresh-attempt fallback that follows a
    // SECOND gate failure. Burn the task's same-run consideration (the OLD,
    // task-id-keyed behaviour) and decline reuse so the next attempt is a
    // FRESH agent run. Native failures ('turn cap', 'agent exited', timeout,
    // provider error) carry NO such message — their work was never
    // gate-verified, so archive-branch-name reuse is exactly what saves
    // money. No last_error (first dispatch) keeps today's semantics: a
    // pre-seeded archive may be reused without a failing attempt.
    if status
        .get(&task.id)
        .and_then(|s| s.last_error.as_deref())
        .is_some_and(|e| {
            e.contains("acceptance gate failed")
                // …UNLESS the gate could not evaluate the work at all (a
                // host fault, or the accept timeout killing it): no verdict
                // exists, so its same-run archive stays salvageable and the
                // task is NOT burned (spec:
                // lifecycle/pre-dispatch-reuse-of-an-archived-branch).
                && !crate::execute::gate_infra_failure_or_none(e)
        })
    {
        considered.insert(task.id.clone());
        return None;
    }
    // INCOMPLETE ARCHIVE SHORTCUT (GitHub #12, spec:
    // lifecycle/interrupted-work-is-kept-and-resumed): an archive whose last
    // attempt died with UNCOMMITTED files — a turn cap / timeout / provider
    // error, whose dirty edits [`execute::preserve_work`] committed under its
    // "work preserved before cleanup" marker before archiving — is KNOWN to be
    // incomplete. Re-running the full acceptance gate on it pre-dispatch is
    // pure waste: the wip was never meant to satisfy the gate yet, so the
    // gate fails on it and the task then dispatches a fresh agent anyway. Go
    // STRAIGHT to the seeded continuation instead: the next attempt's
    // worktree is cut at the archive (execute.rs materializes the seed) and
    // the acceptance gate judges the attempt's result at its end, like any
    // other commit. Nothing is burned here — a later, complete archive
    // (agent's own commits, no preserved-dirty marker) is still considered.
    // The gate-failure fallback above still wins for gate-rejected work; an
    // archive from an agent that COMMITTED its work before dying (no marker)
    // stays gate-reusable (T-AF-REUSE).
    let repo = cfg.repo_dir_for(task, &st.repo_dir);
    let branches = worktree::archived_branches(&repo, &st.branch_prefix);
    let Some(branch) = worktree::newest_archived_branch(&branches, &st.branch_prefix, &task.id)
    else {
        // No archive exists (YET). This is NOT a judgment against the task:
        // a failed attempt later in this same run may archive its work, and
        // that archive must be reconsidered. Nothing is recorded, so the
        // task stays reconsiderable.
        println!(
            "  \u{21ba} {} no archived branch to reuse (searched {}/{}-rejected-<ts>); dispatching agent",
            task.id, st.branch_prefix, task.id
        );
        return None;
    };
    if archive_known_incomplete(&repo, &branch) {
        println!(
            "  \u{21ba} {} skipped pre-dispatch reuse: the archive is known incomplete (work preserved from uncommitted files) — go straight to the seeded continuation",
            task.id
        );
        return None;
    }
    // The consideration is keyed on the ARCHIVE BRANCH NAME, not the task:
    // re-judging the SAME archive in a loop is forbidden, but arriving at a
    // NEWER archive (fresh branch name) re-opens the decision for the task.
    if !considered.insert(branch.clone()) {
        // Already judged this exact archive this run: never re-judge it.
        return None;
    }
    Some(branch)
}

/// A finished pre-dispatch re-validation, as the re-validation thread
/// reports it to the loop's reap (GitHub #7): WHO was re-validated, WHICH
/// archive was judged, and WHAT the scope check + gate answered. The loop
/// thread applies it ([`apply_reuse_verdict`]); the thread itself never
/// writes run-state.
pub(crate) struct ReuseDone {
    pub task_id: String,
    pub branch: String,
    pub outcome: ReuseOutcome,
}

/// Apply a completed pre-dispatch re-validation on the LOOP thread: print
/// the verdict line (the requirement: the 'reuse' verdict line is still
/// printed when the gate completes) and make the run-state change the
/// verdict demands. `Reused` marks the task `Done`/`GatePassed` and persists
/// the whole map exactly as the old synchronous path did; a gate decline
/// records its evidence in the READY task's `last_error` BEFORE the task can
/// be re-dispatched (design D2: the task leaves `running` only through this
/// function, so the dispatched prompt always reads the verdict); scope and
/// error declines only log — the dispatch pass re-consideration is already
/// burned for this archive, so the task falls through to a fresh agent.
///
/// Journal reconciliation (the reap pattern) runs before any whole-map save:
/// attempt threads persist phase boundaries via load-modify-save, and the
/// loop's in-memory map must not clobber a concurrent attempt's journal
/// when it saves.
pub(crate) fn apply_reuse_verdict(
    done: ReuseDone,
    status: &mut HashMap<String, TaskStatus>,
    st: &Settings,
    store: &Store,
) {
    let ReuseDone {
        task_id,
        branch,
        outcome,
    } = done;
    // Same reconciliation `reap` performs before its whole-map saves: copy
    // every entry's freshest persisted journal fields over, so this save
    // cannot roll back a concurrently-journaled attempt.
    for (k, persisted) in &store.load() {
        if let Some(s) = status.get_mut(k) {
            s.phase = persisted.phase.clone();
            s.base_branch = persisted.base_branch.clone();
        }
    }
    match outcome {
        ReuseOutcome::Reused => {
            println!(
                "\u{21ba} {} reused archived branch {} (scope allows it; gate re-run, agent not re-run)",
                task_id, branch
            );
            let s = status.entry(task_id.clone()).or_default();
            s.state = TaskState::Done;
            s.last_error = None;
            s.phase = Some(AttemptPhase::GatePassed);
            let _ = store.save(status);
        }
        ReuseOutcome::OutOfScope(violations) => {
            // A scope decline keeps naming the offending paths so the
            // operator can widen the scope and let a later pass reuse the
            // branch (the requirement's third scenario).
            println!(
                "  \u{21ba} {} archived branch {} rejected: out of scope: {}; dispatching agent",
                task_id,
                branch,
                violations.join(", ")
            );
        }
        ReuseOutcome::GateFailed { exit_code, tail } => {
            let code = exit_code_s(exit_code);
            // GitHub #6: the decline names the gate's evidence — exit status
            // and bounded tail — at most once per candidate archive (the
            // `considered` set guarantees that).
            println!(
                "  \u{21ba} {} archived branch {} rejected: gate failed (exit {}): {}",
                task_id, branch, code, tail
            );
            record_reuse_decline(st, status, &task_id, &branch, &code, &tail);
        }
        ReuseOutcome::Error(e) => {
            println!(
                "  \u{21ba} {} archived branch {} not reused: {}; dispatching agent",
                task_id, branch, e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subprocess::{CmdKind, CmdOut};

    fn gate_out(code: Option<i32>, stdout: &str, stderr: &str) -> CmdOut {
        CmdOut {
            kind: if code == Some(0) {
                CmdKind::Success
            } else {
                CmdKind::NonZero
            },
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn gate_decline_tail_is_the_attempt_paths_bounded_tail() {
        // The SAME helper the attempt path applies to a failed gate, over the
        // gate's combined output (stderr after stdout) trimmed like it trims.
        let o = gate_out(Some(3), "building ok\n", "FAIL test_parse\n");
        assert_eq!(
            gate_decline_tail(&o, Some(3)),
            "building ok\nFAIL test_parse"
        );
    }

    #[test]
    fn gate_decline_tail_marks_a_silent_gate_like_the_attempt_path() {
        let silent = gate_out(Some(1), "", "");
        assert_eq!(
            gate_decline_tail(&silent, Some(1)),
            "(gate produced no output; exit 1)"
        );
        let killed = gate_out(None, "", "");
        assert_eq!(
            gate_decline_tail(&killed, None),
            "(gate produced no output; exit -)"
        );
    }

    #[test]
    fn exit_code_s_renders_a_dash_without_a_status() {
        assert_eq!(exit_code_s(Some(1)), "1");
        assert_eq!(exit_code_s(Some(137)), "137");
        assert_eq!(exit_code_s(None), "-");
    }

    #[test]
    fn record_reuse_decline_persists_the_verdict_without_the_fallback_phrase() {
        // The recorded `last_error` starts with the decline prefix and never
        // contains `acceptance gate failed` — that phrase is the gate-failure
        // fallback's trigger, and a decline must not burn the fresh-attempt
        // fallback. The verdict is persisted immediately (the next dispatch's
        // prompt reads it from disk).
        let dir = std::env::temp_dir().join(format!("af-reuse-decline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = crate::config::Settings {
            state_dir: dir.clone(),
            ..Default::default()
        };
        let mut status: HashMap<String, TaskStatus> = HashMap::new();
        status.insert("A".to_string(), TaskStatus::default());

        record_reuse_decline(&st, &mut status, "A", "tf/A-rejected-1-7", "1", "FAIL t");

        let recorded = status["A"].last_error.clone().unwrap();
        assert_eq!(
            recorded,
            "reuse rejected tf/A-rejected-1-7: gate exit 1: FAIL t"
        );
        assert!(
            !recorded.contains("acceptance gate failed"),
            "a decline never triggers the fresh-attempt fallback: {recorded}"
        );
        let loaded = Store::new(dir).load();
        assert_eq!(
            loaded["A"].last_error.as_deref(),
            Some("reuse rejected tf/A-rejected-1-7: gate exit 1: FAIL t"),
            "the verdict is persisted before the agent is dispatched"
        );
    }

    /// A reuse verdict is applied by the LOOP thread (GitHub #7: the gate ran
    /// on the re-validation thread, but run-state writes stay on the loop):
    /// `Reused` marks the task `Done`/`GatePassed` and persists it, exactly
    /// as the old synchronous path did inline.
    #[test]
    fn apply_reuse_verdict_marks_a_reused_task_done_and_persists() {
        let dir = std::env::temp_dir().join(format!("af-reuse-applied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = crate::config::Settings {
            state_dir: dir.clone(),
            ..Default::default()
        };
        let mut status: HashMap<String, TaskStatus> = HashMap::new();
        status.insert("A".to_string(), TaskStatus::default());
        let store = Store::new(dir.clone());

        apply_reuse_verdict(
            ReuseDone {
                task_id: "A".into(),
                branch: "tf/A-rejected-1-7".into(),
                outcome: ReuseOutcome::Reused,
            },
            &mut status,
            &st,
            &store,
        );

        assert_eq!(status["A"].state, TaskState::Done, "reused work is done");
        assert!(status["A"].last_error.is_none());
        assert_eq!(
            status["A"].phase,
            Some(AttemptPhase::GatePassed),
            "the recovery re-ran the gate, so the phase says so"
        );
        let loaded = store.load();
        assert_eq!(
            loaded["A"].state,
            TaskState::Done,
            "the verdict is persisted when the gate completes"
        );
    }

    /// The decline arm of the verdict application: a gate-failed
    /// re-validation records its evidence in the READY task's `last_error`
    /// (design D2) and leaves the task re-dispatchable — no state change,
    /// no attempt spent.
    #[test]
    fn apply_reuse_verdict_records_a_gate_decline_in_the_ready_task() {
        let dir = std::env::temp_dir().join(format!("af-reuse-declined-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = crate::config::Settings {
            state_dir: dir.clone(),
            ..Default::default()
        };
        let mut status: HashMap<String, TaskStatus> = HashMap::new();
        status.insert("A".to_string(), TaskStatus::default());
        let store = Store::new(dir.clone());

        apply_reuse_verdict(
            ReuseDone {
                task_id: "A".into(),
                branch: "tf/A-rejected-1-7".into(),
                outcome: ReuseOutcome::GateFailed {
                    exit_code: Some(1),
                    tail: "FAIL t".into(),
                },
            },
            &mut status,
            &st,
            &store,
        );

        assert_eq!(
            status["A"].state,
            TaskState::Ready,
            "a decline is not a judgment: the task stays dispatchable"
        );
        assert_eq!(
            status["A"].last_error.as_deref(),
            Some("reuse rejected tf/A-rejected-1-7: gate exit 1: FAIL t")
        );
        assert_eq!(status["A"].attempts, 0, "a decline spends no attempt");
        let loaded = store.load();
        assert_eq!(
            loaded["A"].last_error.as_deref(),
            Some("reuse rejected tf/A-rejected-1-7: gate exit 1: FAIL t"),
            "the decline is on disk before the task can be re-dispatched"
        );
    }

    /// The candidate half is CHEAP and pure bookkeeping: the same archive is
    /// judged at most once per run, while a task whose last attempt died at
    /// the gate burns its consideration (the gate-failure fallback) so its
    /// same-run archive is never re-judged — and a task with no last_error
    /// keeps today's semantics (a pre-seeded archive is reusable).
    #[test]
    fn reuse_candidate_judges_an_archive_once_and_burns_gate_failed_tasks() {
        let dir = std::env::temp_dir().join(format!("af-reuse-cand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = crate::config::Settings {
            state_dir: dir.clone(),
            ..Default::default()
        };
        let task = crate::config::Task {
            id: "A".into(),
            title: "t".into(),
            ..Default::default()
        };
        let cfg = Config::default();
        let mut considered: HashSet<String> = HashSet::new();
        let mut status: HashMap<String, TaskStatus> = HashMap::new();
        status.insert("A".to_string(), TaskStatus::default());

        // No repo, no branches: no candidate, and nothing is recorded (the
        // task stays reconsiderable for an archive a later failure creates).
        assert!(
            reuse_candidate(&cfg, &st, &task, &status, &mut considered).is_none(),
            "no archive on disk means no candidate"
        );
        assert!(considered.is_empty(), "no judgment was made");

        // A task whose last attempt died at the gate is burned for the run:
        // the gate-failure fallback applies even when an archive exists.
        status.get_mut("A").unwrap().last_error =
            Some("acceptance gate failed (exit 1): boom".into());
        assert!(
            reuse_candidate(&cfg, &st, &task, &status, &mut considered).is_none(),
            "a gate-failed task never re-validates its own same-run archive"
        );
        assert!(
            considered.contains("A"),
            "the task's same-run consideration is burned"
        );
    }

    // GitHub #12: an archive that is KNOWN to be incomplete (turn cap /
    // timeout with uncommitted files — a native failure that preserved its
    // wip under `; work kept on branch …`) must be skipped by pre-dispatch
    // reuse: gating it is pure waste, so the task goes straight to the
    // seeded continuation. A gate verdict or an infra gate failure is NOT
    // "known incomplete" and keeps today's semantics.
    #[test]
    fn archive_known_incomplete_only_for_preserved_uncommitted_work() {
        // A scratch repo with two archived branches: one whose tip includes
        // af's "work preserved before cleanup" marker (an attempt died with
        // UNCOMMITTED files), and one with only the agent's own commits.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("af-reuse-inc-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        let repo = dir.join("repo");
        let g = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        g(&["init", "-b", "main"]);
        g(&["config", "user.name", "af test"]);
        g(&["config", "user.email", "af@test"]);
        std::fs::write(repo.join("f.txt"), "x\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-m", "init"]);
        // Agent commits its own work first, then dies at the turn cap — the
        // tree is CLEAN, so preserve_work commits nothing. Not incomplete.
        g(&["checkout", "-b", "tf/C"]);
        std::fs::write(repo.join("full.txt"), "done\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-m", "agent work"]);
        g(&["checkout", "main"]);
        // An attempt that died with UNCOMMITTED files: the preserved-dirty
        // marker is in the branch's history. Incomplete.
        g(&["checkout", "-b", "tf/I"]);
        std::fs::write(repo.join("dirty.txt"), "wip\n").unwrap();
        g(&["add", "."]);
        g(&[
            "commit",
            "-m",
            "af: A attempt 1 — work preserved before cleanup",
        ]);
        g(&["checkout", "main"]);

        assert!(
            !archive_known_incomplete(&repo, "tf/C"),
            "the agent's own committed work is NOT known incomplete — T-AF-REUSE gate-verifies it"
        );
        assert!(
            archive_known_incomplete(&repo, "tf/I"),
            "preserved UNCOMMITTED files ARE known incomplete — go to the seeded continuation"
        );
        // Foreign/missing branch → nothing known (fail closed on reusing).
        assert!(!archive_known_incomplete(&repo, "no-such-branch"));
    }
}
