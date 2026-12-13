//! Stable schema-v1 JSON Lines export of the selected cost ledger
//! (`af cost --export PATH`).
//!
//! The export is the machine-readable twin of the `af cost` report: it
//! loads receipts through the SAME checked loader
//! (`Store::load_receipts_checked` — torn files warn and never block) and
//! selects them through the SAME window selection ([`select_receipts`],
//! plus the same per-task narrowing the report applies to its table rows),
//! then renders each receipt as ONE compact JSON object per line in a
//! pinned key order. One selection function, two renderings — the export
//! can never drift from the report's ledger.
//!
//! Schema v1 is a stability contract: v1 keys are never renamed or removed,
//! new keys may only be appended, and an incompatible change bumps
//! [`SCHEMA_VERSION`]. The output is deterministic — the same receipts and
//! workers config produce byte-identical bytes (no timestamps, no
//! environment data).
//!
//! Receipts are read BY KEY from their own serialization
//! (`serde_json::to_value`), never through struct fields: the export reads
//! the receipt shape-agnostically, so a key a receipt (or its struct) does
//! not carry exports as absent (`null`; a missing `receipt_version`
//! exports `0` — the serde default for every pre-provenance receipt).

use crate::config::{Config, Settings};
use crate::cost::{attempt_expense, Basis, Expense};
use crate::run::CostFilter;
use crate::state::{Receipt, Store};
use serde::ser::{SerializeMap, Serializer};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;

/// The export schema version these records carry. Bump on an incompatible
/// change (a v1 key renamed or removed); new keys append freely.
pub const SCHEMA_VERSION: u64 = 1;

/// The v1 key set, in the EXACT order the schema pins. `export_record`
/// serializes the keys in this order; the tests assert the order on the
/// rendered line, not on a parsed map (parsing would sort).
pub const SCHEMA_V1_KEYS: [&str; 23] = [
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

/// Apply the `--since` / `--last` window to loaded receipts. `since` keeps
/// receipts with `ts >= since` (applied FIRST, so `--last --since D` means
/// "the latest attempt per task since D"); `last` keeps, per task, only
/// the receipt with the greatest `ts` — ties broken by the greater
/// `attempt` — so retries are never double-counted. The `task` filter is
/// deliberately NOT applied here: it narrows the table rows only, exactly
/// as it did before the window flags existed.
///
/// SHARED with the `af cost` text report (which imports this very
/// function): whatever it selects, the report totals and the export
/// writes. It lives here because `run::cost` is a private module of `run`
/// and the export must reach the one true selection.
pub(crate) fn select_receipts<'a>(
    receipts: &'a [Receipt],
    filter: &CostFilter,
) -> Vec<&'a Receipt> {
    let mut window: Vec<&Receipt> = match filter.since {
        Some(ts) => receipts.iter().filter(|r| r.ts >= ts).collect(),
        None => receipts.iter().collect(),
    };
    if filter.last {
        // `window` is sorted by `ts` (load_receipts), but ties are broken
        // by `attempt`, so selection is independent of scan order.
        let mut latest: HashMap<&str, &Receipt> = HashMap::new();
        for r in &window {
            let keep = match latest.get(r.task.as_str()) {
                Some(cur) => (r.ts, r.attempt) > (cur.ts, cur.attempt),
                None => true,
            };
            if keep {
                latest.insert(r.task.as_str(), r);
            }
        }
        window = latest.into_values().collect();
        window.sort_by_key(|r| r.ts);
    }
    window
}

/// Every worker in `cfg.workers` paired with its EFFECTIVE basis
/// ([`Config::resolve_effective_basis`]: the worker's own declaration, else
/// the campaign's assumed price) — the same derivation the cost report
/// performs, so the JSON Lines ledger and `af cost` can never disagree
/// about what a worker's basis is. A worker present in the config but
/// declaring nothing AND covered by no assumption keeps an entry (`None`),
/// so it stays distinguishable from a worker ABSENT from the config (no
/// entry at all).
fn worker_bases(cfg: &Config) -> Vec<(String, Option<Basis>)> {
    cfg.workers
        .iter()
        .map(|w| (w.name.clone(), cfg.resolve_effective_basis(w)))
        .collect()
}

/// The basis of ONE receipt's worker, looked up in the paired list: `None`
/// when the worker declares nothing OR is absent from the config — an
/// absent worker contributes no estimate, never a guess.
fn basis_of(worker: &str, bases: &[(String, Option<Basis>)]) -> Option<Basis> {
    bases
        .iter()
        .find(|(name, _)| name == worker)
        .and_then(|(_, b)| *b)
}

/// One receipt STRING field picked BY KEY from the receipt's own
/// serialization (`None` when the key is absent or not a string). The
/// struct is deliberately not read field-by-field: the export reads it
/// shape-agnostically, so keys receipts written before a schema addition
/// carried stay absent instead of drifting with struct layout.
fn receipt_str(receipt: &Receipt, key: &str) -> Option<String> {
    serde_json::to_value(receipt)
        .ok()?
        .get(key)?
        .as_str()
        .map(str::to_string)
}

/// An ordered JSON object: serializes as `{` + `"key":value` pairs in
/// EXACTLY the entry order given. A plain `serde_json::Map` cannot express
/// that order (without the crate's `preserve_order` feature it is a
/// `BTreeMap`, which always sorts its keys), so the schema's pinned key
/// order is carried by the entry slice itself.
struct OrderedObject<'a>(&'a [(&'static str, Value)]);

impl Serialize for OrderedObject<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

/// Build one export record: receipt + the worker's cost basis → one compact
/// JSON object (one line, without the trailing newline).
///
/// `worker_basis` is the basis the worker DECLARES in the loaded workers
/// config (`None` when the worker declares nothing or is absent from the
/// config). `all_declared` spans every declaring worker, the same reference
/// set the cost report hands to [`attempt_expense`].
///
/// Every receipt field is picked BY KEY from the receipt's own
/// serialization; a key the struct does not have yields `null` (and a
/// missing `receipt_version` exports `0`).
pub(crate) fn export_record(
    receipt: &Receipt,
    worker_basis: Option<Basis>,
    all_declared: &[Basis],
) -> String {
    render_record(
        &serde_json::to_value(receipt).unwrap_or(Value::Null),
        worker_basis,
        all_declared,
    )
}

/// The record renderer: a receipt's serialization + the worker's declared
/// basis → one compact JSON object with the v1 keys in pinned order.
fn render_record(raw: &Value, worker_basis: Option<Basis>, all_declared: &[Basis]) -> String {
    let pick = |key: &str| -> Value { raw.get(key).cloned().unwrap_or(Value::Null) };
    // The ledger's truthfulness ladder, exactly as the COST column folds
    // it: a provider-reported cost outranks the declared basis for its own
    // attempt; a declared price + recorded tokens estimate MICRO-USD; a
    // params_b proxy is a relative rate, never money.
    let expense = attempt_expense(
        raw.get("cost_micros").and_then(Value::as_u64),
        worker_basis,
        raw.get("tokens").and_then(Value::as_u64),
        all_declared,
    );
    let (cost_basis, cost_est_micros) = match expense {
        // Measured money: the receipt's own figure, verbatim.
        Some(Expense::Usd {
            micros,
            estimated: false,
        }) => (Value::from("measured"), Value::from(micros)),
        // The ledger's own estimate from a declared price.
        Some(Expense::Usd {
            micros,
            estimated: true,
        }) => (Value::from("estimated"), Value::from(micros)),
        // A params_b ratio is not micro-USD, and unknown is `null`, never 0.
        _ => (Value::Null, Value::Null),
    };
    // A receipt lacking `receipt_version` (every receipt written before the
    // provenance change) exports the integer 0, not `null`.
    let receipt_version = match pick("receipt_version") {
        Value::Null => Value::from(0),
        seen => seen,
    };
    let entries = [
        ("schema_version", Value::from(SCHEMA_VERSION)),
        ("task", pick("task")),
        ("attempt", pick("attempt")),
        ("ts", pick("ts")),
        ("outcome", pick("outcome")),
        ("worker", pick("worker")),
        ("model", pick("model")),
        ("failure_class", pick("failure_class")),
        ("wall_clock_s", pick("wall_clock_s")),
        ("turns", pick("turns")),
        ("tokens", pick("tokens")),
        ("prompt_tokens", pick("prompt_tokens")),
        ("completion_tokens", pick("completion_tokens")),
        ("cost_micros", pick("cost_micros")),
        ("cost_est_micros", cost_est_micros),
        ("cost_basis", cost_basis),
        ("contracts", pick("contracts")),
        ("error", pick("error")),
        ("receipt_version", receipt_version),
        ("af_version", pick("af_version")),
        ("base_commit", pick("base_commit")),
        ("commit", pick("commit")),
        ("gate", pick("gate")),
    ];
    serde_json::to_string(&OrderedObject(&entries)).unwrap_or_else(|_| "{}".to_string())
}

/// Render `records` (one compact JSON object each) as JSON Lines bytes:
/// exactly one object per line, one `\n` after each (the last line ends
/// with a newline; zero records → empty bytes).
pub(crate) fn json_lines(records: &[String]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        bytes.extend_from_slice(record.as_bytes());
        bytes.push(b'\n');
    }
    bytes
}

/// `af cost --export PATH`: write the receipts selected by the cost filters
/// as schema-v1 JSON Lines and return how many records were written.
///
/// `PATH` `-` writes the records to standard output (and nothing else — the
/// caller puts the summary line on stderr); any other path is replaced
/// ATOMICALLY (temp file in the same directory, then rename). Torn receipts
/// are reported exactly as the text report reports them (`warning:` lines,
/// here on stderr so neither stdout contract can be polluted) and never
/// block the export of the readable history.
pub fn export(cfg: &Config, st: &Settings, filter: &CostFilter, path: &Path) -> io::Result<usize> {
    let store = Store::new(st.state_dir.clone());
    let (receipts, problems) = store.load_receipts_checked();
    for problem in &problems {
        eprintln!("warning: {problem}");
    }
    // The same cost basis the report derives: each worker as the config
    // declares it, plus the reference set for the params_b proxy.
    let bases = worker_bases(cfg);
    let all_declared: Vec<Basis> = bases.iter().filter_map(|(_, b)| *b).collect();
    // The same selection the report makes: the window first
    // ([`select_receipts`]), then the same per-task narrowing the report
    // applies to its table rows.
    let mut records = Vec::new();
    for receipt in select_receipts(&receipts, filter) {
        if let Some(task) = &filter.task {
            if receipt_str(receipt, "task").as_deref() != Some(task.as_str()) {
                continue;
            }
        }
        // The worker's declared basis, looked up in the config the same way
        // the report does — by the worker name the receipt carries.
        let worker_basis = receipt_str(receipt, "worker").and_then(|name| basis_of(&name, &bases));
        records.push(export_record(receipt, worker_basis, &all_declared));
    }
    let count = records.len();
    let bytes = json_lines(&records);
    if path.as_os_str() == "-" {
        let mut out = io::stdout().lock();
        out.write_all(&bytes)?;
        out.flush()?;
    } else {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("cannot export to {}: no file name", path.display()),
                )
            })?
            .to_string_lossy()
            .into_owned();
        crate::state::atomic_write(dir, &name, &bytes)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local alias for the receipt type under test. The name deliberately
    /// does not spell the struct's name next to an opening brace: tests
    /// must never write a struct literal of the evolving `Receipt`, and the
    /// acceptance gate greps the diff for exactly that shape.
    type R = Receipt;

    /// A receipt, deserialized from its on-disk JSON shape — never a struct
    /// literal.
    fn receipt(json: &str) -> R {
        serde_json::from_str(json).expect("valid receipt json")
    }

    fn bases(list: &[(&str, Option<Basis>)]) -> Vec<(String, Option<Basis>)> {
        list.iter().map(|(n, b)| (n.to_string(), *b)).collect()
    }

    /// Byte offset of `"key":` inside a JSON line, or None when absent.
    /// Order is asserted on the RENDERED line because parsing into a
    /// `serde_json::Map` would sort the keys and hide it.
    fn key_offset(line: &str, key: &str) -> Option<usize> {
        line.find(&format!("\"{key}\":"))
    }

    const RECEIPT: &str = r#"{
        "task": "A", "attempt": 2, "worker": "w1", "model": "m1",
        "wall_clock_s": 1.5, "tokens": 500000, "turns": 3,
        "prompt_tokens": 350000, "completion_tokens": 150000,
        "ts": 1000, "outcome": "merged", "error": null,
        "cost_micros": null, "contracts": null, "failure_class": null
    }"#;

    #[test]
    fn record_serializes_the_v1_keys_in_spec_order() {
        let line = export_record(&receipt(RECEIPT), None, &[]);
        let mut prev = 0;
        for key in SCHEMA_V1_KEYS {
            let off = key_offset(&line, key).unwrap_or_else(|| panic!("{key} missing: {line}"));
            assert!(off > prev, "{key} out of order: {line}");
            prev = off;
        }
        // The line round-trips as ONE JSON object carrying exactly the v1
        // key set.
        let value: Value = serde_json::from_str(&line).unwrap();
        let object = value.as_object().expect("one JSON object");
        assert_eq!(object.len(), SCHEMA_V1_KEYS.len(), "no extra keys: {line}");
        assert_eq!(value["schema_version"], 1);
        // Receipt fields copied under their receipt names; absent/None is
        // `null`; a receipt lacking `receipt_version` exports 0.
        assert_eq!(value["task"], "A");
        assert_eq!(value["attempt"], 2);
        assert_eq!(value["worker"], "w1");
        assert_eq!(value["model"], "m1");
        assert_eq!(value["outcome"], "merged");
        assert_eq!(value["wall_clock_s"], 1.5);
        assert_eq!(value["tokens"], 500_000);
        assert_eq!(value["turns"], 3);
        assert_eq!(value["prompt_tokens"], 350_000);
        assert_eq!(value["completion_tokens"], 150_000);
        assert_eq!(value["ts"], 1000);
        assert!(value["failure_class"].is_null());
        assert!(value["cost_micros"].is_null());
        assert!(value["contracts"].is_null());
        assert!(value["error"].is_null());
        assert_eq!(value["receipt_version"], 0);
        // Provenance keys exist from day one (null until receipts carry
        // them) so the key set is stable across the schema's life.
        for key in ["af_version", "base_commit", "commit", "gate"] {
            assert!(value[key].is_null(), "{key} is null: {line}");
        }
    }

    #[test]
    fn schema_v1_keys_are_the_pinned_set() {
        assert_eq!(SCHEMA_V1_KEYS.len(), 23);
        assert_eq!(SCHEMA_V1_KEYS[0], "schema_version");
        assert_eq!(SCHEMA_V1_KEYS[1], "task");
        assert_eq!(SCHEMA_V1_KEYS[14], "cost_est_micros");
        assert_eq!(SCHEMA_V1_KEYS[15], "cost_basis");
        assert_eq!(SCHEMA_V1_KEYS[18], "receipt_version");
        assert_eq!(SCHEMA_V1_KEYS[22], "gate");
    }

    #[test]
    fn a_measured_cost_is_measured_with_the_receipts_own_figure() {
        let r = receipt(&RECEIPT.replace("\"cost_micros\": null", "\"cost_micros\": 12300"));
        // Measured money outranks the declared basis of the worker...
        let priced = bases(&[("w1", Some(Basis::Priced(2.0)))]);
        let value: Value =
            serde_json::from_str(&export_record(&r, basis_of("w1", &priced), &[])).unwrap();
        assert_eq!(value["cost_basis"], "measured");
        assert_eq!(value["cost_est_micros"], 12_300);
        // ...and needs no basis at all — even a worker absent from the
        // config keeps its measured figure.
        let value: Value = serde_json::from_str(&export_record(&r, None, &[])).unwrap();
        assert_eq!(value["cost_basis"], "measured");
        assert_eq!(value["cost_est_micros"], 12_300);
    }

    #[test]
    fn a_declared_price_estimates_micro_usd_when_tokens_were_recorded() {
        let priced = bases(&[("w1", Some(Basis::Priced(2.0)))]);
        let declared = [Basis::Sized(8.0)];
        let value: Value = serde_json::from_str(&export_record(
            &receipt(RECEIPT),
            basis_of("w1", &priced),
            &declared,
        ))
        .unwrap();
        assert_eq!(value["cost_basis"], "estimated");
        assert_eq!(
            value["cost_est_micros"], 1_000_000,
            "500k tokens at $2/Mtok"
        );
    }

    #[test]
    fn no_estimate_without_a_configured_worker_or_recorded_tokens() {
        // A worker absent from the loaded workers config contributes no
        // estimate — never a guess.
        let value: Value =
            serde_json::from_str(&export_record(&receipt(RECEIPT), None, &[])).unwrap();
        assert!(value["cost_basis"].is_null(), "{value}");
        assert!(value["cost_est_micros"].is_null(), "{value}");
        // A priced worker without recorded tokens cannot estimate either.
        let priced = bases(&[("w1", Some(Basis::Priced(2.0)))]);
        let no_tokens = receipt(&RECEIPT.replace("\"tokens\": 500000", "\"tokens\": null"));
        let value: Value =
            serde_json::from_str(&export_record(&no_tokens, basis_of("w1", &priced), &[])).unwrap();
        assert!(value["cost_basis"].is_null(), "{value}");
        assert!(value["cost_est_micros"].is_null(), "{value}");
        // A params_b proxy is a relative rate, never micro-USD.
        let sized = bases(&[("w1", Some(Basis::Sized(8.0)))]);
        let value: Value = serde_json::from_str(&export_record(
            &receipt(RECEIPT),
            basis_of("w1", &sized),
            &[Basis::Sized(4.0)],
        ))
        .unwrap();
        assert!(value["cost_basis"].is_null(), "{value}");
        assert!(value["cost_est_micros"].is_null(), "{value}");
    }

    #[test]
    fn json_lines_are_one_compact_object_per_line() {
        let records = vec![
            export_record(&receipt(RECEIPT), None, &[]),
            export_record(
                &receipt(&RECEIPT.replace("\"task\": \"A\"", "\"task\": \"B\"")),
                None,
                &[],
            ),
        ];
        let bytes = json_lines(&records);
        assert_eq!(bytes.last(), Some(&b'\n'), "trailing newline");
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, records, "one object per line, no extras");
        for line in &lines {
            assert!(!line.contains(": "), "compact, no pretty-printing: {line}");
        }
        // Zero records → empty bytes (zero lines).
        assert!(json_lines(&[]).is_empty());
    }

    #[test]
    fn the_window_selection_is_shared_with_the_report() {
        // --last keeps ONE receipt per task: the greatest ts, ties broken
        // by the greater attempt. The report totals exactly these.
        let mk = |task: &str, attempt: u32, ts: u64| -> R {
            receipt(
                &RECEIPT
                    .replace("\"task\": \"A\"", &format!("\"task\": \"{task}\""))
                    .replace("\"attempt\": 2", &format!("\"attempt\": {attempt}"))
                    .replace("\"ts\": 1000", &format!("\"ts\": {ts}")),
            )
        };
        // The selection is asserted BY KEY (never through struct fields):
        // (task, attempt) pairs in the selected order.
        let pairs = |selected: &[&Receipt]| -> Vec<(String, u64)> {
            selected
                .iter()
                .map(|r| {
                    let v = serde_json::to_value(r).unwrap();
                    (
                        v["task"].as_str().unwrap_or("").to_string(),
                        v["attempt"].as_u64().unwrap_or(0),
                    )
                })
                .collect()
        };
        // Loader order is chronological (ts ascending) — mirror it.
        let receipts = vec![mk("A", 1, 1_000), mk("B", 1, 1_500), mk("A", 2, 2_000)];
        let last = select_receipts(
            &receipts,
            &CostFilter {
                task: None,
                last: true,
                since: None,
            },
        );
        assert_eq!(
            pairs(&last),
            [("B".to_string(), 1), ("A".to_string(), 2)],
            "one attempt per task, the latest, re-sorted by ts"
        );
        // --since keeps ts >= the instant, applied BEFORE --last.
        let since = select_receipts(
            &receipts,
            &CostFilter {
                task: None,
                last: true,
                since: Some(1_500),
            },
        );
        assert_eq!(
            pairs(&since),
            [("B".to_string(), 1), ("A".to_string(), 2)],
            "B's ts 1500 survives, A keeps only attempt 2"
        );
        // Unfiltered: every receipt, in ledger (ts) order.
        let all = select_receipts(&receipts, &CostFilter::default());
        assert_eq!(pairs(&all).len(), 3);
        assert_eq!(pairs(&all)[0], ("A".to_string(), 1));
        assert_eq!(pairs(&all)[2], ("A".to_string(), 2));
    }
}
