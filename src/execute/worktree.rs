//! Attempt worktrees: materialization (incl. durable gate-only retries),
//! base/attempt-branch facts and archive seeding.

use super::scope::scope_violations;
use crate::worktree;
use std::path::Path;
use std::time::Duration;

/// Worktree + mode for one attempt. `(wt, true)` = gate-only retry: the
/// agent's committed work is DURABLE on the attempt branch — the branch
/// exists AND carries at least one commit beyond the base branch (e.g. a
/// previous attempt of this task failed only at the gate, whose cleanup
/// keeps the branch) — so the attempt attaches to that branch and skips
/// the agent entirely. `(wt, false)` = fresh branch via `worktree::create`
/// (which drops any stale branch first) — a full agent run, exactly the
/// pre-retry behavior. A branch that is absent or carries no work beyond
/// the base is NEVER treated as durable: legitimacy over cleverness, a
/// missing artifact must not silently skip the agent.
///
/// A fresh attempt is CUT at `seed` — the newest archived
/// `<prefix>/<id>-rejected-…` branch whose committed work the task's CURRENT
/// scope covers (GitHub #12, spec:
/// lifecycle/interrupted-work-is-kept-and-resumed) — so the paid wip is
/// physically present in the worktree instead of only findable by listing
/// branches, and the prompt's "seeded" claim matches reality. `seed` falls
/// back to the pinned start point (or `HEAD`) when there is no seed. The
/// archive itself is untouched: cutting a fresh `<prefix>/<id>` from its tip
/// leaves the archive in place until the attempt succeeds.
pub(crate) fn materialize_worktree(
    repo: &Path,
    wt_root: &Path,
    id: &str,
    prefix: &str,
    pinned: Option<&str>,
    seed: Option<&str>,
) -> crate::execute::error::Result<(worktree::Worktree, bool)> {
    use crate::execute::error::Error;
    if attempt_branch_is_durable(repo, prefix, id, pinned) {
        return worktree::attach(repo, wt_root, id, prefix)
            .map(|w| (w, true))
            .map_err(Error::Git);
    }
    worktree::create_from(repo, wt_root, id, prefix, seed.or(pinned))
        .map(|w| (w, false))
        .map_err(Error::Git)
}

/// The base branch a fresh attempt is cut from (spec:
/// worktree/merge-target-is-pinned-per-attempt): the branch pinned for the
/// task's repository in `repos.json` when there is one, else the checkout's
/// current branch observed right here. `Err` = the attempt fails through
/// the worktree error path (an unpinned checkout on a detached HEAD has no
/// nameable base to record or merge into).
pub(crate) fn attempt_base_branch(
    cfg: &crate::config::Config,
    task: &crate::config::Task,
    repo: &Path,
) -> crate::execute::error::Result<String> {
    match cfg.repo_branch(&task.repo) {
        Some(b) => Ok(b),
        None => worktree::current_branch(repo).map_err(crate::execute::error::Error::Git),
    }
}

/// Does the task's attempt branch carry committed work (exists and is ahead
/// of the base)? Then the next attempt is a gate-only retry on that work
/// (`materialize_worktree` attaches instead of creating) — and no agent
/// runs, so decision-layer routing never applies to it (ADR-18). The base
/// is the attempt's own: the repository's pinned branch when there is one,
/// else the checkout's current branch.
pub(crate) fn attempt_branch_is_durable(
    repo: &Path,
    prefix: &str,
    id: &str,
    pinned: Option<&str>,
) -> bool {
    let branch = format!("{prefix}/{id}");
    let base = match pinned {
        Some(b) => b.to_string(),
        // Cannot even name the base branch → prove nothing, run the agent.
        None => match worktree::current_branch(repo) {
            Ok(b) => b,
            Err(_) => return false,
        },
    };
    worktree::branch_exists(repo, &branch)
        && matches!(worktree::commits_ahead(repo, &base, &branch), Ok(n) if n > 0)
}

/// The merge-target commit the attempt branch was cut from: `git
/// merge-base <merge target> HEAD`, run in the attempt worktree BEFORE the
/// merge (spec: state/receipt-provenance). Trusted git op (af's own), so
/// the full environment is inherited — same invocation style as
/// [`changed_paths`]. `None` when git cannot answer (the receipt stays
/// honest rather than inventing a commit).
pub(crate) fn merge_base(wt_path: &Path, base_branch: &str) -> Option<String> {
    let out = crate::subprocess::run(
        "git",
        &[
            "merge-base".to_string(),
            base_branch.to_string(),
            "HEAD".to_string(),
        ],
        Some(wt_path),
        &[],
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(300),
    );
    if !out.passed() {
        return None;
    }
    Some(out.stdout.trim().to_string())
}

/// What a previous attempt of THIS task left behind that the next attempt
/// can start from, and whether that work is already in the worktree.
///
/// A capped or interrupted attempt archives its committed work on a
/// `<prefix>/<id>-rejected-…` branch and then has that branch (and its
/// worktree) cleared. Without this, the next attempt starts from an empty
/// tree and re-derives work it already paid for — the single largest waste
/// in the af-evidence campaign (ISSUE-5A attempt 1 hit the turn cap with
/// five healthy wip commits; the continuation re-derived them).
///
/// Seeding is decided WITHOUT the acceptance gate: the gate runs at the end
/// of the attempt like any other work, and a seed is judged by it like any
/// other commit. Scope decides seedability — an archive whose changed paths
/// the task's CURRENT `scope` does not cover is never seeded, because
/// seeding it would put out-of-scope work into the attempt (the same rule
/// pre-dispatch reuse applies, through the same [`scope_violations`]
/// matcher the scheduler enforces with).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seed {
    /// The archive to start the attempt branch at.
    pub branch: String,
    /// `true` when the worktree was CUT at that branch (the commits are
    /// already present, so the prompt must not tell the agent to restore
    /// them); `false` when the archive exists but was NOT seeded (the agent
    /// has to restore it by hand).
    pub seeded: bool,
}

/// The newest archive of `id` whose committed work the task's CURRENT scope
/// covers, as a seed for a FRESH worktree. `None` when there is no archive
/// or none of them is in scope.
///
/// `base` is the branch the archive's changed paths are measured against —
/// the same base the attempt's own scope check uses, so a path that is in
/// scope for the attempt is in scope for the seed. Best-effort: a git error
/// yields `None` (no seed), never a failed attempt — losing a seed costs
/// time, losing an attempt costs money.
pub fn seed_from_archives(
    repo: &Path,
    prefix: &str,
    id: &str,
    scope: &[String],
    base: Option<&str>,
) -> Option<Seed> {
    let branches = worktree::archived_branches(repo, prefix);
    let archive = worktree::newest_archived_branch(&branches, prefix, id)?;
    let base = base.unwrap_or("HEAD");
    // The archive's own changed paths, measured against the attempt's base.
    // A branch with no commits beyond base has nothing to seed.
    let ahead = git_ahead(repo, base, &archive)?;
    if ahead == 0 {
        return None;
    }
    let changed = changed_paths_of_branch(repo, base, &archive)?;
    if !scope_violations(&changed, scope).is_empty() {
        return None;
    }
    Some(Seed {
        branch: archive,
        seeded: true,
    })
}

/// Run one read-only git query against `repo` and return its trimmed stdout.
/// `None` on any git failure: every caller here treats a seed as a courtesy,
/// so a git error costs an opportunity, never an attempt.
fn git_query(repo: &Path, args: &[&str]) -> Option<String> {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = crate::subprocess::run(
        "git",
        &owned,
        Some(repo),
        // LC_ALL=C, like every other git call here: a de_DE orchestrator
        // must not change what these queries return.
        &[("LC_ALL".to_string(), "C".to_string())],
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(60),
    );
    if !out.passed() {
        return None;
    }
    Some(out.stdout.trim().to_string())
}

/// Commits `branch` has beyond `base` (0 when it has none). `None` on a git
/// error.
fn git_ahead(repo: &Path, base: &str, branch: &str) -> Option<u32> {
    git_query(repo, &["rev-list", "--count", &format!("{base}..{branch}")])?
        .parse()
        .ok()
}

/// Paths `branch` changes relative to `base` — the archive equivalent of
/// [`changed_paths`], which reads a checked-out worktree.
fn changed_paths_of_branch(repo: &Path, base: &str, branch: &str) -> Option<Vec<String>> {
    git_query(
        repo,
        &["diff", "--name-only", &format!("{base}...{branch}")],
    )
    .map(|out| {
        out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
}
