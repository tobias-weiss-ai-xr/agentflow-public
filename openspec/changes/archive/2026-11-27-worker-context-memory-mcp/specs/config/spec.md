# worker-context-memory-mcp — config delta

## MODIFIED Requirements

### Requirement: Worker schema loading

`af` SHALL load a `workers.json` file of the form `{ "defaults": {...}, "workers": [...] }`. Each worker SHALL support `name`, `provider`, `model`, `api_base`, `enabled`, `api_key_env`, `cli`, `command`, `max_turns`, `max_in_flight`, and `args` — an array of extra agent-CLI arguments in which an absent field means an empty list. Validation SHALL reject duplicate worker names, a config with zero enabled workers, and any `args` entry that is an empty string (naming the worker). `args` entries SHALL be passed through to the agent CLI verbatim — agentflow never interprets or whitelists them (CLI-agnostic, ADR-1) — appended to the agent argv AFTER `--model` and BEFORE the `-p @file` prompt handoff, so a caller can reach CLI flags agentflow does not model (or override an earlier flag) while the prompt file always stays last.

Each worker SHALL also support `output` — the agent CLI's output mode: `"text"` (the default when the field is absent) or `"json"`. `"text"` keeps the legacy behaviour exactly: no extra argv entry, the raw stdout/stderr stream in the task log, and no token capture (`Receipt.tokens` stays `None`). `"json"` spawns the CLI with `--mode json` (placed with the built-in flags, before the worker's own `args` and never after the `-p @file` handoff), parses the JSON Lines transcript defensively (non-JSON lines and unknown event types are ignored; parsing never panics), takes the usage from the LAST event that carries one, writes a human-readable rendering of the transcript to the task log instead of raw JSON Lines, and records that total in the attempt receipt's `tokens`. A transcript that yields no usage at all (a crash, a truncation, a CLI that ignores the flag) SHALL leave the attempt otherwise unchanged with `tokens: None` — missing telemetry never fails an attempt. Any other `output` value SHALL be rejected at load time with an error naming the worker and the accepted values.

Each worker SHALL also support two optional cost-basis fields — operator DECLARATIONS used only when the provider reports no price (agentflow never guesses a model's size from its name; these are assumptions, not vendor data): `params_b` (model size in billions of parameters, a proxy for expense) and `price_per_mtok_usd` (real price in USD per million tokens; a declared price beats the `params_b` proxy). Both absent SHALL mean neutral (no opinion), so a workers.json that never mentions the fields loads unchanged. A declared value that is not finite or not strictly positive SHALL be rejected at load time with an error naming the worker and the field. An ENABLED worker declaring neither field SHALL produce exactly one warning (cost estimates will be neutral for it); a disabled worker SHALL NOT warn — it is never dispatched.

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

GIVEN a workers.json where one worker declares `params_b` and `price_per_mtok_usd` and another declares neither
WHEN the file is loaded
THEN the declared values survive loading, the undeclared worker stays neutral (both fields `None`), and a workers.json that never mentions the fields loads unchanged.

#### Scenario: unusable cost basis values are rejected

GIVEN a worker declaring `params_b: 0` or a negative `price_per_mtok_usd`
WHEN `workers.json` is loaded
THEN loading fails with an error naming the worker and the field.

#### Scenario: missing cost basis warns

GIVEN an enabled worker that declares neither `params_b` nor `price_per_mtok_usd`
WHEN `workers.json` is loaded
THEN loading succeeds with exactly one warning naming that worker, and a worker that declares either field (or is disabled) produces no such warning.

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
