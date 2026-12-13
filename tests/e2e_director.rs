//! E2E tests for the director control loop (change
//! `2026-11-28-director-control-loop`): full `af run` against a scratch git
//! repository, the bundled `example_agent` as the task worker and a shell
//! stub as the director worker that answers from a scripted list. No
//! network, no LLM — the control loop's state machine is exercised offline
//! exactly as the spec requires (`director/director-work-is-offline-testable`).
//!
//! These tests mutate process-global env vars used by example_agent, so they
//! share one mutex and run logically serialized. POSIX only (shell stub).

#![cfg(unix)]

use agentflow::config::{self, Settings};
use agentflow::director::journal::{Record, FILE as JOURNAL};
use agentflow::run::{self, RunOptions};
use agentflow::state::Store;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ENV_GUARD: Mutex<()> = Mutex::new(());
const AGENT: &str = env!("CARGO_BIN_EXE_example_agent");

/// The director stub: every invocation bumps a counter, logs, and prints
/// line N of `director-answers.txt` (one JSON array per line). It never
/// touches the repository — the director advises.
const DIRECTOR_STUB: &str = r#"#!/bin/sh
d="$(dirname "$0")"
n=0
[ -f "$d/director.n" ] && n=$(cat "$d/director.n")
n=$((n+1))
echo "$n" > "$d/director.n"
echo "invoked $n" >> "$d/director.log"
sed -n "${n}p" "$d/director-answers.txt"
"#;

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
    /// Remove the fixture's scratch tree when the test ends — INCLUDING on a
    /// panicked assertion, which is the case that used to leak. The gate host
    /// runs out of inodes when these accumulate (636k of its 1M tmpfs inodes
    /// were leaked test scratch), so cleanup that only runs on the happy path
    /// is not cleanup. A directory that is already gone is not an error.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn journal(&self) -> Vec<Record> {
        agentflow::director::Journal::new(&self.st.state_dir).read_all()
    }
    fn director_invocations(&self) -> usize {
        std::fs::read_to_string(self.dir.join("director.log"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    fn prompt(&self, round: u32) -> String {
        std::fs::read_to_string(
            self.st
                .state_dir
                .join("prompts")
                .join(format!("director-{round}.md")),
        )
        .unwrap_or_default()
    }
    fn status_of(&self, id: &str) -> agentflow::state::TaskStatus {
        Store::new(self.st.state_dir.clone())
            .load()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }
    fn run(&self, no_director: bool) -> i32 {
        self.run_with(RunOptions {
            poll_secs: Some(1),
            no_director,
            ..Default::default()
        })
    }
    fn run_with(&self, opts: RunOptions) -> i32 {
        run::run_loop(&self.cfg, &self.st, &opts)
    }
}

/// `tasks_json` is the task list; `goal` is the JSON object for the `goal`
/// block (`None` = no goal). `answers` seeds the director's script (one
/// JSON array per line; a missing line answers empty → the stub prints
/// nothing, i.e. an unparseable response).
#[allow(clippy::too_many_arguments)]
fn fixture(
    tasks_json: &str,
    goal: Option<&str>,
    max_attempts: u32,
    answers: &[&str],
    agent_env: &[(&str, &str)],
) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut passthrough = vec![
        "FAKE_AGENT_EXIT",
        "FAKE_AGENT_TOUCH",
        "FAKE_AGENT_OUT",
        "FAKE_AGENT_TOUCH_FROM_TASK",
        "FAKE_AGENT_JSON",
        "FAKE_AGENT_JSON_TOKENS",
    ];
    passthrough.extend(agent_env.iter().map(|(k, _)| *k));
    std::env::set_var("AF_AGENT_ENV_PASSTHROUGH", passthrough.join(","));
    // Start from a clean stub knob set, then apply what THIS test wants.
    for k in [
        "FAKE_AGENT_EXIT",
        "FAKE_AGENT_TOUCH",
        "FAKE_AGENT_OUT",
        "FAKE_AGENT_TOUCH_FROM_TASK",
        "FAKE_AGENT_JSON",
        "FAKE_AGENT_JSON_TOKENS",
    ] {
        std::env::remove_var(k);
    }
    for (k, v) in agent_env {
        std::env::set_var(k, v);
    }
    let dir = std::env::temp_dir().join(format!("af-dir-e2e-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::env::set_var("GIT_AUTHOR_NAME", "af test");
    std::env::set_var("GIT_AUTHOR_EMAIL", "af@test");
    std::env::set_var("GIT_COMMITTER_NAME", "af test");
    std::env::set_var("GIT_COMMITTER_EMAIL", "af@test");
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);

    // The director stub lives next to the config, outside the repo.
    std::fs::write(dir.join("director.sh"), DIRECTOR_STUB).unwrap();
    std::fs::write(
        dir.join("director-answers.txt"),
        answers.iter().map(|a| format!("{a}\n")).collect::<String>(),
    )
    .unwrap();

    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut tasks: serde_json::Value = serde_json::from_str(tasks_json).unwrap();
    if let Some(g) = goal {
        tasks["goal"] = serde_json::from_str(g).unwrap();
    }
    std::fs::write(
        config_dir.join("tasks.json"),
        serde_json::to_string_pretty(&tasks).unwrap(),
    )
    .unwrap();
    let stub = dir.join("director.sh");
    // A test that asks for the stub's JSON transcript gets a PRICED, json
    // worker: 100k tokens × $10/M = $1.00 per attempt, so campaign spend is
    // measurable in dollars.
    let (w1_extra, w1_params) = if agent_env.iter().any(|(k, _)| *k == "FAKE_AGENT_JSON") {
        (r#""output": "json", "price_per_mtok_usd": 10.0,"#, "")
    } else {
        ("", r#""params_b": 8,"#)
    };
    let workers = format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [
              {{ "name": "w1", "provider": "openai", "model": "gpt-4o", {w1_params} {w1_extra} "enabled": true, "cli": "{agent}" }},
              {{ "name": "boss", "provider": "openai", "model": "gpt-4o", "price_per_mtok_usd": 10.0, "enabled": true, "cli": "unused",
                 "command": "sh {stub} {{prompt}}" }}
            ] }}"#,
        agent = AGENT,
        stub = stub.display(),
        w1_extra = w1_extra,
        w1_params = w1_params,
    );
    std::fs::write(config_dir.join("workers.json"), workers).unwrap();

    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let st = Settings {
        repo_dir: repo,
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
    Fixture { dir, cfg, st }
}

fn tasks(ids: &[(&str, &str, &str, &str)]) -> String {
    // (id, deps, accept, scope)
    let list: Vec<serde_json::Value> = ids
        .iter()
        .map(|(id, deps, accept, scope)| {
            serde_json::json!({
                "id": id,
                "title": format!("task {id}"),
                "deps": deps.split(',').filter(|d| !d.is_empty()).collect::<Vec<_>>(),
                "scope": scope.split(',').filter(|d| !d.is_empty()).collect::<Vec<_>>(),
                "accept": accept,
            })
        })
        .collect();
    serde_json::json!({ "_meta": {}, "tasks": list }).to_string()
}

/// `done` is the shell command (quoted into JSON here).
fn goal_with(director: &str, done: &str) -> String {
    format!(
        r#"{{"statement":"ship the gap","done":{},"director":{director}}}"#,
        serde_json::json!(done)
    )
}

const GIVE_UP: &str = r#"[{"kind":"give_up","reason":"nothing to do"}]"#;

/// Guard + a fixture whose task worker writes `{task}.txt` per task.
fn setup(
    tasks_json: &str,
    goal: Option<&str>,
    max_attempts: u32,
    answers: &[&str],
    agent_env: &[(&str, &str)],
) -> (std::sync::MutexGuard<'static, ()>, Fixture) {
    let guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let f = fixture(tasks_json, goal, max_attempts, answers, agent_env);
    (guard, f)
}

const PER_TASK_TOUCH: &[(&str, &str)] = &[("FAKE_AGENT_TOUCH_FROM_TASK", "1")];

// spec: director/director-is-consulted-only-at-decision-points#no-consultation-while-work-is-progressing
#[test]
fn no_consultation_while_work_is_progressing() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", ""), ("t2", "t1", "true", "")]),
        Some(&goal_with(r#"{"worker":"boss"}"#, "true")),
        1,
        &[GIVE_UP],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(code, 0, "plain two-task campaign finishes green");
    assert_eq!(f.director_invocations(), 0, "director never invoked");
    assert!(
        !f.st.state_dir.join(JOURNAL).exists(),
        "director.jsonl stays empty/absent while work progresses"
    );
}

// spec: director/director-is-consulted-only-at-decision-points#exhausted-task-triggers-a-consultation
// spec: director/director-request-carries-the-campaign-state
#[test]
fn exhausted_task_triggers_exactly_one_consultation_naming_the_task_and_its_receipts() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "echo gate-says-no; false", "")]),
        Some(&goal_with(r#"{"worker":"boss"}"#, "true")),
        2,
        &[GIVE_UP, GIVE_UP],
        &[],
    );
    let code = f.run(false);
    assert_eq!(
        code, 2,
        "t1 failed, board deadlocked after the director gave up"
    );
    let j = f.journal();
    let exhausted: Vec<&Record> = j
        .iter()
        .filter(|r| r.reason == "retries_exhausted")
        .collect();
    assert_eq!(
        exhausted.len(),
        1,
        "exactly one consultation per exhaustion: {:?}",
        j.iter().map(|r| &r.reason).collect::<Vec<_>>()
    );
    let rec = exhausted[0];
    assert_eq!(rec.tasks["t1"].status, "failed");
    assert_eq!(rec.tasks["t1"].attempts, 2);
    assert!(
        rec.explanation.starts_with("t1 exhausted 2 attempt(s)"),
        "{}",
        rec.explanation
    );
    // The request names the task and its receipt history.
    let p = f.prompt(1);
    assert!(p.contains("REASON: retries_exhausted\n"), "{p}");
    assert!(
        p.contains("## Receipt history of the tasks in question\n")
            && p.contains("- t1 attempt 1 on w1 (failed)")
            && p.contains("- t1 attempt 2 on w1 (failed)")
            && !p.contains("- t1 attempt 3"),
        "{p}"
    );
    assert!(
        p.contains("ship the gap") && p.contains("Done when this command exits 0: `true`"),
        "{p}"
    );
    assert!(
        p.contains("## Remaining budget\n- consultations: 7 of 8 left\n"),
        "{p}"
    );
    assert_eq!(f.director_invocations(), 2, "then the deadlock consult");
    assert_eq!(j[1].reason, "deadlock");
    // The receipt under the synthetic id: the director's spend is accounted.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert_eq!(
        receipts.iter().filter(|r| r.task == "__director__").count(),
        2
    );
}

// spec: director/director-request-carries-the-campaign-state#request-names-the-blocking-reason
// spec: scheduling/deadlock-detection#deadlock-stands-when-the-director-adds-nothing
#[test]
fn deadlock_consultation_names_blocked_and_failed_tasks_then_exits_2() {
    let (_g, f) = setup(
        &tasks(&[
            ("t1", "", "echo gate-says-no; false", ""),
            ("t3", "t1", "true", ""),
        ]),
        Some(&goal_with(r#"{"worker":"boss"}"#, "true")),
        1,
        &[GIVE_UP, GIVE_UP],
        &[],
    );
    let code = f.run(false);
    assert_eq!(code, 2);
    let j = f.journal();
    assert_eq!(
        j.len(),
        2,
        "{:?}",
        j.iter().map(|r| &r.reason).collect::<Vec<_>>()
    );
    assert_eq!(j[0].reason, "retries_exhausted");
    assert_eq!(j[1].reason, "deadlock");
    assert_eq!(j[1].tasks["t3"].status, "ready");
    assert_eq!(j[1].tasks["t1"].status, "failed");
    let p = f.prompt(2);
    assert!(p.contains("REASON: deadlock\n"), "{p}");
    assert!(
        p.contains("t3 blocked by t1 failed: ") && p.contains("gate-says-no"),
        "{p}"
    );
    assert!(
        p.contains("- t1 attempt 1 on w1 (failed)"),
        "receipt history of the blocked chain: {p}"
    );
    assert!(
        p.contains("## Previous director actions\n- round 1 (retries_exhausted): gave up"),
        "{p}"
    );
    assert_eq!(f.director_invocations(), 2);
}

// spec: scheduling/deadlock-detection#director-gets-the-chance-to-unblock-a-deadlock
#[test]
fn director_adding_the_absent_dependency_unblocks_the_deadlock() {
    let answer = r#"[{"kind":"add_task","id":"t2","title":"the missing dependency","scope":["t2.txt"],"accept":"test -f t2.txt"}]"#;
    let (_g, f) = setup(
        &tasks(&[("t3", "t2", "true", "")]),
        Some(&goal_with(r#"{"worker":"boss"}"#, "true")),
        1,
        &[answer],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(
        code, 0,
        "run continues with the new task scheduled — not exit 2"
    );
    let j = f.journal();
    assert_eq!(j.len(), 1);
    assert_eq!(j[0].reason, "deadlock");
    assert!(j[0].actions[0].applied && j[0].actions[0].kind == "add_task");
    // The new task went through the ordinary pipeline and the blocked one followed.
    assert!(matches!(
        f.status_of("t2").state,
        agentflow::config::TaskState::Done
    ));
    assert!(matches!(
        f.status_of("t3").state,
        agentflow::config::TaskState::Done
    ));
    let cfg_after = config::load(&f.st.tasks_file, &f.st.workers_file).unwrap();
    assert_eq!(cfg_after.tasks.len(), 2, "tasks.json now carries t3 + t2");
    assert_eq!(f.director_invocations(), 1);
}

// spec: director/done-gate-decides-campaign-success#green-board-unmet-goal
// spec: cli/run-commands#no-director-keeps-the-goal-contract
// spec: director/director-can-be-disabled-per-run
#[test]
fn green_board_unmet_goal_exits_4_with_or_without_the_director() {
    let tasks = tasks(&[("t1", "", "true", "")]);
    let goal = goal_with(
        r#"{"worker":"boss"}"#,
        "if test -f gap.txt; then exit 0; else echo gap.txt: missing; exit 1; fi",
    );
    // With the director: it answers give_up → exit 4, done gate output last.
    let (g, f) = setup(&tasks, Some(&goal), 1, &[GIVE_UP], PER_TASK_TOUCH);
    let code = f.run(false);
    assert_eq!(code, 4);
    let j = f.journal();
    assert_eq!(j.len(), 1);
    assert_eq!(j[0].reason, "goal_unmet");
    assert!(j[0].actions[0].applied && j[0].actions[0].kind == "give_up");
    assert!(
        f.prompt(1)
            .contains("## Done gate\nLast output (exit non-zero):"),
        "request carries the gate output"
    );
    assert_eq!(f.director_invocations(), 1);
    // --no-director: no consultation, no journal, still exit 4.
    drop((g, j, f));
    let (_g, f) = setup(&tasks, Some(&goal), 1, &[GIVE_UP], PER_TASK_TOUCH);
    let code = f.run(true);
    assert_eq!(code, 4, "goal contract stays in force under --no-director");
    assert_eq!(f.director_invocations(), 0, "director worker not invoked");
    assert!(
        !f.st.state_dir.join(JOURNAL).exists(),
        "journal records nothing"
    );
}

// `--once` has no loop to act on an answer, so it never consults — but the
// goal contract stays: the done gate decides 0 vs 4 after the single round.
// spec: director/done-gate-decides-campaign-success#green-board-unmet-goal
// spec: director/director-can-be-disabled-per-run#no-director-keeps-the-goal-contract
#[test]
fn once_never_consults_but_the_done_gate_still_decides() {
    let tasks = tasks(&[("t1", "", "true", "")]);
    // Gate met by the one round's work → 0, no consultation, no journal.
    let (g, f) = setup(
        &tasks,
        Some(&goal_with(r#"{"worker":"boss"}"#, "test -f t1.txt")),
        1,
        &[],
        PER_TASK_TOUCH,
    );
    assert_eq!(
        f.run_with(RunOptions {
            once: true,
            poll_secs: Some(1),
            ..Default::default()
        }),
        0
    );
    assert_eq!(f.director_invocations(), 0);
    assert!(
        !f.st.state_dir.join(JOURNAL).exists(),
        "journal records nothing"
    );
    drop((g, f));
    // Gate not met → 4 (never 2: the board is green), still no consultation.
    let (_g, f) = setup(
        &tasks,
        Some(&goal_with(r#"{"worker":"boss"}"#, "test -f never.txt")),
        1,
        &[GIVE_UP],
        PER_TASK_TOUCH,
    );
    assert_eq!(
        f.run_with(RunOptions {
            once: true,
            poll_secs: Some(1),
            ..Default::default()
        }),
        4
    );
    assert_eq!(
        f.director_invocations(),
        0,
        "give_up script never runs under --once"
    );
    assert!(!f.st.state_dir.join(JOURNAL).exists());
}

// spec: director/done-gate-decides-campaign-success#director-closes-the-gap
// spec: director/director-work-is-offline-testable#scripted-director-drives-a-campaign-to-success
// spec: director/director-actions-are-validated-before-they-take-effect#new-task-goes-through-the-normal-pipeline
#[test]
fn scripted_director_closes_the_gap_and_the_run_exits_0() {
    let answer = r#"[{"kind":"add_task","id":"t9","title":"close the gap","scope":["t9.txt"],"accept":"test -f t9.txt","acceptance_prose":"t9.txt exists on main"}]"#;
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", "")]),
        Some(&goal_with(r#"{"worker":"boss"}"#, "test -f t9.txt")),
        1,
        &[answer],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(
        code, 0,
        "the added task runs, the done gate re-runs and passes"
    );
    let j = f.journal();
    assert_eq!(j.len(), 1, "exactly one consultation: {:?}", j);
    assert_eq!(j[0].reason, "goal_unmet");
    assert!(j[0].actions[0].applied);
    assert!(matches!(
        f.status_of("t9").state,
        agentflow::config::TaskState::Done
    ));
    // t9 was judged and merged like a hand-written task: a receipt with a
    // passing verdict exists for it.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    assert!(
        receipts
            .iter()
            .any(|r| r.task == "t9" && r.outcome == "merged"),
        "{receipts:?}"
    );
    assert!(
        f.st.repo_dir.join("t9.txt").exists(),
        "merged onto the base branch"
    );
    assert_eq!(f.director_invocations(), 1);
}

// spec: director/director-responses-are-typed-actions#malformed-response-is-ignored-not-fatal
#[test]
fn malformed_director_response_is_journaled_as_unparseable_and_not_fatal() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", "")]),
        Some(&goal_with(
            r#"{"worker":"boss"}"#,
            "if test -f gap.txt; then exit 0; else echo gap.txt: missing; exit 1; fi",
        )),
        1,
        &["I think you should add a task that writes gap.txt. Let me know!"],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(code, 4, "no action applied → the run proceeds as give_up");
    let j = f.journal();
    assert_eq!(j.len(), 1);
    assert_eq!(j[0].response_status, "unparseable");
    assert!(j[0].actions.is_empty());
    assert!(
        j[0].error.as_deref().unwrap_or("").contains("unparseable"),
        "{:?}",
        j[0].error
    );
    assert!(
        j[0].skipped.is_none(),
        "the director WAS consulted (a round was spent)"
    );
    assert_eq!(j[0].round, 1);
}

// spec: director/director-responses-are-typed-actions#partial-validity-applies-the-valid-part
// spec: director/director-activity-is-journaled#journal-records-ignored-actions
// spec: director/director-autonomy-is-bounded#new-task-budget-is-enforced
#[test]
fn partial_validity_applies_the_valid_part_and_journals_the_rest() {
    let answer = r#"[{"kind":"add_task","id":"t9","title":"close the gap","scope":["t9.txt"],"accept":"test -f t9.txt"},{"kind":"add_task","id":"t10","title":"spare","scope":["DONE.txt"],"accept":"true"},{"kind":"explode"}]"#;
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", "")]),
        Some(&goal_with(
            r#"{"worker":"boss","max_new_tasks":1}"#,
            "test -f t9.txt",
        )),
        1,
        &[answer],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(code, 0, "the valid add_task closes the gap");
    let j = f.journal();
    assert_eq!(j.len(), 1);
    let a = &j[0].actions;
    assert_eq!(a.len(), 3);
    assert!(a[0].applied && a[0].kind == "add_task");
    assert!(
        !a[1].applied && a[1].reason.as_deref() == Some("new_task_budget"),
        "{a:?}"
    );
    assert!(
        !a[2].applied && a[2].reason.as_deref().unwrap_or("").contains("unknown"),
        "{a:?}"
    );
    let cfg_after = config::load(&f.st.tasks_file, &f.st.workers_file).unwrap();
    assert_eq!(cfg_after.tasks.len(), 2, "only t9 landed in tasks.json");
}

// spec: director/director-autonomy-is-bounded#rounds-exhausted-ends-director-involvement
#[test]
fn rounds_exhausted_ends_director_involvement() {
    let (_g, f) = setup(
        &tasks(&[
            ("t1", "", "echo gate-says-no; false", ""),
            ("t3", "t1", "true", ""),
        ]),
        Some(&goal_with(r#"{"worker":"boss","max_rounds":1}"#, "true")),
        1,
        &[GIVE_UP],
        &[],
    );
    let code = f.run(false);
    assert_eq!(code, 2, "the run resolves by the ordinary rules");
    assert_eq!(f.director_invocations(), 1, "not consulted again");
    let j = f.journal();
    assert_eq!(j.len(), 2);
    assert_eq!(j[0].reason, "retries_exhausted");
    assert_eq!(j[1].skipped.as_deref(), Some("rounds_exhausted"));
    assert!(j[1].raw_response.is_none());
}

// spec: director/director-is-consulted-only-at-decision-points (e)
#[test]
fn periodic_check_fires_once_per_configured_dispatch_rounds() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", ""), ("t2", "t1", "true", "")]),
        Some(&goal_with(
            r#"{"worker":"boss","check_every_rounds":1}"#,
            "true",
        )),
        1,
        &["[]", "[]"],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(code, 0);
    let j = f.journal();
    let reasons: Vec<&str> = j.iter().map(|r| r.reason.as_str()).collect();
    assert_eq!(
        reasons,
        vec!["check", "check"],
        "one check per dispatch round"
    );
    assert!(
        j[0].explanation.contains("after 1 dispatch round(s)")
            && j[1].explanation.contains("after 2"),
        "{:?}",
        j.iter().map(|r| &r.explanation).collect::<Vec<_>>()
    );
    assert!(j.iter().all(|r| r.round <= 8));
}

// spec: director/director-is-consulted-only-at-decision-points (d)
#[test]
fn cost_trigger_consults_when_campaign_spend_crosses_a_budget_quarter() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", ""), ("t2", "t1", "true", "")]),
        Some(&goal_with(
            r#"{"worker":"boss","max_cost_usd":2.0}"#,
            "true",
        )),
        1,
        &["[]", "[]"],
        &[
            ("FAKE_AGENT_JSON", "1"),
            ("FAKE_AGENT_JSON_TOKENS", "100000"),
            ("FAKE_AGENT_TOUCH_FROM_TASK", "1"),
        ],
    );
    let code = f.run(false);
    assert_eq!(code, 0);
    let j = f.journal();
    let budgets: Vec<&Record> = j.iter().filter(|r| r.reason == "budget").collect();
    // 100k tokens × $10/M = $1.00 per attempt → t1's $1.00 crosses $0.50,
    // t2's $2.00 crosses $1.50 (reaped in separate rounds): one decision
    // point per crossed multiple.
    assert_eq!(
        budgets.len(),
        2,
        "{:?}",
        j.iter().map(|r| &r.reason).collect::<Vec<_>>()
    );
    assert!(
        budgets[0]
            .explanation
            .contains("1.0000 USD crossed 0.5000 USD"),
        "{}",
        budgets[0].explanation
    );
    assert!(
        budgets[1]
            .explanation
            .contains("2.0000 USD crossed 1.5000 USD"),
        "{}",
        budgets[1].explanation
    );
}

// spec: cli/run-commands#dry-run-never-contacts-the-director
#[test]
fn dry_run_prints_decision_points_and_never_contacts_the_director() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", "")]),
        Some(&goal_with(
            r#"{"worker":"boss","check_every_rounds":3,"max_cost_usd":5.0}"#,
            "if test -f gap.txt; then exit 0; else echo gap.txt: missing; exit 1; fi",
        )),
        1,
        &[GIVE_UP],
        &[],
    );
    let code = run::dry_run(&f.cfg, &f.st);
    assert_eq!(code, 0);
    assert_eq!(f.director_invocations(), 0, "director worker not invoked");
    assert!(!f.st.state_dir.join(JOURNAL).exists());
}

// spec: director/director-activity-is-journaled
// spec: cli/status-and-inspection-commands#director-summary-appears-only-when-declared
#[test]
fn status_prints_the_director_summary_only_when_declared() {
    let tasks = tasks(&[("t1", "", "true", "")]);
    let goal = goal_with(
        r#"{"worker":"boss"}"#,
        "if test -f gap.txt; then exit 0; else echo gap.txt: missing; exit 1; fi",
    );
    // Without a goal/director: no director line, no director JSON key.
    let (g, plain) = setup(&tasks, None, 1, &[], &[]);
    assert!(!run::status_board(&plain.cfg, &plain.st).contains("director:"));
    assert!(
        serde_json::from_str::<serde_json::Value>(&run::status_json(&plain.cfg, &plain.st))
            .unwrap()
            .get("director")
            .is_none()
    );
    drop((g, plain));
    // Declared: the line and the object appear (before any consultation).
    let (_g, f) = setup(&tasks, Some(&goal), 1, &[GIVE_UP], PER_TASK_TOUCH);
    let board = run::status_board(&f.cfg, &f.st);
    assert!(
        board.contains("director: 0/8 consultations used, 0/20 tasks added, not consulted yet"),
        "{board}"
    );
    let json = serde_json::from_str::<serde_json::Value>(&run::status_json(&f.cfg, &f.st)).unwrap();
    let d = &json["director"];
    assert_eq!(d["rounds_used"], 0);
    assert_eq!(d["worker"], "boss");
    assert!(json["t1"]["state"].is_string(), "task keys unchanged");
    // After a run: the summary reflects the consultation.
    assert_eq!(f.run(false), 4);
    let board = run::status_board(&f.cfg, &f.st);
    assert!(
        board
            .contains("director: 1/8 consultations used, 0/20 tasks added, last reason goal_unmet"),
        "{board}"
    );
    let json = serde_json::from_str::<serde_json::Value>(&run::status_json(&f.cfg, &f.st)).unwrap();
    assert_eq!(json["director"]["rounds_used"], 1);
    assert_eq!(json["director"]["last_reason"], "goal_unmet");
}

// spec: director/director-actions-are-validated-before-they-take-effect#new-task-goes-through-the-normal-pipeline
#[test]
fn added_task_with_a_failing_gate_is_retried_and_failed_under_the_ordinary_rules() {
    let answer = r#"[{"kind":"add_task","id":"t9","title":"doomed","scope":["t9.txt"],"accept":"echo doomed-gate; false"}]"#;
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", "")]),
        // The done gate fails first (so the director is consulted); the
        // added task then fails its own gate for good under the ordinary
        // retry rules.
        Some(&goal_with(r#"{"worker":"boss"}"#, "test -f never.txt")),
        2,
        &[answer, GIVE_UP, GIVE_UP],
        PER_TASK_TOUCH,
    );
    let code = f.run(false);
    assert_eq!(code, 2, "t9 fails for good → board deadlocked → exit 2");
    let s = f.status_of("t9");
    assert!(matches!(s.state, agentflow::config::TaskState::Failed));
    assert_eq!(s.attempts, 2, "same retry rule as a hand-written task");
    assert!(
        s.last_error
            .as_deref()
            .unwrap_or("")
            .contains("doomed-gate"),
        "{:?}",
        s.last_error
    );
    let j = f.journal();
    let reasons: Vec<&str> = j.iter().map(|r| r.reason.as_str()).collect();
    assert_eq!(reasons, vec!["goal_unmet", "retries_exhausted", "deadlock"]);
    assert_eq!(j[1].tasks["t9"].attempts, 2);
}
