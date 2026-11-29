# state-layout-campaign-home — cli delta

## ADDED Requirements

### Requirement: Campaign commands

`af` SHALL provide a `campaign` subcommand family: `af campaign new <name> [--repos <path>]`, `af campaign ls [--json]`, `af campaign rm <name> [--force]`, and `af campaign migrate <path> [--name <name>]`. Each SHALL exit `0` on success and non-zero with a single-line error naming the reason on failure, and SHALL perform no partial writes on failure (the campaign home is created atomically via a temp dir and rename).

#### Scenario: new is atomic on failure

GIVEN a campaign home `demo` already exists
WHEN `af campaign new demo` runs
THEN the command exits non-zero and no temp directory is left behind under the campaigns root.

#### Scenario: ls human output

GIVEN campaign homes `a` (2 tasks) and `b` (5 tasks)
WHEN `af campaign ls` runs
THEN two lines are printed, each naming the campaign, its task count, and a last-activity timestamp.

## MODIFIED Requirements

### Requirement: Status and inspection commands

`af status` SHALL print a human-readable status board whose first line is `state dir: <resolved path>`; `af api status [--json]` SHALL output machine-readable status; `af api results --task <id>` SHALL show gate output and result; `af attach <id>` SHALL tail a running task's live log. The resolved path SHALL be the XDG default when `AF_STATE_DIR` is unset.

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
