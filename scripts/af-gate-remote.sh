#!/bin/sh
# af-gate-remote.sh — run this worktree's acceptance gate on the build host.
#
# agentflow policy (AGENTS.md, "Build policy"): Rust never builds on the
# operator workstation. This script is the gate's transport. It pushes the
# worktree's HEAD to a per-task bare repository on the build host, resets the
# matching checkout there, and runs the gate. Agents use the same script to
# self-verify; there is deliberately no local cargo path.
#
# Usage, from inside an af worktree with everything committed:
#   scripts/af-gate-remote.sh <TASK-ID> rust
#       cargo fmt --check, cargo clippy --all-targets -- -D warnings,
#       RUST_TEST_THREADS=1 cargo test, scripts/coverage-gate.sh
#   scripts/af-gate-remote.sh <TASK-ID> docs
#       RUST_TEST_THREADS=1 cargo test --test spec_traceability
#   scripts/af-gate-remote.sh <TASK-ID> fast [ARGS...]
#       RUST_TEST_THREADS=1 cargo test ARGS...   (agent self-check, NOT a gate)
#
# Environment:
#   AFGATE_HOST   ssh alias of the build host (required)
#   AFGATE_BASE   directory on the host holding af-gate-<TASK-ID>.git and its
#                 checkout af-gate-<TASK-ID>   (default: builds/ under the
#                 host's home directory, a relative scp/shell path)
#   AFGATE_CARGO  directory of the host's cargo (default: $HOME/.cargo/bin,
#                 expanded on the host)
#   AFGATE_MIN_INODES  refuse to run when the gate host's /tmp has fewer free
#                 inodes than this (default: 200000)
#
# The host's scratch space is checked BEFORE anything is pushed: cargo, rustc
# and cargo-llvm-cov all write under TMPDIR, and a full or inode-exhausted
# /tmp makes every gate fail the same way — an attempt burned on a host fault
# rather than on the work. The gate also exports a DISK-BACKED TMPDIR for the
# build itself, so the compile's scratch does not compete with /tmp's tmpfs.
#
# The host checkout is reset with --hard and cleaned before every run and is
# never committed to, so build artefacts live OUTSIDE it: one shared
# CARGO_TARGET_DIR for plain builds and one coverage target per task
# (cargo-llvm-cov merges every *.profraw it finds, so concurrent gates must
# not share that directory).
#
# Operator setup per task id, once, on the host (BASE = AFGATE_BASE):
#   git init --bare -b main  BASE/af-gate-<TASK-ID>.git
#   git init -b main         BASE/af-gate-<TASK-ID>
#   git -C BASE/af-gate-<TASK-ID> remote add origin BASE/af-gate-<TASK-ID>.git
# BASE/af-gate-target must be a directory (or a symlink to a warm target dir).
set -eu

usage() {
    sed -n '/^# Usage, from/,/^# Environment:/p' "$0" | sed -e 's/^# \{0,1\}//' -e '$d' >&2
    exit 2
}

[ "$#" -ge 2 ] || usage
id="$1"
mode="$2"
shift 2

case "$id" in
    '' | *[!A-Za-z0-9._-]*)
        echo "af-gate-remote: unsafe task id: $id" >&2
        exit 2
        ;;
esac
[ -n "${AFGATE_HOST:-}" ] || {
    echo "af-gate-remote: AFGATE_HOST is unset (ssh alias of the build host)" >&2
    exit 2
}

host="$AFGATE_HOST"
base="${AFGATE_BASE:-builds}"
cargo_bin="${AFGATE_CARGO:-\$HOME/.cargo/bin}"

case "$mode" in
    rust | docs | fast) ;;
    *) usage ;;
esac

if [ -n "$(git status --porcelain)" ]; then
    echo "af-gate-remote: uncommitted changes in this worktree — commit your work first (git add -A && git commit)" >&2
    exit 1
fi

case "$mode" in
    rust)
        body='cargo fmt --check && cargo clippy --all-targets -- -D warnings && RUST_TEST_THREADS=1 cargo test && ./scripts/coverage-gate.sh'
        ;;
    docs)
        body='RUST_TEST_THREADS=1 cargo test --test spec_traceability'
        ;;
    fast)
        # shellcheck disable=SC2086  # ARGS are cargo words, re-joined on purpose
        body="RUST_TEST_THREADS=1 cargo test $*"
        ;;
esac

min_inodes="${AFGATE_MIN_INODES:-200000}"

# Pre-flight on the HOST: refuse before pushing when its scratch space cannot
# hold a build. An honest gate-infrastructure failure is cheap; a coverage run
# that dies half-written is not.
ssh -o BatchMode=yes "$host" "
  free_inodes=\$(df -Pi /tmp 2>/dev/null | awk 'NR==2 {print \$4}')
  if [ -z \"\$free_inodes\" ]; then
    echo \"af-gate-remote: cannot read /tmp inode usage on the gate host\" >&2
    exit 3
  fi
  if [ \"\$free_inodes\" -lt $min_inodes ]; then
    echo \"af-gate-remote: gate host /tmp has only \$free_inodes free inodes (< \$min_inodes) — a gate run here cannot produce a verdict. Free scratch space (stale worktrees, target dirs, old test repositories) and retry.\" >&2
    exit 3
  fi
" || exit 3

# A disk-backed TMPDIR for the build itself: the compile's scratch (rustc's
# incremental dirs, llvm-cov's profraw merge) then lives on the host's disk
# instead of the /tmp tmpfs whose inodes test scratch exhausts. The directory
# is cleaned before each run to prevent stale build artefacts from affecting
# the gate (agentflow#10).
#
# BASE MUST BE ABSOLUTE in the exports below: a relative TMPDIR ("builds/…")
# leaks into std::env::temp_dir(), and tests that scratch under temp_dir()
# then hand relative XDG_STATE_HOME paths to code that rightly rejects
# non-absolute XDG values (campaign::state_home) — the XDG unit tests flip
# to the .af-state fallback and the gate fails on files the attempt never
# touched. The host resolves its own absolute base once, below.
git push -q --force "$host:$base/af-gate-$id.git" HEAD:refs/heads/main
exec ssh -o BatchMode=yes "$host" \
    "base=\"$base\"; case \"$base\" in /*) ;; *) base=\$HOME/\"$base\" ;; esac; rm -rf \"\$base/af-gate-tmp-$id\" && mkdir -p \"\$base/af-gate-tmp-$id\"; export PATH=\"$cargo_bin:\$PATH\" TMPDIR=\"\$base/af-gate-tmp-$id\" CARGO_TARGET_DIR=\"\$base/af-gate-target-$id\" CARGO_LLVM_COV_TARGET_DIR=\"\$base/af-gate-cov-$id\"; cd \"\$base/af-gate-$id\" && git fetch -q origin && git reset -q --hard origin/main && git clean -fdq && $body"
