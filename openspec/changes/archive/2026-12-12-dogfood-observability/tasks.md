# Tasks: dogfood-observability

Code is implemented by the `af-evidence` dogfood campaign (wave 4):
`OBS-6-REUSE-VERDICT` → section 1. It starts after the wave-3 tasks that own
`src/run/` have merged.

## 1. Reuse verdicts carry the gate's evidence (#6)

- [x] 1.1 `ReuseOutcome::GateFailed` carries the gate's exit status and bounded tail (same helper as the attempt path's `last_error` tail) — `src/run/reuse.rs`.
- [x] 1.2 The loop prints `↺ <id> archived branch <branch> rejected: gate failed (exit <code>): <tail>` once per candidate archive and records `last_error = "reuse rejected <branch>: gate exit <code>: <tail>"` on the ready task — `src/run/loop.rs`, `src/run/reuse.rs`.
- [x] 1.3 Tests for the three scenarios of "A declined reuse names the gate's evidence" (`tests/e2e.rs`): the failing test's name in the log line, the prefix in `last_error`, the line in the next prompt.

## 3. Operator

- [x] 3.1 Close #6 with commit and release proof; the CHANGELOG `### Fixed` entry ships with the release.
