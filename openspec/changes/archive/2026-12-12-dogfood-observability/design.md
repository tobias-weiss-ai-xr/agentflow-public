# Design: dogfood-observability

## D1 — One bounded tail, three consumers

A failed attempt already stores a bounded tail of the gate output in
`last_error` (built in `src/execute.rs`). The reuse decline reuses that
helper rather than inventing a second format, so the run log, `last_error` and
the retry prompt all show the same text for the same gate failure.

## D2 — The decline is recorded, not just printed

`ReuseOutcome::GateFailed` becomes `GateFailed { exit_code, tail }`.
`reuse_before_dispatch` returns it to the loop, which prints

```
↺ <id> archived branch <branch> rejected: gate failed (exit <code>): <tail>
```

once per candidate archive (the spec's "at most once") and sets the ready
task's `last_error` to

```
reuse rejected <branch>: gate exit <code>: <tail>
```

The prefix is chosen so that it (a) is distinguishable from an attempt's
`acceptance gate failed (exit N)` line and (b) does NOT contain the phrase
`acceptance gate failed`, which `reuse_before_dispatch`'s gate-failure
fallback matches to decide that a same-run archive must not be re-judged.
`last_error` on a `ready` task does not change readiness (readiness depends on
state and attempts) and flows into the retry prompt's previous-error token,
which is exactly where the next agent needs it. A scope decline keeps today's
`OutOfScope` path (it already names the offending paths).

## D3 — Out of scope

The scheduler placement of the reuse gate (#7), the double gate per retry
(#8), infra classification of gate failures (#9) and scratch-dir hygiene (#10)
are separate changes; this one changes no scheduling, budget or receipt
semantics.
