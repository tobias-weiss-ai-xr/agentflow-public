# Proposal: dogfood-observability (reuse verdicts carry the gate's evidence)

## Why

The `af-evidence` campaign (2026-12-12) ran `af` on itself for five hours. The
two defects that cost the operator the most time were not code defects in the
features under test — they were places where `af` knew why something failed
and did not say so:

- **#6 — a declined reuse carries no reason.** When pre-dispatch reuse
  re-gates an archived branch and the gate fails, the run log says only
  `↺ <id> archived branch <branch> rejected: gate failed; dispatching agent`.
  `reuse_archived_branch` calls `gate::run_accept`, checks `passed()` and
  returns `ReuseOutcome::GateFailed` — the gate's output is dropped. In the
  campaign the gate had failed because the build host was out of inodes (every
  test panicked `StorageFull`); the operator spent an hour reading attempt
  logs to recover evidence `af` had held in its hands. The lifecycle spec
  already asks to "log the reason"; the implementation logs a category, not a
  reason.
- **#11 — "the status board prints multi-line error blobs": NOT a defect.**
  `board_of` (`src/run/status.rs`) already truncates `last_error` to its
  first 48 chars; the 2,000 lines in the operator's terminal were the run
  log, which streams gate output by design. Closed as not reproducible; the
  full text stays available through `af api results --task <id>`.

## What Changes

1. **Reuse verdicts carry the gate's evidence (#6).** The decline is a typed
   verdict that carries the gate's exit status and the same bounded tail a
   failed attempt stores. The loop prints it once per candidate archive and
   records it in the task's `last_error` with the prefix
   `reuse rejected <branch>:` — so the agent dispatched instead sees, in its
   previous-error section, why the kept work was declined.

## Impact

Capability: `lifecycle`. Code: `src/run/reuse.rs`; tests: `tests/e2e.rs`. No
change to config, run-state schema, receipts, the status board or the cost
report. Implemented by the `af-evidence` campaign (wave 4:
`OBS-6-REUSE-VERDICT`).
