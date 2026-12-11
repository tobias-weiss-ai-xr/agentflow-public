# run-hygiene — lifecycle delta

## ADDED Requirements

### Requirement: Turn-cap continuation attempt

When the builtin harness stops an attempt because the turn cap was
reached (not by timeout, not by a failed gate) and the attempt's last
verifiable state was healthy — the task's fast checks (e.g. `cargo
check` or the task's declared quick gate prefix) pass and at least one
commit exists on the attempt branch — af MAY dispatch one continuation
attempt for that task. The continuation is a fresh agent run in a fresh
worktree whose prompt carries the previous attempt's transcript tail
(last ≤ 50 turns, rendered as `previous-attempt-context`) plus the
standard prompt, is subject to the normal acceptance gate, and consumes
one retry attempt from the task's budget. A task SHALL have at most one
continuation per exhausted cap; if the continuation also hits the cap,
the attempt fails as today. Opt-out per worker via `continuation: false`.

#### Scenario: capped attempt with healthy tree gets one continuation

- GIVEN a worker with `continuation` unset and an attempt that reached the turn cap with committed, compiling work
- WHEN the attempt is judged
- THEN exactly one continuation attempt is dispatched with the transcript tail in its prompt, instead of a plain retry.

#### Scenario: continuation is gated and budgeted

- WHEN the continuation attempt finishes
- THEN its work must pass the acceptance gate to merge, and the task's attempt counter includes it.

#### Scenario: capped attempt with broken tree fails as today

- GIVEN an attempt that reached the turn cap with failing checks or no commit
- WHEN the attempt is judged
- THEN no continuation is dispatched and the normal retry path applies.

#### Scenario: continuation opt-out

- GIVEN a worker configured with `"continuation": false`
- WHEN its attempt hits the turn cap
- THEN no continuation attempt is dispatched.
