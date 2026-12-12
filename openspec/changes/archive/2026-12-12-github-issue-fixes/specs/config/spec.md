# github-issue-fixes — config delta

## MODIFIED Requirements

### Requirement: Optional repos.json defines named repositories

`af run` SHALL look for `repos.json` next to the tasks file, overridable by
`AF_REPOS_JSON` and `--repos FILE`. The file shape is
`{"repos": {"<name>": "<path>"}}` or
`{"repos": {"<name>": {"path": "<path>", "branch": "<branch>"}}}`; relative
paths SHALL resolve against the repos.json file's directory. A string entry
registers the repository and leaves its base branch unpinned. An object entry
registers it and PINS the campaign's base branch for that repository: every
task on it is cut from `branch` and merged back into `branch`, never into
whatever branch the checkout has checked out. An object SHALL carry exactly
the keys `path` and `branch`, both strings; any other key, a missing `path`
or a non-string value is a configuration error naming the repository and the
offending key. The pinned branch is not required to exist at load time
(the repository may not be mounted); a missing branch fails the attempt
through the worktree error path, naming the repository and the branch. A
missing file SHALL mean single-repo mode (every task targets `AF_REPO_DIR`).

#### Scenario: missing repos.json is single-repo mode

GIVEN no repos.json exists
WHEN a config loads
THEN no repositories are registered and every task uses `AF_REPO_DIR`.

#### Scenario: relative repo paths resolve against the file

GIVEN repos.json in `config/` containing `"docs": "../docs-site"`
WHEN it loads
THEN the `docs` repo resolves to `<config-dir>/../docs-site`.

#### Scenario: an object entry pins the base branch

GIVEN repos.json containing `"site": {"path": "../site", "branch": "main"}`
WHEN it loads
THEN the `site` repo resolves to `<config-dir>/../site` with pinned base branch `main`.

#### Scenario: a malformed object entry is a config error

GIVEN repos.json containing `"site": {"path": "../site", "branch": "main", "extra": 1}`
WHEN it loads
THEN loading fails with an error naming `site` and `extra`.

#### Scenario: string entries are unchanged

GIVEN repos.json with only string entries
WHEN it loads
THEN every repository is registered exactly as before and no base branch is pinned.
