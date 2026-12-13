//! Journal (effect sandwich) tests: an attempt's phase boundaries are
//! persisted (commit intent → perform effect → commit outcome, pi-durable)
//! so a crashed orchestrator resumes WITHOUT re-running the expensive,
//! non-replayable agent step.
//!
//! Same substrate as tests/e2e.rs (scratch git repo + `example_agent`):
//! no network, no LLM. Mutates process-global env vars used by
//! example_agent, so the tests share one mutex and run serialized.

use agentflow::config::{self, Settings, TaskState};
use agentflow::run::{self, RunOptions};
use agentflow::state::{AttemptPhase, Store};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ENV_GUARD: Mutex<()> = Mutex::new(());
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

fn commit_count(repo: &Path) -> usize {
    let out = std::process::Command::new("git")
        .args(["rev-list", "--count", "--first-parent", "HEAD"])
        .current_dir(repo)
        .output()
        .expect("git must be available");
    assert!(out.status.success(), "rev-list failed");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

struct Fixture {
    #[allow(dead_code)] // kept for debugging failed assertions
    dir: PathBuf,
    repo: PathBuf,
    cfg: config::Config,
    st: Settings,
}

impl Drop for Fixture {
    /// Remove the fixture's scratch tree when the test ends — INCLUDING on a
    /// panicked assertion, which is the case that used to leak. The gate host
    /// runs out of inodes when these accumulate (636k of its 1M tmpfs inodes
    /// were leaked test scratch), so cleanup that only runs on the happy path
    /// is not cleanup. A directory that is already gone is not an error.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tasks_json: &str, workers_json: &str) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The sandbox strips the agent child's env; the example_agent knobs must
    // ride AF_AGENT_ENV_PASSTHROUGH (includes FAKE_AGENT_EXIT, which these
    // tests set to make an accidental agent re-dispatch observable).
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    let dir = std::env::temp_dir().join(format!("af-journal-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    // Identity for commits/merges (inherited by child git processes).
    std::env::set_var("GIT_AUTHOR_NAME", "af test");
    std::env::set_var("GIT_AUTHOR_EMAIL", "af@test");
    std::env::set_var("GIT_COMMITTER_NAME", "af test");
    std::env::set_var("GIT_COMMITTER_EMAIL", "af@test");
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
        max_parallel: 2,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        gate_env: vec![],
        agent_max_turns: 0,
        tasks_file: config_dir.join("tasks.json"),
        workers_file: config_dir.join("workers.json"),
        prompt_file: dir.join("no-template.md"),
        agent_timeout_s: 60,
        agent_stall_s: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };
    Fixture { dir, repo, cfg, st }
}

fn gate_cmd(file: &str) -> String {
    #[cfg(windows)]
    {
        format!("if exist {file} (exit 0) else (exit 1)")
    }
    #[cfg(not(windows))]
    {
        format!("test -f {file}")
    }
}

fn worker_json(max_attempts: u32) -> String {
    // Windows paths contain backslashes — escape them for JSON.
    let agent_escaped = AGENT.replace('\\', "\\\\");
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                            "enabled": true, "cli": "{agent_escaped}" }} ] }}"#
    )
}

/// One task, one attempt, gate wants DONE.txt.
fn one_task_fixture() -> Fixture {
    fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"create done","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    )
}

/// Commit a file on branch `<prefix>/A` (the dead attempt's durable work),
/// then return the main checkout to its base branch.
fn seed_attempt_branch(f: &Fixture, branch: &str, file: &str, content: &str) {
    git(&f.repo, &["checkout", "-b", branch]);
    std::fs::write(f.repo.join(file), content).unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "dead attempt: agent work"]);
    git(&f.repo, &["checkout", "main"]);
}

/// Crash residue: `run-state.json` with task A stuck at `running` and the
/// journal at `phase`.
fn seed_running_state(f: &Fixture, phase: &str) {
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        format!(r#"{{ "A": {{ "state": "running", "attempts": 1, "last_error": null, "phase": "{phase}" }} }}"#),
    )
    .unwrap();
}

/// A successful attempt leaves a journal: the persisted TaskStatus shows the
/// attempt reached at least AgentDone (and the task is Done).
// spec: state/attempt-phase-journal
// spec: state/attempt-phase-journal#phase-boundaries-persist-at-every-step
#[test]
fn journal_records_phase_after_successful_attempt() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = one_task_fixture();
    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "run should exit 0 (all done)"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(
        matches!(
            st["A"].phase,
            Some(AttemptPhase::AgentDone) | Some(AttemptPhase::GatePassed)
        ),
        "journal must show the attempt reached at least AgentDone, got {:?}",
        st["A"].phase
    );
}

/// THE gate test: a crash after the agent finished must resume by re-running
/// only the gate + merge — the agent itself is never re-invoked. Proof:
/// FAKE_AGENT_EXIT=7 makes ANY agent invocation fail the attempt (max_attempts
/// is 1, so an accidental re-dispatch ends the run in exit 2 / Failed), yet
/// the resumed run exits 0 with the branch's work merged to main.
// spec: state/resume-and-self-heal
// spec: state/attempt-phase-journal#crash-after-agent-done-resumes-at-the-gate
#[test]
fn resume_from_agent_done_skips_agent() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // FAKE_AGENT_EXIT rides the fixture's AF_AGENT_ENV_PASSTHROUGH into the
    // sandboxed agent child.
    let f = one_task_fixture();
    seed_attempt_branch(&f, "tf/A", "DONE.txt", "work from the dead attempt\n");
    seed_running_state(&f, "agent_done");

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "resume must complete the task without the agent"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(
        f.repo.join("DONE.txt").exists(),
        "gate re-ran on the branch and the merge landed on main"
    );
    assert!(
        !f.st.worktree_root.join("A").exists(),
        "resume worktree cleaned up"
    );
    assert!(
        Store::new(f.st.state_dir.clone())
            .load_receipts()
            .is_empty(),
        "no receipts — execute_task (and thus the agent) never ran"
    );
}

/// GatePassed resume: only the merge re-runs — exactly one new commit (the
/// merge), even though the agent would fail the attempt if invoked.
// spec: state/attempt-phase-journal#crash-after-gate-passed-merges-only
#[test]
fn resume_from_gate_passed_merges_only() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = one_task_fixture();
    seed_attempt_branch(&f, "tf/A", "DONE.txt", "work from the dead attempt\n");
    seed_running_state(&f, "gate_passed");

    let before = commit_count(&f.repo);
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(f.repo.join("DONE.txt").exists(), "branch merged to main");
    assert_eq!(
        commit_count(&f.repo),
        before + 1,
        "exactly one new first-parent commit on main: the resume merge \
         (no agent, no gate commit)"
    );
}

/// MergeOnly resume is idempotent when the merge already landed: the crash
/// happened after the merge (and its cleanup deleted the branch) but before
/// Done was persisted — record merged, no second merge commit.
// spec: state/status-persistence
// spec: state/status-persistence#crash-between-gate-and-merge-recording
#[test]
fn merge_only_resume_is_idempotent_when_already_merged() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = one_task_fixture();
    seed_attempt_branch(&f, "tf/A", "DONE.txt", "merged work\n");
    // The dead attempt got as far as merging (af's merge message format),
    // then its cleanup deleted the branch before Done was persisted.
    git(
        &f.repo,
        &["merge", "--no-ff", "tf/A", "-m", "af: A — create done"],
    );
    git(&f.repo, &["branch", "-D", "tf/A"]);
    seed_running_state(&f, "gate_passed");

    let before = commit_count(&f.repo);
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(f.repo.join("DONE.txt").exists());
    assert_eq!(
        commit_count(&f.repo),
        before,
        "already merged → record merged without a second merge"
    );
}

/// Crash between merge and done, `ready` variant: the merge commit is on the
/// base but the `done` was never persisted, so the run-state still says
/// `ready`. The pre-dispatch already-landed check heals the task WITHOUT an
/// agent, gate, receipt or spent attempt (FAKE_AGENT_EXIT=7 makes any
/// accidental agent dispatch fail the run).
// spec: state/status-persistence#crash-between-gate-and-merge-recording
// spec: lifecycle/a-task-already-landed-on-the-base-is-done-without-an-agent#crash-between-merge-and-done-is-healed-without-an-agent
#[test]
fn crash_between_merge_and_done_is_healed_without_an_agent() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // max_attempts 3: the dead attempt was counted (attempts: 1), so the
    // task must still be dispatchable for the heal to reach it.
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"create done","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(3),
    );
    // The dead attempt got as far as merging (af's merge message format),
    // then its cleanup deleted the branch before Done was persisted — and
    // the run-state says `ready`, not `running` (the heal must come from the
    // DISPATCH path, not the stale-running resume).
    seed_attempt_branch(&f, "tf/A", "DONE.txt", "merged work\n");
    git(
        &f.repo,
        &["merge", "--no-ff", "tf/A", "-m", "af: A — create done"],
    );
    git(&f.repo, &["branch", "-D", "tf/A"]);
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "ready", "attempts": 1, "last_error": null } }"#,
    )
    .unwrap();

    let before = commit_count(&f.repo);
    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "the crash residue is healed without an agent"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(st["A"].last_error.is_none());
    assert_eq!(st["A"].attempts, 1, "the heal spends no attempt");
    assert!(
        Store::new(f.st.state_dir.clone())
            .load_receipts()
            .is_empty(),
        "no receipt — no agent, no gate ran"
    );
    assert!(f.repo.join("DONE.txt").exists(), "the work is in the base");
    assert_eq!(
        commit_count(&f.repo),
        before,
        "already merged → no second merge commit"
    );

    std::env::remove_var("FAKE_AGENT_EXIT");
}

/// The journal's serialization half of `phase boundaries persist at every
/// step` (state spec): the persisted status file spells the phase in
/// `snake_case` (`"agent_done"`, `"gate_passed"`) — the exact format the
/// resume path parses back — and the value survives a save/load round-trip.
// spec: state/attempt-phase-journal#phase-boundaries-persist-at-every-step
#[test]
fn phase_serializes_snake_case_in_persisted_state() {
    use agentflow::config::TaskState as TS;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("af-journal-ser-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::new(dir.clone());
    let mut m: HashMap<String, agentflow::state::TaskStatus> = HashMap::new();
    m.insert(
        "A".to_string(),
        agentflow::state::TaskStatus {
            budget_credit: 0,
            interruptions: 0,
            state: TS::Running,
            attempts: 1,
            last_error: None,
            phase: Some(AttemptPhase::AgentDone),
            attempt_started_ts: None,
            attempt_worker: None,
            dispatched_attempt: None,
            hint: None,
            hint_budget: None,
            cascade_top: false,
            base_branch: None,
        },
    );
    store.save(&m).expect("save journaled state");

    let raw = std::fs::read_to_string(store.status_file()).unwrap();
    assert!(
        raw.contains("\"agent_done\""),
        "phase must serialize snake_case: {raw}"
    );
    assert_eq!(store.load()["A"].phase, Some(AttemptPhase::AgentDone));

    // Same for the later boundary.
    m.insert(
        "A".to_string(),
        agentflow::state::TaskStatus {
            phase: Some(AttemptPhase::GatePassed),
            ..m["A"].clone()
        },
    );
    store.save(&m).unwrap();
    let raw = std::fs::read_to_string(store.status_file()).unwrap();
    assert!(
        raw.contains("\"gate_passed\""),
        "gate boundary serializes snake_case: {raw}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Crash residue for a PARKED attempt: the gate passed but the merge was
/// refused (non-conflict), so the run died while parked. The phase carries
/// the park payload — the spend and provenance the eventual `merged`
/// receipt needs.
fn seed_parked_state(f: &Fixture) {
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "running", "attempts": 1, "dispatched_attempt": null,
                    "last_error": "waiting: merge blocked (merge target is dirty (notes.txt); commit or stash before af merges)",
                    "phase": { "merge_blocked": {
                        "worker": "w1", "model": "gpt-4o",
                        "tokens": 1234, "turns": 3,
                        "prompt_tokens": 900, "completion_tokens": 334,
                        "cost_micros": 4200, "wall_clock_s": 12.5,
                        "base_commit": "abc123def",
                        "gate": { "exit_code": 0, "sha256": "deadbeef", "bytes": 7 },
                        "reason": "merge target is dirty (notes.txt); commit or stash before af merges",
                        "due_ts": 0 } },
                    "base_branch": "main" } }"#,
    )
    .unwrap();
}

/// Crash while merge-blocked resumes MERGE-ONLY: no agent, no gate — and
/// when the merge lands the receipt is complete from the persisted park
/// payload (worker, model, tokens, turns, wall clock, cost, gate proof,
/// merge base), exactly as a first-time merge would have written it.
// spec: state/attempt-phase-journal#crash-while-merge-blocked-retries-only-the-merge
// spec: worktree/a-blocked-merge-parks-the-attempt#crash-while-blocked-resumes-merge-only
// spec: worktree/a-blocked-merge-parks-the-attempt-instead-of-spending-it#crash-while-blocked-resumes-merge-only
#[test]
fn crash_while_merge_blocked_resumes_merge_only() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    // Any agent invocation fails the attempt loudly: a resume that re-ran
    // the agent could never end in exactly one merged receipt.
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = one_task_fixture();
    seed_attempt_branch(&f, "tf/A", "DONE.txt", "work from the parked attempt\n");
    seed_parked_state(&f);

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "the parked merge lands on the restart"
    );
    let st = Store::new(f.st.state_dir.clone());
    assert_eq!(st.load()["A"].state, TaskState::Done);
    assert!(
        f.repo.join("DONE.txt").exists(),
        "the branch merged to main"
    );
    assert!(
        !f.st.worktree_root.join("A").exists(),
        "the landing cleaned the worktree up"
    );
    let receipts = st.load_receipts();
    assert_eq!(
        receipts.len(),
        1,
        "exactly one receipt: the landing merge (no agent re-run, no interrupted marker)"
    );
    let r = &receipts[0];
    assert_eq!(r.outcome, "merged");
    assert_eq!(r.attempt, 1, "the parked attempt is the one that landed");
    assert_eq!(r.worker, "w1", "worker from the persisted park payload");
    assert_eq!(r.model, "gpt-4o", "model from the persisted park payload");
    assert_eq!(r.tokens, Some(1234), "spend survived the restart");
    assert_eq!(r.turns, Some(3));
    assert_eq!(r.prompt_tokens, Some(900));
    assert_eq!(r.completion_tokens, Some(334));
    assert_eq!(r.cost_micros, Some(4_200), "cost survived the restart");
    assert!(
        (r.wall_clock_s - 12.5).abs() < f64::EPSILON,
        "wall clock survived the restart: {}",
        r.wall_clock_s
    );
    assert_eq!(r.base_commit.as_deref(), Some("abc123def"));
    assert_eq!(
        r.gate.as_ref().map(|g| g.sha256.as_str()),
        Some("deadbeef"),
        "the gate proof captured before the park rides the merged receipt"
    );
    assert!(
        r.commit.as_deref().is_some_and(|c| !c.is_empty()),
        "the receipt names the merge commit the resume created"
    );
    assert_eq!(
        st.load()["A"].attempts,
        1,
        "a parked attempt is never counted twice"
    );
}

/// Crash while merge-blocked when the merge is STILL blocked: the restart
/// re-parks (phase `merge_blocked`, `waiting: merge blocked …` in
/// `last_error`) instead of failing the attempt — no receipt, no attempt
/// spent, the attempt branch kept under its own name for the loop's
/// merge-only retries.
// spec: state/attempt-phase-journal#crash-while-merge-blocked-retries-only-the-merge
// spec: worktree/a-blocked-merge-parks-the-attempt#crash-while-blocked-resumes-merge-only
#[test]
fn crash_while_merge_blocked_and_still_blocked_reparks_without_spending() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = one_task_fixture();
    seed_attempt_branch(&f, "tf/A", "DONE.txt", "work from the parked attempt\n");
    seed_parked_state(&f);
    // The checkout is STILL dirty: the same untracked file that blocked the
    // merge in the first place.
    std::fs::write(f.repo.join("notes.txt"), "still dirty\n").unwrap();
    // The seed's due_ts is 0; the restart's heal (and every later loop
    // re-park) refreshes it to now + retry_delay_s. Run the loop on a
    // thread, wait for the FIRST re-park (proof the heal re-parked instead
    // of failing the attempt), then stop the run: a parked task keeps the
    // loop waiting otherwise ("until it succeeds or the run stops").
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    let cfg = f.cfg.clone();
    let st = f.st.clone();
    let handle = std::thread::spawn(move || run::run_loop(&cfg, &st, &RunOptions::default()));
    let store = Store::new(f.st.state_dir.clone());
    let mut reparked_due = 0;
    for _ in 0..600 {
        if let Some(s) = store.load().get("A") {
            if let Some(AttemptPhase::MergeBlocked(p)) = &s.phase {
                if p.due_ts > reparked_due {
                    reparked_due = p.due_ts;
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        reparked_due > 0,
        "the restart re-parked with a fresh due time"
    );
    std::fs::write(f.st.state_dir.join("stop"), "").unwrap();

    assert_eq!(
        handle.join().unwrap(),
        3,
        "the run stops (drained) with the task parked"
    );
    let st = Store::new(f.st.state_dir.clone());
    let s = st.load()["A"].clone();
    assert_eq!(s.state, TaskState::Running, "still parked, not judged");
    let Some(AttemptPhase::MergeBlocked(p)) = &s.phase else {
        panic!("phase must be merge_blocked, got {:?}", s.phase);
    };
    assert!(
        p.reason.contains("merge target is dirty") && p.reason.contains("notes.txt"),
        "the re-park carries the fresh reason: {}",
        p.reason
    );
    let err = s.last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("waiting: merge blocked") && err.contains("notes.txt"),
        "last_error explains the park: {err}"
    );
    assert!(
        st.load_receipts().is_empty(),
        "NO receipt: a re-park is not an interrupted attempt and not a failure"
    );
    assert_eq!(s.attempts, 1, "the re-park spends no attempt");
    let branch = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(branch.status.success(), "the attempt branch is kept");
    assert!(
        !f.repo.join("DONE.txt").exists(),
        "the merge never ran: the work did not land"
    );
}
