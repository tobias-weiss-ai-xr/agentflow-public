//! The evidence pack (`af evidence --task ID`): ONE pretty-printed JSON
//! document that joins everything af already holds about a single task —
//! its declaration from the loaded tasks config, its receipts as
//! export-schema-v1 records, its decision- and director-journal records,
//! and the git facts its merge produced.
//!
//! The pack is evidence of what exists: a missing or unreadable source
//! (journal file, receipt, diff) degrades to an empty part of the pack or
//! to `git: null`, never to an error. Only an id that is not in the tasks
//! config is an error — the caller names it on stderr and exits non-zero.
//!
//! Receipts are rendered through [`crate::export::export_record`] — the SAME
//! function `af cost --export` writes its lines with — so the pack's
//! receipts can never drift from the ledger export. Schema v1 is the same
//! stability contract as the export's.

use crate::config::{Config, Settings, Task};
use crate::cost::{basis, Basis};
use crate::decision::journal as decision_journal;
use crate::director::journal as director_journal;
use crate::export::{export_record, SCHEMA_V1_KEYS};
use crate::state::{Receipt, Store};
use serde::ser::{SerializeMap, Serializer};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

/// The evidence-pack schema version. Bump on an incompatible change (a v1
/// key renamed or removed); new keys append freely.
pub const SCHEMA_VERSION: u64 = 1;

/// The v1 key set of the pack itself, in the EXACT order the spec pins.
/// The document is rendered through [`Node`], which serializes keys in
/// entry order (a plain `serde_json::Map` is a `BTreeMap` and would sort).
pub const PACK_V1_KEYS: [&str; 5] = ["schema_version", "task", "receipts", "journal", "git"];

/// Git is a trusted af-side op, so the full environment is inherited — the
/// same invocation style (and timeout) as [`crate::execute::changed_paths`].
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// An order-preserving JSON node. `serde_json::Value` carries no key order
/// (its map is a `BTreeMap`), so every object whose key order the spec pins
/// is built as an entry slice and serialized in exactly that order.
enum Node {
    /// An object with its keys in pinned order.
    Obj(Vec<(&'static str, Node)>),
    /// An array, in order.
    Arr(Vec<Node>),
    /// Anything whose order is not pinned (journal records are verbatim
    /// `serde_json::to_value` — the record content is the contract there).
    Val(Value),
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Node::Val(v) => v.serialize(serializer),
            Node::Arr(items) => items.serialize(serializer),
            Node::Obj(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

/// A string that may be absent: `None` is JSON `null`, verbatim.
fn opt(v: &Option<String>) -> Node {
    Node::Val(v.clone().map_or(Value::Null, Value::from))
}

/// One export-schema-v1 record of the pack's `receipts`, re-ordered into
/// the schema's pinned key order. `line` is the compact JSON line
/// [`export_record`] rendered; the keys are walked in [`SCHEMA_V1_KEYS`]
/// order (today the record carries EXACTLY those keys — the renderer has
/// no others), so the pretty-printed pack shows the same order the export
/// line does.
fn record_node(line: &str) -> Node {
    let raw: Value = serde_json::from_str(line).unwrap_or(Value::Null);
    Node::Obj(
        SCHEMA_V1_KEYS
            .iter()
            .map(|key| {
                (
                    *key,
                    Node::Val(raw.get(*key).cloned().unwrap_or(Value::Null)),
                )
            })
            .collect(),
    )
}

/// Every worker in `cfg.workers` paired with its DECLARED basis — the same
/// derivation the cost report and the export perform, needed here so the
/// receipts' `cost_basis`/`cost_est_micros` are the export's, not a guess.
fn worker_bases(cfg: &Config) -> Vec<(String, Option<Basis>)> {
    cfg.workers
        .iter()
        .map(|w| (w.name.clone(), basis(w.params_b, w.price_per_mtok_usd)))
        .collect()
}

/// Standard output of `git diff --stat <base>..<commit>` run in `repo`.
/// `None` on ANY failure (no repo, unknown commit, non-zero exit) — the
/// caller degrades the whole git part to `null` rather than inventing a
/// diff. Trusted git op (af's own), so the full environment is inherited.
fn diff_stat(repo: &Path, base: &str, commit: &str) -> Option<String> {
    let out = crate::subprocess::run(
        "git",
        &[
            "diff".to_string(),
            "--stat".to_string(),
            format!("{base}..{commit}"),
        ],
        Some(repo),
        &[],
        crate::subprocess::EnvMode::Inherit,
        GIT_TIMEOUT,
    );
    if !out.passed() {
        return None;
    }
    Some(out.stdout)
}

/// The `git` part of the pack: `null` when no receipt of the task carries a
/// `commit` or when the diff cannot be computed; otherwise an object with
/// `base_commit`, `commit` (from the newest merged or recovered receipt —
/// the LAST one in ledger order) and `diffstat`. `base_commit` is `null`
/// when that receipt carries none, and then `diffstat` is `null` as well.
fn git_node(cfg: &Config, st: &Settings, id: &str, task: &Task, receipts: &[Receipt]) -> Node {
    let Some(newest) = receipts
        .iter()
        .rev()
        .find(|r| r.task == id && r.commit.is_some())
    else {
        return Node::Val(Value::Null);
    };
    let commit = newest.commit.clone().unwrap_or_default();
    match newest.base_commit.as_deref() {
        // Both commits present: the diff joins them — or, when it cannot be
        // computed (no repo, unknown commit, non-zero exit), the whole git
        // part degrades to null rather than inventing a diffstat.
        Some(base) => match diff_stat(&cfg.repo_dir_for(task, &st.repo_dir), base, &commit) {
            Some(stat) => Node::Obj(vec![
                ("base_commit", opt(&newest.base_commit)),
                ("commit", Node::Val(Value::from(commit))),
                ("diffstat", Node::Val(Value::from(stat))),
            ]),
            None => Node::Val(Value::Null),
        },
        // A commit without a base: the object still carries what the
        // receipt proves, with `null` where the base (and its diff) would be.
        None => Node::Obj(vec![
            ("base_commit", Node::Val(Value::Null)),
            ("commit", Node::Val(Value::from(commit))),
            ("diffstat", Node::Val(Value::Null)),
        ]),
    }
}

/// `af evidence --task ID`: assemble the task's evidence pack as one
/// pretty-printed JSON document with the v1 keys in pinned order, or an
/// error naming the id when it is not in the loaded tasks config (located
/// the same way `run::results` locates its task: `Config.by_id`).
pub fn pack(cfg: &Config, st: &Settings, id: &str) -> Result<String, String> {
    let task = cfg
        .by_id
        .get(id)
        .ok_or_else(|| format!("unknown task '{id}'"))?;

    // Receipts: the SAME checked loader the cost report and the export use —
    // torn files warn (on stderr, so stdout stays the one document) and
    // never block; a missing receipts dir is simply an empty part.
    let store = Store::new(st.state_dir.clone());
    let (receipts, problems) = store.load_receipts_checked();
    for problem in &problems {
        eprintln!("warning: {problem}");
    }
    let mine: Vec<&Receipt> = receipts.iter().filter(|r| r.task == id).collect();

    // The receipts' cost basis, derived exactly as the export derives it.
    let bases = worker_bases(cfg);
    let all_declared: Vec<Basis> = bases.iter().filter_map(|(_, b)| *b).collect();
    let records: Vec<Node> = mine
        .iter()
        .map(|receipt| {
            let worker_basis = bases
                .iter()
                .find(|(name, _)| name.as_str() == receipt.worker)
                .and_then(|(_, b)| *b);
            record_node(&export_record(receipt, worker_basis, &all_declared))
        })
        .collect();

    // Journals: verbatim records, in file order, filtered to the task.
    // A missing file reads as empty — evidence of what exists.
    let decisions: Vec<Value> = decision_journal::Journal::new(&st.state_dir)
        .read_all()
        .iter()
        .filter(|r| r.task.as_deref() == Some(id))
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    let director: Vec<Value> = director_journal::Journal::new(&st.state_dir)
        .read_all()
        .iter()
        .filter(|r| r.tasks.contains_key(id))
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();

    let doc = Node::Obj(vec![
        ("schema_version", Node::Val(Value::from(SCHEMA_VERSION))),
        (
            "task",
            Node::Obj(vec![
                ("id", Node::Val(Value::from(task.id.clone()))),
                ("title", Node::Val(Value::from(task.title.clone()))),
                (
                    "deps",
                    Node::Val(serde_json::to_value(&task.deps).unwrap_or(Value::Null)),
                ),
                (
                    "scope",
                    Node::Val(serde_json::to_value(&task.scope).unwrap_or(Value::Null)),
                ),
                ("accept", opt(&task.accept)),
                // The repo name as declared; the empty string of a
                // single-repo campaign is `null`, never an invented name.
                (
                    "repo",
                    Node::Val(if task.repo.is_empty() {
                        Value::Null
                    } else {
                        Value::from(task.repo.clone())
                    }),
                ),
            ]),
        ),
        ("receipts", Node::Arr(records)),
        (
            "journal",
            Node::Obj(vec![
                ("decisions", Node::Val(Value::Array(decisions))),
                ("director", Node::Val(Value::Array(director))),
            ]),
        ),
        ("git", git_node(cfg, st, id, task, &receipts)),
    ]);
    serde_json::to_string_pretty(&doc).map_err(|e| format!("render evidence pack: {e}"))
}

/// `af evidence --task ID --out PATH`: render the pack and replace `path`
/// ATOMICALLY (temp file in the same directory, then rename — a reader
/// never sees a partial pack, and a failure never leaves one behind).
pub fn pack_to_path(cfg: &Config, st: &Settings, id: &str, path: &Path) -> Result<(), String> {
    let doc = pack(cfg, st, id)?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("cannot write {}: no file name", path.display()))?
        .to_string();
    crate::state::atomic_write(dir, &name, doc.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A task, deserialized from its config JSON — never a struct literal.
    fn task(json: &str) -> Task {
        serde_json::from_str(json).expect("valid task json")
    }

    /// A receipt, deserialized from its on-disk JSON shape.
    fn receipt(json: &str) -> Receipt {
        serde_json::from_str(json).expect("valid receipt json")
    }

    /// A minimal config (`Config::default` + by_id, exactly what `load`
    /// builds) carrying the given tasks.
    fn cfg_with(tasks: &[Task]) -> Config {
        let mut cfg = Config::default();
        for t in tasks {
            cfg.by_id.insert(t.id.clone(), t.clone());
            cfg.tasks.push(t.clone());
        }
        cfg
    }

    /// A scratch campaign dir: state dir plus receipts dir.
    fn tmp(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "af-evidence-{label}-{}-{}",
            std::process::id(),
            label.len()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("receipts")).unwrap();
        d
    }

    fn st_with(state_dir: PathBuf) -> Settings {
        Settings {
            state_dir,
            ..Settings::default()
        }
    }

    /// Byte offset of `"key":` inside a rendered document, or panic. Order
    /// is asserted on the RENDERED text because parsing into a map would
    /// sort the keys and hide the pinned order.
    fn offset(doc: &str, key: &str) -> usize {
        doc.find(&format!("\"{key}\":"))
            .unwrap_or_else(|| panic!("{key} missing from: {doc}"))
    }

    const MERGED: &str = r#"{
        "task": "A", "attempt": 1, "worker": "w1", "model": "m1",
        "wall_clock_s": 1.0, "tokens": 10, "ts": 200, "outcome": "merged",
        "receipt_version": 1, "af_version": "test",
        "base_commit": "b4se", "commit": "c0mmit"
    }"#;

    const FAILED: &str = r#"{
        "task": "B", "attempt": 1, "worker": "w1", "model": "m1",
        "wall_clock_s": 0.5, "ts": 100, "outcome": "failed"
    }"#;

    /// A merged receipt WITHOUT git provenance: no commit, no base.
    const UNMERGED: &str = r#"{
        "task": "A", "attempt": 1, "worker": "w1", "model": "m1",
        "wall_clock_s": 1.0, "tokens": 10, "ts": 200, "outcome": "merged",
        "receipt_version": 1, "af_version": "test"
    }"#;

    #[test]
    fn node_serializes_objects_in_entry_order() {
        // Deliberately NOT alphabetical: a sorted map would render
        // alpha before zeta and hide the pinned order.
        let node = Node::Obj(vec![
            ("zeta", Node::Val(Value::from(1))),
            ("alpha", Node::Val(Value::from(2))),
        ]);
        let doc = serde_json::to_string(&node).unwrap();
        assert!(offset(&doc, "zeta") < offset(&doc, "alpha"), "{doc}");
    }

    #[test]
    fn pack_v1_keys_are_the_pinned_set() {
        assert_eq!(PACK_V1_KEYS.len(), 5);
        assert_eq!(
            PACK_V1_KEYS,
            ["schema_version", "task", "receipts", "journal", "git"]
        );
    }

    #[test]
    fn record_node_carries_the_v1_keys_in_export_order() {
        let line = export_record(&receipt(MERGED), None, &[]);
        let node = record_node(&line);
        let doc = serde_json::to_string(&node).unwrap();
        let mut prev = 0;
        for key in SCHEMA_V1_KEYS {
            let off = offset(&doc, key);
            assert!(off > prev, "{key} out of order: {doc}");
            prev = off;
        }
        // The record round-trips with EXACTLY the v1 key set.
        let value: Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(value.as_object().unwrap().len(), SCHEMA_V1_KEYS.len());
    }

    #[test]
    fn pack_of_unknown_task_is_an_error_naming_the_id() {
        let cfg = cfg_with(&[task(r#"{"id":"A","title":"t","scope":[]}"#)]);
        let st = st_with(tmp("unknown"));
        let err = pack(&cfg, &st, "nope").unwrap_err();
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn pack_of_task_without_receipts_or_journals_degrades_to_empty_parts() {
        let cfg = cfg_with(&[task(
            r#"{"id":"A","title":"my task","scope":["f"],"accept":"true"}"#,
        )]);
        let st = st_with(tmp("empty-parts")); // no receipts, no journals
        let doc = pack(&cfg, &st, "A").unwrap();
        let value: Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["task"]["id"], "A");
        assert_eq!(value["task"]["title"], "my task");
        assert_eq!(value["task"]["deps"], Value::Array(vec![]));
        assert_eq!(value["task"]["scope"], Value::Array(vec!["f".into()]));
        assert_eq!(value["task"]["accept"], "true");
        assert!(value["task"]["repo"].is_null());
        assert_eq!(value["receipts"], Value::Array(vec![]));
        assert_eq!(value["journal"]["decisions"], Value::Array(vec![]));
        assert_eq!(value["journal"]["director"], Value::Array(vec![]));
        assert!(value["git"].is_null());
        // The rendered document shows the five pack keys in pinned order.
        let mut prev = 0;
        for key in PACK_V1_KEYS {
            let off = offset(&doc, key);
            assert!(off > prev, "{key} out of order");
            prev = off;
        }
    }

    #[test]
    fn pack_carries_declaration_receipts_and_git_null_without_commit() {
        let dir = tmp("unmerged");
        let cfg = cfg_with(&[task(
            r#"{"id":"A","title":"t","scope":[],"accept":"true","repo":"r"}"#,
        )]);
        let st = st_with(dir.clone());
        Store::new(dir.clone())
            .append_receipt(&receipt(UNMERGED))
            .unwrap();
        let doc = pack(&cfg, &st, "A").unwrap();
        let value: Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(value["receipts"].as_array().unwrap().len(), 1);
        assert_eq!(value["receipts"][0]["task"], "A");
        assert_eq!(value["receipts"][0]["outcome"], "merged");
        // No receipt carries a commit → git is null.
        assert!(value["git"].is_null());
        // The declared repo name is exported verbatim.
        assert_eq!(value["task"]["repo"], "r");
    }

    #[test]
    fn pack_of_single_repo_campaign_declares_null_repo() {
        let cfg = cfg_with(&[task(r#"{"id":"A","title":"t","scope":[]}"#)]);
        let st = st_with(tmp("null-repo"));
        let value: Value = serde_json::from_str(&pack(&cfg, &st, "A").unwrap()).unwrap();
        assert!(value["task"]["repo"].is_null());
    }

    #[test]
    fn pack_journals_only_the_task_own_records_in_file_order() {
        let dir = tmp("journals");
        let cfg = cfg_with(&[
            task(r#"{"id":"A","title":"t","scope":[]}"#),
            task(r#"{"id":"B","title":"t","scope":[]}"#),
        ]);
        let st = st_with(dir.clone());
        // Decision journal: one record per task, plus an unattributed one.
        let d = |ts: u64, task: &str| {
            format!(
                r#"{{"ts":{ts},"seq":1,"point":"prescreen","reason":null,"task":"{task}","attempt":1,"question":"next","options":["retry","give_up"],"probabilities":{{"retry":0.5,"give_up":0.5}},"raw_probabilities":[0.5,0.5],"top":"retry","p":0.5,"band":"apply","action":"retry","applied":true,"note":null,"calibrated":null,"temperature":null,"wall_clock_s":0.1,"error":null}}"#
            )
        };
        std::fs::write(
            decision_journal::Journal::new(&dir).path(),
            format!("{}\n{}\n{}\n", d(1, "B"), d(2, "A"), d(3, "A")),
        )
        .unwrap();
        // Director journal: one record whose tasks map names only A.
        let director = r#"{"ts":9,"round":1,"reason":"check","explanation":"e","tasks":{"A":{"id":"A","title":"t","status":"done","attempts":1}},"worker":"w","actions":[]}"#;
        std::fs::write(
            director_journal::Journal::new(&dir).path(),
            format!("{director}\n"),
        )
        .unwrap();
        let value: Value = serde_json::from_str(&pack(&cfg, &st, "A").unwrap()).unwrap();
        let decisions = value["journal"]["decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), 2, "exactly A's records, in file order");
        assert_eq!(decisions[0]["ts"], 2);
        assert_eq!(decisions[1]["ts"], 3);
        assert_eq!(value["journal"]["director"].as_array().unwrap().len(), 1);
        assert_eq!(value["journal"]["director"][0]["tasks"]["A"]["id"], "A");
        // And B sees its own record, never A's.
        let value_b: Value = serde_json::from_str(&pack(&cfg, &st, "B").unwrap()).unwrap();
        assert_eq!(value_b["journal"]["decisions"].as_array().unwrap().len(), 1);
        assert_eq!(value_b["journal"]["decisions"][0]["ts"], 1);
        assert_eq!(value_b["journal"]["director"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn pack_git_is_null_when_the_diff_cannot_be_computed() {
        let dir = tmp("bad-diff");
        let cfg = cfg_with(&[task(r#"{"id":"A","title":"t","scope":[],"repo":"r"}"#)]);
        let mut st = st_with(dir.clone());
        // A repo name with no repos.json mapping falls back to the default
        // repo dir, which does not exist here — git cannot answer.
        st.repo_dir = dir.join("no-such-repo");
        Store::new(dir.clone())
            .append_receipt(&receipt(MERGED))
            .unwrap();
        let value: Value = serde_json::from_str(&pack(&cfg, &st, "A").unwrap()).unwrap();
        assert!(value["git"].is_null(), "{}", value["git"]);
    }

    /// Two commits in a scratch repo: (base, head).
    fn two_commit_repo(repo: &Path) -> (String, String) {
        std::fs::create_dir_all(repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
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
        std::fs::write(repo.join("done.txt"), "work\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "done"]);
        (base, git(&["rev-parse", "HEAD"]))
    }

    #[test]
    fn pack_git_carries_base_commit_and_diffstat_from_the_newest_committing_receipt() {
        let dir = tmp("good-diff");
        let repo = dir.join("repo");
        let (base, commit) = two_commit_repo(&repo);

        let cfg = {
            let mut cfg = cfg_with(&[task(r#"{"id":"A","title":"t","scope":[],"repo":"r"}"#)]);
            cfg.repos.insert("r".to_string(), repo.clone());
            cfg
        };
        let st = st_with(dir.clone());
        // An OLDER recovered receipt carrying a different commit must lose
        // to the NEWEST merged one: the last commit-carrying receipt in
        // ledger order supplies the git facts.
        let older = MERGED
            .replace("\"ts\": 200", "\"ts\": 100")
            .replace("\"outcome\": \"merged\"", "\"outcome\": \"recovered\"")
            .replace("b4se", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .replace("c0mmit", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        Store::new(dir.clone())
            .append_receipt(&receipt(&older))
            .unwrap();
        let merged = MERGED.replace("b4se", &base).replace("c0mmit", &commit);
        Store::new(dir.clone())
            .append_receipt(&receipt(&merged))
            .unwrap();
        let doc = pack(&cfg, &st, "A").unwrap();
        let value: Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(value["git"]["base_commit"], base);
        assert_eq!(value["git"]["commit"], commit);
        let diffstat = value["git"]["diffstat"].as_str().expect("diffstat");
        assert!(diffstat.contains("done.txt"), "{diffstat}");
        assert!(diffstat.contains("file changed"), "{diffstat}");
        // Both receipts are in the pack, in ledger order.
        let receipts = value["receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts[0]["outcome"], "recovered");
        assert_eq!(receipts[1]["outcome"], "merged");
    }

    #[test]
    fn pack_git_diffstat_is_null_when_the_receipt_carries_no_base_commit() {
        let dir = tmp("no-base");
        let cfg = cfg_with(&[task(r#"{"id":"A","title":"t","scope":[]}"#)]);
        let mut st = st_with(dir.clone());
        st.repo_dir = dir.clone(); // exists, but no commit below is in it
        let with_commit = MERGED
            .replace(r#""base_commit": "b4se", "#, "")
            .replace("c0mmit", "0123456789012345678901234567890123456789");
        Store::new(dir.clone())
            .append_receipt(&receipt(&with_commit))
            .unwrap();
        let value: Value = serde_json::from_str(&pack(&cfg, &st, "A").unwrap()).unwrap();
        assert_eq!(
            value["git"]["commit"],
            "0123456789012345678901234567890123456789"
        );
        assert!(value["git"]["base_commit"].is_null());
        assert!(value["git"]["diffstat"].is_null());
    }

    #[test]
    fn torn_receipt_warns_but_does_not_block_the_pack() {
        let dir = tmp("torn");
        let cfg = cfg_with(&[
            task(r#"{"id":"A","title":"t","scope":[]}"#),
            task(r#"{"id":"B","title":"t","scope":[]}"#),
        ]);
        let st = st_with(dir.clone());
        std::fs::write(dir.join("receipts").join("junk.json"), "{ not json").unwrap();
        Store::new(dir.clone())
            .append_receipt(&receipt(FAILED))
            .unwrap();
        Store::new(dir.clone())
            .append_receipt(&receipt(UNMERGED))
            .unwrap();
        // The torn file warns (stderr) but the pack still carries every
        // READABLE receipt of the task.
        let doc = pack(&cfg, &st, "A").unwrap();
        let value: Value = serde_json::from_str(&doc).unwrap();
        let receipts = value["receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0]["task"], "A");
    }

    #[test]
    fn pack_to_path_writes_atomically_and_refuses_nameless_paths() {
        let dir = tmp("atomic");
        let cfg = cfg_with(&[task(r#"{"id":"A","title":"t","scope":[]}"#)]);
        let st = st_with(dir.clone());
        pack_to_path(&cfg, &st, "A", &dir.join("pack.json")).unwrap();
        // The file parses as ONE JSON document...
        let body = std::fs::read_to_string(dir.join("pack.json")).unwrap();
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["schema_version"], 1);
        // ...and no temporary file is left in the directory.
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["pack.json".to_string(), "receipts".to_string()]);
        // A path with no file name cannot be written and is an error.
        assert!(pack_to_path(&cfg, &st, "A", &dir.join("..")).is_err());
    }
}
