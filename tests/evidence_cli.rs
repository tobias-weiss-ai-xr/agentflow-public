//! CLI contract tests for `af evidence --task ID`: ONE JSON document — the
//! evidence pack joining the task's declaration, its receipts as
//! export-schema-v1 records, its decision/director journal records, and
//! the git facts its merge produced.
//!
//! Each test spawns the real binary against a scratch campaign (config +
//! state + a real two-commit git repo) under the temp dir, exactly like the
//! other CLI tests. Receipts and journal records are written as on-disk
//! JSON files in the formats the loaders read, never as struct literals.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The pack's key set, in the exact order the spec pins.
const PACK_KEYS: [&str; 5] = ["schema_version", "task", "receipts", "journal", "git"];

/// The export-schema-v1 key set of each record under `receipts`, in the
/// order the export schema pins.
const V1_KEYS: [&str; 23] = [
    "schema_version",
    "task",
    "attempt",
    "ts",
    "outcome",
    "worker",
    "model",
    "failure_class",
    "wall_clock_s",
    "turns",
    "tokens",
    "prompt_tokens",
    "completion_tokens",
    "cost_micros",
    "cost_est_micros",
    "cost_basis",
    "contracts",
    "error",
    "receipt_version",
    "af_version",
    "base_commit",
    "commit",
    "gate",
];

/// A: multi-repo task (repo "scratch", resolved via repos.json). B:
/// single-repo task (no repo declared — the pack's `repo` is null).
const TASKS: &str = r#"{ "tasks": [
    { "id": "A", "title": "evidence me", "deps": [], "scope": ["DONE.txt"],
      "accept": "test -f DONE.txt", "repo": "scratch" },
    { "id": "B", "title": "gate fails", "deps": [], "scope": ["DONE.txt"],
      "accept": "test -f DONE.txt" }
] }"#;

/// w1 declares a PRICE, w2 only a params_b SIZE proxy — the same shapes the
/// export tests use, so the receipts' cost basis comes from real config.
const WORKERS: &str = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
    "workers": [
        { "name": "w1", "provider": "openai", "model": "m1", "price_per_mtok_usd": 2, "enabled": true, "cli": "unused" },
        { "name": "w2", "provider": "openai", "model": "m2", "params_b": 8, "enabled": true, "cli": "unused" }
    ] }"#;

/// One decision-journal record per task (the shape the decision journal's
/// reader deserializes).
fn decision_line(ts: u64, task: &str) -> String {
    format!(
        r#"{{"ts":{ts},"seq":1,"point":"prescreen","reason":null,"task":"{task}","attempt":1,"question":"next","options":["retry","give_up"],"probabilities":{{"retry":0.5,"give_up":0.5}},"raw_probabilities":[0.5,0.5],"top":"retry","p":0.5,"band":"apply","action":"retry","applied":true,"note":null,"calibrated":null,"temperature":null,"wall_clock_s":0.1,"error":null}}"#
    )
}

/// One director-journal record whose tasks map names ONLY the merged task.
const DIRECTOR_LINE: &str = r#"{"ts":9,"round":1,"reason":"check","explanation":"round 1","tasks":{"A":{"id":"A","title":"evidence me","status":"done","attempts":1}},"worker":"w1","actions":[]}"#;

struct Cli {
    dir: PathBuf,
    base: String,
    head: String,
}

impl Cli {
    fn new() -> Cli {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("af-evidence-cli-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();

        // A scratch git repo with two commits: the merge base and the
        // merged head, so the pack's diffstat is a REAL diff.
        let repo = dir.join("repo-scratch");
        let commits = two_commit_repo(&repo);
        let repos = format!(r#"{{ "repos": {{ "scratch": "{}" }} }}"#, repo.display());
        std::fs::write(config_dir.join("tasks.json"), TASKS).unwrap();
        std::fs::write(config_dir.join("workers.json"), WORKERS).unwrap();
        std::fs::write(config_dir.join("repos.json"), repos).unwrap();

        let cli = Cli {
            dir,
            base: commits.0,
            head: commits.1,
        };
        // The merged receipt carries the provenance; the failed one is a
        // legacy receipt without it (so it exports receipt_version 0 and
        // supplies no git facts).
        cli.receipt(
            "A",
            2,
            200,
            r#"{
                "task": "A", "attempt": 2, "worker": "w1", "model": "m1",
                "wall_clock_s": 12.5, "tokens": 7000, "turns": 4, "ts": 200,
                "outcome": "merged", "receipt_version": 1, "af_version": "af-test",
                "base_commit": "BASE", "commit": "HEAD"
            }"#,
        );
        cli.receipt(
            "B",
            1,
            100,
            r#"{
                "task": "B", "attempt": 1, "worker": "w2", "model": "m2",
                "wall_clock_s": 3.0, "tokens": 900, "ts": 100,
                "outcome": "failed", "error": "acceptance gate failed (exit 1)",
                "failure_class": "agent"
            }"#,
        );
        std::fs::write(
            cli.state_dir().join("decisions.jsonl"),
            format!("{}\n{}\n", decision_line(90, "A"), decision_line(91, "B")),
        )
        .unwrap();
        std::fs::write(
            cli.state_dir().join("director.jsonl"),
            format!("{DIRECTOR_LINE}\n"),
        )
        .unwrap();
        cli
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// Run the real binary with stdout and stderr kept APART.
    fn af(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_af"))
            .args(args)
            .env("AF_TASKS_JSON", self.dir.join("config").join("tasks.json"))
            .env(
                "AF_WORKERS_JSON",
                self.dir.join("config").join("workers.json"),
            )
            .env("AF_REPOS_JSON", self.dir.join("config").join("repos.json"))
            .env("AF_STATE_DIR", self.state_dir())
            .env("AF_REPO_DIR", self.dir.join("default-repo"))
            .env("AF_WORKTREE_ROOT", self.dir.join("wt"))
            .output()
            .expect("spawn af");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Write one receipt JSON file into `<state>/receipts/` under the
    /// on-disk name `Store::append_receipt` produces, so the loader sorts
    /// it exactly like a real receipt (ledger order).
    fn receipt(&self, task: &str, attempt: u32, ts: u64, body: &str) {
        let receipts = self.state_dir().join("receipts");
        std::fs::create_dir_all(&receipts).unwrap();
        let body = body.replace("BASE", &self.base).replace("HEAD", &self.head);
        std::fs::write(
            receipts.join(format!("{task}-{attempt}-{ts}-{ts:09}x.json")),
            body,
        )
        .unwrap();
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Create the scratch repo and return (base, head) commits.
fn two_commit_repo(repo: &std::path::Path) -> (String, String) {
    std::fs::create_dir_all(repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-b", "main"]);
    std::fs::write(repo.join("base.txt"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    std::fs::write(repo.join("DONE.txt"), "work\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "done"]);
    (base, git(&["rev-parse", "HEAD"]))
}

/// Byte offset of `"key":` in the rendered document (first occurrence), or
/// panic. Key order is asserted on the RENDERED text: parsing into a map
/// sorts the keys and would hide the pinned order.
fn offset(doc: &str, key: &str) -> usize {
    doc.find(&format!("\"{key}\":"))
        .unwrap_or_else(|| panic!("{key} missing from: {doc}"))
}

/// The pack's five top-level keys appear in the pinned order.
fn assert_pack_key_order(doc: &str) {
    let mut prev = 0;
    for key in PACK_KEYS {
        let off = offset(doc, key);
        assert!(off > prev, "{key} out of order in:\n{doc}");
        prev = off;
    }
}

/// Every v1 key appears in pinned order within `slice`.
fn assert_v1_key_order(slice: &str) {
    let mut prev = 0;
    for key in V1_KEYS {
        let off = offset(slice, key);
        assert!(off > prev, "{key} out of order in:\n{slice}");
        prev = off;
    }
}

// spec: cli/evidence-pack#pack-joins-declaration-receipts-journal-and-git
#[test]
fn pack_joins_declaration_receipts_journal_and_git() {
    let cli = Cli::new();
    let (code, stdout, stderr) = cli.af(&["evidence", "--task", "A"]);
    assert_eq!(code, 0, "exit 0, stderr: {stderr}");
    assert!(stderr.is_empty(), "nothing on stderr: {stderr}");
    let doc = stdout.trim_end().to_string();
    assert_pack_key_order(&doc);

    let value: serde_json::Value = serde_json::from_str(&doc).expect("one JSON document");
    assert_eq!(value["schema_version"], 1);
    // The declaration, verbatim from tasks.json.
    assert_eq!(value["task"]["id"], "A");
    assert_eq!(value["task"]["title"], "evidence me");
    assert_eq!(value["task"]["deps"], serde_json::json!([]));
    assert_eq!(value["task"]["scope"], serde_json::json!(["DONE.txt"]));
    assert_eq!(value["task"]["accept"], "test -f DONE.txt");
    assert_eq!(value["task"]["repo"], "scratch");
    // Exactly the task's receipts, as export-schema-v1 records.
    let receipts = value["receipts"].as_array().expect("receipts array");
    assert_eq!(receipts.len(), 1, "exactly A's receipts");
    assert_eq!(receipts[0]["schema_version"], 1);
    assert_eq!(receipts[0]["task"], "A");
    assert_eq!(receipts[0]["attempt"], 2);
    assert_eq!(receipts[0]["outcome"], "merged");
    assert_eq!(receipts[0]["receipt_version"], 1);
    assert_eq!(receipts[0]["af_version"], "af-test");
    // Exactly the records that name A, verbatim, in file order.
    let decisions = value["journal"]["decisions"].as_array().expect("decisions");
    assert_eq!(decisions.len(), 1, "exactly A's decision record");
    assert_eq!(decisions[0]["task"], "A");
    assert_eq!(decisions[0]["ts"], 90);
    let director = value["journal"]["director"].as_array().expect("director");
    assert_eq!(director.len(), 1, "the record naming A");
    assert!(director[0]["tasks"].get("A").is_some());
    assert!(director[0]["tasks"].get("B").is_none());
    // Real git facts from the merge: the two-commit repo's diff.
    assert_eq!(value["git"]["base_commit"], cli.base);
    assert_eq!(value["git"]["commit"], cli.head);
    let diffstat = value["git"]["diffstat"].as_str().expect("diffstat string");
    assert!(diffstat.contains("DONE.txt"), "{diffstat}");
    assert!(diffstat.contains("1 file changed"), "{diffstat}");

    // Each receipt record shows the v1 keys in the export's pinned order:
    // slice the text between the receipts and journal sections.
    let receipts_start = offset(&doc, "receipts");
    let journal_start = offset(&doc, "journal");
    assert_v1_key_order(&doc[receipts_start..journal_start]);
}

// spec: cli/evidence-pack#pack-of-an-unmerged-task-has-no-git-facts
#[test]
fn pack_of_unmerged_task_has_no_git_facts() {
    let cli = Cli::new();
    let (code, stdout, stderr) = cli.af(&["evidence", "--task", "B"]);
    assert_eq!(code, 0, "exit 0, stderr: {stderr}");
    let doc = stdout.trim_end().to_string();
    assert_pack_key_order(&doc);
    let value: serde_json::Value = serde_json::from_str(&doc).expect("one JSON document");
    // No receipt carries a commit → git is null; the other parts remain.
    assert!(value["git"].is_null(), "{}", value["git"]);
    assert_eq!(value["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(value["receipts"][0]["outcome"], "failed");
    assert_eq!(value["receipts"][0]["failure_class"], "agent");
    // A legacy receipt without receipt_version exports 0.
    assert_eq!(value["receipts"][0]["receipt_version"], 0);
    // Single-repo task: the declaration carries no repo name.
    assert!(value["task"]["repo"].is_null());
    // B's own decision record, never A's; no director record names B.
    let decisions = value["journal"]["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["task"], "B");
    assert_eq!(decisions[0]["ts"], 91);
    assert_eq!(value["journal"]["director"].as_array().unwrap().len(), 0);
}

// spec: cli/evidence-pack#unknown-task-exits-non-zero
#[test]
fn unknown_task_exits_non_zero_with_one_stderr_line() {
    let cli = Cli::new();
    let (code, stdout, stderr) = cli.af(&["evidence", "--task", "nope"]);
    assert_ne!(code, 0, "unknown task must exit non-zero");
    assert!(stdout.is_empty(), "nothing on stdout: {stdout}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "one stderr line: {stderr:?}");
    assert!(lines[0].contains("nope"), "line names the id: {stderr:?}");
    // And the command demands its --task ID (the pack is per task).
    let (code, stdout, stderr) = cli.af(&["evidence"]);
    assert_ne!(code, 0);
    assert!(stdout.is_empty());
    assert!(stderr.contains("--task"), "{stderr:?}");
}

// spec: cli/evidence-pack#out-writes-atomically
#[test]
fn out_writes_the_pack_atomically_and_leaves_no_temp_file() {
    let cli = Cli::new();
    // A dedicated output directory, so "no temporary file is left behind"
    // is assertable exactly.
    let outdir = cli.dir.join("outdir");
    std::fs::create_dir_all(&outdir).unwrap();
    let out = outdir.join("pack.json");
    let (code, stdout, stderr) =
        cli.af(&["evidence", "--task", "A", "--out", out.to_str().unwrap()]);
    assert_eq!(code, 0, "exit 0, stderr: {stderr}");
    assert!(stdout.is_empty(), "the document rides the file: {stdout}");
    // The file parses as ONE JSON document — the very document stdout
    // would have carried (same receipts, same config → deterministic).
    let body = std::fs::read_to_string(&out).unwrap();
    let value: serde_json::Value = serde_json::from_str(&body).expect("one JSON document");
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["task"]["id"], "A");
    let (_, stdout_plain, _) = cli.af(&["evidence", "--task", "A"]);
    assert_eq!(stdout_plain.trim_end(), body.trim_end(), "same pack");
    // No temporary file is left behind in the file's directory.
    let mut left: Vec<String> = std::fs::read_dir(&outdir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, vec!["pack.json".to_string()]);
}
