# Tasks: worker-context-memory-mcp

## 1. Worker `mcp` field (config)

- [x] 1.1 Contract test: `workers.json` parses `"mcp": true` / `"mcp": false` / absent → `Option<bool>` (absent = `None`); validation accepts all three (tests/contract_config.rs)
- [x] 1.2 `src/config.rs`: `Worker.mcp: Option<bool>` with `#[serde(default)]`, doc comment, Default impl update
- [x] 1.3 Contract test: `spawn_argv` appends `--no-mcp` for `cli == "pi"` + `mcp == Some(false)` (never otherwise, never for other CLIs), positioned with built-in flags before `args` and always before `-p @file` (tests/contract_prompt.rs)
- [x] 1.4 `src/execute.rs`: implement the `--no-mcp` argv rule

## 2. Prompt context (render)

- [x] 2.1 RED tests: `{{ATTEMPT}}`/`{{MAX_ATTEMPTS}}` render the attempt facts (attempt 1 and retry); `{{#CONFLICT}}` section renders only when the previous error text carries git's `CONFLICT` marker (gate-failure retry and first attempt drop it); `{{#MEMORY}}` section renders only for `mcp == Some(true)`; no `{{` token leaks on any path (tests/contract_prompt.rs + src/execute.rs unit tests)
- [x] 2.2 `src/execute.rs`: extend `render_prompt` (attempt, max_attempts params), conflict detection helper, memory-section gate, conditional rendering wiring
- [x] 2.3 Update call site(s) in `execute_task` (attempt, `cfg` defaults)
- [x] 2.4 Rewrite `prompts/worker.md` + `DEFAULT_PROMPT` (src/execute.rs): attempt facts block, `{{#CONFLICT}}` rebase section, `{{#MEMORY}}` capability guidance, tightened boilerplate — all existing placeholders/conditionals preserved

## 3. pi-memory native tools (memory)

- [x] 3.1 RED unit tests (src/memory.rs): store path resolution (`PI_MEMORY_STORE_DIR` override with injected lookup → `<dir>/experiences.json`, default under HOME); `store` appends a schema-compatible entry (id format `mem_<b36>_<b36-ms>`, ISO timestamp, required fields) with atomic tmp+rename write; `search` skips superseded (`superseded_by` set) and expired (`valid_until` past) entries, scores keyword hits (topic ×3, tags ×2, content ×1) with importance boost, respects limit + category filter; `stats` returns counts; corrupt store file degrades to empty (never panics); concurrent tmp names don't collide (pid + counter suffix)
- [x] 3.2 Implement `src/memory.rs` (`Entry`, `load`, `store`, `search`, `stats`, path resolution)
- [x] 3.3 Harness wiring RED test: builtin `run_tool` dispatches `memory_search`/`memory_store`/`memory_stats` only when the tools are registered (mcp-enabled worker), returns `unknown tool` otherwise; memory tools are exempt from scope guards (they never touch the worktree)
- [x] 3.4 `src/harness.rs`: tool registration + dispatch + schemas (conditional), repo-name default for `project`

## 4. MCP stdio client (mcp)

- [x] 4.1 RED unit tests (src/mcp.rs): config discovery (`AF_MCP_JSON` override with injected lookup → `~/.pi/agent/mcp.json` → `<repo>/.pi/mcp.json`); parse pi-format entries (command/args/env/cwd/timeout/enabled), `${VAR}` env expansion, `url` entries skipped, `enabled: false` skipped; handshake + tools/list against the `mcp_stub` fixture; `tools/call` round-trip; request timeout → error; dead server → tools unavailable, error result, no panic
- [x] 4.2 Implement `src/mcp.rs` (`ServerConfig`, `discover`, `Client`: spawn/initialize/tools list/call, reader thread + channel, Drop kills child)
- [x] 4.3 `src/bin/mcp_stub.rs`: deterministic offline MCP stdio server (initialize → tools/list with `echo` + `fail` tools → tools/call), used by tests and operators
- [x] 4.4 Harness wiring RED test: mcp-enabled builtin worker sees `mcp__stub__echo` in its tools list and can call it; non-enabled worker does not
- [x] 4.5 `src/harness.rs`: spawn clients when enabled, expose `mcp__<server>__<tool>` tools (name/description/schema from tools/list), dispatch `tools/call`, kill on attempt end

## 5. Gates + docs + sync

- [x] 5.1 Full gates: `cargo test` (all new + existing green), `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `openspec validate --all --strict`, coverage gate ≥ floor (raise-only)
- [x] 5.2 Docs: README (worker `mcp` field + memory/MCP capabilities + prompt placeholders), `docs/workers.md` (evidence), arc42 03 building blocks (memory.rs, mcp.rs) + 06 runtime (dispatch context), CHANGELOG [Unreleased]
- [x] 5.3 `// spec:` markers for new behaviour; spec_traceability green
- [x] 5.4 Commit, push, sync to public repo (sanitized), push public
