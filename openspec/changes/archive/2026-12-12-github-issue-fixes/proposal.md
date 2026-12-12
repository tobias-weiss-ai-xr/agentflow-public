# Proposal: github-issue-fixes (pinned merge target, blocked-merge park, already-satisfied base, quiet status)

## Why

Four open GitHub issues describe one family of failures: `af` treats the
merge step as if it were part of the agent's attempt. The merge target is
whatever branch the checkout happens to have checked out, a merge that cannot
run is charged to the task's retry budget, and a task whose goal is already
on the base is re-dispatched until it fails as "no change".

Every issue was re-verified against the current code before this change
(they were filed against different versions; two against the retired bash
orchestrator):

- **#5 — merge target and merge failures** (filed against 0.1.1).
  - Finding 1, "pre-flight is blind to untracked files": COVERED since
    2026-11-24 — `worktree::merge` refuses on any `git status --porcelain`
    output (staged, unstaged, untracked) before `git merge` runs, and
    `Dispatch waits for a clean merge target` parks the dispatch. This change
    only pins the behaviour down with a scenario.
  - Finding 2, "merge target follows the ambient HEAD": OPEN. `merge` lands
    the branch on the checkout's *current* branch; nothing pins the base a
    campaign was started on, so a second session's campaign on the same
    checkout merges into — and cuts from — the first session's branch.
  - Finding 3, "deterministic merge failures burn the retry budget": OPEN.
    A non-conflict merge failure after the gate returns `Outcome::Failed`,
    spends an attempt and re-dispatches an agent for work that already
    passed its gate.
- **#2 — no_op on an already-satisfied base is a task failure** (bash
  orchestrator, 2026-09-14). OPEN in the port: `execute.rs` treats zero
  commits ahead on a non-verify task as a failure by design ("NO CHANGE IS
  NOT SUCCESS") and never consults the gate.
- **#1 — merge→done not atomic, crash re-dispatches a merged task** (bash
  orchestrator, 2026-09-14). The crash window itself is CLOSED in the port
  (`finish_resume_merge` is idempotent; `merge_only_resume_is_idempotent_
  when_already_merged`), but the dispatcher has no guard: a task reset to
  `ready` whose merge commit is already on the base still pays an agent run
  and then fails per #2.
- **#4 — `af status` prints validation warnings about its own synthetic
  config**. OPEN: the status path loads a display config synthesized from
  run-state (`_status` worker) through the validating loader and prints its
  warnings ("no acceptance gate", "_status has no cost basis").

## What Changes

1. **Pinned merge target (#5/2).** `repos.json` entries may pin a base
   branch (`{"path": …, "branch": …}`); otherwise the base branch observed
   when the attempt's worktree is cut is pinned for that attempt and
   persisted in run-state. A merge whose checkout is on another branch is
   refused before `git merge`, naming both branches; dispatch parks on the
   same condition.
2. **Blocked merges park (#5/3).** A gate-passing attempt whose merge cannot
   run for a non-conflict reason is not failed and not retried with an agent:
   phase `merge_blocked`, no receipt, no attempt spent, merge retried by the
   loop until it lands. Conflicts keep today's behaviour.
3. **Already-satisfied base (#2, #1).** A zero-commit non-verify attempt runs
   the acceptance gate on the untouched worktree: pass → `done` with a
   `verified` receipt, never `merged`. Before any dispatch, a task whose work
   is already on the base (branch tip is an ancestor, or its merge commit is
   in the base) is marked `done` without an agent.
4. **Quiet status (#4).** `af status` prints no validation warnings for the
   synthetic display config.

## Impact

Capabilities: `config`, `worktree`, `lifecycle`, `state`, `cli`. Code:
`src/config.rs`, `src/worktree.rs`, `src/execute.rs`, `src/run/{loop,recover,
reuse,mod}.rs`, `src/state.rs`, `src/main.rs` and their tests. Run-state
gains one optional field (`base_branch`); receipts, ledger arithmetic and
the `af cost` text report are unchanged. Docs (README `repos.json` form,
arc42 runtime view, CHANGELOG) ship with the release commit.
