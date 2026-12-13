//! Kept-work seeding (spec: lifecycle/turn-cap-continuation-attempt,
//! lifecycle/kept-work-is-named-in-the-retry-prompt,
//! lifecycle/interrupted-work-is-kept-and-resumed).
//!
//! A capped or interrupted attempt archives its committed work on a
//! `<prefix>/<id>-rejected-…` branch. This file pins the two rules built on
//! that archive: the next attempt's worktree can start AT it (so paid work is
//! never re-derived), and the archive is only seeded when the task's CURRENT
//! scope covers it.
//!
//! Fully offline: scratch git repositories under `std::env::temp_dir()`, like
//! every other integration test here.

use agentflow::config;
use agentflow::execute::{seed_from_archives, Seed};
use agentflow::worktree;
use std::path::{Path, PathBuf};

/// Write `rel` inside the repo, creating its parent directories.
fn write_in(repo: &Path, rel: &str, contents: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn git(repo: &Path, args: &[&str]) {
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
}

fn git_out(repo: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(name: &str) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-seed-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "af test"]);
    git(&repo, &["config", "user.email", "af@test"]);
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);
    Fixture { dir, repo }
}

/// One commit on `branch` touching `path`, then archived the way a failed
/// attempt archives it (`worktree::archive_branch`).
fn archive_with_commit(f: &Fixture, task: &str, attempt: u32, path: &str, prefix: &str) -> String {
    let branch = format!("{prefix}/{task}");
    git(&f.repo, &["checkout", "-b", &branch]);
    write_in(&f.repo, path, "work\n");
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "wip"]);
    let name = worktree::archive_branch(&f.repo, &branch, Some(attempt), 1_000 + attempt as u64)
        .expect("the commit is archivable");
    git(&f.repo, &["checkout", "main"]);
    name
}

// spec: lifecycle/interrupted-work-is-kept-and-resumed
#[test]
fn an_in_scope_archive_is_a_seed() {
    let f = fixture("in-scope");
    let name = archive_with_commit(&f, "T", 1, "src/lib.rs", "tf");

    let seed = seed_from_archives(&f.repo, "tf", "T", &["src/".to_string()], None);
    assert_eq!(
        seed,
        Some(Seed {
            branch: name.clone(),
            seeded: true
        }),
        "the archive the scope covers seeds the next attempt"
    );
    // And the archive really carries the commit, so cutting there works.
    let ahead = git_out(&f.repo, &["rev-list", "--count", &format!("main..{name}")]);
    assert_eq!(ahead, "1", "the archive carries the wip commit");
}

#[test]
fn an_out_of_scope_archive_is_not_a_seed() {
    let f = fixture("out-of-scope");
    archive_with_commit(&f, "T", 1, "src/lib.rs", "tf");

    // The task's scope does NOT cover the archived path: seeding it would put
    // out-of-scope work into the attempt, exactly as pre-dispatch reuse
    // refuses to.
    assert_eq!(
        seed_from_archives(&f.repo, "tf", "T", &["tests/".to_string()], None),
        None,
        "an archive outside the task's scope is never seeded"
    );
    // An empty scope means "any file" (the standing semantics), so it seeds.
    assert!(seed_from_archives(&f.repo, "tf", "T", &[], None).is_some());
}

#[test]
fn another_tasks_archive_is_never_a_seed() {
    let f = fixture("other-task");
    archive_with_commit(&f, "OTHER", 1, "src/lib.rs", "tf");
    assert_eq!(
        seed_from_archives(&f.repo, "tf", "T", &["src/".to_string()], None),
        None,
        "another task's work is never seeded into this task"
    );
}

#[test]
fn an_archive_with_no_commits_beyond_base_is_not_a_seed() {
    let f = fixture("empty");
    // A branch with no commit at all: nothing to preserve, nothing to seed.
    git(&f.repo, &["checkout", "-b", "tf/T"]);
    git(&f.repo, &["checkout", "main"]);
    let name = worktree::archive_branch(&f.repo, "tf/T", Some(1), 1_000).unwrap();
    assert_eq!(
        seed_from_archives(&f.repo, "tf", "T", &["src/".to_string()], None),
        None,
        "an empty archive is not a seed"
    );
    assert!(name.starts_with("tf/T-rejected-"));
}

#[test]
fn the_newest_archive_wins() {
    let f = fixture("newest");
    let older = archive_with_commit(&f, "T", 1, "src/a.rs", "tf");
    // A second archive, later timestamp: it is the one that seeds.
    let branch = "tf/T".to_string();
    git(&f.repo, &["checkout", "-B", &branch, "main"]);
    write_in(&f.repo, "src/b.rs", "work\n");
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "wip2"]);
    let newer = worktree::archive_branch(&f.repo, &branch, Some(2), 5_000).expect("archivable");
    git(&f.repo, &["checkout", "main"]);

    let seed = seed_from_archives(&f.repo, "tf", "T", &["src/".to_string()], None).unwrap();
    assert_eq!(seed.branch, newer, "the newest archive seeds");
    assert_ne!(seed.branch, older);
}

#[test]
fn a_pinned_base_is_honoured_when_measuring_the_archive() {
    let f = fixture("pinned");
    // A base branch that already carries the init commit plus one more, so
    // `main..archive` differs from `base..archive`.
    git(&f.repo, &["checkout", "-b", "release"]);
    write_in(&f.repo, "base.txt", "base\n");
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "base move"]);
    git(&f.repo, &["checkout", "main"]);
    let name = archive_with_commit(&f, "T", 1, "src/lib.rs", "tf");

    // Measured against the pinned branch (which does NOT contain the archive's
    // parent), the archive is still ahead — and in scope.
    let seed = seed_from_archives(&f.repo, "tf", "T", &["src/".to_string()], Some("release"));
    assert!(seed.is_some(), "the pinned base still sees the work");
    assert_eq!(seed.unwrap().branch, name);

    // A base that does not exist yields no seed rather than an error: losing
    // a seed costs time, losing an attempt costs money.
    assert_eq!(
        seed_from_archives(
            &f.repo,
            "tf",
            "T",
            &["src/".to_string()],
            Some("no-such-branch")
        ),
        None
    );
}

#[test]
fn a_seeded_worktree_physically_contains_the_archived_commit() {
    // The whole point of seeding: the next attempt's worktree is CUT at the
    // archive, so the paid work is present in it instead of being re-derived.
    // (The E2E in tests/e2e_native_harness.rs pins the prompt half of this
    // contract; this pins the worktree half.)
    let f = fixture("worktree-cut");
    archive_with_commit(&f, "T", 1, "src/lib.rs", "tf");

    let seed = seed_from_archives(&f.repo, "tf", "T", &["src/".to_string()], None).unwrap();
    let wt_root = f.dir.join("worktrees");
    let wt = worktree::create_from(&f.repo, &wt_root, "T", "tf", Some(&seed.branch))
        .expect("the seed cuts a worktree");

    // The archived commit's file is IN the new worktree, and the attempt
    // branch is ahead of main by exactly that commit.
    assert!(
        wt.path.join("src/lib.rs").exists(),
        "the seeded worktree contains the archived work"
    );
    let ahead = git_out(&wt.path, &["rev-list", "--count", "main..HEAD"]);
    assert_eq!(ahead, "1", "the attempt branch starts at the archive tip");
    // And the attempt branch is the task's own, not the archive.
    assert_eq!(
        git_out(&wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "tf/T"
    );
}

#[test]
fn an_unseeded_worktree_starts_from_the_base() {
    let f = fixture("worktree-fresh");
    archive_with_commit(&f, "T", 1, "src/lib.rs", "tf");

    let wt_root = f.dir.join("worktrees");
    // No seed: cut from the pinned base (None = the checkout's HEAD) exactly
    // as before this change.
    let wt =
        worktree::create_from(&f.repo, &wt_root, "T", "tf", None).expect("a fresh worktree cuts");
    assert!(
        !wt.path.join("src/lib.rs").exists(),
        "an unseeded worktree does NOT contain the archived work"
    );
    assert_eq!(
        git_out(&wt.path, &["rev-list", "--count", "main..HEAD"]),
        "0"
    );
}

#[test]
fn config_loads_with_the_new_defaults_fields_absent() {
    // Every existing workers.json keeps loading unchanged: the new
    // cost-basis defaults are absent, not required.
    let cfg = config::load_workers_str(
        r#"{ "workers": [{"name":"w","provider":"p","model":"m","params_b":8}] }"#,
    )
    .expect("a legacy workers.json loads");
    assert_eq!(cfg.defaults.assume_price_per_mtok_usd, None);
    assert!(!cfg.defaults.require_cost_basis);
}
