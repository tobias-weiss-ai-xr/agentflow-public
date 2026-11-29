# state-layout-campaign-home — campaign delta

## Purpose

Defines where campaign runtime artifacts live when the operator does not pin
them, how `af campaign` creates, lists, removes, and migrates campaign homes,
and what the generated launcher pins — so that running campaigns never
litter a source tree and every campaign has one findable home.

## ADDED Requirements

### Requirement: Campaign home layout

`af campaign new <name>` SHALL create a campaign home at
`$XDG_DATA_HOME/agentflow/campaigns/<name>/` (with `XDG_DATA_HOME` defaulting
to `~/.local/share` when unset or empty) containing `launch.sh` (executable),
`tasks.json`, `workers.json`, and a `README.md` stub; `repos.json` SHALL be
created only when `--repos <path>` is given, in which case it is copied in.
The command SHALL refuse a name that is empty, contains a path separator, or
already exists, with an error naming the reason. It SHALL write nothing into
the current working directory.

#### Scenario: new creates the layout

WHEN `af campaign new demo` runs with `XDG_DATA_HOME` set to a temp dir
THEN `campaigns/demo/` exists with an executable `launch.sh`, `tasks.json`, `workers.json`, and `README.md`, and the current directory is unchanged.

#### Scenario: existing name is refused

GIVEN a campaign home named `demo` already exists
WHEN `af campaign new demo` runs
THEN the command exits non-zero with an error naming `demo` and changes nothing.

#### Scenario: path separators in names are refused

WHEN `af campaign new ../escape` runs
THEN the command exits non-zero and creates nothing.

### Requirement: Generated launcher pins the campaign environment

The generated `launch.sh` SHALL export `AF_STATE_DIR` to the absolute path
`$XDG_STATE_HOME/agentflow/campaigns/<name>` (resolved at generation time),
`AF_TASKS_JSON`/`AF_WORKERS_JSON` to the home's files, create the state dir,
and invoke `af run` with the remaining arguments forwarded (`"$@"`). It SHALL
be idempotent to re-run. The state directory SHALL NOT be located inside the
source repository of the campaign's target.

#### Scenario: launcher resolves to the campaign state dir

WHEN the generated launcher is executed in a scratch campaign
THEN `af status` prints `state dir: <XDG_STATE_HOME>/agentflow/campaigns/<name>` as its first line.

### Requirement: Campaign listing and removal

`af campaign ls` SHALL list every campaign home with its name, task count,
and last activity (mtime of `tasks.json`), one per line; with `--json` it
SHALL emit a JSON array of objects with those fields. `af campaign rm <name>`
SHALL remove the campaign home and the campaign's state directory only after
a confirmation prompt, or immediately with `--force`; it SHALL refuse to
remove a campaign whose state dir holds a live `af run` lock, naming the pid.

#### Scenario: list reports homes

GIVEN two campaign homes `a` and `b`
WHEN `af campaign ls --json` runs
THEN the output is a JSON array of length 2 containing `a` and `b` with integer task counts.

#### Scenario: rm refuses a running campaign

GIVEN a campaign whose state dir holds a held state lock
WHEN `af campaign rm --force <name>` runs
THEN the command exits non-zero, names the pid, and removes nothing.

### Requirement: Legacy state directories can be migrated

`af campaign migrate <path> [--name <name>]` SHALL accept a directory that
looks like an af state dir (contains `run-state.json` or `receipts/`). It
SHALL create a campaign home named after the directory with any leading
`state-` stripped, move the state directory to the campaign's state location,
and — when a sibling launcher `<path-without-state->` or `<path>.sh`-style
launcher exists in the same parent — copy it into the home as `legacy-launch.sh`
and rewrite its `AF_STATE_DIR` export to the new location, then replace the
sibling at its old location with an executable delegate that `exec`s the
home's `legacy-launch.sh` with `"$@"` forwarded (so old invocations keep
working and no longer re-create root clutter; the original text is preserved
in the home). Migration SHALL fail without side effects when the target
state location already exists. The source directory SHALL be moved, never
deleted. A migrated campaign without a sibling launcher SHALL get no
delegate, and the command output SHALL name the delegate only when one
was written.

#### Scenario: migrate moves state and rewrites the launcher

GIVEN a directory `state-demo/` holding `run-state.json` and a sibling `state-demo-launch.sh` exporting the old absolute path
WHEN `af campaign migrate state-demo` runs
THEN the new state location holds the former contents, the source directory no longer exists, `legacy-launch.sh` in the home exports the new location, and the old `state-demo-launch.sh` is an executable delegate that `exec`s it and no longer mentions the old path.

#### Scenario: migrate refuses a non-state directory

WHEN `af campaign migrate /tmp/some-random-dir` runs on a directory without `run-state.json` or `receipts/`
THEN the command exits non-zero with an error saying it is not a state dir and changes nothing.

### Requirement: Legacy layout hint

When af resolves a state directory via the default (env unset) and the
current working directory is inside a git work tree and contains a `state/`
directory or any `state-*` entry, `af run` and `af status` SHALL print one
hint line to stderr naming the count and `af campaign migrate`, before the
command's own output (even when the command then fails on config). The hint
SHALL NOT appear when `AF_STATE_DIR` (or its legacy `TF_STATE_DIR` twin) is
set, when the cwd is not inside a git work tree, or when the cwd holds no
legacy entries.

#### Scenario: hint appears once for a legacy cwd

GIVEN a git work tree containing three `state-*` entries and `AF_STATE_DIR` unset
WHEN `af status` runs
THEN stderr contains exactly one line mentioning `3 legacy state` entries and `af campaign migrate`; the same entries in a directory that is not a git work tree produce no hint.

#### Scenario: no hint with an explicit state dir

GIVEN the same cwd and `AF_STATE_DIR=/tmp/x` set
WHEN `af status` runs
THEN stderr contains no legacy hint.
