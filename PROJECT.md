# UnumSearch (unumsearch / project-c5e805bb3b6d)

## Goal

Fast model-agnostic indexed file and code search engine in Rust (CLI,
daemon, MCP server, dual skill, library). It indexes a tree once so
agents can find files and code spans quickly, without depending on any
single model and without rescanning the whole tree for every query.

## Current State

Active. Dual-skill routing fix landed and local span-read proof passed.
3 of 5 mapped skills locally verified. Index freshness and search
latency are not yet benchmarked as a repeatable skill, and the
remaining mapped skills still need local verification.

## Repo

- `corpunum/unumsearch`

## Skills to Use

- `read-span-via-unumsearch`
- `worktree-dev`
- `git-worktree-hygiene-audit`
- `verify-under-lease`
- `benchmark-ab-stats`

## Open Tasks

- Build index freshness and search latency benchmark skill.
- Verify remaining mapped skills locally.

## Limits

- Read-only search refuses credential-like paths.
- Prefer indexed search over raw grep in large trees.
- Detached worktree and unumship for changes.
- Treat search results as read-only: indexing and querying never
  modify the searched tree.
