# Runtime View — run-hygiene behaviors

The five run-hygiene behaviors extend the main `af run` lifecycle
(§ 6.1–6.9) to recover from failed or interrupted campaigns, clean up
leftover state, and avoid burning attempts on preventable failures. Each
keeps the acceptance gate as the sole arbiter of what merges.

## 1. Stale-run reconciliation

- At `af run` startup, and in `af status` / `af api status --json`, the pid
  file (`<state dir>/af.pid`) is probed for liveness.
- When it names a process that no longer exists, the previous run is treated
  as dead and every task persisted as `running` is reconciled **before** any
  dispatch: each is either (a) re-dispatched through the existing
  stale-attempt heal path when its retry budget allows, or (b) marked
  `failed` with last error `previous run interrupted (no pid <N>)`. No task
  is ever left stuck in `running`.
- `af status` additionally prints
  `warning: orchestrator pid <N> is dead; <k> task(s) stuck in running`
  (exit code stays 0); the JSON API reports `orchestrator: {alive, pid}`.
- A live pid reconciles nothing; an absent or unreadable pid file keeps
  today's behavior (self-heal on startup only, no status warning).

## 2. `af clean --all`

- `af clean [--dry-run]` keeps its current behavior (orphan worktrees and
  archived rejected branches of the current state dir).
- With `--all`, it additionally sweeps campaign state directories under the
  campaign home: a directory is moved to `<campaign home>/trash/` only when
  it holds **no live orchestrator pid** and **all tasks are terminal**
  (`done`/`failed`). Live-pid or non-terminal directories are never swept.
- When a swept directory contains worktrees with uncommitted changes, those
  files are first copied to `<campaign home>/trash/salvage/<dir>/<relpath>/`.
- `/tmp/<campaign>-launch.pid` files naming dead processes are removed by the
  same sweep.
- `--dry-run` prints the report without moving or deleting anything.

## 3. Launch preflight

At `af run` startup, before the campaign lock is taken and without mutating
state, the launch environment is validated; hard errors stop the run before
any worktree is created:

- **(a)** a configured repo's merge target has uncommitted changes (dirty
  base) — checked for every `repos.json` entry plus the default repo;
- **(b)** a task references a repo name absent from `repos.json` while no
  default repo can serve it;
- **(c)** `AF_STATE_DIR`/`AF_REPO_DIR` are set to a relative path.

`--allow-dirty-base` downgrades (a) to a warning; dispatch then parks on the
dirty merge target as before. Conditions (b) and (c) remain hard errors.

## 4. Turn-cap continuation

- When the builtin harness stops an attempt because the **turn cap** was
  reached (not by timeout, not by a failed gate) and the attempt's last
  verifiable state was healthy — at least one commit exists on the attempt
  branch and the task's fast checks (e.g. `cargo check` or the task's
  declared quick gate prefix) pass — `af` MAY dispatch exactly **one**
  continuation attempt.
- The continuation is a fresh agent run in a fresh worktree whose prompt
  carries the previous attempt's transcript tail (last ≤ 50 turns, rendered
  as `previous-attempt-context`) plus the standard prompt. It consumes one
  retry attempt from the task's budget and its output must pass the normal
  acceptance gate to merge.
- A task has at most one continuation per exhausted cap; if the continuation
  also hits the cap, the attempt fails as today. Per-worker opt-out via
  `"continuation": false`.

## 5. Merge-conflict auto-retry

- When merging a gate-passing attempt branch into the merge target fails
  with a conflict, `af` attempts exactly **one** automatic recovery before
  the attempt is judged failed: abort the failed merge in the target
  worktree, rebase the attempt branch onto the current merge target head
  (on a detached copy; the original branch ref is preserved or restored on
  failure), and re-run the task's acceptance gate in the rebased worktree.
- If the rebase succeeds and the gate passes, the merge is retried and the
  task is `done`; the receipt journals a `merge_retry` phase.
- If either step fails, the attempt is judged failed with the original merge
  error and the attempt branch is archived under
  `<prefix>/<id>-rejected-<ts>` as today. The merge target is left without
  leftover merge state (`MERGE_HEAD` absent). At most one retry: a second
  conflict fails the attempt without another rebase.
