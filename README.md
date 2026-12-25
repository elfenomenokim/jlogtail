<div align="center">

<img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/logo.svg" width="96" height="96" alt="jlogtail logo: reading a file from its end">

# jlogtail

**See the last messages of a huge agent log without opening the whole file.**

[한국어](https://github.com/elfenomenokim/jlogtail/blob/main/README.ko.md) · [Install](#install) · [First use](#first-use) · [Reference](https://github.com/elfenomenokim/jlogtail/blob/main/docs/reference.md)

[![PyPI](https://img.shields.io/pypi/v/jlogtail)](https://pypi.org/project/jlogtail/) [![tests](https://github.com/elfenomenokim/jlogtail/actions/workflows/tests.yml/badge.svg)](https://github.com/elfenomenokim/jlogtail/actions/workflows/tests.yml) [![license](https://img.shields.io/github/license/elfenomenokim/jlogtail)](https://github.com/elfenomenokim/jlogtail/blob/main/LICENSE)

</div>

<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/demo/dark.gif">
  <img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/demo/light.gif" width="900" alt="jlogtail prints the role and text of the last two messages in a sample transcript">
</picture>
</p>

Claude Code, Codex and other coding agents save their sessions as JSON Lines, one record per line, and the files grow large. jlogtail reads backwards from the end, so the newest records come back at once.

Use it to:

- check what an agent said last;
- watch a session while it works;
- let a script read only what was added since last time.

## Why use it

- **Fast on big files.** The last 1,000 rows of a 2.18 GB file took 5.0 ms; `tail | jq` took 66.5 ms and reading it all in Python 1,395.6 ms, file already cached ([10 runs on one Mac](https://github.com/elfenomenokim/jlogtail/blob/main/docs/reference.md#measurements)).
- **Whole records only.** A line that is still being written is left out; with `--follow` it appears once it is complete.
- **Pick rows and fields in one command,** without writing a jq program.
- **A command and a Python module.** Nothing to compile on macOS, Linux or x64 Windows.

Need real queries over JSON, or a screen to browse logs? [jq, lnav and others fit better](https://github.com/elfenomenokim/jlogtail/blob/main/docs/reference.md#other-tools).

## Install

With [uv](https://docs.astral.sh/uv/getting-started/installation/), which brings Python if you have none. Skip the first block if you have uv.

```sh
curl -LsSf https://astral.sh/uv/install.sh | sh
```

On Windows, in PowerShell, use this instead:

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://astral.sh/uv/install.ps1 | iex"
```

Open a new terminal, then:

```sh
uv tool install jlogtail
```

`pipx install jlogtail` works too, with Python 3.9 or later. Command not found? Run `uv tool update-shell` (or `pipx ensurepath`) and open a new terminal.

## First use

**1. Install it** as above.

**2. Get the sample log,** three made-up messages. In Windows PowerShell, type `curl.exe`.

```sh
curl -sSO https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/demo/agents.jsonl
```

**3. Read its last two records.**

```sh
jlogtail agents.jsonl --lines 2 --fields "role,text"
```

```text
{"role":"assistant","text":"Checkpoint 42 finished."}
{"role":"assistant","text":"The next run is queued."}
```

**4. Read your own.** This prints your real conversation, so check it before you share it. On macOS or Linux, for your newest Claude Code session:

```sh
jlogtail "$(ls -t ~/.claude/projects/*/*.jsonl | head -n 1)" --lines 50 --filter type=assistant --fields "timestamp,message.content"
```

It shows the assistant's records among the last 50, content as JSON, tool calls included. For your newest Codex session:

```sh
jlogtail "$(ls -t ~/.codex/sessions/*/*/*/*.jsonl | head -n 1)" --lines 20
```

On Windows, the files are under `%USERPROFILE%\.claude\projects\` and `%USERPROFILE%\.codex\sessions\`; give jlogtail the path of one. Any other log works the same way: `jlogtail app.jsonl`. Add `--follow` to keep printing new records, and press Ctrl+C to stop.

From Python, in your project:

```sh
pip install jlogtail
python -c "import jlogtail; print(jlogtail.tail('agents.jsonl', lines=2))"
```

Using a coding agent? Ask it: "Follow https://github.com/elfenomenokim/jlogtail/blob/main/AGENTS.md and show me the end of" and add the file path. What the agent reads goes to its model provider.

## Before you use it

- **Transcripts can hold passwords and private text.** Rows print as stored.
- **`--filter` looks only at the rows that `--lines` read** (10 by default). If nothing prints, raise `--lines`.
- **A record larger than 64 MiB is skipped** with a message; `--max-bytes` changes the limit.
- **`--follow` on a file that gets replaced** has been tried on macOS, not on Linux or Windows.

[All options, the Python API, measurements and limits](https://github.com/elfenomenokim/jlogtail/blob/main/docs/reference.md) · [Changes](https://github.com/elfenomenokim/jlogtail/blob/main/CHANGELOG.md) · [Contributing](https://github.com/elfenomenokim/jlogtail/blob/main/CONTRIBUTING.md)

---

If it saved you from opening a giant log, a star helps others find it. A record read wrong? [Open an issue](https://github.com/elfenomenokim/jlogtail/issues).

[MIT](https://github.com/elfenomenokim/jlogtail/blob/main/LICENSE)
