# github-issue-fixes — cli delta

## MODIFIED Requirements

### Requirement: Status and inspection commands

`af status` SHALL print a human-readable status board whose first line is `state dir: <resolved path>`; `af api status [--json]` SHALL output machine-readable status; `af api results --task <id>` SHALL show gate output and result; `af attach <id>` SHALL tail a running task's live log. The resolved path SHALL be the XDG default when `AF_STATE_DIR` is unset. When the campaign declares a director, `af status` SHALL additionally print one director summary line (consultations used of max, tasks added of max, last consultation reason) and `af api status --json` SHALL carry a `director` object with `rounds_used`, `max_rounds`, `tasks_added`, `max_new_tasks`, `last_reason`, and `journal` (path of `director.jsonl`); without a declared director the JSON output SHALL be unchanged. When `af status` is run without a tasks or workers file and synthesizes its display config from run-state, it SHALL NOT print validation warnings about that synthetic config (a missing acceptance gate or cost basis on the synthetic `_status` worker is not a campaign defect); warnings about the repository or the workspace SHALL still print.

#### Scenario: json status

WHEN `af api status --json` runs
THEN valid JSON with every task's state is printed to stdout.

#### Scenario: attach tails log

WHEN a task is running and `af attach <id>` runs
THEN it streams that task's log lines until the task finishes.

#### Scenario: status names the XDG state dir

GIVEN `AF_STATE_DIR` unset and `XDG_STATE_HOME` set to a temp dir
WHEN `af status` prints the human board
THEN the first line is `state dir: <tmp>/agentflow/<repo-basename>`.

#### Scenario: director summary appears only when declared

GIVEN a campaign with a director that has been consulted twice
WHEN `af api status --json` runs
THEN the `director` object reports `rounds_used: 2` and the journal path, while a campaign without a director has no `director` key.
#### Scenario: status without a campaign config prints no synthetic warnings

GIVEN a state dir with a run-state naming one task
AND no tasks.json / workers.json is supplied to `af status`
WHEN `af status` prints the board
THEN the task's state is printed and no line mentions `no acceptance gate` or `no cost basis`.
