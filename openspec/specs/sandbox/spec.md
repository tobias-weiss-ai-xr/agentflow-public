# sandbox Specification

## Purpose
TBD - created by archiving change agent-sandboxing. Update Purpose after archive.

## Requirements

### Requirement: Agent environment allowlist

The agent CLI child process SHALL run with an empty environment plus: a fixed
set of system keys (PATH, HOME, USERPROFILE, TEMP, TMP, SYSTEMROOT, WINDIR,
COMSPEC, APPDATA, LOCALAPPDATA, PROGRAMFILES), the dispatched worker's
`api_key_env` (if set in the parent environment), and any keys named in
`AF_AGENT_ENV_PASSTHROUGH` (comma-separated). Git invocations and acceptance
gates SHALL inherit the full parent environment (trusted code).

#### Scenario: foreign secrets are not leaked

GIVEN the orchestrator process has env `TEST_AF_LEAK=leak-456`
WHEN an agent runs for a worker whose `api_key_env` is `TEST_AF_KEY`
THEN the agent child sees `TEST_AF_KEY` but does NOT see `TEST_AF_LEAK`.

#### Scenario: passthrough escape hatch

GIVEN `AF_AGENT_ENV_PASSTHROUGH=TEST_AF_EXTRA`
WHEN an agent runs
THEN the agent child sees `TEST_AF_EXTRA`.

### Requirement: Git hygiene for agent children

Agent children SHALL receive `GIT_TERMINAL_PROMPT=0` and an empty
`credential.helper` (via `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_0`/
`GIT_CONFIG_VALUE_0`) so a confused agent cannot hang on credential prompts
or use stored helpers.

#### Scenario: git hygiene pairs present

WHEN the agent environment policy is built
THEN it contains `GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_COUNT=1`,
`GIT_CONFIG_KEY_0=credential.helper`, and `GIT_CONFIG_VALUE_0=` (empty).

### Requirement: Sandbox wrapper hook

`af` SHALL support `AF_SANDBOX_CMD`: a whitespace-split command prefix
prepended to the agent argv (e.g. `firejail --net=none`). When unset, the
agent argv is unchanged. `af` SHALL document that real filesystem/network
containment requires such a wrapper and give per-OS recipes.

#### Scenario: wrapper prepended

GIVEN `AF_SANDBOX_CMD="echo wrapped"`
WHEN an agent dispatches
THEN the child argv starts with `echo wrapped <agent-cli> …`.

#### Scenario: unset wrapper is a no-op

GIVEN `AF_SANDBOX_CMD` is unset
WHEN an agent dispatches
THEN the child argv starts with the agent CLI as before.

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
