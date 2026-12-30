//! Interrupted-attempt tests (r9-interrupted): an attempt lost when the
//! ORCHESTRATOR itself died must be RECORDED as `interrupted` — an honest
//! 0.0s duration plus a reason in `error`, because the true duration is
//! unknowable — and must stay OUT of worker trust: it is not a verdict on
//! the worker.
//!
//! r11-attempt-identity: dispatch now persists WHO ran the attempt and
//! WHEN it started, so a healed receipt names the worker, its configured
//! model, and an UPPER-BOUND duration (time since dispatch) when that
//! identity survived — and keeps the r9 placeholder when it did not.
//!
//! Harness follows `tests/e2e.rs::fixture`: a scratch git repo in a uniquely
//! named temp dir, repo-local git identity, config files in temp, and a
//! hand-built `Settings`. Receipts are seeded through the real `Store`
//! append path so the report sees exactly the persisted ledger.

use agentflow::config::{self, Settings, TaskState};
use agentflow::run::{self, CostFilter, RunOptions};
use agentflow::state::{AttemptPhase, Receipt, Store, TaskStatus};
use agentflow::worktree;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const AGENT: &str = env!("CARGO_BIN_EXE_example_agent");

fn git(repo: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git must be available");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Fixture {
    dir: PathBuf,
    cfg: config::Config,
    st: Settings,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tasks_json: &str, workers_json: &str) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-interrupted-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    // Repo-local identity: af's merges and the agent's commit need one, and
    // linked worktrees share this config.
    git(&repo, &["config", "user.name", "af test"]);
    git(&repo, &["config", "user.email", "af@test"]);
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);

    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("tasks.json"), tasks_json).unwrap();
    std::fs::write(config_dir.join("workers.json"), workers_json).unwrap();

    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let st = Settings {
        repo_dir: repo.clone(),
        state_dir: dir.join("state"),
        worktree_root: dir.join("wt"),
        max_parallel: 1,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        gate_env: vec![],
        agent_max_turns: 0,
        tasks_file: config_dir.join("tasks.json"),
        workers_file: config_dir.join("workers.json"),
        prompt_file: dir.join("no-template.md"),
        agent_timeout_s: 10,
        agent_stall_s: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };
    Fixture { dir, cfg, st }
}

fn worker_json(max_attempts: u32) -> String {
    let agent_escaped = AGENT.replace('\\', "\\\\");
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                            "enabled": true, "cli": "{agent_escaped}" }} ] }}"#
    )
}

/// One task only, so nothing is dispatchable after the heal marks it terminal.
fn tasks_json() -> String {
    r#"{ "tasks": [ {"id":"A","title":"do the thing","accept":"true"} ] }"#.to_string()
}

fn receipt(task: &str, attempt: u32, worker: &str, outcome: &str, ts: u64) -> Receipt {
    Receipt {
        task: task.into(),
        attempt,
        worker: worker.into(),
        model: "gpt-4o".into(),
        wall_clock_s: 0.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts,
        outcome: outcome.into(),
        error: None,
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

/// (a) A task left `running` by a killed orchestrator gets an `interrupted`
/// receipt on the next startup heal, and (b) that receipt — even when it
/// names a real worker — never moves that worker's `WINS/TOTAL`: it is not
/// a verdict. The report also surfaces interrupted attempts distinctly.
// spec: state/cost-receipts
// spec: state/cost-receipts#interrupted-attempts-are-recorded-as-non-verdicts
// spec: cli/cost-report
// spec: cli/cost-report#interrupted-attempts-are-reported-distinctly
// spec: lifecycle/interrupted-work-is-kept-and-resumed#interrupted-committed-work-survives-the-orchestrator
#[test]
fn a_killed_attempt_is_recorded_as_interrupted_and_excluded_from_trust() {
    // max_attempts 1 with both interruption credits already spent (see the
    // fixture below): the ceiling is 1 + BUDGET_CREDIT_MAX = 3, so the counted
    // attempt reaches it and the task goes terminal — the "exhausted budget"
    // these tests assert.
    let f = fixture(&tasks_json(), &worker_json(1));
    let store = Store::new(f.st.state_dir.clone());

    // A worker with a known track record on a DIFFERENT task: 2 merged,
    // 1 failed → trust 2/3. (Task B is intentionally absent from the config
    // so the heal run dispatches nothing.)
    for (attempt, outcome, ts) in [(1u32, "merged", 1u64), (2, "failed", 2)] {
        store
            .append_receipt(&receipt("B", attempt, "w1", outcome, ts))
            .unwrap();
    }
    store
        .append_receipt(&receipt("B", 3, "w1", "merged", 3))
        .unwrap();

    let before = run::cost(&f.cfg, &f.st, &CostFilter::default());
    assert!(
        before.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "2/3", 0.67, "0.0", "-"
        )),
        "seeded trust is 2/3 with MEAN_S 0.0 (the seeded receipts carry 0.0s; COST is `-`: w1 declares no basis):\n{before}"
    );
    assert!(
        !before.contains("INTERRUPTED"),
        "no interrupted attempts yet — the report is unchanged:\n{before}"
    );

    // A task left mid-attempt by a killed orchestrator: no receipt exists,
    // and the persisted state still says `running`. `attempts: 2` plus the
    // running attempt is the third (and final) started attempt.
    let mut status = HashMap::new();
    status.insert(
        "A".to_string(),
        TaskStatus {
            // Both interruption credits already earned and spent, so the
            // ceiling is max_attempts + BUDGET_CREDIT_MAX. The fixture's
            // worker_json sets max_attempts to 0 for this reason: with the
            // credits spent, even the counted attempt is past the ceiling and
            // the task goes terminal — which is what these tests assert.
            budget_credit: agentflow::state::BUDGET_CREDIT_MAX,
            interruptions: agentflow::state::INTERRUPTION_CREDIT_MAX,
            state: TaskState::Running,
            attempts: 2,
            last_error: None,
            phase: Some(AttemptPhase::Spawned),
            attempt_started_ts: None,
            attempt_worker: None,
            dispatched_attempt: None,
            hint: None,
            hint_budget: None,
            cascade_top: false,
            base_branch: None,
        },
    );
    store.save(&status).unwrap();

    // Startup heal through the PUBLIC run path. It records the lost attempt;
    // because the budget is exhausted it then goes terminal without dispatch,
    // so run_loop exits 2 (deadlock) — the receipt is what we assert on.
    let _ = run::run_loop(&f.cfg, &f.st, &RunOptions::default());

    let receipts = store.load_receipts();
    let interrupted: Vec<&Receipt> = receipts
        .iter()
        .filter(|r| r.outcome == "interrupted")
        .collect();
    assert_eq!(
        interrupted.len(),
        1,
        "the killed attempt is recorded exactly once: {receipts:?}"
    );
    assert_eq!(interrupted[0].task, "A", "the receipt names the task");
    assert_eq!(
        interrupted[0].attempt, 3,
        "the receipt names the dispatched attempt number"
    );
    assert_eq!(
        interrupted[0].wall_clock_s, 0.0,
        "the duration is honestly unknown, never invented"
    );
    let err = interrupted[0].error.as_deref().unwrap_or_default();
    assert!(
        err.contains("unknown"),
        "the reason says the duration is unknown: {err:?}"
    );

    // (b) Attribute an interrupted receipt to the real worker w1 directly
    // (heal cannot know the dead attempt's worker — it is not persisted) so
    // the trust exclusion is genuinely exercised, not just trivially true.
    store
        .append_receipt(&receipt("C", 1, "w1", "interrupted", 999))
        .unwrap();

    let after = run::cost(&f.cfg, &f.st, &CostFilter::default());
    assert!(
        after.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "2/3", 0.67, "0.0", "-"
        )),
        "interrupted receipts stay out of WINS/TOTAL and MEAN_S (would be 2/4):\n{after}"
    );
    assert!(
        !after.contains("2/4"),
        "the interrupted attempt must not enter the trust denominator:\n{after}"
    );
    assert!(
        after.contains("INTERRUPTED"),
        "the report shows interrupted attempts distinctly:\n{after}"
    );
}

/// The heal writes the placeholder `unknown` for an attempt whose worker was
/// never persisted. That is agentflow admitting ignorance, NOT a worker that
/// went missing from the config, so the cost report must not footnote it as
/// one — the INTERRUPTED line already accounts for the attempt. A worker that
/// genuinely is gone from the config must still be footnoted.
// spec: cli/cost-report#the-interrupted-placeholder-is-not-a-missing-worker
// spec: cli/cost-report#receipts-naming-a-worker-absent-from-the-config-are-footnoted
// spec: cli/cost-report#interrupted-attempts-are-reported-distinctly
#[test]
fn the_interrupted_placeholder_worker_is_not_footnoted_as_missing() {
    let f = fixture(&tasks_json(), &worker_json(1));
    let store = Store::new(f.st.state_dir.clone());
    store
        .append_receipt(&receipt("A", 1, run::UNKNOWN_WORKER, "interrupted", 1))
        .unwrap();

    let out = run::cost(&f.cfg, &f.st, &CostFilter::default());
    assert!(
        out.contains("INTERRUPTED:"),
        "the attempt is still accounted for:\n{out}"
    );
    assert!(
        !out.contains("note:"),
        "the placeholder is not a worker that went missing:\n{out}"
    );

    // A worker that really is absent from the config still gets the note —
    // and the placeholder is never mixed into it.
    store
        .append_receipt(&receipt("A", 2, "ghost", "merged", 2))
        .unwrap();
    let out = run::cost(&f.cfg, &f.st, &CostFilter::default());
    let note = out
        .lines()
        .find(|l| l.starts_with("note:"))
        .unwrap_or_else(|| panic!("a note for the absent worker:\n{out}"));
    assert!(note.contains("ghost"), "the real stranger is named: {note}");
    assert!(
        !note.contains(run::UNKNOWN_WORKER),
        "the placeholder must never be named as missing: {note}"
    );
    assert_eq!(
        out.lines().filter(|l| l.starts_with("note:")).count(),
        1,
        "exactly one note line:\n{out}"
    );
}

/// The predicate is the single source of truth for the rule: only `merged`
/// and `failed` are verdicts on the worker.
// spec: state/cost-receipts#interrupted-attempts-are-recorded-as-non-verdicts
#[test]
fn interrupted_outcome_is_not_a_worker_verdict() {
    assert!(receipt("A", 1, "w1", "merged", 1).counts_as_verdict());
    assert!(receipt("A", 1, "w1", "failed", 1).counts_as_verdict());
    assert!(!receipt("A", 1, "w1", "interrupted", 1).counts_as_verdict());
    // A recovery is bookkeeping, not a fresh agent run: no verdict either.
    assert!(!receipt("A", 1, "w1", "recovered", 1).counts_as_verdict());
}

/// Dispatch persists the attempt's identity (`attempt_worker`,
/// `attempt_started_ts`) before the agent spawns, so a heal can tell the
/// truth: the receipt NAMES the worker and its configured model, carries a
/// wall-clock at least the time since dispatch (an upper bound — the exit
/// time is unknowable), says so in `error`, and STILL is not a verdict:
/// a measured duration must not move `WINS/TOTAL`, and the now-named
/// worker must not be footnoted as missing from the config.
// spec: state/cost-receipts#a-healed-receipt-names-the-worker-and-an-upper-bound-duration
#[test]
fn the_healed_receipt_names_the_worker_and_an_upper_bound_duration() {
    // max_attempts 1 with both interruption credits already spent (see the
    // fixture below): the ceiling is 1 + BUDGET_CREDIT_MAX = 3, so the counted
    // attempt reaches it and the task goes terminal — the "exhausted budget"
    // these tests assert.
    let f = fixture(&tasks_json(), &worker_json(1));
    let store = Store::new(f.st.state_dir.clone());

    // A known track record for w1 on a DIFFERENT task: 2 merged, 1 failed →
    // trust 2/3. The healed attempt naming w1 must NOT enter it (2/4).
    for (attempt, outcome, ts) in [(1u32, "merged", 1u64), (2, "failed", 2)] {
        store
            .append_receipt(&receipt("B", attempt, "w1", outcome, ts))
            .unwrap();
    }
    store
        .append_receipt(&receipt("B", 3, "w1", "merged", 3))
        .unwrap();

    // A killed orchestrator's mid-attempt state, WITH the identity dispatch
    // persisted: the worker it chose (w1) and the moment it started — 10s
    // ago. `attempts: 2` means the running attempt is the third and final
    // one, so the heal goes terminal and dispatches nothing.
    const OFFSET_S: u64 = 10;
    let mut status = HashMap::new();
    status.insert(
        "A".to_string(),
        TaskStatus {
            // Both interruption credits already earned and spent, so the
            // ceiling is max_attempts + BUDGET_CREDIT_MAX. The fixture's
            // worker_json sets max_attempts to 0 for this reason: with the
            // credits spent, even the counted attempt is past the ceiling and
            // the task goes terminal — which is what these tests assert.
            budget_credit: agentflow::state::BUDGET_CREDIT_MAX,
            interruptions: agentflow::state::INTERRUPTION_CREDIT_MAX,
            state: TaskState::Running,
            attempts: 2,
            last_error: None,
            phase: Some(AttemptPhase::Spawned),
            attempt_started_ts: Some(agentflow::state::now_ts() - OFFSET_S),
            attempt_worker: Some("w1".to_string()),
            dispatched_attempt: None,
            hint: None,
            hint_budget: None,
            cascade_top: false,
            base_branch: None,
        },
    );
    store.save(&status).unwrap();

    let _ = run::run_loop(&f.cfg, &f.st, &RunOptions::default());

    let receipts = store.load_receipts();
    let interrupted: Vec<&Receipt> = receipts
        .iter()
        .filter(|r| r.outcome == "interrupted")
        .collect();
    assert_eq!(
        interrupted.len(),
        1,
        "the killed attempt is recorded exactly once: {receipts:?}"
    );
    assert_eq!(interrupted[0].worker, "w1", "the persisted worker is named");
    assert_eq!(
        interrupted[0].model, "gpt-4o",
        "the configured worker's model is named"
    );
    assert!(
        interrupted[0].wall_clock_s >= OFFSET_S as f64,
        "the duration is at least the elapsed offset, not 0.0: {}",
        interrupted[0].wall_clock_s
    );
    let err = interrupted[0].error.as_deref().unwrap_or_default();
    assert!(
        err.contains("upper bound"),
        "the reason says the duration is an upper bound: {err:?}"
    );
    assert!(!interrupted[0].counts_as_verdict());

    // The measured duration did not buy the worker a verdict, and the
    // now-named worker is not footnoted as absent from the config.
    let after = run::cost(&f.cfg, &f.st, &CostFilter::default());
    assert!(
        after.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "2/3", 0.67, "0.0", "-"
        )),
        "a measured duration is still not a verdict (would be 2/4; MEAN_S stays over the 0.0s verdicts):\n{after}"
    );
    assert!(
        !after.contains("2/4"),
        "trust denominator unchanged:\n{after}"
    );
    assert!(
        after.contains("INTERRUPTED"),
        "still reported distinctly:\n{after}"
    );
    assert!(
        !after.contains("note:"),
        "w1 is in the config — never footnoted as missing:\n{after}"
    );
}

/// A state file without the identity fields (written before this change, or
/// a crash before the first dispatch save) heals exactly as before: the
/// placeholder worker, an honest 0.0s, and the original error text.
// spec: state/cost-receipts#a-state-without-attempt-identity-heals-with-the-placeholder
#[test]
fn a_state_without_attempt_identity_heals_as_before() {
    // max_attempts 1 with both interruption credits already spent (see the
    // fixture below): the ceiling is 1 + BUDGET_CREDIT_MAX = 3, so the counted
    // attempt reaches it and the task goes terminal — the "exhausted budget"
    // these tests assert.
    let f = fixture(&tasks_json(), &worker_json(1));
    let store = Store::new(f.st.state_dir.clone());

    let mut status = HashMap::new();
    status.insert(
        "A".to_string(),
        TaskStatus {
            // Both interruption credits already earned and spent, so the
            // ceiling is max_attempts + BUDGET_CREDIT_MAX. The fixture's
            // worker_json sets max_attempts to 0 for this reason: with the
            // credits spent, even the counted attempt is past the ceiling and
            // the task goes terminal — which is what these tests assert.
            budget_credit: agentflow::state::BUDGET_CREDIT_MAX,
            interruptions: agentflow::state::INTERRUPTION_CREDIT_MAX,
            state: TaskState::Running,
            attempts: 2,
            last_error: None,
            phase: Some(AttemptPhase::Spawned),
            attempt_started_ts: None,
            attempt_worker: None,
            dispatched_attempt: None,
            hint: None,
            hint_budget: None,
            cascade_top: false,
            base_branch: None,
        },
    );
    store.save(&status).unwrap();

    let _ = run::run_loop(&f.cfg, &f.st, &RunOptions::default());

    let receipts = store.load_receipts();
    let interrupted: Vec<&Receipt> = receipts
        .iter()
        .filter(|r| r.outcome == "interrupted")
        .collect();
    assert_eq!(
        interrupted.len(),
        1,
        "exactly one lost attempt: {receipts:?}"
    );
    assert_eq!(
        interrupted[0].worker,
        run::UNKNOWN_WORKER,
        "no persisted worker → the placeholder"
    );
    assert_eq!(
        interrupted[0].model,
        run::UNKNOWN_WORKER,
        "no persisted worker → no model claimed"
    );
    assert_eq!(
        interrupted[0].wall_clock_s, 0.0,
        "no persisted start → the honest zero"
    );
    assert_eq!(
        interrupted[0].error.as_deref(),
        Some("orchestrator exited mid-attempt; attempt duration unknown"),
        "the original error text, exactly"
    );
}

// --- r17-attempt-counted-at-dispatch -------------------------------------
//
// The bluespice-r17 finding `interrupted:BS-VENDOR`: af died mid-attempt, six
// times in a row, and every one of those attempts was only counted by the NEXT
// run — the crashed run left behind a ledger that looked unspent. Fix: the run
// that STARTS an attempt counts it, in the same save that marks the task
// `running` (before the agent spawns), and journals the number in
// `dispatched_attempt`; reap and the startup heal count an attempt only when
// that marker is absent (a state file from before the change).

/// A worker whose agent blocks until the test lifts it by creating `release`
/// — so the attempt is observably IN FLIGHT, with nothing reaped yet. The
/// `command` template path runs through the platform shell with the inherited
/// environment (see `execute::command_argv`), so no stub knobs have to ride
/// the sandbox allowlist. `exit 3` keeps the attempt a plain agent failure.
fn blocking_worker_json(max_attempts: u32, release: &Path) -> String {
    let p = release.to_string_lossy().replace('\\', "\\\\");
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                            "enabled": true, "cli": "sh",
                            "command": "test -f {{prompt}}; while [ ! -e '{p}' ]; do sleep 0.05; done; exit 3" }} ] }}"#
    )
}

/// The finding, reproduced on the live path: WHILE the attempt is in flight —
/// no verdict reported, nothing reaped — the persisted ledger already burned
/// it. Before this fix the running entry sat at `attempts: 0`, so a process
/// that died there looked like it had spent nothing and the retry budget was
/// only debited by whoever came next.
#[test]
fn the_run_that_starts_an_attempt_is_the_run_that_counts_it() {
    let mut f = fixture(
        &tasks_json(),
        &blocking_worker_json(1, Path::new("/never/exists")),
    );
    // The agent is deliberately slow; do not let the orchestrator time it out
    // while the test inspects the state it just persisted.
    f.st.agent_timeout_s = 120;
    let release = f.dir.join("release");
    f.cfg = {
        let workers = blocking_worker_json(1, &release);
        std::fs::write(f.st.workers_file.clone(), &workers).unwrap();
        config::load(&f.st.tasks_file, &f.st.workers_file).expect("blocking worker config loads")
    };

    let store = Store::new(f.st.state_dir.clone());
    let cfg = f.cfg.clone();
    let st = f.st.clone();
    let (tx, rx) = std::sync::mpsc::channel::<i32>();
    std::thread::spawn(move || {
        let code = run::run_loop(&cfg, &st, &RunOptions::default());
        let _ = tx.send(code);
    });

    // Catch the attempt in flight: persisted `running`, agent still blocked.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut in_flight = None;
    while std::time::Instant::now() < deadline {
        let m = store.load();
        if let Some(s) = m.get("A") {
            if s.state == TaskState::Running {
                in_flight = Some(s.clone());
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let s = in_flight.expect("the attempt is observable in the running state");
    assert_eq!(
        s.attempts, 1,
        "the started attempt is ALREADY counted while it is in flight — the \
         crashed run must not leave the burn to the next one: {s:?}"
    );
    assert_eq!(
        s.dispatched_attempt,
        Some(1),
        "the count names the attempt dispatch started"
    );
    assert!(
        store.load_receipts().is_empty(),
        "no verdict yet — the attempt has not finished"
    );

    // Lift the block and let the run finish: the attempt is counted EXACTLY
    // once — reap does not debit the same started attempt a second time.
    std::fs::write(&release, b"go").unwrap();
    let code = rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("run completed");
    assert_eq!(
        code, 2,
        "max_attempts=1 and one failed attempt → no budget left"
    );

    let after = store.load();
    let s = &after["A"];
    assert_eq!(s.state, TaskState::Failed, "the budget is spent");
    assert_eq!(
        s.attempts, 1,
        "one started attempt, counted once (dispatch counted it, reap only \
         observed its end): {s:?}"
    );
    assert_eq!(
        s.dispatched_attempt, None,
        "the journal entry is consumed with the attempt"
    );
    let receipts = store.load_receipts();
    let mine: Vec<&Receipt> = receipts.iter().filter(|r| r.task == "A").collect();
    assert_eq!(mine.len(), 1, "exactly one receipt for the one attempt");
    assert_eq!(mine[0].attempt, 1, "under the number dispatch started");
    assert_eq!(mine[0].outcome, "failed", "its verdict is its own");
    assert!(
        !receipts.iter().any(|r| r.outcome == "interrupted"),
        "a run that saw its attempt's end records no lost attempt: {receipts:?}"
    );
}

/// The next run's side of the same coin: a state file as the FIXED dispatch
/// persists it — attempt 1 counted, marker present — heals to the lost
/// attempt's receipt WITHOUT counting it again, and the attempt numbers stay
/// monotonic into the retry (1 interrupted, 2 merged). Under the old
/// bookkeeping the heal incremented first, so the ledger showed the lost
/// attempt as 2 and the retry as 3: the same started attempt paid for twice.
///
/// The state is seeded as raw JSON, because that is what a killed orchestrator
/// leaves on disk.
#[test]
fn the_next_run_does_not_count_an_already_counted_attempt_again() {
    let f = fixture(&tasks_json(), &worker_json(3));
    let store = Store::new(f.st.state_dir.clone());
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "running", "attempts": 1, "last_error": null,
                  "phase": "spawned", "attempt_worker": "w1",
                  "dispatched_attempt": 1 } }"#,
    )
    .unwrap();

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "the healed task is retried and merges (budget 1/3 spent)"
    );

    let receipts = store.load_receipts();
    let interrupted: Vec<&Receipt> = receipts
        .iter()
        .filter(|r| r.outcome == "interrupted")
        .collect();
    assert_eq!(interrupted.len(), 1, "exactly one lost attempt");
    assert_eq!(
        interrupted[0].attempt, 1,
        "the lost attempt keeps the number its dispatch counted — not the \
         heal's bump on top of it"
    );
    let merged: Vec<&Receipt> = receipts.iter().filter(|r| r.outcome == "merged").collect();
    assert_eq!(merged.len(), 1, "the retry merged");
    assert_eq!(
        merged[0].attempt, 2,
        "the retry is the NEXT attempt, not the third"
    );

    let st = store.load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(
        st["A"].attempts, 2,
        "exactly two started attempts: the interrupted one and the merged one"
    );
}

// --- GH12-CONTINUATION ------------------------------------------------
//
// GitHub #12 (spec: lifecycle/turn-cap-continuation-attempt,
// lifecycle/interrupted-work-is-kept-and-resumed): a turn-cap continuation —
// or ANY fresh attempt when a newer archived branch exists — must start in a
// worktree SEEDED from the newest archived branch, not at main with zero
// commits where the kept wip is only findable by listing branches. And the
// pre-dispatch reuse path must not spend a full gate on an archive KNOWN to
// be incomplete (turn cap / timeout with uncommitted files): it goes straight
// to the seeded continuation instead.

/// A worker whose `command` proves which tree the attempt was cut from: it
/// writes `seeded` when the archived wip file (`src/lib.rs`) is already in
/// the worktree, `missing` otherwise, commits the marker and exits 0.
fn seeded_worker_json(max_attempts: u32) -> String {
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                            "enabled": true, "cli": "sh",
                            "command": "if [ -f src/lib.rs ]; then echo seeded > SEEDED.txt; else echo missing > SEEDED.txt; fi; git add SEEDED.txt && git commit -q -m marker" }} ] }}"#
    )
}

/// Simulate a previous INCOMPLETE attempt's preserved work: a wip commit on
/// `tf/<id>` archived under `<prefix>/<id>-rejected-…`, with the attempt
/// branch itself deleted — exactly the state a turn-cap/timeout death with
/// UNCOMMITTED files leaves after `preserve_work` committed the dirty edits
/// under its "work preserved before cleanup" marker and cleanup removed the
/// attempt branch, so the next attempt is a FRESH one (`create`, not a
/// gate-only attach) and pre-dispatch reuse knows the archive is incomplete.
/// Returns the archived branch's full name.
fn archive_wip(f: &Fixture, id: &str, prefix: &str) -> String {
    let branch = format!("{prefix}/{id}");
    git(&f.st.repo_dir, &["checkout", "-b", &branch]);
    std::fs::create_dir_all(f.st.repo_dir.join("src")).unwrap();
    std::fs::write(f.st.repo_dir.join("src/lib.rs"), "wip\n").unwrap();
    git(&f.st.repo_dir, &["add", "."]);
    git(
        &f.st.repo_dir,
        &[
            "commit",
            "-m",
            &format!("af: {id} attempt 1 — work preserved before cleanup"),
        ],
    );
    let name =
        worktree::archive_branch(&f.st.repo_dir, &branch, Some(1), agentflow::state::now_ts())
            .expect("the wip commit is archivable");
    git(&f.st.repo_dir, &["checkout", "main"]);
    git(&f.st.repo_dir, &["branch", "-D", &branch]);
    name
}

/// State as a turn-cap death with preserved work leaves it: one counted
/// attempt, a native (never gate-verified) failure naming the preserved
/// archive in `last_error`, ready for a fresh retry.
fn state_after_incomplete_attempt(archive: &str) -> HashMap<String, TaskStatus> {
    let mut status = HashMap::new();
    let s = TaskStatus {
        attempts: 1,
        last_error: Some(format!(
            "harness: turn cap 3 reached; work kept on branch {archive}"
        )),
        ..TaskStatus::default()
    };
    status.insert("A".to_string(), s);
    status
}

/// A fresh attempt after an INCOMPLETE attempt (turn cap with UNCOMMITTED
/// files, preserved under the "work preserved before cleanup" marker): the
/// pre-dispatch reuse must NOT spend a full gate on the incomplete archive —
/// it goes straight to the seeded continuation — and the attempt's worktree
/// must be CUT at the newest archived branch, so the paid wip is physically
/// present instead of only findable by listing branches. The archive stays
/// until the attempt succeeds.
#[test]
fn a_fresh_attempt_after_an_incomplete_archive_is_seeded_from_it() {
    let f = fixture(&tasks_json(), &seeded_worker_json(2));
    let archive = archive_wip(&f, "A", "tf");

    let store = Store::new(f.st.state_dir.clone());
    store
        .save(&state_after_incomplete_attempt(&archive))
        .unwrap();

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "the seeded retry completes"
    );

    // The seed half: the agent found its own earlier wip ALREADY in the tree,
    // exactly as a continuation or fresh retry must.
    let marker = std::fs::read_to_string(f.st.repo_dir.join("SEEDED.txt")).unwrap();
    assert_eq!(
        marker.trim(),
        "seeded",
        "the fresh attempt's worktree was cut from the archived branch, not from main"
    );
    assert!(
        f.st.repo_dir.join("src/lib.rs").exists(),
        "the archived wip reached the base through the retry"
    );
    // The archive half (GitHub #12: "archive stays until the attempt
    // succeeds"): seeding cut a fresh `tf/A` from the archive, it did not
    // consume the archive itself.
    assert!(
        worktree::branch_exists(&f.st.repo_dir, &archive),
        "the archive survives until the attempt succeeds"
    );

    // The prompt half: the retry prompt names the archived branch and tells
    // the agent the work is already present (seeded), never to re-derive it.
    let prompt = std::fs::read_to_string(f.st.state_dir.join("prompts/A.md")).unwrap();
    assert!(
        prompt.contains(&archive),
        "the retry prompt names the archived branch: {prompt}"
    );
    assert!(
        prompt.contains("Work already in your worktree") && prompt.contains("Continue from it"),
        "a seeded attempt is told the work is already present: {prompt}"
    );

    // And the pre-dispatch reuse did NOT re-run a full gate on the incomplete
    // archive — the run-state carried a native turn-cap `last_error`, and no
    // `reuse rejected`/`reused` verdict was recorded for it (no receipt, the
    // task went straight to the seeded attempt).
    assert!(
        store.load_receipts().iter().all(|r| r.outcome == "merged"),
        "no pre-dispatch reuse verdict was spent on the incomplete archive: {:?}",
        store.load_receipts()
    );
}

/// The unseeded fallback (an archive exists but the task's CURRENT scope does
/// not cover its changed paths): the retry prompt must NAME the archived
/// branch AND give the restore instruction, so the agent restores it by hand
/// instead of starting from scratch.
#[test]
fn an_unseeded_archive_is_named_with_a_restore_instruction() {
    let f = fixture(
        // The scope covers only the marker the agent writes — NOT the
        // archived `src/lib.rs` — so seeding is refused on scope.
        r#"{ "tasks": [ {"id":"A","title":"do the thing","accept":"true",
                          "scope":["SEEDED.txt"]} ] }"#,
        &seeded_worker_json(2),
    );
    let archive = archive_wip(&f, "A", "tf");

    let store = Store::new(f.st.state_dir.clone());
    store
        .save(&state_after_incomplete_attempt(&archive))
        .unwrap();

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "the unseeded retry still completes"
    );

    // Out of scope ⇒ not seeded: the worktree started from main, so the
    // agent saw the archived file missing.
    let marker = std::fs::read_to_string(f.st.repo_dir.join("SEEDED.txt")).unwrap();
    assert_eq!(
        marker.trim(),
        "missing",
        "an out-of-scope archive is never seeded into the worktree"
    );

    // But the prompt names the archive and tells the agent to restore it.
    let prompt = std::fs::read_to_string(f.st.state_dir.join("prompts/A.md")).unwrap();
    assert!(
        prompt.contains(&archive),
        "the unseeded retry prompt names the archived branch: {prompt}"
    );
    assert!(
        prompt.contains("Work kept from a previous attempt")
            && prompt.contains("Restore it before continuing"),
        "an unseeded archive comes with a restore instruction: {prompt}"
    );
}
