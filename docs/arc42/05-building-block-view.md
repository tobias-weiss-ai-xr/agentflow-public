# 5. Building Block View

## 5.1 Whitebox Overall

```mermaid
flowchart TB
  subgraph af[af binary]
    M[main.rs — CLI parse, wiring, exit codes]
    subgraph lib[agentflow crate]
      RUN[run — dispatch loop, reap, retry, budgets, auto-reuse, recover, cost, status, attach, stop]
      DIR[director — control loop: typed actions, validation, request prompt, journal]
      DEC[decision — triage of failed attempts, director pre-screen, bands, journal, af decisions]
      EX[execute — worktree → agent CLI or builtin → gate → merge/archive]
      HARNESS[harness — native in-process agent: chat completions, tools, scope enforcement, token capture]
      WT[worktree — create/remove/merge/archive/parse/heal/clean]
      G[gate — run_accept, shell, timeout, scoped env]
      ST[state — atomic JSON, receipts, lock, journal]
      SCH[scheduler — DAG, depths, ready queue, contention, priority, deadlock]
      RT[router — UCB1, cost tie-break, duration tie-break]
      COST[cost — Basis, estimate_usd, size_ratio, waste/recovery ledger]
      EXP[export — schema-v1 JSON Lines ledger export, select_receipts]
      EVID[evidence — per-task evidence pack: declaration, receipts, journal, git]
      TX[transcript — JSON Lines parse, human-readable rendering, token/cost capture]
      SUB[subprocess — spawn, timeout, stall watchdog, kill-tree]
      CFG[config — serde load, validate, touch, repos]
      VER[version — pure semver / git-version rules]
    end
  end
  BUILD[build.rs — git facts → AF_BUILD_VERSION]
  M --> RUN
  M --> CAMP[campaign — homes: new/ls/rm/migrate]
  CAMP --> CFG
  RUN --> SCH
  RUN --> EX
  RUN --> RT
  RUN --> COST
  RUN -->|window selection| EXP
  EXP -.->|CostFilter| RUN
  EXP --> ST
  M --> EXP
  M --> EVID
  EVID --> EXP
  EVID --> ST
  EVID -->|journal records| DEC
  EVID -->|journal records| DIR
  EVID -->|git diff --stat| GIT
  RUN --> WT
  RUN -->|decision points| DIR
  DIR -->|consult_cli / complete_once| EX
  DIR -->|memory snippets| HARNESS
  DIR -->|rewrite tasks.json| CFG
  EX --> WT
  EX --> G
  EX --> ST
  EX --> TX
  EX --> SUB
  EX -->|worker cli == builtin| HARNESS
  HARNESS -->|chat/completions| LLM[LLM provider]
  HARNESS --> SUB
  SCH --> CFG
  WT -->|git CLI| GIT[git]
  EX -->|agent CLI| AGENT[pi etc.]
  EX -->|gate shell| GATE[accept command]
  M -.->|--version / -V| VER
  BUILD -. include! .-> VER
```

![Whitebox overall](assets/05-whitebox.png)

*(The Mermaid source above is authoritative; the rendered PNG does not yet
show the `campaign` module — `main → campaign → config` — nor the
`export`/`evidence` modules — `main → export`, `main → evidence → export`.)*

`main.rs` reads `AF_BUILD_VERSION` (emitted by `build.rs` from git facts via
`version::compose`) for `--version`; at runtime the orchestrator never calls
`version` — it is build tooling shared verbatim with the build script.
`execute` dispatches either an external agent CLI (`pi`, opencode, …) or, when
the worker's `cli` is `"builtin"`, the in-process native harness (`harness::run`).

## 5.2 Module responsibilities and dependencies

LOC measured with `wc -l` on the current tree.

| Module | LOC | Responsibility | Depends on | Depended on by |
|--------|-----|----------------|-----------|----------------|
| `main.rs` | ~980 | Parse args (`run/status/api/attach/cost/evidence/decisions/clean/recover/validate/stop/campaign`, `--no-director`), load config, wire runtime, exit codes (`0/2/3/4`); legacy-layout hint before config load | `config`, `campaign`, `run`, `decision` | — |
| `campaign` | 818 | Campaign homes under `$XDG_DATA_HOME/agentflow/campaigns/<name>/`: `new` (atomic temp+rename, generated `launch.sh`, scaffolds), `ls`, `rm` (lock-aware), `migrate` (move-not-delete, cross-fs copy+verify, launcher rewrite + root delegate); pure over an injected env lookup | `config` (`xdg_*`, `legacy_state_entries`), `state` (lock), serde | `main` |
| `config` | ~2650 | Load/validate `tasks.json` (incl. the `goal` block: `statement`, `done` gate, `director` limits, and the `decisions` block: `worker`, band edges, `timeout_s` — ADR-18), `workers.json`, `repos.json`; `Task`, `Worker`, `WorkerDefaults`, `Settings`; `resolve_state_dir` (explicit → XDG → HOME → `./.af-state`, keyed by repo basename); `touch` validation; cycle detection | serde | `run`, `execute`, `harness`, `main`, `campaign` |
| `scheduler` | 579 | DAG build + depths, ready queue (deps, contention, priority, retry budget), deadlock detection — pure functions, no I/O | `config` | `run` |
| `director` | 3437 | Advisory control loop for campaigns with a `goal.director` (ADR-17): `actions` (typed `Action` parse tolerant of prose/unknown kinds, pure `validate`, `apply` → atomic `tasks.json` rewrite + run-state re-arm), `prompt` (request renderer: goal, done-gate output, task facts, budgets, prior actions, memory snippets for `mcp: true`), `journal` (append-only `director.jsonl`, tolerant `read_all`, summary), `control` (`Control`: budget bookkeeping, decision-point reasons, `at_focusing` = parse → evaluate → write → journal, `cost_trigger`, `periodic_due`, status line/JSON, dry-run lines) | `config`, `state`, `gate` (via `run`), `execute` (`consult_cli`), `harness` (`complete_once`), `memory`, `transcript`, `serde_json` | `run` |
| `decision` | ~1330 | Decision layer (ADR-18): `mod` (Decider transport over `execute::consult_cli` with the `decide` label, band policy, `__decide__` receipts, decide-server response parsing, fail-open), `triage` (two bounded questions `fault`/`next` + the decision table on existing rails), `journal` (append-only `decisions.jsonl`, tolerant `read_all`), `report` (`af decisions`: bands, top answers, realized pass rates, uncalibrated warning) | `config`, `state`, `execute` (`consult_cli`), `serde_json` | `run`, `director` (pre-screen), `main` |
| `router` | ~470 | UCB1 worker selection from receipts; cost tie-break on the EFFECTIVE basis (`Router::set_assumed_price` carries the campaign assumption); duration tie-break (measured mean) | `state`, `config`, `cost` | `run` |
| `execute` | ~3050 | Task lifecycle (and `consult_cli`, the shared CLI consult transport for director and decide worker, plus `attempt_branch_is_durable`): worktree create (or seed at an archive — `seed_from_archives`) → prompt render (incl. the kept-work section) → spawn agent CLI or builtin harness → gate → merge/archive; attempt/retry loop; dirty-commit; scope check; preserve_work on every failure path; `classify_failure` / `gate_infra_failure`, the single source of truth for `failure_class` | `worktree`, `gate`, `state`, `subprocess`, `transcript`, `config`, `harness` | `run`, `harness`¹ |
| `memory` | 541 | Native pi-memory access for `mcp: true` builtin workers: tolerant `Entry` parse (pi-memory schema), append-only atomic store writes (`experiences.json`, unique tmp names), keyword search (topic×3/tags×2/content×1, importance-boosted) skipping superseded/expired entries, stats counts; corrupt store degrades to empty | `state` (`now_ts`), serde | `harness` |
| `mcp` | 628 | Minimal MCP stdio client for `mcp: true` builtin workers: pi-compatible config discovery (`AF_MCP_JSON` → `~/.pi/agent/mcp.json` → `<repo>/.pi/mcp.json`), `${VAR}` env expansion, remote (`url`) entries skipped, per-attempt child lifecycle (spawn → initialize → tools/list → tools/call → kill), reader-thread + channel, per-request timeout; dead servers degrade to error results | serde_json, std | `harness` |
| `harness` | 1362 | Native in-process agent for `cli: "builtin"`: OpenAI-compatible `/chat/completions` round-trips, tools (`bash`/`write`/`edit`, plus memory/MCP tools for `mcp: true` workers), scope enforcement, turn caps, first-class token/cost capture (no transcript parsing) | `config`, `subprocess`, `gate` (`shell`), `memory`, `mcp`, `execute`¹ | `execute` |
| `worktree` | 1093 | `git worktree add/remove`, branch delete, merge (serialized per repo), conflict detection, archive (`<branch>-rejected-[<attempt>-]<ts>`), parse archived name, heal stale, clean, commits_ahead, is_dirty, commit_all | git subprocess | `execute`, `run` |
| `gate` | 128 | Run `accept` shell with scoped env + timeout; exit-0 contract; replay contract (`AF_GATE_REPLAY`) | `subprocess` | `execute`, `harness` (`shell`) |
| `state` | ~880 | Read/update/append `state/` JSON atomically (single writer, lock file); receipts (with `outcome`, `cost_micros`, `failure_class`); `counts_as_verdict()`; `TaskStatus` (incl. `budget_credit` / `interruptions` and `attempt_ceiling`, which adds both), `AttemptPhase`; `BUDGET_CREDIT_MAX` / `INTERRUPTION_CREDIT_MAX` | serde | `run`, `execute`, `router`, `cost` |
| `subprocess` | 545 | Spawn → optional streaming tail → wait with timeout → stall watchdog → kill-tree; `CmdKind` (Success/NonZero/Timeout/Stalled/Missing); `EnvMode` (trusted/sandbox) | std | `execute`, `gate`, `harness` |
| `transcript` | 725 | Parse JSON Lines agent transcript → human-readable log; extract `totalTokens` + `cost.total` (micro-USD); `Usage` struct | serde_json | `execute` |
| `cost` | ~480 | `Basis { Priced(f64), Sized(f64) }`; `basis` (declared) and `effective_basis` (the ladder: own price > own `params_b` > assumed price > `None`); `estimate_usd`; `size_ratio`; cost-basis comparison; expense classification; waste/recovery ledger | std (pure; no I/O) | `run`, `export`, `router`, `config` |
| `export` | 546 | Stable schema-v1 JSON Lines export of the selected cost ledger (`af cost --export PATH|-`): `select_receipts` — the ONE window selection, imported back by `run::cost` so the report and the export cannot drift; `export_record` renders one compact JSON object per receipt with the v1 keys in pinned order, reading every field BY KEY from the receipt's own serialization (an absent key exports `null`, a missing `receipt_version` exports `0`) and deriving `cost_basis`/`cost_est_micros` from the same expense ladder the COST column folds; `export` writes atomically (`-` = stdout, summary to stderr), warns on torn receipts like the text report and never blocks on them; byte-identical output for the same input | `config`, `cost`, `state`, `run` (`CostFilter`) | `run::cost`, `evidence`, `main` |
| `evidence` | 637 | One pretty-printed JSON evidence pack per task (`af evidence --task ID [--out PATH]`, schema v1: `schema_version`, `task`, `receipts`, `journal`, `git` in pinned order): the task's declaration from the loaded tasks config (`id/title/deps/scope/accept/repo`), its receipts re-rendered through `export::export_record`, the verbatim `decisions.jsonl`/`director.jsonl` records naming the task (in file order), and the git facts of its newest merged or recovered receipt (`base_commit`, `commit`, `git diff --stat` between them — the whole `git` part is `null` when no receipt carries a `commit` or the diff cannot be computed). A missing/unreadable source degrades to an empty part, never to an error; only an unknown task id is an error (non-zero exit, one stderr line); `--out` writes atomically | `config`, `cost`, `state`, `export`, `decision::journal`, `director::journal`, `subprocess` (git) | `main` |
| `run` | ~5700 | Dispatch loop, reap (+ decision-layer triage after the deterministic rules, `Reaped`/`TriageCtx`), retry, budget caps, auto-reuse, director decision points incl. point (f) `triage` + done gate (exit `4`), `af recover`, `af cost`, `af status` (director line), `af attach`, `af api`, `af stop`, hot-reload, heal stale, `branch_merged_into_head`, `CostFilter` | All (incl. `director`) | `main`, `export` |
| `version` | 120 | Pure version-composition rules (semver tag + clean tree → plain `X.Y.Z`; else `base+<count>.<sha>[.dirty]`); std-only, tested in-crate and shared verbatim with `build.rs` via `include!` | std (no crate internals) | `build.rs` (`include!`), `tests/version.rs` |

¹ `execute` and `harness` deliberately share `pub(crate)` helpers in both
directions (`scope_violations`, `agent_env`, `changed_paths`) — an inner
pairing kept out of the public API (see 5.3).

## 5.3 Dependency rules (enforced in review / CI)

- Acyclic layering: `config` / `scheduler` / `router` / `cost` / `transcript` /
  `gate` / `subprocess` / `state` / `version` import **no** other core module
  (pure data + logic); `harness` imports `config` / `subprocess` / `gate` and
  `execute` helpers; `execute` imports `worktree` / `gate` / `state` /
  `subprocess` / `transcript` / `harness`; `director` imports `config`,
  `state`, `memory`, `transcript` and the two transports (`execute`'s
  `consult_cli`, `harness::complete_once`) but never `worktree` or `gate`
  — it cannot merge or judge (ADR-17); the done gate is run by `run` through
  `gate::run_accept`; `decision` imports `config`, `state` and only
  `execute`'s `consult_cli` — it advises and journals, it never merges,
  dispatches or judges (ADR-18); `run` imports everything.
- The `execute` ↔ `harness` pairing is the deliberate exception: shared
  `pub(crate)` helpers (`changed_paths`, `scope_violations`, `agent_env`) are
  NOT public API and never cross into `run`.
- `state` has no core dependencies (I/O only).
- `export` and `evidence` are the read side of the ledger and import no
  dispatch machinery: `export` imports `config` / `cost` / `state` plus
  `run`'s `CostFilter`, `evidence` adds the two journals (`decision`,
  `director`) and one trusted `git diff --stat` subprocess. The
  `export` ↔ `run::cost` pairing is the second deliberate exception (after
  `execute` ↔ `harness`): the type goes one way (`CostFilter`), the ONE
  window selection goes the other (`select_receipts`), so the text report
  and the JSON Lines export always select the same receipts.
- `version` is std-only; it is the single source of truth for build-time
  versions, included verbatim by `build.rs` (one implementation, compiled in
  both the crate and the build script).
- No module spawns non-child processes other than `git` / agent / gate
  subprocesses; the builtin harness talks to providers over HTTPS.
- Public functions carry **contract tests** (see 10) — total functions, defined
  exit/error contracts, no panics across module boundary except documented ones.
