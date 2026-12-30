//! Contract tests for `agentflow::config` — what a campaign config MEANS.
//!
//! `src/config.rs` is where a campaign's meaning is decided: which fields
//! default, how precedence works, and which broken DAGs are rejected. Until
//! now its behavior was only covered by the module's own unit tests, which
//! live beside the implementation and can drift with it. This file pins the
//! PUBLIC contract from the outside — `load`, `detect_cycle`,
//! `parse_gate_env`, `load_repos`, and the public `Config` / `Settings` /
//! `Task` / `Worker` / `WorkerDefaults` / `TaskState` / `Priority` types —
//! so a refactor that changes what callers may rely on goes red.
//!
//! Everything asserted here was read from the implementation first. Where
//! the task brief and the shipped code disagree, the SHIPPED code wins and
//! the divergence is called out at the assertion:
//!
//! * a `Task` has NO worker field (`src/config.rs`), so a task can never
//!   reference an unknown worker at load time; unknown-worker rejection is a
//!   dispatch-time concern (`--worker`, src/run.rs) pinned by
//!   tests/cli.rs::validate_rejects_unknown_worker_filter;
//! * a dangling `dep` is a WARNING, not a load error
//!   (spec: config/task-schema-loading#dangling-dependency-warns); the hard
//!   rejection of an unresolvable id happens when the DAG is resolved for
//!   dispatch (`scheduler::compute_depths` → "unknown task");
//! * a MISSING `repos.json` is `Ok(empty)` — single-repo mode — not an
//!   error (spec: config/optional-repos-json-defines-named-repositories);
//!   only a malformed/unreadable one is `Err`.
//!
//! Uses only std + the crate. Every test gets its own uniquely-named temp
//! directory so the file stays independent under cargo's parallel runner.
//! The env-reading tests (`Settings::from_env`, `env_lookup_pairs`)
//! document their own race avoidance in place.

use agentflow::config;
use agentflow::config::{detect_cycle, load, load_repos, parse_gate_env, Priority};
use agentflow::cost::Basis;
use agentflow::router::Router;
use agentflow::run::pick_worker;
use agentflow::run::{run_loop, RunOptions};
use agentflow::state::Store;
use agentflow::{Config, Settings, Task, TaskState, Worker, WorkerDefaults};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A tasks.json with one dep-free, gate-bearing task — the minimum valid
/// task list, reused across fixtures.
const ONE_TASK: &str = r#"{ "tasks": [{"id":"A","title":"a","accept":"true"}] }"#;

/// A workers.json with exactly one enabled worker — the minimum valid file.
const ONE_WORKER: &str = r#"{ "workers": [{"name":"w1","provider":"p","model":"m"}] }"#;

/// Fresh, uniquely-named temp directory (one per call), emptied if a stale
/// one exists. Unique across tests via pid + an atomic counter.
fn fresh_dir(label: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!(
        "af-contract-config-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("create unique temp dir");
    d
}

/// Write `content` to `path` (creating parents) and return the path.
fn write_file(path: &Path, content: &str) -> PathBuf {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, content).expect("write fixture");
    path.to_path_buf()
}

/// Write `tasks.json` + `workers.json` under `dir` and return their paths.
fn write_config(dir: &Path, tasks_body: &str, workers_body: &str) -> (PathBuf, PathBuf) {
    let tasks = write_file(&dir.join("tasks.json"), tasks_body);
    let workers = write_file(&dir.join("workers.json"), workers_body);
    (tasks, workers)
}

/// Build a `Task` directly (for the pure `detect_cycle` contract).
fn task(id: &str, deps: &[&str]) -> Task {
    Task {
        id: id.to_string(),
        deps: deps.iter().map(|d| d.to_string()).collect(),
        ..Default::default()
    }
}

/// The headline contract: `load` parses a well-formed campaign, applies the
/// documented defaults for absent fields, and rejects — with `Err`, never a
/// panic — the broken shapes callers must survive. The focused tests below
/// expand each area.
// spec: config/task-schema-loading
// spec: config/worker-schema-loading
#[test]
fn config_loading_and_validation_contract() {
    let d = fresh_dir("umbrella");

    // A healthy config loads, and absent fields take their defaults.
    let (tasks, workers) = write_config(&d.join("valid"), ONE_TASK, ONE_WORKER);
    let cfg: Config = load(&tasks, &workers).expect("valid config loads");
    assert_eq!(cfg.tasks.len(), 1);
    assert_eq!(cfg.workers.len(), 1);
    assert!(cfg.by_id.contains_key("A"));
    assert!(cfg.by_id["A"].gate_replay, "gate_replay defaults to true");
    assert_eq!(cfg.by_id["A"].priority.rank(), 0, "priority defaults to 0");
    assert_eq!(cfg.defaults.max_attempts, 3);
    // 0 = opt-in pacing (r9-retry-pacing): an omitted retry_delay_s means
    // no delay between attempts — the legacy behaviour.
    assert_eq!(cfg.defaults.retry_delay_s, 0);

    // An explicit value WINS over the default: the two files differ only in
    // that one field (expanded in defaults_apply_and_explicit_values_win).
    let (tasks_false, workers_false) = write_config(
        &d.join("explicit"),
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","gate_replay":false}] }"#,
        ONE_WORKER,
    );
    let cfg_false = load(&tasks_false, &workers_false).expect("valid config loads");
    assert!(!cfg_false.by_id["A"].gate_replay, "explicit false wins");
    assert_ne!(cfg.by_id["A"].gate_replay, cfg_false.by_id["A"].gate_replay);

    // Broken inputs are returned as `Err`, never a panic.
    let err = load(&d.join("absent.json"), &workers).unwrap_err();
    assert!(err.contains("read"), "missing file: {err}");
    let bad = write_file(&d.join("bad.json"), "{ not json");
    let err = load(&bad, &workers).unwrap_err();
    assert!(err.contains("parse"), "malformed JSON: {err}");
    let (dup, dup_workers) = write_config(
        &d.join("dup"),
        r#"{ "tasks": [
            {"id":"A","title":"x","accept":"true"},
            {"id":"A","title":"y","accept":"true"}
        ] }"#,
        ONE_WORKER,
    );
    let err = load(&dup, &dup_workers).unwrap_err();
    assert!(err.contains("duplicate task id"), "{err}");

    // A disabled worker does not fail the load; only the enabled set is
    // dispatchable (pinned in disabled_worker_loads_but_is_not_selectable).
    let (t_off, w_off) = write_config(
        &d.join("disabled"),
        ONE_TASK,
        r#"{ "workers": [
            {"name":"on","provider":"p","model":"m","enabled":true},
            {"name":"off","provider":"p","model":"m","enabled":false}
        ] }"#,
    );
    let cfg_off = load(&t_off, &w_off).expect("a disabled worker is not fatal");
    assert_eq!(cfg_off.workers.iter().filter(|w| w.enabled).count(), 1);

    // A dependency cycle is rejected with a message naming a member.
    let (cyclic, cyclic_workers) = write_config(
        &d.join("cycle"),
        r#"{ "tasks": [
            {"id":"A","deps":["B"],"accept":"true"},
            {"id":"B","deps":["A"],"accept":"true"}
        ] }"#,
        ONE_WORKER,
    );
    let err = load(&cyclic, &cyclic_workers).unwrap_err();
    assert!(err.contains("dependency cycle"), "{err}");
}

/// Absent fields get their documented defaults; when the SAME field is
/// present, the explicit value wins. Each pair of fixtures differs only in
/// that one field, so the assertion isolates precedence.
// spec: config/task-schema-loading#string-priority-levels-accepted
#[test]
fn defaults_apply_and_explicit_values_win() {
    let d = fresh_dir("defaults");

    // --- Task::gate_replay: absent => true; explicit false wins.
    let (t_absent, w_absent) = write_config(
        &d.join("gate-absent"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true"}] }"#,
        ONE_WORKER,
    );
    let (t_present, w_present) = write_config(
        &d.join("gate-present"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true","gate_replay":false}] }"#,
        ONE_WORKER,
    );
    let absent = load(&t_absent, &w_absent).unwrap();
    let present = load(&t_present, &w_present).unwrap();
    assert!(absent.by_id["T"].gate_replay, "absent => true");
    assert!(!present.by_id["T"].gate_replay, "explicit false => false");
    assert_ne!(
        absent.by_id["T"].gate_replay,
        present.by_id["T"].gate_replay
    );

    // --- Task::priority: absent => rank 0; explicit number / string win.
    let (t_num, w_num) = write_config(
        &d.join("prio-num"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true","priority":7}] }"#,
        ONE_WORKER,
    );
    let (t_str, w_str) = write_config(
        &d.join("prio-str"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true","priority":"CRITICAL"}] }"#,
        ONE_WORKER,
    );
    assert_eq!(absent.by_id["T"].priority.rank(), 0, "absent => rank 0");
    assert_eq!(load(&t_num, &w_num).unwrap().by_id["T"].priority.rank(), 7);
    assert_eq!(load(&t_str, &w_str).unwrap().by_id["T"].priority.rank(), 20);

    // --- WorkerDefaults: absent => shipped defaults; explicit wins.
    let (t_wd_absent, w_wd_absent) = write_config(&d.join("wd-absent"), ONE_TASK, ONE_WORKER);
    let (t_wd_present, w_wd_present) = write_config(
        &d.join("wd-present"),
        ONE_TASK,
        r#"{ "defaults": {"max_attempts":7,"retry_delay_s":9,"accept_timeout_s":11,"agent_timeout_s":13},
             "workers": [{"name":"w1","provider":"p","model":"m"}] }"#,
    );
    let wd_absent = load(&t_wd_absent, &w_wd_absent).unwrap();
    let wd_present = load(&t_wd_present, &w_wd_present).unwrap();
    assert_eq!(wd_absent.defaults.max_attempts, 3);
    assert_eq!(wd_absent.defaults.retry_delay_s, 0);
    assert_eq!(wd_absent.defaults.accept_timeout_s, 600);
    assert_eq!(wd_absent.defaults.agent_timeout_s, 3600);
    assert_eq!(wd_present.defaults.max_attempts, 7);
    assert_eq!(wd_present.defaults.retry_delay_s, 9);
    assert_eq!(wd_present.defaults.accept_timeout_s, 11);
    assert_eq!(wd_present.defaults.agent_timeout_s, 13);
    assert_ne!(
        wd_absent.defaults.max_attempts,
        wd_present.defaults.max_attempts
    );

    // --- The struct Default impls agree with the shipped JSON defaults.
    let wd = WorkerDefaults::default();
    assert_eq!(
        (
            wd.accept_timeout_s,
            wd.max_attempts,
            wd.retry_delay_s,
            wd.agent_timeout_s
        ),
        (600, 3, 0, 3600)
    );
    let w = Worker::default();
    assert!(w.enabled, "a worker defaults to enabled");
    assert_eq!(w.cli, "pi", "the agent CLI defaults to pi");
}

/// `load` reports broken inputs as `Err(String)` — never a panic. Error text
/// is pinned by loose substring so it stays readable.
// spec: config/task-schema-loading#duplicate-id-rejected
// spec: config/worker-schema-loading#zero-enabled-workers-rejected
#[test]
fn load_returns_err_never_panics() {
    let d = fresh_dir("errors");
    let workers = write_file(&d.join("workers.json"), ONE_WORKER);
    let tasks = write_file(&d.join("tasks.json"), ONE_TASK);

    // Missing tasks file.
    let err = load(&d.join("does-not-exist.json"), &workers).unwrap_err();
    assert!(err.contains("read"), "missing file: {err}");
    assert!(err.contains("does-not-exist.json"), "names the file: {err}");

    // Missing workers file.
    let err = load(&tasks, &d.join("no-workers.json")).unwrap_err();
    assert!(err.contains("read"), "missing workers file: {err}");

    // Malformed JSON on either side.
    let bad = write_file(&d.join("bad.json"), "{ not json ]");
    let err = load(&bad, &workers).unwrap_err();
    assert!(err.contains("parse"), "malformed tasks: {err}");
    let err = load(&tasks, &bad).unwrap_err();
    assert!(err.contains("parse"), "malformed workers: {err}");

    // Duplicate task id.
    let (dup, dup_w) = write_config(
        &d.join("dup"),
        r#"{ "tasks": [
            {"id":"A","title":"x","accept":"true"},
            {"id":"A","title":"y","accept":"true"}
        ] }"#,
        ONE_WORKER,
    );
    let err = load(&dup, &dup_w).unwrap_err();
    assert!(err.contains("duplicate task id"), "{err}");
    assert!(err.contains('A'), "names the duplicate: {err}");

    // Empty task id.
    let (empty_id, empty_id_w) = write_config(
        &d.join("empty-id"),
        r#"{ "tasks": [{"id":"","title":"x","accept":"true"}] }"#,
        ONE_WORKER,
    );
    let err = load(&empty_id, &empty_id_w).unwrap_err();
    assert!(err.contains("empty id"), "{err}");

    // Worker-level validation: provider/model required, at least one enabled.
    let (ok_t, bad_w) = write_config(
        &d.join("bad-provider"),
        ONE_TASK,
        r#"{ "workers": [{"name":"w1","provider":"","model":"m"}] }"#,
    );
    let err = load(&ok_t, &bad_w).unwrap_err();
    assert!(err.contains("provider and model are required"), "{err}");

    let (ok_t2, none_on) = write_config(
        &d.join("no-enabled"),
        ONE_TASK,
        r#"{ "workers": [{"name":"w1","provider":"p","model":"m","enabled":false}] }"#,
    );
    let err = load(&ok_t2, &none_on).unwrap_err();
    assert!(err.contains("no enabled workers"), "{err}");

    // The `Task` schema has NO worker field (src/config.rs) and rejects
    // unknown keys: a per-task "worker" assignment af would silently ignore
    // is a load error naming the key (until 2026-12-02 it vanished — the same
    // silence that let a task-level `max_attempts` pass for the retry budget).
    // The `--worker` run filter is still checked at dispatch (tests/cli.rs
    // ::validate_rejects_unknown_worker_filter). Pin the boundary explicitly.
    let (ghost_t, ghost_w) = write_config(
        &d.join("ghost-worker"),
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","worker":"ghost"}] }"#,
        ONE_WORKER,
    );
    let err = load(&ghost_t, &ghost_w).unwrap_err();
    assert!(
        err.contains("unknown field `worker`"),
        "Task carries no worker field; the stray key must be named, not dropped: {err}"
    );
}

/// A disabled worker is retained in `Config.workers` (so callers can still
/// report it) but is NEVER usable/selectable: load succeeds with at least
/// one enabled worker, and the dispatcher's pick skips disabled ones even
/// when named by a `--worker` filter.
// spec: config/worker-schema-loading#valid-workers-load
#[test]
fn disabled_worker_loads_but_is_not_selectable() {
    let d = fresh_dir("disabled");
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "workers": [
            {"name":"on","provider":"p","model":"m","enabled":true},
            {"name":"off","provider":"p","model":"m","enabled":false}
        ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("a disabled worker must not fail load");

    // Both records survive loading...
    assert_eq!(cfg.workers.len(), 2);
    // ...but only the enabled set is what a caller may dispatch to.
    let enabled: Vec<&str> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled)
        .map(|w| w.name.as_str())
        .collect();
    assert_eq!(enabled, vec!["on"]);

    let busy = Mutex::new(HashMap::new());
    let backoff = Mutex::new(HashMap::new());
    let router = Router::default();
    // Unfiltered selection never returns the disabled worker.
    assert_eq!(
        pick_worker(&cfg, &busy, &backoff, &router, None)
            .unwrap()
            .name,
        "on"
    );
    // Naming it explicitly is still not enough.
    assert!(
        pick_worker(&cfg, &busy, &backoff, &router, Some("off")).is_none(),
        "a disabled worker must never be selected, even when named"
    );
    assert_eq!(
        pick_worker(&cfg, &busy, &backoff, &router, Some("on"))
            .unwrap()
            .name,
        "on"
    );
}

/// A worker's cost basis is DECLARED by the operator, never inferred:
/// `params_b` (billions of parameters — a proxy for expense) and
/// `price_per_mtok_usd` (real USD per million tokens; beats the proxy)
/// are optional, absent = neutral, and a workers.json that never
/// mentions them loads byte-for-byte unchanged.
// spec: config/worker-schema-loading#cost-basis-is-declared-and-optional
#[test]
fn worker_cost_basis_is_declared_and_defaults_to_neutral() {
    let d = fresh_dir("cost-basis");

    // One worker declares BOTH fields; the other declares NEITHER.
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "workers": [
            {"name":"big","provider":"p","model":"m","params_b":235,"price_per_mtok_usd":1.25},
            {"name":"plain","provider":"p","model":"m"}
        ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("declared cost basis loads");
    let big = cfg
        .workers
        .iter()
        .find(|w| w.name == "big")
        .expect("big worker present");
    assert_eq!(big.params_b, Some(235.0), "params_b survives loading");
    assert_eq!(
        big.price_per_mtok_usd,
        Some(1.25),
        "price_per_mtok_usd survives loading"
    );
    let plain = cfg
        .workers
        .iter()
        .find(|w| w.name == "plain")
        .expect("plain worker present");
    assert_eq!(plain.params_b, None, "absent params_b => neutral (None)");
    assert_eq!(
        plain.price_per_mtok_usd, None,
        "absent price_per_mtok_usd => neutral (None)"
    );

    // The struct Default agrees: a constructed worker starts neutral.
    let w = Worker::default();
    assert_eq!(w.params_b, None);
    assert_eq!(w.price_per_mtok_usd, None);

    // An OLD workers.json that never mentions the fields still loads
    // unchanged — and its worker is neutral, exactly as before.
    let (old_t, old_w) = write_config(&d.join("legacy"), ONE_TASK, ONE_WORKER);
    let old = load(&old_t, &old_w).expect("legacy workers.json keeps loading");
    assert_eq!(old.workers.len(), 1);
    assert_eq!(old.workers[0].params_b, None);
    assert_eq!(old.workers[0].price_per_mtok_usd, None);
}

/// The `mcp` worker field is a TRI-STATE switch: absent (`None`) keeps the
/// legacy behaviour byte-for-byte, `false` opts out explicitly, `true`
/// opts in to the memory/MCP capability surface. A workers.json that
/// never mentions it loads unchanged.
// spec: config/worker-schema-loading#mcp-absent-keeps-workers-json-unchanged
// spec: config/worker-schema-loading#mcp-true-parses
#[test]
fn worker_mcp_field_is_tri_state() {
    let d = fresh_dir("mcp-field");

    let (t_tf, w_tf) = write_config(
        &d,
        ONE_TASK,
        r#"{ "workers": [
            {"name":"on","provider":"p","model":"m","mcp":true},
            {"name":"off","provider":"p","model":"m","mcp":false}
        ] }"#,
    );
    let cfg = load(&t_tf, &w_tf).expect("mcp true/false parse");
    let on = cfg.workers.iter().find(|w| w.name == "on").unwrap();
    let off = cfg.workers.iter().find(|w| w.name == "off").unwrap();
    assert_eq!(on.mcp, Some(true), "mcp:true parses");
    assert_eq!(off.mcp, Some(false), "mcp:false parses");

    // Legacy file without the field: None everywhere.
    let (t_lg, w_lg) = write_config(&d.join("legacy"), ONE_TASK, ONE_WORKER);
    let old = load(&t_lg, &w_lg).expect("legacy loads");
    assert_eq!(old.workers[0].mcp, None, "absent mcp => None");

    // Struct Default agrees.
    assert_eq!(Worker::default().mcp, None);
}

/// `cost::basis_label` names the KIND of measurement a declared basis is —
/// `"priced"` for real USD/Mtok, `"sized"` for the `params_b` proxy — as a
/// stable, allocation-free (`&'static str`) identifier, so a machine
/// consumer (a probe, a report) can tell money from a ratio without
/// re-deriving the variant match. The label depends on the VARIANT alone,
/// never the magnitude, and it inherits `basis`'s precedence: a worker
/// declaring BOTH fields is `priced`, because a declared price beats the
/// size proxy.
// spec: config/worker-schema-loading#cost-basis-is-declared-and-optional
#[test]
fn basis_label_names_the_measurement_kind() {
    use agentflow::cost::{self, Basis};

    // The two spellings, pinned exactly — lowercase, no units, no prose.
    assert_eq!(cost::basis_label(&Basis::Priced(2.5)), "priced");
    assert_eq!(cost::basis_label(&Basis::Sized(235.0)), "sized");
    // The label names the VARIANT alone: the magnitude never leaks in.
    assert_eq!(cost::basis_label(&Basis::Priced(0.001)), "priced");
    assert_eq!(cost::basis_label(&Basis::Sized(0.5)), "sized");

    // It pairs with the declaration helper: whatever `basis` derives from a
    // worker's two optional fields, the label is one of exactly two
    // spellings — and a worker declaring BOTH is `priced` (a price beats
    // the proxy), exactly the precedence `basis` applies.
    for (params, price, label) in [
        (Some(8.0), None, "sized"),
        (None, Some(0.25), "priced"),
        (Some(235.0), Some(1.25), "priced"),
    ] {
        let b = cost::basis(params, price).expect("a declared pair has a basis");
        assert_eq!(cost::basis_label(&b), label);
    }
    // Nothing declared means no basis at all — there is no label to ask for,
    // which is `basis`'s `None`, not a third spelling.
    assert!(cost::basis(None, None).is_none());
}

/// A declared value that is not usable (not finite, or <= 0) is a CONFIG
/// ERROR naming the worker and the field — a NaN or non-positive weight
/// would silently defeat cost comparison. (JSON cannot spell NaN, so the
/// file-reachable shapes are 0 and negatives; the finite guard also
/// covers programmatic NaN/infinity.)
// spec: config/worker-schema-loading#unusable-cost-basis-values-are-rejected
#[test]
fn unusable_cost_basis_is_rejected_naming_worker_and_field() {
    let d = fresh_dir("cost-basis-bad");
    for (label, workers_body) in [
        (
            "params_b zero",
            r#"{ "workers": [{"name":"zai","provider":"p","model":"m","params_b":0}] }"#,
        ),
        (
            "params_b negative",
            r#"{ "workers": [{"name":"zai","provider":"p","model":"m","params_b":-3}] }"#,
        ),
        (
            "price zero",
            r#"{ "workers": [{"name":"zai","provider":"p","model":"m","price_per_mtok_usd":0}] }"#,
        ),
        (
            "price negative",
            r#"{ "workers": [{"name":"zai","provider":"p","model":"m","price_per_mtok_usd":-0.5}] }"#,
        ),
    ] {
        let (tasks, workers) =
            write_config(&d.join(label.replace(' ', "-")), ONE_TASK, workers_body);
        let err = load(&tasks, &workers).unwrap_err();
        assert!(err.contains("zai"), "{label}: names the worker: {err}");
        assert!(
            err.contains("params_b") || err.contains("price_per_mtok_usd"),
            "{label}: names the field: {err}"
        );
        assert!(
            err.contains("finite positive"),
            "{label}: states the rule: {err}"
        );
    }

    // Control: usable declarations (a declared price, a declared size)
    // load cleanly — only UNUSABLE values are rejected.
    let (tasks, workers) = write_config(
        &d.join("good"),
        ONE_TASK,
        r#"{ "workers": [{"name":"zai","provider":"p","model":"m","params_b":8,"price_per_mtok_usd":0.25}] }"#,
    );
    assert!(load(&tasks, &workers).is_ok(), "usable declarations load");
}

/// The campaign-wide ASSUMED price: `defaults.assume_price_per_mtok_usd`
/// is the LAST rung of the basis ladder, so it fills a worker that declares
/// nothing without ever outranking a declaration of its own.
// spec: config/campaign-cost-basis-defaults
// spec: config/campaign-cost-basis-defaults#assumed-price-fills-undeclared-workers
// spec: config/campaign-cost-basis-defaults#own-declaration-always-outranks-the-assumption
#[test]
fn assumed_price_fills_undeclared_workers_only() {
    let d = fresh_dir("assume-price");
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "defaults": {"assume_price_per_mtok_usd": 0.10},
             "workers": [
            {"name":"priced","provider":"p","model":"m","price_per_mtok_usd":0.4},
            {"name":"sized","provider":"p","model":"m","params_b":8},
            {"name":"bare","provider":"p","model":"m"}
        ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("assumed price loads");
    assert_eq!(cfg.defaults.assume_price_per_mtok_usd, Some(0.10));

    let priced = cfg.workers.iter().find(|w| w.name == "priced").unwrap();
    let sized = cfg.workers.iter().find(|w| w.name == "sized").unwrap();
    let bare = cfg.workers.iter().find(|w| w.name == "bare").unwrap();

    // Own declaration always outranks the assumption.
    assert_eq!(
        cfg.resolve_effective_basis(priced),
        Some(Basis::Priced(0.4)),
        "own price wins over the assumed one"
    );
    assert_eq!(
        cfg.resolve_effective_basis(sized),
        Some(Basis::Sized(8.0)),
        "own params_b wins over the assumed price"
    );
    // The assumption is what the bare worker gets.
    assert_eq!(
        cfg.resolve_effective_basis(bare),
        Some(Basis::Priced(0.10)),
        "assumed price fills the undeclared worker"
    );
    // And it is marked as an assumption, not presented as a declaration.
    assert!(!cfg.basis_is_assumed(priced));
    assert!(!cfg.basis_is_assumed(sized));
    assert!(cfg.basis_is_assumed(bare));
}

// spec: config/campaign-cost-basis-defaults#unusable-assumed-price-is-rejected
#[test]
fn unusable_assumed_price_is_rejected() {
    let d = fresh_dir("assume-price-bad");
    for (label, json) in [
        (
            "zero",
            r#"{"defaults":{"assume_price_per_mtok_usd":0},"workers":[{"name":"w","provider":"p","model":"m"}]}"#,
        ),
        (
            "negative",
            r#"{"defaults":{"assume_price_per_mtok_usd":-1},"workers":[{"name":"w","provider":"p","model":"m"}]}"#,
        ),
    ] {
        let (tasks, workers) = write_config(&d.join(label), ONE_TASK, json);
        let err = load(&tasks, &workers).unwrap_err();
        assert!(
            err.contains("assume_price_per_mtok_usd"),
            "{label}: names the field: {err}"
        );
        assert!(
            err.contains("finite positive"),
            "{label}: states the rule: {err}"
        );
    }
    // A usable assumed price loads.
    let (tasks, workers) = write_config(
        &d.join("good"),
        ONE_TASK,
        r#"{"defaults":{"assume_price_per_mtok_usd":0.25},"workers":[{"name":"w","provider":"p","model":"m"}]}"#,
    );
    assert!(load(&tasks, &workers).is_ok());
}

// spec: config/campaign-cost-basis-defaults#require-cost-basis-absent-keeps-the-warning
// spec: config/campaign-cost-basis-defaults#require-cost-basis-rejects-bare-enabled-workers
#[test]
fn require_cost_basis_rejects_a_worker_the_assumption_cannot_cover() {
    let d = fresh_dir("require-cost-basis");

    // require_cost_basis + an assumed price: the assumption covers the bare
    // worker, so everything loads.
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "defaults": {"require_cost_basis": true, "assume_price_per_mtok_usd": 0.10},
             "workers": [{"name":"bare","provider":"p","model":"m"}] }"#,
    );
    assert!(
        load(&tasks, &workers).is_ok(),
        "an assumed price satisfies require_cost_basis"
    );

    // require_cost_basis with NO assumption and a bare enabled worker: error
    // naming the worker.
    let (tasks2, workers2) = write_config(
        &d.join("no-assumption"),
        ONE_TASK,
        r#"{ "defaults": {"require_cost_basis": true},
             "workers": [
            {"name":"rich","provider":"p","model":"m","params_b":8},
            {"name":"naked","provider":"p","model":"m"}
        ] }"#,
    );
    let err = load(&tasks2, &workers2).unwrap_err();
    assert!(err.contains("naked"), "names the offending worker: {err}");
    assert!(err.contains("require_cost_basis"), "names the knob: {err}");

    // A DISABLED bare worker never trips it — it is never dispatched. (Paired
    // with an enabled declared worker: a config with no enabled worker at all
    // is rejected for that unrelated reason.)
    let (tasks3, workers3) = write_config(
        &d.join("disabled"),
        ONE_TASK,
        r#"{ "defaults": {"require_cost_basis": true},
             "workers": [
            {"name":"rich","provider":"p","model":"m","price_per_mtok_usd":0.4},
            {"name":"naked","provider":"p","model":"m","enabled":false}
        ] }"#,
    );
    assert!(
        load(&tasks3, &workers3).is_ok(),
        "a disabled worker is exempt"
    );

    // Absent (the default) keeps the historical warning-only behaviour.
    let (tasks4, workers4) = write_config(&d.join("legacy"), ONE_TASK, ONE_WORKER);
    let cfg = load(&tasks4, &workers4).expect("legacy loads");
    assert!(!cfg.defaults.require_cost_basis);
    assert_eq!(cfg.defaults.assume_price_per_mtok_usd, None);
}

/// An ENABLED worker declaring neither basis warns exactly once (cost
/// estimates will be neutral for it); a fully-declared worker does not,
/// and neither does a DISABLED bare worker — it is never dispatched.
// spec: config/worker-schema-loading#missing-cost-basis-warns
#[test]
fn missing_cost_basis_warns_once_for_enabled_workers_only() {
    let d = fresh_dir("cost-basis-warn");
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "workers": [
            {"name":"bare","provider":"p","model":"m"},
            {"name":"rich","provider":"p","model":"m","params_b":8},
            {"name":"priced","provider":"p","model":"m","price_per_mtok_usd":0.25},
            {"name":"off","provider":"p","model":"m","enabled":false}
        ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("a missing basis warns, never fails");
    let basis_warnings: Vec<&String> = cfg
        .warnings
        .iter()
        .filter(|w| w.contains("no cost basis"))
        .collect();
    assert_eq!(
        basis_warnings.len(),
        1,
        "exactly one warning: {:?}",
        cfg.warnings
    );
    assert!(
        basis_warnings[0].contains("\"bare\"") && basis_warnings[0].contains("neutral"),
        "warning names the bare worker: {}",
        basis_warnings[0]
    );
    assert!(
        !cfg.warnings.iter().any(|w| w.contains("\"rich\"")),
        "a declared params_b silences the warning"
    );
    assert!(
        !cfg.warnings.iter().any(|w| w.contains("\"priced\"")),
        "a declared price silences the warning"
    );
    assert!(
        !cfg.warnings.iter().any(|w| w.contains("\"off\"")),
        "a disabled worker never warns"
    );
}

/// `detect_cycle` accepts every acyclic DAG shape the scheduler relies on
/// (chain, diamond) and rejects a cycle with a message naming a member. A
/// dep naming a NON-EXISTENT id is not a cycle here; it is rejected when the
/// DAG is actually resolved for dispatch (`scheduler::compute_depths` →
/// "unknown task"), while `load` merely warns — compat with configs
/// composed across sibling files.
// spec: config/task-schema-loading#dependency-cycle-rejected
// spec: config/task-schema-loading#dangling-dependency-warns
#[test]
fn detect_cycle_accepts_dags_and_rejects_cycles_and_bad_deps() {
    // Chain A <- B <- C.
    let chain = vec![task("A", &[]), task("B", &["A"]), task("C", &["B"])];
    detect_cycle(&chain).expect("a chain is a valid DAG");

    // Diamond: D depends on B and C, both depend on A.
    let diamond = vec![
        task("A", &[]),
        task("B", &["A"]),
        task("C", &["A"]),
        task("D", &["B", "C"]),
    ];
    detect_cycle(&diamond).expect("a diamond is a valid DAG");

    // A two-node cycle names its members.
    let cycle = vec![task("A", &["B"]), task("B", &["A"])];
    let err = detect_cycle(&cycle).unwrap_err();
    assert!(err.contains("dependency cycle"), "cycle error: {err}");
    assert!(
        err.contains('A') && err.contains('B'),
        "names a member: {err}"
    );

    // Self-dependency is a cycle too.
    let self_cycle = vec![task("S", &["S"])];
    let err = detect_cycle(&self_cycle).unwrap_err();
    assert!(
        err.contains("dependency cycle") && err.contains('S'),
        "{err}"
    );

    // A dep on a non-existent id is NOT a cycle, but it is a hard error
    // once the DAG is resolved: `load` warns, then `compute_depths` refuses
    // with "unknown task". Pin both halves of that contract.
    let d = fresh_dir("dangling");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","deps":["NOPE"],"accept":"true"}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("a dangling dep warns, it does not fail load");
    assert!(
        cfg.warnings.iter().any(|w| w.contains("NOPE")),
        "load warns about the missing dep: {:?}",
        cfg.warnings
    );
    detect_cycle(&cfg.tasks).expect("a dangling dep is not a cycle");
    let err = agentflow::scheduler::compute_depths(&cfg).unwrap_err();
    assert!(
        err.contains("unknown task") && err.contains("NOPE"),
        "the unresolvable dep is rejected when the DAG is resolved: {err}"
    );
}

/// `parse_gate_env` splits `AF_GATE_ENV` on whitespace and then on the FIRST
/// `=` of each token; tokens without an `=` are dropped. An empty (or
/// whitespace-only) string yields an empty vec.
#[test]
fn parse_gate_env_contract() {
    // Empty / whitespace-only input => empty vec.
    assert!(parse_gate_env("").is_empty());
    assert!(parse_gate_env("   \t\n").is_empty());

    // Space-separated KEY=VALUE pairs.
    assert_eq!(
        parse_gate_env("A=1 FOO=bar baz=hello world"),
        vec![
            ("A".to_string(), "1".to_string()),
            ("FOO".to_string(), "bar".to_string()),
            ("baz".to_string(), "hello".to_string()),
        ],
        "tokens without '=' (world) are dropped"
    );

    // Only the FIRST '=' separates; later '=' characters stay in the value.
    assert_eq!(
        parse_gate_env("URL=https://x/y?a=b"),
        vec![("URL".to_string(), "https://x/y?a=b".to_string())]
    );

    // Empty key and empty value are still emitted as pairs.
    assert_eq!(
        parse_gate_env("=v EMPTY="),
        vec![
            (String::new(), "v".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]
    );

    // Any whitespace separates, not just spaces.
    assert_eq!(
        parse_gate_env("A=1\tB=2\nC=3"),
        vec![
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "2".to_string()),
            ("C".to_string(), "3".to_string()),
        ]
    );
}

/// `env_lookup_pairs` turns a list of env NAMES into the `(String, String)`
/// pair vec the config module already speaks (`Settings::gate_env`): names
/// that are set come back in the order they were asked for, names that are
/// unset are simply ABSENT — absence is information for the caller, not an
/// error and not a silently injected default (contrast `env_or`, which can
/// only answer one name and always answers it).
///
/// Race avoidance: every mutated name is unique to this test
/// (`AF_CONTRACT_LOOKUP_*`, saved/restored by `EnvVar` so the ambient
/// environment survives byte-identical), cargo runs each integration-test
/// FILE as its own process, and the sibling `Settings::from_env` test below
/// touches only `AF_*`/`TF_*` names — so the two can never overlap on a key.
#[test]
fn env_lookup_pairs_contract() {
    let _restore = [
        EnvVar::set("AF_CONTRACT_LOOKUP_A", "1"),
        EnvVar::set("AF_CONTRACT_LOOKUP_B", "hello world"),
        // Belt-and-braces: a name the host may have exported anyway.
        EnvVar::remove("AF_CONTRACT_LOOKUP_ABSENT"),
    ];

    // Present names come back in INPUT order; the unset one is skipped
    // (not defaulted, not an error). Values pass through verbatim, spaces
    // and all — no parsing happens here.
    let pairs = config::env_lookup_pairs(&[
        "AF_CONTRACT_LOOKUP_A",
        "AF_CONTRACT_LOOKUP_ABSENT",
        "AF_CONTRACT_LOOKUP_B",
    ]);
    assert_eq!(
        pairs,
        vec![
            ("AF_CONTRACT_LOOKUP_A".to_string(), "1".to_string()),
            (
                "AF_CONTRACT_LOOKUP_B".to_string(),
                "hello world".to_string()
            ),
        ],
        "present names in input order; the unset one is skipped, not defaulted"
    );

    // Nothing asked, nothing answered — the fn reads only what it is given.
    assert!(config::env_lookup_pairs(&[]).is_empty());

    // All-unset is fine too: the vec is empty, NOT a vec of defaults.
    assert!(config::env_lookup_pairs(&["AF_CONTRACT_LOOKUP_ABSENT"]).is_empty());
}

/// `load_repos` maps names to paths (relative paths resolve against the
/// repos.json directory) and returns `Err` for a malformed/unreadable file.
/// A MISSING file is single-repo mode — `Ok(empty)`, not an error.
// spec: config/optional-repos-json-defines-named-repositories#missing-repos-json-is-single-repo-mode
// spec: config/optional-repos-json-defines-named-repositories#relative-repo-paths-resolve-against-the-file
#[test]
fn load_repos_maps_names_to_paths_and_rejects_malformed() {
    let d = fresh_dir("repos");

    // Missing file => Ok(empty) = single-repo mode.
    let missing = load_repos(&d.join("config").join("repos.json")).unwrap();
    assert!(missing.is_empty());

    // Names map to paths; relative paths resolve against the file's dir.
    let abs = if cfg!(windows) {
        "C:/abs/docs"
    } else {
        "/abs/docs"
    };
    let body = format!(r#"{{"repos": {{"main": "../main-repo", "docs": "{abs}"}}}}"#);
    let repos_file = write_file(&d.join("cfg").join("repos.json"), &body);
    let map = load_repos(&repos_file).unwrap();
    assert_eq!(map.len(), 2);
    assert!(map.contains_key("main") && map.contains_key("docs"));
    // cfg/../main-repo normalizes (lexically) to <d>/main-repo.
    assert_eq!(map["main"], d.join("main-repo"));
    assert_eq!(map["docs"], PathBuf::from(abs));

    // Malformed JSON => Err.
    let bad = write_file(&d.join("bad-repos.json"), "{ not json");
    let err = load_repos(&bad).unwrap_err();
    assert!(err.contains("parse"), "{err}");

    // An existing-but-unreadable path (a directory) is a read error, not a
    // silently-empty map.
    let dir_as_file = d.join("a-directory");
    std::fs::create_dir_all(&dir_as_file).unwrap();
    let err = load_repos(&dir_as_file).unwrap_err();
    assert!(err.contains("read"), "{err}");
}

/// The object form `{"path": …, "branch": …}` registers the repository AND
/// pins the campaign's base branch for it: `parse_repos` returns the path in
/// `paths` and the branch in `branches`, while the string form still loads
/// unchanged and pins nothing. Relative paths resolve against the repos.json
/// directory in both forms, and the run path's per-repository lookup
/// (`Config::repo_branch`, answered off the map `load_full` populated)
/// resolves the pin.
// spec: config/optional-repos-json-defines-named-repositories#an-object-entry-pins-the-base-branch
// spec: config/optional-repos-json-defines-named-repositories#string-entries-are-unchanged
#[test]
fn an_object_entry_pins_the_base_branch_and_strings_pin_nothing() {
    let d = fresh_dir("repos-pin");
    let body =
        r#"{"repos": {"site": {"path": "../site", "branch": "main"}, "docs": "../docs-site"}}"#;
    let repos_file = write_file(&d.join("cfg").join("repos.json"), body);
    let repos = config::parse_repos(&repos_file).unwrap();
    // Both forms register the path; relative paths resolve against the file.
    assert_eq!(repos.paths["site"], d.join("site"));
    assert_eq!(repos.paths["docs"], d.join("docs-site"));
    // Only the object entry pins.
    assert_eq!(repos.branches.get("site").map(String::as_str), Some("main"));
    assert!(
        !repos.branches.contains_key("docs"),
        "string form pins nothing"
    );

    // The pin is answered per repository off the Config the campaign loads:
    // `load_full` populates `repo_branches` from the tasks file's sibling
    // repos.json (the same resolution the run loop's hot reload uses).
    let tasks = write_file(&d.join("cfg").join("tasks.json"), ONE_TASK);
    let workers = write_file(&d.join("cfg").join("workers.json"), ONE_WORKER);
    let cfg = config::load_full(&tasks, &workers, None).unwrap();
    assert_eq!(cfg.repo_branch("site").as_deref(), Some("main"));
    assert_eq!(cfg.repo_branch("docs"), None);
    assert_eq!(cfg.repo_branch(""), None, "default repo unpinned");
}

/// A malformed object entry is a CONFIG ERROR naming the repository AND the
/// offending key: an unknown key, a missing `path`, or a non-string value.
// spec: config/optional-repos-json-defines-named-repositories#a-malformed-object-entry-is-a-config-error
#[test]
fn a_malformed_object_entry_is_a_config_error() {
    let d = fresh_dir("repos-bad");
    let cases: [(&str, &str, &str); 4] = [
        (
            "unknown key",
            r#"{"repos": {"site": {"path": "../site", "branch": "main", "extra": 1}}}"#,
            "extra",
        ),
        (
            "missing path",
            r#"{"repos": {"site": {"branch": "main"}}}"#,
            "path",
        ),
        (
            "non-string branch",
            r#"{"repos": {"site": {"path": "../site", "branch": 3}}}"#,
            "branch",
        ),
        ("scalar entry", r#"{"repos": {"site": 3}}"#, "site"),
    ];
    for (what, body, key) in cases {
        let f = write_file(
            &d.join(format!("repos-{what}.json").replace(' ', "-")),
            body,
        );
        let err = config::parse_repos(&f).unwrap_err();
        assert!(
            err.contains("site") && err.contains(key),
            "{what}: error must name the repo and the offending key '{key}': {err}"
        );
    }
    // The run path's loader refuses the same file (a config error, not a
    // silent single-repo fallback).
    let tasks = write_file(&d.join("cfg").join("tasks.json"), ONE_TASK);
    let workers = write_file(&d.join("cfg").join("workers.json"), ONE_WORKER);
    let bad = write_file(
        &d.join("cfg").join("repos.json"),
        r#"{"repos": {"site": {"path": "../site", "branch": "main", "extra": 1}}}"#,
    );
    assert!(config::load_full(&tasks, &workers, Some(bad)).is_err());
}

/// A declared `touch` entry that no `scope` entry covers is UNPASSABLE BY
/// CONSTRUCTION — the task must edit a file its own scope forbids — so it
/// is a hard load error (exit 2 from `af validate`), never a warning. The
/// headline round-12 contract: fail fast, before any agent is paid.
// spec: config/task-schema-loading#touch-entry-not-covered-by-scope-is-rejected
#[test]
fn validate_rejects_a_touch_entry_the_scope_does_not_cover() {
    let d = fresh_dir("touch-reject");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{
            "id":"T","title":"t","accept":"true",
            "scope":["src/config.rs","tests/contract_config.rs"],
            "touch":["src/config.rs","src/router.rs"]
        }] }"#,
        ONE_WORKER,
    );
    let err = load(&tasks, &workers)
        .expect_err("an uncovered touch entry is a hard config error, not a warning");
    assert!(err.contains("task 'T'"), "names the task: {err}");
    assert!(err.contains("src/router.rs"), "names the path: {err}");
    assert!(
        err.contains("is covered by no scope entry"),
        "states the rule: {err}"
    );
    // Deterministic message: the scope entries are named, joined with ", ",
    // so the fix (widen scope or drop the entry) is obvious.
    assert!(
        err.contains("(src/config.rs, tests/contract_config.rs)"),
        "names the scope: {err}"
    );
    // The covered entry never appears as the offender — only the uncovered
    // one does (first uncovered entry in declaration order wins).
    let first = err
        .lines()
        .find(|l| l.contains("touch entry"))
        .expect("the error names a touch entry");
    assert!(
        first.contains("src/router.rs"),
        "first offender only: {first}"
    );
}

/// The covered arm: a `touch` entry the scope covers — by an EXACT path,
/// a DIRECTORY PREFIX, or a GLOB — loads cleanly (the declared entries
/// survive loading), because enforcement (`scope_violations`) would accept
/// an edit to each of those paths. Only the uncovered shape is an error.
// spec: config/task-schema-loading#touch-entry-not-covered-by-scope-is-rejected
#[test]
fn touch_entries_covered_by_scope_load() {
    let d = fresh_dir("touch-covered");
    // One scope entry per coverage kind: exact, directory prefix, glob.
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{
            "id":"T","title":"t","accept":"true",
            "scope":["src/config.rs","docs/","src/*.rs"],
            "touch":["src/config.rs","docs/deep/nested/guide.md","src/anything.rs"]
        }] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("fully covered touch entries load");
    // The declaration is data too: it survives loading verbatim.
    assert_eq!(
        cfg.by_id["T"].touch,
        vec![
            "src/config.rs".to_string(),
            "docs/deep/nested/guide.md".to_string(),
            "src/anything.rs".to_string(),
        ],
        "touch survives loading in declaration order"
    );
    // And it adds no warning of its own — the check is silent when happy.
    assert!(
        !cfg.warnings.iter().any(|w| w.contains("touch")),
        "a covered touch never warns: {:?}",
        cfg.warnings
    );
}

/// The inert arms: an absent/empty `touch` is the normal case (all 51
/// existing campaign tasks declare none) — no warning, no error, no output
/// change at all; and an EMPTY `scope` means "any file" (existing
/// semantics), so EVERY `touch` entry is covered and nothing is rejected.
// spec: config/task-schema-loading#touch-entry-not-covered-by-scope-is-rejected
#[test]
fn empty_touch_and_empty_scope_arms_are_inert() {
    let d = fresh_dir("touch-inert");

    // --- Absent touch: byte-for-byte the legacy behaviour.
    let (t_absent, w) = write_config(
        &d.join("absent"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true","scope":["src/"]}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&t_absent, &w).expect("absent touch is the normal case");
    assert!(cfg.by_id["T"].touch.is_empty(), "absent => empty vec");
    assert_eq!(
        cfg.warnings.len(),
        1,
        "only the pre-existing cost-basis warning: {:?}",
        cfg.warnings
    );
    assert!(
        !cfg.warnings.iter().any(|x| x.contains("touch")),
        "never warns about touch"
    );

    // --- Explicitly empty touch: identical.
    let (t_empty, w2) = write_config(
        &d.join("empty"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true","scope":["src/"],"touch":[]}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&t_empty, &w2).expect("empty touch is the normal case");
    assert!(cfg.by_id["T"].touch.is_empty());
    assert!(
        !cfg.warnings.iter().any(|x| x.contains("touch")),
        "never warns about touch"
    );

    // --- Empty scope = "any file": every touch entry is covered, even one
    // that no literal string could prefix-match. Never rejected.
    let (t_open, w3) = write_config(
        &d.join("open-scope"),
        r#"{ "tasks": [{"id":"T","title":"t","accept":"true","scope":[],"touch":["src/router.rs","anywhere/deep/file.rs"]}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&t_open, &w3).expect("empty scope covers every touch entry");
    assert_eq!(cfg.by_id["T"].touch.len(), 2, "the entries still parse");
    assert!(
        !cfg.warnings.iter().any(|x| x.contains("touch")),
        "never warns about touch"
    );
}

/// `TaskState::is_terminal` is the completion predicate the run loop uses.
#[test]
fn task_state_terminality_contract() {
    assert!(!TaskState::Ready.is_terminal());
    assert!(!TaskState::Running.is_terminal());
    assert!(TaskState::Done.is_terminal());
    assert!(TaskState::Failed.is_terminal());
}

/// `Priority` accepts numbers and the corpus' string levels and ranks them
/// deterministically (tie-break order documented in src/config.rs).
// spec: config/task-schema-loading#string-priority-levels-accepted
#[test]
fn priority_rank_contract() {
    assert_eq!(Priority::default().rank(), 0);
    assert_eq!(Priority::Num(7).rank(), 7);
    assert_eq!(Priority::Num(-3).rank(), -3);
    for (level, rank) in [
        ("LOW", -10),
        ("MINOR", -10),
        ("MEDIUM", 0),
        ("NORMAL", 0),
        ("MED", 0),
        ("HIGH", 10),
        ("CRITICAL", 20),
        ("URGENT", 20),
        ("unknown", 0),
    ] {
        assert_eq!(
            Priority::Str(level.to_string()).rank(),
            rank,
            "rank of {level}"
        );
    }
    // Matching is case-insensitive.
    assert_eq!(Priority::Str("high".to_string()).rank(), 10);
}

/// Saves one env var and restores it (present OR absent) on drop, so the
/// ambient environment survives the Settings test byte-identical even when
/// an assertion panics mid-test.
struct EnvVar {
    key: &'static str,
    prior: Option<String>,
}

/// The ONE serialization point for every env-mutating test in this binary.
/// Per-test local mutexes (the old shape) exclude nothing: `std::env` is
/// process-global, so the precedence test's AF_AGENT_TIMEOUT_S=42 raced the
/// with-config-defaults test's `EnvVar::remove` and the assertion saw the
/// leaked 42 instead of the file's 5400 (flaky failure, observed 2026-12-14).
/// Every test below that touches AF_*/TF_* keys takes this lock FIRST.
static ENV_LOCK: Mutex<()> = Mutex::new(());

impl EnvVar {
    fn set(key: &'static str, value: &str) -> Self {
        let prior = std::env::var(key).ok();
        std::env::set_var(key, value);
        EnvVar { key, prior }
    }

    fn remove(key: &'static str) -> Self {
        let prior = std::env::var(key).ok();
        std::env::remove_var(key);
        EnvVar { key, prior }
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        match self.prior.take() {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

/// `defaults.agent_timeout_s` is a documented file knob that was DEAD until
/// the ladder existed: `Settings` read the environment only, so a campaign
/// that sized the limit where it sizes `max_attempts` silently got 3600 (the
/// af-evidence campaign asked for 5400 and had five healthy attempts killed
/// at the hour). Precedence: env > file > 3600.
// spec: config/environment-overrides#campaign-defaults-size-the-agent-timeout
// spec: config/environment-overrides#af-agent-home-selects-the-agent-home-mode
#[test]
fn agent_timeout_precedence_is_env_then_file_then_default() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let d = fresh_dir("agent-timeout");
    let _env = EnvVar::remove("AF_AGENT_TIMEOUT_S");
    let _legacy = EnvVar::remove("TF_AGENT_TIMEOUT_S");

    // A campaign that declares 5400 in the file.
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "defaults": {"agent_timeout_s": 5400},
             "workers": [{"name":"w","provider":"p","model":"m","params_b":8}] }"#,
    );
    let cfg = load(&tasks, &workers).expect("the file loads");
    assert_eq!(cfg.defaults.agent_timeout_s, 5400);

    // No env: the FILE value applies.
    let st = Settings::from_env();
    assert_eq!(
        st.agent_timeout_s, 3600,
        "from_env alone is the env default"
    );
    assert_eq!(
        st.with_config_defaults(&cfg).agent_timeout_s,
        5400,
        "the campaign's file value applies when the env is unset"
    );

    // Env set: it WINS over the file.
    let _override = EnvVar::set("AF_AGENT_TIMEOUT_S", "600");
    assert_eq!(
        Settings::from_env()
            .with_config_defaults(&cfg)
            .agent_timeout_s,
        600,
        "an explicit AF_AGENT_TIMEOUT_S outranks the file"
    );

    // A campaign that declares NOTHING keeps the 3600 default.
    let (tasks2, workers2) = write_config(&d.join("plain"), ONE_TASK, ONE_WORKER);
    let plain = load(&tasks2, &workers2).expect("the legacy file loads");
    assert_eq!(plain.defaults.agent_timeout_s, 3600);
    std::env::remove_var("AF_AGENT_TIMEOUT_S");
    assert_eq!(
        Settings::from_env()
            .with_config_defaults(&plain)
            .agent_timeout_s,
        3600,
        "no file value and no env: the 3600 default"
    );
}

/// `Settings::with_config_defaults` is applied at the `run` entry ONLY: the
/// timeout bounds an ATTEMPT, and `af status`/`af cost` never run one.
#[test]
fn with_config_defaults_leaves_every_other_setting_untouched() {
    // Hermetic: a sibling test in this binary sets AF_AGENT_TIMEOUT_S, and
    // without clearing it here the precedence ladder reads the leaked value
    // instead of the file's (the test then asserts against the wrong number).
    // The removal itself races the sibling's re-set unless both hold the
    // shared ENV_LOCK — the leaked 42 made this assertion flaky (2026-12-14).
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _timeout = EnvVar::remove("AF_AGENT_TIMEOUT_S");
    let _legacy = EnvVar::remove("TF_AGENT_TIMEOUT_S");
    let d = fresh_dir("with-defaults");
    let (tasks, workers) = write_config(
        &d,
        ONE_TASK,
        r#"{ "defaults": {"agent_timeout_s": 5400, "max_attempts": 7},
             "workers": [{"name":"w","provider":"p","model":"m","params_b":8}] }"#,
    );
    let cfg = load(&tasks, &workers).unwrap();
    let before = Settings::from_env();
    let after = before.with_config_defaults(&cfg);
    assert_eq!(after.agent_timeout_s, cfg.defaults.agent_timeout_s);
    // Everything else is byte-identical — in particular max_parallel and the
    // state/repo dirs, which the timeout ladder must never disturb.
    assert_eq!(after.max_parallel, before.max_parallel);
    assert_eq!(after.state_dir, before.state_dir);
    assert_eq!(after.repo_dir, before.repo_dir);
    assert_eq!(after.poll_secs, before.poll_secs);
    assert_eq!(after.branch_prefix, before.branch_prefix);
}

/// `Settings::from_env` is the ONLY public constructor, and it reads PROCESS
/// env. cargo runs each integration-test FILE as its own process, and this is
/// the only test in this binary that touches the `AF_*`/`TF_*` names (or
/// constructs `Settings`), so the mutations cannot race a sibling here. Every
/// mutation goes through `EnvVar` (restored on drop) and all assertions for a
/// phase are ordered together inside this single test.
// spec: config/environment-overrides#defaults-when-unset
// spec: config/environment-overrides#overrides-applied
// spec: config/environment-overrides#legacy-tf-names-still-apply-with-a-warning
// spec: config/environment-overrides#af-wins-over-the-legacy-twin
#[test]
fn settings_env_defaults_and_overrides_contract() {
    // Belt-and-braces serialization within THIS binary: every env-touching
    // test takes the shared ENV_LOCK (see its docs for the race this kills).
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    const KEYS_AF: [&str; 12] = [
        "AF_REPO_DIR",
        "AF_STATE_DIR",
        "AF_WORKTREE_ROOT",
        "AF_MAX_PARALLEL",
        "AF_BRANCH_PREFIX",
        "AF_POLL",
        "AF_GATE_ENV",
        "AF_TASKS_JSON",
        "AF_WORKERS_JSON",
        "AF_AGENT_TIMEOUT_S",
        "AF_SANDBOX_CMD",
        "AF_PROMPT_FILE",
    ];
    const KEYS_TF: [&str; 12] = [
        "TF_REPO_DIR",
        "TF_STATE_DIR",
        "TF_WORKTREE_ROOT",
        "TF_MAX_PARALLEL",
        "TF_BRANCH_PREFIX",
        "TF_POLL",
        "TF_GATE_ENV",
        "TF_TASKS_JSON",
        "TF_WORKERS_JSON",
        "TF_AGENT_TIMEOUT_S",
        "TF_SANDBOX_CMD",
        "TF_PROMPT_FILE",
    ];
    // Unset BOTH prefixes so a phase is deterministic regardless of the host
    // environment (the legacy names would otherwise answer as fallbacks).
    fn clear_all() -> Vec<EnvVar> {
        KEYS_AF
            .into_iter()
            .map(EnvVar::remove)
            .chain(KEYS_TF.into_iter().map(EnvVar::remove))
            .collect()
    }

    // Phase 1: every AF_*/TF_* unset => documented defaults. The state dir
    // now follows the XDG campaign layout (spec state-layout-campaign-home):
    // $XDG_STATE_HOME/agentflow/<repo-basename>, keyed by the cwd's name when
    // AF_REPO_DIR is unset. Pin XDG/HOME so the phase is deterministic.
    {
        let _cleared = clear_all();
        let _xdg = EnvVar::set("XDG_STATE_HOME", "/tmp/af-xdg-state-probe");
        let _home = EnvVar::remove("HOME");
        let s = Settings::from_env();
        assert_eq!(s.repo_dir, PathBuf::from("."));
        let cwd_name = std::env::current_dir()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let want = PathBuf::from("/tmp/af-xdg-state-probe/agentflow").join(&cwd_name);
        assert_eq!(s.state_dir, want);
        assert_eq!(
            s.worktree_root,
            want.join("worktrees"),
            "worktrees follow the state dir"
        );
        assert_eq!(
            s.max_parallel, 0,
            "0 means 'one slot per enabled worker' downstream"
        );
        assert_eq!(s.branch_prefix, "tf");
        assert_eq!(s.poll_secs, 15);
        assert!(s.gate_env.is_empty());
        assert_eq!(s.tasks_file, PathBuf::from("config/tasks.json"));
        assert_eq!(s.workers_file, PathBuf::from("config/workers.json"));
        assert_eq!(s.prompt_file, PathBuf::from("prompts/worker.md"));
        assert_eq!(s.agent_timeout_s, 3600);
        assert!(s.sandbox_cmd.is_empty());
    } // Guards drop here: the ambient env is restored before phase 2.

    // Phase 2: explicit AF_* values win.
    // The prompt template path (AF_PROMPT_FILE vs TF_PROMPT_FILE) is part
    // of the same environment-overrides contract, asserted here with the
    // same clear/set/restore discipline.
    let prompt_tpl = fresh_dir("settings-prompt").join("wo.md");
    {
        let _set = clear_all();
        let s = Settings::from_env();
        assert_eq!(s.prompt_file, PathBuf::from("prompts/worker.md"));
        drop(_set);
    }
    {
        let mut set = clear_all();
        set.extend([EnvVar::set("AF_PROMPT_FILE", prompt_tpl.to_str().unwrap())]);
        let _set = set;
        let s = Settings::from_env();
        assert_eq!(
            s.prompt_file, prompt_tpl,
            "AF_PROMPT_FILE overrides the default"
        );
    }
    {
        let mut set = clear_all();
        set.extend([EnvVar::set("TF_PROMPT_FILE", prompt_tpl.to_str().unwrap())]);
        let _set = set;
        let s = Settings::from_env();
        assert_eq!(s.prompt_file, prompt_tpl, "legacy TF_PROMPT_FILE applies");
    }

    let repo = fresh_dir("settings-repo");
    let state = fresh_dir("settings-state");
    {
        let mut _set = clear_all();
        _set.extend([
            EnvVar::set("AF_REPO_DIR", repo.to_str().unwrap()),
            EnvVar::set("AF_STATE_DIR", state.to_str().unwrap()),
            EnvVar::set("AF_BRANCH_PREFIX", "contract"),
            EnvVar::set("AF_MAX_PARALLEL", "5"),
            EnvVar::set("AF_POLL", "3"),
            EnvVar::set("AF_AGENT_TIMEOUT_S", "42"),
            EnvVar::set("AF_GATE_ENV", "A=1 B=hello"),
        ]);
        let s = Settings::from_env();
        assert_eq!(s.repo_dir, repo);
        assert_eq!(s.state_dir, state);
        assert_eq!(s.worktree_root, state.join("worktrees"));
        assert_eq!(s.max_parallel, 5);
        assert_eq!(s.branch_prefix, "contract");
        assert_eq!(s.poll_secs, 3);
        assert_eq!(s.agent_timeout_s, 42);
        assert_eq!(
            s.gate_env,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "hello".to_string()),
            ]
        );
    }

    // Phase 3: the legacy TF_* names still drive every setting (fallback).
    let legacy_repo = fresh_dir("settings-repo-legacy");
    let legacy_state = fresh_dir("settings-state-legacy");
    {
        let mut _set = clear_all();
        _set.extend([
            EnvVar::set("TF_REPO_DIR", legacy_repo.to_str().unwrap()),
            EnvVar::set("TF_STATE_DIR", legacy_state.to_str().unwrap()),
            EnvVar::set("TF_BRANCH_PREFIX", "legacy"),
            EnvVar::set("TF_MAX_PARALLEL", "7"),
            EnvVar::set("TF_POLL", "9"),
            EnvVar::set("TF_AGENT_TIMEOUT_S", "41"),
            EnvVar::set("TF_GATE_ENV", "L=1"),
        ]);
        let s = Settings::from_env();
        assert_eq!(s.repo_dir, legacy_repo, "legacy TF_REPO_DIR applies");
        assert_eq!(s.state_dir, legacy_state, "legacy TF_STATE_DIR applies");
        assert_eq!(s.worktree_root, legacy_state.join("worktrees"));
        assert_eq!(s.branch_prefix, "legacy");
        assert_eq!(s.max_parallel, 7);
        assert_eq!(s.poll_secs, 9);
        assert_eq!(s.agent_timeout_s, 41);
        assert_eq!(s.gate_env, vec![("L".to_string(), "1".to_string())]);
    }

    // Phase 4: with BOTH set, AF_* wins and the legacy twin is ignored.
    {
        let mut _set = clear_all();
        _set.extend([
            EnvVar::set("AF_BRANCH_PREFIX", "af-wins"),
            EnvVar::set("TF_BRANCH_PREFIX", "tf-loses"),
            EnvVar::set("AF_POLL", "11"),
            EnvVar::set("TF_POLL", "12"),
        ]);
        let s = Settings::from_env();
        assert_eq!(s.branch_prefix, "af-wins", "AF_* takes precedence");
        assert_eq!(s.poll_secs, 11, "AF_* takes precedence");
    }
}

// spec: docs/superpowers/specs/2026-10-09-native-rust-harness-design.md
// `cli: "builtin"` selects the native harness. Config-time validation must
// catch unusable combos BEFORE any agent is paid.
#[test]
fn builtin_worker_requires_api_base() {
    let err = config::load_workers_str(
        r#"{ "workers": [ { "name": "nat", "provider": "p", "model": "m",
             "cli": "builtin", "api_base": "   ", "enabled": true } ] }"#,
    )
    .unwrap_err();
    assert!(err.contains("api_base"), "err: {err}");
}

#[test]
fn builtin_worker_rejects_command_template() {
    let err = config::load_workers_str(
        r#"{ "workers": [ { "name": "nat", "provider": "p", "model": "m",
             "api_base": "http://x/v1", "cli": "builtin", "command": "x {prompt}",
             "enabled": true } ] }"#,
    )
    .unwrap_err();
    assert!(err.contains("command"), "err: {err}");
}

#[test]
fn builtin_worker_rejects_zero_max_turns() {
    let err = config::load_workers_str(
        r#"{ "workers": [ { "name": "nat", "provider": "p", "model": "m",
             "api_base": "http://x/v1", "cli": "builtin", "max_turns": 0,
             "enabled": true } ] }"#,
    )
    .unwrap_err();
    assert!(err.contains("max_turns"), "err: {err}");
}

#[test]
fn builtin_worker_parses_with_defaults() {
    let cfg = config::load_workers_str(
        r#"{ "workers": [ { "name": "nat", "provider": "p", "model": "m",
             "api_base": "http://x/v1", "cli": "builtin", "enabled": true } ] }"#,
    )
    .unwrap();
    assert_eq!(cfg.workers[0].max_turns, None);
}

#[test]
fn builtin_worker_with_explicit_max_turns_parses_and_validates() {
    let cfg = config::load_workers_str(
        r#"{ "workers": [ { "name": "nat", "provider": "p", "model": "m",
             "api_base": "http://x/v1", "cli": "builtin", "max_turns": 5,
             "enabled": true } ] }"#,
    )
    .unwrap();
    assert_eq!(cfg.workers[0].max_turns, Some(5));
}

#[test]
fn cli_worker_max_turns_is_optional_and_parsed() {
    let cfg = config::load_workers_str(
        r#"{ "workers": [ { "name": "w", "provider": "p", "model": "m",
             "enabled": true, "cli": "pi", "max_turns": 7 } ] }"#,
    )
    .unwrap();
    assert_eq!(cfg.workers[0].max_turns, Some(7));
}

/// Per-task `max_turns` (spec: config/per-task-turn-cap-and-readonly-task-fields):
/// the field sits on the TASK, not the worker; `max_turns: 12` loads as
/// `Some(12)` and an invalid `max_turns: 0` is a hard load error naming the
/// task. Absent defaults to `None` (no per-task override).
// spec: config/per-task-turn-cap-and-readonly-task-fields#per-task-max-turns-parses-and-validates
#[test]
fn per_task_max_turns_parses_and_validates() {
    let d = fresh_dir("task-maxturns-ok");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"x","max_turns":12}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("task max_turns:12 loads");
    assert_eq!(cfg.by_id["A"].max_turns, Some(12));

    let d2 = fresh_dir("task-maxturns-zero");
    let (t2, w2) = write_config(
        &d2,
        r#"{ "tasks": [{"id":"A","title":"x","max_turns":0}] }"#,
        ONE_WORKER,
    );
    let err = load(&t2, &w2).unwrap_err();
    assert!(
        err.contains("A") && err.contains("max_turns"),
        "naming the task: {err}"
    );

    let d3 = fresh_dir("task-maxturns-absent");
    let (t3, w3) = write_config(&d3, ONE_TASK, ONE_WORKER);
    let cfg3 = load(&t3, &w3).expect("no per-task max_turns loads");
    assert_eq!(cfg3.by_id["A"].max_turns, None);
}

/// Per-task `readonly` (spec: config/per-task-turn-cap-and-readonly-task-fields):
/// `readonly: true` with no `accept` loads without the usual no-gate warning;
/// `readonly: true` combined with an `accept` gate is contradictory and is a
/// hard load error naming the task.
// spec: config/per-task-turn-cap-and-readonly-task-fields#readonly-parses-and-validates
#[test]
fn task_readonly_parses_and_validates() {
    let d = fresh_dir("task-readonly-ok");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"R","title":"investigate","readonly":true}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("readonly task loads");
    assert!(cfg.by_id["R"].readonly, "readonly flag parses to true");
    assert!(
        !cfg.warnings
            .iter()
            .any(|w| w.contains("no acceptance gate")),
        "a readonly task must not warn about a missing gate: {:?}",
        cfg.warnings
    );

    let d2 = fresh_dir("task-readonly-gate");
    let (t2, w2) = write_config(
        &d2,
        r#"{ "tasks": [{"id":"R","title":"investigate","readonly":true,"accept":"true"}] }"#,
        ONE_WORKER,
    );
    let err = load(&t2, &w2).unwrap_err();
    assert!(
        err.contains("R") && err.contains("readonly"),
        "readonly+accept is contradictory, naming the task: {err}"
    );
}

// ---------------------------------------------------------------------------
// spec: config/campaign-goal-block — `tasks.json`'s optional top-level
// `goal` block and the validation `af validate` performs on it.
// ---------------------------------------------------------------------------

/// A well-formed goal block: statement + done gate + director limits, all
/// visible on the loaded `Config`, with the documented defaults applied to
/// the limits the operator left out.
#[test]
fn goal_block_parses_with_director_defaults() {
    let d = fresh_dir("goal-ok");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "goal": {
              "statement": "Every module has a README",
              "done": "test -f DONE.txt",
              "done_prose": "- [ ] README exists",
              "director": { "worker": "w1", "max_rounds": 3, "max_cost_usd": 1.5 }
            },
            "tasks": [{"id":"A","title":"a","accept":"true"}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("goal campaign loads");
    let goal = cfg.goal.as_ref().expect("goal is exposed on the config");
    assert_eq!(goal.statement, "Every module has a README");
    assert_eq!(goal.done, "test -f DONE.txt");
    assert_eq!(goal.done_prose.as_deref(), Some("- [ ] README exists"));
    let dir = goal.director.as_ref().expect("director parsed");
    assert_eq!(dir.worker, "w1");
    assert_eq!(dir.max_rounds, Some(3));
    assert_eq!(dir.max_cost_usd, Some(1.5));
    // Documented defaults for the limits left out.
    assert_eq!(dir.rounds(), 3, "declared max_rounds wins");
    assert_eq!(dir.new_tasks(), 20, "default max_new_tasks is 20");
    assert_eq!(
        dir.check_every(),
        0,
        "default check_every_rounds is 0 (never)"
    );
    // A goal with no director is legal (done gate + exit-code contract only).
    let d2 = fresh_dir("goal-no-director");
    let (t2, w2) = write_config(
        &d2,
        r#"{ "goal": { "statement": "s", "done": "true" }, "tasks": [] }"#,
        ONE_WORKER,
    );
    let cfg2 = load(&t2, &w2).expect("goal without director loads");
    assert!(cfg2.goal.is_some() && cfg2.goal.as_ref().unwrap().director.is_none());
}

// spec: config/campaign-goal-block#absent-goal-is-a-no-op
#[test]
fn absent_goal_is_a_no_op() {
    let d = fresh_dir("goal-absent");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true"}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("legacy file loads exactly as before");
    assert!(
        cfg.goal.is_none(),
        "no goal key ⇒ no goal, nothing else changes"
    );
    assert_eq!(cfg.tasks.len(), 1);
    // The warnings are exactly the legacy ones (the cost-basis note is
    // pre-existing); nothing goal-related appears.
    assert!(
        !cfg.warnings.iter().any(|w| w.contains("goal")),
        "{:?}",
        cfg.warnings
    );
}

// spec: config/campaign-goal-block#goal-without-done-gate-is-rejected
#[test]
fn goal_without_done_gate_is_rejected() {
    let d = fresh_dir("goal-no-done");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "goal": { "statement": "s" }, "tasks": [] }"#,
        ONE_WORKER,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(
        err.contains("goal.done"),
        "the error names the missing field: {err}"
    );
    // The sibling case: a goal with a done gate but no statement.
    let d2 = fresh_dir("goal-no-statement");
    let (t2, w2) = write_config(
        &d2,
        r#"{ "goal": { "done": "true" }, "tasks": [] }"#,
        ONE_WORKER,
    );
    let err2 = load(&t2, &w2).unwrap_err();
    assert!(err2.contains("goal.statement"), "{err2}");
    // Blank text counts as missing.
    let d3 = fresh_dir("goal-blank-statement");
    let (t3, w3) = write_config(
        &d3,
        r#"{ "goal": { "statement": "  ", "done": "true" }, "tasks": [] }"#,
        ONE_WORKER,
    );
    assert!(load(&t3, &w3).unwrap_err().contains("goal.statement"));
}

// spec: config/campaign-goal-block#director-naming-an-unknown-worker-is-rejected
#[test]
fn director_naming_an_unknown_worker_is_rejected() {
    let d = fresh_dir("goal-unknown-director");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "goal": { "statement": "s", "done": "true",
                        "director": { "worker": "ghost" } },
            "tasks": [] }"#,
        ONE_WORKER,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(
        err.contains("ghost") && err.contains("goal.director.worker"),
        "names the worker AND the field: {err}"
    );
    // A DISABLED worker is "unknown" to the director too.
    let d2 = fresh_dir("goal-disabled-director");
    let (t2, w2) = write_config(
        &d2,
        r#"{ "goal": { "statement": "s", "done": "true",
                        "director": { "worker": "off" } },
            "tasks": [] }"#,
        r#"{ "workers": [
              {"name":"w1","provider":"openai","model":"m","enabled":true},
              {"name":"off","provider":"openai","model":"m","enabled":false} ] }"#,
    );
    let err2 = load(&t2, &w2).unwrap_err();
    assert!(
        err2.contains("off") && err2.contains("goal.director.worker"),
        "{err2}"
    );
}

// spec: config/campaign-goal-block#negative-limit-is-rejected
#[test]
fn non_positive_director_limit_is_rejected() {
    let cases: [(&str, &str); 5] = [
        ("rounds", r#"{ "worker":"w1", "max_rounds": -1 }"#),
        ("tasks", r#"{ "worker":"w1", "max_new_tasks": 0 }"#),
        ("check", r#"{ "worker":"w1", "check_every_rounds": -2 }"#),
        ("cost", r#"{ "worker":"w1", "max_cost_usd": 0 }"#),
        ("frac", r#"{ "worker":"w1", "max_rounds": 2.5 }"#),
    ];
    let expected = [
        "goal.director.max_rounds",
        "goal.director.max_new_tasks",
        "goal.director.check_every_rounds",
        "goal.director.max_cost_usd",
        "goal.director.max_rounds",
    ];
    for (i, (label, director)) in cases.iter().enumerate() {
        let d = fresh_dir(&format!("goal-bad-limit-{label}"));
        let body = format!(
            r#"{{ "goal": {{ "statement": "s", "done": "true", "director": {director} }},
                 "tasks": [] }}"#
        );
        let (tasks, workers) = write_config(&d, &body, ONE_WORKER);
        let err = load(&tasks, &workers).unwrap_err();
        assert!(
            err.contains(expected[i]),
            "{label}: the error names the limit: {err}"
        );
    }
    // `check_every_rounds: 0` is the documented "never" default, so an
    // explicit 0 is fine — only NEGATIVE values are rejected there.
    let d = fresh_dir("goal-check-zero");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "goal": { "statement": "s", "done": "true",
                        "director": { "worker":"w1", "check_every_rounds": 0 } },
            "tasks": [] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("check_every_rounds 0 is legal");
    assert_eq!(cfg.goal.unwrap().director.unwrap().check_every(), 0);
}

// ---------------------------------------------------------------------------
// Decision layer block (change 2026-11-29-decision-layer)
// ---------------------------------------------------------------------------

/// `decisions` names an ordinary `command` worker as the decide worker and
/// carries the band edges; absent ⇒ feature off, nothing changes.
// spec: config/decision-layer-block — the optional top-level `decisions` block
#[test]
fn decisions_block_parses_with_defaults() {
    let d = fresh_dir("decisions-defaults");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "decisions": { "worker": "decide" }, "tasks": [] }"#,
        r#"{ "workers": [
              {"name":"w1","provider":"p","model":"m"},
              {"name":"decide","provider":"local","model":"m","cli":"shim",
               "command": "sh decide.sh {prompt}"}
           ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("a well-formed decisions block loads");
    let decisions = cfg.decisions.as_ref().expect("block is parsed");
    assert_eq!(decisions.worker, "decide");
    assert_eq!(decisions.apply_at, 0.9);
    assert_eq!(decisions.escalate_at, 0.45);
    assert_eq!(decisions.timeout_s, 10);
    assert_eq!(cfg.decider_worker(), Some("decide"));
    // Explicit edges and timeout win over the defaults.
    let d = fresh_dir("decisions-explicit");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "decisions": { "worker": "decide", "apply_at": 0.8, "escalate_at": 0.5, "timeout_s": 3 },
            "tasks": [] }"#,
        r#"{ "workers": [
              {"name":"decide","provider":"local","model":"m","cli":"shim",
               "command": "sh decide.sh {prompt}"}
           ] }"#,
    );
    let cfg = load(&tasks, &workers).unwrap();
    let decisions = cfg.decisions.unwrap();
    assert_eq!(
        (
            decisions.apply_at,
            decisions.escalate_at,
            decisions.timeout_s
        ),
        (0.8, 0.5, 3)
    );
}

// spec: config/decision-layer-block#absent-decisions-block-is-a-no-op
#[test]
fn absent_decisions_block_is_a_no_op() {
    let d = fresh_dir("decisions-absent");
    let (tasks, workers) = write_config(&d, r#"{ "tasks": [] }"#, ONE_WORKER);
    let cfg = load(&tasks, &workers).expect("loads exactly as before");
    assert!(cfg.decisions.is_none());
    assert_eq!(cfg.decider_worker(), None);
}

// spec: config/decision-layer-block#decide-worker-naming-an-unknown-worker-is-rejected
#[test]
fn decide_worker_naming_an_unknown_worker_is_rejected() {
    let d = fresh_dir("decisions-unknown-worker");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "decisions": { "worker": "ghost" }, "tasks": [] }"#,
        ONE_WORKER,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(
        err.contains("ghost") && err.contains("decisions.worker"),
        "names the worker AND the field: {err}"
    );
    // A DISABLED decide worker is unknown too.
    let d = fresh_dir("decisions-disabled-worker");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "decisions": { "worker": "decide" }, "tasks": [] }"#,
        r#"{ "workers": [{"name":"w1","provider":"p","model":"m"},
                         {"name":"decide","provider":"p","model":"m","cli":"shim","enabled":false,
                          "command":"sh decide.sh {prompt}"}] }"#,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(err.contains("decisions.worker"), "{err}");
}

// spec: config/decision-layer-block#decide-worker-without-a-command-is-rejected
#[test]
fn decide_worker_without_a_command_is_rejected() {
    let d = fresh_dir("decisions-no-command");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "decisions": { "worker": "decide" }, "tasks": [] }"#,
        r#"{ "workers": [{"name":"decide","provider":"p","model":"m","cli":"pi"}] }"#,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(
        err.contains("decisions.worker") && err.contains("command"),
        "names the field and the missing `command`: {err}"
    );
}

// spec: config/decision-layer-block#inverted-or-out-of-range-band-edges-are-rejected
#[test]
fn inverted_or_out_of_range_band_edges_are_rejected() {
    const DECIDE: &str = r#"{ "workers": [{"name":"decide","provider":"p","model":"m",
        "command":"sh decide.sh {prompt}"}] }"#;
    let cases = [
        (
            r#"{ "worker": "decide", "apply_at": 0.3, "escalate_at": 0.6 }"#,
            "decisions.apply_at",
        ),
        (
            r#"{ "worker": "decide", "apply_at": 1.0 }"#,
            "decisions.apply_at",
        ),
        (
            r#"{ "worker": "decide", "escalate_at": 0.0 }"#,
            "decisions.escalate_at",
        ),
        (
            r#"{ "worker": "decide", "apply_at": -0.1 }"#,
            "decisions.apply_at",
        ),
    ];
    for (i, (block, expected)) in cases.iter().enumerate() {
        let d = fresh_dir(&format!("decisions-bad-edge-{i}"));
        let body = format!(r#"{{ "decisions": {block}, "tasks": [] }}"#);
        let (tasks, workers) = write_config(&d, &body, DECIDE);
        let err = load(&tasks, &workers).unwrap_err();
        assert!(
            err.contains(expected),
            "{block}: names the broken edge: {err}"
        );
    }
}

// spec: config/decision-layer-block#a-zero-timeout-is-rejected
#[test]
fn a_zero_timeout_is_rejected() {
    let d = fresh_dir("decisions-zero-timeout");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "decisions": { "worker": "decide", "timeout_s": 0 }, "tasks": [] }"#,
        r#"{ "workers": [{"name":"decide","provider":"p","model":"m",
                          "command":"sh decide.sh {prompt}"}] }"#,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(err.contains("decisions.timeout_s"), "{err}");
}

// ---------------------------------------------------------------------------
// Per-task `agent_timeout_s` (spec: config/a-task-may-override-the-agent-
// timeout): the task-level rung in the resolution ladder
// env `AF_AGENT_TIMEOUT_S` > task > `defaults.agent_timeout_s` > 3600.
// ---------------------------------------------------------------------------

/// The full precedence matrix, exercised through the same two-step
/// resolution the `run` entry performs: `with_config_defaults` (env-else-
/// defaults) at the entry, then `with_task_timeout` at the attempt.
// spec: config/a-task-may-override-the-agent-timeout#per-task-timeout-wins-over-defaults
// spec: config/a-task-may-override-the-agent-timeout#env-still-wins
#[test]
fn per_task_agent_timeout_resolution_ladder() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let d = fresh_dir("task-timeout-ladder");
    let _env = EnvVar::remove("AF_AGENT_TIMEOUT_S");
    let _legacy = EnvVar::remove("TF_AGENT_TIMEOUT_S");

    // A campaign that sizes BOTH rungs: defaults 5400, the task 7200.
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","agent_timeout_s":7200}] }"#,
        r#"{ "defaults": {"agent_timeout_s": 5400},
             "workers": [{"name":"w","provider":"p","model":"m","params_b":8}] }"#,
    );
    let cfg = load(&tasks, &workers).expect("the config loads");
    assert_eq!(cfg.by_id["A"].agent_timeout_s, Some(7200));

    // No env: the TASK value wins over the campaign default.
    let st = Settings::from_env().with_config_defaults(&cfg);
    assert_eq!(
        st.agent_timeout_s, 5400,
        "the defaults step applies the file value"
    );
    assert_eq!(
        st.with_task_timeout(&cfg.by_id["A"]).agent_timeout_s,
        7200,
        "the task's own declaration outranks defaults"
    );

    // Env set: it STILL wins over the task.
    let _override = EnvVar::set("AF_AGENT_TIMEOUT_S", "600");
    let st_env = Settings::from_env().with_config_defaults(&cfg);
    assert_eq!(
        st_env.agent_timeout_s, 600,
        "the env resolved at the defaults step"
    );
    assert_eq!(
        st_env.with_task_timeout(&cfg.by_id["A"]).agent_timeout_s,
        600,
        "an explicit AF_AGENT_TIMEOUT_S outranks the task"
    );
    drop(_override);

    // The legacy TF_* twin is equally explicit.
    let _legacy_set = EnvVar::set("TF_AGENT_TIMEOUT_S", "900");
    let st_legacy = Settings::from_env().with_config_defaults(&cfg);
    assert_eq!(
        st_legacy.with_task_timeout(&cfg.by_id["A"]).agent_timeout_s,
        900,
        "a legacy TF_AGENT_TIMEOUT_S outranks the task too"
    );
    drop(_legacy_set);

    // A task without the field: the campaign default stands (5400), and with
    // no defaults block anywhere the 3600 fallback applies.
    let (tasks2, workers2) = write_config(&d.join("plain"), ONE_TASK, ONE_WORKER);
    let plain = load(&tasks2, &workers2).expect("the legacy config loads");
    assert_eq!(plain.by_id["A"].agent_timeout_s, None);
    assert_eq!(
        Settings::from_env()
            .with_config_defaults(&plain)
            .with_task_timeout(&plain.by_id["A"])
            .agent_timeout_s,
        3600,
        "no task field, no defaults, no env: 3600"
    );
}

/// Invalid per-task timeouts are LOAD ERRORS NAMING THE TASK (spec:
/// config/a-task-may-override-the-agent-timeout#invalid-task-timeout-is-a-
/// load-error): `0` would kill every attempt before the agent writes a
/// token, and a value u64 cannot hold must not surface as a bare serde
/// line/column error that leaves the operator hunting for the task in a
/// generated file.
// spec: config/a-task-may-override-the-agent-timeout#invalid-task-timeout-is-a-load-error
#[test]
fn per_task_agent_timeout_invalid_values_are_load_errors() {
    // 0: parses fine (it IS a u64); `validate` rejects it naming the task.
    let d = fresh_dir("task-timeout-zero");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","agent_timeout_s":0}] }"#,
        ONE_WORKER,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(
        err.contains("task 'A'") && err.contains("agent_timeout_s"),
        "zero is rejected naming the task and the field: {err}"
    );

    // A value u64 cannot hold: rejected on the raw JSON, naming the task —
    // serde's own error would carry only a line/column. `-5` and `5400.5`
    // fail serde's u64 type check; a string fails it outright.
    for (i, raw) in ["\"soon\"", "-5", "5400.5"].iter().enumerate() {
        let d = fresh_dir(&format!("task-timeout-bad-{i}"));
        let body = format!(
            r#"{{ "tasks": [{{"id":"A","title":"a","accept":"true","agent_timeout_s":{raw}}}] }}"#
        );
        let (tasks, workers) = write_config(&d, &body, ONE_WORKER);
        let err = load(&tasks, &workers).unwrap_err();
        assert!(
            err.contains('A') && err.contains("agent_timeout_s"),
            "{raw}: the load error names the task: {err}"
        );
        assert!(
            err.contains(raw.trim_matches('"')),
            "{raw}: the offending value is echoed: {err}"
        );
    }

    // An integer beyond u64::MAX overflows serde's u64 and lands as a float:
    // still a load error naming the task (the raw pre-pass runs before the
    // real parser, so the operator sees the task, not a line/column). The
    // echoed value is the float serde_json reduced the literal to, so only
    // the task/field naming is asserted here.
    let d = fresh_dir("task-timeout-overflow");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","agent_timeout_s":99999999999999999999}] }"#,
        ONE_WORKER,
    );
    let err = load(&tasks, &workers).unwrap_err();
    assert!(
        err.contains(r#"task "A""#) && err.contains("agent_timeout_s"),
        "a u64 overflow is a load error naming the task: {err}"
    );

    // A positive value loads as Some(n); `null` and an absent one as None.
    let d = fresh_dir("task-timeout-ok");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","agent_timeout_s":5400}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("5400 loads");
    assert_eq!(cfg.by_id["A"].agent_timeout_s, Some(5400));

    let d = fresh_dir("task-timeout-null");
    let (tasks, workers) = write_config(
        &d,
        r#"{ "tasks": [{"id":"A","title":"a","accept":"true","agent_timeout_s":null}] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("null loads as no override");
    assert_eq!(cfg.by_id["A"].agent_timeout_s, None);

    // A tasks entry that is not an object at all: the raw pre-pass skips it
    // (nothing to name) and the real parser produces its canonical error.
    let d = fresh_dir("task-not-an-object");
    let (tasks, workers) = write_config(&d, r#"{ "tasks": ["nope"] }"#, ONE_WORKER);
    let err = load(&tasks, &workers).unwrap_err();
    assert!(err.contains("parse"), "serde's canonical error: {err}");

    let d2 = fresh_dir("task-timeout-absent");
    let (t2, w2) = write_config(&d2, ONE_TASK, ONE_WORKER);
    let cfg2 = load(&t2, &w2).expect("an absent field loads");
    assert_eq!(cfg2.by_id["A"].agent_timeout_s, None);
}

/// A scratch git repo with one commit — the minimum substrate for a real
/// attempt (the base branch the worktree is cut from).
fn git_init(repo: &Path) {
    let run = |args: &[&str]| {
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
    };
    run(&["init", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
}

/// The per-task timeout reaches the ATTEMPT (spec: config/a-task-may-
/// override-the-agent-timeout#per-task-timeout-wins-over-defaults): a task
/// declaring `agent_timeout_s: 2` runs under a campaign whose resolved
/// (post-`with_config_defaults`) timeout is the 3600 default — and the
/// attempt is killed at the task's 2s, not the campaign's hour. Same
/// offline substrate as tests/watchdog.rs: scratch git repo + an agent
/// command that hangs forever; no network, no LLM.
#[test]
fn a_per_task_agent_timeout_kills_the_attempt() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _env = EnvVar::remove("AF_AGENT_TIMEOUT_S");
    let _legacy = EnvVar::remove("TF_AGENT_TIMEOUT_S");
    // Commit identity for the worktree/archive git calls.
    let _an = EnvVar::set("GIT_AUTHOR_NAME", "af test");
    let _ae = EnvVar::set("GIT_AUTHOR_EMAIL", "af@test");
    let _cn = EnvVar::set("GIT_COMMITTER_NAME", "af test");
    let _ce = EnvVar::set("GIT_COMMITTER_EMAIL", "af@test");

    let d = fresh_dir("task-timeout-attempt");
    // ABSOLUTE fixture paths: the gate's disk-backed scratch TMPDIR may be a
    // RELATIVE path, and af's git subprocesses run with cwd = the repo — a
    // relative worktree path would then resolve against the REPO directory
    // while the orchestrator (process cwd) looks for it one level up, and
    // the agent spawn fails to chdir. Canonicalizing the fixture root makes
    // the test independent of where (and how) its scratch lives.
    let d = d.canonicalize().unwrap();
    // RAII scratch cleanup (agentflow#10): the whole fixture tree — repo,
    // state dir, worktrees — goes away on drop, panic or not, so a failed
    // run cannot leak inodes on the build host.
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _scratch = Scratch(d.clone());
    let repo = d.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_init(&repo);

    // The agent hangs forever (`exec` replaces the shell, so the kill lands
    // on the sleep itself); max_attempts=1 makes the killed attempt terminal.
    let (tasks, workers) = write_config(
        &d.join("config"),
        r#"{ "tasks": [ {"id":"A","title":"timeout probe","scope":["DONE.txt"],
                         "accept":"test -f DONE.txt","agent_timeout_s":2} ] }"#,
        r#"{ "defaults": {"max_attempts": 1, "accept_timeout_s": 10},
             "workers": [ {"name":"w1","provider":"p","model":"m","enabled":true,
                           "command":"exec sleep 300"} ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("the e2e config loads");
    // The campaign's RESOLVED timeout is the 3600 default — the task's 2s
    // must replace it for this attempt.
    let st = Settings {
        repo_dir: repo.clone(),
        state_dir: d.join("state"),
        worktree_root: d.join("wt"),
        max_parallel: 2,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        gate_env: vec![],
        tasks_file: tasks.clone(),
        workers_file: workers.clone(),
        prompt_file: d.join("no-template.md"),
        agent_timeout_s: 3600,
        agent_stall_s: 0,
        agent_max_turns: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };

    let start = Instant::now();
    let code = run_loop(&cfg, &st, &RunOptions::default());
    let elapsed = start.elapsed();

    // The attempt fails (the killed agent produced nothing) and the campaign
    // exits 2; the whole run is bounded by the TASK's 2s — a wiring miss
    // would sit out the campaign's 3600s instead.
    assert_eq!(code, 2, "a timeout-killed attempt must fail the campaign");
    let state = Store::new(st.state_dir.clone()).load();
    assert_eq!(state["A"].state, TaskState::Failed);
    assert!(
        elapsed >= Duration::from_secs(2),
        "the kill fires at the task timeout, not instantly (took {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(60),
        "the task's 2s must bound the attempt, not the campaign's 3600s (took {elapsed:?})"
    );

    // The receipt is diagnosable: a silent, killed agent, not an exit code.
    let receipts = Store::new(st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "one receipt for the killed attempt");
    let err = receipts[0]
        .error
        .as_deref()
        .unwrap_or_else(|| panic!("failed receipt must carry an error: {receipts:?}"));
    assert!(err.contains("no output"), "the kill is diagnosable: {err}");
}

// spec: state/cost-receipts#silent-gate-failure-names-the-missing-output
// spec: state/cost-receipts#silent-gate-failure-reproduces-the-accept-command
/// A gate that fails SILENTLY (`grep -q` prints nothing when it rejects) must
/// still be diagnosable: the failure reason carries the VERBATIM accept
/// command after the `(gate produced no output; exit N)` marker, and the
/// verdict stays a REAL `agent` verdict (af-evidence EV-5-DOCS — a quiet
/// failing grep IS the gate rejecting the work). Same offline substrate as
/// `a_per_task_agent_timeout_kills_the_attempt`: scratch git repo, a stub
/// agent that commits an empty change, no network, no LLM.
#[test]
fn a_silent_gate_failure_reason_carries_the_verbatim_accept() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _an = EnvVar::set("GIT_AUTHOR_NAME", "af test");
    let _ae = EnvVar::set("GIT_AUTHOR_EMAIL", "af@test");
    let _cn = EnvVar::set("GIT_COMMITTER_NAME", "af test");
    let _ce = EnvVar::set("GIT_COMMITTER_EMAIL", "af@test");

    let d = fresh_dir("silent-gate-echo");
    let d = d.canonicalize().unwrap();
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _scratch = Scratch(d.clone());
    let repo = d.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_init(&repo);

    // The agent exits 0 and commits (an empty commit is still a commit
    // ahead), so the POST-AGENT gate runs and rejects SILENTLY: grep -q
    // prints nothing when the pattern is missing, exit 1, no output.
    let (tasks, workers) = write_config(
        &d.join("config"),
        r#"{ "tasks": [ {"id":"A","title":"silent gate probe",
                         "accept":"grep -q AF_SILENT_GATE_NO_MATCH_7Q4 README.md"} ] }"#,
        r#"{ "defaults": {"max_attempts": 1, "accept_timeout_s": 30},
             "workers": [ {"name":"w1","provider":"p","model":"m","enabled":true,
                           "command":"git commit --allow-empty -m af-silent-gate-probe"} ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("the e2e config loads");
    let st = Settings {
        repo_dir: repo.clone(),
        state_dir: d.join("state"),
        worktree_root: d.join("wt"),
        max_parallel: 2,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        gate_env: vec![],
        tasks_file: tasks.clone(),
        workers_file: workers.clone(),
        prompt_file: d.join("no-template.md"),
        agent_timeout_s: 3600,
        agent_stall_s: 0,
        agent_max_turns: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };

    let code = run_loop(&cfg, &st, &RunOptions::default());
    assert_eq!(code, 2, "the silent gate rejection fails the campaign");

    let receipts = Store::new(st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "one receipt for the failed attempt");
    let r = &receipts[0];
    assert_eq!(r.outcome, "failed", "gate rejection: {r:?}");
    let err = r
        .error
        .as_deref()
        .unwrap_or_else(|| panic!("failed receipt must carry an error: {r:?}"));
    assert!(
        err.contains("(gate produced no output; exit 1)"),
        "the no-output marker stays: {err}"
    );
    assert!(
        err.contains("accept command: grep -q AF_SILENT_GATE_NO_MATCH_7Q4 README.md"),
        "the VERBATIM accept command is in the reason: {err}"
    );
    assert_eq!(
        r.failure_class.as_deref(),
        Some("agent"),
        "a silent gate is still a REAL verdict, never infra: {err}"
    );
}

// spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
/// A gate that SPEAKS keeps its byte-identical historical reason: the gate's
/// own words are the verdict and the accept echo is appended ONLY when the
/// gate printed nothing.
#[test]
fn a_loud_gate_failure_reason_stays_byte_identical() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _an = EnvVar::set("GIT_AUTHOR_NAME", "af test");
    let _ae = EnvVar::set("GIT_AUTHOR_EMAIL", "af@test");
    let _cn = EnvVar::set("GIT_COMMITTER_NAME", "af test");
    let _ce = EnvVar::set("GIT_COMMITTER_EMAIL", "af@test");

    let d = fresh_dir("loud-gate-reason");
    let d = d.canonicalize().unwrap();
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _scratch = Scratch(d.clone());
    let repo = d.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_init(&repo);

    let (tasks, workers) = write_config(
        &d.join("config"),
        r#"{ "tasks": [ {"id":"A","title":"loud gate probe",
                         "accept":"echo gate-says-no; exit 3"} ] }"#,
        r#"{ "defaults": {"max_attempts": 1, "accept_timeout_s": 30},
             "workers": [ {"name":"w1","provider":"p","model":"m","enabled":true,
                           "command":"git commit --allow-empty -m af-loud-gate-probe"} ] }"#,
    );
    let cfg = load(&tasks, &workers).expect("the e2e config loads");
    let st = Settings {
        repo_dir: repo.clone(),
        state_dir: d.join("state"),
        worktree_root: d.join("wt"),
        max_parallel: 2,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        gate_env: vec![],
        tasks_file: tasks.clone(),
        workers_file: workers.clone(),
        prompt_file: d.join("no-template.md"),
        agent_timeout_s: 3600,
        agent_stall_s: 0,
        agent_max_turns: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };

    let code = run_loop(&cfg, &st, &RunOptions::default());
    assert_eq!(code, 2, "the gate rejection fails the campaign");

    let receipts = Store::new(st.state_dir.clone()).load_receipts();
    assert_eq!(receipts.len(), 1, "one receipt for the failed attempt");
    let r = &receipts[0];
    assert_eq!(r.outcome, "failed", "gate rejection: {r:?}");
    let err = r
        .error
        .as_deref()
        .unwrap_or_else(|| panic!("failed receipt must carry an error: {r:?}"));
    assert_eq!(
        err, "acceptance gate failed (exit 3): gate-says-no",
        "byte-identical historical reason for a gate that spoke"
    );
    assert_eq!(r.failure_class.as_deref(), Some("agent"));
}

// spec: config/task-schema-loading#afgate-host-preflight-warns-at-validate-time
/// Gate preflight (r3): a task whose accept shells out to the build-host gate
/// (`scripts/af-gate-remote.sh`) is unpassable without `AFGATE_HOST` — the
/// script exits 2 ("AFGATE_HOST is unset") and EVERY attempt's gate fails
/// infra, burning the whole attempt budget before any agent speaks. Like the
/// `api_key_env` warning this is advisory (a launcher may export the variable
/// only at run time), so the config still loads and no exit code changes —
/// but the warning must surface at validate time, where it costs nothing.
///
/// Three phases in one test because `std::env` is process-global and every
/// env-mutating test in this binary serializes on `ENV_LOCK`:
///   1. gate-remote accept + AFGATE_HOST unset → warning, config still loads;
///   2. same config with AFGATE_HOST exported → no warning;
///   3. a plain accept (no gate-remote substring) → no warning either way.
#[test]
fn gate_remote_accept_without_afgate_host_warns() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let d = fresh_dir("gate-preflight");

    // 1. Unset host: the warning fires, names the task and carries the fix.
    let _host = EnvVar::remove("AFGATE_HOST");
    let (tasks, workers) = write_config(
        &d.join("unset"),
        r#"{ "tasks": [ {"id":"G","title":"gated on the build host",
                 "accept":"scripts/af-gate-remote.sh SI-GATE-PREFLIGHT rust"} ] }"#,
        ONE_WORKER,
    );
    let cfg = load(&tasks, &workers).expect("a gate-remote accept still loads");
    let warn = cfg
        .warnings
        .iter()
        .find(|w| w.contains("AFGATE_HOST"))
        .unwrap_or_else(|| panic!("unset AFGATE_HOST must warn: {:?}", cfg.warnings));
    assert!(warn.contains("task 'G'"), "warning names the task: {warn}");
    assert!(
        warn.contains("af-gate-remote.sh"),
        "warning names the gate script: {warn}"
    );
    assert!(
        warn.contains("AF_AGENT_ENV_PASSTHROUGH"),
        "warning carries the fix: {warn}"
    );

    // 2. Exported host: the very same config loads without the warning.
    let _exported = EnvVar::set("AFGATE_HOST", "build-host-alias");
    let cfg_ok = load(&tasks, &workers).expect("the same config loads");
    assert!(
        !cfg_ok.warnings.iter().any(|w| w.contains("AFGATE_HOST")),
        "an exported AFGATE_HOST silences the preflight warning: {:?}",
        cfg_ok.warnings
    );

    // 3. A plain accept never triggers the preflight warning — the check keys
    // on the gate script, not on accept commands in general.
    let _unset = EnvVar::remove("AFGATE_HOST");
    let (tasks_plain, workers_plain) = write_config(
        &d.join("plain"),
        r#"{ "tasks": [ {"id":"P","title":"plain","accept":"cargo test --offline"} ] }"#,
        ONE_WORKER,
    );
    let cfg_plain = load(&tasks_plain, &workers_plain).expect("the plain config loads");
    assert!(
        !cfg_plain.warnings.iter().any(|w| w.contains("AFGATE_HOST")),
        "a plain accept must not trigger the preflight warning: {:?}",
        cfg_plain.warnings
    );
}
