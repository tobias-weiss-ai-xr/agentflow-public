# run-hygiene — config delta

## ADDED Requirements

### Requirement: Launch preflight

At `af run` startup, before the first dispatch, `af` SHALL validate the
launch environment and refuse to start on hard errors. Hard errors:
(a) a configured repo's merge target has uncommitted changes (dirty
base) — every repo in `repos.json` plus the default repo; (b) a task
references a repo name absent from `repos.json` while no default repo
can serve it; (c) `AF_STATE_DIR`/`AF_REPO_DIR` set to a relative path.
Condition (a) MAY be relaxed per run with `--allow-dirty-base`, in which
case the check logs a warning and dispatch parks on merge as today. The
preflight SHALL run before the campaign lock is taken and SHALL NOT
mutate state.

#### Scenario: dirty base blocks launch

- GIVEN a configured repo whose merge target has an uncommitted file
- WHEN `af run` starts without `--allow-dirty-base`
- THEN it exits non-zero before creating worktrees, naming the repo and dirty path.

#### Scenario: allow-dirty-base downgrades to warning

- WHEN `af run --allow-dirty-base` starts on the same repo
- THEN a warning is logged and dispatch proceeds (parking on dirty merge target as today).

#### Scenario: missing repos mapping blocks launch

- GIVEN a task with `repo: "article"` and no `article` entry in repos.json
- WHEN `af run` starts
- THEN it exits non-zero naming the task and the missing repo.

#### Scenario: relative state dir blocks launch

- GIVEN `AF_STATE_DIR=state-x` (relative)
- WHEN `af run` starts
- THEN it exits non-zero explaining that AF_STATE_DIR must be absolute.
