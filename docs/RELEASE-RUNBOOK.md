---
name: unumsearch-release
description: Cut and deploy an unumsearch release (version bump, gates under lease, unumship queue, tag, local daemon swap). For OpenUnum agents (Qwen/Luna) and humans.
---
# unumsearch release runbook (proven 2026-12-08/09, v0.1.13)

Never edit the main checkout, never git stash, never pkill by name, no sudo, no `gh` polling. Toolchain: `~/.cargo/bin` first in PATH.

1. **Worktree**: `git -C ~/unumsearch fetch origin && git -C ~/unumsearch worktree add --detach ~/worktrees/unumsearch-rel origin/main`.
2. **Changelog**: list `git log <last tag>..origin/main --oneline`; write one `vX.Y.Z (date)` entry in CHANGELOG.md (measured numbers from existing docs only).
3. **Bump**: `version` in Cargo.toml, Cargo.lock (`cargo update -p unumsearch --offline` or edit), and `docs/showcase.facts.json` (the site reads it).
4. **Gates (one leased command)**: `~/UnumOrchestrator/scripts/lease.sh run heavy-cpu -- bash -c 'cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets'`. Expected: exit 0. Only for non-docs code changes also `cargo check --tests --examples --target x86_64-pc-windows-msvc` and `aarch64-apple-darwin`.
5. **Queue**: commit, then `unumship request --repo unumsearch --worktree <wt> --sha <sha> --summary "release X.Y.Z" --chain tip` (repo = registered name, NOT a path; `--summary` is required; never `--chain range` from a simulated tip).
6. **Wait** for green: `unumship status --json` (look at the unumsearch bundle `state: green`, head = your sha). Do not poll gh.
7. **Tag**: `unumship release --repo unumsearch --tag vX.Y.Z` (runs gitleaks, pushes only the tag; release.yml builds artifacts).
8. **Deploy local daemon**: tag worktree, `lease.sh run heavy-cpu -- cargo build --release` (nice 10); skip if `~/.cache/rig-quiet.hold` exists. Back up `cp -p ~/.local/bin/unumsearch ~/.local/bin/unumsearch.bak-<old>-<date>`; `install -m755 new ~/.local/bin/unumsearch.new && mv -f` over the binary; `systemctl --user restart unumsearch.service`.
9. **Verify**: `unumsearch --version`; `curl -s localhost:7781/health` shows version and git_sha = tag sha; `unumsearch status` has `"fresh":true`. On failure copy the .bak back and restart.
10. **Record**: update HANDOVER.md; bump nothing else. crates.io publish needs the owner's `cargo login` (publish unum-usage first).
