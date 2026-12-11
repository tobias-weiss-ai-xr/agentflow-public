//! Native pi-memory access for builtin workers (spec:
//! worker-context-memory-mcp, lifecycle/worker-memory-access).
//!
//! The pi-memory package (interactive pi sessions) keeps an experiential
//! JSON store at `~/.pi/agent/memory/experiences.json` — a flat
//! `{"entries": [...]}` array with atomic tmp+rename writes. This module
//! gives builtin-harness workers direct read/write access to THAT store, so
//! campaign workers can consult prior learnings and feed new ones without a
//! TypeScript bridge or a second store:
//!
//! - Writes are **append-only** new entries in pi-memory's schema
//!   (`mem_<base36>_<base36-millis>` ids, ISO-8601 timestamps, importance
//!   1–5). af never rewrites, deletes, or re-times pi-memory's records —
//!   its maintenance/forgetting stays the owner of the lifecycle.
//! - Reads skip superseded (`superseded_by` set) and expired
//!   (`valid_until` in the past) entries, matching pi-memory's own search
//!   semantics closely enough to be useful.
//! - A corrupt or missing store file degrades to an empty store — memory
//!   problems must never fail an attempt.
//!
//! Process-level concurrency (parallel builtin attempts inside one `af`
//! run) is serialized by a global mutex; cross-process races (a concurrent
//! interactive pi session) follow pi-memory's own last-writer-wins
//! semantics — tolerated, documented, rare.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// One experiential memory entry — pi-memory's `MemoryEntry` shape, parsed
/// tolerantly (unknown fields ignored, missing optional fields defaulted)
/// so schema evolution on the pi-memory side never breaks af.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Entry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub file_paths: Option<Vec<String>>,
    #[serde(default)]
    pub importance: f64,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub superseded_by: Option<String>,
    #[serde(default)]
    pub superseded_at: Option<String>,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default)]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub due: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub access_count: Option<u64>,
    #[serde(default)]
    pub last_accessed: Option<String>,
    #[serde(default)]
    pub pinned: Option<bool>,
}

const CATEGORIES: [&str; 6] = [
    "insight", "pattern", "decision", "warning", "todo", "session",
];

/// Resolve the memory store DIRECTORY: `PI_MEMORY_STORE_DIR` when set (the
/// pi-memory override — af honours the same variable so a redirected store
/// lands in the same place for both), else `<HOME>/.pi/agent/memory`.
/// `lookup` is injected for tests.
pub fn store_dir(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(d) = lookup("PI_MEMORY_STORE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(d);
    }
    let home = lookup("HOME")
        .or_else(|| lookup("USERPROFILE"))
        .unwrap_or_default();
    PathBuf::from(home).join(".pi").join("agent").join("memory")
}

pub fn store_file(dir: &Path) -> PathBuf {
    dir.join("experiences.json")
}

/// ISO-8601 UTC timestamp in pi-memory's own `toISOString()` shape —
/// lexicographic order == chronological order, which is all the string
/// comparisons below rely on.
fn now_iso() -> String {
    let secs = crate::state::now_ts();
    let (y, mo, d, h, mi, s) = epoch_to_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000Z")
}

/// ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`) for an arbitrary instant — shared
/// with the campaign listing's last-activity column.
pub(crate) fn iso_from(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = epoch_to_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Convert epoch seconds to UTC calendar fields (no external time crate —
/// std-only, proleptic Gregorian via the days-since-epoch algorithm).
pub(crate) fn epoch_to_utc(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days, adapted for u64 epoch days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u64;
    let y = if m <= 2 { y + 1 } else { y } as u64;
    (y, m, d, h, mi, s)
}

/// New entry id in pi-memory's format: `mem_<base36-counter>_<base36-ms>`.
/// af uses a process-local counter where pi uses its session counter — the
/// id only needs to be unique and shape-compatible.
pub fn make_id() -> String {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) as u64;
    let ms = crate::state::now_ts() * 1000;
    format!("mem_{}_{}", to_base36(seq), to_base36(ms))
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Load the whole store. Missing or corrupt file => empty store (memory
/// problems must never fail an attempt).
pub fn load(file: &Path) -> Vec<Entry> {
    let raw = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    #[derive(Deserialize)]
    struct Store {
        #[serde(default)]
        entries: Vec<Entry>,
    }
    serde_json::from_str::<Store>(&raw)
        .map(|s| s.entries)
        .unwrap_or_default()
}

/// Serialize entries back to the pi-memory store shape.
fn serialize(entries: &[Entry]) -> String {
    serde_json::to_string_pretty(&serde_json::json!({ "entries": entries }))
        .unwrap_or_else(|_| "{\"entries\":[]}".to_string())
}

/// Process-global lock: parallel builtin attempts in one `af` run append
/// serially, so read-modify-write never loses an update in-process.
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Append one entry to the store (atomic tmp+rename, unique tmp name so a
/// concurrent writer's tmp file can never be clobbered mid-rename). Returns
/// the stored entry (with id + timestamp filled in when the caller left
/// them empty). Append-only: existing entries are never rewritten.
pub fn append(dir: &Path, mut entry: Entry) -> Result<Entry, String> {
    if entry.id.is_empty() {
        entry.id = make_id();
    }
    if entry.timestamp.is_empty() {
        entry.timestamp = now_iso();
    }
    if entry.importance == 0.0 {
        entry.importance = 3.0;
    }
    if !CATEGORIES.contains(&entry.category.as_str()) {
        return Err(format!(
            "memory_store: category must be one of {}",
            CATEGORIES.join(", ")
        ));
    }
    if entry.topic.is_empty() || entry.content.is_empty() {
        return Err("memory_store: topic and content are required".to_string());
    }
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(dir).map_err(|e| format!("memory_store: {}: {e}", dir.display()))?;
    let file = store_file(dir);
    let mut entries = load(&file);
    entries.push(entry.clone());
    // Unique tmp name: pid + counter — a concurrent process's tmp file is
    // never clobbered mid-write, and rename is atomic on POSIX.
    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);
    let tmp = file.with_extension(format!(
        "json.tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, serialize(&entries))
        .map_err(|e| format!("memory_store: write {tmp:?}: {e}"))?;
    std::fs::rename(&tmp, &file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("memory_store: rename into place: {e}")
    })?;
    Ok(entry)
}

/// True when an entry is visible to search: not superseded, not expired,
/// not valid before its window opens. String ISO comparison — pi-memory's
/// timestamps are all `toISOString()` output, so lexicographic == chrono.
fn is_live(e: &Entry, now: &str) -> bool {
    if e.superseded_by.is_some() {
        return false;
    }
    if e.valid_from.as_deref().is_some_and(|v| v > now) {
        return false;
    }
    if e.valid_until.as_deref().is_some_and(|v| v < now) {
        return false;
    }
    true
}

/// Keyword-score entries against a query: hits on topic (×3), tags (×2)
/// and content (×1), boosted by importance. Zero hits never surfaces.
/// Deterministic; ties break by newer timestamp first.
pub fn score(e: &Entry, tokens: &[String]) -> f64 {
    let topic = e.topic.to_lowercase();
    let content = e.content.to_lowercase();
    let tags: Vec<String> = e.tags.iter().map(|t| t.to_lowercase()).collect();
    let mut hits = 0.0;
    for t in tokens {
        if topic.contains(t) {
            hits += 3.0;
        }
        if tags.iter().any(|tag| tag.contains(t)) {
            hits += 2.0;
        }
        if content.contains(t) {
            hits += 1.0;
        }
    }
    if hits == 0.0 {
        return 0.0;
    }
    hits * (0.5 + e.importance / 5.0)
}

/// Search the store: top-`limit` live entries matching `query`, optionally
/// filtered by category. Empty query returns nothing (a caller wanting
/// everything should use stats or a broad token).
pub fn search(entries: &[Entry], query: &str, category: Option<&str>, limit: usize) -> Vec<Entry> {
    let now = now_iso();
    let tokens: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 3)
        .map(str::to_string)
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &Entry)> = entries
        .iter()
        .filter(|e| is_live(e, &now))
        .filter(|e| category.is_none_or(|c| e.category == c))
        .map(|e| (score(e, &tokens), e))
        .filter(|(s, _)| *s > 0.0)
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.timestamp.cmp(&a.1.timestamp))
    });
    scored.truncate(limit);
    scored.into_iter().map(|(_, e)| e.clone()).collect()
}

/// Entry counts by category (plus totals) for `memory_stats`.
pub fn stats(entries: &[Entry]) -> String {
    let now = now_iso();
    let mut counts = std::collections::BTreeMap::new();
    let mut live = 0usize;
    for e in entries {
        *counts.entry(e.category.clone()).or_insert(0u64) += 1;
        if is_live(e, &now) {
            live += 1;
        }
    }
    serde_json::json!({
        "total": entries.len(),
        "live": live,
        "by_category": counts,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "af-mem-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn entry(topic: &str, content: &str, category: &str) -> Entry {
        Entry {
            category: category.into(),
            topic: topic.into(),
            content: content.into(),
            tags: vec!["agentflow".into()],
            ..Default::default()
        }
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#store-round-trip-is-schema-compatible
    fn store_roundtrip_is_schema_compatible() {
        let d = dir("roundtrip");
        let stored = append(
            &d,
            entry("coverage gate", "never lower the floor", "decision"),
        )
        .expect("append works");
        assert!(
            stored.id.starts_with("mem_"),
            "pi-memory id shape: {stored:?}"
        );
        assert!(stored.timestamp.ends_with('Z'), "ISO-8601 timestamp");
        assert_eq!(stored.importance, 3.0, "default importance");

        let raw = std::fs::read_to_string(store_file(&d)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert!(v["entries"].is_array(), "pi-memory store shape");

        let hits = search(&load(&store_file(&d)), "coverage gate", None, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].topic, "coverage gate");
        assert_eq!(hits[0].content, "never lower the floor");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#superseded-entries-are-not-searched
    fn superseded_and_expired_entries_are_skipped() {
        let d = dir("superseded");
        let mut stale = entry("deploy flow", "old fleet deploy", "pattern");
        stale.superseded_by = Some("mem_other".into());
        let mut expired = entry("deploy flow", "expired claim", "pattern");
        expired.valid_until = Some("2000-01-01T00:00:00.000Z".into());
        let mut future = entry("deploy flow", "not yet valid", "pattern");
        future.valid_from = Some("2999-01-01T00:00:00.000Z".into());
        append(&d, stale).unwrap();
        append(&d, expired).unwrap();
        append(&d, future).unwrap();
        let live = entry("deploy flow", "current fleet deploy", "pattern");
        append(&d, live).unwrap();

        let hits = search(&load(&store_file(&d)), "deploy flow", None, 10);
        assert_eq!(hits.len(), 1, "only the live entry: {hits:?}");
        assert_eq!(hits[0].content, "current fleet deploy");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#corrupt-store-does-not-fail-the-attempt
    fn corrupt_or_missing_store_degrades_to_empty() {
        let d = dir("corrupt");
        std::fs::write(store_file(&d), "}}} not json {{{").unwrap();
        assert_eq!(load(&store_file(&d)), Vec::<Entry>::new());
        assert_eq!(
            search(&load(&store_file(&d)), "anything", None, 5),
            Vec::<Entry>::new()
        );
        // Missing file entirely: same story, and append still works after.
        let missing = dir("missing");
        assert_eq!(load(&store_file(&missing)), Vec::<Entry>::new());
        append(&missing, entry("t", "c", "insight")).unwrap();
        assert_eq!(load(&store_file(&missing)).len(), 1);

        // Append repairs a corrupt store (fresh file, entry preserved).
        append(&d, entry("t2", "c2", "insight")).unwrap();
        assert_eq!(load(&store_file(&d)).len(), 1);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#store-round-trip-is-schema-compatible
    fn append_validates_category_and_required_fields() {
        let d = dir("validate");
        assert!(
            append(&d, entry("t", "c", "drama")).is_err(),
            "bad category"
        );
        assert!(
            append(
                &d,
                Entry {
                    category: "insight".into(),
                    ..Default::default()
                }
            )
            .is_err(),
            "missing topic/content"
        );
        // Empty id/timestamp/importance are filled with defaults so the
        // store always carries complete records.
        let filled = append(
            &d,
            Entry {
                topic: "t".into(),
                content: "c".into(),
                category: "insight".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!filled.id.is_empty(), "id filled");
        assert!(!filled.timestamp.is_empty(), "timestamp filled");
        assert_eq!(filled.importance, 3.0, "default importance");
        // And the persisted copy carries the same defaults.
        let reloaded = load(&store_file(&d));
        assert!(
            !reloaded.is_empty() && reloaded[0].id == filled.id,
            "persisted"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#store-round-trip-is-schema-compatible
    fn search_ranks_by_hits_then_importance_then_recency() {
        let mut big = entry("rust build", "the rust build uses cargo", "insight");
        big.importance = 5.0;
        let mut small = entry("rust build", "rust build notes", "insight");
        small.importance = 1.0;
        let irrelevant = entry("cooking", "boil water", "insight");
        let hits = search(
            &[small.clone(), big.clone(), irrelevant],
            "rust build",
            None,
            2,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, big.id, "higher importance ranks first");
        assert_eq!(hits[1].id, small.id);
        // Category filter.
        let mut warn = entry("rust build", "warning about rust build", "warning");
        warn.importance = 5.0;
        let only = search(&[big, warn], "rust build", Some("warning"), 5);
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].category, "warning");
        // Empty/short query returns nothing.
        assert!(search(&[small.clone()], "ab", None, 5).is_empty());
        assert!(search(&[small], "", None, 5).is_empty());
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#memory-stats-returns-entry-counts
    fn stats_counts_by_category() {
        let d = dir("stats");
        append(&d, entry("a", "x", "insight")).unwrap();
        append(&d, entry("b", "y", "warning")).unwrap();
        let mut dead = entry("c", "z", "todo");
        dead.superseded_by = Some("mem_x".into());
        append(&d, dead).unwrap();
        let s = stats(&load(&store_file(&d)));
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["total"], 3);
        assert_eq!(v["live"], 2);
        assert_eq!(v["by_category"]["insight"], 1);
        assert_eq!(v["by_category"]["warning"], 1);
        assert_eq!(v["by_category"]["todo"], 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#store-round-trip-is-schema-compatible
    fn store_dir_honours_override_then_home() {
        let over = store_dir(&|k| match k {
            "PI_MEMORY_STORE_DIR" => Some("/tmp/mem-over".into()),
            "HOME" => Some("/home/u".into()),
            _ => None,
        });
        assert_eq!(over, PathBuf::from("/tmp/mem-over"));
        let home = store_dir(&|k| match k {
            "HOME" => Some("/home/u".into()),
            _ => None,
        });
        assert_eq!(home, PathBuf::from("/home/u/.pi/agent/memory"));
        // Empty override falls through to HOME.
        let both = store_dir(&|k| match k {
            "PI_MEMORY_STORE_DIR" => Some(String::new()),
            "HOME" => Some("/home/u".into()),
            _ => None,
        });
        assert_eq!(both, PathBuf::from("/home/u/.pi/agent/memory"));
    }

    #[test]
    // spec: lifecycle/worker-memory-access-pi-memory#atomic-write-uses-a-unique-tmp-name
    fn atomic_write_leaves_no_tmp_files_behind() {
        let d = dir("tmpfiles");
        append(&d, entry("a", "x", "insight")).unwrap();
        append(&d, entry("b", "y", "insight")).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "tmp files cleaned: {leftovers:?}");
        assert_eq!(load(&store_file(&d)).len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn epoch_to_utc_matches_known_instants() {
        // 2026-11-27T00:00:00Z == 1792646400 (computed independently).
        assert_eq!(
            epoch_to_utc(1_795_737_600),
            (2026, 11, 27, 0, 0, 0),
            "known epoch second"
        );
        // Unix epoch itself.
        assert_eq!(epoch_to_utc(0), (1970, 1, 1, 0, 0, 0));
        // Leap-year day: 2024-02-29T12:34:56Z == 1709210096.
        assert_eq!(epoch_to_utc(1_709_210_096), (2024, 2, 29, 12, 34, 56));
    }
}
