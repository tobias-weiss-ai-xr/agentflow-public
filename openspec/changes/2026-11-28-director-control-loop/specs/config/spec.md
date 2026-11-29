# director-control-loop — config delta

## ADDED Requirements

### Requirement: Campaign goal block

`tasks.json` MAY declare a top-level `goal` object with `statement` (non-empty text), `done` (shell command that must exit `0` for the campaign to count as achieved), `done_prose` (optional human checklist), and `director` (optional object: `worker` naming an entry in `workers.json`, plus the limits `max_rounds`, `max_new_tasks`, `max_cost_usd`, `check_every_rounds`). A `goal` without `statement` or without `done` SHALL be rejected by `af validate` with an error naming the missing field. A `director.worker` that names no enabled worker SHALL be rejected by `af validate` with an error naming the worker. A limit that is present but not a positive number SHALL be rejected. An absent `goal` SHALL change nothing: the file loads, validates, and runs exactly as before.

#### Scenario: absent goal is a no-op

WHEN `tasks.json` has no `goal` key
THEN it loads and validates exactly as before and the run's exit codes and prompts are unchanged.

#### Scenario: goal without done gate is rejected

WHEN `tasks.json` declares `goal` with `statement` but no `done`
THEN `af validate` fails with an error naming `goal.done`.

#### Scenario: director naming an unknown worker is rejected

WHEN `goal.director.worker` names a worker that is absent or disabled in `workers.json`
THEN `af validate` fails with an error naming that worker.

#### Scenario: negative limit is rejected

WHEN `goal.director.max_rounds` is `-1`
THEN `af validate` fails with an error naming `goal.director.max_rounds`.
