# decisions Specification

## Purpose
TBD - created by archiving change 2026-11-29-decision-layer. Update Purpose after archive.

## Requirements

### Requirement: Decision layer is opt-in

`tasks.json` MAY declare a top-level `decisions` object (spec
`config/decision-layer-block`) naming a **decide worker** — an ordinary
`workers.json` entry with a `command` that answers one bounded question per
invocation with a probability distribution over its options. When declared,
`af run` SHALL run two checkpoints: a **triage** of every failed attempt the
deterministic rules could not decide (below) and a **pre-screen** in front of
every director consultation. When absent, nothing changes: no worker is
invoked for decisions, no decision is journaled, and the retry, routing and
director behavior are byte-for-byte those without the layer (ADR-18).

#### Scenario: absent decisions block is a no-op

- Given a `tasks.json` without a `decisions` key
- When a task fails a gate and is retried
- Then no decide worker is invoked, `decisions.jsonl` does not exist, and the retry follows the pre-existing rules

### Requirement: Decide worker is never routed task work

The worker named by `decisions.worker` SHALL be excluded from task routing
exactly like the director's worker: it SHALL never be selected by UCB1
selection, by a cascade, or by a triage action, even if it is enabled.

#### Scenario: decide worker never receives a task

- Given two enabled workers where one is named by `decisions.worker`
- When a task is dispatched
- Then the task runs on the other worker and the decide worker is invoked only for decisions

### Requirement: Failed attempts are triaged only where the rules cannot decide

Triage SHALL run only for a failed attempt that the deterministic rules
leave undetermined: a failed acceptance gate, or a failure whose class is not
a transport/infra class. The rules SHALL decide first and without a model:
a repeated identical gate failure (task design defect), an attempt ceiling
reached (the director's `retries_exhausted` point owns that), and every
infra-class failure (provider, timeout, stall, missing binary, git/io,
harness) SHALL take their existing path without consulting the decide
worker.

#### Scenario: deterministic faults never reach the decide worker

- Given a `decisions` block
- When an attempt fails with an infra-class error, or fails a gate with byte-identical output to the previous attempt, or exhausts its attempt ceiling
- Then the decide worker is not invoked and the existing rule applies

#### Scenario: an undetermined failure is triaged

- Given a `decisions` block and a task whose first attempt failed its gate
- When the failure is reaped and retries remain
- Then the decide worker is invoked for the triage questions before the task is re-armed or failed

### Requirement: Triage asks two bounded questions

Triage SHALL ask the decide worker two questions, each with at most five
options, each answered with a probability distribution: `fault` in
{`agent`, `task_spec`, `infra_config`, `gate_flaky`, `scope_conflict`} and
`next` in {`retry`, `escalate_cascade`, `give_up`, `needs_revision`}. The
question text SHALL carry the bounded state: task id, title, description and
acceptance command (truncated), the gate output tail, the failed attempt's
worker and model, and the attempt history. The confidence band SHALL be
derived from the top probability `p` of `next`: **apply** when
`p >= apply_at`, **escalate** when `escalate_at <= p < apply_at`, **defer**
when `p < escalate_at` (defaults `apply_at` 0.9, `escalate_at` 0.45).

#### Scenario: confidence bands follow the configured edges

- Given `apply_at` 0.9 and `escalate_at` 0.45
- When `next` answers `give_up` with probability 0.95, then 0.6, then 0.3
- Then the bands are apply, escalate and defer respectively

#### Scenario: response without a distribution is an error

- When the decide worker answers without a `probabilities` array matching its options
- Then the triage records an error, uses the defer band, and the run continues

### Requirement: Triage actions ride existing rails

In the **apply** band the top answer of `next` SHALL take effect directly:
`retry` re-arms the task exactly as today; `escalate_cascade` sets the task's
escalation flag (spec `scheduling/cascade-escalation-routing`) and re-arms
it, or falls back to `retry` when the task has no cascade; `give_up` marks
the task `Failed` at once with a last error naming the decision and its
probability, without running the remaining attempts; `needs_revision`
consults the director with a `triage` request naming the task and the
failure, or, with no director declared, falls back to `retry`. In the
**escalate** band the director SHALL be consulted with the same `triage`
request carrying the model's leaning, or, with no director, the task SHALL
be re-armed as today. In the **defer** band the pre-existing policy SHALL
apply unchanged. Every triage SHALL record the action taken or why an
action was not applied.

#### Scenario: give_up ends the task after one failed attempt

- Given a `decisions` block and a task whose gate fails
- When triage answers `next` = `give_up` above the apply band
- Then the task is `Failed` after that attempt, no further attempt runs, and its last error names `give_up` and the probability

#### Scenario: needs_revision consults the director

- Given a `decisions` block and a director
- When triage answers `next` = `needs_revision` above the apply band
- Then the director is consulted once with reason `triage` naming the task, and the task follows the director's answer

#### Scenario: needs_revision without a director falls back to retry

- Given a `decisions` block and no director
- When triage answers `next` = `needs_revision` above the apply band
- Then the decision is journaled as not applied (no director) and the task is re-armed

#### Scenario: escalate_cascade without a cascade falls back to retry

- Given a `decisions` block and a task without `cascade`
- When triage answers `next` = `escalate_cascade` above the apply band
- Then the decision is journaled as not applied (no cascade) and the task is re-armed

#### Scenario: mid-band triage consults the director or defers

- Given `next`'s top probability between `escalate_at` and `apply_at`
- When a director is declared, then it is consulted with a `triage request carrying the leaning; when none is declared, then the task is re-armed as today

### Requirement: Director consults are pre-screened

When both a director and a `decisions` block are declared, `af run` SHALL
ask the decide worker one question before every director consultation
(points (a)-(e) of `director/director-is-consulted-only-at-decision-points`):
whether to `proceed`, `intervene`, `declare_done` or `give_up`, given the
decision point, its explanation and a compact summary of the campaign state.
In the **apply** band a `proceed`, `declare_done` or `give_up` answer SHALL
skip the consultation (the run then takes exactly the path it takes when the
director creates no work — including the done gate, which still decides
success) and SHALL NOT consume a director round; `intervene` SHALL consult
the director as today. In the **escalate** and **defer** bands, and on any
decide-worker error, the director SHALL be consulted as today. The
pre-screen SHALL never add a consultation.

#### Scenario: high-confidence proceed skips the consultation

- Given a director and a `decisions` block at a periodic check point
- When the pre-screen answers `proceed` with probability above the apply band
- Then the director is not invoked, `director.jsonl` gains no record, and the decision is journaled

#### Scenario: intervene consults the director

- Given a director and a `decisions` block at a deadlock
- When the pre-screen answers `intervene` with probability above the apply band
- Then the director is consulted exactly as without the pre-screen

#### Scenario: a leaning pre-screen consults the director

- Given a director and a `decisions` block
- When the pre-screen's top probability is below the apply band
- Then the director is consulted exactly as without the pre-screen

### Requirement: Decision layer fails open

When the decide worker cannot be run, exits non-zero, times out
(`timeout_s`, default 10), or answers unparseably, the checkpoint SHALL
record the error, use the **defer** band, and the run SHALL continue under
the pre-existing policy. A broken decision layer SHALL never fail a task,
never stop a campaign, and never change an exit code by itself.

#### Scenario: a failing decide worker changes nothing

- Given a `decisions` block whose decide worker exits non-zero
- When a task fails its gate
- Then the task is re-armed as it would be without the decision layer, the error is journaled, and the run's exit code is unchanged

### Requirement: Campaign-wide config faults are surfaced

When triage answers `fault` = `infra_config` in the apply band, `af run`
SHALL print one campaign-wide warning naming the task and the probability —
the same fault will likely sink every sibling task — and SHALL NOT stop the
campaign on that answer alone.

#### Scenario: an infra_config triage warns once per task

- Given a `decisions` block
- When triage answers `fault` = `infra_config` with probability above the apply band for a task
- Then the console shows a campaign-wide config-fault warning naming the task, and the campaign continues

### Requirement: Decision activity is journaled

Every question asked SHALL append one record to `<state dir>/decisions.jsonl`
(ADR-3: line-delimited JSON, append-only, greppable): timestamp, sequence
number, checkpoint (`triage` or `prescreen`), decision point, task and
attempt when applicable, question id, options, `probabilities`,
`raw_probabilities`, the top answer and its probability, the band, the
action taken or the reason none was applied, `calibrated`, `temperature`,
wall-clock seconds, and the error when there is one. Each decide-worker
invocation SHALL also append a receipt for the synthetic task `__decide__`
with its measured wall-clock and zero cost, so the time spent deciding is
visible in `af cost`.

#### Scenario: one journal record per question

- Given a `decisions` block and a task whose gate fails once
- When the run ends
- Then `decisions.jsonl` holds one `fault` and one `next` record for that attempt, each with the probabilities and the band, and a `__decide__` receipt exists per invocation

### Requirement: Decision layer is offline-testable

The decide worker SHALL be exercised end-to-end by a scripted command worker
that prints a fixed probability distribution — no network, no model, no API
key — so every band, action and failure path is pinned by offline tests.

#### Scenario: scripted decide worker drives every band

- Given a shell stub as the decide worker whose answers are scripted per invocation
- When the E2E suite runs `af run` for each band and action
- Then the journal, the task state and the exit codes match the scenarios above without any network access
