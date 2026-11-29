# Tasks: state-layout-campaign-home

## 1. XDG state-dir resolution

- [x] 1.1 `src/config.rs`: `xdg_state_home()`, `xdg_data_home()`, `repo_basename()`, `resolve_state_dir()`; `Settings::from_env` uses it; `worktree_root` derives from the resolved dir; replace the `"state"` literal in `main.rs` error hint with the resolved path.
- [x] 1.2 Unit tests (`config` mod tests): explicit `AF_STATE_DIR` wins (relative stays relative); XDG honored; XDG unset → `$HOME/.local/state`; `HOME` unset → `./.af-state` fallback; repo basename of `/`, `.`, `a/b/`, trailing slash; worktree root derives. `// spec:` for `config/environment-overrides` × the 3 new scenarios.
- [x] 1.3 Legacy hint: `legacy_state_entries(cwd) -> usize`; one stderr line from `af run` and `af status` only when `AF_STATE_DIR` unset and count > 0. Tests for both hint scenarios (`campaign/legacy-layout-hint`).

## 2. `af campaign` commands (`src/campaign.rs`)

- [x] 2.1 `new <name> [--repos <path>]`: name validation (empty / separators / exists), atomic temp-dir+rename create, files: executable `launch.sh`, `tasks.json` (empty-task scaffold with `_meta`), `workers.json` (scaffold), `README.md` stub, optional copied `repos.json`. Launcher pins `AF_STATE_DIR=<xdg_state_home>/agentflow/campaigns/<name>`, `--tasks`/`--workers` to the home's files, `mkdir -p`, forwards `"$@"`.
- [x] 2.2 `ls [--json]`: name, task count (parse `tasks.json`), last activity (mtime of `tasks.json`); human one-per-line, `--json` array.
- [x] 2.3 `rm <name> [--force]`: try-lock the state dir → refuse naming pid; y/N prompt unless `--force`; remove home + state dir.
- [x] 2.4 `migrate <path> [--name <name>]`: validate state-dir shape, derive name (strip `state-`), refuse if destination exists, move (rename, or copy+verify+remove across filesystems), copy + rewrite sibling launcher (`AF_STATE_DIR=` line) into `legacy-launch.sh`. Never deletes source on failure.
- [x] 2.5 `src/main.rs`: dispatch `campaign` with sub-subcommand parsing; `--help` text.
- [x] 2.6 Unit tests for validation helpers and the launcher rewrite substitution.

## 3. Contract tests (`tests/contract_campaign.rs`, all in temp dirs with `XDG_*` pointed there)

- [x] 3.1 new: layout + executable bit + cwd unchanged; existing name refused with no temp dir left; path-separator name refused.
- [x] 3.2 launcher: run generated `launch.sh -- --help`-style smoke in a scratch campaign; `af status` first line equals the pinned state dir.
- [x] 3.3 ls human + `--json` shape (array length, integer counts).
- [x] 3.4 rm refuses a held lock (pid named, nothing removed); `--force` without lock removes both dirs.
- [x] 3.5 migrate: state dir + sibling launcher → moved + rewritten; non-state dir refused; destination-exists refused with no side effects.
- [x] 3.6 `// spec:` markers on every test for all 11 scenarios across `campaign`, `config`, `cli`.

## 4. Taskfile generator follows the layout

- [x] 4.1 `taskfile/gen.py`: CLI default `out_root` → campaign home when `--out` omitted; `taskfile/launcher.py`: `state_dir` = `<xdg_state_home>/agentflow/campaigns/<name>` when `out_root` is a campaign home, else legacy `<out_root>/state-<name>`.
- [x] 4.2 Python tests (`tests/test_taskfile_*.py`): golden launcher unchanged for explicit `out_root`; new test for the campaign-home default path.

## 5. Repo restructure (private + public sync)

- [x] 5.1 `git mv config/dogfood*.json examples/dogfood/` (keep filenames), update README references in the same commit; `git mv CAMPAIGN-SUMMARY.md IMPROVEMENT_TRACKING.md docs/campaigns/`.
- [x] 5.2 `.gitignore` collapse: `/state/`, `/.af-state-*/`, `/state-*/`, `/state-*.sh` kept; remove now-redundant specific lines; keep ADR-8 private campaign dir list.
- [x] 5.3 Dogfood: `af campaign migrate` every root `state-*/` (34) with their launchers; confirm root has zero `state*` entries afterwards; nothing deleted by hand.
- [ ] 5.4 Public repo: apply the same tracked-file moves + `.gitignore` + code via the established per-file delta procedure; leak-scan (expected pre-existing hits unchanged); never copy migrated state.

## 6. Docs, CHANGELOG, traceability

- [x] 6.1 README: env table `AF_STATE_DIR` default row; new "Campaign home" section (`af campaign new|ls|rm|migrate`, layout diagram, XDG paths, the one default change called out); fix moved-file links.
- [x] 6.2 arc42 05 (building block: `campaign` module) and 07 (`config/` vs `examples/` vs campaign home in the deployment view).
- [x] 6.3 CHANGELOG `[Unreleased]`: Changed (default state dir — **BREAKING** for un-pinned runs) + Added (`af campaign`).
- [x] 6.4 Gates: `cargo test`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `./scripts/coverage-gate.sh`, `python3 -m pytest tests/test_taskfile_*.py`, `openspec validate --all --strict`, `tests/spec_traceability.rs` green.
