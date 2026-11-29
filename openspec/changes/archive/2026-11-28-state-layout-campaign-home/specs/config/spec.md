# state-layout-campaign-home — config delta

## MODIFIED Requirements

### Requirement: Environment overrides

`af` SHALL honor the environment variables `AF_REPO_DIR`, `AF_STATE_DIR`, `AF_MAX_PARALLEL`, `AF_BRANCH_PREFIX`, `AF_POLL`, `AF_GATE_ENV`, and `AF_PROMPT_FILE` with documented defaults, matching taskfleet semantics for drop-in compatibility. `AF_MAX_TOKENS` (campaign token spend ceiling, `0` = unlimited) SHALL be honored the same way, defaulting to `0`. `AF_PROMPT_FILE` SHALL override the prompt-template path, defaulting to `prompts/worker.md`; the template file SHALL be re-read for every rendered prompt. When `AF_STATE_DIR` is unset or empty, af SHALL resolve it to `$XDG_STATE_HOME/agentflow/<repo-basename>/` where `XDG_STATE_HOME` defaults to `~/.local/state` when unset or empty (and to `./.af-state` when `HOME` is unset too, so af never picks the bare cwd), a relative `XDG_STATE_HOME` value is malformed and ignored, and `<repo-basename>` is the final path component of `AF_REPO_DIR` — or of the current directory when `AF_REPO_DIR` is unset (`.` is useless as a namespace). af SHALL create that directory on demand. The resolution SHALL go through the same `AF_*`-then-`TF_*` lookup as every other variable, so the legacy `TF_STATE_DIR` pins the dir too. `AF_WORKTREE_ROOT` SHALL continue to default to `<state dir>/worktrees` under the resolved state dir. An explicit `AF_STATE_DIR` SHALL be honored exactly as given (relative or absolute), unchanged from before. For every such variable af SHALL read the `AF_*` name first and, only when it is unset, fall back to the legacy `TF_*` name; when a legacy `TF_*` name is consulted af SHALL print a deprecation notice to stderr (`warning: TF_X is deprecated; use AF_X instead`) at most once per legacy name per process.

#### Scenario: overrides applied

WHEN `AF_MAX_PARALLEL=2` and `AF_POLL=5` are set in the environment
THEN the scheduler uses max 2 parallel tasks and a 5s poll interval.

#### Scenario: prompt template is selectable per campaign

WHEN `AF_PROMPT_FILE=/srv/wo/template.md` is set
THEN prompts render from that file instead of `prompts/worker.md`.

#### Scenario: legacy TF_* names still apply with a warning

GIVEN only `TF_MAX_PARALLEL=2` is set (no `AF_MAX_PARALLEL`)
WHEN settings are loaded
THEN the scheduler uses max 2 parallel tasks and stderr carries exactly one `TF_MAX_PARALLEL is deprecated; use AF_MAX_PARALLEL instead` notice.

#### Scenario: AF_* wins over the legacy twin

GIVEN both `AF_POLL=5` and `TF_POLL=9` are set
WHEN settings are loaded
THEN the poll interval is 5s and no deprecation notice is printed.

#### Scenario: defaults when unset

WHEN no `AF_*` or legacy `TF_*` variables are set
THEN defaults are used (max parallel = number of enabled workers, poll = 15s, prompt template = `prompts/worker.md`).

#### Scenario: state dir defaults to XDG

GIVEN `AF_STATE_DIR` unset, `XDG_STATE_HOME` set to a temp dir, and `AF_REPO_DIR=/work/some-repo`
WHEN settings are loaded
THEN the state dir is `<tmp>/agentflow/some-repo` and the worktree root is `<state dir>/worktrees`.

#### Scenario: XDG unset falls back to HOME

GIVEN `AF_STATE_DIR` and `XDG_STATE_HOME` unset and `HOME=/home/op`
WHEN settings are loaded with `AF_REPO_DIR=/work/some-repo`
THEN the state dir is `/home/op/.local/state/agentflow/some-repo`.

#### Scenario: explicit state dir is unchanged

GIVEN `AF_STATE_DIR=state-legacy` (a relative path)
WHEN settings are loaded
THEN the state dir is the relative path `state-legacy`, exactly as before this change.
