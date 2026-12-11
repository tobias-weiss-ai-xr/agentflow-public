#!/usr/bin/env bash
# Build the linux x86_64 af binary in a bookworm container from the LOCAL
# checkout (git archive) — building from the checkout instead of cloning
# avoids a GitHub https dependency and therefore never silently re-ships the
# STALE binary that used to linger in /tmp/af-dist while still printing
# X64_OK. Binary requires glibc >= 2.32 (fine on Ubuntu 22.04+/24.04, Debian
# bookworm+, Arch). Run inside WSL.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
[ -d "$REPO/.git" ] || { echo "not inside the agentflow checkout: $REPO" >&2; exit 1; }
EXPECT_VERSION="$(grep -m1 '^version' "$REPO/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')"

DIST="/tmp/af-dist"
SELFSRC="$(mktemp -d /tmp/af-src-x64.XXXXXX)" # fresh dir; docker runs as root, so target/ is root-owned
trap 'rm -rf "$SELFSRC"' EXIT
git -C "$REPO" archive HEAD | tar -x -C "$SELFSRC"
mkdir -p "$DIST"

docker run --rm -v "$DIST:/out" -v "$SELFSRC:/src" rust:1-slim-bookworm \
  bash -euo pipefail -c 'cd /src && cargo build --release && cp target/release/af /out/af-linux-x64 && rm -rf /src/target'

# fail loudly instead of leaving a stale/absent binary
"$DIST/af-linux-x64" --version | grep -q "af ${EXPECT_VERSION}" \
  || { echo "version check failed: expected af ${EXPECT_VERSION}, got: $("$DIST/af-linux-x64" --version 2>&1)" >&2; exit 1; }
ls -la "$DIST/af-linux-x64"
echo X64_OK
