//! Run: the dispatch loop (poll → reap → dispatch) and query commands used
//! by the CLI (spec: cli, scheduling, state).

use std::path::Path;

use crate::config::{Config, Settings};
use crate::worktree;

/// The `worker` recorded on a receipt when the worker genuinely is not
/// knowable. The startup heal writes it for an attempt that a killed
/// orchestrator left `running`: the task state does not persist which worker
/// was running, and inventing one would be a lie in the cost ledger. It is
/// agentflow admitting ignorance — NOT a worker name — so the cost report
/// must never treat it as a worker that went missing from the config.
pub const UNKNOWN_WORKER: &str = "unknown";

mod cost;
mod dry_run;
pub mod gate_verdicts;
mod r#loop;
mod recover;
mod results;
mod reuse;
mod status;

// Re-exports: the public `run` API is unchanged by the module split.
pub use self::cost::{cost, parse_since, CostFilter};
pub use self::dry_run::{clean, dry_run};
pub use self::r#loop::{
    pick_for_attempt, pick_worker, pool_capacity, run_loop, BackoffState, RunOptions,
};
pub use self::recover::reconcile_stale_run;
pub use self::recover::recover;
pub use self::results::{attach, results};
pub use self::status::{status_board, status_json, stop_cmd};

pub(crate) use self::recover::{
    attempt_landed_on_base, branch_is_task_branch, branch_merged_into_head,
};

// ---------------------------------------------------------------------------
// Launch preflight (spec: config/launch-preflight)
// ---------------------------------------------------------------------------

/// Validate the launch environment at `af run` startup, before the campaign
/// lock is taken, refusing to start on hard errors:
///
/// (a) a configured repo's merge target has uncommitted changes (dirty base)
///     — every repo in `repos.json` plus the default repo. Relaxable per run
///     with `--allow-dirty-base`: the condition then logs a warning and
///     dispatch parks on merge as today (the loop's existing parking guards
///     the merge);
/// (b) a task references a repo name absent from `repos.json` while no
///     default repo can serve it (multi-repo mode: the fallback to the
///     default repo would silently run the task inside the wrong repository);
/// (c) `AF_STATE_DIR` / `AF_REPO_DIR` resolved to a relative path.
/// (e) a WARNING (never a blocker) when the filesystem backing
///     `std::env::temp_dir()` is under heavy space/inode pressure: test
///     scratch dirs under temp_dir() once exhausted a tmpfs /tmp with tens
///     of thousands of leftover `af-*` directories and every later
///     `cargo test` died with StorageFull (agentflow#10). Warns at ≥90%
///     usage so the operator can clean up before the run dies mid-flight.
///
/// Runs before the campaign lock and SHALL NOT mutate state (no lock file,
/// no directory creation, no writes of any kind). Returns `Err` on the
/// first hard error as a typed [`crate::execute::error::Error`] (task
/// dg-improve-errors, Phase B slice 2): every refusal is a
/// `Error::Validation` whose message names the offending repo/path/task —
/// the rendered wording is unchanged from the pre-typed `String` version.
pub fn preflight(
    cfg: &Config,
    st: &Settings,
    allow_dirty: bool,
) -> crate::execute::error::Result<()> {
    use crate::execute::error::Error;
    // (c) A relative state dir breaks receipts/worktrees once `af` changes
    // working directory. Every default resolution yields an absolute path, so
    // a relative `st.state_dir` here means the operator pinned AF_STATE_DIR
    // to a relative path.
    if !st.state_dir.is_absolute() {
        return Err(Error::Validation(format!(
            "AF_STATE_DIR must be an absolute path (got '{}'); a relative state \
             dir breaks state lookup once af changes directory",
            st.state_dir.display()
        )));
    }
    // AF_REPO_DIR defaults to `.` (unset = the cwd), which is a legitimate
    // relative default; any OTHER relative value is an explicit override to a
    // path that breaks worktree creation once af changes directory.
    if !st.repo_dir.is_absolute() && st.repo_dir != Path::new(".") {
        return Err(Error::Validation(format!(
            "AF_REPO_DIR must be an absolute path (got '{}'); a relative repo \
             dir breaks worktree creation once af changes directory",
            st.repo_dir.display()
        )));
    }

    // (b) Missing repo mapping — refuse BEFORE any worktree is created. In
    // multi-repo mode (repos.json present) a task naming a repo absent from
    // the map would silently fall back to the default repo and run the task
    // inside the wrong repository (the incident that once created six
    // worktrees inside the agentflow repo itself). Single-repo mode (no
    // repos.json) keeps the ADR-4 warning-and-fall-back behavior, because the
    // default repo is by definition the one repo that serves every task.
    if !cfg.repos.is_empty() {
        for t in &cfg.tasks {
            // `""` and `"main"` are the canonical default-repo names and are
            // always served by the default repo (same rule as
            // `Config::repo_warnings`).
            if !t.repo.is_empty() && t.repo != "main" && !cfg.repos.contains_key(&t.repo) {
                let known = cfg.repos.keys().cloned().collect::<Vec<_>>().join(", ");
                return Err(Error::Validation(format!(
                    "task '{}' references repo '{}' which is absent from repos.json \
                     (known repos: {}); add it to repos.json or fix the task's repo field",
                    t.id,
                    t.repo,
                    if known.is_empty() { "(none)" } else { &known }
                )));
            }
        }
    }

    // (a) Dirty merge targets: every repo in repos.json plus the default repo.
    // Deduplicate by path so a repos.json entry that equals the default repo
    // is checked once. An UNREADABLE status (repo dir missing, or not a git
    // repo) is NOT a launch blocker: the dispatch loop already fails those
    // attempts cleanly, and `af run` in a dir that is not yet a worktree must
    // keep working — only a genuinely dirty checkout blocks launch.
    let mut checked: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (name, path) in &cfg.repos {
        checked.push((format!("repo '{name}'"), path.clone()));
    }
    checked.push(("default repo".to_string(), st.repo_dir.clone()));
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    for (label, dir) in checked {
        if seen.iter().any(|s| s == &dir) {
            continue;
        }
        seen.push(dir.clone());
        match worktree::first_dirty_path(&dir) {
            Ok(Some(p)) => {
                if allow_dirty {
                    eprintln!(
                        "warning: {label} {} has uncommitted changes ({p}); \
                         --allow-dirty-base: dispatch will park until it is clean",
                        dir.display()
                    );
                } else {
                    return Err(Error::Validation(format!(
                        "{label} {} has uncommitted changes ({p}); \
                         commit or stash them (or pass --allow-dirty-base)",
                        dir.display()
                    )));
                }
            }
            Ok(None) => {}
            // Unreadable status: not a launch blocker (see function doc).
            Err(_) => {}
        }
    }

    // (d) The sandbox wrapper seam (spec: sandbox/sandbox-wrapper-hook): a
    //     DECLARED wrapper that is not installed is not containment. An
    //     operator who sets AF_SANDBOX_CMD=firejail on a host without firejail
    //     would otherwise believe the agent was contained while it ran with the
    //     orchestrator's full filesystem view. Refuse the launch, naming the
    //     wrapper, BEFORE any agent is dispatched. Only the PROGRAM is checked;
    //     what the wrapper contains is the wrapper's business.
    if let Some(program) = st.sandbox_cmd.first() {
        if !sandbox_program_resolves(program) {
            return Err(Error::Validation(format!(
                "AF_SANDBOX_CMD names '{program}', which is not an executable on PATH — \
                 a declared sandbox wrapper that is not installed contains nothing. \
                 Install it, or unset AF_SANDBOX_CMD to run without a wrapper."
            )));
        }
    }

    // (e) Temp-dir pressure warning (agentflow#10): best-effort, never a
    //     blocker. The probe shells out to `df -P`; where that cannot answer
    //     (no df, e.g. Windows; unparsable output) it stays silent — a
    //     warning seam must not become a launch dependency.
    for warning in temp_dir_pressure_warnings(&std::env::temp_dir()) {
        eprintln!("warning: {warning}");
    }

    Ok(())
}

/// One field of POSIX `df -P` output. `df -P -k <dir>` reports space as
/// [Filesystem, blocks, used, available, Capacity%, mount]; `df -P -i <dir>`
/// reports inodes as [Filesystem, inodes, iused, ifree, IUse%, mount]. The
/// percentage is the second-to-last field, which survives filesystem names
/// containing spaces (mount points under /tmp never do).
fn df_use_pct(output: &str) -> Option<u64> {
    let line = output.lines().nth(1)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 2 {
        return None;
    }
    fields[fields.len() - 2].trim_end_matches('%').parse().ok()
}

/// Usage percentages (space, inodes) of the filesystem holding `dir`, or
/// `None`s for the probes that could not answer.
fn temp_dir_pressure(dir: &std::path::Path) -> (Option<u64>, Option<u64>) {
    let space = std::process::Command::new("df")
        .arg("-P")
        .arg("-k")
        .arg(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| df_use_pct(&String::from_utf8_lossy(&o.stdout)));
    let inodes = std::process::Command::new("df")
        .arg("-P")
        .arg("-i")
        .arg(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| df_use_pct(&String::from_utf8_lossy(&o.stdout)));
    (space, inodes)
}

/// The temp-dir pressure warnings for a launch: empty when the probe cannot
/// answer or the filesystem is comfortably below the threshold. Warns at
/// ≥90% space OR inode usage — a tmpfs with 43k leftover `af-*` scratch
/// dirs ran out of inodes long before it ran out of bytes (agentflow#10).
fn temp_dir_pressure_warnings(dir: &std::path::Path) -> Vec<String> {
    pressure_warnings(temp_dir_pressure(dir))
}

/// Pure decision core of [`temp_dir_pressure_warnings`], so the threshold
/// behavior is testable without a live filesystem.
fn pressure_warnings(usage: (Option<u64>, Option<u64>)) -> Vec<String> {
    const THRESHOLD: u64 = 90;
    let (space, inodes) = usage;
    let mut warnings = Vec::new();
    if let Some(pct) = space.filter(|p| *p >= THRESHOLD) {
        warnings.push(format!(
            "temp dir filesystem is {pct}% full (space) — af test/agent scratch \
             dirs accumulate under it; clean up before the run dies with StorageFull"
        ));
    }
    if let Some(pct) = inodes.filter(|p| *p >= THRESHOLD) {
        warnings.push(format!(
            "temp dir filesystem is at {pct}% inode usage — af test/agent scratch \
             dirs accumulate under it; clean up before the run dies with StorageFull"
        ));
    }
    warnings
}

/// Whether a sandbox-wrapper program resolves to an executable: an absolute
/// path that is executable, a RELATIVE path containing a separator (resolved
/// against the current directory — the same way [`std::process::Command::new`]
/// spawns it at dispatch time), or a bare name found on PATH. Pure enough to
/// test via [`sandbox_program_resolves_in`] (the PATH lookup goes through the
/// real environment).
fn sandbox_program_resolves(program: &str) -> bool {
    sandbox_program_resolves_in(program, Path::new("."))
}

/// [`sandbox_program_resolves`] with an explicit base directory for relative
/// wrapper paths, so the cwd branch is testable without chdir (which would
/// race every other test in the process).
fn sandbox_program_resolves_in(program: &str, cwd: &Path) -> bool {
    let path = std::path::Path::new(program);
    if path.is_absolute() {
        return is_executable(path);
    }
    // A program carrying a separator (`./sb/firejail`, `bin/wrap`) is resolved
    // against the CWD when it is spawned, never against PATH. Searching PATH
    // for it would REFUSE an installed relative wrapper ("not an executable on
    // PATH" while it sits right next to us) or ACCEPT a same-named PATH hit
    // while the cwd-relative path is missing — a false launch or a false
    // containment claim in both directions.
    if path.components().count() > 1 {
        return is_executable(&cwd.join(path));
    }
    match std::env::var_os("PATH") {
        Some(p) => std::env::split_paths(&p).any(|dir| is_executable(&dir.join(program))),
        None => false,
    }
}

/// Whether a path exists and is executable by this process.
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
#[path = "../execute/runmod_testing.rs"]
mod tests;
