# worker-context-memory-mcp — lifecycle delta

## MODIFIED Requirements

### Requirement: Prompt rendering

A task prompt SHALL be rendered from the configured prompt template — `prompts/worker.md` by default, or the file named by `AF_PROMPT_FILE` — with the task's `title`, `id`, `scope`, `acceptance_prose`, and `context` substituted, and written to a file passed to the agent CLI. The `{{CONTEXT}}` placeholder SHALL be replaced with the task's context (empty when the task declares none); a `{{#CONTEXT}}…{{/CONTEXT}}` conditional section in the template SHALL drop entirely when the task declares no context and render otherwise. For attempt ≥ 2, the rendered prompt SHALL also include a "Previous attempts" block listing this task's earlier failed attempts (attempt number + error line) so the agent avoids repeating them: when the template carries the `{{PREVIOUS_ERROR}}` token the block is substituted into it, otherwise it is appended to the prompt. Attempt 1 SHALL render without the block (the `{{PREVIOUS_ERROR}}` token, if any, renders empty). A configured template that omits `{{CONTEXT}}` for a task that declares context SHALL have the context appended as a "Task context" section (with a warning), so crafted context is never silently dropped. The template file SHALL be re-read for every rendered prompt, so an edited template takes effect on the next attempt without a restart.

The render SHALL additionally substitute the attempt facts: `{{ATTEMPT}}` with the 1-based attempt number and `{{MAX_ATTEMPTS}}` with the campaign's `defaults.max_attempts`. A `{{#CONFLICT}}…{{/CONFLICT}}` conditional section SHALL render only when the task's previous error text carries git's `CONFLICT` marker (a merge-conflict retry); first attempts and gate-failure retries SHALL drop the section entirely. A `{{#MEMORY}}…{{/MEMORY}}` conditional section SHALL render only when the assigned worker enables memory/MCP access (`mcp: true`); every other worker SHALL drop the section entirely. These rules apply to every template — built-in default and configured alike.

#### Scenario: template substitution

WHEN a task with title and acceptance prose is dispatched
THEN the rendered prompt file contains the task title and acceptance prose.

#### Scenario: task context is injected

GIVEN a task declaring `context: "read docs/CONVENTIONS.md first"`
WHEN the prompt renders from a template containing `{{CONTEXT}}`
THEN the rendered prompt contains that exact context in place of the placeholder.

#### Scenario: conditional context section vanishes when unset

GIVEN a template containing `{{#CONTEXT}}Remember:{{CONTEXT}}{{/CONTEXT}}`
WHEN a task without context renders
THEN neither `{{#CONTEXT}}`, `{{CONTEXT}}`, nor the surrounding section text appears in the prompt.

#### Scenario: a task-context template that omits the placeholder is repaired

GIVEN a task with context and a custom template that contains no `{{CONTEXT}}`
WHEN the prompt renders
THEN the context appears as an appended `## Task context` section and a warning names the template.

#### Scenario: retry prompt names the earlier failure

GIVEN attempt 1 of task A failed with an agent exit code
WHEN attempt 2 renders its prompt
THEN the prompt contains a previous-attempts entry for attempt 1.

#### Scenario: first attempt has no history block

GIVEN a task dispatching its first attempt
WHEN the prompt renders
THEN no previous-attempts block appears (and the `{{PREVIOUS_ERROR}}` token, if any, renders empty).

#### Scenario: custom template is selected per campaign

GIVEN `AF_PROMPT_FILE` names a template that is otherwise complete but omits the exact gate command
WHEN a prompt renders
THEN the template is used and the auto-append hardening still adds the missing gate command section.

#### Scenario: attempt facts render on every attempt

GIVEN a campaign with `defaults.max_attempts: 3`
WHEN attempt 1 and attempt 2 of a task render
THEN the prompts carry `{{ATTEMPT}}` substituted as `1` and `2` respectively, and `{{MAX_ATTEMPTS}}` substituted as `3`.

#### Scenario: conflict guidance only for merge-conflict retries

GIVEN a template with a `{{#CONFLICT}}…{{/CONFLICT}}` section
WHEN a first attempt renders, and when a retry whose previous error is an agent exit code renders
THEN the section text is absent from both prompts; WHEN a retry whose previous error is `merge of tf/A failed: ... CONFLICT ...` renders
THEN the section text appears.

#### Scenario: memory guidance only for memory-enabled workers

GIVEN a template with a `{{#MEMORY}}…{{/MEMORY}}` section
WHEN the prompt renders for a worker with `mcp: true`
THEN the section text appears; WHEN it renders for a worker without `mcp`, or with `mcp: false`
THEN the section text is absent.

## ADDED Requirements

### Requirement: Worker memory access (pi-memory)

A builtin worker (`cli: "builtin"`) whose `mcp` field is `true` SHALL have the native memory tools `memory_search`, `memory_store`, and `memory_stats` available alongside bash/write/edit. The tools SHALL operate directly on the pi-memory JSON store: `PI_MEMORY_STORE_DIR` when set, else `<HOME>/.pi/agent/memory/experiences.json`. `memory_store` SHALL append a schema-compatible entry — `mem_<base36>_<base36-millis>` id, ISO-8601 timestamp, `project` (defaulting to the campaign repo's basename), `topic`, `content`, `category` ∈ insight/pattern/decision/warning/todo/session, `tags`, `importance` 1–5 — via an atomic temp-file + rename write that never rewrites or deletes existing entries. `memory_search` SHALL return the top-N entries matching a query (keyword hits on topic, tags and content, boosted by importance), excluding superseded (`superseded_by` set) and expired (`valid_until` in the past) entries, with optional category filter and limit. `memory_stats` SHALL return entry counts by category. The memory tools SHALL be exempt from task scope guards (they never touch worktree files). A corrupt or missing store file SHALL degrade to an empty store rather than fail the attempt. Workers without `mcp: true` SHALL NOT have the memory tools registered.

#### Scenario: memory tools registered only when enabled

GIVEN a builtin worker with `mcp: true` and one without `mcp`
WHEN their tool lists are built
THEN only the mcp-enabled worker's list contains `memory_search`, `memory_store` and `memory_stats`.

#### Scenario: store round-trip is schema-compatible

GIVEN an empty store directory
WHEN `memory_store` writes an entry and `memory_search` queries for its topic
THEN the entry is returned with the stored topic, content, category, tags and importance, and the store file is valid JSON with an `entries` array.

#### Scenario: superseded entries are not searched

GIVEN a store containing an entry with `superseded_by` set
WHEN `memory_search` runs a query matching both it and a live entry
THEN only the live entry is returned.

#### Scenario: corrupt store does not fail the attempt

GIVEN a store file containing invalid JSON
WHEN the worker calls `memory_search` or `memory_stats`
THEN the tools return empty results and the attempt continues.

### Requirement: MCP tool access for builtin workers

A builtin worker whose `mcp` field is `true` SHALL have tools from configured stdio MCP servers available as `mcp__<server>__<tool>` functions. Server configuration SHALL be discovered from the first existing file of: the path in `AF_MCP_JSON` (when set), `<HOME>/.pi/agent/mcp.json`, `<repo>/.pi/mcp.json`. The file format SHALL be the pi-compatible `{"mcpServers": {name: entry}}` map honouring `command`, `args`, `env` (with `${VAR}` expansion from the orchestrator environment), `cwd`, `timeout` (seconds) and `enabled` (default true); entries with `url` (remote servers) or `enabled: false` SHALL be skipped, the former with a warning. The client SHALL speak JSON-RPC 2.0 over the child's stdio (newline-delimited): initialize handshake, `tools/list` for the tool surface, `tools/call` per invocation, with a per-request timeout defaulting to 60 seconds. A server that fails to spawn, handshake, or answer within its timeout SHALL have its tools reported as errors — the attempt SHALL continue, never crash. MCP children SHALL be spawned per attempt and killed when the attempt ends. Workers without `mcp: true` SHALL NOT spawn MCP clients.

#### Scenario: config discovery order

GIVEN `AF_MCP_JSON` naming an existing file
WHEN MCP servers are discovered
THEN only that file's entries are used; GIVEN it is unset, THEN `<HOME>/.pi/agent/mcp.json` wins over `<repo>/.pi/mcp.json`.

#### Scenario: remote and disabled entries are skipped

GIVEN an `mcp.json` with one `url` entry, one `enabled: false` entry, one stdio entry
WHEN servers are discovered
THEN only the stdio entry is connected and the url entry is warned about on the task log.

#### Scenario: tool call round-trip

GIVEN a discovered stdio server exposing an `echo` tool
WHEN the worker calls `mcp__<server>__echo` with `{"message": "hi"}`
THEN the tool result carries the server's response content.

#### Scenario: dead server degrades gracefully

GIVEN a configured server whose command exits immediately
WHEN the worker calls one of its tools
THEN the tool returns an error result naming the server, and the attempt continues.
