# director Specification

## Purpose
Defines how `af run` may act autonomously toward a campaign goal: a control
model (the director) is consulted only at decision points, may only emit
typed actions that pass validation and budget rules, and can never bypass an
accept gate, a merge, or the campaign's own done criteria.

## Requirements

### Requirement: Director is consulted only at decision points

When a campaign declares a director, `af run` SHALL consult it only when one of these decision points is reached: (a) the scheduler detects a deadlock, (b) a task exhausts its retry attempts, (c) all in-scope tasks are done but the done gate fails, (d) the campaign's spent cost crosses the next multiple of a budget fraction, or (e) every `check_every_rounds` dispatch rounds (default 0 = never), or (f) the decision layer's triage of a failed attempt asks for a task revision (`needs_revision`; spec `decisions/triage-actions-ride-existing-rails`). Between decision points the director SHALL NOT be invoked, so a director's cost is bounded by the number of decision points and never by the number of attempts. When a `decisions` block is declared, every consultation at (a)-(e) SHALL first be pre-screened by the decision model (spec `decisions/director-consults-are-pre-screened`); a consultation the pre-screen removes SHALL NOT consume a director round.

#### Scenario: no consultation while work is progressing

- Given a campaign with a director and `check_every_rounds` unset
- When tasks are running and ready and no task has failed
- Then the director is never invoked during those rounds and `director.jsonl` stays empty

#### Scenario: exhausted task triggers a consultation

- Given a campaign with a director
- When a task exhausts its retry attempts
- Then exactly one director consultation occurs, whose request names that task and its receipt history

#### Scenario: triage revision request consults the director

- Given a campaign with a director and a `decisions` block
- When a failed attempt is triaged `needs_revision` at the apply band
- Then the director is consulted once with a `triage` request naming that task and the failure, and the consultation counts as a round

#### Scenario: pre-screened-out consultation consumes no round

- Given a campaign with a director and a `decisions` block
- When the pre-screen answers `proceed` above the apply band at a decision point
- Then the director is not invoked for that point, `director.jsonl` records nothing, and the director's rounds-used count is unchanged

### Requirement: Director request carries the campaign state

A director request SHALL include the goal statement, the done gate's last output (if it has run), every task's id, title, status, attempt count, and the first line of its last error (when any), the remaining budget (rounds, new tasks, cost), the actions taken in previous consultations, and the reason for the consultation. The request SHALL be rendered as a prompt and sent to the director worker configured in `goal.director.worker`, which is an ordinary worker entry (CLI or builtin harness). When the director worker has `mcp: true` the request prompt SHALL additionally include memory-search results for the campaign project.

#### Scenario: request names the blocking reason

- Given a deadlock caused by task `t3` depending on failed task `t1`
- When the director is consulted
- Then the request states the reason `deadlock`, lists `t3` as blocked and `t1` as failed with the first line of its last error

### Requirement: Director responses are typed actions

The director's response SHALL be parsed as a JSON array of action objects. The recognized actions are `add_task`, `revise_task`, `retry_with_hint`, `spawn_subtask`, `request_budget`, `declare_done`, and `give_up`. Each action SHALL carry the fields its kind requires (`add_task`/`spawn_subtask`: `id`, `title`, `scope`, `accept`, `acceptance_prose`, optional `deps`; `revise_task`: `id` plus the fields to change; `retry_with_hint`: `id`, `hint`; `request_budget`: `add_rounds`/`add_new_tasks`/`add_cost_usd`; `give_up`: `reason`). A response that is not valid JSON, not an array, or contains an object with an unknown kind SHALL be treated as a response whose valid actions are applied and whose invalid entries are ignored — never a run failure.

#### Scenario: malformed response is ignored, not fatal

- Given the director answers with prose instead of a JSON array
- When the response is processed
- Then no action is applied, the consultation is journaled with reason `unparseable`, and the run continues

#### Scenario: partial validity applies the valid part

- Given the director answers `[{valid add_task}, {"kind": "explode"}]`
- When the response is processed
- Then the `add_task` is applied and the unknown kind is ignored with a journaled reason

### Requirement: Director actions are validated before they take effect

Every action SHALL be validated before it is applied. `add_task` and `spawn_subtask` SHALL produce a task that passes `af validate` (unique id not already present, non-empty `scope`, an `accept` command when the task is not `manual`); otherwise the action is ignored. `revise_task` SHALL only change `scope`, `accept`, `acceptance_prose`, `context`, `title`, and `priority` of an existing task that is not `done`; changing `id`, removing a dependency, downgrading `readonly` to false, or targeting a done task SHALL be ignored. `retry_with_hint` SHALL apply only to a task whose attempts are exhausted and SHALL re-arm it with a budget of at most `2 × defaults.max_attempts`; the hint SHALL be rendered into the next prompt's `{{#CONTEXT}}` section. The director SHALL NOT be able to modify the goal statement or the done gate, mark a task done, merge anything, or bypass an accept gate; no action kind exists for these.

#### Scenario: illegal revise is ignored

- Given the director answers with a `revise_task` that sets `readonly` to false on a readonly task
- When the response is processed
- Then the task is unchanged and the journal records the action as ignored with reason naming the protected field

#### Scenario: new task goes through the normal pipeline

- Given the director adds a task `t9` with an accept command
- When `t9` is dispatched
- Then its work is judged by the same accept gate, scope guard, and merge rule as a hand-written task, and a gate failure is retried and eventually failed under the same rules

### Requirement: Director autonomy is bounded

The campaign SHALL enforce the limits declared in `goal.director`: `max_rounds` (consultations; default 8), `max_new_tasks` (tasks added by the director; default 20), and `max_cost_usd` (default: unlimited). A consultation beyond `max_rounds`, an `add_task`/`spawn_subtask` beyond `max_new_tasks`, and any further consultation once the director's own spend exceeds `max_cost_usd` SHALL NOT happen; instead the loop SHALL proceed as if the director had answered `give_up`. `request_budget` SHALL be applied only while the campaign's total (original plus all grants) stays within the campaign's global cost ceiling; a request that would exceed it is ignored.

#### Scenario: rounds exhausted ends director involvement

- Given `max_rounds: 1`
- When a second decision point is reached
- Then the director is not consulted again, the journal records `rounds_exhausted`, and the run resolves by the ordinary rules

#### Scenario: new-task budget is enforced

- Given `max_new_tasks: 1` and the director has already added one task
- When the director answers with another `add_task`
- Then that action is ignored with reason `new_task_budget` and the task file is unchanged

### Requirement: Done gate decides campaign success

When a `goal.done` command is declared, `af run` SHALL run it after all in-scope tasks are done, from the campaign's repository root on the base branch, under the same gate environment discipline as accept gates. The process SHALL exit `0` only when the done gate exits `0`. When the done gate fails, `af run` SHALL consult the director with reason `goal_unmet`; if the director has no remaining rounds, answers `give_up`, or answers with no action that creates new work, `af run` SHALL exit `4` and print the done gate's failing output. Without a declared done gate, the exit-code contract is unchanged.

#### Scenario: green board, unmet goal

- Given all tasks done and a done gate that exits non-zero
- When the director answers `give_up`
- Then `af run` exits `4` and the last lines of output are the done gate's output

#### Scenario: director closes the gap

- Given all tasks done and a done gate that fails because a file is missing
- When the director adds a task whose accept gate produces that file
- Then the task runs, the done gate is re-run afterwards, passes, and `af run` exits `0`

### Requirement: Director activity is journaled

Every consultation SHALL append one record to `<state dir>/director.jsonl` containing the round number, reason, the request's task summary, the raw response, each action with `applied` or `ignored` and its reason, and the director's measured cost and duration. The journal SHALL be append-only and SHALL never be rewritten. `af status` SHALL print a director summary line (rounds used, tasks added, last reason) and `af api status --json` SHALL expose a `director` object with the same facts.

#### Scenario: journal records ignored actions

- Given the director answered with an action ignored for `new_task_budget`
- When the journal is read
- Then the last record shows that action with `applied: false` and `reason: "new_task_budget"`

### Requirement: Director can be disabled per run

`af run --no-director` SHALL skip every director consultation for that run while still applying the goal's done gate and exit-code contract; the journal SHALL record nothing. `af run --dry-run` SHALL print the decision points the director would be consulted at and the request reason, and SHALL NOT contact the director worker.

#### Scenario: no-director keeps the goal contract

- Given a campaign with goal and director, all tasks done, done gate failing
- When run with `--no-director`
- Then no consultation occurs, `director.jsonl` is unchanged, and the run exits `4`

### Requirement: Director work is offline-testable

The director loop SHALL be exercisable end-to-end by a stub worker that returns scripted responses, with no network access, so the control loop's state machine is covered by automated tests.

#### Scenario: scripted director drives a campaign to success

- Given a stub director worker scripted to add one task when asked with reason `goal_unmet`
- When the campaign runs offline
- Then the added task executes, the done gate passes, and the run exits `0`
