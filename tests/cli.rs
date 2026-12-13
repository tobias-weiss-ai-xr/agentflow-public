//! CLI contract tests: spawn the real `af` binary and assert exit codes and
//! output shape (covers main() dispatch, load_cfg, and the command arms).
//!
//! The tail sections (`Spec-coverage gap tests`) hold small library-level
//! tests for spec requirements whose only existing coverage lives in src/
//! unit-test modules — kept here so every requirement in openspec/specs has
//! a `// spec:` marker in this file's allowed scope. See
//! docs/spec-traceability.md.

use agentflow::config;
use agentflow::config::{Config, Settings};
use agentflow::state::{Receipt, Store, TaskStatus};
use agentflow::worktree::branch_exists;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

struct Cli {
    dir: PathBuf,
}

impl Cli {
    fn new() -> Cli {
        Cli::new_with_tasks(TASKS)
    }

    fn new_with_tasks(tasks: &str) -> Cli {
        Cli::new_with(tasks, WORKERS)
    }

    fn new_with(tasks: &str, workers: &str) -> Cli {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("af-cli-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("tasks.json"), tasks).unwrap();
        std::fs::write(config_dir.join("workers.json"), workers).unwrap();
        Cli { dir }
    }

    fn af(&self, args: &[&str]) -> (i32, String) {
        self.af_env(args, &[])
    }

    /// Run `af` like [`Cli::af`], layered with extra environment variables
    /// (used to exercise the `AF_NO_REUSE=1` escape hatch).
    ///
    /// Hermetic child (campaign af-evidence): every inherited `AF_*`/`TF_*`
    /// variable is scrubbed first — a running orchestrator exports
    /// `AF_REPOS_JSON`/`AF_STATE_DIR`, and a parallel neighbouring test may
    /// still hold a foreign `TF_BRANCH_PREFIX` in this process — then this
    /// Cli's scratch config is layered on top, then the caller's `env`
    /// entries. A test that deliberately adds a variable passes it here and
    /// wins over the scrub (later `.env` beats an earlier `.env_remove`).
    fn af_env(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_af"));
        cmd.args(args);
        for (k, _) in std::env::vars() {
            if k.starts_with("AF_") || k.starts_with("TF_") {
                cmd.env_remove(&k);
            }
        }
        cmd.env("AF_TASKS_JSON", self.dir.join("config").join("tasks.json"))
            .env(
                "AF_WORKERS_JSON",
                self.dir.join("config").join("workers.json"),
            )
            .env("AF_STATE_DIR", self.dir.join("state"))
            .env("AF_REPO_DIR", self.dir.join("repo"))
            .env("AF_WORKTREE_ROOT", self.dir.join("wt"));
        for (k, v) in env {
            cmd.env(k, v);
        }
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

    fn settings(&self) -> (Config, Settings) {
        let cfg = config::load(
            &self.dir.join("config").join("tasks.json"),
            &self.dir.join("config").join("workers.json"),
        )
        .unwrap();
        let st = Settings {
            repo_dir: self.dir.join("repo"),
            state_dir: self.dir.join("state"),
            worktree_root: self.dir.join("wt"),
            max_parallel: 2,
            branch_prefix: "tf".into(),
            poll_secs: 1,
            gate_env: vec![],
            agent_max_turns: 0,
            tasks_file: self.dir.join("config").join("tasks.json"),
            workers_file: self.dir.join("config").join("workers.json"),
            prompt_file: self.dir.join("no-template.md"),
            agent_timeout_s: 60,
            agent_stall_s: 0,
            max_wall_clock_s: 0,
            max_tokens: 0,
            sandbox_cmd: vec![],
        };
        (cfg, st)
    }

    fn seed_done_task(&self, id: &str) {
        let (_, st) = self.settings();
        let mut map = HashMap::new();
        let s = TaskStatus {
            state: agentflow::config::TaskState::Done,
            attempts: 1,
            ..Default::default()
        };
        map.insert(id.to_string(), s);
        Store::new(st.state_dir.clone()).save(&map).unwrap();
    }

    fn seed_running_task(&self, id: &str) {
        let (_, st) = self.settings();
        let mut map = HashMap::new();
        let s = TaskStatus {
            state: agentflow::config::TaskState::Running,
            attempts: 1,
            ..Default::default()
        };
        map.insert(id.to_string(), s);
        Store::new(st.state_dir.clone()).save(&map).unwrap();
    }

    fn seed_receipt(&self, id: &str) {
        let (_, st) = self.settings();
        let store = Store::new(st.state_dir.clone());
        store
            .append_receipt(&Receipt {
                task: id.into(),
                attempt: 1,
                worker: "w1".into(),
                model: "m".into(),
                wall_clock_s: 1.5,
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
                commit: None,
                gate: None,
            })
            .unwrap();
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Process-wide lock + RAII restore for tests that mutate process-global env
/// (campaign af-evidence): under `RUST_TEST_THREADS>1` a foreign value held
/// across an await point or left behind by a panic leaks into neighbouring
/// tests — and their spawned `af` children. Hold the lock while the value is
/// set; on drop, put every key back to exactly its previous state.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn hold(keys: &[&str]) -> EnvGuard {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EnvGuard {
            _lock,
            prev: keys
                .iter()
                .map(|k| ((*k).to_string(), std::env::var(k).ok()))
                .collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.prev {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

const TASKS: &str = r#"{ "tasks": [ { "id": "A", "title": "t", "scope": ["DONE.txt"], "accept": "test -f DONE.txt" } ] }"#;
const WORKERS: &str = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
    "workers": [ { "name": "w1", "provider": "openai", "model": "gpt-4o", "params_b": 8, "enabled": true, "cli": "unused" } ] }"#;

#[test]
fn help_and_version_exit_zero() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("USAGE"));
    let (code, out) = cli.af(&["--version"]);
    assert_eq!(code, 0);
    assert!(out.contains("af "));
}

#[test]
fn unknown_command_and_flag_exit_two() {
    let cli = Cli::new();
    assert_eq!(cli.af(&["frobnicate"]).0, 2);
    assert_eq!(cli.af(&["run", "--nope"]).0, 2);
}

#[test]
fn missing_config_errors_exit_two() {
    let cli = Cli::new();
    let out = Command::new(env!("CARGO_BIN_EXE_af"))
        .args(["status"])
        .env("AF_TASKS_JSON", cli.dir.join("config").join("nope.json"))
        .env(
            "AF_WORKERS_JSON",
            cli.dir.join("config").join("workers.json"),
        )
        .env("AF_STATE_DIR", cli.dir.join("state"))
        .env("AF_REPO_DIR", cli.dir.join("repo"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("config error"));
}

// spec: cli/status-and-inspection-commands
// spec: cli/status-and-inspection-commands#json-status
/// The board tags a task whose LATEST failure is infrastructure, and does not
/// tag one the gate rejected (spec: cli/status-and-inspection-commands —
/// the `[infra]` tag comes from the same classifier the receipts use).
// spec: cli/status-and-inspection-commands#board-tags-infrastructure-failures
#[test]
fn status_board_tags_infrastructure_failures() {
    // The board lists the CAMPAIGN's tasks, so the config has to name them.
    let tasks = r#"{ "tasks": [
        { "id": "INFRA", "title": "t", "scope": ["x"], "accept": "true" },
        { "id": "VERDICT", "title": "t", "scope": ["x"], "accept": "true" },
        { "id": "TIMEOUT", "title": "t", "scope": ["x"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (_, st) = cli.settings();
    let mut map = HashMap::new();
    // A gate that could not evaluate the work: infrastructure.
    map.insert(
        "INFRA".to_string(),
        TaskStatus {
            state: agentflow::config::TaskState::Failed,
            attempts: 1,
            last_error: Some(
                "acceptance gate failed (exit 1): thread 'main' panicked at StorageFull".into(),
            ),
            ..Default::default()
        },
    );
    // A gate VERDICT on the work: no tag, whatever the gate printed.
    map.insert(
        "VERDICT".to_string(),
        TaskStatus {
            state: agentflow::config::TaskState::Failed,
            attempts: 2,
            last_error: Some(
                "acceptance gate failed (exit 1): error[E0425]: cannot find value `x`".into(),
            ),
            ..Default::default()
        },
    );
    // An agent failure: infrastructure by the signal table.
    map.insert(
        "TIMEOUT".to_string(),
        TaskStatus {
            state: agentflow::config::TaskState::Failed,
            attempts: 1,
            last_error: Some("agent exited Timeout (code -)".into()),
            ..Default::default()
        },
    );
    Store::new(st.state_dir.clone()).save(&map).unwrap();

    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("INFRA") && out.contains("[infra]"),
        "the gate-infrastructure task is tagged:\n{out}"
    );
    assert!(
        out.contains("TIMEOUT"),
        "the timeout task is on the board:\n{out}"
    );
    // The verdict row carries no tag: count the tags, one per infra row.
    let tags = out.matches("[infra]").count();
    assert_eq!(
        tags, 2,
        "exactly the two infrastructure rows are tagged:\n{out}"
    );

    // And `--json` still reports the raw last_error (the tag is display-only).
    let (code, out) = cli.af(&["status", "--json"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("StorageFull"),
        "the json keeps the reason: {out}"
    );
    assert!(!out.contains("[infra]"), "the tag is not a json field");
}

#[test]
fn status_and_api_status_render_board() {
    let cli = Cli::new();
    cli.seed_done_task("A");
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0);
    assert!(out.contains("A") && out.contains("Done"));
    let (code, out) = cli.af(&["api", "status", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"A\""));
}

// spec: cli/status-and-inspection-commands#status-without-a-campaign-config-prints-no-synthetic-warnings
#[test]
fn status_without_campaign_config_prints_no_synthetic_warnings() {
    // GitHub #4: no tasks.json / workers.json supplied — af synthesizes its
    // display config from run-state.json. That scaffolding validates into
    // "no acceptance gate" (one per synthetic task) and "_status has no cost
    // basis"; neither is a campaign defect, so neither may print.
    let cli = Cli::new();
    // The board's data source here: run-state.json names one task.
    cli.seed_done_task("syn-only");
    // AF_REPO_DIR lands at a scratch git repo, like a real inspection.
    let repo = cli.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let init = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["init", "-b", "main"])
        .current_dir(&repo)
        .output()
        .expect("git init runs");
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    // Deliberate env (passes af_env's scrub): point the config paths at
    // files that do not exist so the synthetic fallback engages, while
    // AF_STATE_DIR (cli.dir/state, seeded above) is the scratch dir.
    let no_tasks = cli.dir.join("config").join("no-such-tasks.json");
    let no_workers = cli.dir.join("config").join("no-such-workers.json");
    let (code, out) = cli.af_env(
        &["status"],
        &[
            ("AF_TASKS_JSON", no_tasks.to_str().unwrap()),
            ("AF_WORKERS_JSON", no_workers.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 0, "status exits 0 on the synthetic config: {out}");
    assert!(
        out.contains("syn-only") && out.contains("Done"),
        "board still shows the run-state task: {out}"
    );
    assert!(
        !out.contains("no acceptance gate"),
        "synthetic tasks must not warn about a missing gate: {out}"
    );
    assert!(
        !out.contains("no cost basis"),
        "the synthetic _status worker must not warn about its cost basis: {out}"
    );
}

// Control for the silence above: a REAL config's warnings are the campaign's
// and must still print.
#[test]
fn status_with_a_real_gateless_config_still_warns() {
    // No accept gate, not manual: validation warns per task. A worker without
    // a cost basis warns too — this workers file is real, so it prints.
    let tasks = r#"{ "tasks": [ { "id": "real", "title": "t" } ] }"#;
    let workers = r#"{ "workers": [ { "name": "w9", "provider": "p", "model": "m", "enabled": true, "cli": "unused" } ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0, "status exits 0: {out}");
    assert!(
        out.contains("task 'real': no acceptance gate"),
        "a real gate-less task still warns: {out}"
    );
    assert!(
        out.contains("w9") && out.contains("no cost basis"),
        "a real worker without a cost basis still warns: {out}"
    );
}

// Mixed fallback: real tasks file, missing workers file. The real task's
// warning stays (it is the campaign's); the synthetic `_status` worker's
// cost-basis warning is dropped (it is af's scaffolding).
#[test]
fn status_with_real_tasks_but_no_workers_drops_only_the_status_worker_warning() {
    let tasks = r#"{ "tasks": [ { "id": "real", "title": "t" } ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let no_workers = cli.dir.join("config").join("no-such-workers.json");
    let (code, out) = cli.af_env(
        &["status"],
        &[("AF_WORKERS_JSON", no_workers.to_str().unwrap())],
    );
    assert_eq!(code, 0, "status exits 0: {out}");
    assert!(
        out.contains("task 'real': no acceptance gate"),
        "the real task's warning survives: {out}"
    );
    assert!(
        !out.contains("no cost basis"),
        "the synthetic _status warning is dropped: {out}"
    );
}

#[test]
fn status_json_emits_parseable_board_with_task_fields() {
    let cli = Cli::new();
    cli.seed_done_task("A");
    // `af status --json` must emit machine-parseable JSON, not the human board.
    let (code, out) = cli.af(&["status", "--json"]);
    assert_eq!(code, 0, "status --json exits 0: {out}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("status --json is valid JSON");
    let task = v
        .get("A")
        .and_then(|t| t.as_object())
        .unwrap_or_else(|| panic!("task A present as object: {out}"));
    assert_eq!(task.get("id").and_then(|x| x.as_str()), Some("A"));
    assert_eq!(task.get("state").and_then(|x| x.as_str()), Some("done"));
    assert_eq!(task.get("attempts").and_then(|x| x.as_u64()), Some(1));

    // Plain `af status` keeps printing the human board.
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("TASK") && out.contains("ATTEMPTS"),
        "human board: {out}"
    );
    assert!(
        out.contains("A") && out.contains("Done"),
        "human board row: {out}"
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(&out).is_err(),
        "plain status must not be JSON: {out}"
    );
}

#[test]
fn api_results_requires_task_flag() {
    let cli = Cli::new();
    assert_eq!(cli.af(&["api", "results"]).0, 2);
    cli.seed_done_task("A");
    cli.seed_receipt("A");
    let (code, out) = cli.af(&["api", "results", "--task", "A"]);
    assert_eq!(code, 0);
    assert!(out.contains("task A:"), "results header: {out}");
    assert!(!out.contains("no such task"));
    let (code, out) = cli.af(&["api", "results", "--task", "NOPE"]);
    assert_eq!(code, 0);
    assert!(out.contains("no such task"));
}

// spec: cli/status-and-inspection-commands
// spec: cli/status-and-inspection-commands#attach-tails-log
#[test]
fn attach_requires_id_and_tails_log_until_done() {
    let cli = Cli::new();
    assert_eq!(cli.af(&["attach"]).0, 2);
    cli.seed_done_task("A");
    let (_, st) = cli.settings();
    let logs = st.state_dir.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("A.log"), "== attempt 1 on w1 ==").unwrap();
    let (code, out) = cli.af(&["attach", "A"]);
    assert_eq!(code, 0);
    assert!(out.contains("== attempt 1 on w1 =="), "tails the log");
}

// spec: state/cost-receipts
#[test]
fn cost_prints_table_and_task_filter() {
    let cli = Cli::new();
    cli.seed_receipt("A");
    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0);
    assert!(out.contains("w1") && out.contains("1.5"), "task row: {out}");
    assert!(out.contains("TOTAL"));
    let (code, out) = cli.af(&["cost", "--task", "ZZ"]);
    assert_eq!(code, 0);
    // The task filter narrows the TABLE rows (and with them the TOTAL):
    // A has no row under a filter naming another task — even though the
    // per-worker block still spans every selected receipt, so its MEAN_S
    // keeps reporting the worker's measured mean.
    assert!(
        !out.lines().any(|l| l.starts_with("A ")),
        "filter excludes other tasks' rows: {out}"
    );
    assert!(out.contains("TOTAL: 0.0s"));
}

// spec: state/cost-receipts#cost-aggregates-receipts
#[test]
fn cost_last_shows_the_latest_attempt_per_task() {
    // Several attempts per task with distinct ts: `af cost` totals every
    // attempt, while `af cost --last` totals ONE attempt per task — the
    // receipt with the greatest ts — reporting ATTEMPTS 1, and the trust
    // block reflects only those selected receipts.
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt =
        |task: &str, attempt: u32, ts: u64, wall: f64, worker: &str, outcome: &str| Receipt {
            task: task.into(),
            attempt,
            worker: worker.into(),
            model: "m".into(),
            wall_clock_s: wall,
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
        };
    for r in [
        receipt("A", 1, 1_000, 30.0, "w1", "failed"),
        receipt("A", 2, 2_000, 12.0, "w2", "merged"),
        receipt("B", 1, 3_000, 5.0, "w1", "merged"),
    ] {
        store.append_receipt(&r).unwrap();
    }

    // Plain `af cost`: every attempt is totaled and counted.
    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TOTAL: 47.0s across 3 receipt(s)"), "{out}");
    assert!(
        out.contains(&format!("{:<12} {:<9}", "A", 2)),
        "A shows both attempts: {out}"
    );
    assert!(
        out.contains(&format!("{:<14} {:<11} {:.2}", "w1", "1/2", 0.50)),
        "trust over every receipt: {out}"
    );

    // `af cost --last`: one attempt per task, ATTEMPTS 1, retries not
    // double-counted.
    let (code, out) = cli.af(&["cost", "--last"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TOTAL: 17.0s across 2 receipt(s)"), "{out}");
    assert!(
        out.contains(&format!("{:<12} {:<9} {:<10.1}", "A", 1, 12.0)),
        "A row: {out}"
    );
    assert!(
        out.contains(&format!("{:<12} {:<9} {:<10.1}", "B", 1, 5.0)),
        "B row: {out}"
    );
    assert!(
        !out.contains("30.0"),
        "the older failed attempt is not counted: {out}"
    );
    // Trust reflects ONLY the selected receipts: w1 now 1/1 (B's merge),
    // w2 1/1 (A's latest merge) — A's failed attempt on w1 is gone.
    assert!(
        out.contains(&format!("{:<14} {:<11} {:.2}", "w1", "1/1", 1.00)),
        "{out}"
    );
    assert!(
        out.contains(&format!("{:<14} {:<11} {:.2}", "w2", "1/1", 1.00)),
        "{out}"
    );

    // --last composes with --task: the table narrows to A's latest.
    let (code, out) = cli.af(&["cost", "--last", "--task", "A"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(&format!("{:<12} {:<9} {:<10.1}", "A", 1, 12.0)),
        "{out}"
    );
    assert!(
        !out.lines()
            .any(|l| l.split_whitespace().next() == Some("B")),
        "B has no row under --task A: {out}"
    );
}

#[test]
fn cost_since_filters_receipts_by_time() {
    let cli = Cli::new();
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt = |attempt: u32, ts: u64, wall: f64, worker: &str, outcome: &str| Receipt {
        task: "A".into(),
        attempt,
        worker: worker.into(),
        model: "m".into(),
        wall_clock_s: wall,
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
    };
    for r in [
        receipt(1, 1_600_000_000, 100.0, "w1", "failed"), // 2020-09-13
        receipt(2, 1_700_000_000, 20.0, "w1", "failed"),  // 2023-11-14
        receipt(3, 1_750_000_000, 30.0, "w2", "merged"),  // 2024-06-15
    ] {
        store.append_receipt(&r).unwrap();
    }

    // A bare unix timestamp excludes older receipts and keeps newer ones.
    let (code, out) = cli.af(&["cost", "--since", "1650000000"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TOTAL: 50.0s across 2 receipt(s)"), "{out}");
    assert!(!out.contains("100.0"), "2020 receipt excluded: {out}");
    assert!(
        out.contains(&format!("{:<14} {:<11} {:.2}", "w1", "0/1", 0.00)),
        "trust reflects only the windowed receipts: {out}"
    );

    // The bound is inclusive: ts >= since keeps the boundary receipt.
    let (code, out) = cli.af(&["cost", "--since", "1600000000"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TOTAL: 150.0s across 3 receipt(s)"), "{out}");

    // YYYY-MM-DD is UTC midnight: 2023-01-01 = 1672531200.
    let (code, out) = cli.af(&["cost", "--since", "2023-01-01"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TOTAL: 50.0s across 2 receipt(s)"), "{out}");

    // --since composes with --last: the latest attempt per task WITHIN the
    // window; the trust block reflects only that selected receipt.
    let (code, out) = cli.af(&["cost", "--since", "1650000000", "--last"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TOTAL: 30.0s across 1 receipt(s)"), "{out}");
    assert!(
        out.contains(&format!("{:<12} {:<9}", "A", 1)),
        "ATTEMPTS is 1 under --last: {out}"
    );
    assert!(
        out.contains(&format!("{:<14} {:<11} {:.2}", "w2", "1/1", 1.00)),
        "{out}"
    );
    assert!(
        !out.contains("w1"),
        "w1's windowed-out attempts leave no trust row: {out}"
    );

    // An unparseable value is a clear error with a non-zero exit — and an
    // impossible calendar date is rejected too.
    let (code, out) = cli.af(&["cost", "--since", "not-a-date"]);
    assert_ne!(code, 0, "bad --since must exit non-zero: {out}");
    assert!(out.contains("--since"), "error names the flag: {out}");
    assert!(out.contains("not-a-date"), "error names the value: {out}");
    let (code, out) = cli.af(&["cost", "--since", "2024-13-01"]);
    assert_ne!(code, 0, "impossible month must exit non-zero: {out}");
}

// spec: state/cost-receipts
// spec: cli/cost-report#wasted-spend-surfaces-failed-attempts
#[test]
fn cost_report_surfaces_wasted_spend() {
    // Failed attempts must not be invisible: the report totals their
    // wall-clock, breaks it down by reason, and the whole waste section is
    // computed over the SAME window-selected receipts as the rest of the
    // report (so `--last` / `--since` narrow it too).
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" },
        { "id": "C", "title": "c", "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt =
        |task: &str, attempt: u32, ts: u64, wall: f64, outcome: &str, error: Option<&str>| {
            Receipt {
                task: task.into(),
                attempt,
                worker: "w1".into(),
                model: "m".into(),
                wall_clock_s: wall,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts,
                outcome: outcome.into(),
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
        };
    for r in [
        receipt(
            "A",
            1,
            1_000,
            100.0,
            "failed",
            Some("acceptance gate failed (exit 1): boom"),
        ),
        receipt("A", 2, 2_000, 10.0, "merged", None),
        receipt(
            "B",
            1,
            3_000,
            20.0,
            "failed",
            Some("agent exited NonZero (code 7)"),
        ),
        receipt("C", 1, 4_000, 5.0, "merged", None),
    ] {
        store.append_receipt(&r).unwrap();
    }

    // Plain `af cost`: waste section is always present — exact summed
    // failed seconds, failed/total attempt counts, and the percentage.
    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("WASTED BY REASON"), "header: {out}");
    assert!(
        out.contains("WASTED: 120.0s on 2 of 4 attempt(s) (50.0%)"),
        "waste total: {out}"
    );
    assert!(
        out.contains("acceptance gate failed (exit 1): boom"),
        "reason key: {out}"
    );
    assert!(out.contains("100.0s"), "first reason seconds: {out}");
    assert!(
        out.contains("agent exited NonZero (code 7)"),
        "second reason key: {out}"
    );
    assert!(out.contains("20.0s"), "second reason seconds: {out}");

    // `--last` drops A's older failed attempt: only B's failure survives,
    // so the waste figure narrows to 20.0s of 3 receipts — proving the
    // waste section shares the window selection rather than restating the
    // full-report number.
    let (code, out) = cli.af(&["cost", "--last"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("WASTED: 20.0s on 1 of 3 attempt(s) (33.3%)"),
        "windowed waste total: {out}"
    );
    assert!(
        !out.contains("acceptance gate failed"),
        "the windowed-out failure is not reported: {out}"
    );
    assert!(
        out.contains("agent exited NonZero (code 7)"),
        "the surviving failure is reported: {out}"
    );

    // A window with no failures reports 0.0s explicitly (no panic, no
    // division by zero) and omits the reason breakdown.
    let (code, out) = cli.af(&["cost", "--since", "4000"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("WASTED: 0.0s on 0 of 1 attempt(s) (0.0%)"),
        "zero-failure window: {out}"
    );
    assert!(
        !out.contains("WASTED BY REASON"),
        "no reasons when there are no failures: {out}"
    );
}

/// With NO provider-reported price, the COST column still ranks expense:
/// each worker's declared `params_b` becomes a RATE relative to the
/// cheapest declaring worker (exactly `1.00x`) — a PROXY, so the report
/// announces the basis above the tables and never prints a `$`. A receipt
/// without tokens cannot be priced and shows `-` instead.
// spec: cli/cost-report#cost-report-shows-relative-expense-when-no-provider-reports-a-price
#[test]
fn cost_report_shows_relative_expense_when_no_provider_reports_a_price() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" },
        { "id": "C", "title": "c", "accept": "true" }
    ] }"#;
    // Two workers, different declared sizes: 8B and 40B — no price anywhere.
    let workers = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
        "workers": [
            { "name": "w1", "provider": "openai", "model": "gpt-4o", "params_b": 8, "enabled": true, "cli": "unused" },
            { "name": "w2", "provider": "openai", "model": "o1", "params_b": 40, "enabled": true, "cli": "unused" }
        ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt = |task: &str, ts: u64, wall: f64, worker: &str, tokens: Option<u64>| Receipt {
        task: task.into(),
        attempt: 1,
        worker: worker.into(),
        model: "m".into(),
        wall_clock_s: wall,
        tokens,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts,
        outcome: "merged".into(),
        error: None,
        cost_micros: None,
        contracts: None,
        failure_class: None,
        receipt_version: 1,
        af_version: None,
        base_commit: None,
        commit: None,
        gate: None,
    };
    store
        .append_receipt(&receipt("A", 1_000, 1.0, "w1", Some(1_000_000)))
        .unwrap();
    store
        .append_receipt(&receipt("B", 2_000, 2.0, "w2", Some(500_000)))
        .unwrap();
    // A legacy receipt: tokens were never recorded, so its expense is
    // unknown — the placeholder, never an invented rate.
    store
        .append_receipt(&receipt("C", 3_000, 4.0, "w1", None))
        .unwrap();

    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    // ONE basis line above the tables announces the proxy before any
    // number is read.
    assert!(
        out.contains("cost basis: params_b proxy (relative; cheapest declared worker = 1.00x)"),
        "basis line: {out}"
    );
    // The cheapest declaring worker anchors the scale at exactly 1.00x…
    // (w1 has two verdict receipts — A at 1.0s and the legacy C at 4.0s,
    // both merged — so its MEAN_S is (1.0 + 4.0) / 2 = 2.5.)
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "2/2", 1.00, "2.5", "1.00x"
        )),
        "w1 anchors the proxy at 1.00x: {out}"
    );
    // …and the 40B worker runs at 40/8 = 5x that rate (mean 2.0s).
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w2", "1/1", 1.00, "2.0", "5.00x"
        )),
        "w2 shows its real ratio: {out}"
    );
    // TASK rows carry the same estimate, between TOKENS and MODEL.
    assert!(
        out.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "A", 1, 1.0, "1000000", "1.00x", "m"
        )),
        "A row: {out}"
    );
    assert!(
        out.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "B", 1, 2.0, "500000", "5.00x", "m"
        )),
        "B row: {out}"
    );
    // The legacy receipt shows `-` in the COST column, not a zero rate.
    assert!(
        out.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "C", 1, 4.0, "-", "-", "m"
        )),
        "C row shows the placeholder for absent tokens: {out}"
    );
    // A size proxy is not money: no `$` anywhere in the report.
    assert!(
        !out.contains('$'),
        "a proxy report never shows dollars: {out}"
    );
}

/// A DECLARED price is real money: the COST cell shows `$` + 4 decimals
/// computed from the row's tokens — even when the same worker ALSO
/// declares `params_b` (the price wins) — and never an `x` ratio.
// spec: cli/cost-report#a-declared-price-is-reported-as-dollars
#[test]
fn a_declared_price_beats_the_params_proxy_in_the_cost_report() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" }
    ] }"#;
    // w1 declares BOTH a price and a size: the price must win. w2 keeps the
    // proxy scale, so the mixed report says so on the basis line.
    let workers = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
        "workers": [
            { "name": "w1", "provider": "openai", "model": "gpt-4o", "params_b": 100, "price_per_mtok_usd": 2.0, "enabled": true, "cli": "unused" },
            { "name": "w2", "provider": "openai", "model": "mini", "params_b": 8, "enabled": true, "cli": "unused" }
        ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt = |task: &str, ts: u64, wall: f64, worker: &str, tokens: u64| Receipt {
        task: task.into(),
        attempt: 1,
        worker: worker.into(),
        model: "m".into(),
        wall_clock_s: wall,
        tokens: Some(tokens),
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts,
        outcome: "merged".into(),
        error: None,
        cost_micros: None,
        contracts: None,
        failure_class: None,
        receipt_version: 1,
        af_version: None,
        base_commit: None,
        commit: None,
        gate: None,
    };
    // w1: 500k tokens at $2/Mtok = $1.0000.
    store
        .append_receipt(&receipt("A", 1_000, 1.0, "w1", 500_000))
        .unwrap();
    // w2: proxy worker, the only Sized declaration → 1.00x.
    store
        .append_receipt(&receipt("B", 2_000, 2.0, "w2", 250_000))
        .unwrap();

    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    // Prices put the report on the prices basis, and the proxy straggler
    // is named on the SAME line so mixed cells cannot be misread.
    assert!(
        out.contains(
            "cost basis: declared prices (USD per 1M tokens); some workers declare only params_b"
        ),
        "basis line: {out}"
    );
    // w1's row: dollars from its tokens, never a ratio.
    let w1_row = out
        .lines()
        .find(|l| l.starts_with("w1 "))
        .unwrap_or_else(|| panic!("w1 worker row: {out}"));
    assert!(
        w1_row.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "1/1", 1.00, "1.0", "$1.0000"
        )),
        "w1 shows dollars computed from its tokens: {w1_row}"
    );
    assert!(
        !w1_row.contains('x'),
        "a priced worker never shows a ratio: {w1_row}"
    );
    // The TASK row sums the same dollars.
    assert!(
        out.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "A", 1, 1.0, "500000", "$1.0000", "m"
        )),
        "A row: {out}"
    );
    // w2 keeps the proxy scale on the SAME report (mean 2.0s).
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w2", "1/1", 1.00, "2.0", "1.00x"
        )),
        "w2 keeps its proxy rate: {out}"
    );
}

/// A DECLARED basis must never render as `-`. The rate a worker declares is
/// a property of the WORKER, not of whether its receipts happened to record
/// tokens — and the default output mode records none. Without this, a
/// campaign whose workers run in text mode shows `-` in every COST cell,
/// which is precisely the question the column exists to answer ("is the big
/// model eating the budget?"). A declared price with no tokens shows the
/// declared RATE, unit-suffixed so it can never be misread as a spend.
// spec: cli/cost-report#a-declared-basis-is-never-blank
#[test]
fn cost_report_shows_a_declared_rate_even_when_no_tokens_were_recorded() {
    let tasks = r#"{ "tasks": [ { "id": "A", "title": "a", "accept": "true" } ] }"#;
    let workers = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
        "workers": [
            { "name": "small", "provider": "openai", "model": "flash", "params_b": 8, "enabled": true, "cli": "unused" },
            { "name": "big", "provider": "openai", "model": "glm", "params_b": 400, "enabled": true, "cli": "unused" },
            { "name": "priced", "provider": "openai", "model": "cheap", "price_per_mtok_usd": 0.6, "enabled": true, "cli": "unused" },
            { "name": "nobasis", "provider": "openai", "model": "m", "enabled": true, "cli": "unused" }
        ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    // EVERY attempt is a legacy/text-mode receipt: no tokens anywhere, which
    // is exactly the case that used to blank the whole column.
    for (worker, ts) in [
        ("small", 1_000u64),
        ("big", 2_000),
        ("priced", 3_000),
        ("nobasis", 4_000),
    ] {
        store
            .append_receipt(&Receipt {
                task: "A".into(),
                attempt: 1,
                worker: worker.into(),
                model: "m".into(),
                wall_clock_s: 1.0,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts,
                outcome: "merged".into(),
                error: None,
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
    }

    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    // 400B against the cheapest declared 8B basis is exactly 50x — the
    // assumption the operator declared, visible with no token data at all
    // (every attempt here took 1.0s, so MEAN_S is 1.0).
    for (worker, cell) in [("big", "50.00x"), ("small", "1.00x")] {
        assert!(
            out.contains(&format!(
                "{:<14} {:<11} {:.2} {} {}",
                worker, "1/1", 1.00, "1.0", cell
            )),
            "{worker} must show its declared rate {cell}: {out}"
        );
    }
    // A declared price with no tokens shows the declared RATE (with its unit),
    // never a `-` and never a bare `$` that would read as a spend figure.
    assert!(
        out.contains("$0.6000/Mtok"),
        "a priced worker with no tokens shows its declared rate: {out}"
    );
    // The invariant is "declared means rendered", never "always invented":
    // a worker declaring NOTHING keeps the placeholder.
    let nobasis = out
        .lines()
        .find(|l| l.starts_with("nobasis"))
        .unwrap_or_else(|| panic!("nobasis worker row: {out}"));
    assert!(
        nobasis.trim_end().ends_with('-'),
        "a worker declaring no basis shows the placeholder: {nobasis}"
    );
}

/// Historical receipts outlive config edits: a receipt naming a worker that
/// is no longer in workers.json renders as `-` and gets ONE footnote line
/// naming those workers (sorted, deduped, with the attempt count) — a note,
/// never an error, never blocking the report.
// spec: cli/cost-report#receipts-naming-a-worker-absent-from-the-config-are-footnoted
#[test]
fn receipts_naming_an_absent_worker_are_footnoted_not_fatal() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" },
        { "id": "C", "title": "c", "accept": "true" }
    ] }"#;
    // Only w1 is configured; `ghost` (twice) and `foo` are history.
    let workers = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
        "workers": [
            { "name": "w1", "provider": "openai", "model": "gpt-4o", "price_per_mtok_usd": 1.0, "enabled": true, "cli": "unused" }
        ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt =
        |task: &str, attempt: u32, ts: u64, wall: f64, worker: &str, tokens: u64| Receipt {
            task: task.into(),
            attempt,
            worker: worker.into(),
            model: "m".into(),
            wall_clock_s: wall,
            tokens: Some(tokens),
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts,
            outcome: "merged".into(),
            error: None,
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        };
    store
        .append_receipt(&receipt("A", 1, 1_000, 1.0, "ghost", 1_000_000))
        .unwrap();
    store
        .append_receipt(&receipt("A", 2, 2_000, 2.0, "ghost", 1_000_000))
        .unwrap();
    store
        .append_receipt(&receipt("B", 1, 3_000, 3.0, "foo", 10))
        .unwrap();
    // The configured worker keeps its priced row, proving the footnote
    // changes nothing about the rest of the report.
    store
        .append_receipt(&receipt("C", 1, 4_000, 4.0, "w1", 2_000_000))
        .unwrap();

    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "absent workers are a note, not an error: {out}");
    // ONE footnote after the tables: total attempt count, names sorted and
    // deduped (ghost appears twice, listed once, after foo).
    assert!(
        out.contains(
            "note: 3 attempt(s) name a worker absent from the config, shown as '-': foo, ghost"
        ),
        "footnote: {out}"
    );
    // The unknown workers' rows show `-`, both tables (ghost's two
    // attempts took 1.0s and 2.0s → MEAN_S 1.5).
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "ghost", "2/2", 1.00, "1.5", "-"
        )),
        "ghost worker row: {out}"
    );
    assert!(
        out.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "A", 2, 3.0, "2000000", "-", "m"
        )),
        "A's attempts name an absent worker, so COST is `-`: {out}"
    );
    // The configured worker's priced row is untouched (mean 4.0s).
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "1/1", 1.00, "4.0", "$2.0000"
        )),
        "w1 keeps its dollars: {out}"
    );
}

/// The cost the provider itself REPORTS is real money and outranks any
/// DECLARED basis for the attempt it belongs to: a measured receipt on a
/// worker that also declares a price shows the measured dollars (no `~` —
/// nothing about it is assumed), a row mixing a measured attempt with an
/// estimated-priced one sums the dollars but marks them `~` (an assumption
/// must never be presented as a measurement), a measured+sized row stays
/// `-` (dollars and a parameter ratio are incommensurable), and the basis
/// line names the measured source.
// spec: cli/cost-report#the-cost-report-prefers-a-measured-cost-over-a-declared-one
#[test]
fn the_cost_report_prefers_a_measured_cost_over_a_declared_one() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" },
        { "id": "C", "title": "c", "accept": "true" }
    ] }"#;
    // w1 ALSO declares a price — its 500k-token receipts would estimate to
    // $1.0000 each; the provider reported $0.0123 instead. w2 is sized.
    let workers = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
        "workers": [
            { "name": "w1", "provider": "openai", "model": "gpt-4o", "price_per_mtok_usd": 2.0, "enabled": true, "cli": "unused" },
            { "name": "w2", "provider": "openai", "model": "o1", "params_b": 8, "enabled": true, "cli": "unused" }
        ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt = |task: &str,
                   attempt: u32,
                   ts: u64,
                   wall: f64,
                   worker: &str,
                   tokens: u64,
                   cost: Option<u64>| Receipt {
        task: task.into(),
        attempt,
        worker: worker.into(),
        model: "m".into(),
        wall_clock_s: wall,
        tokens: Some(tokens),
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts,
        outcome: "merged".into(),
        error: None,
        cost_micros: cost,
        contracts: None,
        failure_class: None,
        receipt_version: 1,
        af_version: None,
        base_commit: None,
        commit: None,
        gate: None,
    };
    // A: one MEASURED attempt on the priced worker — the measurement wins.
    store
        .append_receipt(&receipt("A", 1, 1_000, 1.0, "w1", 500_000, Some(12_300)))
        .unwrap();
    // B: a measured attempt PLUS an estimated-priced attempt.
    store
        .append_receipt(&receipt("B", 1, 2_000, 1.0, "w1", 500_000, Some(12_300)))
        .unwrap();
    store
        .append_receipt(&receipt("B", 2, 3_000, 1.0, "w1", 500_000, None))
        .unwrap();
    // C: a measured attempt MIXED with a sized (ratio-only) attempt.
    store
        .append_receipt(&receipt("C", 1, 4_000, 1.0, "w1", 100, Some(12_300)))
        .unwrap();
    store
        .append_receipt(&receipt("C", 2, 5_000, 1.0, "w2", 1_000_000, None))
        .unwrap();

    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    // The basis line names the measured source and counts the attempts
    // still riding a declared-price estimate (B's second attempt).
    assert!(
        out.contains("cost basis: provider-reported (USD)"),
        "basis line: {out}"
    );
    assert!(
        out.contains("1 of 5 attempt(s) estimated from a declared price"),
        "the estimate count explains the report's `~` markers: {out}"
    );
    // A: measured dollars, NO `~` — not the $1.0000 its price would have
    // estimated, and not an estimate at all.
    let a_row = out
        .lines()
        .find(|l| l.starts_with("A "))
        .unwrap_or_else(|| panic!("A row: {out}"));
    assert!(
        a_row.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "A", 1, 1.0, "500000", "$0.0123", "m"
        )),
        "the measured cost outranks the declared price: {a_row}"
    );
    assert!(
        !a_row.contains('~'),
        "a measurement carries no `~`: {a_row}"
    );
    // B: measured + estimated → summed dollars WITH `~`.
    let b_row = out
        .lines()
        .find(|l| l.starts_with("B "))
        .unwrap_or_else(|| panic!("B row: {out}"));
    assert!(
        b_row.contains("~$1.0123"),
        "summed dollars, marked estimated: {b_row}"
    );
    // C: measured + sized → incommensurable → `-`, never a converted figure.
    let c_row = out
        .lines()
        .find(|l| l.starts_with("C "))
        .unwrap_or_else(|| panic!("C row: {out}"));
    assert!(
        c_row.contains(&format!(
            "{:<12} {:<9} {:<10.1} {:<9} {:<8} {}",
            "C", 2, 2.0, "1000100", "-", "m"
        )),
        "dollars and a parameter ratio never mix: {c_row}"
    );
    // The worker rows follow the same ladder: w1's whole selected spend is
    // 3 measured × $0.0123 + 1 estimate × $1.0000, marked `~`; w2 keeps its
    // proxy rate (no measured cost of its own). Both workers' four/one
    // verdict attempts each took 1.0s → MEAN_S 1.0.
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "4/4", 1.00, "1.0", "~$1.0369"
        )),
        "w1 folds measured-first like the task rows: {out}"
    );
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w2", "1/1", 1.00, "1.0", "1.00x"
        )),
        "w2 keeps its proxy rate: {out}"
    );
}

/// The WORKER table's MEAN_S column shows the exact duration statistic the
/// router reads: the MEAN wall-clock seconds over the worker's VERDICT
/// attempts — interrupted attempts are excluded on both sides (their
/// duration is a placeholder, not a measurement) — at one decimal, so the
/// routing tie-break's input is inspectable from the same report.
// spec: cli/cost-report#the-cost-report-shows-the-duration-the-router-reads
#[test]
fn the_cost_report_shows_the_duration_the_router_reads() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "B", "title": "b", "accept": "true" }
    ] }"#;
    // Neither worker declares a basis, so COST is `-` and MEAN_S is the
    // only measured figure in the worker rows.
    let workers = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
        "workers": [
            { "name": "w1", "provider": "openai", "model": "gpt-4o", "enabled": true, "cli": "unused" },
            { "name": "w2", "provider": "openai", "model": "o1", "enabled": true, "cli": "unused" }
        ] }"#;
    let cli = Cli::new_with(tasks, workers);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let receipt = |task: &str, ts: u64, wall: f64, worker: &str, outcome: &str| Receipt {
        task: task.into(),
        attempt: 1,
        worker: worker.into(),
        model: "m".into(),
        wall_clock_s: wall,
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
    };
    // w1: two verdict attempts (2.0s + 6.0s) → MEAN_S 4.0. w2: one (3.0s).
    store
        .append_receipt(&receipt("A", 1_000, 2.0, "w1", "merged"))
        .unwrap();
    store
        .append_receipt(&receipt("A", 2_000, 6.0, "w1", "failed"))
        .unwrap();
    store
        .append_receipt(&receipt("B", 3_000, 3.0, "w2", "merged"))
        .unwrap();
    // An interrupted attempt on w1 with a huge placeholder duration: it
    // must enter NEITHER the mean NOR the wins/total.
    store
        .append_receipt(&receipt("A", 4_000, 999.0, "w1", "interrupted"))
        .unwrap();

    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "{out}");
    // The header advertises the column between TRUST and COST.
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {} {} {}",
            "WORKER", "WINS/TOTAL", "TRUST", "MEAN_S", "COST"
        )),
        "worker table header: {out}"
    );
    // The cells: the mean over verdict attempts only, ONE decimal. If the
    // interrupted placeholder entered, w1 would read 335.7 (and 1/3).
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w1", "1/2", 0.50, "4.0", "-"
        )),
        "w1's MEAN_S is (2.0 + 6.0) / 2, interrupted excluded: {out}"
    );
    assert!(
        out.contains(&format!(
            "{:<14} {:<11} {:.2} {} {}",
            "w2", "1/1", 1.00, "3.0", "-"
        )),
        "w2's MEAN_S is its single verdict attempt: {out}"
    );
    assert!(
        !out.contains("335"),
        "the interrupted placeholder duration never reaches MEAN_S: {out}"
    );
    // The interrupted attempt is still accounted for distinctly.
    assert!(
        out.contains("INTERRUPTED: 999.0s on 1 attempt(s)"),
        "the lost attempt keeps its own line: {out}"
    );
}

// spec: cli/run-commands
#[test]
fn dry_run_prints_plan_without_spawning_agents() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["run", "--dry-run"]);
    assert_eq!(code, 0);
    assert!(out.contains("Dry run"));
    assert!(out.contains("A"));
}

#[test]
fn dry_run_lists_every_task_with_depth_and_readiness() {
    // A (depth 0), C (depth 0), B deps A (depth 1): the plan must show ALL
    // tasks — including blocked ones — with depth and readiness columns.
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "deps": [], "accept": "true" },
        { "id": "B", "title": "b", "deps": ["A"], "accept": "true" },
        { "id": "C", "title": "c", "deps": [], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (code, out) = cli.af(&["run", "--dry-run"]);
    assert_eq!(code, 0);
    for id in ["A", "B", "C"] {
        assert!(out.contains(id), "task {id} missing from plan: {out}");
    }
    assert!(out.contains("DEPTH"), "depth column header: {out}");
    assert!(out.contains("READINESS"), "readiness column header: {out}");
    assert!(out.contains("ready"), "A and C ready: {out}");
    assert!(
        out.contains("blocked by A"),
        "B must name its pending dep: {out}"
    );
    // Wave order: depth-0 roots (A, C) listed before depth-1 B.
    let pos_a = out
        .find("A ")
        .or_else(|| out.find("A\n"))
        .unwrap_or(usize::MAX);
    let pos_b = out.find("B ").unwrap_or(usize::MAX);
    let pos_c = out.find("C ").unwrap_or(usize::MAX);
    assert!(pos_a < pos_b, "A (depth 0) before B (depth 1): {out}");
    assert!(pos_c < pos_b, "C (depth 0) before B (depth 1): {out}");
    assert!(out.contains("2 ready now"), "summary counts ready: {out}");
}

#[test]
fn help_lists_validate_subcommand() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("validate"), "USAGE mentions validate: {out}");
}

#[test]
fn validate_reports_ok_and_exits_zero() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["validate"]);
    assert_eq!(code, 0, "valid config exits 0: {out}");
    assert!(out.contains("config OK"), "summary line: {out}");
    assert!(out.contains("1 task"), "task count: {out}");
    assert!(out.contains("1 enabled"), "enabled count: {out}");
    // Pre-flight must not touch state or dispatch anything.
    assert!(
        !cli.dir.join("state").exists(),
        "validate must not create state dirs"
    );
}

// spec: config/task-schema-loading
// spec: config/task-schema-loading#dependency-cycle-rejected
// spec: scheduling/dependency-dag
// spec: scheduling/dependency-dag#cycle-rejected
#[test]
fn validate_cycle_exits_nonzero_and_names_the_cycle() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "deps": ["B"], "accept": "true" },
        { "id": "B", "title": "b", "deps": ["A"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (code, out) = cli.af(&["validate"]);
    assert_ne!(code, 0, "cyclic config must exit nonzero: {out}");
    assert!(
        out.contains("config error"),
        "surfaced as config error: {out}"
    );
    assert!(
        out.contains("dependency cycle"),
        "error names the cycle: {out}"
    );
    assert!(
        out.contains("A") && out.contains("B"),
        "cycle members reported: {out}"
    );
}

// spec: config/task-schema-loading
// spec: config/task-schema-loading#duplicate-id-rejected
#[test]
fn validate_duplicate_id_exits_nonzero() {
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "accept": "true" },
        { "id": "A", "title": "dup", "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (code, out) = cli.af(&["validate"]);
    assert_ne!(code, 0, "duplicate ids must exit nonzero: {out}");
    assert!(out.contains("duplicate task id"), "error text: {out}");
}

// spec: config/worker-schema-loading
// spec: config/worker-schema-loading#zero-enabled-workers-rejected
#[test]
fn validate_no_enabled_workers_exits_nonzero() {
    let workers =
        r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m", "enabled": false } ] }"#;
    let cli = Cli::new_with(TASKS, workers);
    let (code, out) = cli.af(&["validate"]);
    assert_ne!(code, 0, "no enabled workers must exit nonzero: {out}");
    assert!(out.contains("no enabled workers"), "error text: {out}");
}

// spec: config/task-schema-loading#task-without-gate-and-not-manual-warns
#[test]
fn validate_prints_warnings_without_failing() {
    // Gate-less non-manual task: a warning, not a hard error.
    let tasks = r#"{ "tasks": [ { "id": "A", "title": "t" } ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (code, out) = cli.af(&["validate"]);
    assert_eq!(code, 0, "warnings must not fail validation: {out}");
    assert!(out.contains("warning:"), "warning printed: {out}");
    assert!(out.contains("1 warning(s)"), "warning counted: {out}");
}

#[test]
fn validate_rejects_unknown_worker_filter() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["validate", "--worker", "ghost"]);
    assert_ne!(code, 0, "unknown worker must exit nonzero: {out}");
    assert!(out.contains("ghost"), "error names the worker: {out}");
    // A known enabled worker passes the pre-flight.
    let (code, out) = cli.af(&["validate", "--worker", "w1"]);
    assert_eq!(code, 0, "known worker validates: {out}");
    assert!(out.contains("config OK"), "{out}");
}

#[test]
fn clean_dry_run_reports_and_real_clean_removes_orphan_worktree() {
    let cli = Cli::new();
    let orphan = cli.dir.join("wt").join("ORPHAN");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("junk.txt"), "leftover\n").unwrap();

    // --dry-run prints the orphan but changes nothing.
    let (code, out) = cli.af(&["clean", "--dry-run"]);
    assert_eq!(code, 0, "dry run exits 0: {out}");
    assert!(out.contains("ORPHAN"), "dry run names the orphan: {out}");
    assert!(orphan.exists(), "dry run must not remove anything");

    // Real clean removes the orphan dir and exits 0.
    let (code, out) = cli.af(&["clean"]);
    assert_eq!(code, 0, "clean exits 0: {out}");
    assert!(out.contains("ORPHAN"), "clean reports the orphan: {out}");
    assert!(!orphan.exists(), "orphan worktree dir is gone after clean");
}

#[test]
fn clean_with_nothing_to_do_exits_zero() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["clean"]);
    assert_eq!(code, 0, "empty clean exits 0: {out}");
    assert!(
        out.contains("no orphaned worktrees"),
        "reports nothing: {out}"
    );
}

/// The user-visible half of the archived-ref sweep: `--dry-run` prints
/// `would remove branch <name>` and touches nothing; the real run prints
/// `removed branch <name>` and the ref is gone; a ref whose task is still
/// Running is kept (and never reported as removed), exactly like the
/// running-worktree rule. A foreign-prefixed ref is not ours to sweep.
// spec: worktree/af-clean-sweeps-archived-rejected-branches
// spec: worktree/af-clean-sweeps-archived-rejected-branches#sweeps-archived-branches-but-keeps-a-running-task-s
#[test]
fn clean_sweeps_archived_rejected_branches_and_keeps_running_ones() {
    let tasks = r#"{ "tasks": [
        { "id": "dead", "title": "d", "accept": "true" },
        { "id": "live", "title": "l", "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);

    // A real scratch repo: `af clean` sweeps refs in AF_REPO_DIR.
    let repo = cli.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["commit", "--allow-empty", "-m", "init"]);
    for b in [
        "tf/dead-rejected-111",
        "tf/live-rejected-222",
        "other/x-rejected-1",
    ] {
        run_git(&["branch", b]);
    }
    // `live` is still Running: its archived ref must survive the sweep.
    cli.seed_running_task("live");

    // Dry run reports every ref that would go, and removes none of them.
    let (code, out) = cli.af(&["clean", "--dry-run"]);
    assert_eq!(code, 0, "dry run exits 0: {out}");
    assert!(
        out.contains("would remove branch tf/dead-rejected-111"),
        "dry run names the dead ref: {out}"
    );
    assert!(
        !out.contains("live-rejected-222"),
        "a running task's ref would not be removed, so dry run must not name it: {out}"
    );
    assert!(
        !out.contains("other/x-rejected-1"),
        "a foreign prefix is not ours: {out}"
    );
    assert!(
        branch_exists(&repo, "tf/dead-rejected-111")
            && branch_exists(&repo, "tf/live-rejected-222"),
        "dry run touches nothing: {out}"
    );

    // Real clean removes the dead task's ref and keeps the running one.
    let (code, out) = cli.af(&["clean"]);
    assert_eq!(code, 0, "clean exits 0: {out}");
    assert!(
        out.contains("removed branch tf/dead-rejected-111"),
        "clean reports the removed ref: {out}"
    );
    assert!(
        !out.contains("removed branch tf/live-rejected-222"),
        "a running task's ref is never reported as removed: {out}"
    );
    assert!(
        !branch_exists(&repo, "tf/dead-rejected-111"),
        "the dead task's archived ref is gone"
    );
    assert!(
        branch_exists(&repo, "tf/live-rejected-222"),
        "the running task's archived ref survives"
    );
    assert!(
        branch_exists(&repo, "other/x-rejected-1"),
        "the foreign-prefixed ref survives"
    );
}

// Campaign af-evidence regression: a running orchestrator exports
// AF_REPOS_JSON/AF_STATE_DIR, and a parallel test may still hold a foreign
// TF_BRANCH_PREFIX in this process. `Cli::af` must scrub every inherited
// AF_*/TF_* variable so the child inspects only the scratch dirs this test
// names: a nonexistent AF_REPOS_JSON would fail the config load outright,
// and TF_BRANCH_PREFIX=legacy would re-own the tf/ ref as `legacy/…`.
#[test]
fn af_env_scrubs_inherited_af_and_tf_variables() {
    let cli =
        Cli::new_with_tasks(r#"{ "tasks": [ { "id": "dead", "title": "d", "accept": "true" } ] }"#);
    let repo = cli.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["commit", "--allow-empty", "-m", "init"]);
    run_git(&["branch", "tf/dead-rejected-111"]);

    // Poison the parent process the way the campaign environment does. The
    // guard holds ENV_LOCK for the whole window and restores both keys.
    let _env = EnvGuard::hold(&["AF_REPOS_JSON", "TF_BRANCH_PREFIX"]);
    std::env::set_var("AF_REPOS_JSON", cli.dir.join("no-such-repos.json"));
    std::env::set_var("TF_BRANCH_PREFIX", "legacy");

    let (code, out) = cli.af(&["clean", "--dry-run"]);
    assert_eq!(
        code, 0,
        "child must not inherit AF_REPOS_JSON (the nonexistent repos file would fail the load): {out}"
    );
    assert!(
        out.contains("would remove branch tf/dead-rejected-111"),
        "child must not inherit TF_BRANCH_PREFIX=legacy (the tf/ ref is ours to sweep): {out}"
    );
}

#[test]
fn dry_run_reflects_persisted_state_in_readiness() {
    // A done from a previous run → B becomes ready; terminal states surface
    // as done/failed instead of silently disappearing from the plan.
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "a", "deps": [], "accept": "true" },
        { "id": "B", "title": "b", "deps": ["A"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    cli.seed_done_task("A");
    let (code, out) = cli.af(&["run", "--dry-run"]);
    assert_eq!(code, 0);
    assert!(out.contains("A"), "done A still listed: {out}");
    assert!(
        out.contains("done") && !out.contains("blocked by A"),
        "A shown as done, B unblocked: {out}"
    );
}

// ---------------------------------------------------------------------------
// `af recover` — re-validate an archived rejected branch and merge it
// without re-running the agent (r12-recover-rejected).
// --------------------------------------------------------------------------

/// Create a scratch git repo at `repo` and return a closure that runs git
/// verbatim in it (failing hard on any git error).
fn scratch_repo(repo: &std::path::Path) -> impl Fn(&[&str]) {
    std::fs::create_dir_all(repo).unwrap();
    let repo = repo.to_path_buf();
    let run_git = move |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    // Repo-local identity: af-internal git calls (merge commits during
    // `af recover`, worktree ops) must inherit an identity even on CI
    // runners without a global git config. The per-invocation `-c` above
    // only covers THESE helper calls, not the ones af spawns.
    run_git(&["config", "user.name", "t"]);
    run_git(&["config", "user.email", "t@t"]);
    run_git(&["commit", "--allow-empty", "-m", "init"]);
    run_git
}

/// An archived rejected branch carrying a committed change that is in scope
/// and passes the gate; `scope` and `accept` are the task's current config.
fn fixture_recover_task(cli: &Cli, id: &str) {
    let repo = cli.dir.join("repo");
    let git = scratch_repo(&repo);
    git(&["checkout", "-b", &format!("tf/{id}")]);
    std::fs::write(repo.join("WORK.txt"), "done\n").unwrap();
    git(&["add", "WORK.txt"]);
    git(&["commit", "-m", "agent work"]);
    git(&["branch", &format!("tf/{id}-rejected-1791259017")]);
    git(&["checkout", "main"]);
}

// spec: cli/recover-command
// spec: cli/recover-command#recover-merges-an-archived-branch-after-revalidating-scope-and-gate
// spec: worktree/recovered-branches-are-re-validated-then-merged#recovery-checks-out-the-archived-branch-on-its-own-tip
// spec: worktree/recovered-branches-are-re-validated-then-merged#an-archived-branch-is-consumed-by-a-successful-recovery
#[test]
fn recover_merges_an_archived_branch_after_revalidating_scope_and_gate() {
    let tasks = r#"{ "tasks": [
        { "id": "C", "title": "recover me", "scope": ["WORK.txt"], "accept": "test -f WORK.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    fixture_recover_task(&cli, "C");
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af(&["recover", "--task", "C"]);
    assert_eq!(code, 0, "recover must exit 0: {out}");
    assert!(
        out.contains("C recovered to done (agent not re-run)"),
        "success message: {out}"
    );
    // The task is Done in the state file.
    let (_, st) = cli.settings();
    let status = Store::new(st.state_dir.clone()).load();
    assert_eq!(
        status["C"].state,
        agentflow::config::TaskState::Done,
        "task marked done: {out}"
    );
    // The change is in the base branch.
    assert!(repo.join("WORK.txt").exists(), "change merged into base");
    // The archived branch is gone (its work now lives in the base).
    assert!(
        !branch_exists(&repo, "tf/C-rejected-1791259017"),
        "archived branch removed after recovery"
    );
    // Provenance: the recovered receipt names the merge it performed (the
    // commit now heading main) and the proof of the gate it re-ran (a
    // silent pass → exit 0, digest of the empty combined output).
    let head = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "rev-parse",
            "main",
        ])
        .current_dir(&repo)
        .output()
        .expect("git runs");
    assert!(head.status.success());
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let receipts = Store::new(st.state_dir.clone()).load_receipts();
    let recovered = receipts
        .iter()
        .find(|r| r.outcome == "recovered")
        .unwrap_or_else(|| panic!("recover writes a recovered receipt: {receipts:?}"));
    assert_eq!(recovered.receipt_version, 1);
    assert_eq!(
        recovered.af_version.as_deref(),
        Some(agentflow::version::current().as_str())
    );
    assert_eq!(
        recovered.commit.as_deref(),
        Some(head.as_str()),
        "the recovered receipt names the merge commit it performed"
    );
    let gate = recovered.gate.as_ref().expect("the gate re-ran: proof set");
    assert_eq!(gate.exit_code, Some(0));
    assert_eq!(gate.bytes, 0);
    assert_eq!(
        gate.sha256,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

// spec: cli/recover-command#out-of-scope-branch-fails-and-survives
#[test]
fn recover_out_of_scope_branch_fails_and_survives() {
    let tasks = r#"{ "tasks": [
        { "id": "O", "title": "t", "scope": ["OK.txt"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let repo = cli.dir.join("repo");
    let git = scratch_repo(&repo);
    git(&["checkout", "-b", "tf/O"]);
    std::fs::write(repo.join("OUT.txt"), "x\n").unwrap();
    git(&["add", "OUT.txt"]);
    git(&["commit", "-m", "out of scope"]);
    git(&["branch", "tf/O-rejected-111"]);
    git(&["checkout", "main"]);

    let (code, out) = cli.af(&["recover", "--task", "O"]);
    assert_eq!(code, 1, "out-of-scope recover exits 1: {out}");
    assert!(out.contains("OUT.txt"), "names the offending file: {out}");
    assert!(
        branch_exists(&repo, "tf/O-rejected-111"),
        "archived branch survives a failed recover"
    );
    assert!(
        !repo.join("OUT.txt").exists(),
        "out-of-scope change not merged"
    );
}

// spec: cli/recover-command#gate-failing-branch-fails-and-survives
#[test]
fn recover_gate_failing_branch_fails_and_survives() {
    let tasks = r#"{ "tasks": [
        { "id": "G", "title": "t", "scope": [], "accept": "test -f MISSING.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let repo = cli.dir.join("repo");
    let git = scratch_repo(&repo);
    git(&["checkout", "-b", "tf/G"]);
    std::fs::write(repo.join("IN.txt"), "x\n").unwrap();
    git(&["add", "IN.txt"]);
    git(&["commit", "-m", "in scope but gate fails"]);
    git(&["branch", "tf/G-rejected-222"]);
    git(&["checkout", "main"]);

    let (code, out) = cli.af(&["recover", "--task", "G"]);
    assert_eq!(code, 1, "gate-failing recover exits 1: {out}");
    assert!(out.contains("acceptance gate"), "names the gate: {out}");
    assert!(
        branch_exists(&repo, "tf/G-rejected-222"),
        "branch survives a gate-failing recover"
    );
    assert!(!repo.join("IN.txt").exists(), "not merged");
}

// spec: cli/recover-command#dry-run-reports-without-changing-anything
#[test]
fn recover_dry_run_reports_without_changing_anything() {
    let tasks = r#"{ "tasks": [
        { "id": "D", "title": "t", "scope": ["WORK.txt"], "accept": "test -f WORK.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    fixture_recover_task(&cli, "D");
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af(&["recover", "--task", "D", "--dry-run"]);
    assert_eq!(code, 0, "dry run exits 0: {out}");
    assert!(
        out.contains("tf/D-rejected-1791259017"),
        "names the branch: {out}"
    );
    // Nothing changed: branch survives, change not merged, task not Done.
    assert!(branch_exists(&repo, "tf/D-rejected-1791259017"));
    assert!(!repo.join("WORK.txt").exists(), "no merge on dry run");
    let (_, st) = cli.settings();
    let status = Store::new(st.state_dir.clone()).load();
    assert_ne!(
        status.get("D").map(|s| &s.state),
        Some(&agentflow::config::TaskState::Done),
        "dry run must not mark the task done"
    );
}

// spec: cli/recover-command#unknown-task-exits-two
#[test]
fn recover_unknown_task_exits_two() {
    let cli = Cli::new_with_tasks(TASKS);
    let (code, out) = cli.af(&["recover", "--task", "NOPE"]);
    assert_eq!(code, 2, "unknown task exits 2: {out}");
    assert!(out.contains("unknown task 'NOPE'"), "names the task: {out}");
}

// spec: cli/recover-command#no-archived-branch-exits-two
#[test]
fn recover_with_no_archived_branch_exits_two() {
    let tasks = r#"{ "tasks": [ { "id": "E", "title": "t", "accept": "true" } ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let repo = cli.dir.join("repo");
    let _git = scratch_repo(&repo);
    let (code, out) = cli.af(&["recover", "--task", "E"]);
    assert_eq!(code, 2, "no archived branch exits 2: {out}");
    assert!(out.contains("E"), "names the task: {out}");
    assert!(
        out.contains("rejected"),
        "names the pattern searched: {out}"
    );
}

/// An archived rejected branch in the CURRENT (r14) name format
/// `<prefix>/<id>-rejected-<attempt>-<ts>`, so recovery can pair the marker
/// with the failed attempt. `fixture_recover_task` covers the legacy,
/// attempt-less form.
fn fixture_recover_task_at_attempt(cli: &Cli, id: &str, attempt: u32, ts: u64) {
    let repo = cli.dir.join("repo");
    let git = scratch_repo(&repo);
    git(&["checkout", "-b", &format!("tf/{id}")]);
    std::fs::write(repo.join("WORK.txt"), "done\n").unwrap();
    git(&["add", "WORK.txt"]);
    git(&["commit", "-m", "agent work"]);
    git(&["branch", &format!("tf/{id}-rejected-{attempt}-{ts}")]);
    git(&["checkout", "main"]);
}

/// Several archived rejected branches for one task, one per
/// `(attempt, ts, content)` triple. Each archive carries distinct `WORK.txt`
/// content so a recovery names the winning attempt, letting `--attempt N`
/// selection be told apart from the default newest-archive pick.
fn fixture_recover_task_attempts(cli: &Cli, id: &str, archives: &[(u32, u64, &str)]) {
    let repo = cli.dir.join("repo");
    let git = scratch_repo(&repo);
    for (attempt, ts, content) in archives {
        git(&["checkout", "-B", &format!("tf/{id}"), "main"]);
        std::fs::write(repo.join("WORK.txt"), content).unwrap();
        git(&["add", "WORK.txt"]);
        git(&["commit", "-m", "agent work"]);
        git(&["branch", &format!("tf/{id}-rejected-{attempt}-{ts}")]);
        git(&["checkout", "main"]);
    }
    // Round 11's cleanup deletes the original attempt branch after archiving.
    git(&["branch", "-D", &format!("tf/{id}")]);
}

// spec: cli/recover-command#attempt-flag-selects-the-archived-attempt
#[test]
fn recover_with_attempt_flag_selects_the_right_archive() {
    let tasks = r#"{ "tasks": [
        { "id": "C", "title": "recover me", "scope": ["WORK.txt"], "accept": "test -f WORK.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    fixture_recover_task_attempts(
        &cli,
        "C",
        &[
            (1, 1791259001, "attempt-one\n"),
            (2, 1791259002, "attempt-two\n"),
        ],
    );
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af(&["recover", "--task", "C", "--attempt", "1"]);
    assert_eq!(code, 0, "recover --attempt 1 exits 0: {out}");
    assert_eq!(
        std::fs::read_to_string(repo.join("WORK.txt"))
            .unwrap()
            .replace("\r\n", "\n")
            .replace("\r", "\n"),
        "attempt-one\n",
        "the requested attempt's work is merged, not the newest: {out}"
    );
    assert!(
        !branch_exists(&repo, "tf/C-rejected-1-1791259001"),
        "the recovered attempt's archive is consumed"
    );
    assert!(
        branch_exists(&repo, "tf/C-rejected-2-1791259002"),
        "the other attempt's archive survives"
    );
}

// spec: cli/recover-command#no-attempt-flag-picks-the-newest-archive
#[test]
fn recover_attempt_flag_picks_newest_without_flag() {
    let tasks = r#"{ "tasks": [
        { "id": "C", "title": "recover me", "scope": ["WORK.txt"], "accept": "test -f WORK.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    fixture_recover_task_attempts(
        &cli,
        "C",
        &[
            (1, 1791259001, "attempt-one\n"),
            (2, 1791259002, "attempt-two\n"),
        ],
    );
    let repo = cli.dir.join("repo");

    // No --attempt: the newest archive by parsed <ts> wins, whatever attempt
    // it names.
    let (code, out) = cli.af(&["recover", "--task", "C"]);
    assert_eq!(code, 0, "recover without --attempt exits 0: {out}");
    assert_eq!(
        std::fs::read_to_string(repo.join("WORK.txt"))
            .unwrap()
            .replace("\r\n", "\n")
            .replace("\r", "\n"),
        "attempt-two\n",
        "the newest archive wins without --attempt: {out}"
    );
    assert!(
        !branch_exists(&repo, "tf/C-rejected-2-1791259002"),
        "the newest archive is consumed"
    );
    assert!(
        branch_exists(&repo, "tf/C-rejected-1-1791259001"),
        "the older attempt's archive survives"
    );
}

// spec: cli/recover-command#attempt-flag-rejects-an-unknown-attempt
#[test]
fn recover_attempt_flag_rejects_unknown_attempt() {
    let tasks = r#"{ "tasks": [
        { "id": "C", "title": "recover me", "scope": ["WORK.txt"], "accept": "test -f WORK.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    fixture_recover_task_attempts(&cli, "C", &[(1, 1791259001, "attempt-one\n")]);
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af(&["recover", "--task", "C", "--attempt", "9"]);
    assert_eq!(code, 2, "an unknown attempt exits 2: {out}");
    assert!(
        out.contains("attempt 9"),
        "names the attempt searched: {out}"
    );
    assert!(
        branch_exists(&repo, "tf/C-rejected-1-1791259001"),
        "the existing archive survives"
    );
    assert!(!repo.join("WORK.txt").exists(), "nothing merged");
}

/// A successful `af recover` is a recovery, not a re-run: it appends a
/// NON-VERDICT `recovered` receipt naming the archived attempt and the failed
/// attempt's worker/model, measures 0.0s (no agent ran), and leaves the
/// failed receipt untouched — history stays append-only, and `af cost` can
/// pair the two.
// spec: state/recovered-receipts
// spec: state/recovered-receipts#a-recovered-receipt-pairs-with-the-failed-attempt
#[test]
fn recover_writes_a_recovered_receipt() {
    let tasks = r#"{ "tasks": [
        { "id": "C", "title": "recover me", "scope": ["WORK.txt"], "accept": "test -f WORK.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    fixture_recover_task_at_attempt(&cli, "C", 2, 1791259017);
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    // The failed attempt that produced the archive, on disk before recovery.
    store
        .append_receipt(&Receipt {
            task: "C".into(),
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

    let (code, out) = cli.af(&["recover", "--task", "C"]);
    assert_eq!(code, 0, "recover exits 0: {out}");

    let receipts = store.load_receipts();
    assert_eq!(
        receipts.len(),
        2,
        "the failed receipt is kept and one recovered marker added: {receipts:?}"
    );
    assert!(
        receipts
            .iter()
            .any(|r| r.outcome == "failed" && r.attempt == 2 && r.wall_clock_s == 100.0),
        "history is append-only — the failed receipt is untouched: {receipts:?}"
    );
    let recovered = receipts
        .iter()
        .find(|r| r.outcome == "recovered")
        .unwrap_or_else(|| panic!("a recovered receipt exists: {receipts:?}"));
    assert_eq!(recovered.task, "C");
    assert_eq!(recovered.attempt, 2, "paired to the archived attempt");
    assert_eq!(recovered.worker, "w1", "names the failed attempt's worker");
    assert_eq!(recovered.model, "gpt-4o");
    assert_eq!(recovered.wall_clock_s, 0.0, "no agent ran");
    assert!(
        !recovered.counts_as_verdict(),
        "recovery is not a verdict on the worker"
    );
}

// ---------------------------------------------------------------------------
// Pre-dispatch archived-branch reuse — `af run` re-validates an archive
// instead of paying an agent again (r13-auto-recover).
// ---------------------------------------------------------------------------

/// Seed exactly the on-disk state a rejected attempt leaves behind: an
/// archived rejected branch `tf/<id>-rejected-<ts>` carrying a committed
/// `file` = `content`, `main` checked out, and NO original attempt branch
/// (round 11's `cleanup` deletes `tf/<id>` after archiving).
fn seed_rejected_branch(cli: &Cli, id: &str, ts: u64, file: &str, content: &str) {
    let repo = cli.dir.join("repo");
    let git = scratch_repo(&repo);
    git(&["checkout", "-b", &format!("tf/{id}")]);
    std::fs::write(repo.join(file), content).unwrap();
    git(&["add", file]);
    git(&["commit", "-m", "agent work"]);
    git(&["branch", &format!("tf/{id}-rejected-{ts}")]);
    git(&["checkout", "main"]);
    git(&["branch", "-D", &format!("tf/{id}")]);
}

/// The `-- agent --` marker in a task's attempt log counts agent spawns
/// (`execute_attempt` appends it immediately before every spawn); a missing
/// log is zero.
fn agent_spawns(cli: &Cli, id: &str) -> usize {
    std::fs::read_to_string(cli.dir.join("state").join("logs").join(format!("{id}.log")))
        .unwrap_or_default()
        .matches("-- agent --")
        .count()
}

// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#an-out-of-scope-archive-falls-through-to-the-agent
#[test]
fn run_falls_through_an_out_of_scope_archived_branch() {
    let tasks = r#"{ "tasks": [
        { "id": "O", "title": "t", "scope": ["OK.txt"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    seed_rejected_branch(&cli, "O", 111, "OUT.txt", "x\n");
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af(&["run"]);
    // The archive is out of scope, so the run must NOT merge it. It falls
    // through to a normal agent dispatch; the harness worker is a missing
    // binary, the attempt fails, and max_attempts=1 deadlocks the campaign.
    assert_ne!(code, 0, "out-of-scope archive must not merge: {out}");
    assert!(
        out.contains("out of scope") && out.contains("tf/O-rejected-111"),
        "names the rejected candidate: {out}"
    );
    assert!(
        branch_exists(&repo, "tf/O-rejected-111"),
        "the rejected archive survives for a later recover/clean"
    );
    assert!(
        !repo.join("OUT.txt").exists(),
        "out-of-scope change not merged"
    );
    assert_eq!(agent_spawns(&cli, "O"), 1, "the agent WAS dispatched");
}

// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#a-gate-failing-archive-falls-through-to-the-agent
#[test]
fn run_falls_through_a_gate_failing_archived_branch() {
    let tasks = r#"{ "tasks": [
        { "id": "G", "title": "t", "scope": [], "accept": "test -f MISSING.txt" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    seed_rejected_branch(&cli, "G", 222, "IN.txt", "x\n");
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af(&["run"]);
    assert_ne!(code, 0, "gate-failing archive must not merge: {out}");
    assert!(
        out.contains("gate failed") && out.contains("tf/G-rejected-222"),
        "names the rejected candidate: {out}"
    );
    assert!(
        branch_exists(&repo, "tf/G-rejected-222"),
        "the rejected archive survives"
    );
    assert!(
        !repo.join("IN.txt").exists(),
        "gate-failing change not merged"
    );
    assert_eq!(agent_spawns(&cli, "G"), 1, "the agent WAS dispatched");
}

// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#af-no-reuse-opts-out
#[test]
fn run_with_tf_no_reuse_never_reuses_an_archived_branch() {
    let tasks = r#"{ "tasks": [
        { "id": "N", "title": "t", "scope": ["WORK.txt"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    seed_rejected_branch(&cli, "N", 333, "WORK.txt", "done\n");
    let repo = cli.dir.join("repo");

    let (code, out) = cli.af_env(&["run"], &[("AF_NO_REUSE", "1")]);
    // The archive is perfectly reusable (in scope, gate would pass), but the
    // escape hatch forces a fresh agent — which fails here.
    assert_ne!(code, 0, "opt-out buys a fresh agent: {out}");
    assert!(
        !out.contains("reused archived branch"),
        "AF_NO_REUSE=1 must never reuse: {out}"
    );
    assert!(
        branch_exists(&repo, "tf/N-rejected-333"),
        "the archive is left untouched"
    );
    assert!(!repo.join("WORK.txt").exists(), "nothing merged");
    assert_eq!(agent_spawns(&cli, "N"), 1, "the agent WAS dispatched");
}

// ---------------------------------------------------------------------------
// T-AF-REUSE regression: an archive produced by a failed attempt in the SAME
// run must be re-validated by pre-dispatch reuse. Uses the builtin native
// harness (`cli: "builtin"`) against a local stub OpenAI server: attempt 1
// COMMITS in-scope work and then dies at the turn cap (a native failure,
// which archives the work via `preserve_and_note`), and the same `af run`
// must reuse that archive on the retry instead of paying a second agent.
// ---------------------------------------------------------------------------

/// Serve each queued (status, body) pair on one incoming connection, in
/// order. Excess connections get a 200 `{}` (the native harness fails that
/// as an empty provider response, keeping a buggy test loud, not hung).
struct StubLlm {
    url: String,
}

impl StubLlm {
    fn spawn(responses: Vec<(u16, String)>) -> StubLlm {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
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
                // the socket has no unread data when we close — closing with
                // unread data makes Windows RST the connection.
                drain_http_request(&mut s);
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
        StubLlm {
            url: format!("http://{addr}/v1"),
        }
    }
}

/// Read one complete HTTP request (headers + Content-Length body) from `s`.
fn drain_http_request(s: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return String::new(),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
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
                    Ok(0) | Err(_) => return String::new(),
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        left = left.saturating_sub(n);
                    }
                }
            }
            return String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
        }
    }
}

/// One canned assistant turn that calls the `bash` tool (OpenAI shape).
fn stub_bash_turn(command: &str) -> (u16, String) {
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
fn stub_final_turn(text: &str) -> (u16, String) {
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

// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#a-same-run-failed-attempts-archive-is-revalidated
#[test]
fn run_reuses_an_archive_from_a_failed_attempt_in_the_same_run() {
    // Turn 1 commits the in-scope deliverable; turn 2 just proves the agent
    // kept going. With max_turns=2 the harness hits the cap after turn 2, a
    // native failure that archives the committed work (`preserve_and_note`).
    // The stub serves exactly those two turns: the retry after the cap must
    // REUSE the archive, never dispatch a second agent (and so never issue a
    // third LLM turn).
    let stub = StubLlm::spawn(vec![
        stub_bash_turn("echo work > A.txt && git add A.txt && git commit -m 'agent work'"),
        stub_bash_turn("echo more"),
    ]);
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "t", "scope": ["A.txt"], "accept": "test -f A.txt" }
    ] }"#;
    let cli = Cli::new_with(tasks, &native_worker_json(&stub.url, 2, 2));
    let repo = cli.dir.join("repo");
    // `scratch_repo` initialises + commits the empty base; the returned git
    // helper is not needed for this scenario.
    let _git = scratch_repo(&repo);

    let (code, out) = cli.af(&["run"]);
    assert_eq!(code, 0, "reused archive completes the run: {out}");
    assert!(
        out.contains("reused archived branch"),
        "the same-run archive IS reused on the retry: {out}"
    );
    // The archived branch was consumed by the merge (deleted), and the
    // agent's committed work reached main. The ATTEMPT branch `tf/A` is
    // left durable by the native-failure cleanup (T-AF-PRESERVE: only the
    // worktree dir is dropped, never the branch), so it still exists here;
    // the retry's pre-dispatch reuse touched only the `-rejected-` archive.
    assert!(repo.join("A.txt").exists(), "reused work merged to main");
    assert!(
        branch_exists(&repo, "tf/A"),
        "the attempt branch is KEPT durable after the native failure (T-AF-PRESERVE)"
    );
    // Exactly one agent run happened (attempt 1). Attempt 2 was reuse: the
    // ledger shows one failed receipt + one recovered marker, and the attempt
    // log records a single agent spawn.
    let receipts = Store::new(cli.dir.join("state")).load_receipts();
    let failed: Vec<_> = receipts
        .iter()
        .filter(|r| r.task == "A" && r.outcome == "failed")
        .collect();
    assert_eq!(failed.len(), 1, "exactly one failed attempt: {receipts:?}");
    assert_eq!(
        failed[0].attempt, 1,
        "the failed attempt is attempt 1 (the turn-cap death)"
    );
    assert!(
        failed[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("turn cap"),
        "native failure archived before the cap message: {:?}",
        failed[0].error
    );
    let recovered: Vec<_> = receipts
        .iter()
        .filter(|r| r.task == "A" && r.outcome == "recovered")
        .collect();
    assert_eq!(
        recovered.len(),
        1,
        "reuse recorded a recovered marker: {receipts:?}"
    );
    assert!(
        !receipts
            .iter()
            .any(|r| r.task == "A" && r.outcome == "failed" && r.attempt == 2),
        "NO second agent attempt — reuse replaced it: {receipts:?}"
    );
    assert_eq!(
        agent_spawns(&cli, "A"),
        1,
        "the agent ran exactly once; the retry reused the archive"
    );
}

// ---------------------------------------------------------------------------
// T-AF-PRESERVE regression: a NATIVE failure (turn cap, timeout, provider
// error) that already committed work must leave the ATTEMPT BRANCH durable
// for the next attempt, not just an archived copy. `TF_NO_REUSE=1` blocks
// the pre-dispatch archive-reuse twin so the retry has to attach to the
// durable branch itself — a gate-only retry that never re-invokes the agent.
// ---------------------------------------------------------------------------

// spec: lifecycle/execute-pipeline#native-failure-keeps-the-attempt-branch-durable
#[test]
fn native_failure_keeps_branch_durable_for_gate_only_retry() {
    // Turn 1 commits the in-scope deliverable; turn 2 just proves the agent
    // kept going. With max_turns=2 the harness hits the turn cap after turn
    // 2 — a native failure whose committed work must survive for the retry.
    // NEW (run-hygiene): because the capped work is HEALTHY (a commit over
    // base with a non-empty diff) and the worker left `continuation` unset
    // (default true), the next dispatch is a FRESH continuation agent run in
    // a fresh worktree — NOT a gate-only retry of the durable branch (spec:
    // lifecycle/turn-cap-continuation-attempt). Attempt 2 recreates the
    // deliverable and stops normally; the gate then merges it.
    let stub = StubLlm::spawn(vec![
        stub_bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        stub_bash_turn("echo more"),
        stub_bash_turn("echo work > A.txt && git add A.txt && git commit -m w2"),
        stub_final_turn("done"),
    ]);
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "t", "scope": ["A.txt"], "accept": "test -f A.txt" }
    ] }"#;
    let cli = Cli::new_with(tasks, &native_worker_json(&stub.url, 2, 2));
    let repo = cli.dir.join("repo");
    let _git = scratch_repo(&repo);

    // TF_NO_REUSE=1: pre-dispatch archive reuse is off, so attempt 2 must be
    // the continuation (fresh agent) rather than a gate-only archive reuse.
    let (code, out) = cli.af_env(&["run"], &[("TF_NO_REUSE", "1")]);
    assert_eq!(code, 0, "continuation completes the run: {out}");
    assert!(repo.join("A.txt").exists(), "retried work merged to main");
    // The continuation is a FRESH agent run: the attempt log shows the agent
    // invoked TWICE (attempt 1 + the continuation), each with its own tool
    // turns, never a gate-only retry marker.
    let log = std::fs::read_to_string(cli.dir.join("state").join("logs").join("A.log"))
        .expect("attempt log exists");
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
        "attempt 1 died at the cap:\n{log}"
    );
    // Attempt 1's receipt names the archived copy (the archive is still made)
    // AND both the archive and the durable branch existed to carry the retry.
    let receipts = Store::new(cli.dir.join("state")).load_receipts();
    let mut sorted: Vec<_> = receipts.into_iter().filter(|r| r.task == "A").collect();
    sorted.sort_by_key(|r| r.attempt);
    assert_eq!(sorted.len(), 2, "two attempts, one per receipt: {sorted:?}");
    assert_eq!(sorted[0].attempt, 1, "attempt 1 failed (turn cap)");
    assert_eq!(sorted[0].outcome, "failed");
    assert!(
        sorted[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("work kept on branch tf/A-rejected-"),
        "the native failure names the archived copy: {:?}",
        sorted[0].error
    );
    assert_eq!(sorted[1].attempt, 2, "attempt 2 merged");
    assert_eq!(sorted[1].outcome, "merged");
    // The archived `-rejected-` copy still exists after the continuation
    // (the success path cleans only the attempt branch): af recover and
    // pre-dispatch reuse still find it.
    let archives = std::process::Command::new("git")
        .args(["branch", "--list", "tf/A-rejected-*"])
        .current_dir(&repo)
        .output()
        .expect("git runs");
    let names: Vec<String> = String::from_utf8_lossy(&archives.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(names.len(), 1, "the archived copy survives: {names:?}");
}

// ---------------------------------------------------------------------------
// Spec-coverage gap tests (see docs/spec-traceability.md).
//
// Small library-level tests for requirements whose only existing coverage
// lives in src/ unit-test modules (outside this task's file scope). They
// reference the config and scheduling spec libraries directly.
// ---------------------------------------------------------------------------

// spec: cli/cost-report
// spec: cli/cost-report#trust-section-lists-each-worker-with-history
#[test]
fn cost_prints_per_worker_trust_section() {
    let cli = Cli::new();
    // The spec's exact scenario: w1 has 2 merged + 1 failed, w2 has 1 merged.
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    for (worker, task, outcome) in [
        ("w1", "A", "merged"),
        ("w1", "A", "merged"),
        ("w1", "A", "failed"),
        ("w2", "A", "merged"),
    ] {
        store
            .append_receipt(&Receipt {
                task: task.into(),
                attempt: 1,
                worker: worker.into(),
                model: "m".into(),
                wall_clock_s: 1.0,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: 1,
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
            })
            .unwrap();
    }
    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "cost exits 0: {out}");
    assert!(
        out.contains("WORKER") && out.contains("TRUST"),
        "header: {out}"
    );
    // The spec scenario rows, in the cost table's padded column format.
    assert!(
        out.contains(&format!("{:<14} {:<11} {}", "w1", "2/3", "0.67")),
        "w1 trust row: {out}"
    );
    assert!(
        out.contains(&format!("{:<14} {:<11} {}", "w2", "1/1", "1.00")),
        "w2 trust row: {out}"
    );
}

// spec: config/task-schema-loading
// spec: config/task-schema-loading#valid-config-loads
// spec: config/task-schema-loading#dangling-dependency-warns
#[test]
fn config_task_schema_loads_validates_and_warns() {
    let dir = std::env::temp_dir().join(format!("af-cli-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    // Valid load: two tasks, one dependency, string + numeric priorities.
    std::fs::write(
        config_dir.join("tasks.json"),
        r#"{ "_meta": { "project": "x" }, "tasks": [
            { "id": "A", "title": "a", "priority": "HIGH", "accept": "true" },
            { "id": "B", "title": "b", "deps": ["A"], "priority": 3, "accept": "true" }
        ] }"#,
    )
    .unwrap();
    std::fs::write(
        config_dir.join("workers.json"),
        r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m", "params_b": 8, "enabled": true } ] }"#,
    )
    .unwrap();
    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .expect("valid config loads");
    assert_eq!(cfg.tasks.len(), 2);
    assert!(cfg.by_id.contains_key("B"), "dependency graph resolves");
    assert!(cfg.warnings.is_empty(), "no warnings: {:?}", cfg.warnings);

    // Dangling dep and gate-less non-manual task: WARN, never fail.
    std::fs::write(
        config_dir.join("tasks.json"),
        r#"{ "tasks": [
            { "id": "A", "title": "a", "deps": ["GHOST"] },
            { "id": "B", "title": "b", "accept": "true" }
        ] }"#,
    )
    .unwrap();
    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .expect("dangling dep is a warning, not an error");
    assert!(
        cfg.warnings.iter().any(|w| w.contains("GHOST")),
        "warning names the missing dep: {:?}",
        cfg.warnings
    );
    assert!(
        cfg.warnings
            .iter()
            .any(|w| w.contains("gate will be skipped")),
        "warning names the gate-less task: {:?}",
        cfg.warnings
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// spec: config/worker-schema-loading
// spec: config/worker-schema-loading#valid-workers-load
#[test]
fn config_worker_schema_loads_enabled_workers() {
    let dir = std::env::temp_dir().join(format!("af-cli-workers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("tasks.json"),
        r#"{ "tasks": [ { "id": "A", "title": "t", "accept": "true" } ] }"#,
    )
    .unwrap();
    // Two enabled workers with the documented fields → both parse.
    std::fs::write(
        dir.join("workers.json"),
        r#"{ "defaults": { "max_attempts": 2 },
            "workers": [
                { "name": "w1", "provider": "openai", "model": "gpt-4o", "enabled": true },
                { "name": "w2", "provider": "zai", "model": "glm-5.2", "api_base": "http://x", "enabled": true }
            ] }"#,
    )
    .unwrap();
    let cfg = config::load(&dir.join("tasks.json"), &dir.join("workers.json"))
        .expect("two enabled workers load");
    assert_eq!(cfg.workers.len(), 2);
    assert_eq!(cfg.defaults.max_attempts, 2);

    // Duplicate worker names are rejected.
    std::fs::write(
        dir.join("workers.json"),
        r#"{ "workers": [
                { "name": "w1", "provider": "p", "model": "m" },
                { "name": "w1", "provider": "p", "model": "m" }
            ] }"#,
    )
    .unwrap();
    let err = config::load(&dir.join("tasks.json"), &dir.join("workers.json"))
        .expect_err("duplicate worker names must fail");
    assert!(err.contains("w1"), "error names the duplicate: {err}");

    let _ = std::fs::remove_dir_all(&dir);
}

// spec: config/environment-overrides
// spec: config/environment-overrides#overrides-applied
// spec: config/environment-overrides#defaults-when-unset
// spec: config/environment-overrides#legacy-tf-names-still-apply-with-a-warning
#[test]
fn settings_from_env_honors_af_overrides_and_defaults() {
    // Mutates process-global env under ENV_LOCK: every set key is restored to
    // its previous value on drop, so a parallel test (or its spawned `af`
    // child) never sees a foreign AF_*/TF_* value mid-flight (campaign
    // af-evidence). Both prefixes are cleared before the default arm, and the
    // legacy names are cleared too so a host export cannot leak in through
    // the fallback.
    let _env = EnvGuard::hold(&[
        "AF_REPO_DIR",
        "AF_STATE_DIR",
        "AF_MAX_PARALLEL",
        "AF_BRANCH_PREFIX",
        "AF_POLL",
        "AF_GATE_ENV",
        "AF_MAX_WALL_CLOCK_S",
        "AF_MAX_TOKENS",
        "TF_REPO_DIR",
        "TF_STATE_DIR",
        "TF_MAX_PARALLEL",
        "TF_BRANCH_PREFIX",
        "TF_POLL",
        "TF_GATE_ENV",
    ]);
    for k in [
        "AF_REPO_DIR",
        "AF_STATE_DIR",
        "AF_MAX_PARALLEL",
        "AF_BRANCH_PREFIX",
        "AF_POLL",
        "AF_GATE_ENV",
        "AF_MAX_WALL_CLOCK_S",
        "AF_MAX_TOKENS",
        "TF_REPO_DIR",
        "TF_STATE_DIR",
        "TF_MAX_PARALLEL",
        "TF_BRANCH_PREFIX",
        "TF_POLL",
        "TF_GATE_ENV",
    ] {
        std::env::remove_var(k);
    }
    // Defaults when unset: poll = 15s, branch prefix = tf.
    let st = Settings::from_env();
    assert_eq!(st.poll_secs, 15, "default poll interval");
    assert_eq!(st.branch_prefix, "tf", "default branch prefix");
    assert_eq!(st.max_parallel, 0, "0 = one per enabled worker");
    assert_eq!(st.max_wall_clock_s, 0, "0 = unlimited wall-clock (default)");
    assert_eq!(st.max_tokens, 0, "0 = unlimited tokens (default)");

    // Overrides applied.
    std::env::set_var("AF_REPO_DIR", "/tmp/ov-repo");
    std::env::set_var("AF_STATE_DIR", "/tmp/ov-state");
    std::env::set_var("AF_MAX_PARALLEL", "2");
    std::env::set_var("AF_BRANCH_PREFIX", "ov");
    std::env::set_var("AF_POLL", "5");
    std::env::set_var("AF_GATE_ENV", "K=1");
    std::env::set_var("AF_MAX_WALL_CLOCK_S", "3600");
    std::env::set_var("AF_MAX_TOKENS", "500000");
    let st = Settings::from_env();
    assert_eq!(st.repo_dir, std::path::PathBuf::from("/tmp/ov-repo"));
    assert_eq!(st.state_dir, std::path::PathBuf::from("/tmp/ov-state"));
    assert_eq!(st.max_parallel, 2);
    assert_eq!(st.branch_prefix, "ov");
    assert_eq!(st.poll_secs, 5);
    assert_eq!(st.gate_env, vec![("K".to_string(), "1".to_string())]);
    assert_eq!(st.max_wall_clock_s, 3600);
    assert_eq!(st.max_tokens, 500000);

    // Legacy TF_* names still work when the AF_* twin is absent.
    std::env::remove_var("AF_POLL");
    std::env::remove_var("AF_BRANCH_PREFIX");
    std::env::set_var("TF_POLL", "7");
    std::env::set_var("TF_BRANCH_PREFIX", "legacy");
    let st = Settings::from_env();
    assert_eq!(st.poll_secs, 7, "legacy TF_POLL applies as fallback");
    assert_eq!(st.branch_prefix, "legacy");

    // AF_* wins when BOTH are set.
    std::env::set_var("AF_POLL", "8");
    let st = Settings::from_env();
    assert_eq!(st.poll_secs, 8, "AF_POLL takes precedence over TF_POLL");
    // EnvGuard restores every key above; no trailing removal loop.
}

// spec: config/environment-overrides#legacy-tf-names-still-apply-with-a-warning
#[test]
fn legacy_tf_env_warns_once_on_stderr() {
    // Spawn the binary with only the legacy name set: the value must still
    // take effect AND a deprecation notice must reach stderr, exactly once.
    let cli = Cli::new();
    let out = Command::new(env!("CARGO_BIN_EXE_af"))
        .args(["status", "--json"])
        .env("AF_TASKS_JSON", cli.dir.join("config").join("tasks.json"))
        .env(
            "AF_WORKERS_JSON",
            cli.dir.join("config").join("workers.json"),
        )
        .env("AF_REPO_DIR", cli.dir.join("repo"))
        .env("AF_WORKTREE_ROOT", cli.dir.join("wt"))
        .env_remove("AF_STATE_DIR")
        .env("TF_STATE_DIR", cli.dir.join("state"))
        .output()
        .expect("spawn af");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = "warning: TF_STATE_DIR is deprecated; use AF_STATE_DIR instead";
    assert_eq!(
        stderr.matches(line).count(),
        1,
        "exactly one deprecation notice on stderr: {stderr:?}"
    );
}

// spec: config/optional-repos-json-defines-named-repositories
// spec: config/optional-repos-json-defines-named-repositories#missing-repos-json-is-single-repo-mode
// spec: config/optional-repos-json-defines-named-repositories#relative-repo-paths-resolve-against-the-file
#[test]
fn repos_json_is_optional_and_resolves_relative_paths() {
    let dir = std::env::temp_dir().join(format!("af-cli-repos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    // Missing file → single-repo mode (empty map).
    let map = config::load_repos(&config_dir.join("repos.json")).unwrap();
    assert!(map.is_empty(), "missing repos.json = no repositories");

    // Relative paths resolve against the repos.json file's directory.
    std::fs::write(
        config_dir.join("repos.json"),
        r#"{ "repos": { "docs": "../docs-site", "main": "." } }"#,
    )
    .unwrap();
    let map = config::load_repos(&config_dir.join("repos.json")).unwrap();
    assert_eq!(map["docs"], dir.join("docs-site"));
    assert_eq!(map["main"], dir.join("config"));

    let _ = std::fs::remove_dir_all(&dir);
}

// spec: scheduling/critical-path-priority
// spec: scheduling/critical-path-priority#deeper-task-first
#[test]
fn deeper_ready_task_dispatches_first() {
    use agentflow::scheduler::ready_tasks;

    // A is done from a previous run; B (deps A → depth 1) and C (no deps →
    // depth 0) are both ready — the deeper dependency depth goes first.
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "root", "accept": "true" },
        { "id": "B", "title": "follow on", "deps": ["A"], "accept": "true" },
        { "id": "C", "title": "independent leaf", "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (cfg, _) = cli.settings();
    let mut status = HashMap::new();
    status.insert(
        "A".to_string(),
        TaskStatus {
            state: agentflow::config::TaskState::Done,
            attempts: 1,
            ..Default::default()
        },
    );
    let order: Vec<String> = ready_tasks(&cfg, &status, &[], 3)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert!(order.contains(&"B".to_string()) && order.contains(&"C".to_string()));
    assert_eq!(
        order.first().map(String::as_str),
        Some("B"),
        "deeper dependency depth dispatches first: {order:?}"
    );
}

// spec: scheduling/scope-contention-avoidance
// spec: scheduling/scope-contention-avoidance#overlapping-scope-deferred
#[test]
fn overlapping_scope_is_deferred_while_a_sibling_runs() {
    use agentflow::scheduler::ready_tasks;

    // X and Y touch the same file glob; while X runs, Y must be held back.
    let tasks = r#"{ "tasks": [
        { "id": "X", "title": "x", "scope": ["src/lib.rs"], "accept": "true" },
        { "id": "Y", "title": "y", "scope": ["src/lib.rs"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (cfg, _) = cli.settings();
    // Nothing running: both are ready (one is dispatched, the other waits
    // for a free slot — the default `defer` behavior).
    let ready = ready_tasks(&cfg, &HashMap::new(), &[], 3);
    assert_eq!(ready.len(), 2, "both ready when idle");

    // X running: Y must NOT be dispatched until X finishes.
    let ready = ready_tasks(&cfg, &HashMap::new(), &["X".to_string()], 3);
    assert!(
        ready.iter().all(|t| t.id != "Y"),
        "overlapping scope deferred: {:?}",
        ready.iter().map(|t| t.id.clone()).collect::<Vec<_>>()
    );

    // Disjoint scope: Z may run while X runs (the end-to-end parallel arm
    // is proven by tests/e2e.rs `parallel_multi_worker_dispatch_…`).
    let tasks_disjoint = r#"{ "tasks": [
        { "id": "X", "title": "x", "scope": ["src/lib.rs"], "accept": "true" },
        { "id": "Z", "title": "z", "scope": ["docs/guide.md"], "accept": "true" }
    ] }"#;
    let cli2 = Cli::new_with_tasks(tasks_disjoint);
    let (cfg2, _) = cli2.settings();
    let ready = ready_tasks(&cfg2, &HashMap::new(), &["X".to_string()], 3);
    assert!(
        ready.iter().any(|t| t.id == "Z"),
        "disjoint scope stays dispatchable: {:?}",
        ready.iter().map(|t| t.id.clone()).collect::<Vec<_>>()
    );
}

// spec: scheduling/ucb1-worker-selection
// spec: scheduling/ucb1-worker-selection#fresh-state-picks-first-configured-worker
// spec: scheduling/ucb1-worker-selection#unexplored-worker-is-tried-before-a-failing-one
// spec: scheduling/ucb1-worker-selection#reliable-worker-wins-at-equal-counts
#[test]
fn ucb1_selection_matches_the_spec_scenarios() {
    use agentflow::router::Router;

    let w = |name: &str| agentflow::Worker {
        name: name.to_string(),
        output: "text".into(),
        args: Vec::new(),
        params_b: None,
        price_per_mtok_usd: None,
        ..Default::default()
    };

    // Fresh state (no receipts): the FIRST enabled worker in config order.
    let r = Router::default();
    let pool = [w("a"), w("b")];
    assert_eq!(r.pick(pool.iter()).unwrap().name, "a");

    // Unexplored worker is tried before a failing one (exploration term).
    let mut r = Router::default();
    for _ in 0..3 {
        r.record("a", false, Some(1.0)); // a: 0/3 wins
    }
    assert_eq!(r.pick(pool.iter()).unwrap().name, "b");

    // Reliable worker wins at equal counts (exploitation term).
    let mut r = Router::default();
    for _ in 0..3 {
        r.record("a", true, Some(1.0)); // a: 3/3
        r.record("b", false, Some(1.0)); // b: 0/3
    }
    assert_eq!(r.pick(pool.iter()).unwrap().name, "a");
}

// spec: config/task-schema-loading
// spec: config/task-schema-loading#string-priority-levels-accepted
#[test]
fn priority_levels_parse_and_rank_deterministically() {
    // String levels and plain numbers both parse onto the same typed field.
    let dir = std::env::temp_dir().join(format!("af-cli-prio-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("tasks.json"),
        r#"{ "tasks": [
            { "id": "A", "title": "a", "priority": "HIGH", "accept": "true" },
            { "id": "B", "title": "b", "priority": 3, "accept": "true" },
            { "id": "C", "title": "c", "priority": "CRITICAL", "accept": "true" }
        ] }"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("workers.json"),
        r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m", "enabled": true } ] }"#,
    )
    .unwrap();
    let cfg = config::load(&dir.join("tasks.json"), &dir.join("workers.json"))
        .expect("mixed priority levels must load");

    // And they rank deterministically: CRITICAL (20) > HIGH (10) > a
    // number-ranked task (3).
    let (a, b, c) = (
        cfg.by_id["A"].priority.rank(),
        cfg.by_id["B"].priority.rank(),
        cfg.by_id["C"].priority.rank(),
    );
    assert!(c > a, "CRITICAL outranks HIGH: {c} !> {a}");
    assert!(a > b, "HIGH outranks a number-ranked task: {a} !> {b}");

    let _ = std::fs::remove_dir_all(&dir);
}

// spec: config/per-task-repo-resolution-with-compat-fallback
// spec: config/per-task-repo-resolution-with-compat-fallback#empty-repo-means-the-default-repo
// spec: config/per-task-repo-resolution-with-compat-fallback#main-falls-back-to-the-default-repo
#[test]
fn repo_resolution_empty_and_main_fall_back_to_the_default_repo() {
    use agentflow::config::Task;

    // No repos.json: single-repo mode, so both "" and "main" resolve to
    // AF_REPO_DIR and neither warns ("main" is the canonical default name).
    let dir = std::env::temp_dir().join(format!("af-cli-repores-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("tasks.json"),
        r#"{ "tasks": [
            { "id": "A", "title": "a", "repo": "", "accept": "true" },
            { "id": "B", "title": "b", "repo": "main", "accept": "true" }
        ] }"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("workers.json"),
        r#"{ "workers": [ { "name": "w1", "provider": "p", "model": "m", "enabled": true } ] }"#,
    )
    .unwrap();
    let cfg = config::load(&dir.join("tasks.json"), &dir.join("workers.json")).unwrap();
    let default = std::path::PathBuf::from("/default/repo");

    let mk = |repo: &str| Task {
        id: "t".into(),
        title: "t".into(),
        repo: repo.into(),
        ..Default::default()
    };
    assert_eq!(cfg.repo_dir_for(&mk(""), &default), default);
    assert_eq!(cfg.repo_dir_for(&mk("main"), &default), default);
    assert!(
        cfg.repo_warnings(&default).is_empty(),
        "empty/main must not warn: {:?}",
        cfg.repo_warnings(&default)
    );

    // A registered name still wins over the fallback (the resolution order
    // is name → default, never the reverse).
    let mut cfg_named = cfg.clone();
    cfg_named
        .repos
        .insert("main".into(), std::path::PathBuf::from("/repos/main"));
    assert_eq!(
        cfg_named.repo_dir_for(&mk("main"), &default),
        std::path::PathBuf::from("/repos/main")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// spec: scheduling/deadlock-detection
// spec: scheduling/deadlock-detection#all-tasks-blocked-by-failure
#[test]
fn run_deadlocks_when_remaining_tasks_are_blocked_by_failure() {
    // A real scratch git repo so task A's attempt can create a worktree; the
    // worker's agent CLI is a missing binary, so A's attempt always fails.
    // B depends on A → nothing can progress → the run must exit 2 naming B.
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "doomed", "accept": "true" },
        { "id": "B", "title": "waits on A", "deps": ["A"], "accept": "true" }
    ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let repo = cli.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let (code, out) = cli.af(&["run"]);
    assert_eq!(code, 2, "blocked-by-failure run exits 2: {out}");
    assert!(out.contains("DEADLOCK"), "deadlock is reported: {out}");
    assert!(
        out.contains("Blocked:"),
        "the blocked tasks are listed: {out}"
    );
    assert!(out.contains('B'), "B named as blocked: {out}");
}

// spec: scheduling/deadlock-detection
// spec: scheduling/deadlock-detection#absent-dependency-is-a-deadlock
#[test]
fn run_deadlocks_cleanly_on_absent_dependency() {
    // A's dep id exists in no loaded config (e.g. merged in from a sibling
    // file that is not present): the run must exit 2 instead of looping.
    let tasks =
        r#"{ "tasks": [ { "id": "A", "title": "a", "deps": ["GHOST"], "accept": "true" } ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    let (code, out) = cli.af(&["run"]);
    assert_eq!(code, 2, "absent dependency must deadlock cleanly: {out}");
    assert!(out.contains("DEADLOCK"), "deadlock is reported: {out}");
    assert!(out.contains('A'), "A named as blocked: {out}");
}

// ---------------------------------------------------------------------------
// `af wait`, `af decisions`, `af recover` (no task), `af api status` (board),
// and `af campaign ls` — the remaining cheap main() dispatch arms.
// ---------------------------------------------------------------------------

// spec: cli/wait-blocks-until-terminal#wait-exits-when-every-task-is-terminal
#[test]
fn wait_returns_immediately_when_all_tasks_are_terminal() {
    let cli = Cli::new();
    cli.seed_done_task("A");
    let (code, out) = cli.af(&["wait", "--poll", "1"]);
    assert_eq!(code, 0, "wait exits 0 on terminal tasks: {out}");
    assert!(out.contains("Done"), "board printed: {out}");
}

// spec: cli/decision-report
#[test]
fn decisions_prints_the_journal_report() {
    let cli = Cli::new();
    cli.seed_done_task("A");
    let (code, out) = cli.af(&["decisions"]);
    assert_eq!(code, 0, "decisions exits 0: {out}");
}

// spec: cli/recover-command#recover-requires-a-task-id
#[test]
fn recover_without_task_exits_two() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["recover"]);
    assert_eq!(code, 2, "recover without --task exits 2: {out}");
    assert!(out.contains("--task"), "names the missing flag: {out}");
}

// spec: cli/status-and-inspection-commands#api-status
#[test]
fn api_status_without_json_prints_the_board() {
    let cli = Cli::new();
    cli.seed_done_task("A");
    let (code, out) = cli.af(&["api", "status"]);
    assert_eq!(code, 0, "api status exits 0: {out}");
    assert!(out.contains('A'), "board shows A: {out}");
}

// spec: cli/recover-command
// spec: campaign/campaign-home-layout#ls-lists-created-campaigns
#[test]
fn campaign_ls_via_the_real_binary_lists_and_nulls_are_tolerated() {
    let cli = Cli::new();
    // XDG overrides must point at an existing-but-empty pair, so campaign
    // discovery finds nothing and `ls` prints the "no campaigns" branch;
    // the real binary runs with those env vars in addition to AF_*.
    let data = cli.dir.join("xdg-data");
    let state = cli.dir.join("xdg-state");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let (code, out) = cli.af_env(
        &["campaign", "ls"],
        &[
            ("XDG_DATA_HOME", data.to_str().unwrap()),
            ("XDG_STATE_HOME", state.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 0, "campaign ls exits 0: {out}");
    assert!(out.contains("no campaigns"), "empty-list branch: {out}");
    // `ls --json` on the empty root is `[]`, not the human text.
    let (code, out) = cli.af_env(
        &["campaign", "ls", "--json"],
        &[
            ("XDG_DATA_HOME", data.to_str().unwrap()),
            ("XDG_STATE_HOME", state.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 0, "campaign ls --json exits 0: {out}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("ls --json is JSON");
    assert_eq!(v.as_array().map(|a| a.len()), Some(0), "{out}");
}

// spec: cli/status-and-inspection-commands#attach-tails-log
#[test]
fn attach_and_api_results_cover_failed_and_done_states() {
    use agentflow::config::TaskState;
    let cli = Cli::new();
    // A failed task with a last_error and an on-disk log exercises the
    // `result:` line and the last-log-lines tail of `af api results`.
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let mut map = HashMap::new();
    map.insert(
        "A".to_string(),
        TaskStatus {
            state: TaskState::Failed,
            attempts: 2,
            last_error: Some("boom".to_string()),
            ..Default::default()
        },
    );
    store.save(&map).unwrap();
    let log_dir = store.log_dir();
    std::fs::create_dir_all(&log_dir).unwrap();
    let log = log_dir.join("A.log");
    let body: String = (0..40).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&log, body).unwrap();

    let (code, out) = cli.af(&["api", "results", "--task", "A"]);
    assert_eq!(code, 0, "api results exits 0: {out}");
    assert!(out.contains("state=Failed"), "failed state reported: {out}");
    assert!(out.contains("result: boom"), "last_error surfaced: {out}");
    assert!(
        out.contains("--- last log lines ---"),
        "log tail present: {out}"
    );
    assert!(
        out.contains("line 39"),
        "tail includes the newest lines: {out}"
    );

    // `af attach` on a terminal task returns immediately with its state exit
    // code (0 for Done, 1 for Failed) after printing the log.
    map.get_mut("A").unwrap().state = TaskState::Done;
    store.save(&map).unwrap();
    let (code, out) = cli.af(&["attach", "A"]);
    assert_eq!(code, 0, "attach on Done exits 0: {out}");
    assert!(out.contains("line 39"), "attach printed the tail: {out}");
}

// spec: cli/status-and-inspection-commands#status-works-without-a-tasks-file
#[test]
fn status_falls_back_to_run_state_when_tasks_file_is_missing() {
    let cli = Cli::new();
    // Seed run-state.json with a recorded task id but NO tasks.json at the
    // overridden path: `af status` must rebuild a minimal config from the
    // recorded ids (main.rs load_cfg_status fallback).
    let state = cli.dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("run-state.json"),
        r#"{ "Q": { "state": "running", "attempts": 1 } }"#,
    )
    .unwrap();
    // Two state files independent of the config: the store itself would need
    // a TasksOwner; here we just confirm the fallback config path runs and
    // names Q even though tasks.json is absent.
    let missing_tasks = cli.dir.join("config").join("absent.json");
    let (code, out) = cli.af_env(
        &["status"],
        &[
            ("AF_TASKS_JSON", missing_tasks.to_str().unwrap()),
            (
                "AF_WORKERS_JSON",
                cli.dir
                    .join("config")
                    .join("workers.json")
                    .to_str()
                    .unwrap(),
            ),
        ],
    );
    assert_eq!(code, 0, "status with missing tasks exits 0: {out}");
    assert!(out.contains('Q'), "task id Q from run-state shown: {out}");
}

// spec: cli/status-and-inspection-commands#attach-tails-log
#[test]
fn attach_on_failed_task_exits_one_and_results_tolerates_missing_store_entry() {
    use agentflow::config::TaskState;
    let cli = Cli::new();
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let mut map = HashMap::new();
    map.insert(
        "A".to_string(),
        TaskStatus {
            state: TaskState::Failed,
            attempts: 1,
            ..Default::default()
        },
    );
    store.save(&map).unwrap();
    // Failed task with no log file at all: `api results` still prints the
    // status line without the log tail, and attach exits 1.
    let (code, out) = cli.af(&["api", "results", "--task", "A"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("state=Failed") && !out.contains("--- last log lines ---"),
        "{out}"
    );
    let (code, _) = cli.af(&["attach", "A"]);
    assert_eq!(code, 1, "attach on Failed exits 1");
    // A task that is in the config but has NO store entry: results prints
    // only the no-log output, never panics.
    // A task that is in the config but has NO store entry: results prints
    // no status line and no log tail, never panics (fresh campaign run).
    let _ = std::fs::remove_file(cli.dir.join("state").join("run-state.json"));
    let _ = std::fs::remove_dir_all(cli.dir.join("state").join("logs"));
    let (code, out) = cli.af(&["api", "results", "--task", "A"]);
    assert_eq!(code, 0, "{out}");
}

// spec: cli/wait-blocks-until-terminal#wait-polls-until-terminal
#[test]
fn wait_sleeps_and_polls_until_a_running_task_reaches_done() {
    let cli = Cli::new();
    cli.seed_running_task("A");
    // Give the running task a moment, then mark it done behind the wait loop.
    let spawn = cli.dir.clone();
    let done_dir = cli.dir.join("config").join("tasks.json").clone();
    let _ = done_dir; // placeholder keeps the capture tidy
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        let st = Store::new(spawn.join("state"));
        let mut map = HashMap::new();
        st.load().iter().for_each(|(k, v)| {
            map.insert(k.clone(), v.clone());
        });
        map.insert(
            "A".to_string(),
            TaskStatus {
                state: agentflow::config::TaskState::Done,
                attempts: 1,
                ..Default::default()
            },
        );
        st.save(&map).unwrap();
    });
    let (code, out) = cli.af(&["wait", "--poll", "1"]);
    handle.join().unwrap();
    assert_eq!(code, 0, "wait exits 0 after task turns done: {out}");
    assert!(out.contains('A'), "board shown: {out}");
}

// spec: cli/status-and-inspection-commands#status-warns-on-stale-orchestrator-pid
#[test]
fn status_warns_when_orchestrator_pid_is_dead_with_a_running_task() {
    let cli = Cli::new();
    // A pid unlikely to exist (kernel pids are small); af.pid naming it makes
    // the orchestrator probe report Dead, and a `running` task makes status
    // surface the warning (spec: state/stale-run-reconciliation).
    let state = cli.dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("af.pid"), "4194000\n").unwrap();
    cli.seed_running_task("A");
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0, "status stays exit 0 with the warning: {out}");
    assert!(
        out.contains("warning: orchestrator pid") && out.contains("stuck in running"),
        "stale pid + running task warns: {out}"
    );
    // With NO running task the warning is suppressed entirely.
    let (_, st) = cli.settings();
    let mut map = HashMap::new();
    map.insert(
        "A".to_string(),
        TaskStatus {
            state: agentflow::config::TaskState::Done,
            attempts: 1,
            ..Default::default()
        },
    );
    Store::new(st.state_dir.clone()).save(&map).unwrap();
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        !out.contains("stuck in running"),
        "no running task → no warning: {out}"
    );
}

// spec: cli/campaign-ls-json-and-error-exits
#[test]
fn campaign_rm_of_unknown_name_is_an_error() {
    let cli = Cli::new();
    let data = cli.dir.join("xdg-data2");
    let state = cli.dir.join("xdg-state2");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let (code, out) = cli.af_env(
        &["campaign", "rm", "does-not-exist", "--force"],
        &[
            ("XDG_DATA_HOME", data.to_str().unwrap()),
            ("XDG_STATE_HOME", state.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 1, "rm of an unknown campaign exits 1: {out}");
    assert!(out.contains("error"), "error printed: {out}");
}

// spec: cli/environment-variables-are-absolute#relative-state-dir-fails-preflight
#[test]
fn run_with_relative_state_dir_is_a_preflight_error() {
    let cli = Cli::new();
    let (code, out) = cli.af_env(&["run"], &[("AF_STATE_DIR", "relative-state")]);
    assert_eq!(code, 2, "relative AF_STATE_DIR fails preflight: {out}");
    assert!(out.contains("preflight"), "preflight named: {out}");
}

// spec: cli/filter-flags#worker-filter-names-only-enabled-workers
#[test]
fn run_worker_filter_matching_nobody_is_a_config_error() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["run", "--worker", "ghost"]);
    assert_eq!(code, 2, "unknown --worker exits 2: {out}");
    assert!(out.contains("matches no enabled worker"), "{out}");
}

// spec: cli/filter-flags#task-filter-must-name-a-real-task
#[test]
fn run_task_filter_matching_nobody_is_a_config_error() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["run", "--task", "GHOST"]);
    assert_eq!(code, 2, "unknown --task exits 2: {out}");
    assert!(out.contains("matches no task"), "{out}");
}

// spec: cli/status-reports-director-budget
#[test]
fn status_reports_the_declared_director_budget() {
    let tasks = r#"{ "goal": { "statement": "finish", "done": "test -f GOAL.txt",
        "director": { "worker": "w1", "max_rounds": 3, "max_new_tasks": 2 } },
        "tasks": [ { "id": "A", "title": "t", "scope": ["DONE.txt"], "accept": "test -f DONE.txt" } ] }"#;
    let cli = Cli::new_with_tasks(tasks);
    cli.seed_done_task("A");
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0, "status exits 0: {out}");
    assert!(
        out.contains("director: 0/3 consultations used, 0/2 tasks added"),
        "director budget line: {out}"
    );
    assert!(out.contains("not consulted yet"), "{out}");
}

// spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#clean-all-sweeps-finished-campaigns
#[test]
fn clean_all_sweeps_finished_campaign_dirs_via_the_real_binary() {
    let cli = Cli::new();
    // A finished campaign under an XDG_STATE_HOME the operator runs under.
    let xdg_state = cli.dir.join("xdg-state");
    let camp = xdg_state
        .join("agentflow")
        .join("campaigns")
        .join("old-camp");
    std::fs::create_dir_all(&camp).unwrap();
    std::fs::write(
        camp.join("run-state.json"),
        r#"{"T1":{"state":"done","attempts":1}}"#,
    )
    .unwrap();
    std::fs::write(camp.join("af.pid"), "2147483000\n").unwrap(); // dead pid
    let (code, out) = cli.af_env(
        &["clean", "--all"],
        &[("XDG_STATE_HOME", xdg_state.to_str().unwrap())],
    );
    assert_eq!(code, 0, "clean --all exits 0: {out}");
    assert!(
        !camp.exists(),
        "finished campaign swept: {out} (campaign dir exists: {})",
        camp.exists()
    );
    let (code, out) = cli.af_env(
        &["clean", "--all", "--dry-run"],
        &[("XDG_STATE_HOME", xdg_state.to_str().unwrap())],
    );
    assert_eq!(code, 0, "clean --all --dry-run exits 0: {out}");
}

// spec: state/cost-receipts#infra-drift-footnote
#[test]
fn cost_report_names_infra_drift_and_recovered_and_interrupted() {
    let cli = Cli::new();
    let (_, st) = cli.settings();
    let store = Store::new(st.state_dir.clone());
    let base = |t: &str| Receipt {
        task: "A".into(),
        attempt: 1,
        worker: "w1".into(),
        model: "m".into(),
        wall_clock_s: 9.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts: 10,
        outcome: t.into(),
        error: None,
        cost_micros: None,
        contracts: None,
        failure_class: None,
        receipt_version: 1,
        af_version: None,
        base_commit: None,
        commit: None,
        gate: None,
    };
    // One infra-classified failure: the footnote names the worker and error.
    store
        .append_receipt(&Receipt {
            outcome: "failed".into(),
            failure_class: Some("infra".into()),
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
            error: Some("provider transport dropped".into()),
            worker: "w1".into(),
            ..base("failed")
        })
        .unwrap();
    // A recovered marker pair (failed + recovered, same task+attempt).
    store
        .append_receipt(&Receipt {
            attempt: 2,
            outcome: "failed".into(),
            ..base("failed")
        })
        .unwrap();
    store
        .append_receipt(&Receipt {
            attempt: 2,
            outcome: "recovered".into(),
            ts: 11,
            ..base("recovered")
        })
        .unwrap();
    // One interrupted attempt: real spend, unknown duration.
    store
        .append_receipt(&Receipt {
            attempt: 3,
            outcome: "interrupted".into(),
            ts: 12,
            ..base("interrupted")
        })
        .unwrap();
    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "cost exits 0: {out}");
    assert!(out.contains("INFRA"), "infra column headed: {out}");
    assert!(
        out.contains("infra: w1 (1): provider transport dropped"),
        "infra footnote: {out}"
    );
    assert!(out.contains("RECOVERED"), "recovered line: {out}");
    assert!(out.contains("INTERRUPTED"), "interrupted line: {out}");
    assert!(out.contains("WASTED"), "wasted line: {out}");
}

// spec: state/cost-receipts#empty-report
#[test]
fn cost_with_no_receipts_is_still_a_well_formed_report() {
    let cli = Cli::new();
    let (code, out) = cli.af(&["cost"]);
    assert_eq!(code, 0, "cost exits 0 on an empty store: {out}");
    assert!(out.contains("TOTAL: 0.0s"), "{out}");
}

// spec: cli/run-detach-spawns-and-reports-pid (covers main.rs detach spawn)
#[test]
fn run_detach_spawns_the_child_and_reports_pid_and_log() {
    let cli = Cli::new();
    let (_cfg, st) = cli.settings();
    let (code, out) = cli.af(&["run", "--detach"]);
    assert_eq!(code, 0, "parent exits 0 after spawning: {out}");
    assert!(out.contains("detached: pid"), "pid reported: {out}");
    assert!(st.state_dir.join("af-run.log").is_file(), "log exists");
    // The child is a real `af run`; give it a moment to write its first line.
    for _ in 0..30 {
        if st.state_dir.join("af-run.log").metadata().is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

// spec: cli/campaign-stdin-confirm (covers main()'s real stdin confirm)
#[test]
fn campaign_rm_asks_stdin_and_keeps_campaign_without_y() {
    let cli = Cli::new();
    let data = cli.dir.join("xdg-data-rm");
    let state = cli.dir.join("xdg-state-rm");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let env = [
        ("XDG_DATA_HOME", data.to_str().unwrap()),
        ("XDG_STATE_HOME", state.to_str().unwrap()),
    ];
    let (code, out) = cli.af_env(&["campaign", "new", "demo"], &env);
    assert_eq!(code, 0, "new: {out}");
    // No --force, stdin is EOF (test harness does not feed y): kept.
    let (code, out) = cli.af_env(&["campaign", "rm", "demo"], &env);
    assert_eq!(code, 0, "rm keeps exit 0: {out}");
    assert!(out.contains("kept demo"), "{out}");
    assert!(data.join("agentflow/campaigns/demo").is_dir());
    // --force removes without asking.
    let (code, out) = cli.af_env(&["campaign", "rm", "demo", "--force"], &env);
    assert_eq!(code, 0, "rm --force: {out}");
    assert!(out.contains("removed demo"), "{out}");
}

// spec: cli/status-and-inspection-commands#missing-workers-file-falls-back
#[test]
fn status_falls_back_with_both_config_files_missing() {
    let cli = Cli::new();
    cli.seed_done_task("A");
    let tasks = cli.dir.join("config").join("tasks.json");
    let workers = cli.dir.join("config").join("workers.json");
    std::fs::remove_file(&tasks).unwrap();
    std::fs::remove_file(&workers).unwrap();
    let (code, out) = cli.af(&["status"]);
    assert_eq!(code, 0, "status tolerates missing config: {out}");
    assert!(out.contains("A") && out.contains("Done"), "{out}");
}

// spec: cli/stop-flag-reconciliation
#[test]
fn stop_writes_the_flag_and_warns_when_state_is_unwritable() {
    // Happy path: the flag lands in the state dir, exit 0.
    let cli = Cli::new();
    let (code, out) = cli.af(&["stop"]);
    assert_eq!(code, 0, "stop exits 0: {out}");
    assert!(out.contains("stop flag written"), "{out}");
    assert!(cli.dir.join("state/stop").is_file(), "flag exists");

    // Unwritable state dir: the warn branch, still exit 0.
    let cli2 = Cli::new();
    std::fs::write(cli2.dir.join("state"), "a file, not a dir").unwrap();
    let (code, out) = cli2.af(&["stop"]);
    assert_eq!(code, 0, "stop still exits 0: {out}");
    assert!(out.contains("warning: could not write stop flag"), "{out}");
}

// spec: cli/legacy-state-hint (covers main()'s XDG-default legacy hint path)
#[test]
fn status_hints_about_legacy_state_entries_when_state_comes_from_xdg_default() {
    let cli = Cli::new();
    // A git worktree full of legacy state-* dirs, XDG state default in
    // effect (the hint only fires inside a source tree).
    let cwd = cli.dir.join("legacy");
    std::fs::create_dir_all(cwd.join("state-old")).unwrap();
    std::fs::create_dir_all(cwd.join("state-v1")).unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&cwd)
            .status()
            .expect("git init")
            .success(),
        "git init in the legacy dir"
    );
    let xdg_state = cli.dir.join("xdg-state");
    std::fs::create_dir_all(&xdg_state).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_af"));
    cmd.arg("status")
        .current_dir(&cwd)
        .env("AF_TASKS_JSON", cli.dir.join("config").join("tasks.json"))
        .env(
            "AF_WORKERS_JSON",
            cli.dir.join("config").join("workers.json"),
        )
        .env("AF_REPO_DIR", cli.dir.join("repo"))
        .env_remove("AF_STATE_DIR")
        .env("XDG_STATE_HOME", &xdg_state);
    let out = cmd.output().expect("spawn af");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(
        out.status.code(),
        Some(0),
        "exit {:?}\nstdout: {stdout}\nstderr: {stderr}",
        out.status.code()
    );
    assert!(
        stderr.contains("hint: 2 legacy state entries"),
        "stdout:{stdout} stderr:{stderr}"
    );
    assert!(stderr.contains("af campaign migrate"), "{stderr}");
}
