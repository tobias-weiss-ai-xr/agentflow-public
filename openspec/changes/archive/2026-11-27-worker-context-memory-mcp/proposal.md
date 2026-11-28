# Proposal: worker-context-memory-mcp (optimized dispatch context + optional pi-memory / MCP access)

## Why

Two worker-side gaps cost every campaign real quality:

1. **Dispatch context is one-size-fits-all.** Every attempt — first or fifth,
   clean or conflict-retry — gets the same boilerplate prompt. First attempts
   read merge-conflict rebase instructions they will never need; every attempt
   is missing basic orientation facts (which attempt this is, how many are
   budgeted). Nothing in the prompt tells a worker it may consult or feed
   cross-campaign memory, even when that capability exists.

2. **Workers cannot learn across campaigns.** The fleet runs `pi-memory`
   (experiential JSON store, `~/.pi/agent/memory/experiences.json`) for
   interactive sessions, but af workers are cut off from it: `pi` CLI workers
   load the user's pi packages only when the operator's global config happens
   to allow it (and there is no af-level switch to opt in or out), and the
   **builtin harness** (ADR-14) has exactly three tools — bash, write, edit —
   so it can neither consult prior learnings nor reach any MCP server.

## What changes

### A. Optimized prompt context (`{{ATTEMPT}}`, `{{MAX_ATTEMPTS}}`, `{{#CONFLICT}}`, `{{#MEMORY}}`)

- New placeholder `{{ATTEMPT}}` (1-based attempt number) and `{{MAX_ATTEMPTS}}`
  (the campaign's `defaults.max_attempts`), rendered as facts at the top of the
  prompt so a retry knows where it stands.
- New conditional `{{#CONFLICT}}…{{/CONFLICT}}`: the merge-conflict rebase
  guidance renders **only** when the task's previous error names a git merge
  conflict (the `merge of <branch> failed:` receipt text carrying git's
  `CONFLICT` marker). First attempts and gate-failure retries stop seeing it.
- New conditional `{{#MEMORY}}…{{/MEMORY}}`: capability guidance (search before
  starting, store what was learned at the end, project/category conventions)
  rendered **only** for workers with `mcp: true`.
- Default template (`prompts/worker.md`) and built-in fallback updated to use
  all of the above; the boilerplate is tightened without dropping any
  placeholder-guarantee obligation (scope, gate command, no token leaks).

### B. Worker field `mcp` (tri-state opt-in)

- `Worker.mcp: bool | absent` in `workers.json`. Absent (default) = legacy
  behaviour byte-for-byte (no argv change, no memory section, no tools).
  `false` = capabilities explicitly off: `pi` CLI workers get `--no-mcp`
  appended to argv (pi's documented kill switch; other CLIs are untouched —
  ADR-1, af stays CLI-agnostic). `true` = capabilities on: the memory/MCP
  prompt section renders, and builtin workers get the tools below.
- Existing workers.json files keep working unchanged (absent field).

### C. Native pi-memory access for builtin workers (`src/memory.rs`)

When `mcp: true`, the builtin harness exposes `memory_search`,
`memory_store`, `memory_stats` tools reading/writing the **pi-memory JSON
store directly** (`PI_MEMORY_STORE_DIR` override, else
`~/.pi/agent/memory/experiences.json`): schema-compatible entries
(`mem_<base36>_<base36-ms>` ids, ISO timestamps, importance 1–5,
category ∈ insight/pattern/decision/warning/todo/session), atomic
tmp+rename writes tolerant of pi-memory's own concurrent access, search that
skips superseded/expired entries and boosts importance. Store writes are
append-only new entries — af never rewrites or deletes pi-memory's records.

### D. Minimal MCP client for builtin workers (`src/mcp.rs`)

When `mcp: true`, the builtin harness connects **stdio MCP servers** declared
in a pi-compatible `mcp.json` (discovery: `AF_MCP_JSON` env override →
`~/.pi/agent/mcp.json` → `<repo>/.pi/mcp.json`) and exposes their tools as
`mcp__<server>__<tool>` functions. Per-attempt child lifecycle (spawn →
initialize → tools/list → tools/call → kill), `${VAR}` expansion in entry
env, per-request timeout, graceful degradation (a dead server disables its
tools; the attempt continues). HTTP/`url` entries are skipped with a warning
(stdio only, by design: no network trust surface). A `mcp_stub` fixture bin
gives tests — and operators — a deterministic offline MCP server.

## Why this shape

- **pi-memory native over MCP-bridge**: pi-memory is a JSON-file store with
  atomic writes and a documented flat schema. Writing schema-compatible
  entries + tolerant reads gives builtin workers real memory without a
  TypeScript bridge, a second store, or schema drift risk beyond the fields
  af sets (append-only; pi-memory's maintenance/forgetting keeps ownership).
- **Opt-in, not default-on**: the sandbox (ADR-10) promises the agent child a
  minimal environment; memory/MCP deliberately widen the capability surface
  (external side effects, server-spawned processes). Making them opt-in per
  worker keeps the default campaign sandbox-shaped.
- **`--no-mcp` for pi only**: pi is af's first-class CLI and documents the
  flag; every other CLI is reached verbatim per ADR-1.

## Impact

- `specs/lifecycle`: prompt rendering (modified), worker memory access (new),
  MCP tool access (new)
- `specs/config`: worker schema `mcp` field (modified)
- `specs/sandbox`: MCP server child environment (new)
- Code: `src/config.rs`, `src/execute.rs`, `src/harness.rs`, new
  `src/memory.rs`, new `src/mcp.rs`, new `src/bin/mcp_stub.rs`,
  `prompts/worker.md`
- Docs: README worker schema + memory/MCP section, `docs/workers.md`,
  arc42 03 (building blocks) / 06 (runtime), CHANGELOG
