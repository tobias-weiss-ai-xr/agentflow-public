# 7. Deployment View

## 7.1 Topology

```mermaid
flowchart LR
  subgraph Host[Developer / CI machine]
    AF[af binary]
    GIT[git CLI]
    AGENT[agent CLI: pi, opencode, …]
    GATE[acceptance gate shell]
  end
  AF --> GIT
  AF -->|scoped env| AGENT
  AF -->|scoped env| GATE
  AGENT -->|OpenAI-compatible API| P[LLM providers]
```

![Deployment view](assets/07-deployment.png)

## 7.2 Deployment details

| Item | Detail |
|------|--------|
| Artifact | Cargo crate `agentflow` → single binary `af` (also published to crates.io). Packaging/distribution: nix flake (`flake.nix`) → package, static binary, container image (§7.5) |
| Host | Linux, macOS, Windows (WSL). CI: GitHub Actions (Ubuntu) |
| Preconditions | `git` on PATH; an OpenAI-compatible agent CLI on PATH; network to LLM providers |
| Data | Input JSON from `--tasks/--workers/--repos` (classic `config/*.json`, tracked examples in `examples/dogfood/`, or a **campaign home**); the **state dir** (`run-state.json`, receipts/, logs/, worktrees/) is the only writable runtime dir: an explicit `AF_STATE_DIR`, else `$XDG_STATE_HOME/agentflow/<repo-basename>/` (`~/.local/state/…`; `./.af-state` when `HOME` is unset). A campaign home (`$XDG_DATA_HOME/agentflow/campaigns/<name>/`: tasks/workers/repos.json, generated `launch.sh`, optional `legacy-launch.sh`) pins its own state dir under `$XDG_STATE_HOME/agentflow/campaigns/<name>/`; `af campaign new\|ls\|rm\|migrate` manages it and `taskfile.gen` writes there by default. |
| Env vars | `AF_REPO_DIR`, `AF_STATE_DIR`, `AF_MAX_PARALLEL`, `AF_BRANCH_PREFIX`, `AF_POLL`, `AF_GATE_ENV`, `AF_TASKS_JSON`, `AF_WORKERS_JSON`, `AF_REPOS_JSON`, `AF_AGENT_TIMEOUT_S`, `AF_AGENT_STALL_S`, `AF_MAX_WALL_CLOCK_S`, `AF_SANDBOX_CMD`, `AF_AGENT_ENV_PASSTHROUGH`, `AF_NO_REUSE`, `AF_WORKTREE_ROOT` |
| Two modes | Interactive local; CI front-end (status board as machine-readable JSON) |

## 7.3 Security at the boundary (deployment)

- The public repo contains **no** secrets, hosts, or internal campaign data
  (ADR-8); `workers.json` is git-ignored, `workers.json.example` exists.
- Gate/agent subprocesses run with scoped env (only declared vars passed via
  `AF_GATE_ENV` / `AF_AGENT_ENV_PASSTHROUGH`), capturing only stdout/stderr
  into per-task logs.
- Gates run in the task's worktree dir, not the base repo, so a malicious task
  cannot mutate live state during operation.
- The agent child gets an **empty environment** plus system basics, the
  dispatched worker's `api_key_env`, and `AF_AGENT_ENV_PASSTHROUGH`; other
  workers' keys and orchestrator secrets are withheld (ADR-10).

## 7.4 CLI commands

```
af run       [--once] [--dry-run] [--worker NAME] [--task ID] [--poll SECS] [--tasks FILE] [--workers FILE] [--repos FILE]
af status    [--json]
af api       status [--json] | results --task ID
af attach    ID
af cost      [--task ID] [--last] [--since DATE|UNIX_TS]
af clean     [--dry-run]
af recover   --task ID [--attempt N] [--dry-run]
af validate  [--worker NAME] [--tasks FILE] [--workers FILE]
af campaign  new <name> [--repos FILE] | ls [--json] | rm <name> [--force]
             | migrate <state-dir> [--name <name>]
af --help | --version
```

### Exit codes

| Code | Meaning |
|------|---------|
| `0` | Done — every in-scope task reached `done` (or `--dry-run`/`--once` finished its work) |
| `1` | `recover`: the archived work still fails its re-check (branch kept) |
| `2` | Configuration error, unknown flag/command, or **deadlock** (no task can make progress), or `recover`: nothing to recover / unknown task / no archive for the requested `--attempt` |
| `3` | Stopped early — the wall-clock budget was exhausted before every in-scope task could be started |

## 7.5 Packaging & artifacts (nix flake)

One `flake.nix` derives every artifact from the same tracked source and the
committed `Cargo.lock` (`cargoLock.lockFile` — no hash pinning); `flake.lock`
pins the nixpkgs channel, so the toolchain (cargo/rustc/gcc) is byte-stable
across machines. Declared for `x86_64-linux` and `aarch64-linux`.

| Output | Command | Result | What it is |
|--------|---------|--------|------------|
| `.#default` | `nix build .#default -o result-af` | `result-af/bin/af` | glibc binary; prebuilt nixpkgs toolchain |
| `.#static` | `nix build .#static -o result-af-static` | `result-af-static/bin/af` | **static-pie musl ELF** — no interpreter, no glibc floor; runs on any Linux |
| `.#image` | `nix build .#image -o result-image` | `result-image` → `docker load` | campaign-runner image `agentflow:<ver>` (§7.7) |

Driver script `scripts/dist/nix-build.sh <default\|static\|image>` wraps the
nix invocation (PATH + experimental features) for environments where nix is
installed user-local (WSL). Container-built glibc Linux binaries (glibc
≥ 2.32 floor, §7.6) come from `scripts/dist/build-x64.sh` (docker bookworm on
x86_64) → `/tmp/af-dist/af-linux-x64`, and `scripts/dist/build-arm64.sh`
(native docker on an aarch64 host, built from the same source and pulled
back) → `/tmp/af-dist/af-linux-arm64` — the exact names the §7.6 fleet
playbook selects on. Both run inside WSL and build from `git archive HEAD` of
the **local checkout**: the repo is private, so the former GitHub https clone
died without credentials and its failure was swallowed, silently re-shipping
a stale binary. Both scripts are therefore **version-gated** — they abort
unless the built binary reports `af <Cargo.toml version>` (for arm64 this is
checked on the aarch64 build host, which can run it; an x86_64 controller
cannot).

**Rejected alternative:** hand-rolled musl via `RUSTFLAGS="-C
target-feature=+crt-static -C link-arg=-static"` produces a binary that
compiles clean but **segfaults at runtime** (reproduced on two kernels).
`pkgsStatic` wires the same flags correctly — do not retry the hand-rolled
route. Similarly, `rust:1-slim` floats to the newest Debian (glibc 2.39
requirement); pin a bookworm base for portable glibc builds.

## 7.6 Fleet rollout

A private ansible playbook distributes the built artifacts to fleet hosts
(kept out of this public repo per ADR-8 — it references internal hosts):

- targets every reachable Linux host; per-host architecture selects
  `af-linux-x64` vs `af-linux-arm64`; installs to `/usr/local/bin/af` (0755).
- **Windows hosts run af inside WSL** — the Linux artifacts apply as-is; there
  is deliberately **no native Windows binary**. Install the x86_64 binary into
  the WSL distro's PATH (e.g. `~/.local/bin/af`).
- **glibc guard:** the bookworm-built binary needs glibc ≥ 2.32; hosts below
  that keep a **natively built** binary (rustup + `cargo build --release` on
  the host) and the playbook skips them with a note instead of clobbering a
  working install.
- the `.#static` output removes the glibc floor entirely — rolling static
  binaries to all hosts collapses the native-build special cases (planned).
- unreachable hosts (VPN-only laptops, sleeping machines) are skipped
  (`ignore_unreachable`) and picked up on the next run.

Two failure modes learned en route, both now encoded as guards: `set -o
pipefail` + `head` in an ansible `shell` task turns SIGPIPE into rc=141 on
hosts whose `ldd --version` prints multiple lines (use `awk 'NR==1'`), and a
"verified" rollout must run the binary (`af --version`) — a stale artifact in
the distribution directory can otherwise ship silently (this bit exactly
once: a broken musl binary overwrote good glibc ones across hosts).

## 7.7 Containerized running

`agentflow:<ver>` is a **campaign-runner** image, not a slim CLI shim — it
carries af plus the toolchain gates and agent tools need: `git`, `cargo`,
`rustc`, `gcc`, `bash`, `coreutils`, `gnugrep`, `gnused`, `findutils`,
`cacert` (`SSL_CERT_FILE` preset for rustls-native-certs).

- `ENTRYPOINT` is `af`, so everything after the image name is af arguments:
  `docker run agentflow:0.1.0 --version` works; toolchain shells use
  `--entrypoint bash`.
- Mount what a campaign touches: the target repo (rw — worktrees, branches,
  merges happen there) and the config directory. `AF_REPO_DIR` / `AF_STATE_DIR`
  point at the mounts; `run --dry-run` and `validate` need no state write
  access, real runs should mount the state dir too or it lives in the
  container layer and is lost on removal.
- Validated end-to-end: `af --version`, full toolchain present, and `af
  validate` on the real campaign config produces byte-identical output inside
  the container and on the host.

nix notes that cost an hour each, kept here as warnings: nix only reads
**git-tracked** files — `git add -N` new files before building; and do not
inline nix/docker commands through a Windows→WSL shell hop (path mangling),
use a script file.
