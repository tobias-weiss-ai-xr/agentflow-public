# config Specification

## Purpose
TBD - created by archiving change rust-orchestrator. Update Purpose after archive.

## Requirements

### Requirement: Task schema loading

`af` SHALL load a `tasks.json` file of the form `{ "_meta": {...}, "tasks": [...] }` into typed `Task` records. Each task SHALL support the fields `id`, `title`, `deps`, `scope`, `touch`, `accept`, `acceptance_prose`, `manual`, `repo`, `priority` (a number, or the levels `LOW`/`MEDIUM`/`HIGH`/`CRITICAL`), plus `max_turns`, `max_tokens`, `readonly`, `cascade` (documented in the per-task field requirements), and `context` — an optional free-form context string, or an array of strings joined with newlines, injected into the agent prompt via the `{{CONTEXT}}` placeholder. A `context` that is absent, `null`, an empty string, or an empty array SHALL normalize to no context. `touch` is an optional array of file paths the operator believes the agent must edit; absent or empty SHALL be the normal case with no behaviour change. Validation SHALL reject a `touch` entry that is covered by no `scope` entry — a hard error naming the task, the entry, and the scope — because such a task is unpassable by construction: it must edit a file its own scope forbids. Coverage SHALL be decided by the same matcher enforcement uses (`scheduler::scope_overlap`), so validation can never accept a config that enforcement will later reject; an empty `scope` means "any file" and covers every `touch` entry; a `touch` entry naming a file that does not exist yet SHALL be accepted (the task may create it). Validation SHALL reject: duplicate task ids and dependency cycles. It SHALL warn (without failing) on: `deps` referencing ids not present in the file (taskfleet composes configs across files), and tasks that are neither `manual` nor have an `accept` gate (the corpus runs these gate-less).

#### Scenario: valid config loads

WHEN a `tasks.json` with two tasks and one dependency is loaded
THEN both tasks are parsed and the dependency graph resolves without error.

#### Scenario: duplicate id rejected

WHEN a `tasks.json` contains two tasks with the same `id`
THEN loading fails with an error naming the duplicate id.

#### Scenario: dependency cycle rejected

WHEN a task's `deps` (transitively) reference the task itself
THEN loading fails with an error naming the cycle.

#### Scenario: dangling dependency warns

WHEN a task's `deps` references an id that does not exist in the file
THEN loading succeeds and emits a warning naming the missing dep.

#### Scenario: task without gate and not manual warns

WHEN a task has neither `accept` nor `manual: true`
THEN loading succeeds, warns, and the gate is skipped at run time.

#### Scenario: string priority levels accepted

WHEN a task declares `priority: "HIGH"` and another `priority: 3`
THEN both parse and rank deterministically (CRITICAL > HIGH > number-ranked).

#### Scenario: touch entry not covered by scope is rejected

GIVEN a task declaring `touch: ["src/router.rs"]` whose `scope` omits any entry covering it
WHEN `tasks.json` is loaded
THEN loading fails with an error naming the task, the touch entry, and the scope entries (so the fix — widen `scope` or drop the entry — is obvious), while a fully covered `touch`, an empty `touch`, and an empty `scope` all load unchanged.

#### Scenario: task context parses as a string

WHEN a task declares `"context": "repo conventions live in docs/CONVENTIONS.md — read them first"`
THEN it loads and the string renders into the prompt's `{{CONTEXT}}` placeholder.

#### Scenario: task context parses as an array

WHEN a task declares `"context": ["invariant: zero runtime deps", "gate is replay-safe: keep it that way"]`
THEN it loads and the entries render joined by newlines into the prompt's `{{CONTEXT}}` placeholder.

#### Scenario: empty or absent context is a no-op

WHEN a task omits `context`, or declares `"context": ""` or `"context": []`
THEN it loads with no context (the `{{CONTEXT}}` placeholder and its `{{#CONTEXT}}…{{/CONTEXT}}` section render empty).

### Requirement: Worker schema loading

`af` SHALL load a `workers.json` file of the form `{ "defaults": {...}, "workers": [...] }`. Each worker SHALL support `name`, `provider`, `model`, `api_base`, `enabled`, `api_key_env`, `cli`, `command`, `max_turns`, `max_in_flight`, and `args` — an array of extra agent-CLI arguments in which an absent field means an empty list. Validation SHALL reject duplicate worker names, a config with zero enabled workers, and any `args` entry that is an empty string (naming the worker). `args` entries SHALL be passed through to the agent CLI verbatim — agentflow never interprets or whitelists them (CLI-agnostic, ADR-1) — appended to the agent argv AFTER `--model` and BEFORE the `-p @file` prompt handoff, so a caller can reach CLI flags agentflow does not model (or override an earlier flag) while the prompt file always stays last.

Each worker SHALL also support `output` — the agent CLI's output mode: `"text"` (the default when the field is absent) or `"json"`. `"text"` keeps the legacy behaviour exactly: no extra argv entry, the raw stdout/stderr stream in the task log, and no token capture (`Receipt.tokens` stays `None`). `"json"` spawns the CLI with `--mode json` (placed with the built-in flags, before the worker's own `args` and never after the `-p @file` handoff), parses the JSON Lines transcript defensively (non-JSON lines and unknown event types are ignored; parsing never panics), takes the usage from the LAST event that carries one, writes a human-readable rendering of the transcript to the task log instead of raw JSON Lines, and records that total in the attempt receipt's `tokens`. A transcript that yields no usage at all (a crash, a truncation, a CLI that ignores the flag) SHALL leave the attempt otherwise unchanged with `tokens: None` — missing telemetry never fails an attempt. Any other `output` value SHALL be rejected at load time with an error naming the worker and the accepted values.

Each worker SHALL also support two cost-basis fields — operator DECLARATIONS used only when the provider reports no price (agentflow never guesses a model's size from its name; these are assumptions, not vendor data): `params_b` (model size in billions of parameters, a proxy for expense) and `price_per_mtok_usd` (real price in USD per million tokens; a declared price beats the `params_b` proxy). A worker's **effective basis** SHALL resolve in this order: own `price_per_mtok_usd` (Priced), else own `params_b` (Sized), else the campaign's `defaults.assume_price_per_mtok_usd` (assumed Priced), else `None`. A declared value that is not finite or not strictly positive SHALL be rejected at load time with an error naming the worker and the field. An ENABLED worker whose effective basis is `None` SHALL produce exactly one warning ("cost estimates will be neutral for it") unless `defaults.require_cost_basis` is `true`, in which case it SHALL be rejected with an error naming the worker and the remedies; a disabled worker SHALL neither warn nor be rejected — it is never dispatched.

Each worker SHALL also support `mcp` — an optional boolean gating the worker's memory/MCP capability surface (tri-state by absence). Absent (the default) SHALL reproduce the legacy behaviour exactly: no argv change, no prompt capability section, no memory/MCP tools for builtin workers — an existing workers.json that never mentions the field loads and dispatches unchanged. `false` SHALL disable the capabilities explicitly: for `cli: "pi"` workers the agent argv SHALL gain `--no-mcp` (pi's documented kill switch, appended with the built-in flags before the worker's own `args` and always before the `-p @file` handoff); CLIs other than pi SHALL be left untouched (af never invents flags for unmodeled CLIs, ADR-1). `true` SHALL enable the capabilities: the `{{#MEMORY}}` prompt section renders for this worker, and builtin workers get the native memory tools and the MCP stdio client (see the lifecycle capability).

#### Scenario: valid workers load

WHEN a `workers.json` with two enabled workers is loaded
THEN both workers are parsed and dispatch can use them.

#### Scenario: zero enabled workers rejected

WHEN all workers have `enabled: false` or the worker list is empty
THEN loading fails with an error.

#### Scenario: Worker args are passed through to the agent CLI

GIVEN a worker with `args: ["--model", "from-worker-args"]`
WHEN a task dispatches on that worker
THEN the agent CLI receives those entries in its argv after the built-in `--model` and before `-p @file`, and a worker with no `args` dispatches exactly as before.

#### Scenario: Empty arg entries are rejected

GIVEN a worker whose `args` array contains an empty string
WHEN `workers.json` is loaded
THEN loading fails with an error naming the worker.

#### Scenario: output defaults to text

GIVEN a worker that omits `output`
WHEN it dispatches
THEN the agent argv carries no `--mode` entry, the raw agent output lands in the task log, and the attempt receipt records no token count (`tokens: None`).

#### Scenario: json output mode captures token usage

GIVEN a worker with `output: "json"` whose agent CLI emits a JSON Lines transcript whose final events carry a usage object
WHEN a task dispatches on that worker and the attempt completes
THEN the attempt receipt's `tokens` carries the transcript's final `totalTokens`, and the task log contains the rendered assistant text (with other activity compact) and no raw JSON Lines.

#### Scenario: unknown output value is rejected

GIVEN a worker declaring `output: "jsn"`
WHEN `workers.json` is loaded
THEN loading fails with an error naming the worker and the accepted values (`text`, `json`).

#### Scenario: cost basis is declared and optional

GIVEN a workers.json where one worker declares `params_b`, one declares `price_per_mtok_usd`, one declares neither but the `defaults` block declares `assume_price_per_mtok_usd`, and one declares neither with no assumption
WHEN the file is loaded
THEN each worker's effective basis is its own declared basis, the assumed price, or `None` respectively; a workers.json that never mentions the fields loads unchanged (all `None`).

#### Scenario: unusable cost basis values are rejected

GIVEN a worker declaring `params_b: 0` or a negative `price_per_mtok_usd` (or a `defaults.assume_price_per_mtok_usd` that is not finite and strictly positive)
WHEN `workers.json` is loaded
THEN loading fails with an error naming the worker (or the defaults field) and the field.

#### Scenario: missing cost basis warns

GIVEN an enabled worker that declares neither `params_b` nor `price_per_mtok_usd`
WHEN `workers.json` is loaded without `defaults.require_cost_basis` (or with it `false`) and without `defaults.assume_price_per_mtok_usd`
THEN loading succeeds with exactly one warning naming that worker; a worker that declares either field (or is disabled, or is covered by `defaults.assume_price_per_mtok_usd`) produces no such warning. When `defaults.require_cost_basis` is `true`, loading instead fails with an error naming the worker.

#### Scenario: mcp absent keeps workers.json unchanged

WHEN a workers.json without any `mcp` field loads
THEN every worker has `mcp == None` and the dispatch argv is byte-identical to the legacy one.

#### Scenario: mcp false adds the pi kill switch

GIVEN a worker with `cli: "pi"` and `mcp: false`
WHEN its argv is built
THEN `--no-mcp` appears after the built-in flags and before both the worker's `args` and the `-p @file` handoff.

#### Scenario: mcp false leaves other CLIs untouched

GIVEN a worker with `cli: "opencode"` and `mcp: false`
WHEN its argv is built
THEN no `--no-mcp` is appended (af never invents flags for unmodeled CLIs).

#### Scenario: mcp true parses

WHEN a worker declares `"mcp": true`
THEN the worker loads with `mcp == Some(true)` and is eligible for the memory/MCP capability surface.

### Requirement: Environment overrides

`af` SHALL honor the environment variables `AF_REPO_DIR`, `AF_STATE_DIR`, `AF_MAX_PARALLEL`, `AF_BRANCH_PREFIX`, `AF_POLL`, `AF_GATE_ENV`, and `AF_PROMPT_FILE` with documented defaults, matching taskfleet semantics for drop-in compatibility. `AF_MAX_TOKENS` (campaign token spend ceiling, `0` = unlimited) SHALL be honored the same way, defaulting to `0`. `AF_AGENT_HOME` (per-attempt scratch home for agent tool calls; `orchestrator` opts out and exposes the real home) SHALL be honored the same way. `AF_AGENT_TIMEOUT_S` (per-attempt wall-clock limit before the agent is killed) SHALL be honored the same way; its default SHALL come from the campaign: when `AF_AGENT_TIMEOUT_S` is unset, `af run` SHALL apply the workers file's `defaults.agent_timeout_s` (itself defaulting to `3600`), so a campaign sizes the limit where it sizes `max_attempts` — an explicit `AF_AGENT_TIMEOUT_S` still wins over the file. `AF_PROMPT_FILE` SHALL override the prompt-template path, defaulting to `prompts/worker.md`; the template file SHALL be re-read for every rendered prompt. When `AF_STATE_DIR` is unset or empty, af SHALL resolve it to `$XDG_STATE_HOME/agentflow/<repo-basename>/` where `XDG_STATE_HOME` defaults to `~/.local/state` when unset or empty (and to `./.af-state` when `HOME` is unset too, so af never picks the bare cwd), a relative `XDG_STATE_HOME` value is malformed and ignored, and `<repo-basename>` is the final path component of `AF_REPO_DIR` — or of the current directory when `AF_REPO_DIR` is unset (`.` is useless as a namespace). af SHALL create that directory on demand. The resolution SHALL go through the same `AF_*`-then-`TF_*` lookup as every other variable, so the legacy `TF_STATE_DIR` pins the dir too. `AF_WORKTREE_ROOT` SHALL continue to default to `<state dir>/worktrees` under the resolved state dir. An explicit `AF_STATE_DIR` SHALL be honored exactly as given (relative or absolute), unchanged from before. For every such variable af SHALL read the `AF_*` name first and, only when it is unset, fall back to the legacy `TF_*` name; when a legacy `TF_*` name is consulted af SHALL print a deprecation notice to stderr (`warning: TF_X is deprecated; use AF_X instead`) at most once per legacy name per process.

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

#### Scenario: AF_MAX_TOKENS parses with unlimited default

WHEN `AF_MAX_TOKENS=500000` is set in the environment
THEN the campaign token ceiling is 500000.
WHEN `AF_MAX_TOKENS` is unset
THEN the campaign token ceiling is `0` (unlimited).

#### Scenario: campaign defaults size the agent timeout

GIVEN a workers.json whose `defaults` declares `agent_timeout_s: 5400` and no `AF_AGENT_TIMEOUT_S` in the environment
WHEN `af run` starts
THEN the agent timeout in force is 5400 s; with `AF_AGENT_TIMEOUT_S=600` set it is 600 s regardless of the file; with neither declared it is 3600 s.

#### Scenario: AF_AGENT_HOME selects the agent home mode

WHEN `AF_AGENT_HOME` is unset
THEN agent tool calls run with the per-attempt scratch home.
WHEN `AF_AGENT_HOME=orchestrator`
THEN agent tool calls see the orchestrator's real home, and the attempt log records the opt-out.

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

### Requirement: Per-task repo resolution with compat fallback

A task's `repo` field SHALL resolve as: `""` → `AF_REPO_DIR`; `"main"` →
`repos["main"]` if present, else `AF_REPO_DIR`; any other name →
`repos[name]`. A name not present in repos.json SHALL produce a warning and
fall back to `AF_REPO_DIR` (ADR-4: corpus compatibility — never hard-fail
planning on unresolvable repo names).

#### Scenario: empty repo means the default repo

GIVEN a task with no `repo` field
WHEN it dispatches
THEN its worktree, branch, and merge live in `AF_REPO_DIR`.

#### Scenario: main falls back to the default repo

GIVEN no repos.json and a task with `"repo": "main"`
WHEN it dispatches
THEN it uses `AF_REPO_DIR` (single-repo configs keep working).

#### Scenario: unknown repo warns and falls back

GIVEN a task with `"repo": "docs"` and no `docs` entry in repos.json
WHEN the run starts
THEN a warning is printed and the task dispatches against `AF_REPO_DIR`.

### Requirement: Per-task turn cap and readonly task fields

`af` SHALL support two optional Task fields beyond the schema documented
above.

- `max_turns` — an integer >= 1 capping the number of LLM round-trips for a
  `cli: "builtin"` attempt of THIS task. It SHALL override the worker's
  `max_turns`, then `AF_AGENT_MAX_TURNS`, then the harness default of 32, only
  for this task. Validation SHALL reject `max_turns: 0` or negative with a
  hard error naming the task. Absent = no per-task override.
- `readonly` — a boolean (default `false`). When `true` the task is
  investigation-only: `af` SHALL complete the attempt when the agent stops
  normally, with no acceptance gate and no merge, and the builtin harness
  SHALL reject every `write` and `edit` tool call. Validation SHALL reject
  `readonly: true` combined with an `accept` gate — a gate on a read-only task
  is contradictory — with a hard error naming the task. Absent = normal task
  behavior unchanged.
- `max_tokens` — an optional non-negative integer (default `0` = no per-task
  cap). A per-task token ceiling: before each dispatch, when the task's own
  receipts already total at least its `max_tokens`, the task SHALL be set to
  `failed` with a reason naming the spend and the cap, and no further agent
  SHALL be dispatched for it. It composes with the campaign ceiling
  (`AF_MAX_TOKENS`) and with `max_turns`/`max_attempts`. Absent or `0` =
  no per-task cap.
- `cascade` — an optional ordered list of worker names (escalation chain,
  cheapest first). Attempt `N` of the task dispatches on `cascade[N-1]`;
  when the worker is busy, disabled, or the attempt is past the cascade, the
  router falls back to UCB1. Validation SHALL reject with a hard error
  naming the task: a cascade entry naming no worker in `workers.json`, a
  duplicated worker within one cascade, and an empty cascade array. Absent
  = UCB1 as before.

#### Scenario: per-task max_turns parses and validates

WHEN a task declares `max_turns: 12`
THEN it loads successfully.
WHEN a task declares `max_turns: 0`
THEN loading fails naming the task.

#### Scenario: readonly parses and validates

WHEN a task declares `readonly: true` and no `accept`
THEN it loads without the usual no-gate warning.
WHEN a task declares `readonly: true` and an `accept` command
THEN loading fails naming the task.

#### Scenario: per-task max_tokens parses

WHEN a task declares `max_tokens: 5000`
THEN it loads with that cap.
WHEN a task omits `max_tokens`
THEN it loads with no per-task cap (`None`).

#### Scenario: per-task max_tokens zero is a no-op

WHEN a task declares `max_tokens: 0`
THEN it loads with no per-task cap (0 is a no-op).

#### Scenario: cascade must name real workers

WHEN a task declares a `cascade` entry that names no worker in `workers.json`
THEN loading fails naming the task and the worker.

#### Scenario: cascade entries must be unique

WHEN a task's `cascade` lists the same worker more than once
THEN loading fails naming the task and the repeated worker.

#### Scenario: empty cascade is rejected

WHEN a task declares `cascade: []`
THEN loading fails naming the task (an empty array is a config bug — omit it instead).

### Requirement: Gate/scope mismatch warning at validate time

`af validate` SHALL print a non-fatal warning for a task whose `accept`
command contains the marker `--workspace` while the task's `scope` is
non-empty and every scope entry lacks a leading `**` wildcard. The warning
SHALL name the task id and state that out-of-scope diagnostics can fail a
workspace-wide gate forever.

#### Scenario: Narrow scope with workspace gate warns

- **WHEN** a task declares `scope: ["core/crates/wo-wopi/**"]` and
  `accept` containing `cargo clippy --workspace --all-targets`
- **THEN** `af validate` emits a warning mentioning the task id and the
  gate/scope mismatch, and validation still passes

#### Scenario: Unscoped tasks never warn

- **WHEN** a task declares an empty `scope` and a workspace-wide `accept`
- **THEN** no mismatch warning is emitted

### Requirement: Status output names its state directory

The human `af status` board SHALL print the consulted state directory as its
first line (`state dir: <path>`), so an operator reading a board can tell
which campaign it describes. The `--json` output SHALL remain unchanged
(machine contract).

#### Scenario: human board names the consulted state dir

- Given a state directory different from the default `state/`
- When `af status` prints the human board
- Then the first line is `state dir: <absolute or as-configured path>`
- And the `--json` output does not gain a new top-level field

### Requirement: Task config hot-reload between dispatch rounds

`af run` SHALL re-read tasks.json/workers.json when their mtimes change,
so a corrected scope/accept definition reaches the next retry without a
process restart. On an unparseable or invalid reload, the loop SHALL keep
the last good config, warn once per broken generation, and continue. A
reload that yields a config with zero enabled workers SHALL be treated as
invalid (schema validation rejects it) and SHALL keep the last good config.

#### Scenario: scope fix reaches the next retry without restart

- Given a running campaign whose task failed an attempt on a too-narrow scope
- When the operator edits the tasks file to widen the scope while `af run` runs
- Then the next dispatch round uses the widened scope (no restart needed)

#### Scenario: broken config file keeps the last good config

- Given a running campaign
- When the tasks file is edited into invalid JSON
- Then the loop keeps dispatching with the last good config and warns once
- And after the operator fixes the file, the next round loads the fix

#### Scenario: disabling every worker keeps the last good pool

- Given a running campaign with `enabled` workers
- When the workers file is edited so every worker is `enabled: false`
- Then the reload fails schema validation, the loop keeps the last good
  config (and its pool) and warns once
- And re-enabling at least one worker loads on the next round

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

### Requirement: Worker validation warns on excluded model ids

`af validate` (and config loading) SHALL produce a WARNING — never a load
error — when an ENABLED worker's `model` string matches a maintained
exclusion list of model ids with a hard, multi-campaign failure record or an
operator directive (`KNOWN_PROBLEM_MODELS`; the evidence ledger and the
maintainer rule live in `docs/workers.md`). A disabled worker SHALL NOT warn,
as it is never dispatched. Matching SHALL be case-insensitive substring over
the declared model string (e.g. `tud/kimi-k2.6` and `tud/Kimi-K2.6` both
match `kimi`), so prefixed route forms are caught while the warning stays
advisory: agentflow never interprets or whitelists worker CLI arguments
(ADR-1 CLI-agnostic pass-through), and a host with a deliberate, working use
of such a model must not be blocked. The warning SHALL name the worker, the
model, and point at `docs/workers.md`. A model whose failure record is a
concurrency problem rather than model quality (e.g. `glm-5.2-awq`: backend
self-saturation under parallel load) SHALL NOT be on the exclusion list — the
fix is the `max_in_flight` default, not exclusion.

#### Scenario: enabled worker on an excluded model warns

GIVEN an enabled worker whose `model` is `tud/kimi-k2.6`
WHEN the workers config is loaded
THEN loading succeeds with a warning naming that worker and its model.

#### Scenario: prefixed route and mixed case also match

GIVEN an enabled worker whose `model` is `tud/Kimi-K2.6`
WHEN the workers config is loaded
THEN the same warning fires (case-insensitive substring match).

#### Scenario: disabled worker on an excluded model does not warn

GIVEN a disabled worker (`enabled: false`) whose `model` is `tud/kimi-k2.6`
WHEN the workers config is loaded
THEN no warning about that worker is produced, mirroring the cost-basis rule.

#### Scenario: a saturation-prone model is not excluded

GIVEN an enabled worker whose `model` is `tud/glm-5.2-awq` with
`max_in_flight: 1`
WHEN the workers config is loaded
THEN no exclusion warning is produced — its failure mode is concurrency and
the caller has applied the serialized default.

### Requirement: Per-worker in-flight concurrency

Each worker SHALL support `max_in_flight` — the maximum concurrent attempts
dispatched on that worker at once. `0` (the default when absent, and the
legacy behavior) SHALL mean one in-flight attempt per worker, keeping a
single worker entry from ever being double-dispatched. A value `N > 0` SHALL
allow up to `N` concurrent attempts on that worker name, so one worker entry
expresses an `N`-instance model pool without duplicate entries. The dispatch
loop SHALL respect the cap by counting in-flight attempts per worker name and
excluding a worker once its count reaches its cap.

#### Scenario: the default is one in-flight attempt per worker

GIVEN a worker with no `max_in_flight` field
WHEN attempts are dispatched
THEN at most one attempt runs on that worker at a time.

#### Scenario: an explicit instance count widens the pool

GIVEN a worker with `max_in_flight: 2`
WHEN attempts are dispatched
THEN up to two attempts run concurrently on that worker.

#### Scenario: the fleet defaults encode the campaign concurrency lessons

GIVEN the wo-loop default fleet (`scripts/wo-loop/wo-loop.sh`
`write_workers()`)
THEN `tud/mistral-medium-3.5-128b` has `max_in_flight: 2` (strongest verified
tool-caller), `tud/glm-5.2-awq` has `max_in_flight: 1` (serialized — its
chronic stalls are backend self-saturation under parallel load), and
`zai/glm-5.3-flash` / `local/deepseek-v4-flash/ai1` each have
`max_in_flight: 1`.

### Requirement: Decision layer block

`tasks.json` MAY declare a top-level `decisions` object: `worker` (required;
names an ENABLED entry of `workers.json` that defines a `command`), and the
optional band edges `apply_at` (default `0.9`) and `escalate_at` (default
`0.45`) plus the decide worker's `timeout_s` (default `10`). The decide
worker is consulted only for decisions and never receives task work. An
absent block is a no-op. `af validate` SHALL reject, with a hard error naming
the broken field: a `worker` that names no enabled worker, a decide worker
without a `command`, band edges outside `0 < escalate_at < apply_at < 1`,
and a `timeout_s` below `1`.

#### Scenario: absent decisions block is a no-op

WHEN `tasks.json` has no `decisions` key
THEN it loads and validates exactly as before.

#### Scenario: decide worker naming an unknown worker is rejected

WHEN `decisions.worker` names a worker that is absent or disabled in `workers.json`
THEN `af validate` fails with an error naming that worker.

#### Scenario: decide worker without a command is rejected

WHEN `decisions.worker` names an enabled worker that has no `command`
THEN `af validate` fails with an error naming `decisions.worker` and the missing `command`.

#### Scenario: inverted or out-of-range band edges are rejected

WHEN `apply_at` is `0.3` and `escalate_at` is `0.6`, or either edge is outside `(0, 1)`
THEN `af validate` fails with an error naming the broken edge.

#### Scenario: a zero timeout is rejected

WHEN `decisions.timeout_s` is `0`
THEN `af validate` fails with an error naming `decisions.timeout_s`.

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

### Requirement: Campaign cost-basis defaults

The `defaults` block of `workers.json` SHALL support two optional fields that close the "no declared cost basis" gap for every worker in one place:

- `assume_price_per_mtok_usd` — a campaign-level **assumed price** in USD per million tokens. It SHALL be applied as the effective cost basis of every ENABLED worker that declares neither `price_per_mtok_usd` nor `params_b` (the "at least assumed" tier): such a worker resolves to `Basis::Priced(assumed)` and loses its "no cost basis" warning. A worker's OWN declaration ALWAYS outranks the assumption — own price > own `params_b` > assumed price > none. A present value that is not finite or not strictly positive SHALL be rejected at load time with an error naming the field. Absent SHALL mean legacy behaviour byte-for-byte (a bare worker warns and stays neutral). Assumption-derived dollars SHALL be marked `estimated` in the ledger (`Expense::Usd { estimated: true }`); measured `cost_micros` (provider-reported) SHALL still outrank everything.
- `require_cost_basis` — an opt-in hard guarantee. `true` SHALL reject at load time, with an error naming the worker and both remedies, any ENABLED worker that declares neither `params_b` nor `price_per_mtok_usd`; a disabled worker SHALL NOT be rejected. `false` or absent (default) SHALL keep legacy behaviour — a bare worker loads with the existing "no cost basis" warning, so the taskfleet compatibility corpus and external drop-in examples keep loading unchanged.

#### Scenario: assumed price fills undeclared workers

GIVEN a workers.json whose `defaults` declares `assume_price_per_mtok_usd: 1.0` and an enabled worker declaring neither `params_b` nor `price_per_mtok_usd`
WHEN the file is loaded
THEN it loads without any "no cost basis" warning, and the worker's effective basis is `Basis::Priced(1.0)`.

#### Scenario: own declaration always outranks the assumption

GIVEN a workers.json whose `defaults` declares `assume_price_per_mtok_usd: 1.0` and an enabled worker declaring `price_per_mtok_usd: 5.0`
WHEN the file is loaded
THEN the worker's effective basis is `Basis::Priced(5.0)`, never the assumed price; likewise a worker declaring `params_b` keeps its `Sized` basis.

#### Scenario: unusable assumed price is rejected

GIVEN a workers.json whose `defaults` declares `assume_price_per_mtok_usd: 0`
WHEN the file is loaded
THEN loading fails with an error naming `assume_price_per_mtok_usd` (the same rule as an unusable declared price).

#### Scenario: require_cost_basis rejects bare enabled workers

GIVEN a workers.json whose `defaults` declares `require_cost_basis: true` and an enabled worker declaring neither `params_b` nor `price_per_mtok_usd`
WHEN the file is loaded
THEN loading fails with an error naming the worker and the remedies (`params_b`, `price_per_mtok_usd`); a disabled worker declaring neither field does not fail.

#### Scenario: require_cost_basis absent keeps the warning

GIVEN a workers.json without `require_cost_basis` (or with it `false`) and an enabled worker declaring neither cost-basis field
WHEN the file is loaded
THEN loading succeeds with exactly the legacy "no cost basis" warning — byte-for-byte today's behaviour.

### Requirement: A task may override the agent timeout

A task SHALL be able to declare `agent_timeout_s`, resolved as
env `AF_AGENT_TIMEOUT_S` > task > `defaults.agent_timeout_s` > 3600.

#### Scenario: per-task timeout wins over defaults

- **WHEN** a task declares `agent_timeout_s: 5400` and defaults declare 3600
- **THEN** the attempt's agent timeout is 5400

#### Scenario: env still wins

- **WHEN** `AF_AGENT_TIMEOUT_S` is set and a task declares `agent_timeout_s`
- **THEN** the environment value is used (env > task > defaults > 3600)

#### Scenario: invalid task timeout is a load error

- **WHEN** a task declares `agent_timeout_s: 0` (or a non-u64 value)
- **THEN** config loading fails with an error naming the task
