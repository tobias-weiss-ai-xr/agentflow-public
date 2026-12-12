# Tasks: github-issue-fixes

Code is implemented by the `af-evidence` dogfood campaign (wave 3, starting as
soon as the code each task touches has merged): `ISSUE-5A-PINNED-BASE` →
section 1, `ISSUE-5B-BLOCKED-PARK` → section 2, `ISSUE-2-SATISFIED` →
section 3, `ISSUE-4-STATUS` → section 4. Sections 5–6 are the operator's
release work.

## 1. Pinned merge target (#5, finding 2)

- [x] 1.1 `repos.json`: accept `{"path": …, "branch": …}` next to the string form; reject unknown keys / missing `path` naming the repo and key (`src/config.rs` `load_repos`, `Config.repos`); contract tests in `tests/contract_config.rs`.
- [x] 1.2 Pin the base branch per attempt: pinned branch from `repos.json`, else the checkout's current branch at worktree creation; persist `base_branch` (`#[serde(default)]`) in `TaskStatus` (`src/state.rs`); `worktree::merge` refuses when the checkout is on another branch, naming both.
- [x] 1.3 Dispatch pre-flight parks a pinned task whose checkout is on another branch (`waiting: merge target on branch '<current>' (campaign base is '<pinned>')`).
- [x] 1.4 Tests for the three scenarios of "Merge target is pinned per attempt" and "a checkout on another branch never receives the merge" (`tests/e2e.rs`).

## 2. Blocked merges park instead of spending attempts (#5, finding 3)

- [x] 2.1 `Outcome::MergeBlocked(reason)` for every non-conflict merge failure after the gate; `reap` parks it (phase `merge_blocked`, `last_error: waiting: merge blocked (…)`, no receipt, attempts unchanged, branch + worktree kept).
- [x] 2.2 Loop: retry only the merge for parked attempts, no earlier than `retry_delay_s` after the previous try; on success finish exactly like a first-time merge (`merged` receipt with provenance, cleanup); log once per distinct reason.
- [x] 2.3 Startup heal: `merge_blocked` resumes merge-only.
- [x] 2.4 Tests for the four scenarios of "A blocked merge parks the attempt instead of spending it" (`tests/e2e.rs`, `tests/journal.rs`).

## 3. Already-satisfied base (#2, #1)

- [x] 3.1 Zero commits ahead on a non-verify task: run the acceptance gate in the untouched worktree; pass → `done` with a `verified` receipt (`commit: None`, gate proof); fail → zero-commit reason + gate tail.
- [x] 3.2 Pre-dispatch: branch tip is an ancestor of the base, or the task's merge commit is in the base → `done` without agent/gate/receipt; remove stale branch + worktree; log `✓ <id> already on <base> — done (agent not re-run)`.
- [x] 3.3 Tests for the two zero-commit scenarios and the three "already landed" scenarios (`tests/e2e.rs`); the existing `an_attempt_that_produces_no_change_never_reports_merged` stays true.

## 4. Quiet status (#4)

- [x] 4.1 `af status` with a synthetic display config prints no validation warnings about it (`src/main.rs` status path); CLI test in `tests/cli.rs`.

## 5. Docs (release commit)

- [x] 5.1 README: `repos.json` object form with `branch`; CHANGELOG `### Fixed`: #1, #2, #4, #5; arc42 runtime view: pinned merge target, merge-blocked park, zero-commit verification.

## 6. Close-out

- [x] 6.1 Close #1, #2, #4, #5 on GitHub with the commit and the release that ships each fix.
- [x] 6.2 Archive this change (add `// spec:` markers at archive time only).
