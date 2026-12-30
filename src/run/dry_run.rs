//! `af clean` and `af dry-run`: planning and cleanup commands.

use super::cost::{
    consumed_tokens, consumed_wall_clock_s, token_budget_exhausted, wall_clock_budget_exhausted,
};
use crate::campaign;
use crate::config::{Config, Settings, TaskState};
use crate::scheduler;
use crate::state::{probe_orchestrator, OrchestratorProbe, Store};
use crate::worktree;
use std::path::{Path, PathBuf};

/// `af clean [--dry-run] [--all]`: remove orphaned worktrees + branches left
/// behind by crashed runs. Tasks still marked Running are preserved.
/// `--dry-run` reports what would go and changes nothing. With `--all`, also
/// sweep finished campaign state dirs under the campaign home into
/// `…/campaigns/trash/` (salvaging dirty worktrees first), remove stale
/// `/tmp/<campaign>-launch.pid` files, and prune the attempt branches of
/// FINISHED campaigns (spec:
/// cli/af-clean-all-sweeps-finished-campaign-state-dirs). Returns the process
/// exit code.
pub fn clean(cfg: &Config, st: &Settings, dry_run: bool, all: bool) -> i32 {
    clean_with(cfg, st, dry_run, all, &|k: &str| std::env::var(k).ok())
}

/// `clean` core over an injected environment lookup — unit tests pass a
/// scratch `XDG_STATE_HOME`, the CLI passes `std::env::var`.
fn clean_with(
    cfg: &Config,
    st: &Settings,
    dry_run: bool,
    all: bool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> i32 {
    // QR#1 (nothing running anywhere is touched): the keep set is the UNION
    // of tasks marked Running in EVERY campaign state dir discoverable near
    // the current one — the current state dir, its sibling `state-*/` dirs
    // with a run-state.json, and the campaign home's campaign dirs.
    let state_dirs = nearby_state_dirs(&st.state_dir, lookup);
    let running = running_union(&state_dirs);
    // Multi-repo (ADR-11): try every configured repo + the default, exactly
    // like the startup self-heal.
    let mut repo_list: Vec<(String, PathBuf)> = cfg
        .repos
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    repo_list.push(("(default)".to_string(), st.repo_dir.clone()));

    let ids = worktree::clean(
        &repo_list,
        &st.worktree_root,
        &st.branch_prefix,
        &running,
        dry_run,
    );
    // Round 11 leaves `<prefix>/<id>-rejected-<ts>[-<n>]` refs behind; sweep
    // them too. The running-task rule (the union keep set) is identical to
    // the worktree rule.
    let rejected = worktree::clean_rejected(&repo_list, &st.branch_prefix, &running, dry_run);
    let mut finished_branches: Vec<String> = Vec::new();
    if all {
        // Finished campaigns' MERGED attempt branches (spec:
        // lifecycle/attempt-branch-deleted-after-merge — the post-merge
        // delete is new, but campaigns that finished before it left every
        // attempt branch behind): every `<prefix>/<id>` whose id is recorded
        // in a FINISHED nearby state dir and is not Running anywhere.
        // Computed BEFORE the state-dir sweep below moves those dirs.
        let mut finished_ids: Vec<String> = Vec::new();
        for dir in &state_dirs {
            if !state_dir_finished(dir) {
                continue;
            }
            if let Ok(map) = Store::new(dir.clone()).load_checked() {
                for k in map.keys() {
                    if !finished_ids.iter().any(|f| f == k) {
                        finished_ids.push(k.clone());
                    }
                }
            }
        }
        finished_ids.retain(|id| !running.iter().any(|r| r == id));
        if !finished_ids.is_empty() {
            finished_branches = worktree::clean_finished_attempt_branches(
                &repo_list,
                &st.branch_prefix,
                &finished_ids,
                &running,
                dry_run,
            );
        }
        // `--all`: sweep finished campaign state dirs + stale /tmp pidfiles.
        // Independent of the current state dir: the campaign home is derived
        // purely from the XDG environment the operator runs under.
        sweep_finished_campaigns(lookup, dry_run);
    }
    if ids.is_empty() && rejected.is_empty() && finished_branches.is_empty() {
        println!(
            "clean: no orphaned worktrees under {}",
            st.worktree_root.display()
        );
        return 0;
    }
    for id in &ids {
        let path = st.worktree_root.join(id);
        let branch = format!("{}/{}", st.branch_prefix, id);
        if dry_run {
            println!("would remove {} (branch {branch})", path.display());
        } else {
            println!("removed {} (branch {branch})", path.display());
        }
    }
    for branch in &rejected {
        if dry_run {
            println!("would remove branch {branch}");
        } else {
            println!("removed branch {branch}");
        }
    }
    for branch in &finished_branches {
        if dry_run {
            println!("would remove branch {branch} (finished campaign)");
        } else {
            println!("removed branch {branch} (finished campaign)");
        }
    }
    if !ids.is_empty() {
        if dry_run {
            println!(
                "dry run: {} orphan(s) would be removed; nothing changed",
                ids.len()
            );
        } else {
            println!("clean: removed {} orphan(s)", ids.len());
        }
    }
    0
}

/// Every campaign state dir discoverable NEAR the current one: the current
/// state dir itself, its sibling dirs carrying a `run-state.json` (the
/// `state-<campaign>` dirs stacked beside a campaign checkout), and the
/// campaign home's dirs (`$XDG_STATE_HOME/agentflow/campaigns/*/`). Sorted
/// siblings, current dir first, de-duplicated. Missing dirs are kept (a
/// never-run state dir simply contributes no tasks).
fn nearby_state_dirs(state_dir: &Path, lookup: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut dirs = vec![state_dir.to_path_buf()];
    if let Some(parent) = state_dir.parent() {
        if let Ok(rd) = std::fs::read_dir(parent) {
            let mut sibs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && p.join("run-state.json").is_file())
                .collect();
            sibs.sort();
            for p in sibs {
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
    }
    for (_, p) in campaign::campaign_state_dirs(lookup) {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

/// The union of task ids marked `Running` across every state dir — QR#1:
/// a task running ANYWHERE is kept everywhere. Sorted, de-duplicated.
fn running_union(dirs: &[PathBuf]) -> Vec<String> {
    let mut keep: Vec<String> = Vec::new();
    for d in dirs {
        if let Ok(map) = Store::new(d.clone()).load_checked() {
            for (k, s) in map {
                if s.state == TaskState::Running && !keep.iter().any(|r| r == &k) {
                    keep.push(k);
                }
            }
        }
    }
    keep.sort();
    keep
}

/// `af clean --all` core over an injected environment lookup (unit tests
/// pass a scratch `XDG_STATE_HOME`, the CLI passes `std::env::var`). Sweeps
/// every campaign state dir whose orchestrator pid is dead/absent and whose
/// tasks are all terminal (`done`/`failed`); dry-run only prints `would …`
/// lines and touches nothing.
fn sweep_finished_campaigns(lookup: &dyn Fn(&str) -> Option<String>, dry_run: bool) {
    let trash = campaign::trash_root(lookup);
    let mut swept = 0usize;
    let mut stale_pids = 0usize;
    for (name, dir) in campaign::campaign_state_dirs(lookup) {
        if !state_dir_finished(&dir) {
            continue;
        }
        swept += 1;
        if dry_run {
            println!(
                "would move finished campaign state dir {} to {}",
                dir.display(),
                trash.join(&name).display()
            );
        } else {
            let salvage_root = trash.join("salvage").join(&name);
            salvage_dirty_worktrees(&dir, &salvage_root);
            let dest = trash.join(&name);
            let _ = std::fs::create_dir_all(&trash);
            match std::fs::rename(&dir, &dest) {
                Ok(()) => println!(
                    "moved finished campaign state dir {} to {}",
                    dir.display(),
                    dest.display()
                ),
                Err(e) => eprintln!("clean: move {} to {}: {e}", dir.display(), dest.display()),
            }
        }
        // Same sweep removes a stale launch pidfile naming a dead process.
        let pid_path = std::env::temp_dir().join(format!("{name}-launch.pid"));
        if stale_launch_pid(&pid_path) {
            stale_pids += 1;
            if dry_run {
                println!("would remove stale pidfile {}", pid_path.display());
            } else {
                match std::fs::remove_file(&pid_path) {
                    Ok(()) => println!("removed stale pidfile {}", pid_path.display()),
                    Err(e) => eprintln!("clean: remove {}: {e}", pid_path.display()),
                }
            }
        }
    }
    if dry_run && (swept > 0 || stale_pids > 0) {
        println!(
            "dry run: {} finished campaign(s) would be swept, {} stale pidfile(s) would be removed; nothing changed",
            swept, stale_pids
        );
    } else if !dry_run && (swept > 0 || stale_pids > 0) {
        println!(
            "clean --all: swept {} finished campaign(s), removed {} stale pidfile(s)",
            swept, stale_pids
        );
    }
}

/// Sweep rule for one campaign state dir: no LIVE orchestrator pid in
/// `af.pid` AND every recorded task is in a terminal state (`done`/`failed`).
/// A missing run-state.json (never-run or trivially empty dir) has no
/// non-terminal task, so it qualifies; a run-state.json that exists but
/// cannot be read is treated as NOT finished (the corrupt file is evidence
/// and must not be destroyed) — nothing is swept speculatively.
pub fn state_dir_finished(dir: &Path) -> bool {
    // Live pid beats everything: the run is still active, never sweep.
    if matches!(probe_orchestrator(dir), OrchestratorProbe::Alive(_)) {
        return false;
    }
    match Store::new(dir.to_path_buf()).load_checked() {
        Ok(map) => map.values().all(|s| s.state.is_terminal()),
        Err(_) => false,
    }
}

/// Copy every uncommitted file of every worktree under `<dir>/worktrees/`
/// into `<salvage_root>/<relpath>`, preserving the path relative to the
/// worktree root, then unregister the worktree (`git --git-dir=<common>
/// worktree remove --force` + prune). Best-effort: a git error or a missing
/// file is reported to stderr and never fails the sweep.
pub fn salvage_dirty_worktrees(dir: &Path, salvage_root: &Path) {
    let wt_root = dir.join("worktrees");
    let Ok(rd) = std::fs::read_dir(&wt_root) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    entries.sort();
    for wt in entries {
        for rel in dirty_paths(&wt) {
            let src = wt.join(&rel);
            let dst = salvage_root.join(&rel);
            if let Err(e) = std::fs::create_dir_all(dst.parent().unwrap_or(salvage_root)) {
                eprintln!("clean: salvage mkdir {}: {e}", dst.display());
                continue;
            }
            if let Err(e) = std::fs::copy(&src, &dst) {
                eprintln!(
                    "clean: salvage copy {} -> {}: {e}",
                    src.display(),
                    dst.display()
                );
            } else {
                println!("salvaged {} -> {}", src.display(), dst.display());
            }
        }
        remove_worktree_registration(&wt);
    }
}

/// Run `git status --porcelain` inside one worktree and return the relpaths
/// (relative to the worktree root) of every file with local changes —
/// modified, added/untracked, deleted or renamed. Empty when the worktree is
/// no longer a git checkout. Output is parsed with `core.quotepath=false` so
/// non-ASCII paths come back raw; C-quoted entries (newline/etc.) are kept
/// as-is and simply fail the later copy rather than corrupting a path.
fn dirty_paths(wt: &Path) -> Vec<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["-C"])
        .arg(wt)
        .args(["-c", "core.quotepath=false", "status", "--porcelain"])
        .output()
        .ok();
    let Some(out) = out.filter(|o| o.status.success()) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        // Porcelain v1: `<XY> <path>`; renames/copies are `<XY> <orig> -> <new>`.
        let rest = &line[3..];
        let rel = if rest.contains(" -> ") {
            rest.rsplit_once(" -> ").map(|(_, to)| to).unwrap_or(rest)
        } else {
            rest
        };
        // Drop C-quoting wrapper (`"path"`) — the interior is consumed as-is.
        let rel = rel
            .strip_prefix('"')
            .and_then(|r| r.strip_suffix('"'))
            .unwrap_or(rel);
        if !rel.is_empty() {
            paths.push(PathBuf::from(rel));
        }
    }
    paths.dedup();
    paths
}

/// Unregister a worktree once its dirty files are salvaged. The common git
/// dir is discovered from the worktree itself (`git -C <wt> rev-parse
/// --git-common-dir`) so the sweep needs no campaign config/repo mapping.
/// Best-effort: a failed removal is logged, never fatal.
fn remove_worktree_registration(wt: &Path) {
    let common = std::process::Command::new("git")
        .args(["-C"])
        .arg(wt)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            (!s.is_empty()).then_some(s)
        });
    let Some(common) = common else {
        return;
    };
    let path = wt.to_string_lossy().to_string();
    let remove = std::process::Command::new("git")
        .args(["--git-dir", &common, "worktree", "remove", "--force", &path])
        .output();
    let _ = remove;
    let _ = std::process::Command::new("git")
        .args(["--git-dir", &common, "worktree", "prune"])
        .output();
}

/// `/tmp/<campaign>-launch.pid` is stale when it exists and names a process
/// that no longer exits (same `kill -0` liveness the state-dir lock uses).
/// Absent pidfiles and pidfiles naming a live process are never touched.
pub fn stale_launch_pid(pid_path: &Path) -> bool {
    let Some(body) = std::fs::read_to_string(pid_path).ok() else {
        return false;
    };
    let Some(pid) = body.trim().parse::<u32>().ok() else {
        return false;
    };
    !pid_alive(pid)
}

/// `kill -0 <pid>` succeeds only while the process exists.
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("kill -0 {pid}")])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn dry_run(cfg: &Config, st: &Settings) -> i32 {
    let depths = scheduler::compute_depths(cfg).unwrap_or_default();
    let store = Store::new(st.state_dir.clone());
    // Same strict read as the real run: the displayed plan must never
    // disagree with what a run would do, so a corrupt ledger exits 2 too.
    let status = match store.load_checked() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("config error: {err}");
            return 2;
        }
    };
    // Full plan, not just the first ready batch: every task in dispatch-wave
    // order (depth ascending, then config order) with its readiness, so a
    // deep DAG is visible end-to-end before anything is dispatched.
    let mut indexed: Vec<(usize, &crate::config::Task)> = cfg.tasks.iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        let da = depths.get(&a.id).copied().unwrap_or(0);
        let db = depths.get(&b.id).copied().unwrap_or(0);
        da.cmp(&db).then(ia.cmp(ib))
    });
    let worker = cfg
        .workers
        .iter()
        .find(|w| w.enabled)
        .map(|w| w.name.as_str())
        .unwrap_or("-");
    println!(
        "Dry run — dispatch plan ({} tasks, {} workers):",
        cfg.tasks.len(),
        cfg.workers.len()
    );
    // The two knobs that decide how long an attempt may run and how many
    // run at once (spec: config/environment-overrides). Printed so the
    // operator sees what the campaign ACTUALLY got — `defaults.
    // agent_timeout_s` was documented and dead until this ladder existed,
    // and a campaign that sized it found out at the hour mark.
    println!(
        "  limits: max_parallel={}, agent_timeout_s={}",
        st.max_parallel, st.agent_timeout_s
    );
    println!(
        "  {:<12} {:<5} {:<24} {:<8} SCOPE",
        "TASK", "DEPTH", "READINESS", "WORKER"
    );
    let max_attempts = cfg.defaults.max_attempts;
    let mut ready_now = 0usize;
    for (_, t) in &indexed {
        let depth = depths.get(&t.id).copied().unwrap_or(0);
        let readiness = scheduler::readiness_of(t, &status, max_attempts);
        if readiness == scheduler::Readiness::Ready {
            ready_now += 1;
        }
        println!(
            "  {:<12} {:<5} {:<24} {:<8} {}",
            t.id,
            depth,
            readiness.label(),
            worker,
            if t.scope.is_empty() {
                "*".to_string()
            } else {
                t.scope.join(",")
            }
        );
    }
    // Budget (r8-budget-cap + token-budget-ceiling): surface an exhausted
    // ceiling in the plan too — dry-run still creates nothing and still
    // exits 0.
    if st.max_wall_clock_s > 0 {
        let in_scope: Vec<&crate::config::Task> = cfg.tasks.iter().collect();
        let measured = consumed_wall_clock_s(&store.load_receipts(), &in_scope);
        if wall_clock_budget_exhausted(st, measured) {
            println!(
                "  BUDGET: spent {measured:.1}s of {}s cap (AF_MAX_WALL_CLOCK_S) — a run would stop before dispatching new attempts",
                st.max_wall_clock_s
            );
        }
    }
    if st.max_tokens > 0 {
        let in_scope: Vec<&crate::config::Task> = cfg.tasks.iter().collect();
        let spent = consumed_tokens(&store.load_receipts(), &in_scope);
        if token_budget_exhausted(st, spent) {
            println!(
                "  BUDGET: spent {spent} of {} tokens cap (AF_MAX_TOKENS) — a run would stop before dispatching new attempts",
                st.max_tokens
            );
        }
    }
    // A declared director: the decision points at which a run WOULD consult
    // (spec: cli/run-commands) — a dry run never contacts it.
    for line in crate::director::dry_run_lines(cfg, &status) {
        println!("  {line}");
    }
    println!("  ({ready_now} ready now; nothing was created or changed)");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn scratch() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("af-clean-all-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Injected env: a scratch `XDG_STATE_HOME` (campaign sweep only reads
    /// the state home — the data home is irrelevant and left unset).
    fn lookup(state: &Path) -> impl Fn(&str) -> Option<String> + '_ {
        let s = state.to_string_lossy().to_string();
        move |k: &str| match k {
            "XDG_STATE_HOME" => Some(s.clone()),
            _ => None,
        }
    }

    fn git_cmd(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn scratch_repo() -> PathBuf {
        let base = scratch();
        let dir = base.join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        git_cmd(&dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("f.txt"), "base\n").unwrap();
        git_cmd(&dir, &["add", "."]);
        git_cmd(&dir, &["commit", "-m", "init"]);
        dir
    }

    fn write_state(dir: &Path, tasks: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("run-state.json"), tasks).unwrap();
    }

    fn branch_exists(dir: &Path, branch: &str) -> bool {
        let out = Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(dir)
            .output()
            .expect("git runs");
        out.status.success()
    }

    /// A minimal (task-less) Config + a Settings pointing at the scratch
    /// repo/state — everything `clean_with` reads.
    fn clean_cfg_st(repo: &Path, state: &Path, worktree_root: &Path) -> (Config, Settings) {
        let cfg = Config {
            tasks: vec![],
            workers: vec![],
            defaults: crate::config::WorkerDefaults::default(),
            by_id: std::collections::HashMap::new(),
            goal: None,
            decisions: None,
            repos: std::collections::BTreeMap::new(),
            repo_branches: std::collections::BTreeMap::new(),
            module_map: None,
            warnings: vec![],
        };
        let st = Settings {
            repo_dir: repo.to_path_buf(),
            state_dir: state.to_path_buf(),
            worktree_root: worktree_root.to_path_buf(),
            max_parallel: 2,
            branch_prefix: "tf".into(),
            poll_secs: 1,
            gate_env: vec![],
            agent_max_turns: 0,
            tasks_file: repo.join("tasks.json"),
            workers_file: repo.join("workers.json"),
            prompt_file: repo.join("no-template.md"),
            agent_timeout_s: 60,
            agent_stall_s: 0,
            max_wall_clock_s: 0,
            max_tokens: 0,
            sandbox_cmd: vec![],
        };
        (cfg, st)
    }

    // spec: lifecycle/attempt-branch-deleted-after-merge
    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#clean-all-sweeps-finished-campaigns
    #[test]
    fn clean_all_sweeps_only_finished_campaign_branches() {
        let base = scratch();
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_cmd(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "base\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "init"]);
        // A: Running in a SECOND (sibling) state dir — kept everywhere.
        // B: recorded Done in a finished sibling state dir — swept.
        for b in [
            "tf/A",
            "tf/A-rejected-1-1700000000",
            "tf/B",
            "tf/B-rejected-1-1700000000",
        ] {
            git_cmd(&repo, &["branch", b]);
        }
        write_state(
            &base.join("live"),
            r#"{"A":{"state":"running","attempts":1}}"#,
        );
        write_state(&base.join("fin"), r#"{"B":{"state":"done","attempts":1}}"#);
        let state = base.join("cur"); // the current dir: no run-state.json
        std::fs::create_dir_all(&state).unwrap();
        let xdg = base.join("xdg"); // empty campaign home
        std::fs::create_dir_all(&xdg).unwrap();
        let (cfg, st) = clean_cfg_st(&repo, &state, &base.join("wt"));
        let lk = lookup(&xdg);

        // Dry run: names the finished campaign's branches, touches nothing.
        assert_eq!(clean_with(&cfg, &st, true, true, &lk), 0);
        for b in [
            "tf/A",
            "tf/A-rejected-1-1700000000",
            "tf/B",
            "tf/B-rejected-1-1700000000",
        ] {
            assert!(branch_exists(&repo, b), "dry run must not delete {b}");
        }

        // Real --all sweep: only the finished campaign's branches go. The
        // task Running in the SIBLING state dir (A) survives — QR#1.
        assert_eq!(clean_with(&cfg, &st, false, true, &lk), 0);
        assert!(
            !branch_exists(&repo, "tf/B"),
            "finished campaign's attempt branch swept"
        );
        assert!(
            !branch_exists(&repo, "tf/B-rejected-1-1700000000"),
            "finished campaign's rejected archive swept"
        );
        assert!(branch_exists(&repo, "tf/A"), "running task's branch kept");
        assert!(
            branch_exists(&repo, "tf/A-rejected-1-1700000000"),
            "running task's rejected archive kept"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#dry-run-changes-nothing
    #[test]
    fn clean_all_without_all_flag_keeps_finished_campaign_branches() {
        // Without --all the finished-campaign branch sweep must NOT run:
        // only the orphan-worktree + rejected-archive passes (existing
        // behaviour) apply, and the merged attempt branch of a finished
        // campaign survives a plain `af clean`.
        let base = scratch();
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_cmd(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "base\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "init"]);
        git_cmd(&repo, &["branch", "tf/B"]);
        write_state(&base.join("fin"), r#"{"B":{"state":"done","attempts":1}}"#);
        let state = base.join("cur");
        std::fs::create_dir_all(&state).unwrap();
        let xdg = base.join("xdg");
        std::fs::create_dir_all(&xdg).unwrap();
        let (cfg, st) = clean_cfg_st(&repo, &state, &base.join("wt"));
        let lk = lookup(&xdg);

        assert_eq!(clean_with(&cfg, &st, false, false, &lk), 0);
        assert!(
            branch_exists(&repo, "tf/B"),
            "plain af clean never sweeps finished-campaign attempt branches"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    const DEAD: &str = "2147483000\n"; // a pid that cannot exist on this host

    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#clean-all-sweeps-finished-campaigns
    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#dry-run-changes-nothing
    #[test]
    fn dry_run_lists_only_finished_and_touches_nothing() {
        let base = scratch();
        let state = base.join("state");
        let root = state.join("agentflow/campaigns");
        write_state(
            &root.join("all-done"),
            r#"{"T1":{"state":"done","attempts":1},"T2":{"state":"failed","attempts":2}}"#,
        );
        std::fs::write(root.join("all-done/af.pid"), DEAD).unwrap();
        // A task still running → not finished.
        write_state(
            &root.join("has-running"),
            r#"{"T3":{"state":"running","attempts":1}}"#,
        );
        std::fs::write(root.join("has-running/af.pid"), DEAD).unwrap();
        // Live orchestrator → never swept even though all tasks are terminal.
        write_state(
            &root.join("live"),
            r#"{"T4":{"state":"done","attempts":1}}"#,
        );
        std::fs::write(
            root.join("live/af.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();

        sweep_finished_campaigns(&lookup(&state), true);

        assert!(
            root.join("all-done").is_dir(),
            "dry run moves nothing: all-done kept"
        );
        assert!(
            root.join("has-running").is_dir(),
            "dry run moves nothing: has-running kept"
        );
        assert!(
            root.join("live").is_dir(),
            "dry run moves nothing: live kept"
        );
        assert!(
            !state.join("agentflow/campaigns/trash").exists(),
            "dry run creates no trash root"
        );
    }

    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#clean-all-sweeps-finished-campaigns
    #[test]
    fn real_sweep_moves_finished_keeps_running_and_live() {
        let base = scratch();
        let state = base.join("state");
        let root = state.join("agentflow/campaigns");
        write_state(
            &root.join("all-done"),
            r#"{"T1":{"state":"done","attempts":1},"T2":{"state":"failed","attempts":2}}"#,
        );
        write_state(
            &root.join("has-running"),
            r#"{"T3":{"state":"running","attempts":1}}"#,
        );
        write_state(
            &root.join("live"),
            r#"{"T4":{"state":"done","attempts":1}}"#,
        );
        std::fs::write(
            root.join("live/af.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();

        sweep_finished_campaigns(&lookup(&state), false);

        assert!(
            !root.join("all-done").exists(),
            "finished campaign swept out of the home"
        );
        assert!(
            state
                .join("agentflow/campaigns/trash/all-done/run-state.json")
                .is_file(),
            "swept dir landed under trash preserving its content"
        );
        assert!(
            root.join("has-running").is_dir(),
            "running task keeps the dir out of the sweep"
        );
        assert!(root.join("live").is_dir(), "live pid keeps the dir");
    }

    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs#dirty-worktree-is-salvaged
    #[test]
    fn dirty_worktree_is_salvaged_before_sweep() {
        let base = scratch();
        let state = base.join("state");
        let root = state.join("agentflow/campaigns");
        let state_dir = root.join("done-camp");
        std::fs::create_dir_all(state_dir.join("worktrees")).unwrap();
        std::fs::write(
            state_dir.join("run-state.json"),
            r#"{"done":{"state":"done","attempts":1}}"#,
        )
        .unwrap();

        // A real linked worktree with one modified + one untracked file.
        let repo = scratch_repo();
        let wt = state_dir.join("worktrees/T1");
        git_cmd(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "tf/T1",
                wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(wt.join("f.txt"), "dirty edit\n").unwrap();
        std::fs::write(wt.join("new.txt"), "untracked\n").unwrap();

        sweep_finished_campaigns(&lookup(&state), false);

        let salvage = state.join("agentflow/campaigns/trash/salvage/done-camp");
        assert_eq!(
            std::fs::read_to_string(salvage.join("f.txt")).unwrap(),
            "dirty edit\n",
            "modified file salvaged preserving relpath"
        );
        assert_eq!(
            std::fs::read_to_string(salvage.join("new.txt")).unwrap(),
            "untracked\n",
            "untracked file salvaged preserving relpath"
        );
        assert!(
            !wt.exists(),
            "worktree unregistered once its dirty files are salvaged"
        );
        assert!(
            state.join("agentflow/campaigns/trash/done-camp").is_dir(),
            "campaign moved to trash after salvage"
        );
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&base);
    }

    // spec: cli/af-clean-all-sweeps-finished-campaign-state-dirs
    #[test]
    fn stale_launch_pidfile_removed_only_when_pid_is_dead() {
        let base = scratch();
        let state = base.join("state");
        let n = base.file_name().unwrap().to_string_lossy().to_string();
        let stale_camp = format!("{n}-finished");
        let live_camp = format!("{n}-live");

        // Live pid (this test process) → never stale.
        let live = base.join("live.pid");
        std::fs::write(&live, format!("{}\n", std::process::id())).unwrap();
        assert!(!stale_launch_pid(&live), "live pidfile is not stale");

        // Dead pid → stale.
        let dead = base.join("dead.pid");
        std::fs::write(&dead, DEAD).unwrap();
        assert!(stale_launch_pid(&dead), "dead pidfile is stale");

        // Absent → not stale.
        assert!(!stale_launch_pid(&base.join("absent.pid")));

        // Garbage → not stale.
        let garbage = base.join("garbage.pid");
        std::fs::write(&garbage, "not-a-pid\n").unwrap();
        assert!(!stale_launch_pid(&garbage), "garbage pidfile is not stale");

        // The sweep removes the stale pidfile and leaves the live one.
        let root = state.join("agentflow/campaigns");
        write_state(
            &root.join(&stale_camp),
            r#"{"T1":{"state":"done","attempts":1}}"#,
        );
        let stale_tmp = std::env::temp_dir().join(format!("{stale_camp}-launch.pid"));
        let _ = std::fs::remove_file(&stale_tmp);
        std::fs::write(&stale_tmp, DEAD).unwrap();
        write_state(
            &root.join(&live_camp),
            r#"{"T1":{"state":"done","attempts":1}}"#,
        );
        let live_tmp = std::env::temp_dir().join(format!("{live_camp}-launch.pid"));
        let _ = std::fs::remove_file(&live_tmp);
        std::fs::write(&live_tmp, format!("{}\n", std::process::id())).unwrap();

        sweep_finished_campaigns(&lookup(&state), false);

        assert!(
            !stale_tmp.exists(),
            "stale launch pidfile removed by the sweep"
        );
        assert!(live_tmp.exists(), "live launch pidfile left in place");
        let _ = std::fs::remove_file(&live_tmp);
        let _ = std::fs::remove_dir_all(&base);
    }
}
