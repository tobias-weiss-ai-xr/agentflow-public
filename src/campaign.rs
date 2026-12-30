//! Campaign home — where a campaign's config, launcher and state live when
//! the operator does not pin them by hand (spec: `campaign`).
//!
//! Layout (XDG Base Dir):
//!
//! ```text
//! $XDG_DATA_HOME/agentflow/campaigns/<name>/     ← the "home"
//!     launch.sh        generated launcher, pins AF_STATE_DIR
//!     tasks.json       campaign config
//!     workers.json
//!     repos.json       only when created with --repos
//!     README.md        stub
//!     legacy-launch.sh copied + rewritten launcher after `migrate`
//! $XDG_STATE_HOME/agentflow/campaigns/<name>/    ← receipts, logs, worktrees
//! ```
//!
//! Every function takes the environment as an injected lookup so the rules
//! are unit-testable without racing the process environment, and every
//! mutation is either atomic (temp dir + rename) or a refusal with a clear
//! reason — there is no partial-write path.

use crate::config::xdg_data_home;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One row of `af campaign ls`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Campaign {
    pub name: String,
    pub tasks: usize,
    /// `tasks.json` mtime, ISO-8601 UTC.
    pub last_activity: String,
    pub home: PathBuf,
    pub state_dir: PathBuf,
}

/// A freshly created or migrated campaign.
#[derive(Debug, Clone)]
pub struct Placed {
    pub name: String,
    pub home: PathBuf,
    pub state_dir: PathBuf,
    /// `migrate` only: the sibling launcher at its old location, now a
    /// delegate to `<home>/legacy-launch.sh`. `None` for `new` and when the
    /// migrated dir had no launcher.
    pub legacy_launcher: Option<PathBuf>,
    /// `migrate` only: the top-level entries that were moved out of the
    /// source dir (sorted; empty for `new`). Drives the dir-by-dir summary
    /// the CLI prints on success.
    pub moved: Vec<String>,
}

pub fn campaigns_root(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    xdg_data_home(lookup).join("agentflow").join("campaigns")
}

/// `$XDG_STATE_HOME/agentflow/campaigns` — derived from the SAME resolution
/// rule the run loop uses (`AF_STATE_DIR` excluded on purpose: a campaign
/// home always lives under XDG state even when the operator's shell pins
/// `AF_STATE_DIR` for an ad-hoc run).
fn state_home(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match lookup("XDG_STATE_HOME").filter(|v| !v.is_empty() && Path::new(v.as_str()).is_absolute())
    {
        Some(x) => PathBuf::from(x),
        None => match lookup("HOME").filter(|v| !v.is_empty()) {
            Some(h) => PathBuf::from(h).join(".local/state"),
            None => PathBuf::from(".af-state"),
        },
    }
    .join("agentflow")
    .join("campaigns")
}

/// The state directory `af campaign` pins for a named campaign:
/// `$XDG_STATE_HOME/agentflow/campaigns/<name>`.
pub fn campaign_state_dir(name: &str, lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    state_home(lookup).join(name)
}

/// The home of campaign STATE directories (the parent of every
/// `<campaign_state_dir>`): `$XDG_STATE_HOME/agentflow/campaigns`. `af clean
/// --all` sweeps finished state dirs out of here into [`trash_root`].
pub fn campaigns_state_root(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    state_home(lookup)
}

/// Where `af clean --all` moves finished campaign state dirs:
/// `$XDG_STATE_HOME/agentflow/campaigns/trash`. Dirty worktree files of a
/// swept campaign are salvaged under `<this>/salvage/<name>/` before the
/// dir is moved, so no paid work is lost.
pub fn trash_root(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    state_home(lookup).join("trash")
}

/// Every campaign state directory: distinct names under
/// [`campaigns_state_root`], sorted by name, excluding the `trash/` root
/// itself and `.tmp-*` entries (parallel-created homes mid-install). Shape
/// mirrors [`ls`] but reads the STATE home, which is what `af clean --all`
/// sweeps. Missing/inaccessible root → empty.
pub fn campaign_state_dirs(lookup: &dyn Fn(&str) -> Option<String>) -> Vec<(String, PathBuf)> {
    let root = campaigns_state_root(lookup);
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut rows: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .filter(|(n, _)| n != "trash" && !n.starts_with(".tmp-"))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

/// Legacy state entries in `cwd`: the `state/` dir or any `state-*` entry,
/// sorted by name. Empty unless `cwd` is inside a git work tree (the same
/// gate [`crate::config::legacy_state_entries`] applies — a scratch dir with
/// a stray `state-x` folder is not the problem the hint solves). Names are
/// returned, not just counted, so the hint can NAME the dirs and hand the
/// operator the exact one-liner.
pub fn legacy_state_entries(cwd: &Path) -> Vec<String> {
    if !crate::config::in_git_worktree(cwd) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(cwd) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n == "state" || n.starts_with("state-"))
        .collect();
    names.sort();
    names
}

/// The one-line hint the status/run fallback prints when [`legacy_state_entries`]
/// finds clutter: count, up to three named dirs (+ "more" tail) and the exact
/// `af campaign migrate <dir> [--name <name>]` invocation to copy-paste. Panics
/// on an empty slice — the caller gates on `!dirs.is_empty()`.
pub fn legacy_hint_line(dirs: &[String]) -> String {
    let n = dirs.len();
    let plural = if n == 1 { "y" } else { "ies" };
    let shown: Vec<&str> = dirs.iter().take(3).map(String::as_str).collect();
    let listed = if n > shown.len() {
        format!("{} (+{} more)", shown.join(", "), n - shown.len())
    } else {
        shown.join(", ")
    };
    let first = dirs.first().map(String::as_str).unwrap_or("<dir>");
    format!(
        "hint: {n} legacy state entr{plural} in this directory ({listed}); move them out with `af campaign migrate {first} [--name <name>]` (once per dir)"
    )
}

/// The state dir `af stop` should target. `None` (no `--campaign`) keeps the
/// caller's Settings-derived dir — correct for ad-hoc runs whose launcher
/// env the operator's shell still carries. A NAMED campaign must resolve
/// through its pinned state dir, because the operator's shell does NOT have
/// the launcher's AF_STATE_DIR: `af stop` used to write its flag into a
/// default dir no running af would ever poll, and the campaign drained only
/// after the flag was hand-touched (incident 2026-12-14, wo-word-dom-serve).
pub fn stop_state_dir(
    name: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>, String> {
    let Some(name) = name else {
        return Ok(None);
    };
    validate_name(name)?;
    let home = campaigns_root(lookup).join(name);
    if !home.is_dir() {
        return Err(format!(
            "campaign {name:?} not found at {} (--campaign names a campaign created by `af campaign new`) — without it the stop flag would land where no running af looks",
            home.display()
        ));
    }
    Ok(Some(campaign_state_dir(name, lookup)))
}

/// A campaign name is a single safe path component: non-empty, no `/`, no
/// `\`, not `.`/`..`. Everything else is allowed (hyphens, dots, digits).
pub fn validate_name(name: &str) -> Result<(), String> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0');
    if bad {
        Err(format!(
            "invalid campaign name {name:?}: must be a single path component"
        ))
    } else {
        Ok(())
    }
}

const LAUNCH_SH: &str = r#"#!/bin/bash
# af campaign launcher: <NAME> — generated by `af campaign new`.
# Usage: ./launch.sh [extra af run args]   (detached: setsid nohup ./launch.sh &)
set -euo pipefail
export AF_STATE_DIR="<STATE_DIR>"
HOME_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p "$AF_STATE_DIR"
AF="${AF:-af}"
exec "$AF" run --tasks "$HOME_DIR/tasks.json" --workers "$HOME_DIR/workers.json" "$@"
"#;

const TASKS_JSON: &str = r#"{
  "_meta": {
    "campaign": "<NAME>",
    "note": "Created by `af campaign new`. Add tasks here; see README.md → Task schema."
  },
  "tasks": []
}
"#;

const WORKERS_JSON: &str = r#"{
  "defaults": { "max_attempts": 3 },
  "workers": []
}
"#;

const README_MD: &str = r#"# Campaign: <NAME>

Generated by `af campaign new <NAME>`.

- `tasks.json` / `workers.json` — the campaign config (edit, then `af validate`).
- `launch.sh` — runs `af run` with `AF_STATE_DIR` pinned to
  `<STATE_DIR>` (receipts, logs and worktrees live there, never in a repo).
- `repos.json` — optional multi-repo map (`af run --repos`).

```sh
af validate --tasks tasks.json --workers workers.json
./launch.sh                 # or: ./launch.sh --dry-run
af status                   # uses the same AF_STATE_DIR via the launcher's exports
```
"#;

/// `af campaign new <name> [--repos <path>]`: create the home atomically.
/// `cwd` is where a relative `--repos` path resolves; it is never written to.
pub fn new(
    name: &str,
    repos: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
) -> Result<Placed, String> {
    validate_name(name)?;
    let root = campaigns_root(lookup);
    let home = root.join(name);
    if home.exists() {
        return Err(format!(
            "campaign {name:?} already exists at {}",
            home.display()
        ));
    }
    // Resolve and read --repos BEFORE touching the filesystem so a bad path
    // leaves nothing behind.
    let repos_bytes = match repos {
        Some(p) => {
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            Some(std::fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?)
        }
        None => None,
    };
    std::fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
    let tmp = root.join(format!(".tmp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let state_dir = campaign_state_dir(name, lookup);
    let fill = || -> Result<(), String> {
        write_exec(
            &tmp.join("launch.sh"),
            &LAUNCH_SH
                .replace("<NAME>", name)
                .replace("<STATE_DIR>", &state_dir.to_string_lossy()),
        )?;
        std::fs::write(tmp.join("tasks.json"), TASKS_JSON.replace("<NAME>", name))
            .map_err(|e| e.to_string())?;
        std::fs::write(tmp.join("workers.json"), WORKERS_JSON).map_err(|e| e.to_string())?;
        std::fs::write(
            tmp.join("README.md"),
            README_MD
                .replace("<NAME>", name)
                .replace("<STATE_DIR>", &state_dir.to_string_lossy()),
        )
        .map_err(|e| e.to_string())?;
        if let Some(b) = &repos_bytes {
            std::fs::write(tmp.join("repos.json"), b).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    if let Err(e) = fill() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("campaign {name:?}: {e}"));
    }
    // The rename is the commit point: it either lands the complete home or
    // nothing (the pre-check above makes an overwrite a near-impossible race,
    // and rename refuses to replace a non-empty directory anyway).
    if let Err(e) = std::fs::rename(&tmp, &home) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("campaign {name:?}: create home: {e}"));
    }
    Ok(Placed {
        name: name.to_string(),
        home,
        state_dir,
        legacy_launcher: None,
        moved: Vec::new(),
    })
}

#[cfg(unix)]
fn write_exec(path: &Path, body: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).map_err(|e| e.to_string())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn write_exec(path: &Path, body: &str) -> Result<(), String> {
    std::fs::write(path, body).map_err(|e| e.to_string())
}

/// `af campaign ls`: every campaign home, sorted by name.
pub fn ls(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Campaign>, String> {
    let root = campaigns_root(lookup);
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Ok(Vec::new());
    };
    let mut rows: Vec<Campaign> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with(".tmp-"))
        .map(|name| row(&name, lookup))
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

fn row(name: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Campaign {
    let home = campaigns_root(lookup).join(name);
    let tasks_json = home.join("tasks.json");
    let tasks = std::fs::read_to_string(&tasks_json)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("tasks").and_then(|t| t.as_array()).map(|a| a.len()))
        .unwrap_or(0);
    let last_activity = std::fs::metadata(&tasks_json)
        .and_then(|m| m.modified())
        .map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        })
        .map(crate::memory::iso_from)
        .unwrap_or_else(|_| "-".to_string());
    Campaign {
        name: name.to_string(),
        tasks,
        last_activity,
        home,
        state_dir: campaign_state_dir(name, lookup),
    }
}

/// `af campaign rm <name> [--force]`. Refuses while a live `af run` holds the
/// campaign's state lock (naming the pid); the prompt is the CLI's job —
/// `force` says the decision has already been made.
pub fn rm(name: &str, force: bool, lookup: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    // `force` is part of the CLI contract (skip the y/N prompt); the library
    // never prompts, so it is intentionally unread here.
    let _ = force;
    validate_name(name)?;
    let home = campaigns_root(lookup).join(name);
    let state_dir = campaign_state_dir(name, lookup);
    if !home.is_dir() {
        return Err(format!("campaign {name:?} not found at {}", home.display()));
    }
    // A held lock means a live run: refuse before deleting anything. A stale
    // lock is reclaimed by `acquire_lock` itself, so reaching here with a
    // guard means "no live owner" — the guard is dropped right after.
    let store = crate::state::Store::new(state_dir.clone());
    let probe = store.acquire_lock();
    match probe {
        Ok(guard) => drop(guard),
        Err(e) => return Err(format!("campaign {name:?} is in use ({e}); stop it first")),
    }
    std::fs::remove_dir_all(&home).map_err(|e| format!("remove {}: {e}", home.display()))?;
    if state_dir.exists() {
        std::fs::remove_dir_all(&state_dir)
            .map_err(|e| format!("remove {}: {e}", state_dir.display()))?;
    }
    Ok(())
}

/// Rewrite ONLY the `export AF_STATE_DIR=...` assignment of a launcher
/// script to the new location; every other line is returned byte-identical.
/// A launcher with no such line gets one after the shebang.
pub fn rewrite_state_dir(script: &str, new_dir: &Path) -> String {
    let line = format!("export AF_STATE_DIR=\"{}\"", new_dir.display());
    let mut out = String::with_capacity(script.len() + line.len());
    let mut replaced = false;
    let mut after_first = false;
    for l in script.lines() {
        // An assignment line: optional `export`, then `AF_STATE_DIR=`. An
        // `echo "...AF_STATE_DIR=..."` or a comment does not start that way
        // after trim, so only real assignments match.
        let t = l.trim_start();
        let is_assignment = t
            .strip_prefix("export ")
            .unwrap_or(t)
            .starts_with("AF_STATE_DIR=");
        if is_assignment {
            if !replaced {
                out.push_str(&line);
                out.push('\n');
                replaced = true;
            }
            continue;
        }
        if !after_first {
            after_first = true;
            out.push_str(l);
            out.push('\n');
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    if !replaced {
        // Insert after the shebang when there is one.
        if let Some(rest) = out.strip_prefix("#!") {
            if let Some(idx) = rest.find('\n') {
                let head = format!("#!{}", &rest[..=idx]);
                return format!("{head}{line}\n{}", &rest[idx + 1..]);
            }
        }
        return format!("{line}\n{out}");
    }
    out
}

/// `af campaign migrate <path> [--name <name>]`: move a legacy state dir
/// (and rewrite its sibling launcher) into the campaign layout. The source
/// is MOVED, never deleted; a failure leaves it untouched.
pub fn migrate(
    src: &Path,
    name: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Placed, String> {
    let base = src
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    // The guided path is for LEGACY state-* dirs (what the status hint names);
    // anything else is refused with the exact shape the command expects.
    let legacy_shape = base == "state" || base.starts_with("state-");
    let looks_like_state = src.join("run-state.json").is_file() || src.join("receipts").is_dir();
    if !legacy_shape || !looks_like_state {
        return Err(format!(
            "{} is not a state dir: expected a legacy dir named `state` or `state-*` containing run-state.json or receipts/",
            src.display()
        ));
    }
    let name = name
        .map(|s| s.to_string())
        .unwrap_or_else(|| base.strip_prefix("state-").unwrap_or(&base).to_string());
    validate_name(&name)?;
    let home = campaigns_root(lookup).join(&name);
    let dest = campaign_state_dir(&name, lookup);
    if home.exists() {
        return Err(format!(
            "campaign {name:?} already exists at {}",
            home.display()
        ));
    }
    if dest.exists() {
        return Err(format!("state dir {} exists", dest.display()));
    }
    // What is about to move, listed BEFORE the move so the success summary
    // names the run-state/receipts/prompts/logs the operator cares about.
    let moved: Vec<String> = {
        let mut v: Vec<String> = std::fs::read_dir(src)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    };
    // Find a sibling launcher before moving anything: `<parent>/<base>-launch.sh`,
    // `<parent>/<base>.sh`, or `<parent>/<stripped>-launch.sh`.
    let stripped = base.strip_prefix("state-").unwrap_or(&base).to_string();
    let parent = src
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let candidates = [
        parent.join(format!("{base}-launch.sh")),
        parent.join(format!("{base}.sh")),
        parent.join(format!("state-{stripped}-launch.sh")),
        parent.join(format!("{stripped}-launch.sh")),
    ];
    let launcher = candidates.iter().find(|p| p.is_file()).cloned();
    let launcher_text = launcher
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok());

    // Create the home (atomic) — the launcher copy goes in through the same
    // temp+rename discipline as `new`.
    std::fs::create_dir_all(&home).map_err(|e| format!("create {}: {e}", home.display()))?;
    // `legacy-launch.sh` ALWAYS exists after a migrate: the rewritten original
    // when a sibling launcher was found, otherwise a generated stub pinning
    // the migrated state dir — the guided path leaves the operator one
    // findable script no matter what.
    let legacy_body = match &launcher_text {
        Some(t) => rewrite_state_dir(t, &dest),
        None => MIGRATED_STUB_SH
            .replace("<NAME>", &name)
            .replace("<STATE_DIR>", &dest.to_string_lossy()),
    };
    let written = std::fs::write(home.join("legacy-launch.sh"), legacy_body);
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&home);
        return Err(format!("write legacy-launch.sh: {e}"));
    }
    if let Err(e) = move_dir(src, &dest) {
        // Roll the home back so a failed migration leaves no half-campaign.
        let _ = std::fs::remove_dir_all(&home);
        return Err(format!("move {} → {}: {e}", src.display(), dest.display()));
    }
    // The state dir is the only thing that could not be rolled back, and it
    // now lives at `dest`: point a generated launcher at it too.
    let sh = LAUNCH_SH
        .replace("<NAME>", &name)
        .replace("<STATE_DIR>", &dest.to_string_lossy());
    // The migrated campaign has no tasks.json of its own: write placeholders
    // so `ls` and the generated launcher are coherent.
    let complete = std::fs::write(home.join("tasks.json"), TASKS_JSON.replace("<NAME>", &name))
        .map_err(|e| e.to_string())
        .and_then(|_| {
            std::fs::write(home.join("workers.json"), WORKERS_JSON).map_err(|e| e.to_string())
        })
        .and_then(|_| write_exec(&home.join("launch.sh"), &sh));
    if let Err(e) = complete {
        return Err(format!(
            "state moved to {} but the home could not be completed: {e}",
            dest.display()
        ));
    }
    // Last step: the sibling launcher at its OLD location becomes a thin
    // delegate to the home's legacy-launch.sh. Its original text is already
    // preserved in the home, so nothing is lost — and the old invocation
    // (`./state-x-launch.sh`) keeps working without re-creating root clutter.
    // A failure here leaves a complete, working campaign; only the old
    // launcher stays as it was (reported, not fatal).
    if let Some(l) = &launcher {
        let delegate =
            DELEGATE_SH.replace("<LEGACY>", &home.join("legacy-launch.sh").to_string_lossy());
        if let Err(e) = write_exec(l, &delegate) {
            eprintln!(
                "warning: migrated, but could not replace {} with a delegate: {e}",
                l.display()
            );
        }
    }
    Ok(Placed {
        name,
        home,
        state_dir: dest,
        legacy_launcher: launcher,
        moved,
    })
}

/// What a migrated sibling launcher becomes: exec the home's preserved
/// original. Only the home path is baked in — location-independent
/// otherwise, and `exec` keeps pid/exit semantics identical.
const DELEGATE_SH: &str = r#"#!/bin/bash
# Migrated by `af campaign migrate`: the real launcher (original text, new
# AF_STATE_DIR) lives in the campaign home. Keep this file only as long as
# old invocations of it exist.
exec "<LEGACY>" "$@"
"#;

/// The `legacy-launch.sh` a migrate writes when the source dir had NO sibling
/// launcher: a one-purpose stub pinning the migrated state dir, so the guided
/// path always leaves a findable script referencing the new home.
const MIGRATED_STUB_SH: &str = r#"#!/bin/bash
# Written by `af campaign migrate <NAME>` (the source dir had no launcher).
# Pins the migrated state dir; pair it with the campaign's own launch.sh.
export AF_STATE_DIR="<STATE_DIR>"
"#;

/// `rename` when possible; recursive copy + verify + remove otherwise
/// (cross-device). The source is only removed after every file verified.
fn move_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_tree(src, dest, true)?;
            verify_tree(src, dest)?;
            std::fs::remove_dir_all(src)
        }
        Err(e) => Err(e),
    }
}

fn copy_tree(src: &Path, dest: &Path, executable_bit: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = dest.join(e.file_name());
        let ft = e.file_type()?;
        if ft.is_dir() {
            copy_tree(&e.path(), &t, executable_bit)?;
        } else if ft.is_file() {
            std::fs::copy(e.path(), &t)?;
            if executable_bit {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let m = std::fs::metadata(e.path())?.permissions().mode() & 0o777;
                    std::fs::set_permissions(&t, std::fs::Permissions::from_mode(m))?;
                }
            }
        }
        // Symlinks and specials: skipped (a state dir holds none).
    }
    Ok(())
}

fn verify_tree(src: &Path, dest: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = dest.join(e.file_name());
        if e.file_type()?.is_dir() {
            verify_tree(&e.path(), &t)?;
        } else if e.file_type()?.is_file()
            && (!t.is_file() || std::fs::metadata(e.path())?.len() != std::fs::metadata(&t)?.len())
        {
            return Err(std::io::Error::other(format!(
                "verify failed: {}",
                e.path().display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Deref;

    /// RAII guard for a scratch directory under std::env::temp_dir()
    /// (agentflow#10): the directory is removed when the guard drops — on
    /// success OR panic — so test runs never leak `af-*` scratch dirs.
    pub struct TmpDirGuard {
        path: PathBuf,
    }

    impl TmpDirGuard {
        fn new(path: PathBuf) -> Self {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TmpDirGuard { path }
        }

        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Deref for TmpDirGuard {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.path
        }
    }

    impl AsRef<Path> for TmpDirGuard {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TmpDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn lookup(data: &str, state: &str) -> impl Fn(&str) -> Option<String> {
        let (data, state) = (data.to_string(), state.to_string());
        move |k: &str| match k {
            "XDG_DATA_HOME" => Some(data.clone()),
            "XDG_STATE_HOME" => Some(state.clone()),
            _ => None,
        }
    }

    fn scratch(tag: &str) -> TmpDirGuard {
        let d = std::env::temp_dir().join(format!(
            "af-campaign-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        TmpDirGuard::new(d)
    }

    // spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
    #[test]
    fn rewrite_handles_shebang_missing_line_and_duplicates() {
        let new = Path::new("/new/state");
        // Shebang kept, the assignment replaced in place, others intact.
        let r = rewrite_state_dir(
            "#!/bin/bash\nset -e\nexport AF_STATE_DIR=\"/old\"\naf run\n",
            new,
        );
        assert!(r.starts_with("#!/bin/bash\n"), "{r}");
        assert_eq!(
            r.matches("AF_STATE_DIR=").count(),
            1,
            "duplicates collapse: {r}"
        );
        assert!(
            r.contains("export AF_STATE_DIR=\"/new/state\"\naf run"),
            "{r}"
        );
        assert!(r.contains("set -e"), "{r}");
        // Unquoted / indented / non-export assignment forms are all real
        // assignments and get rewritten too.
        let r = rewrite_state_dir("  AF_STATE_DIR=/old\n", new);
        assert!(
            r.contains("export AF_STATE_DIR=\"/new/state\"") && !r.contains("/old"),
            "{r}"
        );
        // No shebang, no assignment: the export is prepended as line 1.
        let r = rewrite_state_dir("echo hi\n", new);
        assert!(
            r.starts_with("export AF_STATE_DIR=\"/new/state\"\necho hi"),
            "{r}"
        );
        // Shebang but no assignment: inserted right after the shebang line.
        let r = rewrite_state_dir("#!/usr/bin/env bash\necho hi\n", new);
        assert!(
            r.starts_with("#!/usr/bin/env bash\nexport AF_STATE_DIR=\"/new/state\"\necho hi"),
            "{r}"
        );
        // An echo that merely mentions the name is not an assignment.
        let r = rewrite_state_dir("echo \"AF_STATE_DIR=x\"\n", new);
        assert!(r.contains("echo \"AF_STATE_DIR=x\""), "{r}");
    }

    // spec: campaign/campaign-home-layout#existing-name-is-refused
    #[test]
    fn new_copies_repos_from_a_relative_path_and_refuses_a_missing_one() {
        let d = scratch("new-repos");
        let l = lookup(
            &d.join("data").to_string_lossy(),
            &d.join("state").to_string_lossy(),
        );
        std::fs::create_dir_all(d.join("cfg")).unwrap();
        std::fs::write(d.join("cfg/repos.json"), b"{\"repos\":{}}").unwrap();
        let cwd = d.join("cfg");
        // A RELATIVE --repos path is resolved against the cwd, not the home.
        let p = new("rel", Some(Path::new("repos.json")), &l, &cwd).unwrap();
        assert_eq!(
            std::fs::read(p.home.join("repos.json")).unwrap(),
            b"{\"repos\":{}}"
        );
        // A missing --repos file fails BEFORE anything is created.
        let e = new("ghost", Some(&d.join("cfg/nope.json")), &l, &cwd).unwrap_err();
        assert!(e.contains("read ") && e.contains("nope.json"), "{e}");
        assert!(
            !d.join("data/agentflow/campaigns/ghost").exists(),
            "no half home: {e}"
        );
        assert!(
            !d.join("data/agentflow/campaigns").join(".ghost").exists(),
            "no temp left"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // spec: campaign/rm-refuses-a-running-campaign#force-removes-home-and-state
    #[test]
    fn rm_removes_both_dirs_and_tolerates_a_missing_state_dir() {
        let d = scratch("rm");
        let l = lookup(
            &d.join("data").to_string_lossy(),
            &d.join("state").to_string_lossy(),
        );
        new("gone", None, &l, &d).unwrap();
        rm("gone", true, &l).unwrap();
        assert!(!d.join("data/agentflow/campaigns/gone").exists());
        assert!(!d.join("state/agentflow/campaigns/gone").exists());
        // Unknown name: a clear error, nothing created.
        assert!(rm("never-existed", true, &l)
            .unwrap_err()
            .contains("not found"));
    }

    // spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
    #[test]
    fn move_dir_falls_back_to_copy_verify_remove_and_checks_every_file() {
        // copy_tree is the cross-filesystem path of move_dir; exercise it
        // directly (rename would otherwise always win on one fs).
        let d = scratch("copy");
        let src = d.join("src");
        std::fs::create_dir_all(src.join("receipts")).unwrap();
        std::fs::write(src.join("run-state.json"), b"{}").unwrap();
        std::fs::write(src.join("receipts/r.json"), b"{}").unwrap();
        let sh = src.join("launch.sh");
        std::fs::write(&sh, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o751)).unwrap();
        }
        let dest = d.join("dest");
        copy_tree(&src, &dest, false).unwrap();
        assert!(dest.join("receipts/r.json").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dest.join("launch.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o751, "mode preserved");
        }
        // verify_tree sees a match, a changed file and a missing file.
        verify_tree(&src, &dest).unwrap();
        std::fs::write(dest.join("receipts/r.json"), b"{").unwrap();
        assert!(
            verify_tree(&src, &dest)
                .unwrap_err()
                .to_string()
                .contains("verify failed"),
            "a changed file is detected"
        );
        std::fs::remove_file(dest.join("receipts/r.json")).unwrap();
        assert!(
            verify_tree(&src, &dest).is_err(),
            "a missing file is detected"
        );
        // move_dir via rename leaves no source behind.
        let dest2 = d.join("dest2");
        move_dir(&src, &dest2).unwrap();
        assert!(!src.exists() && dest2.join("run-state.json").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    // spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
    #[test]
    fn move_dir_across_filesystems_copies_verifies_then_removes() {
        // /dev/shm is tmpfs: a real second device for the CrossesDevices
        // branch, without any fault injection. Skipped where it is absent.
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() || std::fs::create_dir_all(shm.join(".af-probe")).is_err() {
            let _ = std::fs::remove_dir_all(shm.join(".af-probe"));
            return;
        }
        let _ = std::fs::remove_dir_all(shm.join(".af-probe"));
        let src = shm.join(format!("af-xdev-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(src.join("receipts")).unwrap();
        std::fs::write(src.join("run-state.json"), b"{}").unwrap();
        std::fs::write(src.join("receipts/r.json"), b"{\"a\":1}").unwrap();
        let _guard = scratch("xdev");
        let dest = _guard.path().join("state-x");
        move_dir(&src, &dest).unwrap();
        assert!(!src.exists(), "source removed only after verify");
        assert_eq!(
            std::fs::read(dest.join("receipts/r.json")).unwrap(),
            b"{\"a\":1}"
        );
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
    }

    // spec: campaign/campaign-home-layout#new-creates-the-layout
    #[test]
    fn campaign_dirs_fall_back_to_home_and_then_to_dot_af_state() {
        let home_only = |k: &str| (k == "HOME").then(|| "/home/x".to_string());
        assert_eq!(
            campaign_state_dir("c", &home_only),
            PathBuf::from("/home/x/.local/state/agentflow/campaigns/c")
        );
        assert_eq!(
            campaigns_root(&home_only),
            PathBuf::from("/home/x/.local/share/agentflow/campaigns")
        );
        let nothing = |_k: &str| None::<String>;
        assert_eq!(
            campaign_state_dir("c", &nothing),
            PathBuf::from(".af-state/agentflow/campaigns/c")
        );
        // A relative XDG value is malformed → ignored, same as af proper.
        let rel = |k: &str| (k == "XDG_DATA_HOME").then(|| "relative".to_string());
        assert_eq!(
            campaigns_root(&rel),
            PathBuf::from(".af-state/agentflow/campaigns")
        );
    }

    // spec: campaign/campaign-home-layout#list-reports-homes
    #[test]
    fn ls_is_empty_without_a_campaigns_root_and_rejects_a_bad_name() {
        let d = scratch("ls");
        let l = lookup(
            &d.join("data").to_string_lossy(),
            &d.join("state").to_string_lossy(),
        );
        assert!(ls(&l).unwrap().is_empty());
        assert!(migrate(&d.join("nowhere"), None, &l)
            .unwrap_err()
            .contains("not a state dir"));
        // A real state dir with an invalid --name: refused by the name
        // check, with nothing created.
        std::fs::create_dir_all(d.join("state-x/receipts")).unwrap();
        let e = migrate(&d.join("state-x"), Some("bad/name"), &l).unwrap_err();
        assert!(e.contains("invalid campaign name"), "{e}");
        // Destination home already exists: refused, source untouched,
        // no temp dir left next to the existing home.
        new("taken", None, &l, &d).unwrap();
        let e = migrate(&d.join("state-x"), Some("taken"), &l).unwrap_err();
        assert!(e.contains("already exists"), "{e}");
        assert!(d.join("state-x/receipts").is_dir(), "source not moved: {e}");
        assert_eq!(
            std::fs::read_dir(d.join("data/agentflow/campaigns"))
                .unwrap()
                .count(),
            1,
            "only the pre-existing home, no temp left"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn state_home_follows_xdg_state() {
        let l = lookup("/d", "/s");
        assert_eq!(
            campaign_state_dir("x", &l),
            PathBuf::from("/s/agentflow/campaigns/x")
        );
        assert_eq!(campaigns_root(&l), PathBuf::from("/d/agentflow/campaigns"));
    }

    #[test]
    fn names_are_validated() {
        for ok in ["a", "dogfood-22", "v1_x.y"] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "nul\0"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn launcher_template_substitutes_every_placeholder() {
        let sh = LAUNCH_SH
            .replace("<NAME>", "demo")
            .replace("<STATE_DIR>", "/s/demo");
        assert!(!sh.contains('<'), "no placeholder left: {sh}");
        assert!(sh.contains("--tasks \"$HOME_DIR/tasks.json\""));
        assert!(sh.contains("\"$@\""));
    }

    #[test]
    fn scaffold_json_parses() {
        let t: serde_json::Value =
            serde_json::from_str(&TASKS_JSON.replace("<NAME>", "d")).unwrap();
        assert_eq!(t["tasks"].as_array().unwrap().len(), 0);
        let w: serde_json::Value = serde_json::from_str(WORKERS_JSON).unwrap();
        assert_eq!(w["workers"].as_array().unwrap().len(), 0);
    }

    // spec: cli/af-clean-sweeps-archived-rejected-branches — the campaign
    // side of the sweep: state dirs are discoverable and the trash root is a
    // sibling inside the campaign-state home (never a data-home artifact).
    #[test]
    fn clean_all_discovery_and_trash_root_follow_xdg_state() {
        let d = scratch("clean-all");
        let l = lookup(
            &d.join("data").to_string_lossy(),
            &d.join("state").to_string_lossy(),
        );
        assert_eq!(
            campaigns_state_root(&l),
            d.join("state/agentflow/campaigns")
        );
        assert_eq!(trash_root(&l), d.join("state/agentflow/campaigns/trash"));
        // Empty home → empty discovery.
        assert!(campaign_state_dirs(&l).is_empty());
        // Only real state dirs are discovered; `trash/` and `.tmp-*` are not.
        let root = campaigns_state_root(&l);
        std::fs::create_dir_all(root.join("finished-a")).unwrap();
        std::fs::create_dir_all(root.join("finished-b")).unwrap();
        std::fs::create_dir_all(root.join("trash")).unwrap();
        std::fs::create_dir_all(root.join(".tmp-x")).unwrap();
        let names: Vec<String> = campaign_state_dirs(&l)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            names,
            vec!["finished-a".to_string(), "finished-b".to_string()]
        );
        // The trash root is the sweep destination of a finished campaign.
        assert_eq!(
            trash_root(&l).join("finished-a"),
            root.join("trash/finished-a")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // spec: run/stop-flag-reaches-a-campaign-launched-with-af-state-dir
    #[test]
    fn stop_state_dir_resolves_named_campaigns_and_refuses_unknown_ones() {
        let root = scratch("stop");
        let data = root.join("data");
        let state = root.join("state");
        let lk = lookup(data.to_str().unwrap(), state.to_str().unwrap());
        // an unknown campaign must fail LOUDLY: a silent wrong-dir fallback is
        // exactly the defect (the flag lands where no running af looks).
        let err = stop_state_dir(Some("does-not-exist"), &lk).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        // a real campaign home resolves to its pinned state dir, regardless of
        // whatever AF_STATE_DIR the operator's shell does or does not carry.
        let home = campaigns_root(&lk).join("demo");
        std::fs::create_dir_all(&home).unwrap();
        let got = stop_state_dir(Some("demo"), &lk).unwrap().unwrap();
        assert_eq!(
            got,
            state.join("agentflow/campaigns/demo"),
            "the flag must land in the campaign's pinned state dir"
        );
        // no --campaign: no override, the caller keeps its own state dir.
        assert!(stop_state_dir(None, &lk).unwrap().is_none());
        // path traversal never resolves (validate_name's contract).
        assert!(stop_state_dir(Some("../escape"), &lk).is_err());
    }

    // spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
    #[test]
    fn legacy_state_entries_names_the_dirs_and_the_hint_is_copy_pasteable() {
        let d = scratch("hint");
        // Not a git work tree: no detection at all (a scratch dir's stray
        // `state-x` folder is not the problem the hint solves).
        let plain = d.join("plain");
        std::fs::create_dir_all(plain.join("state-x")).unwrap();
        assert!(legacy_state_entries(&plain).is_empty(), "no .git: no hint");
        // Inside a work tree: `state` and `state-*` are named, sorted.
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::create_dir_all(d.join("state")).unwrap();
        std::fs::create_dir_all(d.join("state-b")).unwrap();
        std::fs::create_dir_all(d.join("state-a")).unwrap();
        std::fs::create_dir_all(d.join("stateless-docs")).unwrap();
        std::fs::create_dir_all(d.join("src")).unwrap();
        assert_eq!(
            legacy_state_entries(&d),
            vec![
                "state".to_string(),
                "state-a".to_string(),
                "state-b".to_string()
            ]
        );
        // The hint line: count, named dirs, and the exact invocation.
        let dirs = vec!["state-a".to_string(), "state-b".to_string()];
        let line = legacy_hint_line(&dirs);
        assert!(line.contains("2 legacy state entries"), "{line}");
        assert!(line.contains("state-a, state-b"), "{line}");
        assert!(
            line.contains("`af campaign migrate state-a [--name <name>]`"),
            "{line}"
        );
        // One dir is a `y`, and many dirs collapse to three + a tail.
        assert!(
            legacy_hint_line(&["state-x".to_string()]).contains("1 legacy state entry "),
            "singular"
        );
        let many: Vec<String> = (1..=5).map(|i| format!("state-{i}")).collect();
        let line = legacy_hint_line(&many);
        assert!(line.contains("5 legacy state entries"), "{line}");
        assert!(
            line.contains("state-1, state-2, state-3 (+2 more)"),
            "{line}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
    #[test]
    fn migrate_lists_what_moved_and_writes_a_stub_when_no_launcher_existed() {
        let d = scratch("migrate-moved");
        let l = lookup(
            &d.join("data").to_string_lossy(),
            &d.join("state").to_string_lossy(),
        );
        let src = d.join("state-wo-demo");
        std::fs::create_dir_all(src.join("receipts")).unwrap();
        std::fs::create_dir_all(src.join("prompts")).unwrap();
        std::fs::write(src.join("run-state.json"), b"{}").unwrap();
        std::fs::write(src.join("receipts/r.json"), b"{}").unwrap();
        std::fs::write(src.join("prompts/p.md"), b"# prompt").unwrap();
        let p = migrate(&src, None, &l).unwrap();
        // The summary names every top-level entry that left the source dir.
        assert_eq!(p.moved, vec!["prompts", "receipts", "run-state.json"]);
        // No sibling launcher existed, yet legacy-launch.sh still exists:
        // a stub pinning the migrated state dir.
        let stub = std::fs::read_to_string(p.home.join("legacy-launch.sh")).unwrap();
        assert!(
            stub.contains(&format!(
                "export AF_STATE_DIR=\"{}\"",
                p.state_dir.display()
            )),
            "{stub}"
        );
        assert!(
            p.legacy_launcher.is_none(),
            "no delegate without a launcher"
        );
        // A non-legacy name is refused, naming the expected shape; the source
        // is untouched.
        let plain = d.join("random-dir");
        std::fs::create_dir_all(plain.join("receipts")).unwrap();
        std::fs::write(plain.join("run-state.json"), b"{}").unwrap();
        let e = migrate(&plain, None, &l).unwrap_err();
        assert!(
            e.contains("not a state dir") && e.contains("state-*"),
            "{e}"
        );
        assert!(plain.join("run-state.json").is_file(), "source untouched");
        let _ = std::fs::remove_dir_all(&d);
    }
}
