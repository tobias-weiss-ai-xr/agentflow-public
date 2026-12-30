//! Worktree: git worktree create/remove/branch-delete and serialized merges
//! via the git CLI (spec: worktree).

use crate::subprocess::{self, CmdOut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One in-process lock guards ALL merges (merge serialization).
/// ponytail: global lock, not per-repo — correct for any repo count; keyed
/// per-repo locks if cross-repo merge throughput ever matters.
#[derive(Debug, Clone, Default)]
pub struct MergeLocks(Arc<Mutex<()>>);

impl MergeLocks {
    pub fn new() -> Self {
        MergeLocks(Arc::new(Mutex::new(())))
    }
}

#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
}

fn git(repo: &Path, args: &[&str]) -> CmdOut {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    // LC_ALL=C pins git's message catalogue: downstream classifiers match on
    // English substrings ("already prepared"/"already exists"/"not a git
    // repository"). On a de_DE orchestrator a routine `worktree add` printed
    // "Bereite Arbeit …" and the classifier read it as a fatal NonZero
    // failure — BS-VENDOR burned its full attempt budget that way (2026-12-05).
    let env = vec![("LC_ALL".to_string(), "C".to_string())];
    subprocess::run(
        "git",
        &args,
        Some(repo),
        &env,
        subprocess::EnvMode::Inherit, // af's own git ops are trusted
        Duration::from_secs(300),
    )
}

pub fn is_repo(repo: &Path) -> bool {
    git(repo, &["rev-parse", "--git-dir"]).passed()
}

/// Current branch of the repo's main checkout (used as merge base).
pub fn current_branch(repo: &Path) -> Result<String, String> {
    let out = git(repo, &["symbolic-ref", "--short", "HEAD"]);
    if out.passed() {
        Ok(out.stdout.trim().to_string())
    } else {
        Err(format!(
            "cannot determine current branch in {}",
            repo.display()
        ))
    }
}

/// Cut a worktree with a fresh branch `<prefix>/<id>` from the checkout's
/// current `HEAD` (the long-standing contract; every existing caller).
/// See [`create_from`] for the pinned start point the attempt path uses.
pub fn create(repo: &Path, wt_root: &Path, id: &str, prefix: &str) -> Result<Worktree, String> {
    create_from(repo, wt_root, id, prefix, None)
}

/// Cut a worktree with a fresh branch `<prefix>/<id>` for the attempt. The
/// branch starts at `start`: the base branch PINNED for the task's
/// repository (`repos.json` object form) when there is one, `None` = the
/// checkout's current `HEAD` (spec: worktree/merge-target-is-pinned-per-
/// attempt). A pinned branch that does not exist fails here, naming the
/// repository and the branch — the attempt's own worktree error path.
pub fn create_from(
    repo: &Path,
    wt_root: &Path,
    id: &str,
    prefix: &str,
    start: Option<&str>,
) -> Result<Worktree, String> {
    if !is_repo(repo) {
        return Err(format!("{} is not a git repository", repo.display()));
    }
    let branch = format!("{prefix}/{id}");
    let path = wt_root.join(id);
    // Operator-supplied AF_STATE_DIR bytes are not guaranteed UTF-8; refuse
    // with a named error instead of panicking at `to_str().unwrap()`.
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("worktree path is not valid UTF-8: {}", path.display()))?;
    std::fs::create_dir_all(wt_root).map_err(|e| e.to_string())?;
    if path.exists() {
        // Stale worktree from a dead run: clear it before adding.
        let _ = std::fs::remove_dir_all(&path);
    }
    // Drop a stale branch of the same name if it exists.
    // Prune stale worktree registrations first: a raw-deleted worktree
    // directory still holds its branch "checked out" in git's metadata,
    // which would make the branch -D below (and thus the add) fail.
    let _ = git(repo, &["worktree", "prune"]);
    let _ = git(repo, &["branch", "-D", &branch]);
    let start = start.unwrap_or("HEAD");
    let out = git(repo, &["worktree", "add", "-b", &branch, path_str, start]);
    if !out.passed() {
        return Err(format!(
            "worktree add failed ({:?}): branch {branch} from {start} in {}: {}",
            out.kind,
            repo.display(),
            out.combined().trim()
        ));
    }
    Ok(Worktree { path, branch })
}

/// Best-effort removal: worktree + branch. Never fails the caller.
pub fn remove(repo: &Path, wt: &Worktree) {
    // A non-UTF8 worktree path (operator-supplied state dir) must degrade to
    // skipping the git call, not panicking the orchestrator thread.
    if let Some(p) = wt.path.to_str() {
        let _ = git(repo, &["worktree", "remove", "--force", p]);
    }
    let _ = git(repo, &["branch", "-D", &wt.branch]);
}

/// Remove ONLY the worktree directory; the branch and its committed work
/// survive. The gate-failure cleanup: the agent's committed change is the
/// durable `AgentDone` evidence, so only the checkout is dropped — the
/// retry re-attaches to the branch via [`attach`] and never re-pays the
/// agent. Best-effort, never fails the caller.
pub fn remove_worktree_only(repo: &Path, wt: &Worktree) {
    // Non-UTF8 path: skip the git call instead of panicking (see [`remove`]).
    if let Some(p) = wt.path.to_str() {
        let _ = git(repo, &["worktree", "remove", "--force", p]);
    }
}

/// Keep a COPY of `branch`'s tip under a fresh, discoverable name so the work
/// an attempt paid for survives the cleanup that follows a failure, without
/// disturbing the original branch (the retry MUST still start clean from the
/// current base). With `Some(attempt)` the name is
/// `<branch>-rejected-<attempt>-<now>`; with `None` it stays the legacy
/// `<branch>-rejected-<now>` (startup heal has no attempt to name). A `-<n>`
/// suffix is appended when the first choice is already taken. Returns the new
/// branch name. Never fails the caller: a git error or a name collision that
/// cannot be resolved yields `None`, because the attempt's own failure is the
/// story and archiving is a courtesy.
pub fn archive_branch(repo: &Path, branch: &str, attempt: Option<u32>, now: u64) -> Option<String> {
    // Nothing to preserve when the branch is already gone.
    if !branch_exists(repo, branch) {
        return None;
    }
    let base = match attempt {
        Some(a) => format!("{branch}-rejected-{a}-{now}"),
        None => format!("{branch}-rejected-{now}"),
    };
    let mut name = base.clone();
    let mut n: u64 = 1;
    // The collision walk is BOUNDED: a real collision resolves within a step
    // or two, and a git that persistently cannot create the copy (a corrupt
    // ref that still resolves so every `git branch <new> <branch>` fails, an
    // unwritable refs dir, …) must degrade to the documented `None` instead
    // of spinning on a fresh git subprocess per candidate name forever.
    const MAX_COLLISIONS: u64 = 100;
    loop {
        // A COPY (`git branch <new> <branch>`), never a rename — the
        // original branch is left untouched so the existing cleanup and the
        // retry are unaffected. Pick the next free `-<n>` name when the
        // requested one already exists; a git error or an unresolvable
        // collision falls through to `None`.
        if !branch_exists(repo, &name) && git(repo, &["branch", &name, branch]).passed() {
            return Some(name);
        }
        if n > MAX_COLLISIONS {
            return None;
        }
        name = format!("{base}-{n}");
        n += 1;
    }
}

/// The parsed fields of an archived rejected branch name built by
/// [`archive_branch`]: `<prefix>/<id>-rejected-<attempt>-<unix-ts>` (plus an
/// optional `-<n>` collision suffix), or the legacy
/// `<prefix>/<id>-rejected-<unix-ts>` where `attempt` is `0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedBranch {
    pub task_id: String,
    /// 1-based attempt number the archive was named for; `0` for a legacy
    /// archive whose name carries no attempt.
    pub attempt: u32,
    /// Unix seconds the archiver wrote.
    pub ts: u64,
    /// The `-<n>` collision suffix (0 when the first choice of name was free).
    pub collision: u64,
}

/// [`archive_branch`] writes real wall-clock seconds (well past 2001), so a
/// numeric tail field `>= 1_000_000_000` is the ts and the field just before
/// it is the attempt. This is what lets the parser tell the current
/// `<attempt>-<ts>` form apart from the legacy `<ts>` / `<ts>-<n>` forms
/// without a format flag.
const TS_FLOOR: u64 = 1_000_000_000;

/// Recover the task id from an archived rejected branch name built by
/// [`archive_branch`]. Returns `None` for anything that is not an archived
/// rejected branch of `prefix` — a plain branch (`tf/x`), a foreign prefix
/// (`other/x-rejected-1`), or a malformed tail. See
/// [`parse_archived_branch`] for the accepted forms.
pub fn archived_task_id(branch: &str, prefix: &str) -> Option<String> {
    parse_archived_branch(branch, prefix).map(|a| a.task_id)
}

/// Parse an archived rejected branch name built by [`archive_branch`] into
/// its fields. Accepts the current
/// `<prefix>/<id>-rejected-<attempt>-<unix-ts>` form (plus a `-<n>` collision
/// suffix) and the legacy `<prefix>/<id>-rejected-<unix-ts>` form (plus
/// `-<n>`, where `attempt` is `0`). Returns `None` for anything that is not
/// an archived rejected branch of `prefix` — a plain branch (`tf/x`), a
/// foreign prefix (`other/x-rejected-1`), or a malformed tail.
///
/// Task ids contain hyphens (`r11-measured-cost`), so the parser cannot count
/// hyphens: it locates the LAST `-rejected-` marker (everything after it is a
/// numeric tail the archiver generated). A one-field tail is a legacy `<ts>`;
/// a two-field tail is either the current `<attempt>-<ts>` (when the second
/// field is a real ts `>= 1_000_000_000`) or a legacy `<ts>-<n>`; a
/// three-field tail is the current `<attempt>-<ts>-<n>` and requires a real
/// ts. This is why `tf/x-rejected-1-2` yields the legacy ts `1`, not the
/// attempt `1`, and `tf/x-rejected-1-2-3` is rejected.
pub fn parse_archived_branch(branch: &str, prefix: &str) -> Option<ArchivedBranch> {
    let rest = branch.strip_prefix(prefix)?.strip_prefix('/')?;
    const MARKER: &str = "-rejected-";
    let at = rest.rfind(MARKER)?;
    let id = &rest[..at];
    if id.is_empty() {
        return None;
    }
    let tail = &rest[at + MARKER.len()..];
    let parts: Vec<&str> = tail.split('-').collect();
    if !parts.iter().all(|p| is_digits(p)) {
        return None;
    }
    let num = |s: &str| s.parse::<u64>().ok();
    match parts.as_slice() {
        [ts] => Some(ArchivedBranch {
            task_id: id.to_string(),
            attempt: 0,
            ts: num(ts)?,
            collision: 0,
        }),
        [a, b] => {
            let (a, b) = (num(a)?, num(b)?);
            if b >= TS_FLOOR && a < TS_FLOOR {
                // Current form: <attempt>-<ts>.
                Some(ArchivedBranch {
                    task_id: id.to_string(),
                    attempt: u32::try_from(a).ok()?,
                    ts: b,
                    collision: 0,
                })
            } else {
                // Legacy collision: <ts>-<n>.
                Some(ArchivedBranch {
                    task_id: id.to_string(),
                    attempt: 0,
                    ts: a,
                    collision: b,
                })
            }
        }
        [attempt, ts, n] => {
            let (attempt, ts, n) = (num(attempt)?, num(ts)?, num(n)?);
            if ts < TS_FLOOR {
                return None;
            }
            Some(ArchivedBranch {
                task_id: id.to_string(),
                attempt: u32::try_from(attempt).ok()?,
                ts,
                collision: n,
            })
        }
        _ => None,
    }
}

/// A non-empty run of ASCII digits (the numeric tail fields the archiver
/// writes).
fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Every local branch under `<prefix>/` in `repo`, as full short names
/// (deterministic input for [`newest_archived_branch`]). A git error yields
/// an empty list — selection is best-effort, never fatal.
pub fn archived_branches(repo: &Path, prefix: &str) -> Vec<String> {
    let out = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            &format!("refs/heads/{prefix}/"),
        ],
    );
    if !out.passed() {
        return Vec::new();
    }
    out.stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// The NEWEST archived rejected branch for task `id` among `branches`,
/// decided PURESTLY by parsing the numeric `<ts>` (then the attempt number,
/// then the `-<n>` collision suffix) — never by git's output order and never
/// by committer dates, so the same branch set always selects the same branch.
/// Returns the full branch name. Foreign prefixes and non-rejected names are
/// ignored by [`parse_archived_branch`].
pub fn newest_archived_branch(branches: &[String], prefix: &str, id: &str) -> Option<String> {
    branches
        .iter()
        .filter_map(|b| {
            parse_archived_branch(b, prefix)
                .filter(|a| a.task_id == id)
                .map(|a| (a.ts, a.attempt, a.collision, b.clone()))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)))
        .map(|(_, _, _, b)| b)
}

/// The NEWEST archived rejected branch for task `id` whose parsed attempt is
/// exactly `attempt`, decided PURELY by parsing the numeric `<ts>` (then the
/// collision suffix) — never by git's output order and never by committer
/// dates. `attempt` may be `0` to select a legacy archive with no attempt in
/// its name. Foreign prefixes, other tasks and non-rejected names are ignored
/// by [`parse_archived_branch`]. Returns the full branch name.
pub fn archived_branch_for_attempt(
    branches: &[String],
    prefix: &str,
    id: &str,
    attempt: u32,
) -> Option<String> {
    branches
        .iter()
        .filter_map(|b| {
            parse_archived_branch(b, prefix)
                .filter(|a| a.task_id == id && a.attempt == attempt)
                .map(|a| (a.ts, a.collision, b.clone()))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)))
        .map(|(_, _, b)| b)
}

/// Does `branch` exist as a local branch in `repo`?
pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .passed()
}

/// Commits on `branch` not reachable from `base` (`git rev-list --count
/// base..branch`). Err when git cannot answer (e.g. a missing branch).
pub fn commits_ahead(repo: &Path, base: &str, branch: &str) -> Result<u64, String> {
    let out = git(repo, &["rev-list", "--count", &format!("{base}..{branch}")]);
    if !out.passed() {
        return Err(format!(
            "cannot count commits {base}..{branch}: {}",
            out.combined().trim()
        ));
    }
    out.stdout
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("cannot parse rev-list count for {base}..{branch}: {e}"))
}

/// Any uncommitted change (staged, unstaged, or untracked) in the worktree
/// at `path`? `git status --porcelain` is non-empty exactly when the tree
/// differs from its HEAD. An unreadable status is an error, never "clean".
pub fn is_dirty(path: &Path) -> Result<bool, String> {
    Ok(first_dirty_path(path)?.is_some())
}

/// The first path `git status --porcelain` reports for the worktree at
/// `path` (the `XY <path>` record's path), `None` when clean. Unreadable
/// status is an error, never "clean" — callers fail safe.
pub fn first_dirty_path(path: &Path) -> Result<Option<String>, String> {
    let out = git(path, &["status", "--porcelain"]);
    if !out.passed() {
        return Err(format!(
            "cannot read worktree status in {}: {}",
            path.display(),
            out.combined().trim()
        ));
    }
    // `XY <path>` (XY = two status columns, e.g. ` M`, `??`). Renames read
    // `R  old -> new`; the new path is what the operator would recognise.
    Ok(out
        .stdout
        .lines()
        .map(str::trim_end)
        .find(|l| !l.trim().is_empty())
        .map(|l| l[3..].trim().to_string()))
}

/// Make the agent's work DURABLE on the attempt branch: commit every
/// uncommitted change in the worktree at `path` so the scope check, the
/// acceptance gate and the merge all judge exactly the same committed tree.
/// A clean worktree is a no-op. Never passes `--no-verify`: the operator's
/// git hooks are theirs to run (a hook that rejects the work fails the
/// attempt, which is the honest outcome). An error carries git's output so
/// the caller can name the reason.
pub fn commit_all(path: &Path, msg: &str) -> Result<(), String> {
    if !is_dirty(path)? {
        return Ok(());
    }
    let add = git(path, &["add", "-A"]);
    if !add.passed() {
        return Err(add.combined().trim().to_string());
    }
    let commit = git(path, &["commit", "-m", msg]);
    if !commit.passed() {
        return Err(commit.combined().trim().to_string());
    }
    Ok(())
}

/// Attach a worktree to an EXISTING branch — the gate-only-retry
/// counterpart of [`create`]: the branch is never deleted or recreated,
/// because the agent's committed work on it is exactly what the retry must
/// preserve (a gate failure must not discard paid agent work). Any leftover
/// dir/registration at `wt_root/<id>` is cleared first so the branch can be
/// checked out fresh from its own tip.
pub fn attach(repo: &Path, wt_root: &Path, id: &str, prefix: &str) -> Result<Worktree, String> {
    attach_existing(repo, wt_root, id, &format!("{prefix}/{id}"))
}

/// Attach a worktree to an arbitrary EXISTING branch at `wt_root/<id>` —
/// the [`attach`] generalisation used by `af recover` to check out an
/// archived rejected branch for re-validation. The branch is never created
/// or moved: the committed work it points at is exactly what re-validation
/// must preserve. Any leftover dir/registration at `wt_root/<id>` is cleared
/// first so the branch can be checked out fresh from its own tip.
pub fn attach_existing(
    repo: &Path,
    wt_root: &Path,
    id: &str,
    branch: &str,
) -> Result<Worktree, String> {
    if !is_repo(repo) {
        return Err(format!("{} is not a git repository", repo.display()));
    }
    let path = wt_root.join(id);
    // Non-UTF8 bytes in the operator-supplied state dir: named Err, not a
    // panic (same contract as [`create_from`]).
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("worktree path is not valid UTF-8: {}", path.display()))?;
    if path.exists() {
        let _ = git(repo, &["worktree", "remove", "--force", path_str]);
        let _ = std::fs::remove_dir_all(&path);
    }
    std::fs::create_dir_all(wt_root).map_err(|e| e.to_string())?;
    // Prune stale registrations (same reason as `create`) so the branch is
    // free to check out in the new worktree.
    let _ = git(repo, &["worktree", "prune"]);
    let out = git(repo, &["worktree", "add", path_str, branch]);
    if !out.passed() {
        return Err(format!(
            "worktree attach failed ({:?}): {}",
            out.kind,
            out.combined().trim()
        ));
    }
    Ok(Worktree {
        path,
        branch: branch.to_string(),
    })
}

/// Serialized merge of `branch` into the repo's current checkout branch,
/// with NO pin check — the long-standing contract every existing caller
/// outside the attempt path relies on. The ATTEMPT merge path uses
/// [`merge_onto`], which verifies the checkout really is the base branch
/// the attempt was cut from before anything runs.
///
/// On conflict: aborts the merge and returns an error (never force-pushes).
/// Pre-flight: a dirty merge target is refused BEFORE `git merge` runs — the
/// operator's working tree is never touched (nothing to stash, nothing to
/// abort) and the attempt is preserved for recovery once the tree is clean.
/// World-Office lesson (2026-11-24): 6 gate-passing 30-minute runs were
/// lost to `Your local changes would be overwritten by merge`.
///
/// Returns the id of the merge commit it created (`Ok(commit)`), read while
/// the merge lock is STILL held so a concurrent merge in another repo-task
/// cannot move HEAD between the merge and the read — receipts record this id
/// as their `commit` (spec: state/receipt-provenance).
pub fn merge(repo: &Path, branch: &str, locks: &MergeLocks, msg: &str) -> Result<String, String> {
    let base = current_branch(repo)?;
    merge_onto(repo, branch, &base, locks, msg)
}

/// Serialized merge of `branch` into the repo's checkout, which MUST be
/// `base_branch` — the base branch the attempt was cut from (spec:
/// worktree/merge-target-is-pinned-per-attempt). The base-branch
/// guard runs FIRST, before the dirty check: on a checkout that has moved
/// to another branch NOTHING runs and NOTHING is touched — no `git merge`,
/// no abort, no working-tree change — and the error names both branches
/// (`merge target moved: <repo> is on '<current>', this attempt was cut
/// from '<pinned>'; check out '<pinned>' before af merges`).
/// On conflict: aborts the merge and returns an error (never force-pushes).
/// Pre-flight: a dirty merge target is refused BEFORE `git merge` runs — the
/// operator's working tree is never touched (nothing to stash, nothing to
/// abort) and the attempt is preserved for recovery once the tree is clean.
/// World-Office lesson (2026-11-24): 6 gate-passing 30-minute runs were
/// lost to `Your local changes would be overwritten by merge`.
///
/// Returns the id of the merge commit it created (`Ok(commit)`), read while
/// the merge lock is STILL held so a concurrent merge in another repo-task
/// cannot move HEAD between the merge and the read — receipts record this id
/// as their `commit` (spec: state/receipt-provenance).
pub fn merge_onto(
    repo: &Path,
    branch: &str,
    base_branch: &str,
    locks: &MergeLocks,
    msg: &str,
) -> Result<String, String> {
    let _guard = locks.0.lock().unwrap_or_else(|p| p.into_inner());
    let current = current_branch(repo)?;
    if current != base_branch {
        return Err(format!(
            "merge target moved: {} is on '{current}', this attempt was cut from '{base_branch}'; check out '{base_branch}' before af merges",
            repo.display()
        ));
    }
    if let Some(p) = first_dirty_path(repo)? {
        return Err(format!(
            "merge target is dirty ({p}); commit or stash before af merges"
        ));
    }
    // World-Office lesson (2026-12-11, wo-odt-fidelity/O-REMEASURE): the merge target is
    // "whatever the main checkout happens to be on", and a worker can move it. When the
    // checkout sat on the TASK branch, the merge succeeded, the post-merge ancestry check
    // (`merge-base --is-ancestor <branch> HEAD`, with HEAD == <branch>) passed TAUTOLOGICALLY,
    // and the campaign's base branch never advanced — `git push origin main` then reported
    // "Everything up-to-date" while the base was a commit behind. Refuse the ambiguous case:
    // merging a branch into ITSELF is never what a campaign meant.
    if let Ok(head) = current_branch(repo) {
        if head == branch {
            return Err(format!(
                "merge target is the task branch itself ({branch}); the main checkout of {} is \
                 not on the campaign base — check it out onto the base and re-run (a merge \
                 would land on {branch} and leave the base behind)",
                repo.display()
            ));
        }
    }
    let out = git(repo, &["merge", "--no-ff", branch, "-m", msg]);
    if out.passed() {
        return head_sha(repo);
    }
    let detail = out.combined().trim().to_string();
    let _ = git(repo, &["merge", "--abort"]);
    Err(format!("merge of {branch} failed: {detail}"))
}

/// The SHA-1 of the repo's current checkout HEAD (`git rev-parse HEAD`) —
/// the merge target head a conflict retry rebases the attempt branch onto.
/// Err when git cannot answer (e.g. a detached/empty repo).
pub fn head_sha(repo: &Path) -> Result<String, String> {
    let out = git(repo, &["rev-parse", "HEAD"]);
    if out.passed() {
        Ok(out.stdout.trim().to_string())
    } else {
        Err(format!(
            "cannot determine HEAD in {}: {}",
            repo.display(),
            out.combined().trim()
        ))
    }
}

/// The full SHA-1 `branch` currently points at in `repo`.
pub fn branch_sha(repo: &Path, branch: &str) -> Result<String, String> {
    let out = git(repo, &["rev-parse", branch]);
    if out.passed() {
        Ok(out.stdout.trim().to_string())
    } else {
        Err(format!(
            "cannot determine sha of {branch} in {}: {}",
            repo.display(),
            out.combined().trim()
        ))
    }
}

/// Force `branch` back to `sha` (`git update-ref`), undoing whatever a
/// failed conflict retry did to the ref. Belt-and-braces: `git rebase
/// --abort` already restores the branch in the worktree, but the ref is
/// restored explicitly too so the archived copy the failure path leaves
/// behind is guaranteed to preserve the attempt's original commits. Never
/// fails the caller.
pub fn restore_branch(repo: &Path, branch: &str, sha: &str) {
    let _ = git(repo, &["update-ref", &format!("refs/heads/{branch}"), sha]);
}

/// Classify a failed `git merge` output carry (the `detail` of the
/// `merge of <branch> failed: <detail>` error [`merge`] returns) as a merge
/// CONFLICT rather than any other git error. `worktree::merge`'s git helper
/// pins `LC_ALL=C`, so the English markers are stable: git prints
/// `CONFLICT (content): …` for every conflicted path and closes with
/// `Automatic merge failed; fix conflicts and then commit the result.`.
pub fn merge_conflict(message: &str) -> bool {
    message.contains("CONFLICT") || message.contains("Automatic merge failed")
}

/// One retry of a conflicting attempt merge (spec: worktree/merge-conflict-
/// auto-retry): rebase the attempt branch — checked out in the worktree at
/// `wt_path` — onto the merge target head `onto`. Run INSIDE the attempt
/// worktree (`git rebase` replays the checked-out branch's commits).
///
/// On failure the merge state must never be left behind: `git rebase
/// --abort` clears the in-progress rebase and, together with
/// [`restore_branch`], restores the attempt branch to its pre-retry sha so
/// the failure path archives the attempt's ORIGINAL commits. Returns the
/// rebase error (the caller keeps the ORIGINAL merge error as the failure
/// reason).
pub fn rebase_attempt_onto(
    repo: &Path,
    wt_path: &Path,
    branch: &str,
    onto: &str,
) -> Result<(), String> {
    let original = branch_sha(repo, branch)?;
    let out = git(wt_path, &["rebase", onto]);
    if out.passed() {
        return Ok(());
    }
    let detail = out.combined().trim().to_string();
    let _ = git(wt_path, &["rebase", "--abort"]);
    restore_branch(repo, branch, &original);
    Err(format!("rebase of {branch} onto {onto} failed: {detail}"))
}

/// One attempt's merge with the merge-conflict auto-retry (spec:
/// worktree/merge-conflict-auto-retry). This is THE attempt-merge entry
/// point: only the gate-passing-ATTEMPT merge path calls it; recover/clean/
/// reuse keep calling the bare [`merge`] and never see a retry.
///
/// Exactly one automatic recovery is attempted before the attempt is judged
/// failed:
/// 1. the plain serialized merge ([`merge`]);
/// 2. on a CONFLICT (the failed merge is already aborted by [`merge`]):
///    record the attempt branch's original sha, rebase the attempt branch
///    onto the current merge target head inside the ATTEMPT worktree;
/// 3. re-run the task's acceptance gate in the REBASED worktree through the
///    SAME path a normal attempt uses (`accept` + `gate_env` +
///    `accept_timeout` + `gate_replay`, spec: lifecycle/gate-replay);
/// 4. retry the merge once.
///
/// Any failure — rebase conflict, gate failure, a second merge conflict —
/// restores the attempt branch to its original sha, journals the
/// `merge_retry` phase (when `store`/`id` are supplied), and returns the
/// ORIGINAL merge error so the caller archives and cleans up exactly as
/// today. `Ok(commit)` means the (possibly retried) merge succeeded and
/// names the merge commit it created.
#[allow(clippy::too_many_arguments)] // the whole retry bundle, one call site
pub fn merge_with_conflict_retry(
    repo: &Path,
    wt: &Worktree,
    base_branch: &str,
    locks: &MergeLocks,
    msg: &str,
    accept: Option<&str>,
    gate_env: &[(String, String)],
    accept_timeout: Duration,
    gate_replay: bool,
    store: Option<&crate::state::Store>,
    id: &str,
) -> Result<String, String> {
    let attempt_merge = || merge_onto(repo, &wt.branch, base_branch, locks, msg);
    let original = match attempt_merge() {
        Ok(commit) => return Ok(commit),
        Err(e) => e,
    };
    // Only a real CONFLICT is worth one rebase+gate+re-merge recovery; any
    // other merge failure (dirty target, hook refusal, …) fails as today.
    if !merge_conflict(&original) {
        return Err(original);
    }
    // Journal the `merge_retry` phase (spec: state/attempt-phase-journal).
    if let Some(store) = store {
        let mut m = store.load();
        m.entry(id.to_string()).or_default().phase = Some(crate::state::AttemptPhase::MergeRetry);
        let _ = store.save(&m);
    }
    let pre_retry = branch_sha(repo, &wt.branch).unwrap_or_default();
    let target = match head_sha(repo) {
        Ok(t) => t,
        Err(_) => return Err(original),
    };
    if let Err(_rebase_err) = rebase_attempt_onto(repo, &wt.path, &wt.branch, &target) {
        return Err(original);
    }
    // Re-run the acceptance gate in the REBASED worktree — the same path a
    // normal attempt's gate uses, so `AF_GATE_REPLAY` and co. behave
    // identically (spec: lifecycle/gate-replay).
    let gate_ok = match accept {
        None => true,
        Some(accept) => {
            crate::gate::run_accept(accept, &wt.path, gate_env, accept_timeout, gate_replay)
                .passed()
        }
    };
    if !gate_ok {
        restore_branch(repo, &wt.branch, &pre_retry);
        return Err(original);
    }
    // Retry the merge ONCE (spec scenario `at most one retry`). A second
    // conflict (or any failure) is final, with the ORIGINAL merge error.
    match attempt_merge() {
        Ok(commit) => Ok(commit),
        Err(_second) => {
            restore_branch(repo, &wt.branch, &pre_retry);
            Err(original)
        }
    }
}

/// Startup self-heal: remove worktrees whose task is not currently running
/// (dead attempts / prior crashes). Tries every repo (multi-repo, ADR-11):
/// `git worktree remove` fails harmlessly in repos that don't own the dir.
///
/// Before a stale branch is deleted, its committed work is archived under
/// `<branch>-rejected-<now>` ([`archive_branch`]) so an interrupted attempt —
/// the orchestrator was killed mid-flight, or the task is no longer marked
/// running — does not silently lose the agent's commits. Preserving is
/// best-effort and never fatal, and the running-task rule is unchanged: a
/// task still marked running is never touched.
pub fn heal(
    repos: &[(String, PathBuf)],
    wt_root: &Path,
    branch_prefix: &str,
    running_ids: &[String],
) {
    let Ok(rd) = std::fs::read_dir(wt_root) else {
        return;
    };
    for e in rd.flatten() {
        let id = e.file_name().to_string_lossy().to_string();
        if running_ids.iter().any(|r| r == &id) {
            continue;
        }
        for (_, repo) in repos {
            let branch = format!("{branch_prefix}/{id}");
            // Preserve the branch's committed work BEFORE it is removed:
            // the stale worktree is exactly the "af was killed mid-attempt"
            // case, where the agent may have committed real work.
            archive_stale_branch(repo, &branch);
            // Non-UTF8 entry name: skip the git call instead of panicking —
            // heal is best-effort and never fails (or crashes) the caller.
            if let Some(p) = e.path().to_str() {
                let _ = git(repo, &["worktree", "remove", "--force", p]);
            }
            let _ = git(repo, &["branch", "-D", &branch]);
        }
    }
}

/// Best-effort preservation of a stale branch's committed work before
/// [`heal`] deletes it. Archives a COPY under `<branch>-rejected-<now>` only
/// when `branch` exists AND carries commits beyond the repo's current branch
/// (a fresh worktree with no work must not leave a meaningless ref). Never
/// fails the caller: an unanswerable base (`detached HEAD`, missing branch,
/// git error) preserves nothing — deletion still proceeds.
fn archive_stale_branch(repo: &Path, branch: &str) {
    let Ok(base) = current_branch(repo) else {
        return;
    };
    if !matches!(commits_ahead(repo, &base, branch), Ok(n) if n > 0) {
        return;
    }
    let _ = archive_branch(repo, branch, None, crate::state::now_ts());
}

/// Best-effort removal of every worktree dir under `wt_root` at startup.
pub fn clean_all(wt_root: &Path) {
    let _ = std::fs::remove_dir_all(wt_root);
}

/// Best-effort removal of a SINGLE branch (`git branch -D`): the post-merge
/// attempt teardown (spec: lifecycle/attempt-branch-deleted-after-merge).
/// Mirrors [`archive_branch`]'s error tolerance — a git error NEVER fails the
/// caller: the merge commit already lives on the base branch and the receipt
/// records its id, so the attempt branch carries no unique provenance. A
/// missing branch is not an error (the cleanup path may have removed it);
/// returns true when the ref is gone afterwards.
pub fn drop_branch(repo: &Path, branch: &str) -> bool {
    let _ = git(repo, &["branch", "-D", branch]);
    !branch_exists(repo, branch)
}

/// `af clean --all` teardown of FINISHED campaigns' attempt branches: every
/// `refs/heads/<prefix>/<id>` whose id is listed in `finished_ids` (recorded
/// in a finished campaign's state) and NOT in `keep` (still Running in ANY
/// live campaign — QR#1) is deleted best-effort (`git branch -D`), never
/// failing the caller. Archived `-rejected-*` refs are [`clean_rejected`]'s
/// job and are skipped here. With `dry_run`, only LISTS. Returns the branch
/// names (sorted, de-duplicated across repos).
pub fn clean_finished_attempt_branches(
    repos: &[(String, PathBuf)],
    branch_prefix: &str,
    finished_ids: &[String],
    keep: &[String],
    dry_run: bool,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let head = format!("{branch_prefix}/");
    for (_, repo) in repos {
        let out = git(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                &format!("refs/heads/{branch_prefix}/"),
            ],
        );
        if !out.passed() {
            continue;
        }
        for line in out.stdout.lines() {
            let name = line.trim();
            if name.is_empty() || names.iter().any(|n| n == name) {
                continue;
            }
            // Archived rejected refs belong to clean_rejected, not here.
            if archived_task_id(name, branch_prefix).is_some() {
                continue;
            }
            let Some(id) = name.strip_prefix(head.as_str()) else {
                continue;
            };
            if id.is_empty() || !finished_ids.iter().any(|f| f == id) {
                continue;
            }
            // QR#1: a task Running in ANY campaign state dir is kept — even
            // if a finished campaign happened to reuse the same id.
            if keep.iter().any(|k| k == id) {
                continue;
            }
            names.push(name.to_string());
        }
    }
    names.sort();
    if dry_run {
        return names;
    }
    for name in &names {
        // Only one repo owns the ref; the others fail harmlessly.
        for (_, repo) in repos {
            let _ = git(repo, &["branch", "-D", name]);
        }
    }
    names
}

/// Task ids with a worktree dir under `wt_root`, excluding `keep` (tasks still
/// running). Sorted for stable dry-run output. Missing root → empty.
pub fn orphan_ids(wt_root: &Path, keep: &[String]) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(wt_root) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|id| !keep.iter().any(|k| k == id))
        .collect();
    ids.sort();
    ids
}

/// Archived rejected branches under `<prefix>/` whose task id is not in
/// `keep` (tasks still marked Running), sorted and de-duplicated across
/// repos. With `dry_run`, only LISTS. Otherwise each branch is deleted
/// best-effort (`git branch -D`) in every repo that owns it — a git error
/// never fails the caller, exactly like [`archive_branch`]. Returns the full
/// branch names that were listed (and, when not `dry_run`, targeted for
/// removal).
pub fn clean_rejected(
    repos: &[(String, PathBuf)],
    branch_prefix: &str,
    keep: &[String],
    dry_run: bool,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_, repo) in repos {
        let out = git(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                &format!("refs/heads/{branch_prefix}/"),
            ],
        );
        if !out.passed() {
            continue;
        }
        for line in out.stdout.lines() {
            let name = line.trim();
            if name.is_empty() || names.iter().any(|n| n == name) {
                continue;
            }
            match archived_task_id(name, branch_prefix) {
                Some(id) if !keep.iter().any(|k| k == &id) => names.push(name.to_string()),
                // Not an archived rejected branch, or its task is running:
                // the running-worktree rule applies to archived refs too.
                _ => {}
            }
        }
    }
    names.sort();
    if dry_run {
        return names;
    }
    for name in &names {
        // Only one repo owns the ref; the others fail harmlessly.
        for (_, repo) in repos {
            let _ = git(repo, &["branch", "-D", name]);
        }
    }
    names
}

/// `af clean [--dry-run]`: remove orphaned worktrees + their branches left by
/// crashed runs, preserving `keep` (tasks still marked Running). With
/// `dry_run`, report the ids that *would* be removed and touch nothing.
/// Returns the affected ids (sorted). Never fails the caller.
pub fn clean(
    repos: &[(String, PathBuf)],
    wt_root: &Path,
    branch_prefix: &str,
    keep: &[String],
    dry_run: bool,
) -> Vec<String> {
    let ids = orphan_ids(wt_root, keep);
    if dry_run || ids.is_empty() {
        return ids;
    }
    // Same path as startup self-heal: unregister worktrees and delete their
    // branches in every repo that owns them.
    heal(repos, wt_root, branch_prefix, keep);
    if keep.is_empty() {
        // Nothing must survive, so wipe the root too — drops dirs no repo
        // owns (e.g. no repos configured, or non-worktree junk).
        clean_all(wt_root);
    } else {
        // Preserve running worktrees; drop only orphans heal couldn't.
        for id in &ids {
            let path = wt_root.join(id);
            if path.exists() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn scratch_repo() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Repo lives in a UNIQUE per-test directory so `repo.parent()` is
        // private to this test. Several worktree tests derive their
        // `wt_root` from `repo.parent()`; when that was the shared global
        // temp dir they deleted each other's worktrees concurrently (flaky
        // CI: `heal`/`clean` removing another test's `wt` entries).
        let base = std::env::temp_dir().join(format!("af-wt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        git_cmd(&dir, &["init", "-b", "main"]);
        // af's own merge commits need an identity; set it repo-locally so
        // parallel tests don't race on the process env.
        git_cmd(&dir, &["config", "user.name", "af test"]);
        git_cmd(&dir, &["config", "user.email", "af@test"]);
        std::fs::write(dir.join("f.txt"), "base\n").unwrap();
        git_cmd(&dir, &["add", "."]);
        git_cmd(&dir, &["commit", "-m", "init"]);
        dir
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

    /// create() with one retry: CI runners occasionally fail a spawn
    /// transiently (fork pressure with parallel test binaries). Production
    /// semantics retry failed attempts too; a deterministic bug fails twice
    /// and still panics here.
    fn create_ok(repo: &Path, wt_root: &Path, id: &str) -> Worktree {
        match create(repo, wt_root, id, "tf") {
            Ok(w) => w,
            Err(e) => {
                eprintln!("create {id} first try failed ({e}); retrying once");
                create(repo, wt_root, id, "tf").expect("create after retry")
            }
        }
    }

    #[test]
    fn create_rejects_non_repo() {
        let dir = std::env::temp_dir().join(format!("af-wt-norepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let err = create(&dir, &dir.join("wt"), "T1", "tf").unwrap_err();
        assert!(err.contains("not a git repository"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_merge_roundtrip_writes_into_repo() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt = create_ok(&repo, &repo.parent().unwrap().join("wt"), "T1");
        std::fs::write(wt.path.join("f.txt"), "changed\n").unwrap();
        git_cmd(&wt.path, &["add", "."]);
        git_cmd(&wt.path, &["commit", "-m", "task work"]);
        merge(&repo, &wt.branch, &locks, "merge T1").unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt"))
                .unwrap()
                .replace("\r\n", "\n")
                .replace("\r", "\n"),
            "changed\n"
        );
        assert_eq!(current_branch(&repo).unwrap(), "main");
        remove(&repo, &wt);
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: worktree/merge-conflict-auto-retry
    #[test]
    fn merge_conflict_aborts_cleanly() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt = create_ok(&repo, &repo.parent().unwrap().join("wt"), "T2");
        // Both sides change the same line differently.
        std::fs::write(
            repo.join("f.txt"),
            "main version
",
        )
        .unwrap();
        git_cmd(&repo, &["commit", "-am", "main change"]);
        std::fs::write(
            wt.path.join("f.txt"),
            "branch version
",
        )
        .unwrap();
        git_cmd(&wt.path, &["commit", "-am", "branch change"]);
        let err = merge(&repo, &wt.branch, &locks, "merge T2").unwrap_err();
        assert!(err.contains("merge of tf/T2 failed"));
        // Abort left the working tree clean (no conflicted files staged).
        let out = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The conflict classifier (spec: worktree/merge-conflict-auto-retry):
    /// a failed `git merge` output carry is a CONFLICT exactly when it shows
    /// git's conflict markers — `CONFLICT (…)` per conflicted path and/or the
    /// closing `Automatic merge failed; …` line (the worktree git helper pins
    /// LC_ALL=C so these English markers are stable). Any other git error
    /// (dirty target, hook refusal, …) must NOT be retried.
    // spec: worktree/merge-conflict-auto-retry
    #[test]
    fn merge_conflict_classifies_git_output() {
        // Real git conflict output (LC_ALL=C).
        assert!(merge_conflict(
            "Auto-merging f.txt\nCONFLICT (content): Merge conflict in f.txt\nAutomatic merge failed; fix conflicts and then commit the result."
        ));
        // A lone CONFLICT line, e.g. a delete/modify conflict with no
        // trailing "Automatic merge failed" (k/v=the raw abort text).
        assert!(merge_conflict("CONFLICT (modify/delete): f.txt"));
        // Not a conflict: every other merge failure stays a plain failure.
        assert!(!merge_conflict("merge target is dirty (f.txt)"));
        assert!(!merge_conflict("hook refused"));
        assert!(!merge_conflict(""));
        // git's own untracked-collision and pre-merge hook refusals (LC_ALL=C)
        // are BLOCKED merges, not verdicts (spec:
        // worktree/a-blocked-merge-parks-the-attempt): a non-conflict
        // refusal parks the attempt — it is never judged and never retried
        // with an agent.
        assert!(!merge_conflict(
            "error: The following untracked working tree files would be overwritten by merge:\n\tDONE.txt\nPlease move or remove them before you merge.\nAborting\nMerge with strategy ort failed."
        ));
        assert!(!merge_conflict(
            "merge of tf/A failed: The 'pre-merge-commit' hook was rejected by the 'pre-merge-commit' hook."
        ));
        assert!(!merge_conflict(
            "merge target moved: /repo is on 'feature/x', this attempt was cut from 'main'; check out 'main' before af merges"
        ));
    }

    /// The recovered half of the merge-conflict auto-retry (spec scenario
    /// `trivial conflict recovered`): rebasing the attempt branch onto the
    /// merge target head replays the attempt's commits on top of the moved
    /// base, and the worktree ends up with BOTH sides' work.
    // spec: worktree/merge-conflict-auto-retry
    #[test]
    fn rebase_attempt_onto_replays_the_attempt_onto_the_target_head() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        let wt = create_ok(&repo, &wt_root, "T2");
        // Both sides change DIFFERENT files: the attempt's change replays
        // cleanly onto the moved base (the trivial recoverable conflict —
        // merge-time overlap is not required for the rebase mechanics).
        std::fs::write(repo.join("main.txt"), "main\n").unwrap();
        git_cmd(&repo, &["add", "main.txt"]);
        git_cmd(&repo, &["commit", "-am", "main moves"]);
        std::fs::write(wt.path.join("branch.txt"), "branch\n").unwrap();
        git_cmd(&wt.path, &["add", "branch.txt"]);
        git_cmd(&wt.path, &["commit", "-am", "branch work"]);
        let pre = branch_sha(&repo, &wt.branch).unwrap();
        let target = head_sha(&repo).unwrap();

        rebase_attempt_onto(&repo, &wt.path, &wt.branch, &target).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path.join("branch.txt"))
                .unwrap()
                .replace("\r\n", "\n")
                .replace("\r", "\n"),
            "branch\n",
            "attempt's own work survives the rebase"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path.join("main.txt"))
                .unwrap()
                .replace("\r\n", "\n")
                .replace("\r", "\n"),
            "main\n",
            "the rebased branch sits on the target head"
        );
        assert_ne!(
            branch_sha(&repo, &wt.branch).unwrap(),
            pre,
            "a successful rebase rewrites the branch tip"
        );
        assert_eq!(
            commits_ahead(&repo, "main", &wt.branch).unwrap(),
            1,
            "the attempt commit now sits directly on main"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The giving-up half of the merge-conflict auto-retry (spec scenario
    /// `non-trivial conflict fails cleanly`): when the rebase itself
    /// conflicts, it aborts, restores the attempt branch to its original
    /// sha, and leaves NO merge state (no MERGE_HEAD, no rebase in progress)
    /// — the target repo the failure path returns to is clean.
    // spec: worktree/merge-conflict-auto-retry#non-trivial-conflict-fails-cleanly
    #[test]
    fn rebase_attempt_onto_aborts_and_restores_on_failure() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt_root = repo.parent().unwrap().join("wt");
        let wt = create_ok(&repo, &wt_root, "T2");
        // A genuine conflict: both sides changed the same line differently,
        // so the merge (and the rebase replay) must conflict.
        std::fs::write(
            repo.join("f.txt"),
            "main version
",
        )
        .unwrap();
        git_cmd(&repo, &["commit", "-am", "main change"]);
        std::fs::write(
            wt.path.join("f.txt"),
            "branch version
",
        )
        .unwrap();
        git_cmd(&wt.path, &["commit", "-am", "branch change"]);
        let pre_sum = branch_sha(&repo, &wt.branch).unwrap();
        let target = head_sha(&repo).unwrap();

        // The first merge conflicts → the auto-retry would rebase onto the
        // moved target head; here that rebase conflicts too, so it must give
        // up cleanly.
        let first = merge(&repo, &wt.branch, &locks, "merge T2").unwrap_err();
        assert!(merge_conflict(&first), "first merge is a conflict: {first}");
        let err = rebase_attempt_onto(&repo, &wt.path, &wt.branch, &target).unwrap_err();
        assert!(
            err.contains("rebase of tf/T2 onto"),
            "error names the rebase: {err}"
        );
        // The attempt branch is restored to its original commit.
        assert_eq!(
            branch_sha(&repo, &wt.branch).unwrap(),
            pre_sum,
            "failed rebase restores the attempt branch to its original sha"
        );
        // No merge state anywhere: no MERGE_HEAD in the target, no rebase
        // in progress in the attempt worktree.
        assert!(
            !repo.join(".git").join("MERGE_HEAD").exists(),
            "target repo has no merge state"
        );
        let status = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&wt.path)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "aborted rebase left the attempt worktree clean"
        );
        let rebase_dir = wt.path.join(".git").join("rebase-merge");
        assert!(
            !rebase_dir.exists(),
            "no rebase in progress (rebase-merge dir gone)"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The attempt-merge entry point (spec: worktree/merge-conflict-auto-
    /// retry): a CLEAN merge passes straight through — the retry machinery
    /// must be invisible on the happy path (exactly the behavior recover/
    /// clean/reuse keep via the bare [`merge`]).
    // spec: worktree/merge-conflict-auto-retry
    #[test]
    fn merge_with_conflict_retry_merges_cleanly_without_retrying() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt = create_ok(&repo, &repo.parent().unwrap().join("wt"), "T2");
        std::fs::write(wt.path.join("f.txt"), "changed\n").unwrap();
        git_cmd(&wt.path, &["add", "."]);
        git_cmd(&wt.path, &["commit", "-m", "task work"]);
        let state_dir = repo.parent().unwrap().join("state");
        let store = crate::state::Store::new(state_dir.clone());
        merge_with_conflict_retry(
            &repo,
            &wt,
            "main",
            &locks,
            "merge T2",
            Some("true"),
            &[],
            Duration::from_secs(5),
            true,
            Some(&store),
            "T2",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt"))
                .unwrap()
                .replace("\r\n", "\n")
                .replace("\r", "\n"),
            "changed\n"
        );
        // No retry engaged → no `merge_retry` phase journaled.
        let st = store.load();
        assert_ne!(
            st.get("T2").and_then(|s| s.phase.clone()),
            Some(crate::state::AttemptPhase::MergeRetry),
            "a clean merge must not journal merge_retry"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The spec scenario `non-trivial conflict fails cleanly` / `at most one
    /// retry`, end-to-end at the attempt-merge entry point: a genuine
    /// conflict whose rebase also conflicts gives up after ONE attempt,
    /// returns the ORIGINAL merge error, restores the attempt branch to its
    /// original sha, journals `merge_retry`, and leaves the target and the
    /// attempt worktree with NO merge state (no MERGE_HEAD, no rebase).
    // spec: worktree/merge-conflict-auto-retry#non-trivial-conflict-fails-cleanly
    // spec: worktree/merge-conflict-auto-retry#at-most-one-retry
    #[test]
    fn merge_with_conflict_retry_gives_up_with_original_error_and_clean_state() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt_root = repo.parent().unwrap().join("wt");
        let wt = create_ok(&repo, &wt_root, "T2");
        std::fs::write(
            repo.join("f.txt"),
            "main version
",
        )
        .unwrap();
        git_cmd(&repo, &["commit", "-am", "main change"]);
        std::fs::write(
            wt.path.join("f.txt"),
            "branch version
",
        )
        .unwrap();
        git_cmd(&wt.path, &["commit", "-am", "branch change"]);
        let pre_sum = branch_sha(&repo, &wt.branch).unwrap();
        let state_dir = repo.parent().unwrap().join("state");
        let store = crate::state::Store::new(state_dir.clone());

        let err = merge_with_conflict_retry(
            &repo,
            &wt,
            "main",
            &locks,
            "merge T2",
            Some("true"),
            &[],
            Duration::from_secs(5),
            true,
            Some(&store),
            "T2",
        )
        .unwrap_err();
        assert!(
            err.contains("merge of tf/T2 failed") && merge_conflict(&err),
            "the ORIGINAL merge error is the failure reason: {err}"
        );
        // The retry was journaled exactly once (spec: state/attempt-phase-
        // journal, `merge_retry`).
        let st = store.load();
        assert_eq!(
            st.get("T2").and_then(|s| s.phase.clone()),
            Some(crate::state::AttemptPhase::MergeRetry),
            "conflict retry journals the merge_retry phase"
        );
        // Original branch restored — the work the failure path archives is
        // the agent's own commits, not the aborted rebase's.
        assert_eq!(
            branch_sha(&repo, &wt.branch).unwrap(),
            pre_sum,
            "attempt branch restored to its original sha"
        );
        // No merge/rebase state left anywhere.
        assert!(
            !repo.join(".git").join("MERGE_HEAD").exists(),
            "target repo has no MERGE_HEAD"
        );
        let status = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&wt.path)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "aborted rebase left the attempt worktree clean"
        );
        assert!(
            !wt.path.join(".git").join("rebase-merge").exists(),
            "no rebase in progress"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: worktree/merge-serialization#dirty-merge-target-never-loses-the-attempt
    // World-Office lesson (2026-11-24): `git merge` into a dirty checkout
    // fails with "local changes would be overwritten" and cost 6 successful
    // runs. The guard must refuse BEFORE merging and leave the tree alone.
    #[test]
    fn merge_refuses_a_dirty_target_without_touching_it() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt = create_ok(&repo, &repo.parent().unwrap().join("wt"), "T3");
        // Operator's uncommitted edit in the merge target.
        std::fs::write(repo.join("notes.txt"), "operator wip\n").unwrap();
        let err = merge(&repo, &wt.branch, &locks, "merge T3").unwrap_err();
        assert!(
            err.contains("merge target is dirty (notes.txt)"),
            "got: {err}"
        );
        // Nothing ran: no merge in progress, edit intact, branch still exists.
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "operator wip\n"
        );
        assert!(!repo.join(".git").join("MERGE_HEAD").exists());
        let out = Command::new("git")
            .args(["rev-parse", "--verify", &wt.branch])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "attempt branch preserved for recovery"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: worktree/merge-serialization#a-checkout-on-another-branch-never-receives-the-merge
    // spec: worktree/merge-target-is-pinned-per-attempt
    // The attempt-merge entry point refuses a checkout that moved off the
    // base branch the attempt was cut from: NOTHING runs (no merge, no
    // abort, no working-tree change) and the error names both branches. The
    // pinned start point (`create_from`) is what makes the recorded base
    // well-defined in the first place: the attempt is cut from the PINNED
    // branch even while the checkout sits elsewhere.
    #[test]
    fn merge_onto_refuses_a_checkout_that_moved_off_the_recorded_base() {
        let repo = scratch_repo();
        // The checkout moves to feature/x; the attempt is still cut from main.
        git_cmd(&repo, &["checkout", "-b", "feature/x"]);
        let main_tip = branch_sha(&repo, "main").unwrap();
        let wt = create_from(
            &repo,
            &repo.parent().unwrap().join("wt"),
            "M1",
            "tf",
            Some("main"),
        )
        .expect("worktree from the pinned branch");
        std::fs::write(wt.path.join("f.txt"), "work\n").unwrap();
        git_cmd(&wt.path, &["add", "."]);
        git_cmd(&wt.path, &["commit", "-m", "task work"]);
        // Cut from the PIN, not from the checkout's branch: the attempt
        // branch's parent is main's tip.
        let parent = Command::new("git")
            .args(["rev-parse", "tf/M1^"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&parent.stdout).trim(),
            main_tip,
            "the attempt branch was cut from the pinned branch"
        );

        // Merging with the recorded base refuses: nothing runs, nothing changes.
        let locks = MergeLocks::new();
        let err = merge_onto(&repo, &wt.branch, "main", &locks, "merge M1").unwrap_err();
        assert!(
            err.contains("merge target moved")
                && err.contains("'feature/x'")
                && err.contains("'main'")
                && err.contains("check out 'main' before af merges"),
            "the refusal names both branches and the fix: {err}"
        );
        assert_eq!(
            branch_sha(&repo, "main").unwrap(),
            main_tip,
            "the branch the checkout left received no commit"
        );
        let status = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&status.stdout).trim(),
            "",
            "the working tree was not touched"
        );

        // Back on the recorded base the same merge succeeds.
        git_cmd(&repo, &["checkout", "main"]);
        let commit = merge_onto(&repo, &wt.branch, "main", &locks, "merge M1").expect("merges");
        assert!(!commit.is_empty(), "the merge commit is named");
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt")).unwrap().trim(),
            "work",
            "merged once back on the recorded base"
        );

        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // spec: worktree/merge-serialization#a-checkout-on-another-branch-never-receives-the-merge
    // World-Office lesson (2026-12-11, wo-odt-fidelity/O-REMEASURE): a worker left the
    // repo's main checkout parked on `tf/<task>`. af merged into "the current checkout
    // branch" — i.e. into the task branch itself — the post-merge HEAD ancestry check
    // passed tautologically, and the campaign's real base never moved. `git push origin
    // main` then reported "Everything up-to-date" a commit behind. The merge must refuse
    // that ambiguous target instead of landing the work nowhere useful.
    #[test]
    fn merge_refuses_to_merge_a_branch_into_itself() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt = create_ok(&repo, &repo.parent().unwrap().join("wt"), "T4");
        // A real commit on the attempt branch, so the merge would have something to do.
        std::fs::write(wt.path.join("work.txt"), "task work\n").unwrap();
        let _ = git(&wt.path, &["add", "work.txt"]);
        let _ = git(&wt.path, &["commit", "-m", "task work"]);
        // The main checkout is parked ON the task branch — the state that broke the
        // campaign. git refuses to check out a branch a worktree already holds, so drop
        // the worktree's registration first (exactly what a worker that ran its own
        // `git checkout tf/<task>` in the main repo leaves behind after af's cleanup).
        let _ = git(
            &repo,
            &["worktree", "remove", "--force", wt.path.to_str().unwrap()],
        );
        let _ = git(&repo, &["checkout", "-B", &wt.branch, "HEAD"]);
        assert_eq!(
            current_branch(&repo).ok().as_deref(),
            Some(wt.branch.as_str()),
            "the test must reproduce the parked-checkout state"
        );
        let err = merge(&repo, &wt.branch, &locks, "merge T4").unwrap_err();
        assert!(
            err.contains("merge target is the task branch itself"),
            "got: {err}"
        );
        // Nothing merged, no merge in progress, and the base branch still exists.
        assert!(!repo.join(".git").join("MERGE_HEAD").exists());
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn create_replaces_stale_worktree_and_branch() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        let stale = wt_root.join("T3");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("junk.txt"), "leftover\n").unwrap();
        let wt = create_ok(&repo, &wt_root, "T3");
        assert!(
            wt.path.join(".git").exists(),
            "stale dir cleared, fresh worktree in place"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The gate-flake reuse contract: after a gate failure the worktree dir
    /// is dropped but the BRANCH (the agent's committed work) survives, and
    /// `attach` re-materializes a worktree on that exact branch tip.
    #[test]
    fn remove_worktree_only_keeps_the_branch_and_attach_reuses_its_tip() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        let wt = create_ok(&repo, &wt_root, "R1");
        std::fs::write(wt.path.join("f.txt"), "agent work\n").unwrap();
        git_cmd(&wt.path, &["add", "."]);
        git_cmd(&wt.path, &["commit", "-m", "agent work"]);
        let tip = git(&repo, &["rev-parse", &wt.branch]);
        let tip = tip.stdout.trim().to_string();

        // Gate-failure cleanup: dir gone, branch (and its commit) kept.
        remove_worktree_only(&repo, &wt);
        assert!(!wt.path.exists(), "worktree dir removed");
        assert!(
            branch_exists(&repo, "tf/R1"),
            "branch survives the gate failure"
        );
        assert_eq!(
            commits_ahead(&repo, "main", "tf/R1").unwrap(),
            1,
            "the committed agent work is beyond the base branch"
        );

        // The retry attaches to the SAME branch, at the same tip.
        let wt2 = attach(&repo, &wt_root, "R1", "tf").expect("attach to existing branch");
        assert_eq!(wt2.branch, "tf/R1");
        assert_eq!(wt2.path, wt.path);
        let head = git(&wt2.path, &["rev-parse", "HEAD"]);
        assert_eq!(
            head.stdout.trim(),
            tip,
            "attached worktree sits on the kept branch tip — no re-created branch"
        );
        assert_eq!(
            std::fs::read_to_string(wt2.path.join("f.txt"))
                .unwrap()
                .replace("\r\n", "\n")
                .replace("\r", "\n"),
            "agent work\n",
            "the committed agent work is intact"
        );
        remove(&repo, &wt2);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `attach` never invents a branch: without one it fails (and leaves no
    /// dir behind) — the caller must fall back to a full agent run.
    #[test]
    fn attach_fails_and_leaves_no_dir_without_the_branch() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        assert!(!branch_exists(&repo, "tf/R2"));
        assert!(commits_ahead(&repo, "main", "tf/R2").is_err());
        let err = attach(&repo, &wt_root, "R2", "tf").unwrap_err();
        assert!(err.contains("worktree attach failed"), "{err}");
        assert!(!wt_root.join("R2").exists(), "failed attach leaves no dir");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Durability evidence: a branch carries nothing beyond the base until
    /// it is committed to (and again nothing once the base contains it).
    #[test]
    fn commits_ahead_counts_only_work_beyond_the_base() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        let wt = create_ok(&repo, &wt_root, "R3");
        assert_eq!(
            commits_ahead(&repo, "main", &wt.branch).unwrap(),
            0,
            "fresh branch sits at the base tip — not durable"
        );
        std::fs::write(wt.path.join("f.txt"), "work\n").unwrap();
        git_cmd(&wt.path, &["add", "."]);
        git_cmd(&wt.path, &["commit", "-m", "work"]);
        assert_eq!(commits_ahead(&repo, "main", &wt.branch).unwrap(), 1);
        // Once merged, the branch's work is reachable from the base → 0
        // again (a consumed attempt is not durable evidence).
        merge(&repo, &wt.branch, &MergeLocks::new(), "merge R3").unwrap();
        assert_eq!(
            commits_ahead(&repo, "main", &wt.branch).unwrap(),
            0,
            "merged branch is fully reachable from the base"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `commit_all` makes a dirty worktree durable under the given message
    /// and is a no-op on a clean one; `is_dirty` reports both states.
    #[test]
    fn commit_all_makes_a_dirty_worktree_durable_and_is_a_noop_when_clean() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        let wt = create_ok(&repo, &wt_root, "D1");
        // Fresh worktree sits at the base tip: clean, and commit_all is a
        // no-op that does not invent a commit.
        assert!(!is_dirty(&wt.path).unwrap(), "fresh worktree is clean");
        commit_all(&wt.path, "af: D1 attempt 1 — agent left uncommitted work").unwrap();
        assert_eq!(commits_ahead(&repo, "main", &wt.branch).unwrap(), 0);
        // A dirty edit is committed under the harness message and becomes
        // real work beyond the base.
        std::fs::write(wt.path.join("dirty.txt"), "agent work\n").unwrap();
        assert!(is_dirty(&wt.path).unwrap(), "uncommitted edit is dirty");
        commit_all(&wt.path, "af: D1 attempt 1 — agent left uncommitted work").unwrap();
        assert!(!is_dirty(&wt.path).unwrap(), "commit cleaned the tree");
        assert_eq!(commits_ahead(&repo, "main", &wt.branch).unwrap(), 1);
        let msg = git(&wt.path, &["log", "-1", "--format=%s"]);
        assert_eq!(
            msg.stdout.trim(),
            "af: D1 attempt 1 — agent left uncommitted work"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn heal_removes_stale_worktrees_but_keeps_running_ones() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join("wt");
        let repos = vec![("main".to_string(), repo.clone())];
        let w1 = create_ok(&repo, &wt_root, "T4");
        let w2 = create_ok(&repo, &wt_root, "T5");
        heal(&repos, &wt_root, "tf", &["T5".to_string()]);
        assert!(!w1.path.exists(), "stale worktree removed");
        assert!(w2.path.exists(), "running worktree kept");
        let gone = git(
            &repo,
            &["rev-parse", "--verify", "--quiet", "refs/heads/tf/T4"],
        );
        assert!(!gone.passed(), "stale branch deleted");
        heal(&repos, &wt_root, "tf", &[] as &[String]);
        assert!(!w2.path.exists());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn drop_branch_deletes_and_tolerates_a_missing_ref() {
        let repo = scratch_repo();
        git_cmd(&repo, &["branch", "tf/x"]);
        assert!(branch_exists(&repo, "tf/x"));
        // spec: lifecycle/attempt-branch-deleted-after-merge
        assert!(drop_branch(&repo, "tf/x"), "branch deleted");
        assert!(!branch_exists(&repo, "tf/x"));
        // A missing branch is not an error — the post-merge delete is a
        // backstop over cleanup that may have removed it already; the ref
        // is "gone" either way and the caller is never failed.
        assert!(drop_branch(&repo, "tf/missing"));
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn clean_finished_attempt_branches_targets_only_finished_ids() {
        let repo = scratch_repo();
        for b in ["tf/A", "tf/B", "tf/B-rejected-1-1700000000", "other/C"] {
            git_cmd(&repo, &["branch", b]);
        }
        let repos = vec![("(default)".to_string(), repo.clone())];
        let finished = vec!["B".to_string()];
        let keep = vec!["A".to_string()];
        // Dry run LISTS only the finished campaign's attempt branch: the
        // rejected archive is clean_rejected's job, a running task's branch
        // is QR#1, a foreign prefix is not ours. Nothing is touched.
        let names = clean_finished_attempt_branches(&repos, "tf", &finished, &keep, true);
        assert_eq!(names, vec!["tf/B".to_string()]);
        assert!(branch_exists(&repo, "tf/B"), "dry run deletes nothing");
        // A finished id that is ALSO running somewhere (A) is filtered out
        // by keep (QR#1); the other finished id still names.
        assert_eq!(
            clean_finished_attempt_branches(&repos, "tf", &["A".into(), "B".into()], &keep, true),
            vec!["tf/B".to_string()],
            "a running task's id is never swept, even if finished elsewhere"
        );
        // The real run deletes exactly the listed branch.
        let names = clean_finished_attempt_branches(&repos, "tf", &finished, &keep, false);
        assert_eq!(names, vec!["tf/B".to_string()]);
        assert!(!branch_exists(&repo, "tf/B"));
        assert!(branch_exists(&repo, "tf/A"), "running task's branch kept");
        assert!(
            branch_exists(&repo, "tf/B-rejected-1-1700000000"),
            "rejected archives belong to clean_rejected"
        );
        assert!(branch_exists(&repo, "other/C"), "foreign prefix untouched");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn clean_dry_run_reports_without_touching_and_removes_dirs_branches() {
        let repo = scratch_repo();
        // Unique root: scratch repos share a parent, so a fixed "wt" would
        // leak orphans from tests running in parallel.
        let wt_root = repo.parent().unwrap().join(format!(
            "wt-clean-dry-{}",
            repo.file_name().unwrap().to_string_lossy()
        ));
        let repos = vec![("main".to_string(), repo.clone())];
        let w1 = create_ok(&repo, &wt_root, "C1");
        let w2 = create_ok(&repo, &wt_root, "C2");

        // Dry run: lists orphans, deletes nothing.
        let dry = clean(&repos, &wt_root, "tf", &[], true);
        assert_eq!(dry, vec!["C1".to_string(), "C2".to_string()]);
        assert!(
            w1.path.exists() && w2.path.exists(),
            "dry run leaves worktrees in place"
        );

        // Real clean: worktree dirs and branches are gone.
        let gone = clean(&repos, &wt_root, "tf", &[], false);
        assert_eq!(gone, vec!["C1".to_string(), "C2".to_string()]);
        assert!(
            !w1.path.exists() && !w2.path.exists(),
            "orphan dirs removed"
        );
        for b in ["tf/C1", "tf/C2"] {
            let out = git(
                &repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{b}"),
                ],
            );
            assert!(!out.passed(), "branch {b} deleted");
        }
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn archived_task_id_recovers_ids_and_rejects_foreign_names() {
        // Task ids contain hyphens; the numeric tail after the LAST marker
        // is what separates the id from the archiver's `-<ts>[-<n>]`.
        assert_eq!(
            archived_task_id("tf/r11-measured-cost-rejected-1791259017", "tf"),
            Some("r11-measured-cost".to_string())
        );
        // Collision form `-<ts>-<n>`: the suffix is not part of the id.
        assert_eq!(
            archived_task_id("tf/x-rejected-1-2", "tf"),
            Some("x".to_string())
        );
        // An id may itself contain the marker; the LAST one wins.
        assert_eq!(
            archived_task_id("tf/a-rejected-b-rejected-7", "tf"),
            Some("a-rejected-b".to_string())
        );
        // Not archived rejected branches of this prefix.
        assert_eq!(archived_task_id("tf/x", "tf"), None);
        assert_eq!(archived_task_id("other/x-rejected-1", "tf"), None);
        assert_eq!(archived_task_id("tf/x-rejected", "tf"), None);
        assert_eq!(archived_task_id("tf/x-rejected-abc", "tf"), None);
        assert_eq!(archived_task_id("tf/x-rejected-1-abc", "tf"), None);
        assert_eq!(archived_task_id("tf/x-rejected-1-2-3", "tf"), None);
        assert_eq!(archived_task_id("tf/-rejected-1", "tf"), None);
    }

    /// `af recover` selection is a pure decision on the PARSED `<ts>` (then
    /// the `-<n>` collision suffix) — never git output order, never committer
    /// dates. The same branch set always selects the same branch.
    // spec: worktree/recovered-branches-are-re-validated-then-merged
    #[test]
    fn newest_archived_branch_picks_by_parsed_ts_then_collision() {
        // Newest ts wins regardless of list order.
        let branches = vec![
            "tf/A-rejected-111".to_string(),
            "tf/A-rejected-222".to_string(),
            "tf/A-rejected-333".to_string(),
        ];
        assert_eq!(
            newest_archived_branch(&branches, "tf", "A").as_deref(),
            Some("tf/A-rejected-333")
        );
        // The `-<n>` collision suffix breaks a ts tie: `-2` is newer than `-1`.
        let branches = vec![
            "tf/A-rejected-222-1".to_string(),
            "tf/A-rejected-222-2".to_string(),
        ];
        assert_eq!(
            newest_archived_branch(&branches, "tf", "A").as_deref(),
            Some("tf/A-rejected-222-2")
        );
        // A bare (collision-less) name sorts before the `-n` forms under the
        // same ts (n=0 < n=1).
        let branches = vec![
            "tf/A-rejected-222-1".to_string(),
            "tf/A-rejected-222".to_string(),
        ];
        assert_eq!(
            newest_archived_branch(&branches, "tf", "A").as_deref(),
            Some("tf/A-rejected-222-1")
        );
        // Only this task's archived branches are considered: a foreign
        // prefix and a plain branch of this prefix are ignored.
        let branches = vec![
            "other/A-rejected-999".to_string(),
            "tf/A".to_string(),
            "tf/B-rejected-999".to_string(),
            "tf/A-rejected-444".to_string(),
        ];
        assert_eq!(
            newest_archived_branch(&branches, "tf", "A").as_deref(),
            Some("tf/A-rejected-444")
        );
        // No matching archived branch at all.
        assert_eq!(newest_archived_branch(&branches, "tf", "Z"), None);
    }

    #[test]
    fn clean_keeps_running_worktrees() {
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join(format!(
            "wt-clean-keep-{}",
            repo.file_name().unwrap().to_string_lossy()
        ));
        let repos = vec![("main".to_string(), repo.clone())];
        let w1 = create_ok(&repo, &wt_root, "K1");
        let w2 = create_ok(&repo, &wt_root, "K2");
        let removed = clean(&repos, &wt_root, "tf", &["K2".to_string()], false);
        assert_eq!(removed, vec!["K1".to_string()]);
        assert!(!w1.path.exists(), "orphan K1 removed");
        assert!(w2.path.exists(), "running K2 kept");
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&wt_root);
    }

    /// PIN (regression): the self-merge refusal's message was built with
    /// `\"` (an ESCAPED QUOTE) where a line continuation `\` was meant, so
    /// the operator-facing error carried stray quote characters, raw
    /// newlines and 17 spaces of source indentation. The message must be the
    /// intended single line.
    #[test]
    fn regression_self_merge_error_message_is_a_single_line() {
        let repo = scratch_repo();
        let locks = MergeLocks::new();
        let wt = create_ok(&repo, &repo.parent().unwrap().join("wt"), "SM1");
        // A real commit on the attempt branch, so the merge would have
        // something to do.
        std::fs::write(wt.path.join("work.txt"), "task work\n").unwrap();
        let _ = git(&wt.path, &["add", "work.txt"]);
        let _ = git(&wt.path, &["commit", "-m", "task work"]);
        // Park the main checkout ON the task branch (git refuses to check out
        // a branch a worktree holds, so drop the worktree first — same setup
        // as `merge_refuses_to_merge_a_branch_into_itself`).
        let _ = git(
            &repo,
            &["worktree", "remove", "--force", wt.path.to_str().unwrap()],
        );
        let _ = git(&repo, &["checkout", "-B", &wt.branch, "HEAD"]);
        let err = merge(&repo, &wt.branch, &locks, "merge SM1").unwrap_err();
        assert!(
            err.contains("merge target is the task branch itself")
                && err.contains("not on the campaign base")
                && err.contains("leave the base behind"),
            "the refusal carries its full explanation: {err:?}"
        );
        assert!(!err.contains('"'), "no stray escaped quotes: {err:?}");
        assert!(!err.contains('\n'), "single-line message: {err:?}");
        assert!(
            !err.contains("  "),
            "no source indentation leaked into the message: {err:?}"
        );
        remove(&repo, &wt);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// PIN (regression): a non-UTF8 state dir (operator-supplied AF_STATE_DIR
    /// bytes) panicked the orchestrator thread at `path.to_str().unwrap()`
    /// instead of surfacing a clean error. create/attach must return a named
    /// Err before anything is created; the never-fail teardown paths must not
    /// panic and must still delete the branch.
    #[cfg(unix)]
    #[test]
    fn regression_non_utf8_worktree_path_is_an_error_not_a_panic() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let repo = scratch_repo();
        let wt_root = repo.parent().unwrap().join(OsStr::from_bytes(b"wt-\xff"));
        // create_from: clean Err, nothing created.
        let err = create_from(&repo, &wt_root, "NU", "tf", None).unwrap_err();
        assert!(err.contains("not valid UTF-8"), "names the problem: {err}");
        assert!(!wt_root.exists(), "fails before creating anything");
        // attach: the same clean Err.
        let err = attach(&repo, &wt_root, "NU", "tf").unwrap_err();
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert!(!wt_root.exists(), "attach fails before creating anything");
        // Best-effort teardown must not panic; the branch still goes.
        git_cmd(&repo, &["branch", "tf/NU"]);
        let wt = Worktree {
            path: wt_root.join("NU"),
            branch: "tf/NU".to_string(),
        };
        remove_worktree_only(&repo, &wt);
        remove(&repo, &wt);
        assert!(
            !branch_exists(&repo, "tf/NU"),
            "branch teardown still runs for an unspeakable worktree path"
        );
        // heal over a non-UTF8 dir entry name: no panic, junk left to clean.
        std::fs::create_dir_all(wt_root.join(OsStr::from_bytes(b"ghost-\xff"))).unwrap();
        let repos = vec![("main".to_string(), repo.clone())];
        heal(&repos, &wt_root, "tf", &[]);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// PIN: `archive_branch` documents "a git error … yields None", but its
    /// collision walk was UNBOUNDED — a git that persistently cannot create
    /// the copy (here: a corrupt ref that still resolves, so every
    /// `git branch <new> <branch>` fails with "not a valid branch point")
    /// spun on a fresh git subprocess per candidate name forever. It must
    /// give up and return None.
    #[test]
    fn archive_branch_gives_up_when_git_cannot_copy_the_branch() {
        let repo = scratch_repo();
        git_cmd(&repo, &["branch", "tf/x"]);
        // Corrupt the ref: it still resolves (branch_exists → true) but no
        // branch can be cut FROM it.
        let ref_path = repo.join(".git/refs/heads/tf/x");
        std::fs::create_dir_all(ref_path.parent().unwrap()).unwrap();
        std::fs::write(&ref_path, "0000000000000000000000000000000000000001\n").unwrap();
        assert!(
            branch_exists(&repo, "tf/x"),
            "the corrupt ref still resolves as existing"
        );
        let t0 = std::time::Instant::now();
        let archived = archive_branch(&repo, "tf/x", Some(1), 1_700_000_000);
        assert!(
            archived.is_none(),
            "persistent git failure degrades to None, got {archived:?}"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(60),
            "the collision walk must terminate, not spin: {:?}",
            t0.elapsed()
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// PIN (edge case): an UNBORN HEAD (fresh repo, no commits). The branch
    /// NAME is still readable (`symbolic-ref` succeeds), while every
    /// commit-reading helper fails safe with an Err — none of them panics or
    /// invents a sha, and the unborn checkout reads as clean.
    #[test]
    fn unborn_head_reads_fail_safe() {
        let base = std::env::temp_dir().join(format!("af-wt-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_cmd(&repo, &["init", "-b", "main"]);
        assert_eq!(
            current_branch(&repo).unwrap(),
            "main",
            "symbolic-ref still names the unborn branch"
        );
        assert!(head_sha(&repo).is_err(), "no HEAD commit to read");
        assert!(
            branch_sha(&repo, "main").is_err(),
            "unborn branch has no sha"
        );
        assert!(
            !is_dirty(&repo).unwrap(),
            "an empty unborn checkout is clean"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
