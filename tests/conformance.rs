//! Reusable storage conformance suite.
//!
//! Every persistence backend agentflow may grow (today only the JSON
//! [`Store`], tomorrow sqlite/redb/…) must pass the same contract:
//!
//! 1. a torn write never corrupts the readable status file;
//! 2. receipts are append-only — equal keys never overwrite one another;
//! 3. `load_receipts()` is ordered by timestamp;
//! 4. a saved status map round-trips through a fresh handle.
//!
//! `conformance_suite` is generic over [`StateStore`], so the same checks can
//! be pointed at any backend. The `#[test]`s below run it against `Store`, the
//! backend shipped today; each test gets its own temp dir so they stay
//! independent under cargo's parallel test runner.

use agentflow::state::{Receipt, StateStore, Store, TaskStatus};
use agentflow::TaskState;
use std::collections::HashMap;
use std::path::PathBuf;

fn tmpdir() -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("af-conformance-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sample_map() -> HashMap<String, TaskStatus> {
    let mut m = HashMap::new();
    m.insert(
        "A".to_string(),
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
            base_branch: None,
        },
    );
    m
}

fn receipt(task: &str, attempt: u32, ts: u64) -> Receipt {
    Receipt {
        task: task.to_string(),
        attempt,
        worker: "w1".to_string(),
        model: "m".to_string(),
        wall_clock_s: 1.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts,
        outcome: "merged".to_string(),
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

/// A leftover partial temp file must never override the real status file.
fn check_torn_write_never_corrupts<S: StateStore>(make: &impl Fn() -> S) {
    let store = make();
    store.save(&sample_map()).expect("save status");

    let dir = store
        .status_file()
        .parent()
        .expect("status file lives in a directory")
        .to_path_buf();
    std::fs::write(
        dir.join("run-state.json.tmp12345"),
        r#"{ "A": { "state": "running", "#,
    )
    .expect("simulate an interrupted write");

    let loaded = store.load();
    assert_eq!(loaded.len(), 1, "partial temp file must not add entries");
    assert_eq!(loaded["A"].state, TaskState::Done);
    let raw = std::fs::read_to_string(store.status_file()).expect("read status file");
    assert!(
        raw.contains("done"),
        "the real status file must win over the partial temp file"
    );
}

/// Two receipts with the same (task, attempt, ts) must both survive.
fn check_append_only_receipts_never_overwrite<S: StateStore>(make: &impl Fn() -> S) {
    let store = make();
    store
        .append_receipt(&receipt("T", 1, 10))
        .expect("first receipt");
    store
        .append_receipt(&receipt("T", 1, 10))
        .expect("second receipt");

    let matching = store
        .load_receipts()
        .into_iter()
        .filter(|r| r.task == "T" && r.attempt == 1 && r.ts == 10)
        .count();
    assert_eq!(
        matching, 2,
        "append-only storage must not overwrite a receipt with an equal key"
    );
}

/// `load_receipts()` must be ascending by timestamp.
fn check_receipts_order_by_timestamp<S: StateStore>(make: &impl Fn() -> S) {
    let store = make();
    for ts in [30u64, 10, 20] {
        store
            .append_receipt(&receipt("O", 1, ts))
            .expect("append receipt");
    }

    let loaded = store.load_receipts();
    assert!(
        loaded.windows(2).all(|w| w[0].ts <= w[1].ts),
        "receipts must load in ascending timestamp order"
    );
    let ordered: Vec<u64> = loaded
        .iter()
        .filter(|r| r.task == "O")
        .map(|r| r.ts)
        .collect();
    assert_eq!(
        ordered,
        vec![10, 20, 30],
        "receipts must be sorted by ts, not insertion order"
    );
}

/// Receipts appended within one timestamp load in append order (state
/// spec). The sub-second part of a receipt's identity must order as a
/// NUMBER: the JSON store once compared unpadded nanos as text, so
/// `…-123456789x.json` sorted before `…-50000000x.json` and every
/// `last()` reader (cost report, status verdicts, director journal) saw
/// the wrong receipt.
fn check_same_timestamp_receipts_keep_append_order<S: StateStore>(make: &impl Fn() -> S) {
    let store = make();
    // Distinct tasks so the order is readable from the loaded sequence.
    let names = ["S1", "S2", "S3", "S4"];
    for (i, task) in names.iter().enumerate() {
        let mut r = receipt(task, 1, 1_700_000_000);
        r.model = format!("seq-{i}");
        store.append_receipt(&r).expect("append receipt");
    }
    let loaded: Vec<String> = store
        .load_receipts()
        .iter()
        .filter(|r| r.ts == 1_700_000_000)
        .map(|r| r.model.clone())
        .collect();
    assert_eq!(
        loaded,
        ["seq-0", "seq-1", "seq-2", "seq-3"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        "same-timestamp receipts must load in append order"
    );
}

/// Saving then loading from a fresh handle must yield an equal map.
fn check_save_roundtrips_across_reopen<S: StateStore>(make: &impl Fn() -> S) {
    let store = make();
    let map = sample_map();
    store.save(&map).expect("save status");

    let reopened = make();
    assert_eq!(
        reopened.load(),
        map,
        "a fresh handle over the same location must see the saved map"
    );
}

/// Run every storage conformance check against a backend factory.
///
/// `make` must return handles to the *same* storage location so the reopen
/// check is meaningful; callers give each backend invocation its own temp dir.
pub fn conformance_suite<S: StateStore>(make: impl Fn() -> S) {
    check_torn_write_never_corrupts(&make);
    check_append_only_receipts_never_overwrite(&make);
    check_receipts_order_by_timestamp(&make);
    check_same_timestamp_receipts_keep_append_order(&make);
    check_save_roundtrips_across_reopen(&make);
}

// spec: state/status-persistence
// spec: state/status-persistence#torn-write-never-corrupts
// spec: state/storage-backend-conformance-suite
// spec: state/storage-backend-conformance-suite#torn-write-never-corrupts
#[test]
fn conformance_torn_write_never_corrupts() {
    let dir = tmpdir();
    conformance_suite(move || Store::new(dir.clone()));
}

// spec: state/storage-backend-conformance-suite#receipts-are-append-only
#[test]
fn conformance_append_only_receipts_never_overwrite() {
    let dir = tmpdir();
    conformance_suite(move || Store::new(dir.clone()));
}

// spec: state/storage-backend-conformance-suite#receipts-order-by-timestamp
#[test]
fn conformance_receipts_order_by_timestamp() {
    let dir = tmpdir();
    conformance_suite(move || Store::new(dir.clone()));
}

// spec: state/storage-backend-conformance-suite#same-timestamp-receipts-keep-append-order
#[test]
fn conformance_same_timestamp_receipts_keep_append_order() {
    let dir = tmpdir();
    conformance_suite(move || Store::new(dir.clone()));
}

// spec: state/storage-backend-conformance-suite#save-round-trips-across-reopen
// spec: state/storage-backend-conformance-suite#shipped-backend-conforms
#[test]
fn conformance_save_roundtrips_across_reopen() {
    let dir = tmpdir();
    conformance_suite(move || Store::new(dir.clone()));
}

/// Legacy receipts (written before `outcome`/`error` existed) stay loadable
/// (state spec): a receipts file with neither field deserializes as a
/// successful pre-routing receipt — outcome `"merged"`, error `None` — so
/// `af cost` output is unchanged for old state dirs.
// spec: state/cost-receipts#legacy-receipts-stay-loadable
// spec: state/cost-receipts#legacy-receipts-parse-with-no-error
#[test]
fn legacy_receipts_load_as_merged_with_no_error() {
    let dir = tmpdir();
    let receipts = dir.join("receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    // Pre-routing shape: task/attempt/worker/model/wall_clock_s/tokens/ts
    // only — no `outcome`, no `error`.
    std::fs::write(
        receipts.join("A-1-0.json"),
        r#"{"task":"A","attempt":1,"worker":"w1","model":"m","wall_clock_s":1.0,"tokens":null,"ts":0}"#,
    )
    .unwrap();
    let loaded = Store::new(dir.clone()).load_receipts();
    assert_eq!(loaded.len(), 1, "legacy receipt loads: {loaded:?}");
    assert_eq!(loaded[0].outcome, "merged", "defaults to merged");
    assert_eq!(
        loaded[0].error, None,
        "no failure reason on legacy receipts"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Receipts round-trip the harness turn count and the prompt/completion
/// token split, and receipts written before those fields existed load with
/// `None` (WO campaign analysis 2026-10-31: turn-cap was the dominant
/// failure kind — 12 of 19 — and cost estimation used a guessed 3:1 blend;
/// both meant grepping logs; now they are first-class receipt data).
// spec: state/cost-receipts#receipts-roundtrip-turns
#[test]
fn receipts_roundtrip_turns_and_default_none_for_legacy() {
    let dir = tmpdir();
    let store = Store::new(dir.clone());
    store
        .append_receipt(&Receipt {
            task: "A".into(),
            attempt: 1,
            worker: "w1".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: Some(1000),
            turns: Some(96),
            prompt_tokens: Some(900),
            completion_tokens: Some(100),
            ts: 0,
            outcome: "failed".into(),
            error: Some("harness: turn cap 96 reached".into()),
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
    let loaded = Store::new(dir.clone()).load_receipts();
    assert_eq!(loaded.len(), 1, "receipt loads: {loaded:?}");
    assert_eq!(loaded[0].turns, Some(96), "turns survive the round-trip");
    assert_eq!(
        loaded[0].prompt_tokens,
        Some(900),
        "prompt split survives the round-trip"
    );
    assert_eq!(
        loaded[0].completion_tokens,
        Some(100),
        "completion split survives the round-trip"
    );

    // Legacy shape: no `turns` key at all.
    std::fs::write(
        dir.join("receipts").join("B-1-0.json"),
        r#"{"task":"B","attempt":1,"worker":"w1","model":"m","wall_clock_s":1.0,"tokens":null,"ts":0,"outcome":"merged","error":null}"#,
    )
    .unwrap();
    let loaded = Store::new(dir.clone()).load_receipts();
    assert_eq!(loaded.len(), 2);
    let legacy = loaded.iter().find(|r| r.task == "B").unwrap();
    assert_eq!(legacy.turns, None, "legacy receipts load with turns None");
    assert_eq!(
        legacy.prompt_tokens, None,
        "legacy receipts load with prompt_tokens None"
    );
    assert_eq!(
        legacy.completion_tokens, None,
        "legacy receipts load with completion_tokens None"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
