//! E2E tests for the decision layer (change `2026-11-29-decision-layer`,
//! ADR-18): full `af run` against a scratch git repository, the bundled
//! `example_agent` as the task worker, a shell stub as the decide worker
//! that answers from a scripted list of probability distributions, and (for
//! the director interactions) the shell director stub of `e2e_director.rs`.
//! No network, no model, no API key (spec: decisions/decision-layer-is-
//! offline-testable).
//!
//! These tests mutate process-global env vars used by example_agent, so they
//! share one mutex and run logically serialized. POSIX only (shell stubs).

#![cfg(unix)]

use agentflow::config::{self, Settings};
use agentflow::decision::journal::{Record, FILE as DECISIONS};
use agentflow::director::journal::FILE as DIRECTOR_JOURNAL;
use agentflow::run::{self, RunOptions};
use agentflow::state::Store;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ENV_GUARD: Mutex<()> = Mutex::new(());
const AGENT: &str = env!("CARGO_BIN_EXE_example_agent");

/// The decide stub: every invocation bumps a counter, logs, and prints line
/// N of `decide-answers.txt` (one JSON object per line). With `decide.fail`
/// present it exits non-zero instead (the fail-open path).
const DECIDE_STUB: &str = r#"#!/bin/sh
d="$(dirname "$0")"
n=0
[ -f "$d/decide.n" ] && n=$(cat "$d/decide.n")
n=$((n+1))
echo "$n" > "$d/decide.n"
echo "invoked $n" >> "$d/decide.log"
if [ -f "$d/decide.fail" ]; then echo "decide: boom" >&2; exit 1; fi
sed -n "${n}p" "$d/decide-answers.txt"
"#;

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

// ---- scripted answers ------------------------------------------------------

/// A distribution over `ids` whose top is `top` with probability `p`; the
/// rest is spread evenly (the parser checks arity and range, not the sum).
fn dist(ids: &[&str], top: &str, p: f64) -> String {
    let rest = ((1.0 - p) / (ids.len() - 1) as f64 * 10000.0).round() / 10000.0;
    let probs: Vec<f64> = ids
        .iter()
        .map(|id| if *id == top { p } else { rest })
        .collect();
    serde_json::json!({
        "option_ids": ids,
        "probabilities": probs,
        "raw_probabilities": probs,
        "temperature": 2.44,
        "calibrated": true,
    })
    .to_string()
}

const FAULT: [&str; 5] = [
    "agent",
    "task_spec",
    "infra_config",
    "gate_flaky",
    "scope_conflict",
];
const NEXT: [&str; 4] = ["retry", "escalate_cascade", "give_up", "needs_revision"];
const PRE: [&str; 4] = ["proceed", "intervene", "declare_done", "give_up"];

fn fault(top: &str, p: f64) -> String {
    dist(&FAULT, top, p)
}
fn next(top: &str, p: f64) -> String {
    dist(&NEXT, top, p)
}
fn pre(top: &str, p: f64) -> String {
    dist(&PRE, top, p)
}

// ---- fixture ---------------------------------------------------------------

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
    fn decisions(&self) -> Vec<Record> {
        agentflow::decision::Journal::new(&self.st.state_dir).read_all()
    }
    fn director_journal(&self) -> Vec<agentflow::director::journal::Record> {
        agentflow::director::Journal::new(&self.st.state_dir).read_all()
    }
    fn decide_invocations(&self) -> usize {
        std::fs::read_to_string(self.dir.join("decide.log"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    fn director_invocations(&self) -> usize {
        std::fs::read_to_string(self.dir.join("director.log"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    /// The Nth prompt handed to a worker (`director-<n>.md` / `decide-<n>.md`).
    fn prompt(&self, label: &str, round: u32) -> String {
        std::fs::read_to_string(
            self.st
                .state_dir
                .join("prompts")
                .join(format!("{label}-{round}.md")),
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
    fn receipts(&self) -> Vec<agentflow::state::Receipt> {
        Store::new(self.st.state_dir.clone()).load_receipts()
    }
    fn run(&self) -> i32 {
        run::run_loop(
            &self.cfg,
            &self.st,
            &RunOptions {
                poll_secs: Some(1),
                ..Default::default()
            },
        )
    }
}

/// `decisions`: declare a `decisions` block (decide worker `judge`).
/// `decide_fails`: the decide stub exits non-zero. `director`: the JSON for
/// `goal.director` (`None` = no goal).
#[allow(clippy::too_many_arguments)]
fn fixture(
    tasks_json: &str,
    director: Option<&str>,
    max_attempts: u32,
    decisions: bool,
    decide_answers: &[String],
    decide_fails: bool,
    director_answers: &[&str],
    agent_env: &[(&str, &str)],
) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut passthrough = vec![
        "FAKE_AGENT_EXIT",
        "FAKE_AGENT_TOUCH",
        "FAKE_AGENT_OUT",
        "FAKE_AGENT_TOUCH_FROM_TASK",
        "FAKE_AGENT_EXIT_SILENT",
    ];
    passthrough.extend(agent_env.iter().map(|(k, _)| *k));
    std::env::set_var("AF_AGENT_ENV_PASSTHROUGH", passthrough.join(","));
    for k in [
        "FAKE_AGENT_EXIT",
        "FAKE_AGENT_TOUCH",
        "FAKE_AGENT_OUT",
        "FAKE_AGENT_TOUCH_FROM_TASK",
        "FAKE_AGENT_EXIT_SILENT",
    ] {
        std::env::remove_var(k);
    }
    for (k, v) in agent_env {
        std::env::set_var(k, v);
    }
    let dir = std::env::temp_dir().join(format!("af-dec-e2e-{}-{n}", std::process::id()));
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

    std::fs::write(dir.join("decide.sh"), DECIDE_STUB).unwrap();
    std::fs::write(dir.join("director.sh"), DIRECTOR_STUB).unwrap();
    std::fs::write(
        dir.join("decide-answers.txt"),
        decide_answers
            .iter()
            .map(|a| format!("{a}\n"))
            .collect::<String>(),
    )
    .unwrap();
    std::fs::write(
        dir.join("director-answers.txt"),
        director_answers
            .iter()
            .map(|a| format!("{a}\n"))
            .collect::<String>(),
    )
    .unwrap();
    if decide_fails {
        std::fs::write(dir.join("decide.fail"), "1").unwrap();
    }

    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut tasks: serde_json::Value = serde_json::from_str(tasks_json).unwrap();
    if let Some(d) = director {
        tasks["goal"] = serde_json::json!({
            "statement": "ship the gap",
            "done": "true",
            "director": serde_json::from_str::<serde_json::Value>(d).unwrap(),
        });
    }
    if decisions {
        tasks["decisions"] = serde_json::json!({"worker": "judge"});
    }
    std::fs::write(
        config_dir.join("tasks.json"),
        serde_json::to_string_pretty(&tasks).unwrap(),
    )
    .unwrap();
    let decide_stub = dir.join("decide.sh");
    let director_stub = dir.join("director.sh");
    let workers = format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10 }},
            "workers": [
              {{ "name": "w1", "provider": "openai", "model": "gpt-4o", "enabled": true, "cli": "{agent}" }},
              {{ "name": "w2", "provider": "openai", "model": "gpt-4o", "enabled": true, "cli": "{agent}" }},
              {{ "name": "boss", "provider": "openai", "model": "gpt-4o", "enabled": true, "cli": "unused",
                 "command": "sh {director_stub} {{prompt}}" }},
              {{ "name": "judge", "provider": "openai", "model": "gpt-4o", "enabled": true, "cli": "unused",
                 "command": "sh {decide_stub} {{prompt}}" }}
            ] }}"#,
        agent = AGENT,
        director_stub = director_stub.display(),
        decide_stub = decide_stub.display(),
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

/// Tasks as `(id, deps, accept, cascade)`.
fn tasks(ids: &[(&str, &str, &str, Option<&[&str]>)]) -> String {
    let list: Vec<serde_json::Value> = ids
        .iter()
        .map(|(id, deps, accept, cascade)| {
            let mut t = serde_json::json!({
                "id": id,
                "title": format!("task {id}"),
                "deps": deps.split(',').filter(|d| !d.is_empty()).collect::<Vec<_>>(),
                "accept": accept,
            });
            if let Some(c) = cascade {
                t["cascade"] = serde_json::json!(c);
            }
            t
        })
        .collect();
    serde_json::json!({ "_meta": {}, "tasks": list }).to_string()
}

const GATE_FAILS: &str = "echo gate-says-no; false";
const PER_TASK_TOUCH: &[(&str, &str)] = &[("FAKE_AGENT_TOUCH_FROM_TASK", "1")];
const GIVE_UP: &str = r#"[{"kind":"give_up","reason":"nothing to do"}]"#;

fn answers(list: &[String]) -> Vec<String> {
    list.to_vec()
}

#[allow(clippy::too_many_arguments)]
fn setup(
    tasks_json: &str,
    director: Option<&str>,
    max_attempts: u32,
    decisions: bool,
    decide_answers: &[String],
    decide_fails: bool,
    director_answers: &[&str],
    agent_env: &[(&str, &str)],
) -> (std::sync::MutexGuard<'static, ()>, Fixture) {
    let guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let f = fixture(
        tasks_json,
        director,
        max_attempts,
        decisions,
        decide_answers,
        decide_fails,
        director_answers,
        agent_env,
    );
    (guard, f)
}

fn one_failing_task() -> String {
    tasks(&[("t1", "", GATE_FAILS, None)])
}

// spec: decisions/decision-layer-is-opt-in#absent-decisions-block-is-a-no-op
#[test]
fn absent_decisions_block_is_a_no_op() {
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        2,
        false,
        &[],
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 2, "t1 failed twice: board deadlocked");
    assert_eq!(f.decide_invocations(), 0, "decide worker never invoked");
    assert!(
        !f.st.state_dir.join(DECISIONS).exists(),
        "no decisions.jsonl without a decisions block"
    );
    let s = f.status_of("t1");
    assert_eq!(
        (s.attempts, s.state),
        (2, agentflow::config::TaskState::Failed)
    );
    assert!(!s.last_error.unwrap().contains("decision:"));
}

// spec: decisions/failed-attempts-are-triaged-only-where-the-rules-cannot-decide#an-undetermined-failure-is-triaged
// spec: decisions/triage-actions-ride-existing-rails#give-up-ends-the-task-after-one-failed-attempt
// spec: decisions/decision-activity-is-journaled#one-journal-record-per-question
// spec: decisions/triage-asks-two-bounded-questions
#[test]
fn an_undetermined_failure_is_triaged_and_a_confident_give_up_ends_the_task() {
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        3,
        true,
        &answers(&[fault("agent", 0.95), next("give_up", 0.95)]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 2, "t1 failed: board deadlocked");
    let s = f.status_of("t1");
    assert_eq!(s.attempts, 1, "no further attempt runs after give_up");
    assert!(matches!(s.state, agentflow::config::TaskState::Failed));
    let err = s.last_error.unwrap();
    assert!(
        err.starts_with("decision: give_up (p=0.95, fault=agent) — ")
            && err.contains("gate-says-no"),
        "{err}"
    );
    // Two bounded questions: fault then next, each with the task's state.
    assert_eq!(f.decide_invocations(), 2);
    let q1 = f.prompt("decide", 1);
    assert!(
        q1.contains("Task `t1` (attempt 1 of at most 3): task t1")
            && q1.contains("Acceptance command: echo gate-says-no; false")
            && q1.contains("worker `w1` (model `gpt-4o`)")
            && q1.contains("gate-says-no")
            && q1.contains("\"agent\"")
            && q1.contains("\"scope_conflict\""),
        "{q1}"
    );
    let q2 = f.prompt("decide", 2);
    assert!(
        q2.contains("`agent` (probability 0.95)") && q2.contains("\"needs_revision\""),
        "{q2}"
    );
    let j = f.decisions();
    let ids: Vec<(&str, &str, u32, &str, &str)> = j
        .iter()
        .map(|r| {
            (
                r.point.as_str(),
                r.question.as_str(),
                r.attempt.unwrap_or(0),
                r.band.as_str(),
                r.action.as_deref().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        ids,
        vec![
            ("triage", "fault", 1, "apply", "assessed"),
            ("triage", "next", 1, "apply", "give_up"),
        ]
    );
    assert_eq!(j[1].top, "give_up");
    assert!((j[1].p - 0.95).abs() < 1e-9 && j[1].applied);
    assert_eq!(
        j[1].options,
        vec!["retry", "escalate_cascade", "give_up", "needs_revision"]
    );
    assert_eq!(j[0].probabilities.len(), 5);
    assert!(j[0].calibrated == Some(true) && j[0].temperature == Some(2.44));
    // One `__decide__` receipt per question, zero cost, measured wall-clock.
    let all = f.receipts();
    let decide_receipts: Vec<_> = all.iter().filter(|r| r.task == "__decide__").collect();
    assert_eq!(decide_receipts.len(), 2);
    assert!(decide_receipts
        .iter()
        .all(|r| r.outcome == "decided" && r.cost_micros.is_none() && r.worker == "judge"));
    assert!(decide_receipts.iter().all(|r| r.wall_clock_s >= 0.0));
}

// spec: decisions/triage-actions-ride-existing-rails (retry = today's policy)
// spec: decisions/failed-attempts-are-triaged-only-where-the-rules-cannot-decide#deterministic-faults-never-reach-the-decide-worker
#[test]
fn retry_answers_rearm_as_today_and_the_ceiling_never_consults_the_decide_worker() {
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        3,
        true,
        &answers(&[
            fault("agent", 0.95),
            next("retry", 0.95),
            fault("gate_flaky", 0.9),
            next("retry", 0.9),
        ]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 2);
    let s = f.status_of("t1");
    assert_eq!(
        (s.attempts, s.state),
        (3, agentflow::config::TaskState::Failed)
    );
    assert_eq!(
        f.decide_invocations(),
        4,
        "triage after attempts 1 and 2 only — the ceiling decides attempt 3"
    );
    let j = f.decisions();
    let nexts: Vec<(u32, &str, bool)> = j
        .iter()
        .filter(|r| r.question == "next")
        .map(|r| (r.attempt.unwrap(), r.action.as_deref().unwrap(), r.applied))
        .collect();
    assert_eq!(nexts, vec![(1, "retry", true), (2, "retry", true)]);
}

// spec: decisions/failed-attempts-are-triaged-only-where-the-rules-cannot-decide#deterministic-faults-never-reach-the-decide-worker
#[test]
fn infra_class_failures_never_reach_the_decide_worker() {
    // The agent dies with a transport-class message → backoff, no triage.
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        2,
        true,
        &answers(&[]),
        false,
        &[],
        &[
            ("FAKE_AGENT_EXIT_SILENT", "1"),
            ("FAKE_AGENT_EXIT", "7"),
            ("FAKE_AGENT_OUT", "connection reset by peer"),
        ],
    );
    let code = f.run();
    assert_eq!(code, 2);
    assert_eq!(f.decide_invocations(), 0, "infra-class failure: rules only");
    assert!(!f.st.state_dir.join(DECISIONS).exists());
}

// spec: decisions/failed-attempts-are-triaged-only-where-the-rules-cannot-decide#deterministic-faults-never-reach-the-decide-worker
#[test]
fn repeated_identical_gate_failure_never_reaches_the_decide_worker_a_second_time() {
    // Attempt 1 is triaged and re-armed, so is attempt 2 (identical gate
    // output); attempt 3's death belongs to the rules — the ceiling or the
    // repeated-defect early stop, whichever reads the receipts first.
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        3,
        true,
        &answers(&[
            fault("agent", 0.95),
            next("retry", 0.95),
            fault("gate_flaky", 0.95),
            next("retry", 0.95),
        ]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 2);
    let s = f.status_of("t1");
    assert_eq!(
        (s.attempts, s.state),
        (3, agentflow::config::TaskState::Failed)
    );
    // The final attempt died by a rule (ceiling / repeated-defect), never
    // by a decision and never after a triage.
    assert!(!s.last_error.unwrap().contains("decision:"));
    let j = f.decisions();
    assert_eq!(j.len(), 4, "two triages, both on the first two attempts");
    assert!(
        j.iter().all(|r| r.attempt.unwrap() <= 2),
        "{:?}",
        j.iter().map(|r| r.attempt).collect::<Vec<_>>()
    );
    assert_eq!(
        f.decide_invocations(),
        4,
        "no triage for the rule-owned final attempt"
    );
}

// spec: decisions/triage-actions-ride-existing-rails#needs-revision-without-a-director-falls-back-to-retry
#[test]
fn needs_revision_without_a_director_falls_back_to_retry() {
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        2,
        true,
        &answers(&[fault("task_spec", 0.95), next("needs_revision", 0.95)]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    assert_eq!(f.run(), 2);
    let j = f.decisions();
    let n = &j[1];
    assert_eq!(
        (n.action.as_deref(), n.applied),
        (Some("needs_revision"), false)
    );
    assert!(
        n.note.as_deref().unwrap().contains("no director"),
        "{:?}",
        n.note
    );
    assert_eq!(f.status_of("t1").attempts, 2, "re-armed: attempt 2 ran");
}

// spec: decisions/triage-actions-ride-existing-rails#escalate-cascade-without-a-cascade-falls-back-to-retry
#[test]
fn escalate_cascade_without_a_cascade_falls_back_to_retry() {
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        2,
        true,
        &answers(&[fault("agent", 0.95), next("escalate_cascade", 0.95)]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    assert_eq!(f.run(), 2);
    let j = f.decisions();
    let n = &j[1];
    assert_eq!(
        (n.action.as_deref(), n.applied),
        (Some("escalate_cascade"), false)
    );
    assert!(
        n.note.as_deref().unwrap().contains("no cascade"),
        "{:?}",
        n.note
    );
    assert!(!f.status_of("t1").cascade_top);
    assert_eq!(f.status_of("t1").attempts, 2);
}

// spec: decisions/triage-actions-ride-existing-rails#needs-revision-consults-the-director
// spec: director/director-is-consulted-only-at-decision-points#triage-revision-request-consults-the-director
#[test]
fn needs_revision_consults_the_director_with_a_triage_request() {
    // Attempt 1: needs_revision (apply) → director revises/hints t1.
    // Attempt 2 fails at the ceiling → (b) consult (pre-screened intervene)
    // → give_up; deadlock → consult → give_up → exit 2.
    let (_g, f) = setup(
        &one_failing_task(),
        Some(r#"{"worker":"boss"}"#),
        3,
        true,
        &answers(&[
            fault("task_spec", 0.95),
            next("needs_revision", 0.95),
            pre("intervene", 0.95),
        ]),
        false,
        &[r#"[{"kind":"revise_task","id":"t1","accept":"true"}]"#],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 0, "the revision lands: attempt 3 passes, goal done");
    let dj = f.director_journal();
    let reasons: Vec<&str> = dj.iter().map(|r| r.reason.as_str()).collect();
    assert_eq!(
        reasons,
        vec!["triage"],
        "the triage consult is the one round"
    );
    assert!(
        dj[0]
            .explanation
            .starts_with("t1: triage: needs_revision (0.95); last failure: "),
        "{}",
        dj[0].explanation
    );
    let p = f.prompt("director", 1);
    assert!(
        p.contains("REASON: triage\n") && p.contains("needs_revision (0.95)"),
        "{p}"
    );
    let s = f.status_of("t1");
    assert!(
        matches!(s.state, agentflow::config::TaskState::Done) && s.attempts == 3,
        "the task follows the director's answer: {:?}",
        (s.state, s.attempts)
    );
    let j = f.decisions();
    let next0 = j.iter().find(|r| r.question == "next").unwrap();
    assert_eq!(
        (next0.action.as_deref(), next0.applied),
        (Some("needs_revision"), true)
    );
    assert_eq!(
        j.len(),
        5,
        "attempt 2's triage errored open into the defer band"
    );
    assert_eq!(f.director_invocations(), 1);
}

// spec: decisions/triage-actions-ride-existing-rails#mid-band-triage-consults-the-director-or-defers
// spec: decisions/decision-layer-is-offline-testable#scripted-decide-worker-drives-every-band
#[test]
fn a_mid_band_leaning_goes_to_the_director() {
    // Mid band (escalate 0.6): the leaning goes to the director.
    let (_g, f) = setup(
        &one_failing_task(),
        Some(r#"{"worker":"boss"}"#),
        2,
        true,
        &answers(&[
            fault("agent", 0.6),
            next("give_up", 0.6),
            pre("intervene", 0.95),
        ]),
        false,
        &[GIVE_UP, GIVE_UP, GIVE_UP],
        PER_TASK_TOUCH,
    );
    assert_eq!(f.run(), 2);
    let dj = f.director_journal();
    assert_eq!(dj[0].reason, "triage");
    assert!(
        dj[0]
            .explanation
            .starts_with("t1: triage: leaning give_up (0.60)"),
        "{}",
        dj[0].explanation
    );
    let j = f.decisions();
    let next0 = j.iter().find(|r| r.question == "next").unwrap();
    assert_eq!(
        (next0.band.as_str(), next0.action.as_deref(), next0.applied),
        ("escalate", Some("escalate"), true)
    );
}

// spec: decisions/triage-actions-ride-existing-rails#mid-band-triage-consults-the-director-or-defers
#[test]
fn a_mid_band_leaning_without_a_director_rearms_as_today() {
    // Without a director the same leaning re-arms as today.
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        2,
        true,
        &answers(&[fault("agent", 0.6), next("give_up", 0.6)]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    assert_eq!(f.run(), 2);
    let j = f.decisions();
    let next0 = j.iter().find(|r| r.question == "next").unwrap();
    assert_eq!(
        (next0.action.as_deref(), next0.applied),
        (Some("escalate"), false)
    );
    assert_eq!(f.status_of("t1").attempts, 2);
}

// spec: scheduling/cascade-escalation-routing#a-decision-layer-escalation-jumps-to-the-strongest-cascade-worker
// spec: decisions/triage-actions-ride-existing-rails
// spec: decisions/decide-worker-is-never-routed-task-work#decide-worker-never-receives-a-task
#[test]
fn a_decision_layer_escalation_jumps_to_the_strongest_cascade_worker() {
    // Attempt 1 on cascade[0]=w1 fails the gate → escalate_cascade (apply).
    // Attempt 2 is a gate-only retry on the committed work (no agent — the
    // flag is NOT consumed); attempt 3 runs the agent on w2 = cascade.last().
    let (_g, f) = setup(
        &tasks(&[("t1", "", GATE_FAILS, Some(&["w1", "w2"]))]),
        None,
        3,
        true,
        &answers(&[
            fault("agent", 0.95),
            next("escalate_cascade", 0.95),
            fault("gate_flaky", 0.9),
            next("retry", 0.9),
        ]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 2);
    let receipts = f.receipts();
    let on: Vec<(u32, String)> = receipts
        .iter()
        .filter(|r| r.task == "t1")
        .map(|r| (r.attempt, r.worker.clone()))
        .collect();
    assert_eq!(
        on,
        vec![(1, "w1".into()), (2, "w2".into()), (3, "w2".into())],
        "attempt 3 (past the cascade) runs on w2"
    );
    assert!(
        !on.iter().any(|(_, w)| w == "judge")
            && !receipts
                .iter()
                .any(|r| r.task != "__decide__" && r.worker == "judge"),
        "the decide worker is never routed task work"
    );
    let j = f.decisions();
    assert!(j.iter().any(|r| r.question == "next"
        && r.action.as_deref() == Some("escalate_cascade")
        && r.applied));
    assert!(
        !f.status_of("t1").cascade_top,
        "the flag is cleared afterwards"
    );
}

// spec: decisions/decision-layer-fails-open#a-failing-decide-worker-changes-nothing
#[test]
fn a_failing_decide_worker_changes_nothing() {
    let (_g, f) = setup(
        &one_failing_task(),
        None,
        2,
        true,
        &[],
        true,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(
        code, 2,
        "the exit code is the one of the run without the layer"
    );
    let s = f.status_of("t1");
    assert_eq!(
        (s.attempts, s.state),
        (2, agentflow::config::TaskState::Failed)
    );
    assert!(!s.last_error.unwrap().contains("decision:"));
    let j = f.decisions();
    assert_eq!(
        j.len(),
        2,
        "every question is journaled, also the failed ones"
    );
    for r in &j {
        assert_eq!(r.band, "defer", "errors use the defer band");
        assert!(r.error.is_some(), "{r:?}");
    }
    let receipts = f.receipts();
    assert_eq!(
        receipts
            .iter()
            .filter(|r| r.task == "__decide__" && r.outcome == "error")
            .count(),
        2
    );
}

// spec: decisions/campaign-wide-config-faults-are-surfaced#an-infra-config-triage-warns-once-per-task
#[test]
fn an_infra_config_fault_prints_one_campaign_wide_warning_and_the_campaign_continues() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", GATE_FAILS, None), ("t2", "", GATE_FAILS, None)]),
        None,
        2,
        true,
        &answers(&[
            fault("infra_config", 0.95),
            next("retry", 0.95),
            fault("infra_config", 0.95),
            next("retry", 0.95),
        ]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(
        code, 2,
        "the campaign ran to its normal end — the warning alone stops nothing"
    );
    let j = f.decisions();
    let infra: Vec<&Record> = j
        .iter()
        .filter(|r| r.question == "fault" && r.top == "infra_config")
        .collect();
    assert_eq!(infra.len(), 2, "one warning per triaged task");
    assert!(infra.iter().all(|r| r.applied), "apply band → warned");
    assert_eq!(f.status_of("t1").attempts, 2, "t1 kept retrying");
    assert_eq!(f.status_of("t2").attempts, 2, "t2 ran too");
}

// spec: decisions/director-consults-are-pre-screened#high-confidence-proceed-skips-the-consultation
// spec: director/director-is-consulted-only-at-decision-points#pre-screened-out-consultation-consumes-no-round
// spec: decisions/decision-activity-is-journaled
#[test]
fn high_confidence_proceed_skips_the_consultation() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", None), ("t2", "t1", "true", None)]),
        Some(r#"{"worker":"boss","check_every_rounds":1}"#),
        1,
        true,
        &answers(&[pre("proceed", 0.95), pre("proceed", 0.95)]),
        false,
        &["[]", "[]"],
        PER_TASK_TOUCH,
    );
    let code = f.run();
    assert_eq!(code, 0, "no-work path, done gate decides success");
    assert_eq!(f.director_invocations(), 0, "director not invoked");
    assert!(
        !f.st.state_dir.join(DIRECTOR_JOURNAL).exists(),
        "director.jsonl gains no record (no round consumed)"
    );
    let j = f.decisions();
    assert_eq!(j.len(), 2);
    for r in &j {
        assert_eq!(
            (
                r.point.as_str(),
                r.reason.as_deref(),
                r.top.as_str(),
                r.band.as_str()
            ),
            ("prescreen", Some("check"), "proceed", "apply")
        );
        assert_eq!(
            (r.action.as_deref(), r.applied),
            (Some("skip_consult"), true)
        );
    }
    let q = f.prompt("decide", 1);
    assert!(
        q.contains("Decision point: check")
            && q.contains("Campaign state:")
            && q.contains("director rounds used 0 of")
            && q.contains("\"declare_done\""),
        "{q}"
    );
}

// spec: decisions/director-consults-are-pre-screened#intervene-consults-the-director
// spec: decisions/director-consults-are-pre-screened#a-leaning-pre-screen-consults-the-director
#[test]
fn intervene_or_a_leaning_consults_the_director_as_without_the_pre_screen() {
    let (_g, f) = setup(
        &tasks(&[("t1", "", "true", None), ("t2", "t1", "true", None)]),
        Some(r#"{"worker":"boss","check_every_rounds":1}"#),
        1,
        true,
        &answers(&[pre("intervene", 0.95), pre("proceed", 0.6)]),
        false,
        &["[]", "[]"],
        PER_TASK_TOUCH,
    );
    assert_eq!(f.run(), 0);
    assert_eq!(
        f.director_invocations(),
        2,
        "intervene → consult; leaning (escalate band) → consult"
    );
    let dj = f.director_journal();
    assert_eq!(
        dj.iter().map(|r| r.reason.as_str()).collect::<Vec<_>>(),
        vec!["check", "check"]
    );
    let j = f.decisions();
    assert_eq!(j.len(), 2);
    assert!(j
        .iter()
        .all(|r| r.action.as_deref() == Some("consult") && r.applied));
}

// spec: decisions/director-consults-are-pre-screened#high-confidence-proceed-skips-the-consultation
#[test]
fn no_director_leaves_the_pre_screen_untouched_and_triage_still_runs() {
    // With the director disabled there is no consult to pre-screen; the
    // triage checkpoint keeps working alone (and `--no-director` journals
    // nothing for the director).
    let (_g, f) = setup(
        &one_failing_task(),
        Some(r#"{"worker":"boss"}"#),
        2,
        true,
        &answers(&[fault("agent", 0.95), next("give_up", 0.95)]),
        false,
        &[],
        PER_TASK_TOUCH,
    );
    let code = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            poll_secs: Some(1),
            no_director: true,
            ..Default::default()
        },
    );
    assert_eq!(code, 2);
    assert_eq!(
        f.decide_invocations(),
        2,
        "triage only — no pre-screen question"
    );
    let j = f.decisions();
    assert!(j.iter().all(|r| r.point == "triage"));
    assert!(!f.st.state_dir.join(DIRECTOR_JOURNAL).exists());
    let err = f.status_of("t1").last_error.unwrap();
    assert!(err.contains("decision: give_up"), "{err}");
}
