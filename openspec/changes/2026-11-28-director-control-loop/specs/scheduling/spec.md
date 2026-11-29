# director-control-loop — scheduling delta

## MODIFIED Requirements

### Requirement: Deadlock detection

When the scheduler has ready-queueable work only through tasks that are permanently `failed`, or when no task can make progress, `af run` SHALL exit cleanly with a non-zero status and a message naming the blocking tasks. When the campaign declares a director, a detected deadlock SHALL first be offered to the director as a consultation with reason `deadlock`; `af run` SHALL exit `2` only when the director adds no work that unblocks the campaign, declines with `give_up`, or has no consultation budget left. A deadlock in a campaign without a director, or a director disabled by `--no-director`, SHALL exit `2` immediately as before.

#### Scenario: all tasks blocked by failure

WHEN every remaining task depends on a task that is `failed` with attempts exhausted
THEN the run exits with status code 2 and lists the blocked tasks.

#### Scenario: absent dependency is a deadlock

WHEN a task's dep id does not exist in the loaded config (merged in from a sibling file that is not present)
THEN the run exits cleanly with status 2 instead of looping forever.

#### Scenario: no deadlock while progress possible

WHEN at least one task is `running` or `ready`
THEN the run does not exit.

#### Scenario: director gets the chance to unblock a deadlock

GIVEN a campaign with a director where every remaining task depends on a failed task
WHEN the director answers with an `add_task` that satisfies the failed dependency
THEN the run continues with the new task scheduled and does not exit 2.

#### Scenario: deadlock stands when the director adds nothing

GIVEN a campaign with a director where every remaining task depends on a failed task
WHEN the director answers `give_up` or with no applicable action
THEN the run exits 2 naming the blocking tasks, after the consultation is journaled.
