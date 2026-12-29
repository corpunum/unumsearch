# Handover (living document)

Update this file with every change that alters state, open work or how to ship. Newest state on top.

## 2026-12-29 13:2x EET: resumed after rig restart (current)

- Daemon was inactive again after boot (second time, cause UNVERIFIED); started by hand, 0.1.13 cd0767d on :7781. Ask s-infra to check why the enabled user unit does not start at boot.
- origin/main is bc2300d (bundle green): 13 commits from 12-10..12-27 not written by this session (retrieval/quant/sharding verifier modules). Not released, not deployed; not reviewed by me.
- NOT on main: 69d3777 (branch boost/tool-sweep-20261226: secret exclude precedence, strict Host parsing, lookup pattern caps) and 277a935 (boost/unumsearch-wave9b-20261227: UTF-8-safe truncation, no-symlink verify, caps). Next: independent security review of both, then ship if sound and nobody else owns them.
- Still open: crates.io publish (owner `cargo login`), release runbook skill (s-openunum), v0.1.13 release artifacts check.

## 2026-12-10 PAUSED (owner order: all sessions paused at 10:00 EET; Agy-ready summary)

**State:** unumsearch v0.1.13 released: tag v0.1.13 = cd0767d on origin/main; rig daemon `unumsearch.service` runs it (health: `curl -s localhost:7781/health` -> version 0.1.13; `unumsearch status` -> fresh). Binary ~/.local/bin/unumsearch. All feature work is shipped; no worktrees of mine remain; no loops, crons or subagents running.
**Local-only:** 2 docs-only HANDOVER commits on local main not yet in unumship (queue with `unumship request --repo unumsearch --worktree ~/unumsearch --sha $(git rev-parse HEAD) --summary "HANDOVER (docs only)"`; chain of unshipped commits queues in order).
**Open items:**
1. crates.io publish: unum-usage 0.1.0 first, then unumsearch 0.1.13. Needs the owner's `cargo login` (ask the orchestrator; never ask the owner directly).
2. Register docs/RELEASE-RUNBOOK.md as an OpenUnum skill (s-openunum owns the skills tree; do not edit ~/main).
3. Confirm the v0.1.13 release workflow produced artifacts (use `unumship status --json`, no gh polling).
4. After the 12-10 boot the daemon was enabled but inactive (cause UNVERIFIED; started by hand): if it recurs, ask s-infra about user-unit ordering.
5. Windows watcher issue #7 follow-up; index freshness on very large trees (measured: overflow recovery 10-12 s on 18.9k watches).
**Rollback:** `cp -p ~/.local/bin/unumsearch.bak-0.1.12-20261209 ~/.local/bin/unumsearch && systemctl --user restart unumsearch.service`.
**How to ship / release:** docs/RELEASE-RUNBOOK.md (worktree, `lease.sh run heavy-cpu` gates, unumship request/release, deploy and verify).
**Traps:** unumship takes the registered repo name `unumsearch`, not a path, and needs `--summary`; never `--chain range` from a simulated tip; no full test runs outside a lease; never edit the main checkout for features; local main can diverge from origin after unumship rebases (check `git cherry origin/main HEAD`, then `git reset --hard origin/main`).
**Pointers:** brief ~/UnumOrchestrator/sessions/s-unumsearch.md; rules ~/UnumOrchestrator/sessions/ONBOARDING.md; CHANGELOG.md; docs/.

## 2026-12-10 ~08:3x EET: resume after the rig reboot (superseded by the section above)

- **08:4x EET after boot:** `unumsearch.service` was enabled but inactive (no journal entry this boot, cause UNVERIFIED); started by hand, /health 0.1.13, status fresh (309k files). If it happens again, check `systemctl --user` ordering/linger with s-infra. Local main is ahead 1 (docs-only HANDOVER, unshipped).

Local main == origin/main (b424962), nothing in flight, no open worktrees of mine. After boot: run handover-check, confirm `unumsearch.service` is active (`curl -s localhost:7781/health` shows 0.1.13), and WAIT for s-infra's "GPU healthy" note before any GPU job (none planned). Quota ~91% until the 10:00 reset: only needed work. Next: register docs/RELEASE-RUNBOOK.md as a skill (s-openunum), crates.io publish (owner `cargo login`), confirm the release workflow ran for v0.1.13 (no gh polling: unumship status). The 12-09 brake is cancelled (brake line is 96%).

## 2026-12-09

- **12-09 ~22:3x EET: v0.1.13 DEPLOYED** (daemon /health on :7781 shows 0.1.13 cd0767da3e29, status fresh; rollback binary ~/.local/bin/unumsearch.bak-0.1.12-20261209). Leftover worktrees removed. Release runbook: docs/RELEASE-RUNBOOK.md (skill-ready; register as an OpenUnum skill via s-openunum, not done).
- **v0.1.13 tagged and pushed** (main cd0767d, unumship bundle green, tag via `unumship release --repo unumsearch --tag v0.1.13`). Not yet confirmed: release workflow artifacts, daemon deploy (`unumsearch.service`; rollback binary `~/.local/bin/unumsearch.bak-0.1.11` is old, make a fresh .bak before swapping).
- **Open:** (1) crates.io publish of unum-usage 0.1.0 then unumsearch 0.1.13: needs the owner's `cargo login`, ask via corpunum-138/82; (2) Windows watcher issue #7 follow-up; (3) index freshness on large trees; (4) release runbook as an OpenUnum skill (worktree, `lease.sh run heavy-cpu` gates, `unumship request --repo unumsearch --chain tip`, `unumship release`, bump `docs/showcase.facts.json`).
- **Traps:** unumship wants the registered name `unumsearch`, not a path; never `--chain range`; no full test runs outside a lease; local `main` may lag origin, use `git pull --ff-only`.

## 2026-12-08 09:4x EET

Exclude-matcher sharing shipped (45fc7c0 on main, range-diff identical to e6e120b). Release 0.1.13 commit 1e236d2 (worktree ~/worktrees/unumsearch-0113; fmt, clippy, tests pass under lease) queued in unumship. Next: when shipped green, `unumship release --repo unumsearch --tag v0.1.13`; crates.io publish needs the owner's `cargo login` (ask corpunum-138). Cleanup after ship: worktrees ~/unumsearch-wt-{doc,excl,excl2,inot,bench}.

## Resumed 2026-12-03 23:5x EET (s-unumsearch restarted; savings pause is over)

On main (cff02fb): the queued skill wording, `overflow_bench`, no_gitignore_roots, CLI default cap 200 and the small-model contract doc are all shipped. Exclude-matcher sharing finished as e6e120b (worktree ~/unumsearch-wt-excl2; fmt, clippy, win+mac check, full tests pass; queued in unumship 2026-12-03, confirm shipped). Still open: 0.1.13 release, crates.io publish. The list below is the 11-12 pause note, kept for the exclude-matcher details.

## (old) Paused 2026-11-12 17:22 EET

Session s-unumsearch is paused by the owner's savings mode. Where things stand:
- **Released and live:** v0.1.12 (tag on 32ac242, crates.io, daemon `unumsearch.service` at
  32ac242; rollback binary `~/.local/bin/unumsearch.bak-0.1.11`). OpenUnum worker proof of
  0.1.12 passed (U-9cdee445, session 938cad53).
- **Queued in unumship at pause time:**
  - c25c39d + 15fdc2e: skill wording (argument order, where errors go), worktree
    `~/unumsearch-wt-doc`.
  - c7fc5e7: `drop_all_watches` marks units unwatched BEFORE removing the watches (a status read
    during the unwatch loop could call a unit fresh; seen in 4 of 5 forced overflows), plus
    `examples/overflow_bench.rs`; worktree `~/unumsearch-wt-inot`.
  Once green: these are unreleased; fold them into 0.1.13.
- **Measured (overflow recovery, live roots minus /data2, 2,117 units, 18,891 watches):** fresh
  again 10 to 12 s after a forced overflow (initial index 39 s), 12 to 14 CPU-s, linear; no
  O(n^2). The live daemon has ~90k watches, so expect proportionally longer (not measured).
- **Unfinished: exclude-matcher sharing,** WIP commit 9a94639 in `~/unumsearch-wt-excl` (not
  queued). Design: one compiled pattern set shared by all units; each unit's `ExcludeMatcher`
  holds only its root and matches paths relative to it (the `ignore` crate uses a matcher's root
  only to strip it). Builder's numbers: small-unit listing 1.75-2.48 s -> 0.58-0.87 s per pass,
  RSS unchanged (a per-root cache was rejected: ~150 KB per matcher, ~320 MB for 2,118 units).
  `tests/list_equiv.rs` `cached_matcher_equals_uncached_per_root` passes. Still to do on resume:
  clippy, `cargo check --tests --examples` for windows-msvc and aarch64-apple-darwin, a review
  that paths outside the matcher's root behave as before (`reaches` matches the root itself),
  the full gate under a lease, then queue with `--chain tip`.
- Leftover worktrees to remove once their commits ship: `~/unumsearch-wt-doc`,
  `~/unumsearch-wt-inot`, `~/worktrees/unumsearch-showcase` (s-showcase's; its commit shipped).

## State (2026-11-12, afternoon)

- **v0.1.12** (2026-11-12): two reviews (Opus) of 0.1.11 and the day's watch work found and
  fixed several ways a unit could say `fresh` while missing files, all on Linux's per-directory
  watches: a directory removed and created again, the watch record drifting after an event-queue
  overflow, split roots and nested roots, a deleted unit root. Also: readers see state changes
  within a beat again (regression in 0.1.11), `status` is not fresh before the first unit sync,
  rescan back-off, watches on directories without indexed files, small units listed serially
  (`examples/list_bench.rs`), `-h/--help` everywhere and `files -m`. See CHANGELOG.
- Release steps now: `unumship release --repo unumsearch --tag vX.Y.Z` tags a shipped-green head;
  a fix for a red head is queued with `unumship request --fixes <red sha>`. Bump `version` in
  `docs/showcase.facts.json` with every release (the site reads it).
- Open: the exclude matcher is rebuilt per unit at each listing (about 0.8 to 1.0 s per pass on
  the rig); the cost of re-adding ~100k inotify watches after an overflow is unmeasured.

- **Details of 0.1.12:** `-h/--help` on every command and `files -m`. Rescan back-off:
  a clean watched unit is listed every 2nd, then every 4th rescan (`rescan_backoff_max`, default
  4, 1 = off), and a miss resets every unit; Windows and watcher-less setups are never backed off.
  Linux now also watches directories that hold no indexed file (the listing hands them to
  `attach`), which closed the main case only a rescan could catch. Test hooks: `watch::RESCAN_MS`,
  `RESCANS`, `RESCAN_SKIPS`, `DROP_WATCHES` (drops a watch silently, as a lost watch would).
- **Old branches dropped (11-12, corpunum-82's decision):** `s1/improve-v0.2.0` and its worktree
  `~/.openunum/worktrees/unumsearch-s1`, saved first in `~/openunum-backups/unumsearch-s1-20261112/`
  (3 patches, plus the uncommitted diff and untracked files). Ten stale local branches from
  10-09 to 10-12 were also removed; the 5 with commits not on main are saved as patches in
  `~/openunum-backups/unumsearch-branches-20261112/` (with `branch-tips.txt`). No remote
  branches besides `main`.
- **v0.1.11** (2026-11-12): `--json` accepted as a no-op; the writer's 30 s heartbeat writes the
  small `heartbeat` file in the index dir instead of rewriting `manifest.json` (800 KB on the rig).
  Readers take the later of the file and the manifest's `heartbeat_ms`; the manifest is still saved
  at every rescan (`Engine::checkpoint`), so older readers keep seeing the writer alive.
- **v0.1.10** (2026-11-11): `GET /health` (`ok`, `name`, `version`, `git_sha`, `started_at`) and
  the Windows watcher fix for #7 (every rescan re-adds each unit's watches and re-lists it; a
  watched unit is fresh only if listed within 2x `rescan_secs`). `tests/rearm.rs` forces the
  re-arm path on every OS (`watch::FORCE_REARM`, `watch::REARMS` are test hooks).
- CI: `ci.yml` (lint, tests on Linux x86/arm, macOS, Windows, static musl builds) and `release.yml`
  (on a `v*` tag). Docs-only pushes skip CI (`paths-ignore`).
- `build.rs` embeds the build commit as `UNUM_GIT_SHA`. Set `UNUM_GIT_SHA` in the environment to
  override it; outside a git checkout it is `unknown`.

## How to ship

1. Detached worktree of `origin/main`, change, then the gates:
   `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets`.
   Also compile the tests for the other OSes before queuing (the targets are installed on the
   rig; a check needs no linker): `cargo check --tests --target x86_64-pc-windows-msvc` and
   `--target aarch64-apple-darwin`. Twice on 11-12 main went red on Windows only: a test that
   assumed Linux behaviour, then a test using `std::os::unix`. Full suites and builds run under
   `~/UnumOrchestrator/scripts/lease.sh run heavy-cpu -- <cmd>`.
2. One push to `main`; wait for CI to end green.
3. Release: bump `Cargo.toml` + `CHANGELOG.md`, tag `vX.Y.Z`, push the tag (`release.yml` builds
   the binaries). Tag by hand only a commit unumship has already shipped green (its rebased sha on
   `origin/main`, not the local one); unumship has no tag command yet. Then replace the installed binary and restart the daemon; check
   `curl 127.0.0.1:7781/health` shows the new `git_sha`.

## Open work

- **crates.io publish** (owner approved option a, 11-11): `unum-usage` 0.1.0 first. Its
  `cargo publish --dry-run` is clean with `~/.cargo/bin` cargo (the system cargo cannot read the
  v4 lock file); the names `unum-usage` and `unumsearch` were free on 11-11. Owner step:
  `cargo login`, then `cd ~/unum-usage && cargo publish`. Then add `version = "0.1"` next to the
  git pin of `unum-usage` here, re-run `cargo publish --dry-run`, and the unumsearch publish is a
  second owner step. Without that, the dry-run fails: "dependency `unum-usage` does not specify a
  version".
- **notify 9**: its Windows backend re-arms after an overflow and emits a `Rescan` event (which
  the event loop already maps to `mark_all_dirty`). Once 9.0 is stable (rc.8 on 11-11, MSRV 1.91),
  upgrading may let the per-rescan re-arm go; keep the freshness bound until verified on Windows.
- Delta shard for a changed file instead of a base rewrite (the remaining part of the
  hot-directory work; back-off shipped in 0.1.9, the heartbeat file in 0.1.11).
- crates.io: after each release, `cargo publish` from the shipped commit (the crate records the
  commit it was built from). Check the version numbers first: a version cannot be re-uploaded.
- `/health` sits behind the same token rule as the other routes when `auth_token` is set.

## Traps

- The 4-OS matrix runs on every non-docs push; bundle changes into one push.
- CI installs ripgrep on Linux from the upstream release tarball (pinned 14.1.1), with apt as the
  fallback. On 2026-11-11 the apt mirrors did not resolve from the runners and both Linux test jobs
  failed in the install step, twice.
- `tests/hot_unit.rs` and the trust tests are timing-sensitive. `hot_unit` assumed the initial
  index takes a few ms; on a slow Windows runner (2026-11-11) the first rebuild was then not due
  within the test's 5 s. `setup` now waits out the initial interval. If it flakes again, look at
  the fixed 1.3 s / 1.5 s windows in the same file.
