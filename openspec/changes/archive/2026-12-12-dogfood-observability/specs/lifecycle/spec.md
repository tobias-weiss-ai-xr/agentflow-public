# dogfood-observability — lifecycle delta

## ADDED Requirements

### Requirement: A declined reuse names the gate's evidence

When pre-dispatch reuse declines an archived branch because the acceptance gate fails, `af run` SHALL record the gate's evidence — the exit status and the same bounded tail of gate output that a failed attempt stores in `last_error` — in the run-log line that declines the branch (at most once per candidate archive) and in the task's `last_error`, prefixed `reuse rejected <branch>:`. The prefix SHALL be distinguishable from an attempt's own gate-failure line and SHALL NOT contain the phrase that triggers the fresh-attempt fallback. A decline for scope SHALL keep naming the offending paths. The archived branch SHALL be left in place, and no attempt SHALL be spent by the decline.

#### Scenario: a gate decline prints the failing test

GIVEN a ready task with an archived branch whose acceptance gate fails on a named test
WHEN pre-dispatch reuse declines it
THEN the run-log line names the branch, the gate's exit status and the failing test, and the task's `last_error` starts with `reuse rejected <branch>:`.

#### Scenario: the dispatched agent sees why the archive was declined

GIVEN a reuse decline recorded in the task's `last_error`
WHEN the task is dispatched to an agent
THEN the prompt's previous-error section carries the decline line.

#### Scenario: a scope decline still names the paths

GIVEN an archived branch that changes a path outside the task's current scope
WHEN pre-dispatch reuse declines it
THEN the run-log line names that path and no attempt is spent.
