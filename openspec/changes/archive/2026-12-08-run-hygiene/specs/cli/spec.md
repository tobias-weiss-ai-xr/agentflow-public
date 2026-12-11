# run-hygiene — cli delta

## ADDED Requirements

### Requirement: af clean --all sweeps finished campaign state dirs

`af clean [--dry-run]` SHALL keep its current behavior (orphan worktrees
and archived rejected branches of the current state dir) and SHALL
additionally: when `--all` is passed, sweep campaign state directories
under the campaign home that hold no live orchestrator pid and whose
tasks are all in a terminal state (`done`/`failed`), moving each such
directory into `<campaign home>/trash/`; and when a swept directory
contains worktrees with uncommitted changes, copy those files to
`<campaign home>/trash/salvage/<dir>/<relpath>/` before removal. State
directories with a live pid or non-terminal tasks SHALL never be swept.
`/tmp/<campaign>-launch.pid` files naming dead processes SHALL be
removed by the same sweep.

#### Scenario: clean --all sweeps finished campaigns

- GIVEN two campaign state dirs, one all-done and one with a task `running`
- WHEN `af clean --all` runs
- THEN the all-done dir is moved to trash and the running one is left untouched.

#### Scenario: dirty worktree is salvaged

- GIVEN a swept campaign whose worktree holds an uncommitted file
- WHEN `af clean --all` runs
- THEN the file exists under `trash/salvage/...` afterwards.

#### Scenario: dry-run changes nothing

- WHEN `af clean --all --dry-run` runs
- THEN only a report is printed and no directory or file is moved.
