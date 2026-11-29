# Proposal: state-layout-campaign-home (stop polluting the repo root; give every campaign a home)

## Why

The agentflow repo root currently holds **70 `state-*` entries** (34 state dirs,
35 launcher scripts, 80 MB in a single one) plus ~45 per-campaign config dirs
and ~100 `dogfood*` JSON files under `config/`. Nothing in af requires this:
`AF_STATE_DIR` merely *defaults* to the relative path `state`, and the
taskfile generator's launcher template (`taskfile/launcher.py`) hard-codes
`<out_root>/state-<name>` next to whatever `out_root` happens to be. When the
repo you develop in is also the directory you launch campaigns from, every
campaign leaves its receipts, worktrees, logs and launcher behind in the
source tree — gitignored, untracked, and never cleaned.

This change gives campaign runtime artifacts a proper home outside the source
tree, makes that home the default, and adds first-class `af campaign`
commands so launchers are generated, listed, archived and removed by af
itself instead of by hand-written scripts.

## What Changes

- **Default state directory moves to XDG.** When `AF_STATE_DIR` is unset, af
  uses `$XDG_STATE_HOME/agentflow/<repo-basename>/` (defaulting
  `XDG_STATE_HOME` to `~/.local/state`) instead of the relative `./state`.
  Worktrees follow (`<state>/worktrees`) because they already derive from the
  state dir. An explicit `AF_STATE_DIR` is honored exactly as before.
  **BREAKING** only for un-pinned invocations, which now write outside the
  cwd; `af status` already prints the resolved dir as its first line.
- **Campaign home.** `af campaign new <name>` creates
  `$XDG_DATA_HOME/agentflow/campaigns/<name>/` (default `~/.local/share/…`)
  containing `launch.sh`, `tasks.json`, `workers.json`, optional
  `repos.json`, and a `README.md` stub; `AF_STATE_DIR` is pinned in
  `launch.sh` to `$XDG_STATE_HOME/agentflow/campaigns/<name>`. Nothing is
  written into the current directory.
- **`af campaign ls` / `af campaign rm <name>` / `af campaign migrate <path>`.**
  `ls` lists campaign homes with task counts and last activity;
  `rm` removes the home and its state dir after a confirmation unless
  `--force`; `migrate` moves an existing `state-<x>/` + launcher pair into a
  campaign home and rewrites the launcher's `AF_STATE_DIR`.
- **Taskfile generator follows.** `taskfile/launcher.py` writes the launcher
  and state dir under the campaign home when `out_root` is not given
  explicitly, and keeps the old `<out_root>/state-<name>` behavior when it
  is (no behavior change for the golden tests).
- **Repo restructure (this repository only).** Tracked `config/dogfood*`
  examples move to `examples/dogfood/`; `CAMPAIGN-SUMMARY.md` and
  `IMPROVEMENT_TRACKING.md` move to `docs/campaigns/`; the root
  `state-*.sh` launchers and `state-*/` dirs are migrated with
  `af campaign migrate` (state dirs are untracked runtime data and are moved,
  not deleted); `.gitignore` collapses to a short list.
- **Deprecated-looking default warning.** If af resolves a state dir and
  finds a legacy `./state` or `./state-*` in the cwd, it prints a one-line
  hint naming `af campaign migrate`.

## Capabilities

### New Capabilities
- `campaign`: the campaign home layout, `af campaign new|ls|rm|migrate`
  commands, launcher template and its pinned environment, and the migrate
  semantics for legacy `state-<x>` directories.

### Modified Capabilities
- `config`: "Environment overrides" — the `AF_STATE_DIR` default becomes the
  XDG state path; `AF_WORKTREE_ROOT` default unchanged relative to it.
- `cli`: "Run commands" / "Status and inspection commands" — `af status`
  prints the resolved XDG path; new `campaign` subcommand family.

## Impact

- **Code:** `src/config.rs` (`state_dir` resolution, `xdg_state_home()`/`xdg_data_home()`),
  `src/campaign.rs` (new: home layout, `new/ls/rm/migrate`, launcher
  template), `src/main.rs` (subcommand dispatch, legacy hint),
  `taskfile/launcher.py`, `.gitignore`, `README.md` env table.
- **Tests:** unit (XDG resolution with and without `XDG_STATE_HOME`,
  `HOME` fallback), contract (`tests/contract_campaign.rs` in temp dirs:
  new ⇒ layout + pinned launcher; ls; rm refuses without `--force`; migrate
  moves and rewrites), taskfile golden tests unchanged (explicit `out_root`).
- **Behavioral compatibility:** explicit `AF_STATE_DIR` ⇒ byte-identical
  behavior; only the unset-default path changes. The fleet launchers all pin
  `AF_STATE_DIR` absolutely, so no running campaign moves.
- **Out of scope:** changing the on-disk layout *inside* a state dir
  (`run-state.json`, `receipts/`, `worktrees/`, …) — untouched; `af clean`
  semantics unchanged.
