# Tasks: run-hygiene

## 1. Stale-run reconciliation (state)

- [x] 1.1 Add pid-file liveness probe helper in `src/state.rs` (or `src/run/recover.rs`): `fn orchestrator_alive(state_dir) -> Option<pid>` reading `af.pid` and checking `/proc/<pid>`. Unit tests: dead pid, live pid, missing file, garbage content.
- [x] 1.2 Wire reconciliation into `af run` startup: when pid is dead, run the existing stale-attempt heal for every `running` task (budget-aware) or mark `failed` with `previous run interrupted (no pid <N>)`. Tests with scratch state dirs: dead-pid task is re-dispatched/failed; live-pid task untouched.
- [x] 1.3 Wire warning into `af status` (human board) and `af api status --json` (`orchestrator: {alive: bool, pid}`): dead pid + running tasks → warning line / JSON field. Tests for both outputs.
- [x] 1.4 Update `openspec/specs/state/spec.md` after merge (spec sync during archive handles this).

## 2. `af clean --all` (cli)

- [x] 2.1 Extend `af clean` arg parsing with `--all`; discover campaign state dirs under the campaign home (reuse `af campaign ls` discovery logic). Dry-run report first.
- [x] 2.2 Sweep rule: no live pid in `af.pid` AND all tasks terminal (`done`/`failed`). Move dir to `<campaign home>/trash/`. Tests: mixed dirs (one swept, one kept, one live-pid kept).
- [x] 2.3 Dirty-worktree salvage: before moving, copy uncommitted worktree files to `trash/salvage/<dir>/<relpath>` (reuse the r1 shell-script logic in Rust; parse `git status --porcelain`). Test with a scratch repo + dirty worktree.
- [x] 2.4 Sweep `/tmp/<campaign>-launch.pid` files naming dead pids. Test with a fake dead pid file.
- [x] 2.5 Keep default `af clean` behavior byte-compatible (existing tests pass unchanged).

## 3. Launch preflight (config)

- [x] 3.1 New `src/run/preflight.rs`: `fn preflight(cfg, st, allow_dirty) -> Result<(), String>` — dirty merge targets (all repos.json entries + default), missing repo mappings for tasks, relative `AF_STATE_DIR`/`AF_REPO_DIR`. Unit tests per condition (scratch repos with dirty files).
- [x] 3.2 Add `--allow-dirty-base` flag to `af run` (clap/main arg parsing); wire preflight before campaign lock; hard error exits non-zero with repo + path named; `--allow-dirty-base` downgrades (a) to a warning. Tests: block + downgrade + missing-repo + relative-dir.
- [x] 3.3 Verify no state mutation before lock (test: preflight failure leaves state dir untouched).

## 4. Turn-cap continuation (lifecycle)

- [x] 4.1 On harness turn-cap stop, classify attempt health: `execute::changed_paths` non-empty + fast check (task `gate_replay` quick prefix or `cargo check` heuristic for Rust repos) passes. Tests: healthy capped attempt → continuation eligible; no-commit / broken-check → not eligible.
- [x] 4.2 Render continuation prompt: standard prompt + `previous-attempt-context` block with transcript tail (last ≤ 50 turns from the attempt transcript JSONL — reuse `src/transcript.rs`). Test prompt contains the tail and keeps the acceptance gate wording.
- [x] 4.3 Dispatch continuation as a fresh attempt consuming budget; at most one per cap; worker opt-out `continuation: false` (worker schema + validate warning). Tests: budget accounting, single continuation, opt-out respected.
- [x] 4.4 Receipt records `turn_cap_continuation` phase. Test receipt content.

## 5. Merge-conflict auto-retry (worktree)

- [x] 5.1 In the merge path (`src/run/loop.rs` / `src/worktree.rs`), detect merge failure = conflict (not other git errors); snapshot: abort merge, record original branch sha. Unit tests with scratch repos: conflict detected, non-conflict errors not retried.
- [x] 5.2 Rebase attempt branch onto target head in the attempt worktree (or detached copy); on rebase failure restore original ref exactly. Tests: rebase success + rebase conflict → ref restored.
- [x] 5.3 Re-run acceptance gate in rebased worktree; pass → retry merge once; fail/conflict-again → fail attempt with original merge error, archive branch as today, no leftover merge state in target (`MERGE_HEAD` absent). Tests cover both outcomes and the exactly-once rule.
- [x] 5.4 Receipt records `merge_retry` phase; arc42 chapter (10 or 11, runtime view) updated in the same PR per AGENTS.md.

## 6. Verification

- [x] 6.1 `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` green locally on build host.
- [x] 6.2 Manual smoke on a scratch campaign: kill af mid-run → `af status` warns; `af clean --all --dry-run` lists, without `--all` unchanged; dirty base blocks `af run` until `--allow-dirty-base`; simulated capped attempt gets continuation; simulated conflict merges after retry.
- [x] 6.3 E2E test (offline, `example_agent`) covering at least: dead-pid reconciliation and dirty-base preflight block.
