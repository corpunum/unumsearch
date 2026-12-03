# Search, then read lines: a contract for small local models

For workers with 16k to 64k context (Qwen Flash, Inkling). Three steps, each with a hard output cap, so a
search never costs more than about 600 tokens and a file is never read whole.

1. **Find files** (names only, about 300 tokens):
   `unumsearch search -l -F -m 20 "<identifier>" <dir>`
   More than 20 files: add a word to the pattern or narrow `<dir>`. Do not read the list.
2. **Find lines** in the one or two best files (path:line:text, capped):
   `unumsearch search --text -F -m 10 "<identifier>" <file-or-dir>`
3. **Read lines**, never the file: take the line number N from step 2 and read N-10 to N+30,
   e.g. `sed -n '120,160p' <file>`. Edit by those lines, then re-run step 2 to confirm.

Rules the worker must follow:
- Always `-F` for identifiers and error texts; regex only when needed.
- Never read a file over 200 lines whole. Never paste a search result bigger than 40 lines back into the plan.
- If step 1 returns nothing, the index may be stale: run `unumsearch status` and check `"fresh":true`
  before concluding the text does not exist.
- Paths outside the configured roots are scanned live (slower, still correct); `--no-scan` forbids it.

## Measured (2026-12-03, rig, ~/main, pattern `fastSearch`)

| step | time | output |
|---|---|---|
| `rg -n` (all matches) | 25 ms | 9866 B, 61 lines (about 2.5k tokens) |
| `search -l` | 40 ms | 1183 B (about 300 tokens) |
| `search --text -m 10` | about 40 ms | at most 10 lines |

Time is dominated by process start on a small tree; the saving that matters for a 16k model is output size:
step 1 is about 8x smaller than the full match list, and step 3 reads about 40 lines instead of a file.
Bytes to tokens uses 4 B per token (an estimate, not a tokenizer count). Latency on large trees
is partly measured: `search -l -F "def " /data2` (208k files, a very common string) took 1.4 s and returned 2.9 MB
(20,000 paths) on the old CLI, where `-m` did not cap `-l`. Now `-l` obeys `-m` (20 paths) and the CLI
defaults to 200; older binaries still flood, so keep `-m 20` in the command. A capped query on a rare string there is still unmeasured (UNVERIFIED).

## Golden test (to run through s-unumpingpong when its runner is ready)
Task: "which file defines `mergeFastSearchConfig` and what does it return on empty input?" in ~/main.
Pass: worker names `src/config.mjs` (`mergeFastSearchConfig`, line 1209), cites the line range it read, used steps 1 to 3 in order, read under 80 lines.
Models: Qwen Flash, Inkling, Luna low. Fail if the whole file was read.
