//! B.3 (dg-improve-perf) regression pin: the two dispatch-loop hot spots the
//! dogfood-r1 audit measured (`docs/audit/dogfood-r1-loop-findings.md`) must
//! STAY off the O(#tasks)-per-tick / O(all receipts)-per-poll curve.
//!
//! At synthetic scale (1,000-task run-state map, 1,000 receipts on disk) the
//! test does one tick-equivalent of each hot spot and asserts a GENEROUS
//! wall-clock ceiling:
//!
//! * (a) a quiet poll tick — a debounced whole-map `save_if_changed` of an
//!   UNCHANGED map plus a batched same-second heartbeat restamp, repeated
//!   2,000×. Pre-fix (an unconditional whole-map serialize+fsync+rename per
//!   tick) measured ≈20 ms per save on the gate host, so 2,000 ticks would
//!   take ≈40 s — over the 30 s ceiling this test FAILS on; post-fix a
//!   quiet tick is an in-memory comparison and the whole run finishes in
//!   well under a second (≥30× margin, and the ceiling never flakes on a
//!   loaded shared host).
//! * (b) 800 poll-equivalent incremental receipt refreshes over 1,000
//!   receipt files. Pre-fix (a full re-read + reparse per poll) measured
//!   ≈52 ms per reparse, so 800 polls would take ≈40 s — over the ceiling;
//!   post-fix only the FIRST refresh parses anything and the rest are
//!   directory scans (asserted directly: quiet refreshes report no growth).
//!
//! The on-disk contract is asserted alongside: the persisted map is intact
//! after quiet ticks, a CHANGED map still lands atomically, and the receipt
//! index sees exactly what `load_receipts` sees. Scratch state lives under
//! `std::env::temp_dir()`; the test is offline and single-thread-safe.

use agentflow::config::TaskState;
use agentflow::state::{now_ts, Receipt, ReceiptIndex, Store, TaskStatus};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Generous ceiling per half: ≥10× the measured post-fix cost, yet below
/// the pre-fix cost of the same workload (≈40 s each on the gate host), so
/// an O(n) whole-map rewrite or a full-reparse regression at this scale
/// fails the test instead of hiding inside the margin.
const CEILING: Duration = Duration::from_secs(30);
const TASKS: usize = 1_000;
const RECEIPTS: usize = 1_000;
const QUIET_TICKS: usize = 2_000;
const POLLS: usize = 800;
const IN_FLIGHT: usize = 100;

fn receipt_fixture(task: &str, attempt: u32, ts: u64) -> Receipt {
    Receipt {
        task: task.to_string(),
        attempt,
        worker: "w1".to_string(),
        model: "test-model".to_string(),
        wall_clock_s: 42.5,
        tokens: Some(12_345),
        turns: Some(7),
        prompt_tokens: Some(9_000),
        completion_tokens: Some(3_345),
        ts,
        outcome: "merged".to_string(),
        error: None,
        cost_micros: Some(1_500),
        contracts: None,
        failure_class: None,
        receipt_version: 1,
        af_version: Some("perf-pin".to_string()),
        base_commit: None,
        commit: None,
        gate: None,
    }
}

#[test]
fn synthetic_state_scale() {
    let base =
        std::env::temp_dir().join(format!("af-perf-scale-{}-{}", std::process::id(), now_ts()));
    let _ = std::fs::remove_dir_all(&base);
    let store = Store::new(base.clone());

    // --- fixture 1: a 1,000-task run-state map with realistic fields ---
    let mut status: HashMap<String, TaskStatus> = HashMap::new();
    for i in 0..TASKS {
        let mut s = TaskStatus {
            attempts: (i % 4) as u32,
            attempt_started_ts: Some(1_700_000_000 + i as u64),
            attempt_worker: Some(format!("w{}", i % 5)),
            base_branch: Some("main".to_string()),
            ..Default::default()
        };
        match i % 3 {
            0 => {
                s.state = TaskState::Running;
                s.dispatched_attempt = Some(s.attempts);
            }
            1 => s.state = TaskState::Done,
            _ => {
                s.state = TaskState::Ready;
                s.last_error =
                    Some("acceptance gate failed (exit 1): test output tail".to_string());
            }
        }
        status.insert(format!("T{i}"), s);
    }

    // The first tick persists the baseline — a REAL atomic write.
    let t0 = Instant::now();
    store.save(&status).expect("the first save writes");
    let first_save = t0.elapsed();
    assert!(
        first_save < CEILING,
        "one whole-map save took {first_save:?}"
    );

    // --- (a) quiet poll ticks: debounced save + batched heartbeat ---
    let in_flight: Vec<String> = (0..IN_FLIGHT).map(|i| format!("T{i}")).collect();
    let t1 = Instant::now();
    for _ in 0..QUIET_TICKS {
        // The heartbeat stamp is the main per-tick mutation: batched when
        // the stored stamp already equals the tick's (same wall-clock
        // second), so a busy tick never re-fsyncs the sidecar needlessly.
        store
            .stamp_heartbeats(&in_flight, now_ts() as i64)
            .expect("heartbeat stamp");
        // The tick-equivalent whole-map save of an UNCHANGED map: the
        // debounce must skip the serialize+fsync+rename entirely.
        store.save_if_changed(&status).expect("debounced tick save");
    }
    let quiet = t1.elapsed();
    eprintln!(
        "synthetic_state_scale: {QUIET_TICKS} quiet ticks in {quiet:.1?} \
         (first whole-map save {first_save:.1?}, {TASKS} tasks)"
    );
    assert!(
        quiet < CEILING,
        "{QUIET_TICKS} quiet ticks took {quiet:.1?} (ceiling {CEILING:?}) — \
         the whole-map save looks like it regressed to an O(#tasks) rewrite \
         per tick (pre-fix cost was ≈20 ms/save on the gate host)"
    );

    // The on-disk contract is unchanged: quiet ticks never lost the
    // persisted map, and a CHANGED map still lands atomically.
    let back = store.load_checked().expect("state file intact");
    assert_eq!(back.len(), TASKS, "every task survived the quiet ticks");
    let mut changed = status.clone();
    changed.get_mut("T0").expect("fixture").state = TaskState::Done;
    store.save_if_changed(&changed).expect("changed map saves");
    assert_eq!(
        store.load_checked().unwrap()["T0"].state,
        TaskState::Done,
        "a changed map still lands on disk"
    );
    // The changed map became the new baseline: unchanged re-saves skip.
    let t2 = Instant::now();
    for _ in 0..200 {
        store.save_if_changed(&changed).expect("debounced re-save");
    }
    let resave = t2.elapsed();
    assert!(
        resave < Duration::from_secs(5),
        "200 no-op saves took {resave:?}"
    );

    // --- fixture 2: 1,000 receipt files (the same JSON the Store writes) ---
    std::fs::create_dir_all(store.receipt_dir()).unwrap();
    let now = now_ts();
    for i in 0..RECEIPTS {
        let r = receipt_fixture(
            &format!("T{}", i % TASKS),
            (i % 3 + 1) as u32,
            now + i as u64,
        );
        // Names carry the nanos segment zero-padded, exactly like
        // `Store::append_receipt`; written directly (like the A.4
        // measurement fixture) so fixture setup is not itself fsync-bound.
        let name = format!("{}-{}-{}-{:09}x.json", r.task, r.attempt, r.ts, i);
        std::fs::write(
            store.receipt_dir().join(name),
            serde_json::to_vec_pretty(&r).unwrap(),
        )
        .unwrap();
    }

    // --- (b) poll-equivalent incremental receipt refreshes ---
    let mut idx = ReceiptIndex::new();
    let t3 = Instant::now();
    for p in 0..POLLS {
        let grew = store.refresh_receipts(&mut idx);
        // Only the FIRST refresh parses: receipts are append-only, so a
        // quiet poll must see no growth and parse nothing. This is the
        // deterministic half of the pin — a full-reparse regression would
        // still pass the timing alone at small scale, but it would re-parse
        // every file per poll (≈52 ms × 800 ≈ 40 s, over the ceiling).
        assert_eq!(grew, p == 0, "poll {p}: quiet polls must not re-parse");
    }
    let polls = t3.elapsed();
    eprintln!(
        "synthetic_state_scale: {POLLS} receipt polls in {polls:.1?} \
         ({RECEIPTS} receipts)"
    );
    assert!(
        polls < CEILING,
        "{POLLS} receipt polls took {polls:.1?} (ceiling {CEILING:?}) — \
         the receipt read looks like it regressed to a full reparse per \
         poll (pre-fix cost was ≈52 ms/reparse on the gate host)"
    );

    // The index sees EXACTLY what the full loader sees (same set, same
    // order): the operator-visible contract is unchanged.
    assert_eq!(idx.len(), RECEIPTS);
    assert!(idx.problems().is_empty(), "no receipt was unreadable");
    let indexed: Vec<String> = idx.receipts().iter().map(|r| r.task.clone()).collect();
    let full = store.load_receipts();
    let direct: Vec<String> = full.iter().map(|r| r.task.clone()).collect();
    assert_eq!(indexed, direct, "index order == load_receipts order");

    let _ = std::fs::remove_dir_all(&base);
}
