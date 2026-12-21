# code-mode

A code-mode skill and Rust-backed Python runner (`cm`) for **Antigravity (`agy`)** only. Instead of many small sequential tool calls, Antigravity writes **one Python script per step** and runs it through `cm`. The script fans out reads, greps, and shell commands in parallel, keeps results in variables for the next step, prints only a capped summary, and can edit + run checks in the same step.

> **Why Antigravity-only?** In our benchmarks, `cm` cut Antigravity's wide multi-file refactor time in half (`55s -> 26s`, `-47%` input tokens) by collapsing sequential tool calls into one script. Other coding harnesses (Claude Code, Codex CLI, OpenCode, etc.) already have built-in code mode or fast multi-tool loops and actually ran slower with `cm` (`+5` to `+20s`, `+19%` to `+82%` input tokens), so non-Antigravity harness support was intentionally removed.

## What is in it

| path | what |
| --- | --- |
| `skills/code-mode/SKILL.md` | Antigravity skill instructions (runner, helpers, step loop, context + machine rules) |
| `rs/` | Modular Rust runtime `cm` v0.2.0 (`main`, `daemon`, `fs_ops`, `codemap`, `jobs`, `state`, `text`): CLI, state folder, lock, saved outputs, 6000-char cap, `cm out` / `vars` / `reset`, warm per-session Unix-socket worker daemon, and native Rust `grep` / `files` / `codemap` / `note` / parallel `jobs` |
| `skills/code-mode/scripts/cm.py` | Thin Python step worker (`exec`/`eval`, pickled state, warm daemon loop) and standalone fallback runner when no fresh Rust binary is available (Python 3.9+, stdlib only) |
| `install.sh` | Installs the skill strictly to `~/.gemini/config/skills/code-mode`, removes legacy cross-harness symlinks, builds `rs/`, and links `~/.local/bin/cm` |
| `bench/bench.py` | Antigravity (`agy`) benchmark harness: fixture, tasks, checks, and results table |
| `bench/results.jsonl` | Historical measured runs (time, calls, tokens, answer, check output) |

`cm` helpers inside a script: `sh`, `par` (parallel jobs — pass varargs `par(j1, j2, ...)`), `read` (line ranges), `grep`, `files`, `edit` (exact anchor, refuses 0 or multiple matches), `write`, `j` / `studio` (JSON commands), `codemap` (writes `notes/code-map.md` once), `note` (one fact per line to `notes/facts.md`), `show`. Top-level plain values persist between steps (pickled per working folder in `$TMPDIR/code-mode`, dropped after 6 h idle); printed output is capped at 6000 chars and the full text stays readable with `cm out`.

## Rust runtime (`rs/`, v0.2.0)

`cm` on `PATH` is a small Rust binary (`rs/bin/cm`, built with `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`). It handles CLI parsing, state locking, TTL expiry, step numbering, output capping, and `cm out` / `cm vars` / `cm reset` without starting Python. For script execution, it maintains a warm per-session Unix-socket Python worker (auto-exiting after `CM_DAEMON_TTL`, default `300s`, with automatic one-shot pipe fallback in restricted sandboxes) and executes heavy multi-file/process helpers (`grep`, `files`, `jobs`, `codemap`, `note`) natively in Rust.

See [rs/PORTING.md](rs/PORTING.md) for the module architecture and test mapping.

Python fallback: when `rs/bin/cm` is older than `rs/src` / `Cargo.toml`, `cm` delegates to `python3 cm.py` and starts a background rebuild (at most every 10 minutes, log in `rs/bin/background-build.log`).

## Install (Mac — Antigravity only)

```bash
gh repo clone cyrus5x89/code-mode ~/Documents/git/code-mode
bash ~/Documents/git/code-mode/install.sh
```

`install.sh`:
1. Links `~/.gemini/config/skills/code-mode` directly to `skills/code-mode` (not `~/.agents/skills`, so other harnesses never pick it up).
2. Removes any legacy `code-mode` symlinks in `~/.agents/skills`, `~/.local/share/agent-skills-store`, `~/.codex/skills`, `~/.claude/skills`, and `~/.config/opencode/skills`.
3. Builds `rs/` via `python3 skills/code-mode/scripts/cm.py --build` and links `~/.local/bin/cm` to `rs/bin/cm` (or falls back to `cm.py` if `cargo` is missing).

Use it in Antigravity by asking for `code-mode` / `cm` on wide multi-file refactors or stateful Python sweeps (`>=5` files). For short 1–3 call tasks, Antigravity's native tools + `fastsh` / `agy-fast` are faster.

## Historical Benchmark Summary (2026-11-25)

Fixture: throwaway copy of `studio-styles` (`harness/` + `tools/`, commit `db71b31`), fresh git copy per run.

- **t1** read-only question: 6 facts across 5 files
- **t2** one-line bug fix (`harness/color.py`)
- **t3** wide refactor: rename `paths.repos()` -> `repo_path()` across 6 files while preserving settings keys and user text

| agent | task | mode | wall s | model calls | input tokens (sum) | max ctx | out tokens | correct |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| agy | t1 | base | 29.2 | 5 | 156k | 47k | 3160 | 6/6 |
| agy | t1 | cm | 30.9 | 6 | 188k | 45k | 3975 | 6/6 |
| agy | t2 | base | 24.8 | 5 | 141k | 39k | 1662 | PASS |
| agy | t2 | cm | 35.9 | 5 | 149k | 42k | 1771 | PASS |
| agy | t3 | base | 54.9 | 8 | 274k | 48k | 6102 | PASS |
| agy | t3 | cm | 26.0 | 5 | 146k | 41k | 2636 | PASS |

### Verdict

- **Antigravity (`agy`) on wide multi-file edits (`t3`):** `54.9s -> 26.0s`, `8 -> 5` calls, `274k -> 146k` input tokens (`-47%`), output `6.1k -> 2.6k`.
- **Short tasks (`t1`, `t2`):** neutral to slightly slower because of skill/script overhead — keep `cm` for wide multi-file refactors and long sweeps.
- **Other harnesses (e.g., Codex CLI in historical `bench/results.jsonl`):** slower on every task (`+5` to `+20s`, `+19%` to `+82%` input tokens), confirming `code-mode` should remain Antigravity-only.

Reproduce for Antigravity: `python3 bench/bench.py setup`, then `python3 bench/bench.py run <t1|t2|t3> <base|cm|cm-rs>` (or `all --cond <base|cm|cm-rs>`), then `python3 bench/bench.py table`.
