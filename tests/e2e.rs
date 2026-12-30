//! E2E tests: full `af run` against a scratch git repository and the
//! bundled `example_agent` binary. No network, no LLM — deterministic CI.
//!
//! These tests mutate process-global env vars used by example_agent, so they
//! share one mutex and run logically serialized.

use agentflow::config::{self, Settings, TaskState};
use agentflow::run::{self, RunOptions};
use agentflow::state::{Receipt, Store, TaskStatus};
use std::io::{Read, Write};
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
    // ride AF_AGENT_ENV_PASSTHROUGH (tests that override it set their own).
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    let dir = std::env::temp_dir().join(format!("af-e2e-{}-{n}", std::process::id()));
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

/// Same worker, dispatched through the `command` shell-template path
/// (GOWORKER parity): `{prompt}` → absolute prompt path, run via the
/// platform shell inside the worktree.
fn worker_json_command(max_attempts: u32) -> String {
    let agent_escaped = AGENT.replace('\\', "\\\\");
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                            "enabled": true, "command": "\"{agent_escaped}\" {{prompt}}" }} ] }}"#
    )
}

/// Write a shell "worker" that first runs the real stub to WRITE AND COMMIT
/// its work, then re-execs the stub with `FAKE_AGENT_HANG_MS` armed so the
/// attempt commits real work and THEN stalls silently. `exec` replaces the
/// shell with the hanging stub, so the watchdog's kill reaches the process it
/// measured (no orphaned grandchild still editing the worktree). The stub's
/// env knobs must ride `AF_AGENT_ENV_PASSTHROUGH` — the agent child's env is
/// stripped otherwise and the test would silently measure nothing.
#[cfg(unix)]
fn work_then_hang_agent(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("work-then-hang.sh");
    let body = format!(
        "#!/bin/sh\n\"{real}\" \"$@\"\nexport FAKE_AGENT_HANG_MS=2000\nexec \"{real}\" \"$@\"\n",
        real = AGENT
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// Every `tf/A-rejected-*` branch in `repo`, sorted. The archived form every
/// preserved failure path uses (`<branch>-rejected-<now>`).
fn archived_refs(repo: &Path) -> Vec<String> {
    let out = std::process::Command::new("git")
        .args(["branch", "--list", "tf/A-rejected-*"])
        .current_dir(repo)
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// The archived branch's committed tree contains `file` with `content`,
/// proving the preserved ref really carries the agent's work.
fn archived_holds(repo: &Path, branch: &str, file: &str, content: &str) {
    let out = std::process::Command::new("git")
        .args(["show", &format!("{branch}:{file}")])
        .current_dir(repo)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "archived branch {branch} must contain {file}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), content);
}

/// Gate exit-0 after agent writes DONE.txt → merged to main, all done.
// spec: lifecycle/execute-pipeline
// spec: lifecycle/execute-pipeline#happy-path
// spec: cli/run-commands
// spec: cli/run-commands#full-run-completes
// spec: scheduling/dependency-dag
// spec: scheduling/dependency-dag#dependency-ordering
// spec: scheduling/deadlock-detection#no-deadlock-while-progress-possible
// spec: lifecycle/prompt-rendering#first-attempt-has-no-history-block
// spec: state/cost-receipts#receipt-appended-per-attempt
// spec: worktree/worktree-lifecycle
// spec: worktree/worktree-lifecycle#create-and-remove
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#a-clean-checkout-dispatches-immediately
#[test]
fn happy_path_dependency_and_merge() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_TOUCH_FROM_MODEL");
    std::env::remove_var("FAKE_AGENT_SLEEP_MS");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"create a","scope":["A.txt"],"accept":"{ga}"}},
                {{"id":"B","title":"follow on","deps":["A"],"scope":["B.txt"],"accept":"{gb}"}}
            ] }}"#,
            ga = gate_cmd("A.txt"),
            gb = gate_cmd("B.txt")
        ),
        &worker_json(1),
    );
    // Give each task its OWN artifact (A.txt / B.txt) so the dependent task B
    // produces a genuine committed change instead of re-creating A's file (a
    // no-change attempt must not reach Done). Ride the sandbox passthrough.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_TOUCH_FROM_MODEL,FAKE_AGENT_TOUCH_FROM_TASK,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    std::env::set_var("FAKE_AGENT_TOUCH_FROM_TASK", "1");
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "run should exit 0 (all done)");

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["B"].state, TaskState::Done);
    // Each task's artifact is merged to main.
    assert!(f.repo.join("A.txt").exists(), "A.txt merged to main");
    assert!(f.repo.join("B.txt").exists(), "B.txt merged to main");
    // No leftover worktree.
    assert!(!f.st.worktree_root.join("A").exists());
    assert!(!f.st.worktree_root.join("B").exists());
    // Receipts were appended (one per merged task), outcome "merged".
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert!(receipts.len() >= 2, "one receipt per merged task");
    assert!(receipts.iter().all(|r| r.outcome == "merged"));
    // First-attempt prompts carry no retry history (ADR-13).
    let prompt = std::fs::read_to_string(f.st.state_dir.join("prompts").join("B.md"))
        .expect("prompt file exists");
    assert!(!prompt.contains("Previous attempts"));
}

/// The attempt branch of a MERGED task is deleted once the merge lands
/// (spec: lifecycle/attempt-branch-deleted-after-merge): the merge commit
/// lives on the base branch and the receipt records its id, so the branch
/// carries no unique provenance — leaving it behind is the campaign's
/// branch-debt pileup.
// spec: lifecycle/attempt-branch-deleted-after-merge
#[test]
fn merged_attempt_branch_is_deleted_after_merge() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_TOUCH_FROM_MODEL");
    std::env::remove_var("FAKE_AGENT_SLEEP_MS");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"create a","scope":["A.txt"],"accept":"{ga}"}}
            ] }}"#,
            ga = gate_cmd("A.txt")
        ),
        &worker_json(1),
    );
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_TOUCH_FROM_MODEL,FAKE_AGENT_TOUCH_FROM_TASK,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    std::env::set_var("FAKE_AGENT_TOUCH_FROM_TASK", "1");
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "run should exit 0 (all done)");
    assert!(f.repo.join("A.txt").exists(), "A.txt merged to main");
    // The attempt branch tf/A is GONE after the merge.
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        !out.status.success(),
        "attempt branch tf/A must be deleted after a successful merge"
    );
    // No provenance lost: the merged receipt records the merge commit.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").expect("A receipt");
    assert_eq!(r.outcome, "merged");
    assert!(
        r.commit.is_some(),
        "receipt records the merge commit on the base branch"
    );
}

/// `af clean --all` over TWO state dirs (one live campaign with A Running,
/// one finished campaign with B Done) removes ONLY the finished campaign's
/// branches — the merged attempt branch and the rejected archive of B —
/// while everything belonging to the running task A survives (QR#1). The
/// dry run names the sweep but changes nothing.
// spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#clean-all-sweeps-finished-campaigns
// spec: lifecycle/attempt-branch-deleted-after-merge
#[test]
fn clean_all_sweeps_finished_campaign_branches_across_state_dirs() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let f = fixture(
        r#"{ "tasks": [ {"id":"A","title":"a","scope":["A.txt"],"accept":"true"} ] }"#,
        &worker_json(1),
    );
    let branch_exists = |branch: &str| {
        let out = std::process::Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(&f.repo)
            .output()
            .expect("git runs");
        out.status.success()
    };
    for b in [
        "tf/A",
        "tf/A-rejected-1-1700000000",
        "tf/B",
        "tf/B-rejected-1-1700000000",
    ] {
        git(&f.repo, &["branch", b]);
    }
    // Sibling state dirs of the fixture's `state` dir: `state-live` marks A
    // Running (a SECOND campaign), `state-fin` records B Done (finished).
    let live = f.dir.join("state-live");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(
        live.join("run-state.json"),
        r#"{"A":{"state":"running","attempts":1}}"#,
    )
    .unwrap();
    let fin = f.dir.join("state-fin");
    std::fs::create_dir_all(&fin).unwrap();
    std::fs::write(
        fin.join("run-state.json"),
        r#"{"B":{"state":"done","attempts":1}}"#,
    )
    .unwrap();
    // Isolate the campaign home so the sweep sees an empty one.
    let xdg = f.dir.join("xdg-state");
    std::fs::create_dir_all(&xdg).unwrap();
    std::env::set_var("XDG_STATE_HOME", &xdg);

    // Dry run: names the finished campaign's branches, deletes nothing.
    assert_eq!(run::clean(&f.cfg, &f.st, true, true), 0);
    for b in [
        "tf/A",
        "tf/A-rejected-1-1700000000",
        "tf/B",
        "tf/B-rejected-1-1700000000",
    ] {
        assert!(branch_exists(b), "dry run must not delete {b}");
    }
    // Real --all: only the finished campaign's branches go.
    assert_eq!(run::clean(&f.cfg, &f.st, false, true), 0);
    assert!(
        !branch_exists("tf/B"),
        "finished campaign's merged attempt branch swept"
    );
    assert!(
        !branch_exists("tf/B-rejected-1-1700000000"),
        "finished campaign's rejected archive swept"
    );
    assert!(
        branch_exists("tf/A"),
        "task Running in the SECOND state dir keeps its branch (QR#1)"
    );
    assert!(
        branch_exists("tf/A-rejected-1-1700000000"),
        "running task's rejected archive kept"
    );
}

/// The `command` shell-template dispatch reaches Done: the agent child is
/// spawned via the platform shell with `{prompt}` substituted, the work
/// merges, the gate passes. (GOWORKER parity — legacy argv dispatch is
/// covered by every other e2e.)
// spec: config/worker-command-template
#[test]
fn happy_path_command_template_dispatch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "A.txt");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"create a","scope":["A.txt"],"accept":"{ga}"}}
            ] }}"#,
            ga = gate_cmd("A.txt")
        ),
        &worker_json_command(1),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "run should exit 0 (all done)");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(f.repo.join("A.txt").exists(), "A.txt merged to main");
    assert!(!f.st.worktree_root.join("A").exists());
}

/// Failed attempts get receipts too — the routing substrate (ADR-12).
// spec: state/cost-receipts
// spec: lifecycle/prompt-rendering
// spec: lifecycle/prompt-rendering#retry-prompt-names-the-earlier-failure
#[test]
fn failed_attempts_get_failed_receipts() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(3),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 3, "one receipt per failed attempt");
    assert!(receipts
        .iter()
        .all(|r| r.outcome == "failed" && r.worker == "w1"));
    // Retry memory (ADR-13): the final (attempt-3) prompt render lists the
    // earlier failures.
    let prompt = std::fs::read_to_string(f.st.state_dir.join("prompts").join("A.md"))
        .expect("prompt file exists");
    assert!(prompt.contains("Previous attempts on this task"));
    assert!(prompt.contains("attempt 1:"));
    assert!(prompt.contains("attempt 2:"));
}

/// Agent exits non-zero → task fails after max_attempts, nothing merged.
// spec: lifecycle/execute-pipeline
// spec: lifecycle/execute-pipeline#agent-failure
// spec: scheduling/deadlock-detection
#[test]
fn agent_failure_fails_task() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"boom","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1), // max_attempts=1 → no retry loop
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "deadlock/failure → exit 2");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert!(!f.repo.join("DONE.txt").exists(), "nothing merged");
}

/// Agent COMMITS its work, then dies on the last request (transport crash —
/// e.g. vllm "Duplicate tool call id", a network blip after completion). The
/// exit code is transport noise, not a work verdict: the committed change
/// must still be judged by the gate and merged. This is the regression the
/// World-Office campaigns kept hitting (each lost attempt cost a manual
/// rejected-branch rescue); before the fix it reported "agent exited
/// NonZero (code 1)" and archived the work instead of merging it.
// spec: lifecycle/execute-pipeline#agent-failure
// spec: lifecycle/execute-pipeline#gate-failure
#[test]
fn committed_work_survives_agent_transport_crash() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::set_var("FAKE_AGENT_EXIT_AFTER_COMMIT", "1");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"commit then crash","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // The stub's knobs ride the sandbox env passthrough; this knob is new,
    // so list it alongside the fixture defaults.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_EXIT_AFTER_COMMIT",
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(
        code, 0,
        "committed work judged + merged despite non-zero exit"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    // The agent's committed file reached main: merged, not archived.
    assert!(f.repo.join("DONE.txt").exists(), "work merged to main");
    // ...and stays there after the merge commit, with no rejected branch left.
    assert!(
        archived_refs(&f.repo).is_empty(),
        "no rejected branch: work merged"
    );
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert!(receipts.iter().any(|r| r.outcome == "merged"));
}

/// Agent succeeds but gate fails → task fails, nothing merged.
// spec: lifecycle/execute-pipeline
// spec: lifecycle/execute-pipeline#gate-failure
#[test]
fn gate_failure_fails_task() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"gate blocks","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("NEVER.txt") // gate demands a file the agent won't create
        ),
        &worker_json(1),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert!(st["A"].last_error.as_deref().unwrap_or("").contains("gate"));
    assert!(!f.repo.join("DONE.txt").exists());
}

/// A CLI worker dies on a transport abort in 5 seconds, commits nothing.
/// Before: the receipt said `agent exited NonZero (code 1)` and
/// `failure_class: "agent"` — the gateway outage lowered the worker's
/// trust and the retry prompt told the next model nothing. This was 160 of
/// 167 "agent" failures in the World-Office port-1000 campaign.
// spec: state/failure-class-on-receipts#a-cli-transport-abort-is-infra
#[test]
fn cli_transport_abort_is_classified_infra_with_the_agents_last_line() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "1");
    std::env::set_var("FAKE_AGENT_EXIT_SILENT", "1");
    std::env::set_var("FAKE_AGENT_OUT", "Request was aborted");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"abort","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_EXIT_SILENT,FAKE_AGENT_OUT,FAKE_AGENT_TOUCH",
    );
    let _ = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts
        .iter()
        .find(|r| r.outcome == "failed")
        .expect("a failed receipt");
    assert_eq!(
        r.error.as_deref(),
        Some("agent exited NonZero (code 1); last output: Request was aborted"),
        "the receipt carries the agent's own diagnosis"
    );
    assert_eq!(
        r.failure_class.as_deref(),
        Some("infra"),
        "a transport abort is not a verdict on the worker"
    );
}

/// A CLI worker that fails for an ordinary, agent-side reason (a missing
/// file it was told to edit) keeps `failure_class: "agent"` — only the
/// transport vocabulary is infra. The diagnosis line still rides the
/// receipt.
// spec: state/failure-class-on-receipts#a-cli-failure-with-an-ordinary-error-is-the-agent-s
#[test]
fn cli_ordinary_error_stays_the_agents_verdict_with_its_last_line() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "1");
    std::env::set_var("FAKE_AGENT_EXIT_SILENT", "1");
    std::env::set_var("FAKE_AGENT_OUT", "Error: file not found: foo.rs");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"ordinary","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_EXIT_SILENT,FAKE_AGENT_OUT,FAKE_AGENT_TOUCH",
    );
    let _ = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts
        .iter()
        .find(|r| r.outcome == "failed")
        .expect("a failed receipt");
    assert_eq!(
        r.error.as_deref(),
        Some("agent exited NonZero (code 1); last output: Error: file not found: foo.rs"),
        "the receipt carries the agent's own diagnosis"
    );
    assert_eq!(
        r.failure_class.as_deref(),
        Some("agent"),
        "an ordinary error is a verdict on the worker, not on the infrastructure"
    );
}

/// Non-zero exit, no commits, no output at all: the receipt names the
/// silent death instead of a bare exit code.
// spec: state/failure-class-on-receipts#a-silent-cli-death-is-named
#[test]
fn cli_silent_death_is_named_on_the_receipt() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "1");
    std::env::set_var("FAKE_AGENT_EXIT_SILENT", "1");
    std::env::set_var("FAKE_AGENT_OUT", "");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"silent","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_EXIT_SILENT,FAKE_AGENT_OUT,FAKE_AGENT_TOUCH",
    );
    let _ = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts
        .iter()
        .find(|r| r.outcome == "failed")
        .expect("a failed receipt");
    let e = r.error.as_deref().unwrap_or("");
    assert!(
        e.starts_with("agent produced no output (exit 1) after "),
        "got: {e}"
    );
    assert_eq!(r.failure_class.as_deref(), Some("infra"));
}

/// A gate-passing attempt must never be lost to the operator's dirty
/// checkout. Before: `git merge` ran, hit "local changes would be
/// overwritten", and the 30-minute run was archived as a rejection (6
/// receipts in the World-Office campaign). Now: dispatch parks until the
/// checkout is clean, then the attempt runs and merges — and the
/// operator's edit is untouched throughout.
// spec: worktree/merge-serialization#dirty-merge-target-never-loses-the-attempt
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#dirty-checkout-parks-dispatch-without-spending-an-attempt
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#dispatch-resumes-when-the-checkout-is-clean
#[test]
fn dirty_merge_target_parks_dispatch_then_resumes_without_losing_the_attempt() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_EXIT_SILENT");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(2),
    );
    // Operator leaves an uncommitted edit in the merge target.
    std::fs::write(f.repo.join("notes.txt"), "operator wip\n").unwrap();
    // One dispatch cycle: the task is parked, not attempted.
    let st = Store::new(f.st.state_dir.clone());
    let _ = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            once: true,
            ..RunOptions::default()
        },
    );
    assert_eq!(
        st.load_receipts().len(),
        0,
        "no receipt: no attempt was spent on a dirty target"
    );
    // Parked — never `failed`, and the persisted status says WHY (so `af
    // status` explains the stall from the state dir alone, not the log).
    assert!(
        !matches!(
            st.load().get("A").map(|s| &s.state),
            Some(TaskState::Failed)
        ),
        "parked, not failed"
    );
    let status_after = st.load();
    let parked = status_after.get("A").expect("parked status is persisted");
    assert_eq!(parked.state, TaskState::Ready);
    let msg = parked.last_error.as_deref().unwrap_or("");
    assert!(
        msg.contains("waiting: merge target dirty") && msg.contains("notes.txt"),
        "status names the stall and the dirty path: {msg}"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("notes.txt")).unwrap(),
        "operator wip\n",
        "af never touches the operator's working tree"
    );
    // Operator commits → dispatch resumes → merges.
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "operator wip"]);
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0);
    assert_eq!(st.load()["A"].state, TaskState::Done);
    assert!(f.repo.join("DONE.txt").exists(), "work merged once clean");
    assert_eq!(st.load_receipts().len(), 1, "exactly one attempt");
}

/// --dry-run changes nothing.
// spec: cli/run-commands
// spec: cli/run-commands#dry-run-changes-nothing
#[test]
fn dry_run_changes_nothing() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    let code = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            dry_run: true,
            ..Default::default()
        },
    );
    assert_eq!(code, 0);
    assert!(!f.st.worktree_root.exists(), "no worktrees created");
    assert!(!f.repo.join("DONE.txt").exists(), "no merge happened");
}

/// Status board is machine-readable as JSON after a run.
#[test]
fn status_json_after_run() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let json = run::status_json(&f.cfg, &f.st);
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(v["A"]["state"], "done");
}

/// Retry: agent always fails, max_attempts=2 → exactly 2 attempts, then Failed.
// spec: scheduling/retry-reuses-verified-agent-work
// spec: scheduling/retry-reuses-verified-agent-work#attempts-are-bounded-by-max-attempts
#[test]
fn retry_runs_up_to_max_attempts() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(2),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert_eq!(st["A"].attempts, 2, "must have retried on a fresh attempt");
}

/// Self-heal: a stale `running` entry from a dead process is reset and run.
/// The seeded state file predates the attempt-phase journal (no `phase`
/// key), so the legacy resume path must re-run the agent from scratch.
// spec: state/resume-and-self-heal
// spec: state/attempt-phase-journal#legacy-state-resumes-by-re-running-the-agent
#[test]
fn self_heals_stale_running_state() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(2),
    );
    // Pre-seed the state file as if a previous process died mid-run. With
    // the interrupted attempt now consuming budget on heal, the seeded
    // entry has spent 1 of 2 attempts — one spare slot lets the re-run
    // complete instead of healing straight to Failed.
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "running", "attempts": 0, "last_error": null } }"#,
    )
    .unwrap();
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(
        st["A"].state,
        TaskState::Done,
        "stale running healed + completed"
    );
    assert!(f.repo.join("DONE.txt").exists());
}

/// --task filter: only the named task runs; out-of-scope work never blocks.
#[test]
fn task_filter_completes_without_running_others() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"run me","scope":["DONE.txt"],"accept":"{g}"}},
                {{"id":"B","title":"not in scope","scope":["DONE.txt"],"accept":"{g}"}}
            ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    let code = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            task_filter: Some("A".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        code, 0,
        "in-scope completion must not hang on out-of-scope B"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(!st.contains_key("B"), "B must not have been dispatched");
}

/// --task naming a task that waits on out-of-scope deps → clean deadlock, no hang.
// spec: scheduling/deadlock-detection
#[test]
fn task_filter_on_dependent_task_deadlocks_cleanly() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"base","scope":["DONE.txt"],"accept":"{g}"}},
                {{"id":"B","title":"depends on A","deps":["A"],"scope":["DONE.txt"],"accept":"{g}"}}
            ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    let code = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            task_filter: Some("B".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        code, 2,
        "B waits on out-of-scope A → deadlock exit, no hang"
    );
}

/// --worker naming no enabled worker fails fast instead of hanging.
#[test]
fn unknown_worker_filter_fails_fast() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    let code = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            worker_filter: Some("nope".into()),
            ..Default::default()
        },
    );
    assert_eq!(code, 2);
    assert!(!f.st.worktree_root.join("A").exists(), "nothing ran");
}

/// Sandbox layer 1: the agent child sees ONLY the dispatched worker's
/// api key (+ passthrough) — not other secrets from the orchestrator env.
/// The same probe also pins the git hygiene pairs every agent child gets.
// spec: sandbox/agent-environment-allowlist
// spec: sandbox/agent-environment-allowlist#foreign-secrets-are-not-leaked
// spec: sandbox/agent-environment-allowlist#passthrough-escape-hatch
// spec: sandbox/git-hygiene-for-agent-children
// spec: sandbox/git-hygiene-for-agent-children#git-hygiene-pairs-present
#[test]
fn agent_env_is_allowlisted() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("AF_TEST_KEY", "keyvalue-123");
    std::env::set_var("AF_TEST_LEAK", "leak-456");
    std::env::set_var("AF_AGENT_ENV_PASSTHROUGH", "AF_TEST_EXTRA");
    std::env::set_var("AF_TEST_EXTRA", "extra-789");
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &format!(
            r#"{{ "workers": [{{"name":"w1","provider":"p","model":"m","api_key_env":"AF_TEST_KEY","cli":"{agent}"}}]}}"#,
            agent = AGENT.replace('\\', "\\\\")
        ),
    );
    let probe = f.dir.join("env.txt");
    std::env::set_var("FAKE_AGENT_ENV", &probe);
    std::env::set_var(
        "FAKE_AGENT_ENV_NAMES",
        "AF_TEST_KEY,AF_TEST_LEAK,AF_TEST_EXTRA,\
         GIT_TERMINAL_PROMPT,GIT_CONFIG_COUNT,GIT_CONFIG_KEY_0,GIT_CONFIG_VALUE_0",
    );
    // The probe vars must ride the passthrough — they are not in the default
    // allowlist (which is exactly the behavior under test).
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "AF_TEST_EXTRA,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let env_txt = std::fs::read_to_string(&probe).unwrap();
    assert!(
        env_txt.contains("AF_TEST_KEY=keyvalue-123"),
        "worker key visible: {env_txt}"
    );
    assert!(
        env_txt.contains("AF_TEST_EXTRA=extra-789"),
        "passthrough visible"
    );
    assert!(
        env_txt.contains("AF_TEST_LEAK=<unset>"),
        "foreign secret stripped: {env_txt}"
    );
    // Git hygiene (sandbox spec): no credential prompts, no stored helpers.
    assert!(
        env_txt.contains("GIT_TERMINAL_PROMPT=0"),
        "terminal prompt disabled: {env_txt}"
    );
    assert!(
        env_txt.contains("GIT_CONFIG_COUNT=1")
            && env_txt.contains("GIT_CONFIG_KEY_0=credential.helper")
            && env_txt.contains("GIT_CONFIG_VALUE_0=\n"),
        "empty credential.helper injected via GIT_CONFIG_*: {env_txt}"
    );
    for k in [
        "AF_TEST_KEY",
        "AF_TEST_LEAK",
        "AF_AGENT_ENV_PASSTHROUGH",
        "AF_TEST_EXTRA",
        "FAKE_AGENT_ENV",
        "FAKE_AGENT_ENV_NAMES",
    ] {
        std::env::remove_var(k);
    }
}

/// Multi-repo (ADR-11): A on repo `main`, B on repo `auxrepo` (deps: A) — each
/// task's worktree/branch/merge lands in its own repo.
// spec: worktree/worktrees-target-the-task-s-repository
// spec: worktree/worktrees-target-the-task-s-repository#cross-repo-campaign-lands-in-the-right-repos
#[test]
fn multi_repo_campaign_merges_into_each_repo() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"main repo","repo":"main","scope":["DONE.txt"],"accept":"{g}"}},
                {{"id":"B","title":"auxrepo change","repo":"auxrepo","deps":["A"],"scope":["DONE.txt"],"accept":"{g}"}}
            ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &format!(
            r#"{{ "workers": [{{"name":"w1","provider":"p","model":"m","cli":"{}"}}]}}"#,
            AGENT.replace('\\', "\\\\")
        ),
    );
    // Second scratch repo + repos.json next to tasks.json.
    let auxrepo = f.dir.join("auxrepo");
    std::fs::create_dir_all(&auxrepo).unwrap();
    git(&auxrepo, &["init", "-b", "main"]);
    // af worktrees branch off HEAD — an unborn repo has none.
    git(&auxrepo, &["commit", "--allow-empty", "-m", "init"]);
    let config_dir = f.dir.join("config");
    std::fs::write(
        config_dir.join("repos.json"),
        format!(
            r#"{{"repos": {{"main": "{}", "auxrepo": "{}"}}}}"#,
            f.dir.join("repo").to_string_lossy().replace('\\', "\\\\"),
            auxrepo.to_string_lossy().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    // Re-load so cfg picks up repos.json (fixture loaded before it existed).
    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let cfg = config::Config {
        repos: agentflow::config::load_repos(&config_dir.join("repos.json")).unwrap(),
        repo_branches: agentflow::config::parse_repos(&config_dir.join("repos.json"))
            .unwrap()
            .branches,
        ..cfg
    };
    assert_eq!(run::run_loop(&cfg, &f.st, &RunOptions::default()), 0);
    assert!(f.repo.join("DONE.txt").exists(), "A merged into main repo");
    assert!(auxrepo.join("DONE.txt").exists(), "B merged into aux repo");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["B"].state, TaskState::Done);
}

/// Unknown repo name: warn + fall back to the default repo, run completes.
// spec: config/per-task-repo-resolution-with-compat-fallback
// spec: config/per-task-repo-resolution-with-compat-fallback#unknown-repo-warns-and-falls-back
#[test]
fn unknown_repo_warns_and_falls_back() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","repo":"nowhere","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    assert!(
        f.repo.join("DONE.txt").exists(),
        "fell back to default repo"
    );
}

/// Parallel multi-worker dispatch (scheduling spec: disjoint scope dispatches
/// in parallel): two INDEPENDENT tasks run CONCURRENTLY on two DISTINCT
/// workers and both merge to main.
///
/// Concurrency is proven from the orchestrator's OWN persisted state: while
/// `run_loop` runs on a background thread we poll `run-state.json` and record
/// that task A and task B are BOTH in the `running` state at the same instant.
/// Only the real parallel dispatcher (2 free workers, max_parallel=2, disjoint
/// scopes) can ever hold two tasks running simultaneously — a one-slot
/// dispatcher would finish A before ever dispatching B. The agents sleep a fixed
/// `FAKE_AGENT_SLEEP_MS` so the concurrent-running window is comfortably long
/// enough to observe. Each worker then merges a distinct `{model}.txt` artifact.
// spec: scheduling/scope-contention-avoidance
// spec: scheduling/scope-contention-avoidance#disjoint-scope-dispatches-in-parallel
// spec: worktree/merge-serialization
// spec: worktree/merge-serialization#serialized-merges
#[test]
fn parallel_multi_worker_dispatch_runs_concurrently_and_merges() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"alpha","scope":["alpha.txt"],"accept":"{ga}"}},
                {{"id":"B","title":"beta","scope":["beta.txt"],"accept":"{gb}"}}
            ] }}"#,
            ga = gate_cmd("alpha.txt"),
            gb = gate_cmd("beta.txt"),
        ),
        // Two ENABLED workers with distinct models (distinct output files).
        &format!(
            r#"{{ "defaults": {{ "max_attempts": 1, "accept_timeout_s": 10 }},
                 "workers": [
                    {{"name":"w1","provider":"p","model":"alpha","enabled":true,"cli":"{agent}"}},
                    {{"name":"w2","provider":"p","model":"beta","enabled":true,"cli":"{agent}"}}
                 ] }}"#,
            agent = AGENT.replace('\\', "\\\\")
        ),
    );
    // The stub knobs must ride the sandbox env allowlist (ADR-10); the
    // fixture's default passthrough does not include them, so override it.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_TOUCH_FROM_MODEL,FAKE_AGENT_SLEEP_MS",
    );
    std::env::set_var("FAKE_AGENT_TOUCH_FROM_MODEL", "1");
    std::env::set_var("FAKE_AGENT_SLEEP_MS", "1200");

    // Drive the orchestrator on a background thread so we can watch the
    // persisted state from this thread while it runs.
    let cfg = f.cfg.clone();
    let st = f.st.clone();
    let (tx, rx) = std::sync::mpsc::channel::<i32>();
    std::thread::spawn(move || {
        let code = run::run_loop(&cfg, &st, &RunOptions::default());
        let _ = tx.send(code);
    });

    // CONCURRENT: poll the persisted state until BOTH tasks are running at the
    // same instant. A serial dispatcher can never satisfy this.
    let store = Store::new(f.st.state_dir.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw_concurrent = false;
    while std::time::Instant::now() < deadline {
        let m = store.load();
        let a_running = m
            .get("A")
            .map(|s| s.state == TaskState::Running)
            .unwrap_or(false);
        let b_running = m
            .get("B")
            .map(|s| s.state == TaskState::Running)
            .unwrap_or(false);
        if a_running && b_running {
            saw_concurrent = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let code = rx
        .recv_timeout(std::time::Duration::from_secs(40))
        .expect("run completed");
    assert_eq!(code, 0, "run_loop must exit 0 (all done)");
    assert!(
        saw_concurrent,
        "A and B were never observed running simultaneously (parallel dispatch required)"
    );

    // Both tasks Done; both distinct artifacts merged to main.
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["B"].state, TaskState::Done);
    assert!(f.repo.join("alpha.txt").exists(), "A merged (alpha.txt)");
    assert!(f.repo.join("beta.txt").exists(), "B merged (beta.txt)");

    // DISTINCT workers: one receipt per merged task, spread across w1 and w2.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 2, "one receipt per merged task");
    let wa = receipts
        .iter()
        .find(|r| r.task == "A")
        .map(|r| r.worker.as_str())
        .unwrap();
    let wb = receipts
        .iter()
        .find(|r| r.task == "B")
        .map(|r| r.worker.as_str())
        .unwrap();
    assert_ne!(wa, wb, "A and B ran on different workers (got {wa} / {wb})");
    assert!(
        (wa == "w1" && wb == "w2") || (wa == "w2" && wb == "w1"),
        "unexpected workers: {wa} / {wb}"
    );
    // No leftover worktrees for either task.
    assert!(!f.st.worktree_root.join("A").exists());
    assert!(!f.st.worktree_root.join("B").exists());
    // These stub knobs are process-global; restore so later tests are not
    // influenced by them (tests share one mutex, not one clean env).
    std::env::remove_var("FAKE_AGENT_TOUCH_FROM_MODEL");
    std::env::remove_var("FAKE_AGENT_SLEEP_MS");
}

/// Task on a repo that exists on disk but is not a git repo: the attempt
/// fails cleanly (worktree error arm), task goes Failed with the reason.
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#an-unreadable-target-is-the-attempt-s-error-not-a-park
#[test]
fn task_on_broken_repo_fails_cleanly() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","repo":"broken","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // "broken" exists but was never git-inited.
    std::fs::create_dir_all(f.dir.join("broken")).unwrap();
    let config_dir = f.dir.join("config");
    let bp = f.dir.join("broken").to_string_lossy().replace('\\', "/");
    std::fs::write(
        config_dir.join("repos.json"),
        format!(r#"{{"repos": {{"broken": "{}"}}}}"#, bp),
    )
    .unwrap();
    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let cfg = config::Config {
        repos: agentflow::config::load_repos(&config_dir.join("repos.json")).unwrap(),
        repo_branches: agentflow::config::parse_repos(&config_dir.join("repos.json"))
            .unwrap()
            .branches,
        ..cfg
    };
    assert_eq!(run::run_loop(&cfg, &f.st, &RunOptions::default()), 2);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    let err = st["A"].last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("not a git repository"),
        "reason surfaced: {err}"
    );
}

/// Same situation, PINNED: a repository whose object entry pins a branch but
/// whose path is not a git repo is NOT parked by the pre-flight (an
/// unreadable branch is the attempt's own error) — the attempt dispatches
/// and fails cleanly through the worktree error path, naming the repository.
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#an-unreadable-target-is-the-attempt-s-error-not-a-park
#[test]
fn a_pinned_task_on_a_broken_repo_is_dispatched_not_parked() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","repo":"broken","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // "broken" exists but was never git-inited; the object entry pins a
    // branch the repo cannot even have.
    std::fs::create_dir_all(f.dir.join("broken")).unwrap();
    let config_dir = f.dir.join("config");
    let bp = f.dir.join("broken").to_string_lossy().replace('\\', "/");
    std::fs::write(
        config_dir.join("repos.json"),
        format!(r#"{{"repos": {{"broken": {{"path": "{bp}", "branch": "main"}}}}}}"#),
    )
    .unwrap();
    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let cfg = config::Config {
        repos: agentflow::config::load_repos(&config_dir.join("repos.json")).unwrap(),
        repo_branches: agentflow::config::parse_repos(&config_dir.join("repos.json"))
            .unwrap()
            .branches,
        ..cfg
    };
    assert_eq!(run::run_loop(&cfg, &f.st, &RunOptions::default()), 2);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert_eq!(st["A"].attempts, 1, "the attempt was spent, not parked");
    let err = st["A"].last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("not a git repository") && err.contains("broken"),
        "reason names the repository: {err}"
    );
}

/// A pinned branch that does not exist in the repository fails the attempt
/// through the worktree error path, naming the repository AND the branch —
/// the operator's typo surfaces on the first dispatch, not after an agent
/// ran.
// spec: worktree/merge-target-is-pinned-per-attempt
// spec: config/optional-repos-json-defines-named-repositories
#[test]
fn a_pinned_branch_that_does_not_exist_fails_the_attempt_naming_both() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","repo":"site","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // The `site` repo exists on `main`, but repos.json pins `nope`.
    let site = f.dir.join("site");
    std::fs::create_dir_all(&site).unwrap();
    git(&site, &["init", "-b", "main"]);
    git(&site, &["commit", "--allow-empty", "-m", "init"]);
    let config_dir = f.dir.join("config");
    std::fs::write(
        config_dir.join("repos.json"),
        format!(
            r#"{{"repos": {{"site": {{"path": "{}", "branch": "nope"}}}}}}"#,
            site.to_string_lossy().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    let repos = config::parse_repos(&config_dir.join("repos.json")).unwrap();
    let cfg = config::Config {
        repos: repos.paths,
        repo_branches: repos.branches,
        ..f.cfg.clone()
    };
    assert_eq!(run::run_loop(&cfg, &f.st, &RunOptions::default()), 2);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert_eq!(st["A"].attempts, 1, "the worktree error spends the attempt");
    let err = st["A"].last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("worktree add failed") && err.contains("nope") && err.contains("site"),
        "the failure names the repository and the missing branch: {err}"
    );
}

// ---------------------------------------------------------------------------
// Spec-coverage gap tests (see docs/spec-traceability.md).
// ---------------------------------------------------------------------------

/// The single subprocess helper every child runs through: output captured,
/// hard timeout enforced (the child is killed, not awaited), and results
/// classified by exit code — success / non-zero / timeout / missing binary.
// spec: lifecycle/subprocess-execution-contract
// spec: lifecycle/subprocess-execution-contract#timeout-kills
#[test]
fn subprocess_helper_times_out_and_classifies() {
    use agentflow::subprocess::{self, CmdKind, EnvMode};
    use std::time::Duration;

    let args = |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };

    // Success: exit 0, stdout captured.
    let out = subprocess::run(
        "git",
        &args(&["--version"]),
        None,
        &[],
        EnvMode::Inherit,
        Duration::from_secs(30),
    );
    assert!(out.passed(), "git --version must succeed");
    assert!(
        out.stdout.contains("git version"),
        "stdout captured: {}",
        out.stdout
    );

    #[cfg(unix)]
    {
        // Non-zero exit classified by code.
        let out = subprocess::run(
            "sh",
            &args(&["-c", "exit 7"]),
            None,
            &[],
            EnvMode::Inherit,
            Duration::from_secs(30),
        );
        assert_eq!(out.kind, CmdKind::NonZero);
        assert_eq!(out.code, Some(7));

        // Hard timeout: a child exceeding it is killed promptly — the
        // helper returns Timeout instead of waiting out the sleep.
        let start = std::time::Instant::now();
        let out = subprocess::run(
            "sh",
            &args(&["-c", "sleep 30"]),
            None,
            &[],
            EnvMode::Inherit,
            Duration::from_millis(300),
        );
        assert_eq!(out.kind, CmdKind::Timeout, "timeout kills the child");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "must not wait out the child's full 30s sleep"
        );
    }

    // Missing binary classified Missing (never a hang or a panic).
    let out = subprocess::run(
        "af-no-such-binary-xyz",
        &[],
        None,
        &[],
        EnvMode::Inherit,
        Duration::from_secs(5),
    );
    assert_eq!(out.kind, CmdKind::Missing);
}

/// Sandbox wrapper hook (sandbox spec): `AF_SANDBOX_CMD` is a command prefix
/// prepended to the agent argv. A wrapper script records the argv it was
/// invoked with and exits 0 without creating the gate's file — the attempt
/// fails the gate, but the recording proves the wrapper ran first. (The
/// unset-wrapper case is a no-op, proven by every other test in this file:
/// agents are invoked directly and their work merges.)
// spec: sandbox/sandbox-wrapper-hook
// spec: sandbox/sandbox-wrapper-hook#wrapper-prepended
#[cfg(unix)]
#[test]
fn sandbox_wrapper_cmd_is_prepended_to_agent_argv() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let mut f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"wrapped","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );

    let wrapper = f.dir.join("wrap.sh");
    let argv_file = f.dir.join("argv.txt");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 0\n",
            argv_file.to_string_lossy()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    f.st.sandbox_cmd = vec![wrapper.to_string_lossy().to_string()];

    // The wrapper exits 0 but never creates DONE.txt → the gate fails the
    // attempt (max_attempts=1) → run exits 2. That is expected: this test
    // asserts the argv, not a merge.
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);

    let argv = std::fs::read_to_string(&argv_file).expect("wrapper recorded its argv");
    let mut lines = argv.lines();
    let first = lines.next().unwrap_or_default();
    assert_eq!(
        first, AGENT,
        "child argv starts with the wrapper, then the agent CLI: {argv}"
    );
    assert!(
        argv.contains("-p"),
        "agent args ride along after the wrapper: {argv}"
    );
}

/// Startup self-heal spans all repositories (worktree spec): a stale
/// worktree dir + branch belonging to repo `aux` is removed even though the
/// default repo is a different one, and the run continues cleanly.
// spec: state/resume-and-self-heal#orphan-worktrees-cleaned
// spec: worktree/self-heal-spans-all-repositories
// spec: worktree/self-heal-spans-all-repositories#stale-worktree-is-cleaned-regardless-of-its-repo
#[test]
fn self_heal_removes_stale_worktrees_across_repos() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );

    // Second scratch repo `aux` with a REAL stale worktree (branch tf/OLD)
    // at the orchestrator's worktree root — residue of a dead attempt.
    let auxrepo = f.dir.join("auxrepo");
    std::fs::create_dir_all(&auxrepo).unwrap();
    git(&auxrepo, &["init", "-b", "main"]);
    git(&auxrepo, &["commit", "--allow-empty", "-m", "init"]);
    let stale_wt = f.st.worktree_root.join("OLD");
    git(
        &auxrepo,
        &[
            "worktree",
            "add",
            stale_wt.to_string_lossy().as_ref(),
            "-b",
            "tf/OLD",
        ],
    );
    assert!(stale_wt.exists(), "stale worktree seeded");

    // repos.json registers both repos; reload so cfg picks it up.
    let config_dir = f.dir.join("config");
    std::fs::write(
        config_dir.join("repos.json"),
        format!(
            r#"{{"repos": {{"main": "{}", "aux": "{}"}}}}"#,
            f.repo.to_string_lossy().replace('\\', "\\\\"),
            auxrepo.to_string_lossy().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let cfg = config::Config {
        repos: agentflow::config::load_repos(&config_dir.join("repos.json")).unwrap(),
        repo_branches: agentflow::config::parse_repos(&config_dir.join("repos.json"))
            .unwrap()
            .branches,
        ..cfg
    };

    // Task A already finished in a previous run: the next startup only
    // self-heals (remove the orphan, delete its branch) and exits 0.
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "done", "attempts": 1, "last_error": null } }"#,
    )
    .unwrap();
    assert_eq!(run::run_loop(&cfg, &f.st, &RunOptions::default()), 0);

    assert!(
        !stale_wt.exists(),
        "stale worktree removed even though it belongs to repo `aux`"
    );
    let out = std::process::Command::new("git")
        .args(["branch", "--list", "tf/OLD"])
        .current_dir(&auxrepo)
        .output()
        .expect("git must be available");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "aux's stale branch tf/OLD deleted"
    );
}

/// The mirror of `sandbox_wrapper_cmd_is_prepended_to_agent_argv`: with
/// `AF_SANDBOX_CMD` UNSET the agent argv is unchanged — the child is
/// invoked as `<agent-cli> --provider … --model … -p @prompt` with no
/// wrapper prefix. The "agent" is a recording script that logs `$0` and
/// `$@` so the no-op is observed from the child's own argv.
// spec: sandbox/sandbox-wrapper-hook#unset-wrapper-is-a-no-op
#[cfg(unix)]
#[test]
fn unset_sandbox_wrapper_leaves_the_agent_argv_unchanged() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let mut f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"unwrapped","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    assert!(
        f.st.sandbox_cmd.is_empty(),
        "fixture must not set a sandbox wrapper for the no-op arm"
    );

    // The worker's cli is a recording script: it logs $0 and $@, then exits
    // 0 WITHOUT creating DONE.txt, so the gate fails the attempt — this
    // test asserts the argv, not a merge.
    let recorder = f.dir.join("record-argv.sh");
    let argv_file = f.dir.join("argv.txt");
    std::fs::write(
        &recorder,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" > {}\nexit 0\n",
            argv_file.to_string_lossy()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o755)).unwrap();
    f.cfg.workers[0].cli = recorder.to_string_lossy().to_string();

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);

    let argv = std::fs::read_to_string(&argv_file).expect("recorder logged its argv");
    let mut lines = argv.lines();
    let zeroth = lines.next().unwrap_or_default();
    assert_eq!(
        zeroth,
        recorder.to_string_lossy(),
        "with no wrapper, argv[0] is the agent CLI itself: {argv}"
    );
    assert!(
        argv.contains("--provider") && argv.contains("-p"),
        "agent args follow unchanged: {argv}"
    );
}

/// Retry after a GATE failure (scheduling spec): the gate passes only from
/// the third attempt on (a counter file in the fixture dir counts gate
/// runs). Attempt 2 attaches to the kept branch as a gate-only retry; when
/// the gate fails again the branch is dropped, so attempt 3 is a fresh
/// agent run that passes and merges — and the receipts record the exact
/// spec sequence `failed, failed, merged` (state spec).
// spec: scheduling/retry-reuses-verified-agent-work
// spec: scheduling/retry-reuses-verified-agent-work#a-second-gate-failure-falls-back-to-a-fresh-attempt
// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#a-gate-failed-attempt-is-not-revalidated-fresh-attempt-fallback
// spec: state/cost-receipts#failed-attempts-are-recorded
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#a-second-gate-failure-archives-the-reused-work
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#the-work-survives-every-failure-path
#[test]
fn retry_after_gate_failure_runs_fresh_attempts_until_it_passes() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    let dir = std::env::temp_dir().join(format!("af-e2e-retry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let count = dir.join("GATE_COUNT");
    let count = count.to_string_lossy().to_string();
    // The gate fails the first two times it runs (counter < 3), then passes.
    let flaky_gate = format!(
        "n=$(cat {count} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {count}; test $n -ge 3"
    );
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"flaky gate","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = flaky_gate
        ),
        &worker_json(3),
    );

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(
        st["A"].attempts, 3,
        "gate failed twice, passed on attempt 3"
    );
    assert!(f.repo.join("DONE.txt").exists(), "attempt 3 merged");

    // Receipts: one per attempt, outcomes failed/failed/merged in attempt
    // order (load order is by timestamp, so group by attempt number).
    let mut receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    receipts.sort_by_key(|r| r.attempt);
    let outcomes: Vec<&str> = receipts.iter().map(|r| r.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        vec!["failed", "failed", "merged"],
        "spec sequence"
    );

    // The gate-only retry's SECOND failure archives the very work the retry
    // was built to preserve: the receipt carries the gate's failure tail
    // (the marker for an empty gate output — the gate produces no output,
    // just a counter exit), and the archived ref survives the fresh
    // attempt 3. `cleanup()` used to delete it. The `; work kept on branch`
    // suffix is retry metadata, not gate output, so it is stripped from the
    // receipt error (the branch name is in the log and the archived ref).
    let second = receipts.iter().find(|r| r.attempt == 2).unwrap();
    assert!(
        second
            .error
            .as_deref()
            .unwrap_or("")
            .starts_with("acceptance gate failed (exit 1):"),
        "gate-failure receipt carries the gate prefix: {second:?}"
    );
    assert!(
        second
            .error
            .as_deref()
            .unwrap_or("")
            .contains("(gate produced no output"),
        "empty gate output yields the marker, not the kept suffix: {second:?}"
    );
    assert!(
        !second
            .error
            .as_deref()
            .unwrap_or("")
            .contains("work kept on branch"),
        "kept suffix is stripped from the receipt error (it is in the log): {second:?}"
    );
    let archived = archived_refs(&f.repo);
    assert_eq!(
        archived.len(),
        1,
        "the reused work was archived: {archived:?}"
    );
    archived_holds(
        &f.repo,
        &archived[0],
        "DONE.txt",
        "example-agent: task complete\n",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// THE decisive cost test: a gate FLAKE (fails the first time it runs,
/// passes the second) must not re-pay the agent. The agent's committed
/// work is durable on the attempt branch (journal `AgentDone`), so the
/// retry re-runs ONLY the gate — the agent is never invoked again.
/// Proof from the task log: `execute_attempt` appends the marker line
/// `-- agent --` immediately before every agent spawn, and a gate-only
/// retry never reaches that code — so the count must be exactly 1.
/// (Under the old always-fresh behavior the count was 2: attempt 1's
/// `cleanup()` ran `git worktree remove --force` + `git branch -D`,
/// discarding the paid work and re-running the agent for it.)
// spec: scheduling/retry-reuses-verified-agent-work#gate-failure-retries-only-the-gate
#[test]
fn gate_flake_retry_does_not_rerun_the_agent() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // Counter file OUTSIDE the repo (absolute path under a temp dir): it
    // must survive worktree removal/recreation between attempts.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-e2e-flake-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let count = dir.join("COUNT");
    let count = count.to_string_lossy().to_string();
    // The gate fails the first time it runs (n=1), passes from the second on.
    let flaky_gate = format!(
        "n=$(cat {count} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {count}; test $n -ge 2"
    );
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"flake then pass","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = flaky_gate
        ),
        &worker_json(3),
    );

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(
        st["A"].attempts, 2,
        "gate flaked on attempt 1; attempt 2 was a gate-only retry that passed"
    );
    assert!(f.repo.join("DONE.txt").exists(), "agent artifact merged");

    // The agent ran EXACTLY once across both attempts (the gate ran twice).
    let log = std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log"))
        .expect("attempt log exists");
    assert_eq!(
        log.matches("-- agent --").count(),
        1,
        "agent must not re-run on a gate-only retry:\n{log}"
    );
    // One receipt per attempt with the real outcomes (routing substrate).
    let mut receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    receipts.sort_by_key(|r| r.attempt);
    let outcomes: Vec<&str> = receipts.iter().map(|r| r.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        vec!["failed", "merged"],
        "one receipt per attempt"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The data-loss half of the gate-failure bug: an ALWAYS-failing gate
/// (max_attempts=1) must fail the task (exit 2) but KEEP the agent's
/// committed attempt branch — the paid-for work is durable evidence, not
/// garbage to `git branch -D`. Today's `cleanup()` destroyed both the
/// worktree and the branch; only the worktree dir may go.
// spec: scheduling/retry-reuses-verified-agent-work#gate-failure-keeps-the-verified-branch
// spec: lifecycle/execute-pipeline#gate-failure
#[test]
fn gate_failure_keeps_the_agents_committed_branch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"gate always blocks","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("NEVER.txt") // demands a file the agent will not create
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert!(st["A"].last_error.as_deref().unwrap_or("").contains("gate"));
    assert!(!f.repo.join("DONE.txt").exists(), "nothing merged");

    // The attempt branch survives, carrying the agent's commit(s) beyond
    // the base branch (worktree::branch_exists-equivalent evidence).
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "refs/heads/tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "branch tf/A must survive a gate failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ahead = std::process::Command::new("git")
        .args(["rev-list", "--count", "main..tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        ahead.status.success()
            && String::from_utf8_lossy(&ahead.stdout)
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
                > 0,
        "branch carries the agent's committed work beyond main: {}{}",
        String::from_utf8_lossy(&ahead.stdout),
        String::from_utf8_lossy(&ahead.stderr)
    );
    // Only the worktree DIRECTORY is dropped; the branch (the work) stays.
    assert!(!f.st.worktree_root.join("A").exists());
}

/// A failed attempt's receipt carries the failure's first line (state
/// spec): an agent exiting 7 produces `error: Some("agent exited …7…")`.
// spec: state/cost-receipts#failed-receipt-carries-the-reason
#[test]
fn failed_receipt_carries_the_failure_reason() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"boom","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1);
    let err = receipts[0]
        .error
        .as_deref()
        .unwrap_or_else(|| panic!("failed receipt must carry error: {receipts:?}"));
    assert!(
        err.contains("agent exited") && err.contains('7'),
        "error is the failure's first line: {err}"
    );
}

/// A verify task whose gate passes is recorded `verified`, the branch is
/// archived (not merged), and the base branch is untouched.
// spec: lifecycle/verify-tasks#verify-task-passes-and-archives
#[test]
fn verify_task_gate_pass_archives_branch_and_records_verified() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"verify it","verify":true,"scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done, "verify task ends done");

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, "verified", "receipt records verified");

    // Nothing merged: DONE.txt must NOT exist in the base repo.
    assert!(!f.repo.join("DONE.txt").exists(), "verify never merges");

    // The attempt branch is archived under tf/A-rejected-* (not merged,
    // not deleted).
    let archived = archived_refs(&f.repo);
    assert_eq!(archived.len(), 1, "exactly one archived ref: {archived:?}");
}

/// A verify task that produces NO committed change still passes if the
/// gate exits 0 (the gate is the sole deliverable).
///
/// The fixture seeds `README.md` with `# scratch\n` (e2e.rs:58) and the stub
/// writes `{FAKE_AGENT_OUT}\n` into `FAKE_AGENT_TOUCH`. Setting the touch to
/// README.md with out `# scratch` makes the write byte-for-byte identical to
/// the seeded content, so the worktree is genuinely CLEAN — zero commits
/// ahead — while the agent still exits 0 and the gate (test -f README.md)
/// passes. This is the same trick `an_attempt_that_produces_no_change_never_reports_merged`
/// uses.
#[test]
fn verify_task_with_zero_commits_passes_when_gate_passes() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::set_var("FAKE_AGENT_TOUCH", "README.md");
    std::env::set_var("FAKE_AGENT_OUT", "# scratch");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"verify no-change","verify":true,"scope":["README.md"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("README.md")
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "one receipt: {receipts:?}");
    assert_eq!(
        receipts[0].outcome, "verified",
        "no-change verify still passes"
    );

    // The base is untouched: no new commit on main, and nothing archived
    // (there is no work to preserve).
    let revs = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let revs = String::from_utf8_lossy(&revs.stdout).trim().to_string();
    assert_eq!(
        revs, "1",
        "base branch must have exactly the seed commit: {revs}"
    );
    let archived = archived_refs(&f.repo);
    assert!(
        archived.is_empty(),
        "no work, so no archive branch: {archived:?}"
    );
}

/// A verify task whose gate FAILS is recorded failed (never verified).
// spec: lifecycle/verify-tasks#verify-task-gate-fails
#[test]
fn verify_task_gate_failure_is_failed_not_verified() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"verify it","verify":true,"scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("NEVER.txt") // the agent never creates NEVER.txt
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 2);

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, "failed", "gate failure is failed");
}

/// A verify task whose gate writes `accept_report.json` records the
/// per-contract verdicts on the receipt, sorted by contract key.
#[test]
fn verify_task_records_accept_report_contracts_on_receipt() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // The gate writes accept_report.json AND passes (exit 0). The inner
    // quotes are JSON-escaped (`\"`) so the whole gate embeds cleanly in the
    // tasks.json `accept` string; the shell then receives a plain object.
    let gate = format!(
        "{} && printf '%s' '{{\\\"C-M2\\\":\\\"fail\\\",\\\"C-M1\\\":\\\"pass\\\"}}' > accept_report.json",
        gate_cmd("DONE.txt")
    );
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"verify contracts","verify":true,"scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate
        ),
        &worker_json(1),
    );
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1);
    let contracts = receipts[0].contracts.as_ref().expect("contracts present");
    assert_eq!(contracts.len(), 2);
    assert_eq!(contracts[0].contract, "C-M1");
    assert_eq!(contracts[0].verdict, "pass");
    assert_eq!(contracts[1].contract, "C-M2");
    assert_eq!(contracts[1].verdict, "fail");
}

/// Restart after a partial run (state spec): task A is already `done` from
/// a previous process; the restart must NOT re-run A (no new attempt, no
/// new receipt) and must continue with the remaining task B.
// spec: state/resume-and-self-heal#restart-continues
#[test]
fn restart_after_partial_run_skips_done_and_continues_remaining() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"finished earlier","scope":["DONE.txt"],"accept":"{g}"}},
                {{"id":"B","title":"still to do","deps":["A"],"scope":["B.txt"],"accept":"{gb}"}}
            ] }}"#,
            g = gate_cmd("DONE.txt"),
            gb = gate_cmd("B.txt")
        ),
        &worker_json(1),
    );
    // Seed the state file as if a previous run finished A and died.
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "done", "attempts": 1, "last_error": null } }"#,
    )
    .unwrap();
    // B's agent writes B.txt (the default touch would write DONE.txt).
    std::env::set_var("FAKE_AGENT_TOUCH", "B.txt");

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["A"].attempts, 1, "A must not be re-run on restart");
    assert_eq!(st["B"].state, TaskState::Done, "remaining task continues");
    // A was never re-dispatched: exactly one receipt exists, and it is B's.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "only B ran: {receipts:?}");
    assert_eq!(receipts[0].task, "B");
    assert!(f.repo.join("B.txt").exists(), "B merged");

    std::env::remove_var("FAKE_AGENT_TOUCH");
}

/// A merge conflict fails the task branch cleanly (worktree spec): merging
/// a branch that conflicts with the base branch returns an error naming the
/// branch, aborts the merge (working tree left clean), and NEVER force-pushes
/// — the base branch keeps its own change. The failed-task/retry arm is the
/// same failure path proven by `gate_failure_fails_task`.
// spec: worktree/merge-serialization#conflict-fails-task
#[test]
fn merge_conflict_fails_the_task_branch_cleanly() {
    use agentflow::worktree::{self, MergeLocks};

    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-e2e-conflict-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    // Commits need an identity; keep it local to this scratch repo.
    let commit_all = |repo: &Path, msg: &str| {
        git(repo, &["add", "."]);
        git(
            repo,
            &[
                "-c",
                "user.name=af test",
                "-c",
                "user.email=af@test",
                "commit",
                "-m",
                msg,
            ],
        );
    };

    std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
    commit_all(&repo, "init");

    // The task branch diverges: same file, different content.
    let wt_root = dir.join("wt");
    let wt = worktree::create(&repo, &wt_root, "T", "tf").expect("worktree");
    std::fs::write(wt.path.join("shared.txt"), "branch change\n").unwrap();
    commit_all(&wt.path, "task work");

    // The base branch moves the same lines the other way.
    std::fs::write(repo.join("shared.txt"), "main change\n").unwrap();
    commit_all(&repo, "base moves on");

    let locks = MergeLocks::new();
    let err = worktree::merge(&repo, &wt.branch, &locks, "merge T").unwrap_err();
    assert!(
        err.contains("merge of tf/T failed"),
        "error names the conflicting branch: {err}"
    );
    // Never force-pushed: main keeps its own version of the file.
    assert_eq!(
        std::fs::read_to_string(repo.join("shared.txt"))
            .unwrap()
            .replace("\r\n", "\n")
            .replace("\r", "\n"),
        "main change\n"
    );
    // The conflict was aborted, not staged: the working tree is clean.
    let out = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "",
        "merge --abort left no conflicted files staged"
    );

    worktree::remove(&repo, &wt);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The merge-conflict arm of the preserve-work contract: when an attempt's
/// committed branch conflicts with the base branch at merge time, the run
/// must keep the agent's paid-for work under an archived branch name
/// (`<branch>-rejected-<now>`) BEFORE removing the original branch, and the
/// failure message (→ receipt → `af api results`) must name that branch.
/// The conflict is engineered: this thread advances `main` on the seeded
/// file while the agent sleeps mid-attempt, so the only way the merge can
/// go is a genuine conflict (both sides changed the same line differently).
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#merge-conflict-archives-the-committed-work
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#archiving-never-fails-the-attempt
#[test]
fn a_merge_conflict_keeps_the_agents_work_on_an_archived_branch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"conflict","scope":["work.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("work.txt")
        ),
        &worker_json(1),
    );
    // Seed work.txt on the base so the branch AND a concurrent base advance
    // both edit it (a genuine conflict, not an add-on-both-sides).
    std::fs::write(f.repo.join("work.txt"), "base\n").unwrap();
    git(&f.repo, &["add", "work.txt"]);
    git(&f.repo, &["commit", "-m", "seed work.txt"]);
    // The agent writes a DIFFERENT value to work.txt and is slowed so this
    // thread can advance main between the branch-off and the merge.
    std::env::set_var("FAKE_AGENT_TOUCH", "work.txt");
    // The stub writes `{out}\n`, so the file content is the single value.
    std::env::set_var("FAKE_AGENT_OUT", "agent version");
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES,FAKE_AGENT_SLEEP_MS",
    );
    std::env::set_var("FAKE_AGENT_SLEEP_MS", "1500");

    // Drive the orchestrator on a background thread so this thread can move
    // main while the attempt is mid-flight (exactly like the parallel E2E
    // tests drive run_loop on a background thread).
    let cfg = f.cfg.clone();
    let st = f.st.clone();
    let (tx, rx) = std::sync::mpsc::channel::<i32>();
    std::thread::spawn(move || {
        let code = run::run_loop(&cfg, &st, &RunOptions::default());
        let _ = tx.send(code);
    });

    // Wait until the worktree exists (tf/A is at the seeded base), then
    // advance main on the SAME file the agent will edit. The later merge
    // then conflicts: both sides changed work.txt differently from base.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if f.st.worktree_root.join("A").join(".git").exists() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worktree never created within 15s"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::fs::write(f.repo.join("work.txt"), "main version\n").unwrap();
    git(&f.repo, &["add", "work.txt"]);
    git(&f.repo, &["commit", "-m", "advance main"]);

    let code = rx
        .recv_timeout(std::time::Duration::from_secs(40))
        .expect("run completed");
    assert_eq!(code, 2, "conflicting merge must fail the run");

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    let err = st["A"].last_error.clone().unwrap_or_default();
    assert!(
        err.contains("work kept on branch") && err.contains("tf/A-rejected-"),
        "error names the archived branch: {err}"
    );
    // Nothing merged: main keeps its own advancing change (never force-pushed).
    assert_eq!(
        std::fs::read_to_string(f.repo.join("work.txt"))
            .unwrap()
            .replace("\r\n", "\n")
            .replace("\r", "\n"),
        "main version\n"
    );
    // The archived branch is discoverable and really contains the agent work.
    let list = std::process::Command::new("git")
        .args(["branch", "--list", "tf/A-rejected-*"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let names: Vec<String> = String::from_utf8_lossy(&list.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(names.len(), 1, "exactly one archived branch: {names:?}");
    let name = &names[0];
    let show = std::process::Command::new("git")
        .args(["show", &format!("{name}:work.txt")])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        show.status.success() && String::from_utf8_lossy(&show.stdout) == "agent version\n",
        "archived branch preserves the agent's conflicting edit, got: {}",
        String::from_utf8_lossy(&show.stdout)
    );
    // The ORIGINAL branch is gone so the retry starts clean from base.
    let gone = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        !gone.status.success(),
        "original branch tf/A must be removed so a retry starts clean"
    );

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("FAKE_AGENT_SLEEP_MS");
}

/// The FALSE GREEN this round exists to kill: an agent that exits 0 while
/// producing no change at all must NOT be reported as merged. With zero
/// commits ahead the gate — not the commit count — decides: the gate runs in
/// the untouched worktree (byte-identical to the base), and when it PASSES
/// the base already satisfies the goal, so the task is `done` with a
/// `verified` receipt (`commit: None`, gate proof) and NO merge — the base
/// gains no commit and the empty attempt branch is cleaned up.
// spec: lifecycle/an-attempt-that-produces-no-change-is-not-merged
// spec: lifecycle/an-attempt-that-produces-no-change-is-not-merged#zero-commit-attempt-whose-gate-passes-is-done-never-merged
// spec: worktree/the-attempt-s-work-is-committed-before-it-is-merged#a-no-op-merge-is-not-reported
#[test]
fn an_attempt_that_produces_no_change_never_reports_merged() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_NO_COMMIT");
    // The stub writes `{out}\n`; the content matches the seeded README.md
    // byte-for-byte, so it produces NO git change (a clean worktree, zero
    // commits ahead) while still exiting 0 with a passing gate.
    std::env::set_var("FAKE_AGENT_TOUCH", "README.md");
    std::env::set_var("FAKE_AGENT_OUT", "# scratch");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"no change","scope":["README.md"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("README.md")
        ),
        &worker_json(1),
    );
    // Count commits on main before the run: the run must not add any.
    let before = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let before = String::from_utf8_lossy(&before.stdout).trim().to_string();

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(
        code, 0,
        "a no-change attempt whose gate passes means the base already satisfied the goal"
    );

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done, "gate passed: done");
    assert!(st["A"].last_error.is_none(), "done without an error");

    // The receipt is the routing substrate: `verified`, never `merged`,
    // with `commit: null` (nothing was merged) and the gate proof.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    assert_eq!(
        receipts[0].outcome, "verified",
        "no-change attempt must not report merged: {receipts:?}"
    );
    assert!(
        receipts[0].commit.is_none(),
        "nothing was merged, so the receipt names no merge commit: {receipts:?}"
    );
    let proof = receipts[0]
        .gate
        .as_ref()
        .expect("gate proof on the receipt");
    assert_eq!(
        proof.exit_code,
        Some(0),
        "the passing gate's proof: {proof:?}"
    );

    // The base is untouched: no new commit (the pass was the BASE's gate).
    let after = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        before,
        "base must gain no commit from a no-change attempt"
    );

    // The empty attempt branch and its worktree are cleaned up.
    let branch = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        !branch.status.success(),
        "zero-commit attempt branch must be cleaned up"
    );
    assert!(
        !f.st.worktree_root.join("A").exists(),
        "zero-commit attempt worktree must be cleaned up"
    );

    // The attempt log states that the base already satisfies the gate.
    let log = std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log"))
        .expect("attempt log exists");
    assert!(
        log.contains("-- agent produced no change: 0 commits ahead of main after"),
        "log names the zero-commit condition: {log}"
    );
    assert!(
        log.contains("-- agent produced no change: gate passes on main — already satisfied"),
        "log states the base already satisfies the gate: {log}"
    );

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
}

/// The gate-fails twin: a zero-commit attempt whose gate does NOT pass fails
/// exactly like an ordinary gate failure — the task does not reach done and
/// the reason carries BOTH the zero-commit condition and the gate's failure.
// spec: lifecycle/an-attempt-that-produces-no-change-is-not-merged#zero-commit-attempt-fails-never-merged
#[test]
fn zero_commit_attempt_with_failing_gate_fails_never_merged() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_NO_COMMIT");
    // No git change again (byte-identical rewrite of the seeded file), but
    // this gate wants a file that does not exist — it fails on the base.
    std::env::set_var("FAKE_AGENT_TOUCH", "README.md");
    std::env::set_var("FAKE_AGENT_OUT", "# scratch");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"no change, gate fails","scope":["README.md"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    let before = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let before = String::from_utf8_lossy(&before.stdout).trim().to_string();

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(
        code, 2,
        "a zero-commit attempt whose gate fails must fail the run"
    );

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed, "must not reach done");
    let err = st["A"].last_error.clone().unwrap_or_default();
    assert!(
        err.contains("agent produced no change: 0 commits ahead of main"),
        "reason keeps the zero-commit prefix: {err}"
    );
    assert!(
        err.contains("acceptance gate failed (exit"),
        "reason carries the gate's failure tail: {err}"
    );

    // The receipt reports the failed attempt — never a merge.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, "failed", "{receipts:?}");
    assert!(receipts[0].commit.is_none());
    // The failing gate's proof rides the receipt too.
    let proof = receipts[0]
        .gate
        .as_ref()
        .expect("gate proof on the receipt");
    assert_eq!(proof.exit_code, Some(1), "{proof:?}");

    // The base is untouched: no new commit, the gate failure merged nothing.
    let after = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), before);

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
}

/// A task whose attempt branch is ALREADY landed — the branch tip is an
/// ancestor of the base — is done without an agent, gate, receipt or spent
/// attempt: the stale attempt branch and worktree are removed and the agent
/// is never re-run (armed FAKE_AGENT_EXIT=7 would fail any accidental
/// dispatch). The merge here is a plain manual one (NOT an `af: A —`
/// commit), so only the branch-tip-ancestor condition can fire.
// spec: lifecycle/a-task-already-landed-on-the-base-is-done-without-an-agent#a-landed-branch-is-not-re-dispatched
#[test]
fn a_landed_branch_is_not_redispatched() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // Any accidental agent dispatch must be observable: the stub exits 7.
    std::env::set_var("FAKE_AGENT_EXIT", "7");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"already landed","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(3),
    );
    // The attempt's work is already IN the base: seed the attempt branch and
    // merge it into main, leaving the branch behind. The merge is a plain
    // manual one (NOT an `af: A —` commit), so ONLY the branch-tip-ancestor
    // condition can fire. No stale worktree is seeded on purpose: a worktree
    // dir present at startup is dead-run residue and the startup heal
    // (`worktree::heal`) removes it together with the branch before any
    // dispatch can look at it.
    git(&f.repo, &["checkout", "-b", "tf/A"]);
    std::fs::write(f.repo.join("DONE.txt"), "landed work\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "landed attempt work"]);
    git(&f.repo, &["checkout", "main"]);
    git(
        &f.repo,
        &[
            "merge",
            "--no-ff",
            "tf/A",
            "-m",
            "manual merge of landed work",
        ],
    );

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "a landed task is done without an agent");

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(st["A"].last_error.is_none());
    assert_eq!(st["A"].attempts, 0, "no attempt was spent");
    assert!(
        Store::new(f.st.state_dir.clone())
            .load_receipts()
            .is_empty(),
        "no receipt — no agent, no gate ran"
    );
    // The stale attempt branch is removed (no worktree existed; the check's
    // worktree removal is best-effort on the same path).
    let branch = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        !branch.status.success(),
        "landed attempt branch must be removed"
    );

    std::env::remove_var("FAKE_AGENT_EXIT");
}

/// A branch with commits that are NOT on the base is not "landed": the task
/// dispatches normally and its committed work reaches the base through that
/// dispatch (the durable branch attaches and is gated + merged, as always).
// spec: lifecycle/a-task-already-landed-on-the-base-is-done-without-an-agent#a-branch-with-unlanded-commits-still-dispatches
#[test]
fn a_branch_with_unlanded_commits_still_dispatches() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"unlanded","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // One commit on the attempt branch that the base does NOT contain.
    git(&f.repo, &["checkout", "-b", "tf/A"]);
    std::fs::write(f.repo.join("DONE.txt"), "unlanded work\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "unlanded attempt work"]);
    git(&f.repo, &["checkout", "main"]);
    assert!(!f.repo.join("DONE.txt").exists());

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "unlanded commits dispatch normally and still land");

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    // The dispatch really ran: exactly one attempt receipt.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    assert_eq!(receipts[0].outcome, "merged");
    // The unlanded work reached the base through that dispatch.
    assert_eq!(
        std::fs::read_to_string(f.repo.join("DONE.txt")).unwrap(),
        "unlanded work\n"
    );
}

/// DURABLE FIRST: an agent that exits 0 leaving its edit UNCOMMITTED must
/// still land the work. The orchestrator commits the dirty worktree on the
/// attempt branch before judging it, so the gate sees the committed tree and
/// the merge carries it into the base — instead of the pre-fix false green
/// where the gate passed on a dirty file that the merge never carried and
/// cleanup then destroyed.
// spec: lifecycle/attempt-work-is-durable-before-it-is-judged
// spec: lifecycle/attempt-work-is-durable-before-it-is-judged#dirty-worktree-is-committed-before-judging
// spec: worktree/the-attempt-s-work-is-committed-before-it-is-merged
// spec: worktree/the-attempt-s-work-is-committed-before-it-is-merged#merge-carries-the-attempt-s-real-content
#[test]
fn a_dirty_worktree_is_committed_before_the_attempt_is_judged() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"dirty done","scope":["TOUCHED.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("TOUCHED.txt")
        ),
        &worker_json(1),
    );
    // The no-commit knob must ride the sandbox passthrough, else the agent
    // child never sees it (and the test measures nothing).
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES,FAKE_AGENT_NO_COMMIT",
    );
    std::env::set_var("FAKE_AGENT_TOUCH", "TOUCHED.txt");
    std::env::set_var("FAKE_AGENT_OUT", "dirty but real");
    std::env::set_var("FAKE_AGENT_NO_COMMIT", "1");

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "the dirty work must be committed and merged");

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);

    // The work is IN THE BASE'S COMMITTED TREE — not merely on a dirty
    // checkout that cleanup destroyed.
    let show = std::process::Command::new("git")
        .args(["show", "main:TOUCHED.txt"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        show.status.success(),
        "base's committed tree must contain the agent's file: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&show.stdout), "dirty but real\n");

    // A real merge happened, so the receipt honestly says merged.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, "merged", "{receipts:?}");

    // No leftover worktree; the base repo's working tree is clean.
    assert!(!f.st.worktree_root.join("A").exists());
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert_eq!(String::from_utf8_lossy(&status.stdout).trim(), "");

    // The harness committed the dirty work with its own message (the agent
    // never committed), and the branch was consumed by the merge.
    let log = std::process::Command::new("git")
        .args(["log", "--format=%s", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let log = String::from_utf8_lossy(&log.stdout);
    assert!(
        log.contains("af: A attempt 1 — agent left uncommitted work"),
        "log names the durability commit: {log}"
    );

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("FAKE_AGENT_NO_COMMIT");
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
}

/// DURABLE FIRST, uncommittable arm: if the agent's uncommitted work cannot
/// be committed, the attempt must fail naming the commit error — a tree that
/// cannot be made durable must not be judged or merged. A rejecting
/// pre-commit hook (the operator's git hooks are honored; no `--no-verify`)
/// makes the durability commit fail even though the file is otherwise fine.
// spec: lifecycle/attempt-work-is-durable-before-it-is-judged#an-uncommittable-tree-fails-the-attempt
#[test]
fn an_uncommittable_dirty_tree_fails_the_attempt_cleanly() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"blocked dirty","scope":["B.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("B.txt")
        ),
        &worker_json(1),
    );
    // Leave the work uncommitted and ride the passthrough so the orchestrator
    // must commit it for us.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES,FAKE_AGENT_NO_COMMIT",
    );
    std::env::set_var("FAKE_AGENT_TOUCH", "B.txt");
    std::env::set_var("FAKE_AGENT_OUT", "can't land");
    std::env::set_var("FAKE_AGENT_NO_COMMIT", "1");
    // The operator's pre-commit hook rejects every commit in this repo.
    // (Unix-only: POSIX exec bits; the same failure shape on Windows is
    // covered by the dirty-tree path without a hook.)
    #[cfg(unix)]
    let code = {
        use std::os::unix::fs::PermissionsExt;
        let hooks = f.repo.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("pre-commit"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(
            hooks.join("pre-commit"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        run::run_loop(&f.cfg, &f.st, &RunOptions::default())
    };
    #[cfg(not(unix))]
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "an uncommittable dirty tree must fail the run");

    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    let err = st["A"].last_error.clone().unwrap_or_default();
    assert!(
        err.contains("cannot commit the agent's uncommitted work"),
        "failure names the commit error: {err}"
    );

    // Nothing merged: the base has no new commit and no B.txt.
    assert!(!f.repo.join("B.txt").exists());
    let count = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "1",
        "only the seeded init commit remains"
    );

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("FAKE_AGENT_NO_COMMIT");
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
}

/// THE stall failure path keeps the work. A worker that commits real work and
/// THEN stops producing output is killed by the stall watchdog — before the
/// fix the `!agent_out.passed()` arm ran `cleanup()`, whose `git branch -D`
/// destroyed the most expensive failure the harness has. Now the committed
/// branch is archived first (`<branch>-rejected-<now>`), the receipt names it,
/// and the work is recoverable even though the task is NOT `done`.
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#a-stalled-agent-s-committed-work-is-judged-by-the-gate
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#the-work-survives-every-failure-path
#[cfg(unix)]
#[test]
fn a_stalled_attempt_merges_its_committed_work_when_gate_passes() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_HANG_MS");
    // The stub knobs must ride the sandbox passthrough: the agent child's env
    // is stripped otherwise and the test would silently measure nothing.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    std::env::set_var("FAKE_AGENT_OUT", "committed before the stall");

    let mut f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"stall","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1), // max_attempts=1 → a single stalled attempt ends the task
    );
    f.cfg.workers[0].cli = work_then_hang_agent(&f.dir).to_string_lossy().to_string();
    f.st.agent_stall_s = 1; // the stall window (the stub hangs 2000ms)
    f.st.agent_timeout_s = 60;

    // The agent committed REAL work before it stalled, and the gate accepts
    // that work: the non-zero exit is transport noise, the gate is the
    // contract, so the campaign MERGES it instead of archiving it as failed.
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(
        code, 0,
        "committed work + green gate ⇒ merged, campaign done"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(f.repo.join("DONE.txt").exists(), "work merged to main");
    assert!(archived_refs(&f.repo).is_empty(), "merged, not archived");

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
}

/// THE stall path with a work that does NOT satisfy the gate: the committed
/// work is judged by the gate (not blindly archived), the task fails, and the
/// attempt branch is kept for a gate-only retry — the paid-for work survives.
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#the-work-survives-every-failure-path
#[cfg(unix)]
#[test]
fn a_stalled_attempt_with_red_gate_keeps_its_committed_branch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_HANG_MS");
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    std::env::set_var("FAKE_AGENT_OUT", "committed before the stall");

    let mut f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"stall red gate","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("NEVER.txt") // gate demands a file the agent never made
        ),
        &worker_json(1),
    );
    f.cfg.workers[0].cli = work_then_hang_agent(&f.dir).to_string_lossy().to_string();
    f.st.agent_stall_s = 1;
    f.st.agent_timeout_s = 60;

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "red gate ⇒ task fails");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert!(
        st["A"].last_error.as_deref().unwrap_or("").contains("gate"),
        "gate failure named: {:?}",
        st["A"].last_error
    );
    // NOT merged (gate lied to no one) and NOT lost: the attempt branch (with
    // its committed DONE.txt) survives for a gate-only retry.
    assert!(!f.repo.join("DONE.txt").exists(), "not merged on failure");
    worktree_branch_holds_done(&f);

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
}

/// The attempt branch still carries the committed DONE.txt after the cleanup
/// that follows a gate failure on the non-reused path.
fn worktree_branch_holds_done(f: &Fixture) {
    let out = std::process::Command::new("git")
        .args(["show", "tf/A:DONE.txt"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "attempt branch must still contain DONE.txt: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// THE total-timeout failure path: with the stall watchdog DISABLED
/// (`agent_stall_s=0`), a worker that commits and then runs past
/// `agent_timeout_s` is killed — the same `!agent_out.passed()` arm. The
/// committed work is judged by the gate (green ⇒ merge), never lost.
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#a-timed-out-agent-s-committed-work-is-judged-by-the-gate
// spec: worktree/rejected-work-is-preserved-on-an-archived-branch#the-work-survives-every-failure-path
#[cfg(unix)]
#[test]
fn a_timed_out_attempt_merges_its_committed_work_when_gate_passes() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_HANG_MS");
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_ENV,FAKE_AGENT_ENV_NAMES",
    );
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    std::env::set_var("FAKE_AGENT_OUT", "committed before the timeout");

    let mut f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"timeout","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    f.cfg.workers[0].cli = work_then_hang_agent(&f.dir).to_string_lossy().to_string();
    f.st.agent_stall_s = 0; // watchdog off: the TOTAL timeout is the bound under test
    f.st.agent_timeout_s = 1; // the stub hangs 2000ms, so the total timeout fires first

    // Committed work + green gate ⇒ merged despite the kill.
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "committed work + green gate ⇒ merged");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(f.repo.join("DONE.txt").exists(), "work merged to main");
    assert!(archived_refs(&f.repo).is_empty(), "merged, not archived");

    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
}

/// Seed an archived rejected branch `tf/<id>-rejected-<ts>` off the fixture
/// repo's current base, carrying a committed `file` = `content` and leaving
/// the checkout back on `main`. Models exactly what round 11's failure paths
/// leave on disk when an attempt is rejected.
fn seed_archived_branch(repo: &Path, id: &str, ts: u64, file: &str, content: &str) {
    let branch = format!("tf/{id}");
    git(repo, &["checkout", "-b", &branch]);
    std::fs::write(repo.join(file), content).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-m", "agent work"]);
    git(repo, &["branch", &format!("tf/{id}-rejected-{ts}")]);
    git(repo, &["checkout", "main"]);
    // Production's failure cleanup deletes the original attempt branch after
    // archiving; only the rejected copy survives.
    git(repo, &["branch", "-D", &branch]);
}

/// The r14 archive form `<prefix>/<id>-rejected-<attempt>-<ts>`, which is
/// what `af` writes now. Recovery parses the attempt back out to pair the
/// marker with the failed receipt.
fn seed_archived_branch_at_attempt(
    repo: &Path,
    id: &str,
    attempt: u32,
    ts: u64,
    file: &str,
    content: &str,
) {
    let branch = format!("tf/{id}");
    git(repo, &["checkout", "-b", &branch]);
    std::fs::write(repo.join(file), content).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-m", "agent work"]);
    git(
        repo,
        &["branch", &format!("tf/{id}-rejected-{attempt}-{ts}")],
    );
    git(repo, &["checkout", "main"]);
    git(repo, &["branch", "-D", &branch]);
}

/// THE core cost test for r13-auto-recover: `af run` must find an archived
/// rejected branch that satisfies the task's CURRENT scope and gate, re-run
/// the gate on it, merge it, and NEVER invoke the agent — the money for that
/// work was already spent by the attempt that archived it. The gate remains
/// the sole arbiter, so the merged content is exactly what the gate passed.
// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch
// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#an-in-scope-archive-is-reused-without-an-agent
// spec: cli/run-commands#pre-dispatch-reuse-never-re-pays-for-archived-work
#[test]
fn a_run_reuses_a_scope_compatible_archived_branch_without_paying_an_agent() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"reuse me","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // The archive already carries work the CURRENT scope allows and the
    // CURRENT gate accepts.
    seed_archived_branch(
        &f.repo,
        "A",
        1791259017,
        "DONE.txt",
        "example-agent: task complete\n",
    );

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    // The task reached Done from the ARCHIVE, not from a fresh attempt.
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done, "archived work landed");
    // The base contains the change …
    assert!(
        f.repo.join("DONE.txt").exists(),
        "base contains the archived change"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("DONE.txt"))
            .unwrap()
            .replace("\r\n", "\n")
            .replace("\r", "\n"),
        "example-agent: task complete\n"
    );
    // … and the archived branch was consumed (its content now lives in base).
    assert!(
        archived_refs(&f.repo).is_empty(),
        "archived branch removed after reuse: {:?}",
        archived_refs(&f.repo)
    );
    // THE point: the agent was NEVER invoked. `execute_attempt` appends the
    // marker `-- agent --` immediately before every spawn and reuse never
    // reaches that code, so the attempt log carries zero markers (it may not
    // even exist).
    let log =
        std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log")).unwrap_or_default();
    assert_eq!(
        log.matches("-- agent --").count(),
        0,
        "reuse must not pay an agent again:\n{log}"
    );
    // Reuse is not a NEW agent attempt: the archived work's failed receipt
    // already exists and reuse adds no second failed/merged receipt — it adds
    // exactly one NON-VERDICT `recovered` marker (r14-recovery-ledger),
    // measured 0.0s because no agent ran.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(
        receipts.len(),
        1,
        "reuse writes exactly one recovered receipt: {receipts:?}"
    );
    assert_eq!(receipts[0].outcome, "recovered");
    assert_eq!(receipts[0].wall_clock_s, 0.0, "no agent ran");
    assert!(
        !receipts[0].counts_as_verdict(),
        "recovery is not a verdict"
    );
}

/// Pre-dispatch reuse is a recovery too: it writes the same non-verdict
/// `recovered` receipt `af recover` writes, naming the ATTEMPT parsed from
/// the archived branch and the failed receipt's worker/model, with
/// wall-clock 0.0 and no agent spawn.
// spec: state/recovered-receipts
// spec: state/recovered-receipts#a-recovered-receipt-pairs-with-the-failed-attempt
#[test]
fn reuse_writes_a_recovered_receipt() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"reuse me","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    seed_archived_branch_at_attempt(
        &f.repo,
        "A",
        2,
        1791259017,
        "DONE.txt",
        "example-agent: task complete\n",
    );
    // The failed attempt that produced the archive, on disk before the run.
    Store::new(f.st.state_dir.clone())
        .append_receipt(&Receipt {
            task: "A".into(),
            attempt: 2,
            worker: "w1".into(),
            model: "gpt-4o".into(),
            wall_clock_s: 100.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 1,
            outcome: "failed".into(),
            error: Some("acceptance gate failed (exit 1): boom".into()),
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        })
        .unwrap();

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let merged_head = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "main"])
            .current_dir(&f.repo)
            .output()
            .expect("git must be available");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let recovered = receipts
        .iter()
        .find(|r| r.outcome == "recovered")
        .unwrap_or_else(|| panic!("reuse writes a recovered receipt: {receipts:?}"));
    assert_eq!(recovered.task, "A");
    assert_eq!(recovered.attempt, 2, "paired to the archived attempt");
    assert_eq!(recovered.worker, "w1", "names the failed attempt's worker");
    assert_eq!(recovered.model, "gpt-4o");
    assert_eq!(recovered.wall_clock_s, 0.0, "no agent ran");
    assert!(!recovered.counts_as_verdict());
    // Provenance: the recovery records the merge it performed (the commit
    // now heading main) and the proof of the gate it re-ran (silent pass →
    // exit 0, digest of the empty output).
    assert_eq!(recovered.receipt_version, 1);
    assert_eq!(
        recovered.af_version.as_deref(),
        Some(agentflow::version::current().as_str())
    );
    assert_eq!(
        recovered.commit.as_deref(),
        Some(merged_head.as_str()),
        "the recovered receipt names the merge commit it performed"
    );
    let gate = recovered
        .gate
        .as_ref()
        .expect("reuse re-ran the gate, so the proof is set");
    assert_eq!(gate.exit_code, Some(0));
    assert_eq!(gate.bytes, 0);
    assert_eq!(
        gate.sha256, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "the silent gate's proof digests its empty combined output"
    );
    // The agent was NEVER invoked (reuse reached no spawn marker).
    let log =
        std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log")).unwrap_or_default();
    assert_eq!(log.matches("-- agent --").count(), 0, "no agent: {log}");
}

// ---------------------------------------------------------------------------
// GitHub #7/#8 — gate-scheduling (GH78-REUSE-GATE): the pre-dispatch reuse
// gate runs OFF the dispatch loop (a slow gate must not stall unrelated ready
// tasks), and a kept branch's SHA is gated ONCE per run (the gate-only retry
// answers the pre-dispatch verdict from memory). Tests are named *reuse*.
// ---------------------------------------------------------------------------

/// Seed an archived branch AND keep the original attempt branch at the SAME
/// commit — the exact on-disk shape a kept-work failure leaves behind: the
/// attempt branch stays durable (so the next dispatch is a gate-only retry
/// on the kept commit) while the archived copy carries the same tip for the
/// pre-dispatch reuse path to re-validate (GH78 #8's double-gating setup).
fn seed_durable_branch_with_archive(
    repo: &Path,
    id: &str,
    attempt: u32,
    ts: u64,
    file: &str,
    content: &str,
) {
    let branch = format!("tf/{id}");
    git(repo, &["checkout", "-b", &branch]);
    std::fs::write(repo.join(file), content).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-m", "agent work"]);
    git(
        repo,
        &["branch", &format!("tf/{id}-rejected-{attempt}-{ts}")],
    );
    git(repo, &["checkout", "main"]);
    // Unlike `seed_archived_branch` the attempt branch is KEPT: a gate-only
    // retry must attach to the exact commit the archive points at.
}

/// GH78 #7: while task A's reuse gate is in flight (a 5 s gate — the
/// production `rust` gate is 12–20 min), a second ready task B DISPATCHES and
/// completes. The marker file written by the slow gate and by B's own gate
/// pins the order: `gate-A-start`, then `gate-B`, then `gate-A-end`. Under
/// the old synchronous reuse the loop was blocked for the whole gate, so B's
/// dispatch (and its gate) could only ever land AFTER `gate-A-end`; the
/// exact ordering is impossible without the re-validation off the loop. The
/// re-validation also consumes one parallel slot, so the same slow gate with
/// `max_parallel = 1` BLOCKS B — pinned by the sibling test below.
// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#the-reuse-gate-runs-off-the-dispatch-loop
// spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run#a-reuse-gate-occupies-a-parallel-slot
#[test]
fn reuse_gate_in_flight_does_not_stall_other_ready_tasks() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    // FAKE_AGENT_SLEEP_MS must reach the stub agent through the sandbox.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_SLEEP_MS",
    );
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE_B.txt");
    // B's agent holds 1 s before committing, widening the overlap window so
    // the ordering assertion has margins on both sides of the gate's sleep.
    std::env::set_var("FAKE_AGENT_SLEEP_MS", "1000");

    let markers = std::env::temp_dir().join(format!("af-reuse-markers-{}", std::process::id()));
    let _ = std::fs::remove_file(&markers);
    let m = markers.to_string_lossy().to_string();
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                    {{"id":"A","title":"slow gate","scope":["DONE_A.txt"],
                      "accept":"echo gate-A-start >> {m}; sleep 5; echo gate-A-end >> {m}; test -f DONE_A.txt"}},
                    {{"id":"B","title":"fast","scope":["DONE_B.txt"],
                      "accept":"test -f DONE_B.txt && echo gate-B >> {m}"}}
                ] }}"#
        ),
        &worker_json(2),
    );
    // A has a scope-compatible archive; its gate re-validates it and (on
    // pass) merges it — which is exactly the gate that must not stall B.
    seed_archived_branch(
        &f.repo,
        "A",
        1791259020,
        "DONE_A.txt",
        "example-agent: task complete\n",
    );

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    let lines: Vec<String> = std::fs::read_to_string(&markers)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "gate-A-start".to_string(),
            "gate-B".to_string(),
            "gate-A-end".to_string(),
        ],
        "B dispatched while A's reuse gate was still in flight"
    );
    // Both tasks landed: A through the archive (no agent ever ran for it),
    // B through a normal agent attempt.
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["B"].state, TaskState::Done);
    let log_a =
        std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log")).unwrap_or_default();
    assert_eq!(
        log_a.matches("-- agent --").count(),
        0,
        "A was reused, no agent: {log_a}"
    );
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 2, "A recovered + B merged: {receipts:?}");
    assert!(
        receipts
            .iter()
            .any(|r| r.task == "A" && r.outcome == "recovered")
            && receipts
                .iter()
                .any(|r| r.task == "B" && r.outcome == "merged"),
        "receipts: {receipts:?}"
    );
}

/// GH78 #7 pin on the slot accounting (gate-scheduling G3): a re-validation
/// consumes a parallel slot exactly like an attempt, so with `max_parallel =
/// 1` the second ready task must NOT dispatch while A's slow reuse gate is
/// in flight — B's gate can only run after `gate-A-end`.
// spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run#a-reuse-gate-occupies-a-parallel-slot
#[test]
fn reuse_gate_with_max_parallel_one_blocks_the_second_dispatch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE_B.txt");
    std::env::set_var("FAKE_AGENT_SLEEP_MS", "0");
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_OUT,FAKE_AGENT_SLEEP_MS",
    );
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");

    let markers = std::env::temp_dir().join(format!("af-reuse-markers-1-{}", std::process::id()));
    let _ = std::fs::remove_file(&markers);
    let m = markers.to_string_lossy().to_string();
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                    {{"id":"A","title":"slow gate","scope":["DONE_A.txt"],
                      "accept":"echo gate-A-start >> {m}; sleep 4; echo gate-A-end >> {m}; test -f DONE_A.txt"}},
                    {{"id":"B","title":"fast","scope":["DONE_B.txt"],
                      "accept":"test -f DONE_B.txt && echo gate-B >> {m}"}}
                ] }}"#
        ),
        &worker_json(2),
    );
    seed_archived_branch(
        &f.repo,
        "A",
        1791259021,
        "DONE_A.txt",
        "example-agent: task complete\n",
    );
    // One parallel slot: the re-validation holds it, so B waits for it.
    let mut st = f.st.clone();
    st.max_parallel = 1;

    assert_eq!(run::run_loop(&f.cfg, &st, &RunOptions::default()), 0);

    let lines: Vec<String> = std::fs::read_to_string(&markers)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "gate-A-start".to_string(),
            "gate-A-end".to_string(),
            "gate-B".to_string(),
        ],
        "the re-validation's slot blocks B: B may only dispatch after gate-A-end"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["B"].state, TaskState::Done);
}

/// GH78 #8: one gate verdict per commit per run. A kept branch whose SHA was
/// already gated (and declined) by the pre-dispatch reuse path is answered
/// from memory when the gate-only retry attaches to the SAME commit — the
/// gate script runs EXACTLY ONCE for that SHA, and the retry's failure tail
/// is byte-identical to the reuse decline's. A counting gate writes the SHA
/// it ran on; the assertion is a single line (== the kept branch's tip).
// spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run
// spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run#a-commit-is-gated-once-per-run
#[test]
fn reuse_kept_branch_sha_is_gated_once_per_run() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");

    let count = std::env::temp_dir().join(format!("af-reuse-count-{}", std::process::id()));
    let _ = std::fs::remove_file(&count);
    let c = count.to_string_lossy().to_string();
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"gate once","scope":["DONE.txt"],
                    "accept":"sha=$(git rev-parse HEAD); echo \"$sha\" >> {c}; echo 'FAIL test_done_says_task_complete'; exit 1"}} ] }}"#
        ),
        &worker_json(1), // max_attempts = 1: the gate-only retry is the last attempt
    );
    // Kept work: the attempt branch `tf/A` survives at commit S AND an
    // archived copy of S exists for pre-dispatch reuse. The reuse gate fails
    // on S and declines; the retry then attaches to `tf/A` at the SAME S.
    seed_durable_branch_with_archive(&f.repo, "A", 1, 1791259022, "DONE.txt", "wrong\n");
    let sha_s = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "tf/A"])
            .current_dir(&f.repo)
            .output()
            .expect("git must be available");
        assert!(out.status.success(), "tf/A exists");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        2,
        "the one attempt fails at the gate; a failed task exits deadlock"
    );

    // THE assertion: the gate script ran exactly once, on the kept SHA.
    let gated = std::fs::read_to_string(&count).unwrap_or_default();
    assert_eq!(
        gated.trim(),
        sha_s,
        "exactly one gate invocation for the kept SHA {sha_s}: {gated:?}"
    );
    // The gate-only retry answered from memory: its log names the remembered
    // verdict for THAT sha, proving no second gate run happened.
    let log =
        std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log")).unwrap_or_default();
    assert!(
        log.contains(&format!(
            "-- gate verdict remembered for {sha_s} (exit 1): --"
        )),
        "the retry answers the pre-dispatch verdict from memory:\n{log}"
    );
    // The remembered failure renders byte-identically: the retry's `last_error`
    // starts with the SAME tail the reuse decline named (the attempt path may
    // append the preserved-work note that archives the kept branch before the
    // next full attempt), and the declined archive is left on disk (nothing
    // was merged).
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed, "{:?}", st["A"]);
    assert_eq!(st["A"].attempts, 1, "one attempt: the gate-only retry");
    let last_error = st["A"]
        .last_error
        .as_deref()
        .expect("the failed attempt records its error");
    assert!(
        last_error
            .starts_with("acceptance gate failed (exit 1): FAIL test_done_says_task_complete"),
        "the remembered failure's tail renders byte-identically: {last_error}"
    );
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "one failed attempt reaped: {receipts:?}");
    assert_eq!(receipts[0].outcome, "failed");
    let receipt_error = receipts[0]
        .error
        .as_deref()
        .expect("receipt carries the error");
    assert!(
        receipt_error
            .starts_with("acceptance gate failed (exit 1): FAIL test_done_says_task_complete"),
        "{receipt_error}"
    );
    assert!(
        !archived_refs(&f.repo).is_empty(),
        "the declined archive stays for recover/clean"
    );
}

// ---------------------------------------------------------------------------
// GitHub #6 — a declined pre-dispatch reuse names the gate's evidence
// (requirement "A declined reuse names the gate's evidence"). One test per
// scenario, next to the reuse tests above.
// ---------------------------------------------------------------------------

/// An acceptance gate that fails with a NAMED test while DONE.txt holds the
/// wrong content, and passes once the stub agent's summary lands. POSIX sh —
/// the gate runner's shell on every platform af supports (gate::shell).
fn gate_cmd_named_test() -> &'static str {
    "grep -q 'task complete' DONE.txt || { echo 'FAIL test_done_says_task_complete'; exit 1; }"
}

/// The decline line's tail for that gate: the gate's bounded output.
const NAMED_TEST_TAIL: &str = "FAIL test_done_says_task_complete";

/// Spawn the REAL `af` binary against the fixture and return (exit code,
/// combined output) — the same env-var layering as tests/cli.rs. The run log
/// is the loop's stdout, so this is the only way a test can read the decline
/// line; an in-process `run_loop` cannot capture its own `println!`s.
fn run_af_binary(f: &Fixture, args: &[&str]) -> (i32, String) {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_af"));
    cmd.args(args);
    // Hermetic child: scrub every inherited AF_*/TF_* variable first, then
    // layer this fixture's config on top (the fixture's absolute paths win).
    for (k, _) in std::env::vars() {
        if k.starts_with("AF_") || k.starts_with("TF_") {
            cmd.env_remove(&k);
        }
    }
    cmd.env("AF_TASKS_JSON", &f.st.tasks_file)
        .env("AF_WORKERS_JSON", &f.st.workers_file)
        .env("AF_STATE_DIR", &f.st.state_dir)
        .env("AF_REPO_DIR", &f.st.repo_dir)
        .env("AF_WORKTREE_ROOT", &f.st.worktree_root);
    let out = cmd.output().expect("spawn af");
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The `reuse rejected <branch>: ...` line a gate decline records, as the
/// dispatched agent receives it: read out of the attempt prompt (the prompt
/// is rendered from the PERSISTED status, so finding the line there proves
/// the verdict was persisted before the agent was dispatched).
fn decline_line_in_prompt(state_dir: &Path, id: &str) -> String {
    let prompt = std::fs::read_to_string(state_dir.join("prompts").join(format!("{id}.md")))
        .expect("dispatched prompt exists");
    prompt
        .lines()
        .find(|l| l.starts_with("reuse rejected "))
        .unwrap_or_else(|| panic!("decline line in prompt:\n{prompt}"))
        .to_string()
}

/// GitHub #6, scenario "a gate decline prints the failing test": a
/// pre-dispatch reuse that re-gates an archived branch and loses names the
/// gate's evidence in the run log — the branch, the exit status and the
/// failing test — exactly once per candidate archive, and the recorded
/// `last_error` starts with `reuse rejected <branch>:`. The archived branch
/// stays, no attempt is spent by the decline, and no receipt is written for
/// it. Runs the real binary because the run log is the loop's stdout.
// spec: lifecycle/a-declined-reuse-names-the-gate-s-evidence#a-gate-decline-prints-the-failing-test
#[test]
fn a_gate_decline_prints_the_failing_test() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"decline me","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd_named_test()
        ),
        &worker_json(1),
    );
    // The archive is IN scope but its DONE.txt holds the wrong content, so
    // the re-run gate fails naming the test that failed.
    seed_archived_branch(&f.repo, "A", 1791259017, "DONE.txt", "wrong content\n");

    let (code, out) = run_af_binary(&f, &["run"]);

    // The fresh agent satisfies the goal, so the run itself is green.
    assert_eq!(code, 0, "the dispatched agent lands the work: {out}");
    // THE line: branch + gate exit status + failing test, exactly once.
    let expected = format!(
        "archived branch tf/A-rejected-1791259017 rejected: gate failed (exit 1): {NAMED_TEST_TAIL}"
    );
    assert_eq!(
        out.matches(expected.as_str()).count(),
        1,
        "one evidence-bearing decline per candidate archive: {out}"
    );
    assert!(
        !out.contains("rejected: gate failed; dispatching agent"),
        "the decline names evidence, not a bare category: {out}"
    );
    // The decline spent no attempt: the agent dispatches as attempt 1.
    assert!(
        out.contains("A dispatch on w1 (gpt-4o) [attempt 1]"),
        "decline spent no attempt: {out}"
    );
    // The declined archive stays for a later recover/clean; the recovery
    // ledger gains nothing (nothing was merged by the decline).
    assert_eq!(
        archived_refs(&f.repo).len(),
        1,
        "declined archive left in place: {:?}",
        archived_refs(&f.repo)
    );
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(
        receipts.len(),
        1,
        "no receipt for the decline: {receipts:?}"
    );
    assert_eq!(receipts[0].outcome, "merged", "{receipts:?}");
    // The recorded verdict: `last_error` starts with the decline prefix and
    // carries the same evidence the log line named (read through the
    // dispatched agent's prompt, which renders the persisted status).
    let declined = decline_line_in_prompt(&f.st.state_dir, "A");
    assert!(
        declined.starts_with("reuse rejected tf/A-rejected-1791259017:"),
        "decline prefix: {declined}"
    );
    assert!(
        declined.contains("gate exit 1: ") && declined.contains(NAMED_TEST_TAIL),
        "decline names the gate's evidence: {declined}"
    );
}

/// GitHub #6, scenario "the dispatched agent sees why the archive was
/// declined": the decline recorded in the READY task's `last_error` flows
/// into the dispatched prompt's previous-error section — and the prefix is
/// distinguishable from an attempt's own gate-failure line, so it never
/// contains the phrase that triggers the fresh-attempt fallback.
// spec: lifecycle/a-declined-reuse-names-the-gate-s-evidence#the-dispatched-agent-sees-why-the-archive-was-declined
#[test]
fn the_dispatched_agent_sees_why_the_archive_was_declined() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"decline me","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd_named_test()
        ),
        &worker_json(1),
    );
    seed_archived_branch(&f.repo, "A", 1791259017, "DONE.txt", "wrong content\n");

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    let declined = decline_line_in_prompt(&f.st.state_dir, "A");
    assert_eq!(
        declined,
        format!("reuse rejected tf/A-rejected-1791259017: gate exit 1: {NAMED_TEST_TAIL}"),
        "the previous-error section carries the decline verdict verbatim"
    );
    // The prefix is distinguishable from an attempt's own gate-failure line:
    // it must NOT contain the phrase the gate-failure fallback matches.
    assert!(
        !declined.contains("acceptance gate failed"),
        "a decline never triggers the fresh-attempt fallback: {declined}"
    );
    // The decline spent no attempt and wrote no receipt of its own: the run
    // is one agent attempt that merged, and the archive is still on disk.
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(st["A"].attempts, 1, "the decline spent no attempt");
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(
        receipts.len(),
        1,
        "no receipt for the decline: {receipts:?}"
    );
    assert_eq!(receipts[0].outcome, "merged", "{receipts:?}");
    assert_eq!(
        archived_refs(&f.repo).len(),
        1,
        "declined archive left in place: {:?}",
        archived_refs(&f.repo)
    );
}

/// GitHub #6, scenario "a scope decline still names the paths": an archive
/// that changes a path outside the task's CURRENT scope is declined with
/// that path in the run-log line, and the decline spends no attempt.
// spec: lifecycle/a-declined-reuse-names-the-gate-s-evidence#a-scope-decline-still-names-the-paths
#[test]
fn a_scope_decline_still_names_the_paths() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"widen me","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // The archive changes OUT.txt, which the task's CURRENT scope forbids.
    seed_archived_branch(&f.repo, "A", 1791259018, "OUT.txt", "foreign change\n");

    let (code, out) = run_af_binary(&f, &["run"]);

    assert_eq!(code, 0, "the dispatched agent lands in-scope work: {out}");
    // The scope decline names the offending path, exactly once.
    let expected =
        "archived branch tf/A-rejected-1791259018 rejected: out of scope: OUT.txt".to_string();
    assert_eq!(
        out.matches(expected.as_str()).count(),
        1,
        "scope decline names the path: {out}"
    );
    // The decline spent no attempt: the agent dispatches as attempt 1.
    assert!(
        out.contains("A dispatch on w1 (gpt-4o) [attempt 1]"),
        "decline spent no attempt: {out}"
    );
    // Nothing from the archive was merged, and the archive stays.
    assert!(
        !f.repo.join("OUT.txt").exists(),
        "out-of-scope change not merged"
    );
    assert_eq!(
        archived_refs(&f.repo).len(),
        1,
        "declined archive left in place: {:?}",
        archived_refs(&f.repo)
    );
}

/// The silent-gate twin (required behaviour): a gate that produces NO output
/// gives the attempt path's `(gate produced no output; exit <code>)` body,
/// and a gate that dies without an exit status (a timeout kill) renders the
/// status as `-` — in the log line and in `last_error` alike.
#[test]
fn a_silent_gate_decline_names_the_no_output_marker() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("FAKE_AGENT_OUT");
    std::env::remove_var("AF_NO_REUSE");
    std::env::remove_var("TF_NO_REUSE");
    // A 1s accept timeout so the gate's `sleep 5` dies without output and
    // without an exit status; once the agent's work lands, the gate passes
    // without sleeping.
    let agent_escaped = AGENT.replace('\\', "\\\\");
    let workers = format!(
        r#"{{ "defaults": {{ "max_attempts": 1, "accept_timeout_s": 1 }},
            "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                            "enabled": true, "cli": "{agent_escaped}" }} ] }}"#
    );
    let f = fixture(
        r#"{ "tasks": [ { "id": "A", "title": "slow gate", "scope": ["DONE.txt"],
            "accept": "grep -q 'task complete' DONE.txt || sleep 5" } ] }"#,
        &workers,
    );
    seed_archived_branch(&f.repo, "A", 1791259019, "DONE.txt", "wrong content\n");

    let (code, out) = run_af_binary(&f, &["run"]);

    assert_eq!(code, 0, "the agent's work passes the fast gate: {out}");
    let expected = "archived branch tf/A-rejected-1791259019 rejected: gate failed (exit -): (gate produced no output; exit -)";
    assert_eq!(
        out.matches(expected).count(),
        1,
        "silent gate decline names the no-output marker with exit -: {out}"
    );
    assert_eq!(
        decline_line_in_prompt(&f.st.state_dir, "A"),
        "reuse rejected tf/A-rejected-1791259019: gate exit -: (gate produced no output; exit -)",
        "last_error carries the marker body and the `-` status"
    );
}

// ---------------------------------------------------------------------------
// T-AF-PRESERVE regression (native harness): a native agent failure (turn
// cap, timeout, provider error) that has already committed in-scope work must
// leave the ATTEMPT BRANCH durable for the next attempt — a gate-only retry
// — instead of `cleanup()` deleting the branch and re-paying the agent.
// `TF_NO_REUSE=1` turns OFF the pre-dispatch archive-reuse twin so this test
// exercises the durable-branch path itself (materialize → attach → gate).
// ---------------------------------------------------------------------------

/// Minimal stub OpenAI server: serves each queued (status, body) on one
/// incoming connection in order; excess connections get a 200 `{}` (the
/// native harness fails that, keeping a mis-sized fixture loud).
struct NativeStub {
    url: String,
}

impl NativeStub {
    fn spawn(responses: Vec<(u16, String)>) -> NativeStub {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let responses = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::from(responses),
        ));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let next = responses.lock().unwrap().pop_front();
                let (code, body) = next.unwrap_or((200, "{}".to_string()));
                // Drain ONE full request (headers + Content-Length body) so
                // the socket has no unread data when we close (Windows RSTs
                // otherwise and the client sees a transport error).
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let len = String::from_utf8_lossy(&buf[..end])
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        k.eq_ignore_ascii_case("content-length")
                                            .then(|| v.trim().parse::<usize>().ok())?
                                    })
                                    .unwrap_or(0);
                                let mut left = len.saturating_sub(buf.len() - (end + 4));
                                while left > 0 {
                                    match s.read(&mut chunk) {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            buf.extend_from_slice(&chunk[..n]);
                                            left = left.saturating_sub(n);
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                let reason = if code == 200 {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        NativeStub {
            url: format!("http://{addr}/v1"),
        }
    }
}

/// One canned native-harness turn that runs `command` through the bash tool.
fn native_bash_turn(command: &str) -> (u16, String) {
    let args = serde_json::json!({ "command": command }).to_string();
    (
        200,
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "bash", "arguments": args}}]}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string(),
    )
}

/// One canned final assistant turn (text, no tool calls — normal stop).
fn native_final_turn(text: &str) -> (u16, String) {
    (
        200,
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": text}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })
        .to_string(),
    )
}

fn native_worker_json(url: &str, max_attempts: u32, max_turns: u32) -> String {
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10, "agent_timeout_s": 60 }},
            "workers": [ {{ "name": "nat", "provider": "stub", "model": "stub-1",
                            "api_base": "{url}", "cli": "builtin", "max_turns": {max_turns},
                            "enabled": true }} ] }}"#
    )
}

// spec: lifecycle/execute-pipeline#native-failure-keeps-the-attempt-branch-durable
// spec: lifecycle/turn-cap-continuation-attempt#capped-attempt-with-healthy-tree-gets-one-continuation
#[test]
fn native_failure_keeps_durable_branch_for_gate_only_retry() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // Turn 1 commits the in-scope deliverable; turn 2 just proves the agent
    // kept going. With max_turns=2 the harness hits the TURN CAP after turn
    // 2 — a native failure whose committed work must survive. NEW
    // (run-hygiene): the healthy capped branch triggers a fresh CONTINUATION
    // agent run (spec: lifecycle/turn-cap-continuation-attempt), so attempt 2
    // is a fresh agent that recreates the deliverable and merges — NOT a
    // gate-only retry of the durable branch.
    let stub = NativeStub::spawn(vec![
        native_bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        native_bash_turn("echo more"),
        native_bash_turn("echo work > A.txt && git add A.txt && git commit -m w2"),
        native_final_turn("done"),
    ]);
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"touch a file","scope":["A.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("A.txt")
        ),
        &native_worker_json(&stub.url, 2, 2),
    );
    // TF_NO_REUSE=1: the pre-dispatch archive-reuse twin is off, so attempt 2
    // must be the fresh continuation rather than an archive reuse. Set around
    // run_loop only; e2e tests share the process-global env.
    std::env::set_var("TF_NO_REUSE", "1");
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    std::env::remove_var("TF_NO_REUSE");
    assert_eq!(code, 0, "continuation completes the run");

    // The retried work merged; the continuation restarted from a fresh tree.
    assert!(f.repo.join("A.txt").exists(), "retried work merged to main");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(
        st["A"].attempts, 2,
        "attempt 1 native fail + attempt 2 continuation"
    );

    // The attempt log proves attempt 2 was a FRESH continuation: no gate-only
    // marker, and the agent ran twice (attempt 1 + the continuation).
    let log =
        std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log")).unwrap_or_default();
    assert!(
        !log.contains("-- gate-only retry on committed agent work --"),
        "a healthy capped attempt must continue with a fresh agent, not a gate-only retry:\n{log}"
    );
    assert_eq!(
        log.matches("-- agent --").count(),
        2,
        "the agent ran twice (attempt 1 + continuation):\n{log}"
    );
    assert!(
        log.contains("harness: stop=TurnCap"),
        "attempt 1 died at the turn cap:\n{log}"
    );

    // Attempt 1's receipt names the archived copy (archiving still happens),
    // and the archived `-rejected-` copy survives the continuation + merge
    // (the success path cleans only the attempt branch).
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let mut sorted: Vec<_> = receipts.into_iter().filter(|r| r.task == "A").collect();
    sorted.sort_by_key(|r| r.attempt);
    assert_eq!(sorted.len(), 2, "one receipt per attempt: {sorted:?}");
    assert_eq!(sorted[0].attempt, 1);
    assert_eq!(sorted[0].outcome, "failed");
    assert!(
        sorted[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("work kept on branch tf/A-rejected-"),
        "native failure names the archived copy: {:?}",
        sorted[0].error
    );
    assert_eq!(sorted[1].attempt, 2);
    assert_eq!(sorted[1].outcome, "merged");
    let list = std::process::Command::new("git")
        .args(["branch", "--list", "tf/A-rejected-*"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let archives: Vec<String> = String::from_utf8_lossy(&list.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        archives.len(),
        1,
        "the archived copy survives: {archives:?}"
    );
}

/// T-AF-PRESERVE, the conditional side: a native failure with NOTHING to
/// keep (the agent never committed anything) must still clean up exactly as
/// before — branch and worktree both go — so a later attempt starts fresh.
/// This is the `kept == ""` arm of `cleanup_after_preserved`: when
/// `preserve_and_note` reports no archive, the durable-branch behaviour does
/// NOT kick in (the next attempt would have asked a fresh agent for work the
/// old attempt never produced, so the branch is dropped exactly as pre-fix).
// spec: lifecycle/execute-pipeline#native-failure-with-no-committed-work-cleans-up
#[test]
fn native_failure_with_no_committed_work_cleans_the_branch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // Two no-op turns (echo only — no commits, no dirty files), then the
    // turn cap fires: a native failure with NOTHING to keep.
    let stub = NativeStub::spawn(vec![
        native_bash_turn("echo more"),
        native_bash_turn("echo more"),
    ]);
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"no work","scope":["A.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("A.txt")
        ),
        &native_worker_json(&stub.url, 1, 2), // max_attempts=1, turn cap at 2
    );

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "native turn cap with no work fails the task");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    assert!(
        st["A"]
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("turn cap"),
        "failure names the turn cap: {:?}",
        st["A"].last_error
    );

    // Nothing was kept: NO `-rejected-` archive, and the attempt branch
    // itself is gone (the `kept == ""` arm ran the full cleanup).
    let list = std::process::Command::new("git")
        .args(["branch", "--list", "tf/A-rejected-*"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    let archives: Vec<String> = String::from_utf8_lossy(&list.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert!(
        archives.is_empty(),
        "nothing kept, nothing archived: {archives:?}"
    );
    let verify = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(
        !verify.status.success(),
        "attempt branch must be cleaned up (nothing to keep)"
    );
    // And the worktree dir is gone too (full cleanup, not remove_worktree_only).
    assert!(!f.st.worktree_root.join("A").exists());
}

// spec: state/cost-receipts#receipts-roundtrip-turns
#[test]
fn native_receipt_records_turns_and_token_split() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    // Two stub turns, each reporting usage 10/5/15 — the receipt must carry
    // the ACCUMULATED split (20/10/30) plus the turn count, not just totals.
    // Attempt 1 caps at turn 3 (max_turns=2) with healthy committed work →
    // the run-hygiene continuation arms; give attempt 2 two turns (recreate
    // the deliverable + final answer) so it merges. The FIRST A receipt stays
    // the capped attempt's (turns=2, 30 tokens, 20/10 split).
    let stub = NativeStub::spawn(vec![
        native_bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        native_bash_turn("echo done"),
        native_bash_turn("echo work > A.txt && git add A.txt && git commit -m w2"),
        native_final_turn("done"),
    ]);
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"touch a file","scope":["A.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("A.txt")
        ),
        &native_worker_json(&stub.url, 2, 2),
    );
    std::env::set_var("TF_NO_REUSE", "1");
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    std::env::remove_var("TF_NO_REUSE");
    assert_eq!(code, 0);
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").unwrap();
    assert_eq!(r.turns, Some(2), "turn count survives to the receipt");
    assert_eq!(r.tokens, Some(30), "total accumulates across round-trips");
    assert_eq!(
        r.prompt_tokens,
        Some(20),
        "prompt split accumulates across round-trips"
    );
    assert_eq!(
        r.completion_tokens,
        Some(10),
        "completion split accumulates across round-trips"
    );
}

/// Harness for the per-worker in-flight cap (config spec: "Per-worker
/// in-flight concurrency"). ONE worker, two independent tasks, the stub
/// agents sleeping `sleep_ms` so an overlap is comfortably observable;
/// `max_parallel: 2` so the global cap never binds — only the worker's own
/// `max_in_flight` can serialize the two. Returns whether A and B were ever
/// `running` at the same instant (polled from the orchestrator's own
/// persisted state), the run's wall time and the final state map.
fn two_tasks_on_one_worker(
    worker_extra: &str,
    sleep_ms: &str,
) -> (
    bool,
    std::time::Duration,
    std::collections::HashMap<String, agentflow::state::TaskStatus>,
) {
    let f = fixture(
        &format!(
            r#"{{ "tasks": [
                {{"id":"A","title":"alpha","scope":["A.txt"],"accept":"{ga}"}},
                {{"id":"B","title":"beta","scope":["B.txt"],"accept":"{gb}"}}
            ] }}"#,
            ga = gate_cmd("A.txt"),
            gb = gate_cmd("B.txt"),
        ),
        &format!(
            r#"{{ "defaults": {{ "max_attempts": 1, "accept_timeout_s": 10 }},
                 "workers": [
                    {{"name":"solo","provider":"p","model":"m","enabled":true,"cli":"{agent}"{extra}}}
                 ] }}"#,
            agent = AGENT.replace('\\', "\\\\"),
            extra = worker_extra,
        ),
    );
    // One model for both tasks, so each artifact is named after the TASK.
    std::env::set_var(
        "AF_AGENT_ENV_PASSTHROUGH",
        "FAKE_AGENT_EXIT,FAKE_AGENT_TOUCH,FAKE_AGENT_TOUCH_FROM_TASK,FAKE_AGENT_SLEEP_MS",
    );
    std::env::set_var("FAKE_AGENT_TOUCH_FROM_TASK", "1");
    std::env::set_var("FAKE_AGENT_SLEEP_MS", sleep_ms);

    let cfg = f.cfg.clone();
    let st = f.st.clone();
    let (tx, rx) = std::sync::mpsc::channel::<i32>();
    let t0 = std::time::Instant::now();
    std::thread::spawn(move || {
        let code = run::run_loop(&cfg, &st, &RunOptions::default());
        let _ = tx.send(code);
    });

    // Poll the persisted state for the WHOLE run: the negative case (one
    // slot) must never catch both running, so we cannot stop at the first
    // overlap.
    let store = Store::new(f.st.state_dir.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut saw_concurrent = false;
    let mut code: Option<i32> = None;
    while std::time::Instant::now() < deadline {
        let m = store.load();
        let running = |k: &str| {
            m.get(k)
                .map(|s| s.state == TaskState::Running)
                .unwrap_or(false)
        };
        saw_concurrent |= running("A") && running("B");
        if let Ok(c) = rx.try_recv() {
            code = Some(c);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let code = match code {
        Some(c) => c,
        None => rx
            .recv_timeout(std::time::Duration::from_secs(40))
            .expect("run completed"),
    };
    let elapsed = t0.elapsed();
    assert_eq!(code, 0, "run_loop must exit 0 (all done)");
    let final_state = store.load();
    std::env::remove_var("FAKE_AGENT_SLEEP_MS");
    std::env::remove_var("FAKE_AGENT_TOUCH_FROM_TASK");
    (saw_concurrent, elapsed, final_state)
}

/// A worker without `max_in_flight` has ONE slot: with the global cap at 2
/// and two ready tasks on a single worker, B can only start after A's attempt
/// is over — so the two are never `running` at the same instant and the run
/// costs at least both sleeps back to back. The lower bound is guaranteed by
/// the sleeps themselves (no upper bound: load can only make it longer).
// spec: config/per-worker-in-flight-concurrency
// spec: config/per-worker-in-flight-concurrency#the-default-is-one-in-flight-attempt-per-worker
#[test]
fn worker_without_max_in_flight_runs_one_attempt_at_a_time() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let (saw_concurrent, elapsed, final_state) = two_tasks_on_one_worker("", "600");
    assert!(
        !saw_concurrent,
        "a worker without max_in_flight must never run two attempts at once"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(1200),
        "B starts only after A's attempt is over: {elapsed:?}"
    );
    assert_eq!(final_state["A"].state, TaskState::Done);
    assert_eq!(final_state["B"].state, TaskState::Done);
    assert_eq!(final_state["A"].attempts, 1);
    assert_eq!(final_state["B"].attempts, 1);
}

/// `max_in_flight: 2` is two instances of the worker on one entry: the same
/// two tasks now overlap — observed from the persisted state, the only way
/// a real two-slot dispatcher can be told from a one-slot one.
// spec: config/per-worker-in-flight-concurrency
// spec: config/per-worker-in-flight-concurrency#an-explicit-instance-count-widens-the-pool
#[test]
fn max_in_flight_two_runs_two_attempts_on_one_worker() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let (saw_concurrent, _elapsed, final_state) =
        two_tasks_on_one_worker(r#","max_in_flight": 2"#, "1200");
    assert!(
        saw_concurrent,
        "max_in_flight 2 must let A and B run at the same instant on one worker"
    );
    assert_eq!(final_state["A"].state, TaskState::Done);
    assert_eq!(final_state["B"].state, TaskState::Done);
}

// ---------------------------------------------------------------------------
// Pinned merge target (spec: worktree/merge-target-is-pinned-per-attempt,
// lifecycle/dispatch-waits-for-a-clean-merge-target, worktree/merge-
// serialization#a-checkout-on-another-branch-never-receives-the-merge).
// ---------------------------------------------------------------------------

/// A scratch second repo `site` registered in repos.json as an OBJECT entry
/// pinning branch `main`, while its checkout sits on `feature/x` (which
/// carries a marker file `main` does not have — so a worktree wrongly cut
/// from the checkout's branch would drag that marker into the merge).
fn pinned_site_fixture(tasks_json: &str, workers_json: &str) -> (Fixture, PathBuf) {
    let f = fixture(tasks_json, workers_json);
    let site = f.dir.join("site");
    std::fs::create_dir_all(&site).unwrap();
    git(&site, &["init", "-b", "main"]);
    git(&site, &["commit", "--allow-empty", "-m", "init"]);
    // feature/x carries a marker main must never receive; the checkout STAYS
    // on feature/x — that is the situation under test.
    git(&site, &["checkout", "-b", "feature/x"]);
    std::fs::write(site.join("from-feature.txt"), "wrong base\n").unwrap();
    git(&site, &["add", "."]);
    git(&site, &["commit", "-m", "feature work"]);
    let config_dir = f.dir.join("config");
    std::fs::write(
        config_dir.join("repos.json"),
        format!(
            r#"{{"repos": {{"site": {{"path": "{}", "branch": "main"}}}}}}"#,
            site.to_string_lossy().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    // The pin rides the Config (`repo_branches`, populated by `load_full`
    // from the tasks file's sibling repos.json); AF_REPOS_JSON is also set
    // so the loop's hot reload resolves the same file for the repos map.
    std::env::set_var("AF_REPOS_JSON", config_dir.join("repos.json"));
    let repos = config::parse_repos(&config_dir.join("repos.json")).unwrap();
    let cfg = config::Config {
        repos: repos.paths,
        repo_branches: repos.branches,
        ..f.cfg.clone()
    };
    // `Fixture` implements Drop now, so it cannot be destructured to move
    // its fields into a replacement. Clone what the new one needs, then
    // FORGET the original: both share one `dir` on disk, and letting the
    // original drop would delete the tree the replacement is still using.
    let replacement = Fixture {
        dir: f.dir.clone(),
        repo: f.repo.clone(),
        cfg,
        st: f.st.clone(),
    };
    std::mem::forget(f);
    (replacement, site)
}

/// A pinned repo whose checkout is on another branch parks the dispatch —
/// no agent, no attempt, no receipt — and once the checkout is back on the
/// pinned branch the attempt runs, is cut from the PINNED branch (the
/// feature branch's marker never arrives), and merges into it.
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#a-checkout-on-another-branch-parks-a-pinned-task
// spec: worktree/merge-target-is-pinned-per-attempt#a-pinned-repo-cuts-and-merges-on-the-pinned-branch
#[test]
fn a_pinned_repo_parks_dispatch_until_the_checkout_is_back_on_the_pinned_branch() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    let (f, site) = pinned_site_fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","repo":"site","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(2),
    );
    let st = Store::new(f.st.state_dir.clone());
    // One dispatch cycle: parked, nothing spent.
    let _ = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            once: true,
            ..RunOptions::default()
        },
    );
    assert_eq!(
        st.load_receipts().len(),
        0,
        "no receipt: no attempt was spent on a moved checkout"
    );
    let parked_map = st.load();
    let parked = parked_map.get("A").expect("parked status is persisted");
    assert_eq!(parked.state, TaskState::Ready);
    assert_eq!(parked.attempts, 0, "parking costs no attempt");
    let msg = parked.last_error.as_deref().unwrap_or("");
    assert!(
        msg.contains("waiting: merge target on branch 'feature/x'")
            && msg.contains("campaign base is 'main'"),
        "status names both branches: {msg}"
    );
    assert!(
        !site.join("DONE.txt").exists(),
        "nothing was built or merged while parked"
    );

    // Operator checks the pinned branch back out → dispatch resumes, the
    // worktree is cut from `main` and the merge lands on `main`.
    git(&site, &["checkout", "main"]);
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let done_map = st.load();
    let done = done_map.get("A").expect("status after the run");
    assert_eq!(done.state, TaskState::Done);
    assert_eq!(
        done.base_branch.as_deref(),
        Some("main"),
        "the attempt's base branch is the pin, recorded for a restart"
    );
    assert!(
        site.join("DONE.txt").exists(),
        "merged into the pinned branch"
    );
    assert!(
        !site.join("from-feature.txt").exists(),
        "the worktree was cut from main, not from the branch the checkout is on"
    );
    assert_eq!(st.load_receipts().len(), 1, "exactly one attempt");
    std::env::remove_var("FAKE_AGENT_TOUCH");
    std::env::remove_var("AF_REPOS_JSON");
}

/// An UNPINNED repository dispatches on whatever branch the checkout has:
/// no parking, the worktree is cut from the observed branch and merges back
/// into it — and the observed branch is recorded in the run-state entry.
// spec: lifecycle/dispatch-waits-for-a-clean-merge-target#an-unpinned-repository-dispatches-on-whatever-branch-is-checked-out
// spec: worktree/merge-target-is-pinned-per-attempt#an-unpinned-repo-records-the-branch-it-observed
#[test]
fn an_unpinned_repo_dispatches_on_the_branch_it_observes_and_records_it() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(1),
    );
    // No repos.json at all: single-repo mode, nothing pinned. The checkout
    // sits on a feature branch — the attempt must build on THAT.
    git(&f.repo, &["checkout", "-b", "feature/x"]);
    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert_eq!(
        st["A"].base_branch.as_deref(),
        Some("feature/x"),
        "the observed branch is recorded as the attempt's base"
    );
    assert!(
        f.repo.join("DONE.txt").exists(),
        "merged into the branch the checkout is on"
    );
    std::env::remove_var("FAKE_AGENT_TOUCH");
}

/// The pin survives a restart: a run-state entry with persisted
/// `base_branch: "main"` resumes merge-only, and when the checkout has since
/// moved to `feature/x` the merge is REFUSED — `git merge` never runs, the
/// other branch receives no commit, the error names both branches, and the
/// attempt's branch (the paid-for work) survives for recovery.
// spec: worktree/merge-target-is-pinned-per-attempt#the-pin-survives-a-restart
// spec: worktree/merge-serialization#a-checkout-on-another-branch-never-receives-the-merge
#[test]
fn a_restarted_attempt_refuses_to_merge_when_the_checkout_moved_off_the_pinned_base() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("FAKE_AGENT_EXIT", "7"); // any agent re-run would fail loudly
    std::env::remove_var("FAKE_AGENT_TOUCH");
    let f = fixture(
        &format!(
            r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
            g = gate_cmd("DONE.txt")
        ),
        &worker_json(2),
    );
    // The dead attempt's committed work on tf/A, cut from main.
    git(&f.repo, &["checkout", "-b", "tf/A"]);
    std::fs::write(f.repo.join("DONE.txt"), "work from the dead attempt\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "attempt work"]);
    git(&f.repo, &["checkout", "main"]);
    // Restart state: gate passed (resume = merge-only), the attempt's base
    // branch recorded as main, budget spent.
    std::fs::create_dir_all(&f.st.state_dir).unwrap();
    std::fs::write(
        f.st.state_dir.join("run-state.json"),
        r#"{ "A": { "state": "running", "attempts": 2, "dispatched_attempt": 2,
                    "last_error": null, "phase": "gate_passed",
                    "base_branch": "main" } }"#,
    )
    .unwrap();
    // The checkout has since moved to another branch.
    git(&f.repo, &["checkout", "-b", "feature/x"]);

    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "the task cannot land while the checkout moved");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    let err = st["A"].last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("merge target moved")
            && err.contains("feature/x")
            && err.contains("'main'")
            && err.contains("check out 'main' before af merges"),
        "the refusal names both branches and the fix: {err}"
    );
    assert!(
        !f.repo.join("DONE.txt").exists(),
        "feature/x received no commit — the merge never ran"
    );
    assert!(
        !f.repo.join("notes.txt").exists(),
        "the working tree was not touched"
    );
    // The attempt's work survives on its own branch (no receipt, no retry:
    // exactly nothing was spent on the refusal).
    let verify = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(verify.status.success(), "tf/A still holds the work");
    assert!(
        Store::new(f.st.state_dir.clone())
            .load_receipts()
            .is_empty(),
        "a refused merge spends nothing"
    );
    std::env::remove_var("FAKE_AGENT_EXIT");
}

/// The merge-time guard itself (the backstop behind the pre-flight): with
/// the checkout on another branch, `worktree::merge` runs NOTHING — no merge
/// commit, no working-tree change — and returns the error naming both
/// branches. And `worktree::create` cuts from the PINNED start point even
/// while the checkout sits elsewhere.
// spec: worktree/merge-serialization#a-checkout-on-another-branch-never-receives-the-merge
#[test]
fn merge_onto_a_moved_checkout_is_refused_before_anything_runs() {
    use agentflow::worktree::{self, MergeLocks};

    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-e2e-pinmerge-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    // Identity repo-locally so the merge commit `merge_onto` creates has an
    // author, independent of the process environment.
    git(&repo, &["config", "user.name", "af test"]);
    git(&repo, &["config", "user.email", "af@test"]);
    git(&repo, &["commit", "--allow-empty", "-m", "init"]);
    let main_tip = |repo: &Path| {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let main_before = main_tip(&repo);

    // The checkout moves to feature/x; the pinned attempt is still cut from
    // main and lands its commit there.
    git(&repo, &["checkout", "-b", "feature/x"]);
    let wt_root = dir.join("wt");
    let wt = worktree::create_from(&repo, &wt_root, "T", "tf", Some("main")).expect("worktree");
    std::fs::write(wt.path.join("DONE.txt"), "work\n").unwrap();
    git(&wt.path, &["add", "."]);
    git(&wt.path, &["commit", "-m", "task work"]);
    let parent = std::process::Command::new("git")
        .args(["rev-parse", "tf/T^"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&parent.stdout).trim(),
        main_before,
        "the attempt branch was cut from the pinned branch, not the checkout's"
    );

    // Merging with the recorded base refuses: nothing runs, nothing changes.
    let locks = MergeLocks::new();
    let err = worktree::merge_onto(&repo, &wt.branch, "main", &locks, "merge T").unwrap_err();
    assert!(
        err.contains("merge target moved")
            && err.contains("'feature/x'")
            && err.contains("'main'")
            && err.contains("check out 'main' before af merges"),
        "error names both branches and the fix: {err}"
    );
    assert_eq!(main_tip(&repo), main_before, "feature/x got no commit");
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        "",
        "the working tree was not touched"
    );

    // Back on the recorded base, the same merge succeeds.
    git(&repo, &["checkout", "main"]);
    let commit =
        worktree::merge_onto(&repo, &wt.branch, "main", &locks, "merge T").expect("merges");
    assert!(!commit.is_empty(), "the merge commit is named");
    assert!(repo.join("DONE.txt").exists(), "merged once back on base");

    worktree::remove(&repo, &wt);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Blocked merges park instead of spending attempts (spec:
// worktree/a-blocked-merge-parks-the-attempt). The simplest way to block a
// merge mid-attempt is an acceptance gate that writes into the MAIN checkout
// (the tasks.json carries the checkout path): the gate runs after the agent
// and before the merge, so the attempt reaches the merge with a dirty
// target.
// ---------------------------------------------------------------------------

/// First-parent commit count of `main` in `repo`.
fn main_commit_count(repo: &Path) -> usize {
    let out = std::process::Command::new("git")
        .args(["rev-list", "--count", "main"])
        .current_dir(repo)
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// A gate that passes on the attempt's work AND dirties the main checkout
/// (an untracked `notes.txt` there) — the merge is then refused with
/// `merge target is dirty (notes.txt)`.
fn dirtying_gate(file: &str, repo: &Path) -> String {
    let notes = repo.join("notes.txt");
    #[cfg(windows)]
    {
        let n = notes.to_string_lossy().replace('/', "\\");
        format!("if exist {file} (echo dirty>>\"{n}\") else (exit 1)")
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        format!(
            "test -f {file} && echo dirty >> {notes}",
            notes = notes.display()
        )
    }
}

/// Wait until the state file shows task A parked with phase
/// `merge_blocked` (polling, bounded). Returns the persisted status.
fn wait_until_parked(f: &Fixture) -> agentflow::state::TaskStatus {
    let store = Store::new(f.st.state_dir.clone());
    for _ in 0..600 {
        if let Some(s) = store.load().get("A") {
            let parked = matches!(
                s.phase,
                Some(agentflow::state::AttemptPhase::MergeBlocked(_))
            );
            if parked {
                return s.clone();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("task A never parked with phase merge_blocked");
}

/// A gate-passing attempt whose checkout was dirtied mid-attempt (by the
/// gate itself, here) is PARKED, not failed: no receipt, the attempt count
/// stands, the phase journals `merge_blocked` naming the dirty path, and
/// the attempt branch + worktree stay under their own names (no
/// `rejected-` archive, no merge commit).
// spec: worktree/a-blocked-merge-parks-the-attempt#target-dirtied-mid-attempt-parks-instead-of-failing
// spec: worktree/merge-serialization#dirty-merge-target-never-loses-the-attempt
// spec: worktree/a-blocked-merge-parks-the-attempt-instead-of-spending-it#target-dirtied-mid-attempt-parks-instead-of-failing
#[test]
fn a_merge_blocked_mid_attempt_parks_instead_of_failing() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    let f = fixture(
        r#"{ "tasks": [ {"id":"A","title":"x","scope":["DONE.txt"],"accept":"PLACEHOLDER"} ] }"#,
        &worker_json(1),
    );
    // The gate command needs the checkout's REAL path, which only exists
    // once the fixture does — rebuild the config with it.
    let cfg = rebuild_cfg_with_gate(&f, &dirtying_gate("DONE.txt", &f.repo));
    // Same rule as `pinned_site_fixture`: the replacement shares the
    // original's `dir`, so the original must not run its Drop on it.
    let rebuilt = Fixture {
        dir: f.dir.clone(),
        repo: f.repo.clone(),
        cfg,
        st: f.st.clone(),
    };
    std::mem::forget(f);
    let f = rebuilt;

    let before = main_commit_count(&f.repo);
    let _ = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            once: true,
            ..RunOptions::default()
        },
    );
    let st = Store::new(f.st.state_dir.clone());
    let s = st.load()["A"].clone();
    assert_eq!(
        s.state,
        TaskState::Running,
        "a parked attempt is not judged: the task stays running"
    );
    let Some(agentflow::state::AttemptPhase::MergeBlocked(p)) = &s.phase else {
        panic!("phase must be merge_blocked, got {:?}", s.phase);
    };
    assert!(
        p.reason.contains("merge target is dirty") && p.reason.contains("notes.txt"),
        "the park payload names the dirty path: {}",
        p.reason
    );
    let err = s.last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("waiting: merge blocked") && err.contains("notes.txt"),
        "af status names the dirty path: {err}"
    );
    assert!(
        st.load_receipts().is_empty(),
        "no receipt: a blocked merge writes none and spends nothing"
    );
    assert_eq!(s.attempts, 1, "the park itself spends no attempt");
    assert_eq!(
        main_commit_count(&f.repo),
        before,
        "the merge never ran: main has no new commit"
    );
    assert!(
        !f.repo.join("DONE.txt").exists(),
        "the work never reached the base branch"
    );
    // The attempt branch + worktree stay under their OWN names.
    let branch = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "tf/A"])
        .current_dir(&f.repo)
        .output()
        .expect("git runs");
    assert!(branch.status.success(), "tf/A keeps the committed work");
    assert!(
        f.st.worktree_root.join("A").exists(),
        "the worktree is kept for the merge-only retry"
    );
    assert!(
        archived_refs(&f.repo).is_empty(),
        "a parked attempt is never archived as rejected"
    );
    std::env::remove_var("FAKE_AGENT_TOUCH");
}

/// Rebuild the fixture's config with `gate` as task A's accept command (the
/// tasks.json on disk is rewritten too, so a hot reload sees the same).
fn rebuild_cfg_with_gate(f: &Fixture, gate: &str) -> config::Config {
    let tasks_json = format!(
        r#"{{ "tasks": [ {{"id":"A","title":"x","scope":["DONE.txt"],"accept":"{g}"}} ] }}"#,
        g = gate.replace('\\', "\\\\").replace('"', "\\\"")
    );
    std::fs::write(f.st.tasks_file.clone(), tasks_json).unwrap();
    config::load(&f.st.tasks_file, &f.st.workers_file).unwrap()
}

/// THE payoff: a parked attempt lands BY ITSELF. Once the operator removes
/// the blocking edit, a later loop cycle merges the branch — no agent run,
/// no gate run — and the task completes exactly like a first-time merge:
/// `merged` receipt with the persisted spend and provenance, worktree and
/// branch cleaned up.
// spec: worktree/a-blocked-merge-parks-the-attempt#the-parked-merge-lands-by-itself
// spec: worktree/a-blocked-merge-parks-the-attempt-instead-of-spending-it#the-parked-merge-lands-by-itself
#[test]
fn a_parked_merge_lands_by_itself() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    let f = fixture(
        r#"{ "tasks": [ {"id":"A","title":"x","scope":["DONE.txt"],"accept":"PLACEHOLDER"} ] }"#,
        &worker_json(1),
    );
    let cfg = rebuild_cfg_with_gate(&f, &dirtying_gate("DONE.txt", &f.repo));
    // Same rule as `pinned_site_fixture`: the replacement shares the
    // original's `dir`, so the original must not run its Drop on it.
    let rebuilt = Fixture {
        dir: f.dir.clone(),
        repo: f.repo.clone(),
        cfg,
        st: f.st.clone(),
    };
    std::mem::forget(f);
    let f = rebuilt;

    // The operator un-blocks the merge the moment the attempt parks.
    let cleaner_repo = f.repo.clone();
    let cleaner_state = f.st.state_dir.clone();
    let cleaner = std::thread::spawn(move || {
        let store = Store::new(cleaner_state);
        for _ in 0..600 {
            if let Some(s) = store.load().get("A") {
                if matches!(
                    s.phase,
                    Some(agentflow::state::AttemptPhase::MergeBlocked(_))
                ) {
                    let _ = std::fs::remove_file(cleaner_repo.join("notes.txt"));
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });

    assert_eq!(
        run::run_loop(&f.cfg, &f.st, &RunOptions::default()),
        0,
        "the parked merge lands by itself: the run completes"
    );
    cleaner.join().unwrap();
    let st = Store::new(f.st.state_dir.clone());
    let s = st.load()["A"].clone();
    assert_eq!(s.state, TaskState::Done);
    assert_eq!(s.attempts, 1, "the merge-only retry spent no attempt");
    let receipts = st.load_receipts();
    assert_eq!(receipts.len(), 1, "exactly the landing attempt's receipt");
    let r = &receipts[0];
    assert_eq!(r.outcome, "merged");
    assert_eq!(
        r.worker, "w1",
        "the receipt names the parked attempt's worker"
    );
    assert_eq!(r.model, "gpt-4o", "the receipt names its model");
    assert!(
        r.gate.is_some(),
        "the gate proof captured before the park rides the merged receipt"
    );
    assert!(
        r.commit.as_deref().is_some_and(|c| !c.is_empty()),
        "the receipt names the merge commit the retry created"
    );
    assert!(
        r.base_commit.is_some(),
        "the merge base captured before the park rides the receipt"
    );
    assert!(
        r.wall_clock_s > 0.0,
        "the attempt's wall clock survived the park"
    );
    assert!(
        f.repo.join("DONE.txt").exists(),
        "the work landed on the base branch"
    );
    assert!(
        !f.repo.join("notes.txt").exists(),
        "the blocking edit is gone and nothing re-created it (no gate re-run)"
    );
    assert!(
        !f.st.worktree_root.join("A").exists() && archived_refs(&f.repo).is_empty(),
        "the landing cleans up worktree and branch, exactly like a first-time merge"
    );
    std::env::remove_var("FAKE_AGENT_TOUCH");
}

/// An untracked collision (the checkout holds an untracked file at a path
/// the attempt branch writes) is REPORTED, not retried with an agent: the
/// refusal lands in `last_error`, the attempt stays parked across retry
/// cycles (each re-park moves the due time back), no receipt is ever
/// written, and the agent is never re-dispatched.
///
/// Layering note: af's dirty-target guard (`merge_onto`'s porcelain check,
/// spec: worktree/merge-serialization) runs BEFORE `git merge`, so an
/// untracked file at a colliding path — porcelain `?? DONE.txt` — surfaces
/// as af's `merge target is dirty (DONE.txt)` refusal, not git's `untracked
/// working tree files would be overwritten`. Same park either way (both are
/// non-conflict refusals — see `worktree.rs`'s `merge_conflict` unit tests,
/// which classify git's own collision/hook messages as non-conflict); the
/// collision never reaches git, which is the point of the guard.
// spec: worktree/a-blocked-merge-parks-the-attempt#an-untracked-collision-is-reported-not-retried-with-an-agent
// spec: worktree/a-blocked-merge-parks-the-attempt-instead-of-spending-it#an-untracked-collision-is-reported-not-retried-with-an-agent
#[test]
fn an_untracked_collision_is_reported_not_retried_with_an_agent() {
    let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    std::env::remove_var("FAKE_AGENT_EXIT");
    std::env::set_var("FAKE_AGENT_TOUCH", "DONE.txt");
    let f = fixture(
        r#"{ "tasks": [ {"id":"A","title":"x","scope":["DONE.txt"],"accept":"PLACEHOLDER"} ] }"#,
        // retry_delay_s 1 (a workers.json `defaults` field): pace the
        // re-parks so the test can observe one.
        &format!(
            r#"{{ "defaults": {{ "max_attempts": 1, "accept_timeout_s": 10, "retry_delay_s": 1 }},
                "workers": [ {{ "name": "w1", "provider": "openai", "model": "gpt-4o",
                                "enabled": true, "cli": "{agent_escaped}" }} ] }}"#,
            agent_escaped = AGENT.replace('\\', "\\\\")
        ),
    );
    // The collision: the GATE (which runs after the agent, before the merge)
    // plants an untracked file at the exact path the attempt branch writes —
    // the operator's in-flight edit, from the merge's point of view. It must
    // appear mid-attempt: a collision present BEFORE dispatch would be a
    // pre-flight park (the dispatch never happens), not a blocked merge.
    let cfg = rebuild_cfg_with_gate(
        &f,
        &format!(
            "test -f DONE.txt && echo operator >> {repo}/DONE.txt",
            repo = f.repo.display()
        ),
    );
    // Same rule as `pinned_site_fixture`: the replacement shares the
    // original's `dir`, so the original must not run its Drop on it.
    let rebuilt = Fixture {
        dir: f.dir.clone(),
        repo: f.repo.clone(),
        cfg,
        st: f.st.clone(),
    };
    std::mem::forget(f);
    let f = rebuilt;

    let handle = {
        let cfg = f.cfg.clone();
        let st = f.st.clone();
        std::thread::spawn(move || run::run_loop(&cfg, &st, &RunOptions::default()))
    };
    // First park: the refusal (naming the collision path) in last_error.
    let first = wait_until_parked(&f);
    let due1 = match &first.phase {
        Some(agentflow::state::AttemptPhase::MergeBlocked(p)) => p.due_ts,
        other => panic!("expected merge_blocked, got {other:?}"),
    };
    let err = first.last_error.as_deref().unwrap_or("");
    assert!(
        err.contains("waiting: merge blocked") && err.contains("DONE.txt"),
        "the collision refusal is in last_error: {err}"
    );
    // Give the loop time for at least one re-park cycle, then stop it.
    std::thread::sleep(std::time::Duration::from_millis(2500));
    let second = wait_until_parked(&f);
    let due2 = match &second.phase {
        Some(agentflow::state::AttemptPhase::MergeBlocked(p)) => p.due_ts,
        other => panic!("expected merge_blocked, got {other:?}"),
    };
    assert!(
        due2 > due1,
        "each retry cycle re-parks with a NEW due time ({due1} → {due2})"
    );
    std::fs::write(f.st.state_dir.join("stop"), "").unwrap();
    assert_eq!(
        handle.join().unwrap(),
        3,
        "the run stops cleanly while the task stays parked"
    );

    let st = Store::new(f.st.state_dir.clone());
    let s = st.load()["A"].clone();
    assert!(
        st.load_receipts().is_empty(),
        "no receipt ever: the agent was not re-run and nothing was judged"
    );
    assert_eq!(s.attempts, 1, "no attempt spent across the retry cycles");
    assert_eq!(
        std::fs::read_to_string(f.repo.join("DONE.txt")).unwrap(),
        "operator\n",
        "the colliding file is exactly what the gate wrote — no retry touched it"
    );
    // Exactly ONE agent attempt ran (the log carries one attempt banner).
    let log =
        std::fs::read_to_string(f.st.state_dir.join("logs").join("A.log")).unwrap_or_default();
    assert_eq!(
        log.matches("== attempt ").count(),
        1,
        "the agent is not re-run for a parked attempt: {log}"
    );
    std::env::remove_var("FAKE_AGENT_TOUCH");
}

// --- split hint: two consecutive turn-cap deaths (af-selfimprove-r1 §4) ---

/// A hermetic board fixture — NO git repo, no agent: `status_board` only
/// reads `run-state.json` and `receipts/`, both of which a test seeds
/// directly through [`Store`].
struct BoardFixture {
    dir: PathBuf,
    cfg: config::Config,
    st: Settings,
}

impl BoardFixture {
    fn new(tasks: &[&str]) -> BoardFixture {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "af-e2e-board-{}-{}-{}",
            std::process::id(),
            "split",
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let rows: Vec<String> = tasks
            .iter()
            .map(|id| format!(r#"{{ "id": "{id}", "title": "t{id}", "accept": "true" }}"#))
            .collect();
        let tasks_json = format!(r#"{{ "tasks": [ {} ] }}"#, rows.join(", "));
        std::fs::write(config_dir.join("tasks.json"), &tasks_json).unwrap();
        std::fs::write(
            config_dir.join("workers.json"),
            r#"{ "workers": [ { "name": "w1", "provider": "openai", "model": "m", "enabled": true } ] }"#,
        )
        .unwrap();
        let cfg = config::load(
            &config_dir.join("tasks.json"),
            &config_dir.join("workers.json"),
        )
        .expect("fixture config loads");
        let st = Settings {
            repo_dir: dir.join("repo"),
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
            agent_timeout_s: 60,
            agent_stall_s: 0,
            max_wall_clock_s: 0,
            max_tokens: 0,
            sandbox_cmd: vec![],
        };
        BoardFixture { dir, cfg, st }
    }

    fn store(&self) -> Store {
        Store::new(self.st.state_dir.clone())
    }

    /// The board row for one task (the line starting with its id).
    fn row(&self, id: &str) -> String {
        run::status_board(&self.cfg, &self.st)
            .lines()
            .map(str::to_string)
            .find(|l| l.starts_with(id))
            .unwrap_or_else(|| panic!("task {id} is on the board"))
    }
}

impl Drop for BoardFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn board_receipt(task: &str, attempt: u32, ts: u64, error: Option<&str>) -> Receipt {
    Receipt {
        task: task.into(),
        attempt,
        worker: "w1".into(),
        model: "m".into(),
        wall_clock_s: 1.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts,
        outcome: if error.is_some() { "failed" } else { "merged" }.into(),
        error: error.map(str::to_string),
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

// spec: lifecycle/two-consecutive-turn-cap-deaths-emit-a-split-hint
// spec: lifecycle/two-consecutive-turn-cap-deaths-emit-a-split-hint#hint-at-two-consecutive-turn-caps
/// The status board tags a task whose LAST TWO attempts both died at the
/// turn cap (`harness: turn cap N reached` — the string the harness sets),
/// and stays quiet on one cap or on failures of another class.
#[test]
fn status_board_split_hint_at_two_consecutive_turn_caps() {
    let f = BoardFixture::new(&["TWO", "ONE", "OTHER"]);
    let store = f.store();
    // TWO: two consecutive turn-cap deaths — the split pattern.
    store
        .append_receipt(&board_receipt(
            "TWO",
            1,
            1,
            Some("harness: turn cap 16 reached"),
        ))
        .unwrap();
    store
        .append_receipt(&board_receipt(
            "TWO",
            2,
            2,
            Some("harness: turn cap 16 reached"),
        ))
        .unwrap();
    // ONE: a single turn cap is bad luck, not a pattern.
    store
        .append_receipt(&board_receipt(
            "ONE",
            1,
            3,
            Some("harness: turn cap 16 reached"),
        ))
        .unwrap();
    // OTHER: two failures, but of other classes — the cap is not involved.
    store
        .append_receipt(&board_receipt("OTHER", 1, 4, Some("agent exited 7")))
        .unwrap();
    store
        .append_receipt(&board_receipt(
            "OTHER",
            2,
            5,
            Some("acceptance gate failed (exit 1): error[E0308]"),
        ))
        .unwrap();

    let two = f.row("TWO");
    assert!(
        two.contains("[split?") && two.contains("consider deps"),
        "the two-consecutive-turn-cap task carries the split hint: {two}"
    );
    assert!(
        !f.row("ONE").contains("[split?"),
        "one turn cap is not the pattern: {}",
        f.row("ONE")
    );
    assert!(
        !f.row("OTHER").contains("[split?"),
        "two failures of other classes are not the pattern: {}",
        f.row("OTHER")
    );
    // The whole board carries exactly ONE split hint.
    let board = run::status_board(&f.cfg, &f.st);
    assert_eq!(board.matches("[split?").count(), 1, "{board}");
}

/// A cap that is NOT the last two (a third, different failure after two
/// caps) is history, not the pattern — the hint names the LAST TWO only.
// spec: lifecycle/two-consecutive-turn-cap-deaths-emit-a-split-hint#no-hint-at-one-turn-cap-or-other-failures
#[test]
fn status_board_split_hint_requires_the_last_two_not_just_any_two() {
    let f = BoardFixture::new(&["CAPS-THEN-OTHER", "INTERRUPTED-THEN-CAP"]);
    let store = f.store();
    // CAPS-THEN-OTHER: two caps, but the latest attempt died differently —
    // the last TWO are not both caps.
    store
        .append_receipt(&board_receipt(
            "CAPS-THEN-OTHER",
            1,
            1,
            Some("harness: turn cap 16 reached"),
        ))
        .unwrap();
    store
        .append_receipt(&board_receipt(
            "CAPS-THEN-OTHER",
            2,
            2,
            Some("harness: turn cap 16 reached"),
        ))
        .unwrap();
    store
        .append_receipt(&board_receipt("CAPS-THEN-OTHER", 3, 3, None))
        .unwrap();
    // INTERRUPTED-THEN-CAP: an interrupted attempt is not a `failed` cap.
    store
        .append_receipt(&Receipt {
            outcome: "interrupted".into(),
            ..board_receipt("INTERRUPTED-THEN-CAP", 1, 4, None)
        })
        .unwrap();
    store
        .append_receipt(&board_receipt(
            "INTERRUPTED-THEN-CAP",
            2,
            5,
            Some("harness: turn cap 16 reached"),
        ))
        .unwrap();

    assert!(
        !f.row("CAPS-THEN-OTHER").contains("[split?"),
        "the last attempt merged: the last two are not both caps: {}",
        f.row("CAPS-THEN-OTHER")
    );
    assert!(
        !f.row("INTERRUPTED-THEN-CAP").contains("[split?"),
        "an interrupted receipt is not a turn-cap death: {}",
        f.row("INTERRUPTED-THEN-CAP")
    );
}

/// The postmortem repeats the board's hint: a tiny receipt set in a tmp
/// state dir, walked exactly like a real campaign's — `split this task`
/// for the two-consecutive-cap task, nothing for one cap or other classes.
// spec: lifecycle/two-consecutive-turn-cap-deaths-emit-a-split-hint#postmortem-repeats-the-hint
#[test]
fn postmortem_repeats_the_split_hint() {
    let f = BoardFixture::new(&["TWO", "ONE", "OTHER"]);
    let store = f.store();
    let cap = Some("harness: turn cap 16 reached");
    store
        .append_receipt(&board_receipt("TWO", 1, 1, cap))
        .unwrap();
    store
        .append_receipt(&board_receipt("TWO", 2, 2, cap))
        .unwrap();
    store
        .append_receipt(&board_receipt("ONE", 1, 3, cap))
        .unwrap();
    store
        .append_receipt(&board_receipt("OTHER", 1, 4, Some("agent exited 7")))
        .unwrap();
    store
        .append_receipt(&board_receipt(
            "OTHER",
            2,
            5,
            Some("acceptance gate failed (exit 1): error[E0308]"),
        ))
        .unwrap();

    // The postmortem is python (stdlib only); drive its `findings()` the
    // same way the operator does — offline, over the receipt set only.
    let out = std::process::Command::new("python3")
        .env("PYTHONPATH", env!("CARGO_MANIFEST_DIR"))
        .args([
            "-c",
            "import sys\n\
             from pathlib import Path\n\
             from taskfile.postmortem import findings\n\
             print(\" \".join(f.id for f in findings(Path(sys.argv[1]))))",
        ])
        .arg(f.st.state_dir.clone())
        .output()
        .expect("python3 is available offline (stdlib only)");
    assert!(
        out.status.success(),
        "postmortem findings ran: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ids = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        ids.contains("split:TWO"),
        "the postmortem suggests splitting the two-cap task: {ids}"
    );
    assert!(
        !ids.contains("split:ONE"),
        "one cap is no suggestion: {ids}"
    );
    assert!(
        !ids.contains("split:OTHER"),
        "other failure classes are no suggestion: {ids}"
    );
}

// --- base visibility: BASE column + [base not adv] (SI-BASE-STATUS) ---

/// A scratch git repo on branch `main` with one commit, removed on drop.
/// The base-visibility tests need REAL repos: the flag is only conclusive
/// against a reachable checkout (feedback §15).
struct BaseGitRepo {
    dir: PathBuf,
}

impl BaseGitRepo {
    fn new(tag: &str) -> BaseGitRepo {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("af-e2e-base-{}-{tag}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = BaseGitRepo { dir: dir.clone() };
        r.git(&["init", "-b", "main"]);
        r.git(&["config", "user.name", "af test"]);
        r.git(&["config", "user.email", "af@test"]);
        std::fs::write(dir.join("f.txt"), "base\n").unwrap();
        r.git(&["add", "."]);
        r.git(&["commit", "-m", "init"]);
        r
    }

    /// git in the repo, asserting success.
    fn git(&self, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// git in the repo, returning trimmed stdout (asserts success).
    fn git_out(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A task branch `tf/<name>` carrying one commit, cut from `from`.
    fn task_branch(&self, name: &str, from: &str) {
        self.git(&["checkout", "-b", &format!("tf/{name}"), from]);
        std::fs::write(self.dir.join(format!("{name}.txt")), "work\n").unwrap();
        self.git(&["add", "."]);
        self.git(&["commit", "-m", &format!("af: {name} — the work")]);
    }
}

impl Drop for BaseGitRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A board fixture for the base-visibility tests: tasks.json rows carry the
/// `repo` field, the named repos resolve through `cfg.repos`, and the
/// default repo (`st.repo_dir`) is a path that DOES NOT exist — the
/// missing-repo case must stay silent, never a false flag.
struct BaseBoardFixture {
    dir: PathBuf,
    cfg: config::Config,
    st: Settings,
}

impl BaseBoardFixture {
    /// `tasks`: (id, repo name; "" = the default repo). `repos`: name → path.
    fn new(tasks: &[(&str, &str)], repos: &[(&str, &Path)]) -> BaseBoardFixture {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("af-e2e-baseboard-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let rows: Vec<String> = tasks
            .iter()
            .map(|(id, repo)| {
                format!(
                    r#"{{ "id": "{id}", "title": "t{id}", "accept": "true", "repo": "{repo}" }}"#
                )
            })
            .collect();
        std::fs::write(
            config_dir.join("tasks.json"),
            format!(r#"{{ "tasks": [ {} ] }}"#, rows.join(", ")),
        )
        .unwrap();
        std::fs::write(
            config_dir.join("workers.json"),
            r#"{ "workers": [ { "name": "w1", "provider": "openai", "model": "m", "enabled": true } ] }"#,
        )
        .unwrap();
        let mut cfg = config::load(
            &config_dir.join("tasks.json"),
            &config_dir.join("workers.json"),
        )
        .expect("fixture config loads");
        for (name, path) in repos {
            cfg.repos.insert((*name).to_string(), (*path).to_path_buf());
        }
        let st = Settings {
            repo_dir: dir.join("no-such-repo"), // never created: the missing-repo case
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
            agent_timeout_s: 60,
            agent_stall_s: 0,
            max_wall_clock_s: 0,
            max_tokens: 0,
            sandbox_cmd: vec![],
        };
        BaseBoardFixture { dir, cfg, st }
    }

    /// Seed the run-state with one `done` entry per task.
    fn seed(&self, bases: &[(&str, Option<&str>)]) {
        let mut m = std::collections::HashMap::new();
        for (id, base) in bases {
            m.insert(
                (*id).to_string(),
                TaskStatus {
                    budget_credit: 0,
                    interruptions: 0,
                    state: TaskState::Done,
                    attempts: 1,
                    last_error: None,
                    phase: None,
                    attempt_started_ts: None,
                    attempt_worker: None,
                    dispatched_attempt: None,
                    hint: None,
                    hint_budget: None,
                    cascade_top: false,
                    base_branch: base.map(|b| b.to_string()),
                },
            );
        }
        Store::new(self.st.state_dir.clone()).save(&m).unwrap();
    }

    fn receipt(&self, task: &str, commit: &str) {
        Store::new(self.st.state_dir.clone())
            .append_receipt(&Receipt {
                task: task.into(),
                attempt: 1,
                worker: "w1".into(),
                model: "m".into(),
                wall_clock_s: 1.0,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: 1,
                outcome: "merged".into(),
                error: None,
                cost_micros: None,
                contracts: None,
                failure_class: None,
                receipt_version: 1,
                af_version: None,
                base_commit: None,
                commit: Some(commit.into()),
                gate: None,
            })
            .unwrap();
    }

    /// The board row for one task (the line starting with its id).
    fn row(&self, id: &str) -> String {
        run::status_board(&self.cfg, &self.st)
            .lines()
            .map(str::to_string)
            .find(|l| l.starts_with(id))
            .unwrap_or_else(|| panic!("task {id} is on the board"))
    }

    fn board(&self) -> String {
        run::status_board(&self.cfg, &self.st)
    }
}

impl Drop for BaseBoardFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The `af status` board NAMES each task's pinned base branch (a `BASE`
/// column, `-` when unpinned) and flags `[base not adv]` only when the
/// latest merged receipt's commit is CONCLUSIVELY not in the base.
// spec: status/base-branch-visibility
#[test]
fn status_board_names_the_base_and_flags_base_not_advanced() {
    // alpha: the merge LANDED on main — the base advanced.
    let alpha = BaseGitRepo::new("alpha");
    alpha.task_branch("T-ADV", "main");
    alpha.git(&["checkout", "main"]);
    alpha.git(&["merge", "--no-ff", "tf/T-ADV", "-m", "af: T-ADV — merge"]);
    let adv_commit = alpha.git_out(&["rev-parse", "main"]);
    // beta: the work sits on tf/T-B and main NEVER moved — the §15 lie.
    let beta = BaseGitRepo::new("beta");
    beta.task_branch("T-NOT", "main");
    let not_commit = beta.git_out(&["rev-parse", "tf/T-NOT"]);

    let f = BaseBoardFixture::new(
        &[
            ("T-ADV", "alpha"),
            ("T-NOT", "beta"),
            ("T-UNMERGED", "alpha"),
            ("T-NOREPO", ""),
            ("T-UNPINNED", "alpha"),
            ("T-NOBRANCH", "alpha"),
            ("T-NOCOMMIT", "alpha"),
        ],
        &[("alpha", &alpha.dir), ("beta", &beta.dir)],
    );
    f.seed(&[
        ("T-ADV", Some("main")),
        ("T-NOT", Some("main")),
        ("T-UNMERGED", Some("main")),
        ("T-NOREPO", Some("main")),
        ("T-UNPINNED", None),
        ("T-NOBRANCH", Some("no-such-branch")),
        ("T-NOCOMMIT", Some("main")),
    ]);
    f.receipt("T-ADV", &adv_commit);
    f.receipt("T-NOT", &not_commit);
    // T-NOREPO: a receipt from a repo that is not reachable here — the
    // default repo path does not exist, so the check is inconclusive.
    f.receipt("T-NOREPO", &adv_commit);
    // T-NOBRANCH / T-NOCOMMIT: refs that do not resolve in alpha.
    f.receipt("T-NOBRANCH", &adv_commit);
    f.receipt("T-NOCOMMIT", "0123456789abcdef0123456789abcdef01234567");

    let board = f.board();
    // The header names the new column.
    assert!(
        board
            .lines()
            .any(|l| l.contains("BASE") && l.contains("TASK")),
        "the board carries a BASE column: {board}"
    );
    // The merged-and-landed task names its base and carries NO flag.
    let adv = f.row("T-ADV");
    assert!(adv.contains("main"), "the base is named per task: {adv}");
    assert!(
        !adv.contains("[base not adv]"),
        "the base DID advance: {adv}"
    );
    // The merged-but-not-advanced task carries the flag (§15 ask (c)).
    let not = f.row("T-NOT");
    assert!(
        not.contains("[base not adv]"),
        "a merged commit absent from the base is flagged: {not}"
    );
    assert!(not.contains("main"), "the base is still named: {not}");
    // No merge receipt → nothing to check → no flag.
    let unmerged = f.row("T-UNMERGED");
    assert!(
        !unmerged.contains("[base not adv]"),
        "an unmerged task is not flagged: {unmerged}"
    );
    // Missing repo → inconclusive → no flag, no error.
    let norepo = f.row("T-NOREPO");
    assert!(
        !norepo.contains("[base not adv]"),
        "a missing repo never flags: {norepo}"
    );
    // Unpinned base → `-`, no flag.
    let unpinned = f.row("T-UNPINNED");
    let cells: Vec<&str> = unpinned.split_whitespace().collect();
    assert_eq!(
        cells.get(2),
        Some(&"-"),
        "unpinned base renders `-`: {unpinned}"
    );
    assert!(!unpinned.contains("[base not adv]"), "{unpinned}");
    // Unresolvable branch / commit → inconclusive → no flag.
    assert!(
        !f.row("T-NOBRANCH").contains("[base not adv]"),
        "a missing base branch never flags"
    );
    assert!(
        !f.row("T-NOCOMMIT").contains("[base not adv]"),
        "a missing merge commit never flags"
    );
    // Exactly ONE flag on the whole board.
    assert_eq!(board.matches("[base not adv]").count(), 1, "{board}");
}

/// Multi-repo rendering (SI-BASE-STATUS test 4): two repos, two pinned
/// bases — each task's row names ITS OWN repo's base branch.
// spec: status/base-branch-visibility
#[test]
fn status_board_renders_two_repos_with_two_bases() {
    // alpha pins `main` and the merge landed there.
    let alpha = BaseGitRepo::new("mr-alpha");
    alpha.task_branch("T-ALPHA", "main");
    alpha.git(&["checkout", "main"]);
    alpha.git(&[
        "merge",
        "--no-ff",
        "tf/T-ALPHA",
        "-m",
        "af: T-ALPHA — merge",
    ]);
    let alpha_commit = alpha.git_out(&["rev-parse", "main"]);
    // beta pins `release/1`: the merge landed on the TASK branch, the base
    // `release/1` never moved.
    let beta = BaseGitRepo::new("mr-beta");
    beta.git(&["branch", "release/1"]);
    beta.task_branch("T-BETA", "release/1");
    let beta_commit = beta.git_out(&["rev-parse", "tf/T-BETA"]);

    let f = BaseBoardFixture::new(
        &[("T-ALPHA", "alpha"), ("T-BETA", "beta")],
        &[("alpha", &alpha.dir), ("beta", &beta.dir)],
    );
    f.seed(&[("T-ALPHA", Some("main")), ("T-BETA", Some("release/1"))]);
    f.receipt("T-ALPHA", &alpha_commit);
    f.receipt("T-BETA", &beta_commit);

    let alpha_row = f.row("T-ALPHA");
    assert!(
        alpha_row.contains("main") && !alpha_row.contains("[base not adv]"),
        "alpha's row names its own base, unflagged: {alpha_row}"
    );
    let beta_row = f.row("T-BETA");
    assert!(
        beta_row.contains("release/1") && beta_row.contains("[base not adv]"),
        "beta's row names ITS base and flags it: {beta_row}"
    );
    // The two bases never bleed into each other's rows.
    assert!(!alpha_row.contains("release/1"), "{alpha_row}");
    assert!(
        !beta_row.contains("main "),
        "beta's row is release/1 only: {beta_row}"
    );
}

/// The postmortem carries the same per-repo base line (SI-BASE-STATUS
/// test 3/4): `base <branch>: advanced` / `not advanced` per repo the
/// campaign touched, decided by the same ancestry check. Driven exactly
/// like the operator runs it — stdlib python over a scratch state dir.
// spec: status/base-branch-visibility
#[test]
fn postmortem_emits_the_base_line_per_repo() {
    // alpha: merged onto main — advanced. beta: base release/1 never got
    // the merge — not advanced.
    let alpha = BaseGitRepo::new("pm-alpha");
    alpha.task_branch("T-ALPHA", "main");
    alpha.git(&["checkout", "main"]);
    alpha.git(&[
        "merge",
        "--no-ff",
        "tf/T-ALPHA",
        "-m",
        "af: T-ALPHA — merge",
    ]);
    let alpha_commit = alpha.git_out(&["rev-parse", "main"]);
    let beta = BaseGitRepo::new("pm-beta");
    beta.git(&["branch", "release/1"]);
    beta.task_branch("T-BETA", "release/1");
    let beta_commit = beta.git_out(&["rev-parse", "tf/T-BETA"]);

    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-e2e-pm-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let state = dir.join("state");
    std::fs::create_dir_all(state.join("receipts")).unwrap();
    std::fs::write(
        state.join("run-state.json"),
        r#"{ "T-ALPHA": {"state": "done", "attempts": 1, "base_branch": "main"},
               "T-BETA": {"state": "done", "attempts": 1, "base_branch": "release/1"} }"#,
    )
    .unwrap();
    std::fs::write(
        state.join("receipts").join("a.json"),
        format!(r#"{{"task": "T-ALPHA", "attempt": 1, "outcome": "merged", "commit": "{alpha_commit}", "ts": 1}}"#),
    )
    .unwrap();
    std::fs::write(
        state.join("receipts").join("b.json"),
        format!(r#"{{"task": "T-BETA", "attempt": 1, "outcome": "merged", "commit": "{beta_commit}", "ts": 2}}"#),
    )
    .unwrap();
    let tasks_json = dir.join("tasks.json");
    std::fs::write(
        &tasks_json,
        r#"{"tasks": [{"id": "T-ALPHA", "repo": "alpha"}, {"id": "T-BETA", "repo": "beta"}]}"#,
    )
    .unwrap();
    let repos_json = dir.join("repos.json");
    std::fs::write(
        &repos_json,
        format!(
            r#"{{"repos": {{"alpha": "{}", "beta": {{"path": "{}", "branch": "release/1"}}}}}}"#,
            alpha.dir.display(),
            beta.dir.display()
        ),
    )
    .unwrap();

    // The function itself: one line per repo the campaign touched.
    let out = std::process::Command::new("python3")
        .env("PYTHONPATH", env!("CARGO_MANIFEST_DIR"))
        .args([
            "-c",
            "import sys\n\
             from pathlib import Path\n\
             from taskfile.postmortem import base_lines\n\
             state, tasks, repos = (Path(p) for p in sys.argv[1:4])\n\
             print(\"\\n\".join(base_lines(state, tasks_json=tasks, repos_json=repos)))",
        ])
        .arg(&state)
        .arg(&tasks_json)
        .arg(&repos_json)
        .output()
        .expect("python3 is available offline (stdlib only)");
    assert!(
        out.status.success(),
        "base_lines ran: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        lines.contains("base main: advanced"),
        "the landed merge is reported advanced: {lines}"
    );
    assert!(
        lines.contains("base release/1: not advanced"),
        "the stale base is flagged: {lines}"
    );
    assert!(!lines.contains("base release/1: unknown"), "{lines}");

    // The module's stdout (what the operator sees) carries the same lines.
    let out = std::process::Command::new("python3")
        .env("PYTHONPATH", env!("CARGO_MANIFEST_DIR"))
        .args(["-m", "taskfile.postmortem", "pm-campaign", "--state-dir"])
        .arg(&state)
        .args(["--tasks-json"])
        .arg(&tasks_json)
        .args(["--repos-json"])
        .arg(&repos_json)
        .output()
        .expect("python3 -m taskfile.postmortem runs");
    assert!(
        out.status.success(),
        "postmortem exits 0 on a clean state dir: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("base main: advanced") && text.contains("base release/1: not advanced"),
        "the postmortem report names both bases: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// SI-MIGRATE — the guided path for legacy state-* dirs: the status hint names
// the offending dirs with an exact `af campaign migrate` one-liner, and
// migrate itself moves the whole state dir out of the repo, rewrites the
// launcher and prints what moved. End-to-end through the real binary with
// scratch XDG homes — the same shapes the hint detects in a real repo.
// ---------------------------------------------------------------------------

// spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
// spec: campaign/campaign-home-layout#legacy-layout-hint
#[test]
fn campaign_migrate_is_the_guided_path_for_a_legacy_state_dir() {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-e2e-migrate-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "-c",
            "user.name=af test",
            "-c",
            "user.email=af@test",
            "commit",
            "-m",
            "init",
        ],
    );
    // A legacy state dir in the repo root: the gitignored shapes the hint
    // detects (run-state.json + receipts/, plus prompts/logs it must move).
    let legacy = repo.join("state-wo-demo");
    std::fs::create_dir_all(legacy.join("receipts")).unwrap();
    std::fs::create_dir_all(legacy.join("prompts")).unwrap();
    std::fs::create_dir_all(legacy.join("logs")).unwrap();
    std::fs::write(legacy.join("run-state.json"), "{}").unwrap();
    std::fs::write(legacy.join("receipts/r.json"), "{\"task\":\"t1\"}").unwrap();
    std::fs::write(legacy.join("prompts/t1.md"), "# prompt").unwrap();
    std::fs::write(legacy.join("logs/run.log"), "log\n").unwrap();
    // Named `<stripped>-launch.sh` (still found by migrate's candidate list)
    // so it does not itself look like a legacy `state-*` entry.
    let launcher = repo.join("wo-demo-launch.sh");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/bash\nexport AF_STATE_DIR=\"{}\"\naf run\n",
            legacy.display()
        ),
    )
    .unwrap();

    // Hermetic child env: scratch XDG homes, no AF_*/TF_* pins.
    let cmd = |args: &[&str]| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_af"));
        c.args(args).current_dir(&repo);
        for (k, _) in std::env::vars() {
            if k.starts_with("AF_") || k.starts_with("TF_") {
                c.env_remove(&k);
            }
        }
        c.env("HOME", dir.join("home"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_STATE_HOME", dir.join("state"));
        c
    };
    let out = |mut c: std::process::Command| {
        let o = c.output().expect("spawn af");
        (
            o.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };

    // (a) The hint NAMES the legacy dir and hands the exact one-liner.
    let (code, text) = out(cmd(&["status"]));
    assert!(
        text.contains("1 legacy state entry"),
        "hint names the count: {text}"
    );
    assert!(
        text.contains("state-wo-demo") && text.contains("af campaign migrate state-wo-demo"),
        "hint names the dir + the invocation: {text}"
    );
    let _ = code; // status may fail on the empty config — the hint comes first.

    // (b) migrate is the guided path: whole state dir moves, launcher is
    // rewritten in the home, the old one delegates, the summary names what
    // moved — and the hint is gone afterwards.
    let (code, text) = out(cmd(&["campaign", "migrate", "state-wo-demo"]));
    assert_eq!(code, 0, "migrate exits 0: {text}");
    assert!(text.contains("migrated state-wo-demo"), "{text}");
    assert!(
        text.contains("moved: logs, prompts, receipts, run-state.json"),
        "dir-by-dir summary of what moved: {text}"
    );
    assert!(text.contains("now delegates to"), "delegate named: {text}");
    let home = dir.join("data/agentflow/campaigns/wo-demo");
    let state = dir.join("state/agentflow/campaigns/wo-demo");
    // (c) The files landed under the campaign home...
    assert!(state.join("run-state.json").is_file(), "run-state moved");
    assert!(state.join("receipts/r.json").is_file(), "receipts moved");
    assert!(state.join("prompts/t1.md").is_file(), "prompts moved");
    assert!(state.join("logs/run.log").is_file(), "logs moved");
    assert!(!legacy.exists(), "the repo root is clean");
    // ...and a legacy-launch.sh exists, referencing the NEW state dir.
    let sh = std::fs::read_to_string(home.join("legacy-launch.sh")).expect("legacy-launch.sh");
    assert!(
        sh.contains(&format!("AF_STATE_DIR=\"{}\"", state.display())),
        "legacy-launch.sh references the migrated state dir:\n{sh}"
    );
    assert!(
        !sh.contains(&format!("AF_STATE_DIR=\"{}\"", legacy.display())),
        "old path gone"
    );
    // The sibling launcher at its old location delegates to the home.
    let delegate = std::fs::read_to_string(&launcher).unwrap();
    assert!(
        delegate.contains(&format!("exec \"{}/legacy-launch.sh\"", home.display())),
        "delegate execs the home launcher: {delegate}"
    );
    // The hint no longer fires: the clutter is gone.
    let (_code, text) = out(cmd(&["status"]));
    assert!(
        !text.contains("legacy state"),
        "hint gone after migrate: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
