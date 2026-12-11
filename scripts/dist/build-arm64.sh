#!/usr/bin/env bash
# Build the linux aarch64 af binary natively on an ARM64 build host (docker,
# bookworm base) from the LOCAL checkout (git archive scp'd over) and pull it
# back to /tmp/af-dist. The binary is version-checked ON the ARM64 host
# (arm64 can't run on the x86 controller) before being pulled back.
# Binary requires glibc >= 2.32.
# Run inside WSL.
#
# This script assumes SSH access to an ARM64 Linux host with Docker installed.
# Set ARM64_HOST (and optionally ARM64_JUMP) in your environment, e.g.:
#   ARM64_HOST=user@host ARM64_JUMP=user@jumphost scripts/dist/build-arm64.sh
set -euo pipefail

: "${ARM64_HOST:?ARM64_HOST is required (e.g. user@arm-host)}"
ARM64_JUMP="${ARM64_JUMP:-}"

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
[ -d "$REPO/.git" ] || { echo "not inside the agentflow checkout: $REPO" >&2; exit 1; }
EXPECT_VERSION="$(grep -m1 '^version' "$REPO/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')"

DIST="/tmp/af-dist"
TARBALL="$(mktemp /tmp/af-src-arm64.XXXXXX.tar)"
trap 'rm -f "$TARBALL"' EXIT
mkdir -p "$DIST"
SSH_OPTS=(-i ~/.ssh/id_ed25519_ansible -o IdentitiesOnly=yes -o StrictHostKeyChecking=no)
if [ -n "$ARM64_JUMP" ]; then
  SSH_OPTS+=(-J "$ARM64_JUMP")
fi

git -C "$REPO" archive HEAD -o "$TARBALL"
scp "${SSH_OPTS[@]}" "$TARBALL" "$ARM64_HOST:/tmp/af-src.tar"

ssh "${SSH_OPTS[@]}" "$ARM64_HOST" VERSION="$EXPECT_VERSION" bash -s <<'REMOTE'
set -euo pipefail
SRC="$(mktemp -d ~/af-src.XXXXXX)"  # docker runs as root → target/ is root-owned; fresh dir each run
mkdir -p ~/af-out
tar -x -C "$SRC" -f /tmp/af-src.tar
docker run --rm -v "$SRC:/src" -v ~/af-out:/out rust:1-slim-bookworm \
  bash -euo pipefail -c 'cd /src && cargo build --release && cp target/release/af /out/af-linux-arm64 && rm -rf /src/target'
rm -rf "$SRC" || true  # tolerated: leftovers are root-owned only if the build aborted
~/af-out/af-linux-arm64 --version | grep -q "af $VERSION" \
  || { echo "version check failed on the ARM64 host: expected af $VERSION" >&2; exit 1; }
REMOTE

scp "${SSH_OPTS[@]}" "$ARM64_HOST:~/af-out/af-linux-arm64" "$DIST/af-linux-arm64"
ls -la "$DIST/af-linux-arm64"
echo ARM64_OK
