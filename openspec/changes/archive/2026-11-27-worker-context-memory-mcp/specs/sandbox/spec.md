# worker-context-memory-mcp — sandbox delta

## ADDED Requirements

### Requirement: MCP and memory server child environment

Processes spawned BY the builtin harness on a worker's behalf — MCP stdio server children and their tool calls — SHALL run under the same minimal-environment discipline as agent children (ADR-10): the system basics (PATH, HOME, temp dirs) plus the entry's declared `env` (with `${VAR}` values expanded from the orchestrator environment at spawn time). The orchestrator's full environment SHALL NOT be passed through; API keys other than what an entry explicitly declares SHALL NOT reach MCP children. `${VAR}` names that are unset or empty in the orchestrator environment SHALL expand to the empty string. The native memory tools SHALL bypass process spawning entirely (direct JSON store access) and therefore expose no environment at all.

#### Scenario: MCP child env is minimal and declared

GIVEN an mcp.json entry declaring `env: {"CACHE_DIR": "${HOME}/cache"}`
WHEN the harness spawns that server
THEN the child sees PATH/HOME/temp basics plus `CACHE_DIR` expanded from the orchestrator's HOME, and no other orchestrator variables.

#### Scenario: unset expansion is empty, not an error

GIVEN an entry env value `${NOT_SET_ANYWHERE}`
WHEN the server spawns
THEN the value expands to the empty string and the spawn proceeds.
