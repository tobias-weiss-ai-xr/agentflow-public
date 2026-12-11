# Proposal: run-hygiene (stale reconciliation, cleanup completion, preflight, turn-cap resume, merge auto-retry)

## Why

Forensics over 59 historical campaigns on this host (2026-11 → 2026-12-08)
show five recurring cost drivers that af 0.5.2 only partially addresses:

1. **Stale `running` tasks after a dead run.** `heal_stale_attempt` only
   fires while `af run` is up. 12 tasks across 10 dead campaigns sat in
   `running` forever; humans discovered staleness by hand (`ps`, `fuser`).
   `af status` shows no hint that the orchestrator is gone.
2. **`af clean` stops short.** It sweeps orphan worktrees and rejected
   branches, but dead campaigns leave the state dir, `af.pid`,
   `<state>/logs`, receipts, and stale `/tmp/*-launch.pid` files behind
   (3.4 GB accumulated across 59 dirs). Cleanup today is a hand-rolled
   shell script with a salvage step (r1 archive 2026-12-08).
3. **Launch preflight gaps.** 16 log occurrences of `merge target is
   dirty` parked campaigns that a startup check could have rejected in
   one second; a missing `repos.json` mapping once created six worktrees
   inside the agentflow repo itself.
4. **Turn caps are fatal.** 69 `turn cap` failures + 83 timeouts across
   the logs. A capped attempt that already committed verified-prefix work
   (tests green at turn N-1) is thrown away and retried from zero.
5. **Merge conflicts burn attempts.** ~10 `merge of <branch> failed`
   errors end an otherwise gate-passing attempt, although a single rebase
   onto the fresh base usually resolves it.

## What changes

Five deltas against existing capabilities (no new capability dirs):

- **state**: stale-run reconciliation — startup AND `af status` detect a
  dead orchestrator via the pid file and reconcile `running` tasks.
- **cli**: `af clean` extended to `--all` (finished campaigns) with
  dirty-worktree salvage, plus stale `/tmp/<campaign>-launch.pid` sweep.
- **config**: launch preflight at `af run` startup — dirty merge target
  of any configured repo becomes a hard error (opt-out), missing repos
  mapping for a referenced repo becomes a hard error, relative
  `AF_STATE_DIR`/`AF_REPO_DIR` resolve-and-warn.
- **lifecycle**: turn-cap resume — when the harness hits the turn cap
  with a clean test state, one continuation attempt is dispatched that
  receives the previous transcript tail as context; consumes a retry
  attempt, never bypasses the gate.
- **worktree**: merge auto-retry — on merge conflict, af rebases the
  attempt branch onto the merge target once and re-runs the gate before
  the attempt is judged failed.

## Impact

- **Affected specs**: `state`, `cli`, `config`, `lifecycle`, `worktree`
- **Affected code**: `src/run/recover.rs`, `src/run/status.rs`,
  `src/run/dry_run.rs`/`src/worktree.rs` (clean), `src/run/loop.rs`
  (preflight + merge retry), `src/harness.rs` (turn-cap continuation),
  `src/config.rs` (preflight validation), `src/main.rs`
- **Non-goals**: no change to UCB1 routing, no new config file, no
  network behavior. Gates remain the sole quality arbiter in all five
  changes.
