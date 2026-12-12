//! CLI contract tests for `af cost --export`: the stable schema-v1 JSON
//! Lines export of the selected cost ledger.
//!
//! Each test spawns the real binary against a scratch state dir whose
//! receipts are written as JSON FILES into `<state>/receipts/` using the
//! exact on-disk naming scheme `Store::append_receipt` uses
//! (`<task>-<attempt>-<ts>-<nanos padded to 9>x.json`), so the loader's
//! chronological order applies unchanged. Receipts are never built as
//! struct literals: tests speak the on-disk JSON dialect, assert values
//! only for keys the fixtures carry, and assert only presence/type of the
//! provenance keys (their join with real runs is verified by the
//! evidence-pack task).

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The v1 key set, in the exact order the schema pins.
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

const TASKS: &str = r#"{ "tasks": [
    { "id": "A", "title": "t", "scope": ["DONE.txt"], "accept": "test -f DONE.txt" },
    { "id": "B", "title": "t", "scope": ["DONE.txt"], "accept": "test -f DONE.txt" }
] }"#;

/// w1 declares a PRICE (real money, needs tokens to estimate), w2 declares
/// only a params_b SIZE proxy (a relative rate, never micro-USD). Receipts
/// may also name a worker absent from this config (`ghost`) — the one case
/// that must contribute no estimate at all.
const WORKERS: &str = r#"{ "defaults": { "max_attempts": 1, "accept_timeout_s": 10 },
    "workers": [
        { "name": "w1", "provider": "openai", "model": "m1", "price_per_mtok_usd": 2, "enabled": true, "cli": "unused" },
        { "name": "w2", "provider": "openai", "model": "m2", "params_b": 8, "enabled": true, "cli": "unused" }
    ] }"#;

struct Cli {
    dir: PathBuf,
}

impl Cli {
    fn new() -> Cli {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("af-export-cli-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("tasks.json"), TASKS).unwrap();
        std::fs::write(config_dir.join("workers.json"), WORKERS).unwrap();
        Cli { dir }
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// Run the real binary, keeping stdout and stderr APART — the `-`
    /// scenario pins the records to stdout and the summary to stderr, so
    /// the two streams must be assertable independently.
    fn af(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_af"))
            .args(args)
            .env("AF_TASKS_JSON", self.dir.join("config").join("tasks.json"))
            .env(
                "AF_WORKERS_JSON",
                self.dir.join("config").join("workers.json"),
            )
            .env("AF_STATE_DIR", self.state_dir())
            .env("AF_REPO_DIR", self.dir.join("repo"))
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
    /// it exactly like a real receipt.
    fn receipt(&self, task: &str, attempt: u32, ts: u64, nanos: u32, body: &str) {
        let receipts = self.state_dir().join("receipts");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::write(
            receipts.join(format!("{task}-{attempt}-{ts}-{nanos:09}x.json")),
            body,
        )
        .unwrap();
    }

    /// Write a torn (unreadable) receipt file: a well-formed name, a body
    /// no JSON parser accepts.
    fn torn_receipt(&self, name: &str) {
        let receipts = self.state_dir().join("receipts");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::write(receipts.join(name), "{ not json").unwrap();
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn num(v: Option<u64>) -> String {
    v.map_or_else(|| "null".to_string(), |n| n.to_string())
}

/// A complete receipt as its on-disk JSON document (legacy keys only, no
/// provenance — receipts on disk keep whatever schema they were written
/// with, and the loader drops unknown keys — which is exactly why the
/// tests assert only present keys).
fn receipt_body(
    task: &str,
    attempt: u32,
    ts: u64,
    worker: &str,
    tokens: Option<u64>,
    cost_micros: Option<u64>,
    wall_clock_s: f64,
) -> String {
    format!(
        r#"{{ "task": "{task}", "attempt": {attempt}, "worker": "{worker}", "model": "m1",
             "wall_clock_s": {wall_clock_s}, "tokens": {tok}, "turns": 3,
             "prompt_tokens": {ptok}, "completion_tokens": {ctok},
             "ts": {ts}, "outcome": "merged", "error": null,
             "cost_micros": {cost}, "contracts": null, "failure_class": null }}"#,
        tok = num(tokens),
        ptok = num(tokens.map(|t| t * 7 / 10)),
        ctok = num(tokens.map(|t| t * 3 / 10)),
        cost = num(cost_micros),
    )
}

/// Byte offset of `"key":` inside a JSON line, or None when absent. Used to
/// assert the v1 key ORDER on the serialized line — parsing into a
/// serde_json::Map would sort the keys and hide the order.
fn key_offset(line: &str, key: &str) -> Option<usize> {
    line.find(&format!("\"{key}\":"))
}

/// Assert ONE line is one schema-v1 export record: a single JSON object
/// carrying exactly the v1 key set, serialized in the pinned order.
fn assert_v1_record(line: &str) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("one JSON object per line: {e}: {line}"));
    let object = value.as_object().expect("a JSON object");
    assert_eq!(
        object.len(),
        V1_KEYS.len(),
        "exactly the v1 key set: {line}"
    );
    assert_eq!(value["schema_version"], 1, "schema_version is 1: {line}");
    let mut prev = 0;
    for key in V1_KEYS {
        let off = key_offset(line, key).unwrap_or_else(|| panic!("{key} missing: {line}"));
        assert!(off > prev, "{key} out of v1 order: {line}");
        prev = off;
    }
    value
}

// spec: cli/cost-ledger-export#export-writes-one-json-object-per-line
#[test]
fn export_writes_one_json_object_per_line_in_v1_key_order() {
    let cli = Cli::new();
    // Ledger order is (ts, file name): A/1, A/2, B/1, B/2. The attempts
    // cover every cost_basis branch: a priced estimate, a params_b proxy
    // (a rate, never micro-USD), a worker absent from the config (no
    // estimate, never a guess) and a measured provider-reported cost.
    cli.receipt(
        "A",
        1,
        1_000,
        1,
        &receipt_body("A", 1, 1_000, "w1", Some(500_000), None, 1.5),
    );
    cli.receipt(
        "A",
        2,
        2_000,
        2,
        &receipt_body("A", 2, 2_000, "w2", Some(250_000), None, 2.0),
    );
    cli.receipt(
        "B",
        1,
        3_000,
        3,
        &receipt_body("B", 1, 3_000, "ghost", Some(100_000), None, 3.0),
    );
    cli.receipt(
        "B",
        2,
        4_000,
        4,
        &receipt_body("B", 2, 4_000, "w1", Some(500_000), Some(12_300), 4.0),
    );
    let out_path = cli.dir.join("out.jsonl");
    let (code, stdout, stderr) = cli.af(&["cost", "--export", out_path.to_str().unwrap()]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert_eq!(stderr, "", "the file path keeps stderr clean");
    assert_eq!(
        stdout,
        format!("exported 4 receipts to {}\n", out_path.display()),
        "the summary line reports the count"
    );

    let text = std::fs::read_to_string(&out_path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "exactly one line per receipt: {text:?}");
    for (i, line) in lines.iter().enumerate() {
        let value = assert_v1_record(line);
        assert_eq!(value["receipt_version"], 0, "absent on disk, exports 0");
        for key in ["af_version", "base_commit", "commit", "gate"] {
            assert!(value[key].is_null(), "{key} null until provenance exists");
        }
        // Ledger order, not config order: the records follow the receipts.
        let expected_task = if i < 2 { "A" } else { "B" };
        assert_eq!(value["task"], expected_task);
        assert_eq!(value["attempt"], (i % 2) as u64 + 1);
    }
    // The cost_basis ladder, per receipt, exactly as the report folds it:
    // 500k tokens at $2/Mtok = 1,000,000 micro-USD estimated; the params_b
    // proxy and the absent worker yield null, never a guess; the measured
    // cost is copied verbatim.
    let values: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(values[0]["cost_basis"], "estimated");
    assert_eq!(values[0]["cost_est_micros"], 1_000_000);
    assert!(values[1]["cost_basis"].is_null(), "{:#}", values[1]);
    assert!(values[1]["cost_est_micros"].is_null());
    assert!(values[2]["cost_basis"].is_null(), "{:#}", values[2]);
    assert_eq!(values[3]["cost_basis"], "measured");
    assert_eq!(values[3]["cost_est_micros"], 12_300);
    assert_eq!(values[3]["cost_micros"], 12_300);
}

// spec: cli/cost-ledger-export#export-honors-the-cost-filters
#[test]
fn export_honors_the_cost_task_filter_like_the_text_report() {
    let cli = Cli::new();
    cli.receipt(
        "A",
        1,
        1_000,
        1,
        &receipt_body("A", 1, 1_000, "w1", Some(500_000), None, 1.5),
    );
    cli.receipt(
        "A",
        2,
        2_000,
        2,
        &receipt_body("A", 2, 2_000, "w1", Some(250_000), None, 2.0),
    );
    cli.receipt(
        "B",
        1,
        3_000,
        3,
        &receipt_body("B", 1, 3_000, "w2", Some(100_000), None, 3.0),
    );
    let full_path = cli.dir.join("full.jsonl");
    let sel_path = cli.dir.join("sel.jsonl");
    let (code, _, stderr) = cli.af(&["cost", "--export", full_path.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = cli.af(&[
        "cost",
        "--export",
        sel_path.to_str().unwrap(),
        "--task",
        "A",
    ]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert_eq!(
        stdout,
        format!("exported 2 receipts to {}\n", sel_path.display())
    );

    // The filtered export holds EXACTLY the full export's A records, in the
    // same (ledger) order — one selection, two renderings.
    let full = std::fs::read_to_string(&full_path).unwrap();
    let sel = std::fs::read_to_string(&sel_path).unwrap();
    let expected: Vec<&str> = full
        .lines()
        .filter(|l| l.contains("\"task\":\"A\""))
        .collect();
    let got: Vec<&str> = sel.lines().collect();
    assert_eq!(got, expected);
    assert_eq!(got.len(), 2);

    // And the text report for the same filter selects the same receipts:
    // A's row shows both attempts (and B's row shows none).
    let (code, report, _) = cli.af(&["cost", "--task", "A"]);
    assert_eq!(code, 0);
    let row = report
        .lines()
        .find(|l| l.split_whitespace().next() == Some("A"))
        .expect("A's table row");
    assert_eq!(
        row.split_whitespace().nth(1),
        Some("2"),
        "text report selects A's 2 attempts: {row}"
    );
    assert!(
        !report
            .lines()
            .any(|l| l.split_whitespace().next() == Some("B")),
        "the filter excludes B from the report: {report}"
    );
}

// spec: cli/cost-ledger-export#dash-writes-the-records-to-standard-output
#[test]
fn export_dash_writes_records_to_stdout_and_summary_to_stderr() {
    let cli = Cli::new();
    cli.receipt(
        "A",
        1,
        1_000,
        1,
        &receipt_body("A", 1, 1_000, "w1", Some(500_000), None, 1.5),
    );
    cli.receipt(
        "B",
        1,
        2_000,
        2,
        &receipt_body("B", 1, 2_000, "w1", None, None, 2.0),
    );
    let (code, stdout, stderr) = cli.af(&["cost", "--export", "-"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    // Records ONLY on stdout: one schema-v1 object per line, nothing else.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "one line per receipt: {stdout:?}");
    for line in &lines {
        assert_v1_record(line);
    }
    assert!(
        !stdout.contains("exported"),
        "the summary never rides stdout: {stdout:?}"
    );
    // The summary line goes to standard error, naming `-` as the path.
    assert_eq!(stderr, "exported 2 receipts to -\n", "summary on stderr");
    assert!(
        !stderr.contains("\"schema_version\""),
        "no records on stderr: {stderr:?}"
    );
}

// spec: cli/cost-ledger-export#export-is-deterministic
#[test]
fn export_is_deterministic() {
    let cli = Cli::new();
    cli.receipt(
        "A",
        1,
        1_000,
        1,
        &receipt_body("A", 1, 1_000, "w1", Some(500_000), None, 1.5),
    );
    // A failed attempt with an error string (free text is the classic
    // nondeterminism trap — ordering, escaping, truncation).
    let failed = receipt_body("A", 2, 2_000, "w2", Some(250_000), None, 2.0)
        .replace("\"outcome\": \"merged\"", "\"outcome\": \"failed\"")
        .replace(
            "\"error\": null",
            "\"error\": \"acceptance gate failed (exit 1): scope b.rs\"",
        )
        .replace("\"failure_class\": null", "\"failure_class\": \"agent\"");
    cli.receipt("A", 2, 2_000, 2, &failed);
    cli.receipt(
        "B",
        1,
        3_000,
        3,
        &receipt_body("B", 1, 3_000, "ghost", None, None, 3.0),
    );
    let first = cli.dir.join("first.jsonl");
    let second = cli.dir.join("second.jsonl");
    let (code, _, stderr) = cli.af(&["cost", "--export", first.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stderr, "", "every receipt is readable — no warnings");
    let (code, _, stderr) = cli.af(&["cost", "--export", second.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    let (code, dash, stderr) = cli.af(&["cost", "--export", "-"]);
    assert_eq!(code, 0, "{stderr}");

    let bytes = std::fs::read(&first).unwrap();
    assert_eq!(
        bytes,
        std::fs::read(&second).unwrap(),
        "two runs over the same ledger are byte-identical"
    );
    assert_eq!(
        bytes,
        dash.as_bytes(),
        "the file and the `-` stream carry the same records"
    );
    assert_eq!(bytes.last(), Some(&b'\n'), "one line per record");
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 3);
}

// spec: cli/cost-ledger-export#torn-receipts-warn-but-do-not-block
#[test]
fn torn_receipt_warns_but_does_not_block() {
    let cli = Cli::new();
    cli.receipt(
        "A",
        1,
        1_000,
        1,
        &receipt_body("A", 1, 1_000, "w1", Some(500_000), None, 1.5),
    );
    cli.torn_receipt("TORN-1-2-000000003x.json");
    let out_path = cli.dir.join("out.jsonl");
    let (code, stdout, stderr) = cli.af(&["cost", "--export", out_path.to_str().unwrap()]);
    assert_eq!(
        code, 0,
        "a torn receipt never blocks the export: {stdout}{stderr}"
    );
    assert!(
        stderr.contains("warning: unreadable receipt TORN-1-2-000000003x.json"),
        "the torn file is reported by name: {stderr:?}"
    );
    // EXACTLY the same warning line the text report prints.
    let (code, report, _) = cli.af(&["cost"]);
    assert_eq!(code, 0);
    let report_warning = report
        .lines()
        .find(|l| l.starts_with("warning: "))
        .expect("the text report warns too");
    assert!(
        stderr.contains(report_warning),
        "export warning {report_warning:?} not found in {stderr:?}"
    );
    // Every readable receipt is still exported, torn ones are not.
    let text = std::fs::read_to_string(&out_path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "only the readable receipt: {text:?}");
    let value = assert_v1_record(lines[0]);
    assert_eq!(value["task"], "A");
    assert!(stdout.contains("exported 1 receipts to"), "{stdout}");
}

#[test]
fn export_reports_an_unusable_path_as_an_error() {
    let cli = Cli::new();
    cli.receipt(
        "A",
        1,
        1_000,
        1,
        &receipt_body("A", 1, 1_000, "w1", Some(500_000), None, 1.5),
    );
    // A path with no file name cannot name an export file.
    let (code, stdout, stderr) = cli.af(&["cost", "--export", ""]);
    assert_eq!(code, 2);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("error: af cost --export"),
        "the failure is named on stderr: {stderr:?}"
    );
    // A missing parent directory cannot be replaced atomically.
    let (code, stdout, stderr) = cli.af(&[
        "cost",
        "--export",
        cli.dir.join("nope").join("out.jsonl").to_str().unwrap(),
    ]);
    assert_eq!(code, 2);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("error: af cost --export"),
        "the failure is named on stderr: {stderr:?}"
    );
}
