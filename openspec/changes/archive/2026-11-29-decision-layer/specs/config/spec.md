# decision-layer — config delta

## ADDED Requirements

### Requirement: Decision layer block

`tasks.json` MAY declare a top-level `decisions` object: `worker` (required;
names an ENABLED entry of `workers.json` that defines a `command`), and the
optional band edges `apply_at` (default `0.9`) and `escalate_at` (default
`0.45`) plus the decide worker's `timeout_s` (default `10`). The decide
worker is consulted only for decisions and never receives task work. An
absent block is a no-op. `af validate` SHALL reject, with a hard error naming
the broken field: a `worker` that names no enabled worker, a decide worker
without a `command`, band edges outside `0 < escalate_at < apply_at < 1`,
and a `timeout_s` below `1`.

#### Scenario: absent decisions block is a no-op

WHEN `tasks.json` has no `decisions` key
THEN it loads and validates exactly as before.

#### Scenario: decide worker naming an unknown worker is rejected

WHEN `decisions.worker` names a worker that is absent or disabled in `workers.json`
THEN `af validate` fails with an error naming that worker.

#### Scenario: decide worker without a command is rejected

WHEN `decisions.worker` names an enabled worker that has no `command`
THEN `af validate` fails with an error naming `decisions.worker` and the missing `command`.

#### Scenario: inverted or out-of-range band edges are rejected

WHEN `apply_at` is `0.3` and `escalate_at` is `0.6`, or either edge is outside `(0, 1)`
THEN `af validate` fails with an error naming the broken edge.

#### Scenario: a zero timeout is rejected

WHEN `decisions.timeout_s` is `0`
THEN `af validate` fails with an error naming `decisions.timeout_s`.
