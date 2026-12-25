# jlogtail reference

[README](https://github.com/elfenomenokim/jlogtail/blob/main/README.md) · [한국어](https://github.com/elfenomenokim/jlogtail/blob/main/docs/ko/reference.md)

## Options

| Option | Meaning |
|---|---|
| `--lines N`, `-n N` | Read the last N complete records; default 10 |
| `--bytes N`, `-c N` | Read the last N bytes. A partial first record is dropped unless the window starts at a line boundary |
| `--keep-partial-first` | Keep that partial first record |
| `--from-offset N` | Read complete records forward from a saved byte offset |
| `--end N` | Read as if the file ended at byte offset N. The last record must end with a newline at N-1, or it is dropped; N beyond the file size exits 2. Not with `--follow` or `--from-offset` |
| `--follow`, `-f` | Keep printing complete records as they are added; start over from byte 0 if the file is replaced or cut |
| `--filter PATH=VALUE` | Of the rows read, keep those whose dotted key path equals the value. The value is read as JSON when it can be, otherwise as a string. A row that is not valid JSON never matches |
| `--fields PATH,...` | Print a compact object with only these dotted paths. A number steps into an array. Quote the list in PowerShell |
| `--poll-ms N` | How often `--follow` looks; default 250 ms |
| `--max-bytes N` | Memory limit for one read and for an unfinished record; default 67108864 (64 MiB) |
| `--version`, `-V` | Print the version |

`--lines`, `--bytes` and `--from-offset` replace one another; the last one wins. Errors go to standard error with exit code 2.

## Reading only what is new

`--from-offset N` prints the records after byte N, then one line on standard error: `jlogtail: forward: {...}`. Save its `new_offset` and pass it next time. When `identity_ok` is false, the file was replaced, became shorter than your offset or changed during the read; nothing is printed, so read again from the start.

## How it reads

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/tail-flow.en.dark.png">
  <img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/tail-flow.en.light.png" width="560" alt="jlogtail skips everything before the last rows, finds those rows backwards from the end, prints only what you asked for, and with --follow adds new rows as they are finished">
</picture>

## Python

`pip install jlogtail`.

- `jlogtail.tail(path, lines=10, byte_window=None, max_bytes=jlogtail.DEFAULT_MAX_BYTES, keep_partial_first=False, errors="strict", end=None, raw=False)` returns complete rows as strings. A skipped oversized record or a capped window raises a `RuntimeWarning`. `errors` is `"strict"` (invalid UTF-8 raises `ValueError`), `"replace"` or `"ignore"`; one damaged row does not affect its neighbors. `raw=True` returns `bytes` rows exactly as stored.
- `jlogtail.tail_window(...)` takes the same arguments and returns `(meta, rows)`. `meta` has `start_offset`, `end_offset`, `max_bytes`, `skipped_oversized`, `ceiling_reached` and `trailing_oversized`. Pass `end=meta["start_offset"]` to continue backwards. `blob=True` returns one `bytes` object instead of a list.
- `jlogtail.read_forward(path, offset=0, ...)` returns `(meta, rows)`; save `meta["new_offset"]`. An unfinished last row is held until a later call.
- `jlogtail.select_native(path)` returns metadata and the recent message objects of a Codex session file, oldest first. On the command line: `jlogtail native-history PATH`.
- `jlogtail.count_newlines(path, limit)` counts newlines in the first `limit` bytes and returns `(count, bytes_read)`.

## Measurements

Apple M5 Pro, macOS arm64, hyperfine with 3 warmups and 10 measured runs, on one 2.18 GB temporary copy (a 272.9 MB transcript repeated eight times). Each command returned the last 1,000 rows: jlogtail 5.0 ms, `tail | jq` 66.5 ms, Python reading everything 1,395.6 ms. See the [summary](https://github.com/elfenomenokim/jlogtail/blob/main/docs/bench/m5-bench.txt), [raw output](https://github.com/elfenomenokim/jlogtail/blob/main/docs/bench/m5-hyperfine.txt) and [raw data](https://github.com/elfenomenokim/jlogtail/blob/main/docs/bench/m5-hyperfine.json). They describe that file and that computer only.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/bench-results.en.dark.png">
  <img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/bench-results.en.light.png" width="560" alt="Time to read the last 1,000 rows of a 2.18 GB file, average of 10 runs: jlogtail 5.0 ms, tail and jq 66.5 ms, Python reading the whole file 1,395.6 ms">
</picture>

## Platforms and limits

- Wheels: macOS (Apple Silicon and Intel), Linux (x86_64 and arm64), Windows x64. Elsewhere, pip builds from source and needs Rust.
- The Rust command alone: `cargo install --path .` in a clone. It is not on crates.io.
- The automated tests run the unit tests and the sample command on Linux, macOS and Windows. Following a file that is replaced while being read has been tried on macOS only.
- `--lines` counts rows before `--filter`, so a filter can print fewer rows, or none.
- `--follow` waits for the newline that completes each row.
- A record over `--max-bytes` is skipped with a message (in Python, a warning and a count in `meta`).

## Other tools

- `tail -n 20 file.jsonl | jq .` also reads from the end, and jq answers far richer questions. Use it when the file is small or the query is complex.
- [lnav](https://lnav.org): a terminal log viewer that merges files by time, searches them and queries them with SQL.
- [hl](https://github.com/pamburus/hl): turns JSON and logfmt logs into readable lines, with filters by level and time.
- [claude-code-log](https://github.com/daaain/claude-code-log): turns Claude Code transcripts into HTML or Markdown pages.
