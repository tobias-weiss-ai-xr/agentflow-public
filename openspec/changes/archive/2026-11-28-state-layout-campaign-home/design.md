# Design: state-layout-campaign-home

## Context

See proposal.md — Why. Current state that shapes the approach:

- `Settings::from_env` (`src/config.rs`) resolves `state_dir` from
  `AF_STATE_DIR` with the literal default `"state"`, and derives
  `worktree_root` from it unless `AF_WORKTREE_ROOT` is set. `main.rs`
  repeats the `"state"` literal once for an error hint.
- The taskfile package (`taskfile/gen.py`, `taskfile/launcher.py`) writes
  `<out_root>/config/<name>/` and renders a launcher pinning
  `AF_STATE_DIR=<out_root>/state-<name>`; its golden tests assert byte-exact
  launcher output for an explicit `out_root`.
- Every fleet launcher pins `AF_STATE_DIR` to an absolute path, so changing
  the *default* moves nothing that is running.
- `Store::acquire_lock` holds a pid-bearing lock file in the state dir for
  the duration of `af run` — the signal `campaign rm` must respect.
- Constraints: ADR-3 (greppable files), ADR-8 (no campaign specifics in the
  public repo — this change must stay generic), zero new runtime deps.

## Goals / Non-Goals

**Goals**

- The unset-`AF_STATE_DIR` path resolves deterministically and testably
  (env-only inputs: `AF_STATE_DIR`, `XDG_STATE_HOME`, `HOME`, `AF_REPO_DIR`).
- `af campaign` commands are pure filesystem operations with atomic creates,
  no partial writes, and an explicit refusal path (lock held / target exists).
- Golden-tested taskfile output is byte-identical when `out_root` is given.

**Non-Goals**

- Changing the on-disk layout inside a state dir.
- Auto-discovering or garbage-collecting old state dirs (`migrate` is
  explicit; `af clean` keeps its worktree-only meaning).
- Campaign homes on remote hosts.

## Decisions

### D1. Resolution order: `AF_STATE_DIR` → `$XDG_STATE_HOME/agentflow/<repo-basename>`

```rust
fn resolve_state_dir(repo_dir: &Path) -> PathBuf {
    if let Some(p) = non_empty_env("AF_STATE_DIR") { return PathBuf::from(p); }
    xdg_state_home().join("agentflow").join(repo_basename(repo_dir))
}
```

`repo_basename` = last non-empty, non-`.`/`..` component of the resolved
`AF_REPO_DIR` (falls back to `default` for `/` or empty). `xdg_state_home()`
= `$XDG_STATE_HOME` if absolute and non-empty, else `$HOME/.local/state`
(if `HOME` is unset too, fall back to `./.af-state` so tests and containers
never panic — documented).

*Why:* XDG Base Dir is the convention every Linux tool the fleet already runs
follows; keying by repo basename keeps two repos' campaigns apart without
config. *Alternative rejected:* `./.af-state/` in the cwd — still pollutes the
source tree, just less visibly; *rejected:* a single global `~/.af/` — mixes
repos and collides with `~/.af/` already used by the remote build gate.

### D2. The state directory is created on demand, not at `Settings` construction

`Settings` stays a plain value; the dir is `create_dir_all`'d by the existing
call sites that already write (`Store::new` callers, `prompts/`, `logs/`).
`af status` on a fresh system reports the path without creating anything.

### D3. `campaign` is a Rust-native subcommand, not a wrapper around taskfile

`src/campaign.rs` implements `new/ls/rm/migrate` directly with std only. The
launcher template is a `const` string in Rust rendered with the same
variables taskfile uses (`name`, state dir, paths). It uses the `--tasks`
/ `--workers` flags (the same contract taskfile's launcher uses), forwards
`"$@"`, and does **not** embed fleet specifics (ADR-8): no key loading, no
gateway preflight — those remain the taskfile's job for fleet campaigns.

*Why:* the taskfile package needs Python and encodes private campaign
conventions; `af campaign` must work on every host with only the binary and
stay public-repo-clean. *Alternative rejected:* `af campaign new` shelling
out to `python3 -m taskfile.gen` — couples a Rust command to a Python
package and to private conventions.

### D4. Atomic create, refuse-when-locked, move-not-delete

- `new`: build in `<campaigns>/.tmp-<name>-<pid>`, then `rename` to
  `<campaigns>/<name>`; a rename over an existing dir fails on Linux for
  non-empty targets, and the pre-check gives a clear error first.
- `rm`: `Store::acquire_lock` on the campaign's state dir is *attempted*; if
  it fails, a run is live → refuse and print the pid from the lock file.
  Otherwise remove home + state dir after a y/N prompt (or `--force`).
- `migrate`: validate source (`run-state.json` or `receipts/` present),
  refuse if the destination exists, `fs::rename` across the same filesystem
  or recursive copy+verify+remove when it is not (prints which). Launcher
  rewrite = a line-anchored substitution of `AF_STATE_DIR=…` only.

### D5. Taskfile: change the default `out_root` only

`taskfile/gen.py` currently requires `out_root` (CLI positional defaulting
to `REPO_ROOT`). This change makes the *CLI* default resolve to the campaign
home (`xdg_data_home()/agentflow/campaigns/<name>`) **only when the `--out`
flag is omitted**, and updates `launcher.py` to derive `state_dir` from
`out_root` as `<state_home>/agentflow/campaigns/<name>` when `out_root` is a
campaign home, keeping `<out_root>/state-<name>` otherwise. The golden tests
pass an explicit `out_root`, so they stay byte-identical.

### D6. Repo restructure is a one-time mechanical commit

`git mv config/dogfood*.json examples/dogfood/` (flattened names preserved
so README links change in the same commit), `git mv CAMPAIGN-SUMMARY.md
IMPROVEMENT_TRACKING.md docs/campaigns/`, `.gitignore` reduced to
`/state/`, `/.af-state-*/`, and the existing per-campaign private dir list
(which must stay: those dirs are private campaign configs, ADR-8). The
untracked `state-*/` dirs and `state-*.sh` launchers are moved with the new
`af campaign migrate` as the dogfood of this change.

## Risks / Trade-offs

- **[Un-pinned `af run` now writes under `~/.local/state`]** → intended; one-release hint line if a legacy `./state*` exists in cwd; README + CHANGELOG mark it as the only default change. Fleet launchers pin the path.
- **[Two repos with the same basename on one host]** → share a state dir namespace; mitigated by the single-writer lock (second run refuses) and documented; a future `AF_CAMPAIGN_NAME` can disambiguate without changing the layout.
- **[`migrate` across filesystems]** → copy+verify+remove path, explicit in output; the source is never deleted before the destination verifies.
- **[Public repo sync]** → the restructure commit is wholesale-safe (moved tracked files are identical in both repos except the known sanitized set); the leak-scan must be re-run after the `.gitignore` edit because it touches ADR-8 territory.
- **[Coverage floor]** → every new function lands with unit tests in `src/campaign.rs`/`config.rs`; CLI paths covered by `tests/contract_campaign.rs` in temp dirs.

## Migration Plan

1. Land code + tests (behavior for explicit `AF_STATE_DIR` unchanged).
2. Same PR: repo restructure commit (tracked moves), `.gitignore` collapse.
3. Dogfood: `af campaign migrate` the 34 root `state-*/` dirs + 35 launchers in the private repo; delete nothing by hand.
4. Rollback: revert the PR; state dirs already migrated remain valid under explicit `AF_STATE_DIR` in their rewritten launchers.

## Open Questions

- Whether `af campaign ls` should also show campaigns whose home is gone but state dir remains (orphans). Deferred; the state dir path is predictable, so a `--orphans` flag can be added later without layout changes.
