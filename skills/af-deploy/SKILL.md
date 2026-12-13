---
name: af-deploy
description: "Use when releasing a new agentflow (af) version, rolling the af binary out to a fleet of hosts, porting changes from a private fork to the public repository, or publishing GitHub releases for af. Covers the version bump, the per-platform builds, the ansible rollout, the PATH-shadow traps, the public-port recipe, and the release notes. Triggers: 'deploy af', 'release af', 'af rollout', 'sync to the public repo', 'ship new af version', 'af fleet'."
---

# af release + fleet deploy

Ship a new `af` version: bump → tag → build the platform artifacts → roll them
out → port to the public repository → publish releases. **Every step is
verifiable; verify, never assume.** The worst failure mode of this process is a
step that *looks* successful while shipping the old binary — each trap below has
burned a real cycle.

This skill describes the **process**. The fleet itself (host names, build host,
inventory) is operator-specific and deliberately not part of the public
repository (ADR-8); substitute your own.

## 0. Preconditions

- `origin/main == HEAD` on the source repo **before** tagging. A young,
  unconsumed tag may be force-moved; an old one may not.
- The full gate is green: `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, the test suite, and the coverage floor in `.coverage-min`.
- Rust builds run on a dedicated build host, never on the workstation that runs
  the orchestrator (the repo's own build policy).

## 1. Version bump + tag

```sh
# Cargo.toml, README.md (docker image tag), CHANGELOG.md:
#   "## [Unreleased]" gains "## [X.Y.Z] - DATE" directly under it
# Cargo.lock: regenerate on the build host, do not hand-edit
git commit -am "release: X.Y.Z — <one-line summary>"
git tag -a vX.Y.Z -m "af X.Y.Z — <summary>"
git push origin main vX.Y.Z
```

Never bump historical version references in docs or tests — they are records,
not configuration.

## 2. Build the platform artifacts

Build each artifact for its target platform and land them in one distribution
directory (e.g. `/tmp/af-dist/`). The repo ships scripts for the Linux
targets:

```sh
bash scripts/dist/build-x64.sh     # container build, portable glibc
bash scripts/dist/build-arm64.sh   # native aarch64 build
# macOS: build ON the Mac from the tag (check the architecture — an Intel Mac
# is x86_64, not arm64):
ssh <mac> 'cd ~/agentflow && git fetch && git checkout vX.Y.Z && cargo build --release'
```

**Verify the version string of every artifact, not the exit code:**

```sh
/tmp/af-dist/af-linux-x64 --version    # must print the new version
```

A build script that prints `OK` without the binary being version-checked has
shipped stale binaries before. Check the version, every time.

## 3. Fleet rollout (ansible)

A playbook copies the artifacts to each host and selects by architecture. Keep
the inventory and the playbook in a private repository (they reference internal
hosts); the public repository documents the *shape* of the rollout only
(arc42 §7.6).

```sh
# Update the playbook's source files from the distribution directory, then:
ansible-playbook playbooks/deploy_af_all.yaml
```

The playbook installs `/usr/local/bin/af` (sudo, remote Linux/macOS) or
`~/.local/bin/af` (local-connection hosts). **It is not the whole story** —
shadows have to be checked by hand afterwards (§ Traps).

Verify the whole fleet, per host, checking *every* `af` on PATH:

```sh
ansible all -m shell -a 'for p in /usr/local/bin/af $HOME/.local/bin/af $HOME/.cargo/bin/af; do [ -x "$p" ] && echo "$p: $($p --version)"; done; true' -o
```

Every reachable host must report the new version. Unreachable hosts (VPN-only
laptops, sleeping machines) are skipped and picked up on the next run — note
them, don't chase them.

## 4. Porting to a public repository

When the source repository is private and a public mirror exists, the public
repo carries **synced specs** (`openspec/specs/`), never active changes
(`openspec/changes/` is archive-only there).

```sh
# 1. Archive the implemented changes in the PRIVATE repo first (this syncs the
#    specs into openspec/specs/):
openspec archive <change> --yes --no-validate   # per change
#    An UNIMPLEMENTED requirement must be REMOVED from the synced spec before
#    archiving — never ship a spec the code does not honour.
openspec validate --all --strict

# 2. Port the diff. NOTE: a global `diff.noprefix=true` makes `git diff` emit
#    `b=file` instead of `b/file`, which `git apply` rejects — override it:
git -c diff.noprefix=false diff <base>..<head> -- . ':(exclude)<private-paths>' > /tmp/port.patch
cd <public-repo> && git apply --3way /tmp/port.patch

# 3. Port the synced specs the same way (openspec/specs/ only).
# 4. Bump Cargo.toml / README / CHANGELOG as in §1 (the public CHANGELOG's link
#    refs point at the public repository).
# 5. LEAK GATE — must be empty. No internal host names, IPs, paths, or
#    campaign configs may cross:
grep -rnE "<internal-host>|<internal-ip-range>|<internal-user>" src/ tests/ docs/ README.md CHANGELOG.md
# 6. If the public repo runs a spec-traceability test, every new requirement
#    AND scenario needs a `// spec:` marker above its `#[test]`. The test
#    prints the exact marker to add. Run `cargo fmt` after inserting (it
#    reformats the marker block).
# 7. Full gate on the build host, then commit, push, tag.
```

Keep a standing exclusion list of paths that must never be ported: campaign
configs, internal tooling directories, CI workflows that reference internal
runners, and anything embedding environment-specific values.

## 5. Releases

```sh
gh release create vX.Y.Z --title "af X.Y.Z" --notes-file /tmp/release-body.md
gh release create vX.Y.Z --repo <owner>/<public-repo> \
  --title "af X.Y.Z" --notes-file /tmp/release-body.md
```

Extract the release body from the CHANGELOG section for the new version (stop at
the next `## [` heading). No binary assets are attached when the fleet receives
binaries out-of-band; the release is the changelog.

## Traps (each one has burned a cycle)

| Trap | Reality |
|---|---|
| Build script prints `OK` | It has shipped a **stale** binary before. Always check `--version`. |
| Ansible reports success on every host | A user-level `af` (e.g. `~/.cargo/bin/af`) can shadow the installed one, and a stale `/usr/local/bin/af` may need sudo to replace. Fix by hand, then verify per host. |
| A host's `~/.local/bin/af` | May not be managed by the playbook at all. Update it separately. |
| Assuming the Mac's architecture | Check it. An Intel Mac is x86_64; naming the artifact `arm64` ships the wrong binary. |
| `git diff --dst-prefix=b=` | Produces `b=file`, which `git apply` rejects. Use `-c diff.noprefix=false`. |
| Porting `openspec/changes/` to the public repo | The public repo has no active changes. Archive privately, port `openspec/specs/`. |
| Archiving an unimplemented requirement | Remove it from the synced spec first; a spec is a contract. |
| Spec-traceability fails after sync | New requirements/scenarios need `// spec:` markers above their test. |
| Tagging before pushing | Verify `origin/main == HEAD` first. |
| `pkill -f af` | Never. Kill specific PIDs. |

## Quick reference

```sh
af --version                                  # this host
ansible all -m shell -a 'af --version' -o     # fleet
gh release list --repo <owner>/<repo> --limit 3
openspec validate --all --strict              # specs
```
