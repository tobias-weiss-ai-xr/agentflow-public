//! Resume / recovery machinery: effect-sandwich healing of stale
//! `running` attempts, idempotent merge tails, and `af recover`.

use super::reuse::append_recovered_receipt;
use super::UNKNOWN_WORKER;
use crate::config::{Config, Settings, Task, TaskState};
use crate::execute;
use crate::gate;
use crate::state::{
    resume_action, AttemptPhase, ParkedMerge, Receipt, ResumeAction, Store, TaskStatus,
    OUTCOME_INTERRUPTED,
};
use crate::subprocess::{self, EnvMode};
use crate::worktree;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// git helper for the resume paths (same trusted-child policy as
/// worktree.rs's own git operations: full inherited env, hard timeout).
fn git_run(repo: &Path, args: &[&str]) -> subprocess::CmdOut {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    subprocess::run(
        "git",
        &args,
        Some(repo),
        &[],
        EnvMode::Inherit,
        Duration::from_secs(300),
    )
}

/// Does the attempt branch still exist in the repo? (The agent's durable
/// work lives there.)
pub(crate) fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .passed()
}

/// Is `branch` already fully contained in the repo's checked-out base?
/// `pub(crate)` so `execute_attempt`'s belt-and-braces merge verification
/// ("only report merged when the base really contains the work") reuses the
/// exact same ancestor check as the resume machinery.
///
/// CAVEAT (World-Office, 2026-12-11): this answers "is the work in HEAD", NOT "is the
/// work in the campaign base". When the main checkout is parked on the TASK branch
/// itself, HEAD == branch and the check passes TAUTOLOGICALLY while the base never
/// moved. Use [`branch_merged_into_branch`] for the base-contains-the-work claim.
pub(crate) fn branch_merged_into_head(repo: &Path, branch: &str) -> bool {
    git_run(repo, &["merge-base", "--is-ancestor", branch, "HEAD"]).passed()
}

/// Is the repo's main checkout currently sitting on `branch` itself? That is the state
/// in which every HEAD-relative check degenerates (HEAD == the thing being merged into),
/// so callers use it to refuse or to warn rather than to conclude anything about the base.
pub(crate) fn branch_is_task_branch(repo: &Path, branch: &str) -> bool {
    crate::worktree::current_branch(repo)
        .map(|h| h == branch)
        .unwrap_or(false)
}

/// Is this task's af merge commit already in the base's history? Covers the
/// crash window AFTER a successful merge whose cleanup already deleted the
/// branch — the task's work is in the base, so "record merged" is exact.
pub(crate) fn merge_commit_in_base(repo: &Path, id: &str) -> bool {
    let out = git_run(
        repo,
        &[
            "log",
            "--format=%H",
            "-1",
            "--grep",
            &format!("^af: {id} — "),
            "HEAD",
        ],
    );
    out.passed() && !out.stdout.trim().is_empty()
}

/// Does the branch carry commits beyond the base branch's own line?
///
/// An attempt branch is cut from the base at dispatch time. An EMPTY
/// branch — the orchestrator killed before the agent committed — still
/// sits AT the base: its tip WAS the base's tip when the branch was cut,
/// so it is one of the base's first-parent commits and carries no work.
/// A branch with real work has commits that are NOT on the base's
/// first-parent line, whether or not they were later merged. `false`
/// when the branch does not exist or the base cannot be read — callers
/// then treat the task as NOT landed (the safe direction: dispatch, and
/// the gate re-verifies whatever the agent redoes).
pub(crate) fn branch_carries_work_beyond_base(repo: &Path, branch: &str, base: &str) -> bool {
    let tip_out = git_run(repo, &["rev-parse", "--verify", branch]);
    if !tip_out.passed() {
        return false;
    }
    let tip = tip_out.stdout.trim().to_string();
    let log_out = git_run(repo, &["rev-list", "--first-parent", base]);
    if !log_out.passed() {
        return false;
    }
    !log_out.stdout.lines().any(|line| line == tip)
}

/// Pre-dispatch "already landed" decision (spec:
/// lifecycle/a-task-already-landed-on-the-base-is-done-without-an-agent).
///
/// True when the task's work DEMONSTRABLY reached the base:
/// - the base history contains the task's own `af: <id>` merge commit
///   (af's merges always create one; it survives the attempt branch's
///   cleanup — the crash window after a merge whose cleanup already
///   deleted the branch), OR
/// - the attempt branch's tip is an ancestor of the checkout AND the
///   branch carries work beyond the base's own line — a manual merge of
///   the task branch (the e2e spec case: a landed branch is not
///   re-dispatched).
///
/// The ancestor arm is GUARDED by the work check because an ancestor tip
/// alone cannot tell a landed branch from an EMPTY one: a dispatch cuts
/// `<prefix>/<id>` from the live base, and if the orchestrator dies
/// before the agent commits, the branch sits AT the base — once the base
/// advances (sibling merges land on it), the empty branch's tip is
/// trivially "an ancestor of HEAD", and an unguarded check marks such an
/// untouched task done with zero attempts and zero work (the silent-skip
/// bug observed live on 2026-12-26: five funnel guides skipped that way
/// after a killed orchestrator).
pub(crate) fn attempt_landed_on_base(repo: &Path, id: &str, branch: &str) -> bool {
    if merge_commit_in_base(repo, id) {
        return true;
    }
    if !branch_merged_into_head(repo, branch) {
        return false;
    }
    match crate::worktree::current_branch(repo) {
        Ok(base) if !base.is_empty() => branch_carries_work_beyond_base(repo, branch, &base),
        _ => false,
    }
}

/// Keep/repair the dead attempt's worktree so the gate can re-run inside
/// it: a valid worktree is reused as-is; anything else (missing dir, or a
/// raw leftover directory without git metadata) is rebuilt from the
/// EXISTING branch (`git worktree add <path> <branch>` — no new branch, so
/// the committed agent work is never discarded). None when git cannot
/// materialize it → caller falls back to RerunAgent.
fn ensure_worktree_on_branch(
    repo: &Path,
    wt_root: &Path,
    id: &str,
    branch: &str,
) -> Option<PathBuf> {
    let wt_path = wt_root.join(id);
    // A live worktree carries a `.git` file/dir; a stale plain directory
    // does not and must be cleared before `worktree add`.
    if wt_path.join(".git").exists() {
        return Some(wt_path);
    }
    let _ = std::fs::remove_dir_all(&wt_path);
    std::fs::create_dir_all(wt_root).ok()?;
    // Drop stale registrations left by raw-deleted worktree dirs (same
    // reason as worktree::create) so the branch is free to check out.
    let _ = git_run(repo, &["worktree", "prune"]);
    let out = git_run(repo, &["worktree", "add", wt_path.to_str()?, branch]);
    if out.passed() {
        Some(wt_path)
    } else {
        None
    }
}

/// Reset a resumed-and-failed attempt exactly like a normally failed one:
/// terminal Failed at max attempts, else Ready for a fresh agent attempt.
/// The budget check sees a fully-consumed count: `heal_stale_attempt` has
/// already counted the interrupted attempt before dispatching the resume.
pub(crate) fn mark_resumed_failure(
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    max_attempts: u32,
    err: &str,
) {
    if let Some(s) = status.get_mut(id) {
        s.last_error = Some(err.to_string());
        s.phase = None; // next attempt journals from Spawned again
        s.state = if s.attempts >= s.attempt_ceiling(max_attempts) {
            TaskState::Failed
        } else {
            TaskState::Ready
        };
    }
}

/// Verify-task tail of the resume: the gate already passed (or the agent
/// stopped with no committed change), so the attempt branch is NEVER merged —
/// it is archived under `<branch>-rejected-<now>` so the durable work survives
/// for recovery while the base branch stays clean, then the attempt branch +
/// worktree are dropped. The task is marked Done and a `verified` receipt is
/// recorded, mirroring `execute_attempt`'s verify branch. Returns true.
fn finish_resume_verify(
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    repo: &Path,
    branch: &str,
) -> bool {
    // Archive a COPY of the attempt branch tip when it carries real work
    // beyond the base (same commit-ahead guard `preserve_work` uses), so the
    // paid-for agent work survives the cleanup that follows. `None` attempt
    // keeps the legacy `<branch>-rejected-<now>` name, exactly like the
    // startup-heal archiving in `worktree::clean`. The base is the attempt's
    // own (the value recorded when the worktree was cut), falling back to
    // the checkout's current branch for legacy runs with no record.
    let base = match status.get(id).and_then(|s| s.base_branch.clone()) {
        Some(b) => b,
        None => worktree::current_branch(repo).unwrap_or_default(),
    };
    let kept = match matches!(
        worktree::commits_ahead(repo, &base, branch),
        Ok(n) if n > 0
    ) {
        true => worktree::archive_branch(repo, branch, None, crate::state::now_ts()),
        false => None,
    };
    if let Some(name) = &kept {
        println!("  ✓ {id} resumed to done (verify archived on {name}, agent not re-run)");
    } else {
        println!("  ✓ {id} resumed to done (verify archived nothing, agent not re-run)");
    }
    if let Some(s) = status.get_mut(id) {
        s.state = TaskState::Done;
        s.last_error = None;
        s.phase = Some(AttemptPhase::GatePassed);
    }
    // Drop the attempt branch + worktree (best-effort, exactly like the merge
    // resume's cleanup). The archived COPY survives this.
    worktree::remove(
        repo,
        &worktree::Worktree {
            path: st.worktree_root.join(id),
            branch: branch.to_string(),
        },
    );
    // Record the verified outcome for the resumed (counted) attempt.
    let store = Store::new(st.state_dir.clone());
    let attempt = status.get(id).map(|s| s.attempts).unwrap_or(0);
    let _ = store.append_receipt(&Receipt {
        task: id.to_string(),
        attempt,
        worker: UNKNOWN_WORKER.to_string(),
        model: UNKNOWN_WORKER.to_string(),
        wall_clock_s: 0.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts: crate::state::now_ts(),
        outcome: "verified".to_string(),
        error: None,
        cost_micros: None,
        contracts: None,
        failure_class: None,
        receipt_version: 1,
        af_version: None,
        base_commit: None,
        commit: None,
        gate: None,
    });
    true
}

/// Shared tail of both resume paths: land the attempt branch in the base
/// IDEMPOTENTLY (merge — or just record merged when the branch is already
/// an ancestor / the task's merge commit is already in the base), mark the
/// task Done, and drop the attempt's worktree + branch. Returns false only
/// when the task is unknown (caller falls back to RerunAgent).
///
/// `parked` selects the failure handling (spec:
/// worktree/a-blocked-merge-parks-the-attempt): the STARTUP HEAL of a
/// `gate_passed` attempt keeps marking a still-failing merge as a failure
/// exactly as today, while a PARKED attempt (`merge_blocked` — the loop's
/// merge-only retry, or a restart of a parked run) RE-PARKS with the new
/// reason and a fresh due time — a blocked merge is not a verdict, so the
/// attempt is never failed and never re-dispatched. A parked success also
/// writes the `merged` receipt from the spend persisted at park time (the
/// parked attempt never got one); a healed success keeps recording no
/// receipt (the interrupted attempt already received its `interrupted`
/// receipt).
#[allow(clippy::too_many_arguments)] // the resume's whole bookkeeping state, in one place
fn finish_resume_merge(
    cfg: &Config,
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    max_attempts: u32,
    repo: &Path,
    branch: &str,
    parked: bool,
) -> bool {
    let Some(task) = cfg.by_id.get(id) else {
        return false;
    };
    // A verify task NEVER merges: the crash-recovery resume archives the
    // branch and records `verified` instead, exactly like the live execute
    // path's verify branch.
    if task.verify {
        return finish_resume_verify(st, status, id, repo, branch);
    }
    // The merge target is the attempt's own base branch (spec:
    // worktree/merge-target-is-pinned-per-attempt): the value recorded when
    // the worktree was cut. A legacy run without a record falls back to the
    // checkout's current branch, exactly as before the pin existed.
    let base = match status.get(id).and_then(|s| s.base_branch.clone()) {
        Some(b) => b,
        None => worktree::current_branch(repo).unwrap_or_default(),
    };
    let already_merged = branch_merged_into_head(repo, branch) || merge_commit_in_base(repo, id);
    let merged = if already_merged {
        // Idempotent: record merged without a second merge — there is no NEW
        // commit to name (`worktree::merge` would have returned one).
        Ok(String::new())
    } else {
        worktree::merge_onto(
            repo,
            branch,
            &base,
            &worktree::MergeLocks::new(),
            &format!("af: {} — {}", task.id, task.title),
        )
    };
    let parked_state = if parked {
        match status.get(id).and_then(|s| s.phase.clone()) {
            Some(AttemptPhase::MergeBlocked(p)) => Some(p),
            _ => None,
        }
    } else {
        None
    };
    match merged {
        Ok(merge_commit) => {
            if let Some(s) = status.get_mut(id) {
                s.state = TaskState::Done;
                s.last_error = None;
                s.phase = Some(AttemptPhase::GatePassed);
            }
            if let Some(p) = parked_state {
                // The parked attempt never got a receipt (a blocked merge
                // writes none) — write the complete `merged` receipt from
                // the spend + provenance persisted at park time, exactly as
                // a first-time merge would have.
                write_parked_merged_receipt(st, status, id, &merge_commit, *p);
                println!("  ✓ {id} done (parked merge landed; agent not re-run)");
            } else {
                println!("  ✓ {id} resumed to done (agent not re-run)");
            }
            // Merge consumed the attempt — drop its worktree + branch
            // (best-effort, exactly like execute_attempt's cleanup).
            worktree::remove(
                repo,
                &worktree::Worktree {
                    path: st.worktree_root.join(id),
                    branch: branch.to_string(),
                },
            );
            true
        }
        Err(e) => {
            if parked {
                repark_parked_merge(cfg, status, id, &e);
            } else {
                mark_resumed_failure(
                    status,
                    id,
                    max_attempts,
                    &format!("resume merge failed: {e}"),
                );
            }
            true
        }
    }
}

/// Re-park a parked attempt whose merge retry is STILL blocked (spec:
/// worktree/a-blocked-merge-parks-the-attempt): the task stays `running`
/// with phase `merge_blocked`, the new reason replaces the old one in the
/// phase payload and `last_error`, and the retry's due time moves back by
/// `retry_delay_s`. Nothing is spent, nothing is re-dispatched; the loop
/// logs each distinct reason once.
fn repark_parked_merge(
    cfg: &Config,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    reason: &str,
) {
    if let Some(s) = status.get_mut(id) {
        s.state = TaskState::Running;
        s.last_error = Some(format!("waiting: merge blocked ({reason})"));
        let mut p = match s.phase.take() {
            Some(AttemptPhase::MergeBlocked(p)) => p,
            _ => Box::new(ParkedMerge::default()),
        };
        p.reason = reason.to_string();
        p.due_ts = crate::state::now_ts().saturating_add(cfg.defaults.retry_delay_s);
        s.phase = Some(AttemptPhase::MergeBlocked(p));
    }
}

/// Write the `merged` receipt for an attempt that landed through a parked
/// merge retry (spec: worktree/a-blocked-merge-parks-the-attempt). The
/// spend + provenance persisted at park time (`p`, captured from the phase
/// payload before the Done update) become the complete receipt — worker,
/// model, tokens, turns, wall clock, cost, gate proof, merge base — exactly
/// as if the merge had succeeded the first time. `merge_commit` is the
/// commit the retry created (`None` when the work was already merged and
/// the retry only recorded it).
fn write_parked_merged_receipt(
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    merge_commit: &str,
    p: ParkedMerge,
) {
    let attempt = status.get(id).map(|s| s.attempts).unwrap_or(0);
    let worker = if p.worker.is_empty() {
        UNKNOWN_WORKER.to_string()
    } else {
        p.worker.clone()
    };
    let model = if p.model.is_empty() {
        UNKNOWN_WORKER.to_string()
    } else {
        p.model.clone()
    };
    let store = Store::new(st.state_dir.clone());
    let _ = store.append_receipt(&Receipt {
        task: id.to_string(),
        attempt,
        worker,
        model,
        wall_clock_s: p.wall_clock_s,
        tokens: p.tokens,
        turns: p.turns,
        prompt_tokens: p.prompt_tokens,
        completion_tokens: p.completion_tokens,
        ts: crate::state::now_ts(),
        outcome: "merged".to_string(),
        error: None,
        cost_micros: p.cost_micros,
        contracts: p.contracts.clone(),
        failure_class: None,
        receipt_version: 1,
        af_version: Some(crate::version::current()),
        base_commit: p.base_commit.clone(),
        commit: if merge_commit.is_empty() {
            None
        } else {
            Some(merge_commit.to_string())
        },
        gate: p.gate.clone(),
    });
}

/// RerunGate resume (phase = AgentDone): the agent already committed its
/// change on `<prefix>/<id>` — re-run ONLY the acceptance gate in a
/// kept/repaired worktree, then merge on success. Never re-invokes the
/// agent. Returns false when the resume artifacts are gone (branch/worktree
/// cannot be recovered) → caller falls back to RerunAgent (always safe).
fn resume_gate_only(
    cfg: &Config,
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    max_attempts: u32,
) -> bool {
    let Some(task) = cfg.by_id.get(id) else {
        return false;
    };
    let repo = cfg.repo_dir_for(task, &st.repo_dir);
    let branch = format!("{}/{}", st.branch_prefix, id);
    if !branch_exists(&repo, &branch) {
        return false; // the agent's durable work is gone — only a re-run recovers
    }
    let Some(wt_path) = ensure_worktree_on_branch(&repo, &st.worktree_root, id, &branch) else {
        return false;
    };
    // Re-run only the gate. Manual/gateless attempts have nothing to check —
    // the agent step was their last pre-merge effect.
    let gate_ok = if !task.manual {
        match &task.accept {
            Some(accept) => gate::run_accept(
                accept,
                &wt_path,
                &st.gate_env,
                Duration::from_secs(cfg.defaults.accept_timeout_s),
                task.gate_replay,
            )
            .passed(),
            None => true,
        }
    } else {
        true
    };
    if !gate_ok {
        mark_resumed_failure(status, id, max_attempts, "resumed acceptance gate failed");
        return true;
    }
    // Journal the boundary in the in-memory map (persisted by the heal's
    // single save): gate passed — only the merge remains.
    if let Some(s) = status.get_mut(id) {
        s.phase = Some(AttemptPhase::GatePassed);
    }
    finish_resume_merge(cfg, st, status, id, max_attempts, &repo, &branch, false)
}

/// MergeOnly resume (phase = GatePassed, or a PARKED attempt with phase =
/// MergeBlocked): gate already passed — land the branch idempotently (or
/// record merged when it already is). Never invokes agent or gate. Falls
/// back to RerunAgent only when there is NO evidence of the work: no branch
/// AND no merge commit in the base.
///
/// `parked` (spec: worktree/a-blocked-merge-parks-the-attempt) selects the
/// failure handling: a parked attempt re-parks with the new reason and a
/// fresh due time (and writes the `merged` receipt from its persisted spend
/// on success), a healed `gate_passed` attempt marks a failure as today.
pub(crate) fn resume_merge_only(
    cfg: &Config,
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    max_attempts: u32,
    parked: bool,
) -> bool {
    let Some(task) = cfg.by_id.get(id) else {
        return false;
    };
    let repo = cfg.repo_dir_for(task, &st.repo_dir);
    let branch = format!("{}/{}", st.branch_prefix, id);
    if !branch_exists(&repo, &branch) && !merge_commit_in_base(&repo, id) {
        return false; // → RerunAgent
    }
    finish_resume_merge(cfg, st, status, id, max_attempts, &repo, &branch, parked)
}

/// Startup heal for one stale `running` task — the effect-sandwich resume.
/// RerunAgent: fresh attempt from Ready (the stale worktree is replaced
/// when the retry is dispatched). RerunGate / MergeOnly: finish only the
/// remaining effects, never re-invoking the agent.
///
/// The interrupted attempt consumes the retry budget. `attempts` counts
/// STARTED attempts, and the writer is the DISPATCH that started them: the
/// same save that marks the task `running` increments the count and journals
/// the number in `dispatched_attempt` (r17-attempt-counted-at-dispatch). A
/// killed orchestrator therefore already burned the attempt in the ledger it
/// left behind — the next run's heal does not count it again, it only clears
/// the journal entry.
///
/// The heal still counts an attempt whose state carries no `dispatched_attempt`
/// (a state file written before this change, or one whose crash landed before
/// dispatch's save): without that fallback a crash loop (OOM kill, reboot,
/// kill -9) would rewind the task to Ready for free and re-buy the agent
/// forever without ever reaching `max_attempts`. Exactly one of the two can
/// fire for a given attempt, because a counted attempt has its marker taken by
/// whoever observes its end — `reap` or this heal.
///
/// Receipt numbering stays coherent: the dead attempt's receipts (if any)
/// carry the number it was dispatched with, and the next dispatch computes
/// `attempts + 1` on the counted number — a strictly greater number — so
/// `af cost` never double-counts one started attempt under two numbers.
/// Archive the committed work of an INTERRUPTED attempt before its worktree
/// and attempt branch are cleared; returns the archive's branch name.
///
/// The attempt's branch is `<branch_prefix>/<task id>` like every other; the
/// archive carries the attempt number so `af recover --attempt N` finds it.
/// `None` when there is nothing to keep — no branch, or no commits beyond the
/// base — or when git fails: preserving an interruption is a courtesy, never
/// a new failure mode.
fn archive_interrupted_work(
    cfg: &Config,
    st: &Settings,
    task: &Task,
    attempt: u32,
) -> Option<String> {
    let repo = cfg.repo_dir_for(task, &st.repo_dir);
    let branch = format!("{}/{}", st.branch_prefix, task.id);
    if !worktree::branch_exists(&repo, &branch) {
        return None;
    }
    // Only archive when the branch actually carries work: an attempt killed
    // before its first commit has nothing to preserve.
    let base = cfg
        .repo_branch(&task.repo)
        .unwrap_or_else(|| "HEAD".to_string());
    let range = format!("{base}..{branch}");
    let out = crate::subprocess::run(
        "git",
        &["rev-list".to_string(), "--count".to_string(), range.clone()],
        Some(&repo),
        // LC_ALL=C, like every other git call in this crate.
        &[("LC_ALL".to_string(), "C".to_string())],
        crate::subprocess::EnvMode::Inherit,
        std::time::Duration::from_secs(60),
    );
    let ahead: u32 = if out.passed() {
        out.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    };
    if ahead == 0 {
        return None;
    }
    worktree::archive_branch(&repo, &branch, Some(attempt), crate::state::now_ts())
}

pub(crate) fn heal_stale_attempt(
    cfg: &Config,
    st: &Settings,
    status: &mut HashMap<String, TaskStatus>,
    id: &str,
    max_attempts: u32,
) -> Option<Receipt> {
    // Count the interrupted attempt BEFORE any resume decision, so every
    // resume outcome — the reset below, and `mark_resumed_failure`'s
    // budget check inside the gate/merge resumes — sees the budget as
    // already consumed by the interrupted attempt. The dispatch that started
    // it had already counted it (r17-attempt-counted-at-dispatch): the marker
    // is taken, not incremented. Only a state without a marker (an older
    // state file, or a crash before dispatch's save) is counted here.
    //
    // A PARKED attempt (phase `merge_blocked`, spec:
    // worktree/a-blocked-merge-parks-the-attempt) is NOT an interrupted
    // attempt: it was parked, never judged — no attempt is spent, so the
    // count is left exactly as dispatch recorded it and no `interrupted`
    // receipt is written. Its merge-only resume below re-parks it when the
    // merge is still blocked.
    let parked = matches!(
        status.get(id).and_then(|s| s.phase.clone()),
        Some(AttemptPhase::MergeBlocked(_))
    );
    if !parked {
        if let Some(s) = status.get_mut(id) {
            if s.dispatched_attempt.take().is_none() {
                s.attempts += 1;
            }
        }
    }
    let action = resume_action(status.get(id).and_then(|s| s.phase.clone()));
    let handled = match action {
        ResumeAction::RerunGate => resume_gate_only(cfg, st, status, id, max_attempts),
        ResumeAction::MergeOnly => resume_merge_only(cfg, st, status, id, max_attempts, parked),
        ResumeAction::RerunAgent => false, // handled by the reset below
    };
    if !handled {
        // A parked attempt that lost its artifacts (branch AND merge commit
        // gone) cannot resume merge-only: fall through to the interrupted
        // bookkeeping below, which re-arms a fresh attempt. The parked
        // entry is stale by definition — clear it.
        if parked {
            if let Some(s) = status.get_mut(id) {
                s.phase = None;
            }
        }
        // Record the lost attempt (r9-interrupted): heal could not resume
        // its durable agent outcome, so it produced no verdict and the
        // process died. Attempt identity (r11-attempt-identity): dispatch
        // persisted WHO ran the attempt and WHEN it started, so the
        // receipt tells the truth when they are known — the persisted
        // worker and its configured model, plus a duration measured from
        // dispatch. That duration is an UPPER BOUND, not a measurement of
        // the attempt: the exit time is unknowable, only the start is
        // durable. The receipt keeps the attempt visible in `af cost`
        // (interrupted, not a worker loss). An older state file (or a
        // crash before the first dispatch save) has neither field and
        // keeps the exact pre-change placeholder: `unknown`/0.0s.
        // The attempt number is the one dispatch persisted
        // (`attempts + 1`), exactly the incremented count above.
        // NOTE: a successful gate/merge resume is NOT lost — its agent work
        // is durable and finishes as merged — so it records no receipt here.
        // (The receipt is NOT appended here: the caller saves the reset
        // state first, then appends the returned receipt — see below.)
        let attempt = status.get(id).map(|s| s.attempts).unwrap_or(0);
        let identity = status
            .get(id)
            .map(|s| (s.attempt_started_ts, s.attempt_worker.clone()));
        let (started_ts, worker_name) = identity.unwrap_or((None, None));
        // The worker: the one dispatch chose, when that choice survived.
        let worker = worker_name
            .clone()
            .unwrap_or_else(|| UNKNOWN_WORKER.to_string());
        // The model: ONLY the configured worker's — a healed attempt must
        // never claim a model nobody recorded (a worker since removed from
        // the config keeps the placeholder for the model).
        let model = worker_name
            .as_deref()
            .and_then(|name| cfg.workers.iter().find(|w| w.name == name))
            .map(|w| w.model.clone())
            .unwrap_or_else(|| UNKNOWN_WORKER.to_string());
        let (wall_clock_s, mut error) = match started_ts {
            Some(ts) => (
                crate::state::now_ts().saturating_sub(ts) as f64,
                "orchestrator exited mid-attempt; duration is time since dispatch (the exit time is unknown, so this is an upper bound)"
                    .to_string(),
            ),
            None => (
                0.0,
                "orchestrator exited mid-attempt; attempt duration unknown".to_string(),
            ),
        };
        // Kept work (spec: lifecycle/interrupted-work-is-kept-and-resumed):
        // an orchestrator exit must never delete paid work. The attempt's
        // committed work is archived on a `<prefix>/<id>-rejected-…` branch
        // BEFORE the stale worktree and attempt branch are cleared, and the
        // receipt names it — the next attempt then starts from it (the same
        // seeding rule a continuation follows). Best-effort: no archive, no
        // suffix, exactly as before.
        let kept = cfg
            .by_id
            .get(id)
            .map(|task| archive_interrupted_work(cfg, st, task, attempt));
        if let Some(kept) = kept.flatten() {
            error.push_str(&format!("; work kept on branch {kept}"));
        }
        // The interrupted receipt is handed back UNAPPENDED: the caller must
        // save the reset state first, then append the receipt. An observer
        // polling receipts + run-state must never see the receipt while the
        // state still shows the killed attempt's Running/Spawned — two files
        // that disagree about the same attempt (pinned by interrupted_r22).
        // RerunAgent, or a resume that lost its artifacts (always safe):
        // apply the budget to the now-counted attempt — Ready for a fresh
        // agent attempt while budget remains (the stale worktree is
        // dropped by worktree::create when the retry is dispatched), or
        // terminal Failed once the crash loop has started `max_attempts`
        // attempts, so it can never re-buy the agent again.
        if let Some(s) = status.get_mut(id) {
            // An interruption is not a verdict either (spec:
            // state/stale-run-reconciliation): the first TWO earn a credit,
            // the third and later spend the budget like any other failure,
            // so a crash loop (OOM kill, reboot, kill -9) still reaches
            // `max_attempts` instead of re-buying the agent forever. The
            // counter is capped so it records the cap, not every interruption.
            if s.interruptions < crate::state::INTERRUPTION_CREDIT_MAX {
                s.interruptions += 1;
                s.earn_budget_credit();
            }
            let ceiling = s.attempt_ceiling(max_attempts);
            if s.attempts >= ceiling {
                s.state = TaskState::Failed;
                s.last_error = Some(format!(
                    "previous run interrupted; retry budget exhausted ({}/{ceiling})",
                    s.attempts
                ));
            } else {
                s.state = TaskState::Ready;
                s.last_error = Some(if s.budget_credit > 0 {
                    format!(
                        "previous run interrupted (budget credit {}/{})",
                        s.budget_credit,
                        crate::state::BUDGET_CREDIT_MAX
                    )
                } else {
                    "previous run interrupted".into()
                });
            }
            s.phase = None; // next attempt journals from Spawned again
                            // The receipt is returned so the caller can append it AFTER the
                            // state save: the interrupted receipt must never become visible
                            // while the on-disk state still shows the killed attempt's
                            // Running/Spawned (an observer would reconcile two files that
                            // disagree about the same attempt).
            Some(Receipt {
                task: id.to_string(),
                attempt,
                worker,
                model,
                wall_clock_s,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: crate::state::now_ts(),
                outcome: OUTCOME_INTERRUPTED.to_string(),
                error: Some(error),
                cost_micros: None,
                contracts: None,
                failure_class: None,
                receipt_version: 1,
                af_version: None,
                base_commit: None,
                commit: None,
                gate: None,
            })
        } else {
            None
        }
    } else {
        None
    }
}

/// Stale-run reconciliation (spec: state/stale-run-reconciliation). Probe the
/// orchestrator pid file; when it names a DEAD process the previous run is
/// dead and every task persisted as `running` is reconciled BEFORE dispatch —
/// through the existing stale-attempt heal, which re-dispatches it (fresh
/// attempt budget allowing) or marks it `failed` with the interrupted error,
/// never leaving it `running`.
///
/// A LIVE pid reconciles nothing: another orchestrator owns the state dir.
/// An ABSENT or unreadable/garbage pid file is a NO-OP too — today's
/// behavior. `run_loop` already performs startup self-heal + archived-branch
/// reuse on resume; healing from here in the absent case would clobber that
/// path before `run_loop` can consume its archived branches.
///
/// Returns the number of running tasks reconciled (0 = nothing touched).
pub fn reconcile_stale_run(cfg: &Config, st: &Settings, max_attempts: u32) -> usize {
    use crate::state::OrchestratorProbe;
    match crate::state::probe_orchestrator(&st.state_dir) {
        // Live pid reconciles nothing; absent/garbage pid keeps today's
        // behavior (run_loop's own self-heal + archived-branch reuse).
        OrchestratorProbe::Alive(_) | OrchestratorProbe::Absent => return 0,
        OrchestratorProbe::Dead(_) => {}
    }
    let store = Store::new(st.state_dir.clone());
    let mut status = match store.load_checked() {
        Ok(m) => m,
        // A corrupt state file is run_loop's loud error, not a silent heal
        // here — leave it untouched for the real startup to report.
        Err(_) => return 0,
    };
    let running: Vec<String> = status
        .iter()
        .filter(|(_, s)| s.state == TaskState::Running)
        .map(|(k, _)| k.clone())
        .collect();
    for id in &running {
        let receipt = heal_stale_attempt(cfg, st, &mut status, id, max_attempts);
        // Same ordering as run_loop's heal: the reset state is durable
        // BEFORE the interrupted receipt becomes visible (interrupted_r22).
        let _ = store.save(&status);
        if let Some(r) = receipt {
            let _ = store.append_receipt(&r);
        }
    }
    running.len()
}

/// `af recover --task ID [--attempt N] [--dry-run]`: re-validate an archived
/// rejected branch — the copy round 11's failure paths keep under
/// `<prefix>/<id>-rejected-<attempt>-<ts>[-<n>]` (or the legacy
/// `<prefix>/<id>-rejected-<ts>[-<n>]`) — against the task's CURRENT scope
/// and gate, and merge it into the base when it passes. The agent is never
/// re-invoked: the operator already paid for this work once; recovery just
/// un-blocks it when the reason it was rejected is gone.
///
/// Selection picks the NEWEST archived branch for `id` by parsing the
/// numeric `<ts>` (then the `-<n>` suffix), never by git order or dates.
/// With `--attempt N` it instead restricts selection to archives whose name
/// parses to exactly attempt `N` (legacy attempt-less archives parse as `0`),
/// so the operator can recover a specific paid-for attempt rather than the
/// latest one.
///
/// On success the failed attempt's receipt is left untouched (history is
/// append-only) and a NON-VERDICT `recovered` receipt is appended, naming the
/// archived attempt and its failed receipt's worker/model so `af cost` can
/// pair the reclaim out of WASTED.
///
/// Exit codes: 0 merged / dry-run reported; 1 re-validation failed (scope
/// violation or gate failure), with the archived branch AND its worktree
/// handled so no failure leaves a worktree behind (the archived branch itself
/// survives a rejection); 2 unknown task, a requested attempt with no archive,
/// or no archived branch to recover (nothing to recover is not a failure).
pub fn recover(cfg: &Config, st: &Settings, id: &str, attempt: Option<u32>, dry_run: bool) -> i32 {
    let Some(task) = cfg.by_id.get(id).cloned() else {
        eprintln!("config error: unknown task '{id}'");
        return 2;
    };
    let repo = cfg.repo_dir_for(&task, &st.repo_dir);
    let branches = worktree::archived_branches(&repo, &st.branch_prefix);
    let selected = match attempt {
        // `--attempt N`: only archives that parse to exactly attempt N. A
        // legacy attempt-less archive parses as 0, so it needs `--attempt 0`.
        Some(n) => worktree::archived_branch_for_attempt(&branches, &st.branch_prefix, id, n),
        // No flag: the newest archive for the task, whatever attempt it names.
        None => worktree::newest_archived_branch(&branches, &st.branch_prefix, id),
    };
    let Some(branch) = selected else {
        match attempt {
            Some(n) => eprintln!(
                "no archived branch for task '{id}' at attempt {n} (searched <prefix>/<id>-rejected-{n}-<ts>)"
            ),
            None => eprintln!(
                "no archived branch for task '{id}' (searched <prefix>/<id>-rejected-<ts>)"
            ),
        }
        return 2;
    };

    // --dry-run: selection only — report exactly what recovery WOULD do and
    // touch nothing (no worktree, no gate run, no merge).
    if dry_run {
        println!("would recover {branch} to done (agent not re-run)");
        return 0;
    }

    // Re-validation, in order, before any merge. The archived branch is
    // checked out in a throwaway worktree so both the scope diff and the
    // acceptance gate run against its committed state, exactly as an
    // attempt path would. The base it is judged against — and merged into —
    // is the branch recorded for the attempt when there is one (the
    // repository's pin, or the branch observed at cut time), else the
    // checkout's current branch (spec:
    // worktree/merge-target-is-pinned-per-attempt).
    let base_branch = match Store::new(st.state_dir.clone())
        .load()
        .get(id)
        .and_then(|s| s.base_branch.clone())
    {
        Some(b) => b,
        None => match cfg.repo_branch(&task.repo) {
            Some(p) => p,
            None => match worktree::current_branch(&repo) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
        },
    };
    let wt = match worktree::attach_existing(&repo, &st.worktree_root, id, &branch) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: cannot check out {branch}: {e}");
            return 1;
        }
    };
    // (a) SCOPE: every path the archived branch changes relative to the base
    // must be covered by the task's CURRENT scope (the whole point: the
    // operator widened it). An empty scope allows any file.
    let changed = match execute::changed_paths(&wt.path, &base_branch) {
        Ok(c) => c,
        Err(e) => {
            worktree::remove_worktree_only(&repo, &wt);
            eprintln!("error: {e}");
            return 1;
        }
    };
    let violations = execute::scope_violations(&changed, &task.scope);
    if !violations.is_empty() {
        eprintln!(
            "recover {id}: attempt edited files out of scope: {} (allowed: {})",
            violations.join(", "),
            task.scope.join(", ")
        );
        worktree::remove_worktree_only(&repo, &wt);
        return 1;
    }
    // (b) GATE: unless the task is manual, re-run the acceptance gate exactly
    // as the attempt path does (including the task's `gate_replay`). A
    // non-zero gate rejects the recovery.
    let mut gate_proof = None;
    if !task.manual {
        if let Some(accept) = &task.accept {
            let gate_out = gate::run_accept(
                accept,
                &wt.path,
                &st.gate_env,
                Duration::from_secs(cfg.defaults.accept_timeout_s),
                task.gate_replay,
            );
            // Provenance (spec: state/receipt-provenance): the proof of THIS
            // gate run rides the recovered receipt whether the gate passes
            // or fails.
            gate_proof = Some(gate::gate_proof(&gate_out));
            if !gate_out.passed() {
                eprintln!(
                    "acceptance gate failed (exit {}): {}",
                    gate_out
                        .code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".into()),
                    gate_out.combined().trim()
                );
                worktree::remove_worktree_only(&repo, &wt);
                return 1;
            }
        }
    }
    // Success path: merge the archived branch into the base with the standard
    // merge message, mark the task Done (phase = GatePassed), persist it, and
    // remove the recovered worktree + the archived branch (its content is now
    // in the base — leaving it behind would be a ghost for `af clean`).
    let msg = format!("af: {} — {}", task.id, task.title);
    let commit = match worktree::merge_onto(
        &repo,
        &branch,
        &base_branch,
        &worktree::MergeLocks::new(),
        &msg,
    ) {
        Ok(commit) => commit,
        Err(e) => {
            worktree::remove_worktree_only(&repo, &wt);
            eprintln!("error: {e}");
            return 1;
        }
    };
    let store = Store::new(st.state_dir.clone());
    let mut status = store.load();
    let s = status.entry(id.to_string()).or_default();
    s.state = TaskState::Done;
    s.last_error = None;
    s.phase = Some(AttemptPhase::GatePassed);
    let _ = store.save(&status);
    append_recovered_receipt(&store, st, id, &branch, Some(commit), gate_proof);
    worktree::remove(&repo, &wt);
    println!("✓ {id} recovered to done (agent not re-run)");
    0
}
