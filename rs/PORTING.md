# Porting Notes: `code-mode` (`cm.py` -> Rust `cm` v0.2.0)

Ported following `$rust-port` and verified with `rust-anything app record/replay`, `cargo test`, and `cargo clippy --all-targets -- -D warnings`.

## API Mapping

| Original (`skills/code-mode/scripts/cm.py`) | Rust (`rs/src/`) | Notes |
| --- | --- | --- |
| `main`, `front`, `step` | `main.rs` (`front`, `step`, `fresh`, `build_in_background`) | CLI dispatch, lock, step numbering, footer, stale-source rebuild |
| `state_dir`, `expire`, `last_step`, `vars`, `out` | `state.rs` (`state_dir`, `tempdir`, `abspath`, `expand_user`, `sha1_hex`, `expire`, `last_step`, `cmd_vars`, `cmd_out`, `stop_daemon`) | Matches Python `tempfile.gettempdir()` & `os.path.abspath()` |
| `_cap`, `splitlines`, `fnmatch` | `text.rs` (`cap`, `splitlines`, `uni_lines`, `py_slice`, `decode_netstrings`, `encode_netstrings`, `fnmatch`) | Exact head 60% / tail 35% cap & Python line breaks |
| `read()` | `fs_ops.rs::read_lines` | Native Rust UTF-8 lossy reader, 1-based inclusive `[a..=b]`, right-aligned line numbers |
| `write()` | `fs_ops.rs::write_text` | Native Rust parent mkdir + exact raw bytes (CRLF/LF preserved), returns char count |
| `edit()` | `fs_ops.rs::edit_text` | Exact anchor count check (`0` = all >=1, else exact), raises `ValueError` on mismatch |
| `files()` | `fs_ops.rs::list_files` | Native Rust sorted directory walker + `fnmatch`, skips `SKIP_DIRS` & `.cm*` |
| `grep()` | `fs_ops.rs::grep_files` | Native Rust `regex::RegexBuilder` (regex/fixed, `-i`, `--include`, `-C`, binary NUL probe, 240-char cap); zero `bash`/`grep` subprocess |
| `note()` | `fs_ops.rs::append_notes` | Whitespace-folded bullet append |
| `codemap()`, `_outline()`, `_DEF` | `codemap.rs` (`walk`, `py_outline`, `def_name`, `build_codemap`) | Python logical-line outline + multi-lang regex-free def extractor |
| `_jobs()`, `_run()` | `jobs.rs` (`handle_jobs`, `kill_all_live`) | Parallel `bash -c` pool with dedicated process groups + SIGKILL timeout |
| `worker()` (per-step `python3` spawn) | `daemon.rs` (`run_step`, `run_via_daemon`, `run_oneshot`, `answer`) | Warm per-session Unix-socket worker (idle TTL auto-exit, live in-memory vars) with seamless one-shot pipe fallback in sandboxes |

## Test Mapping

| Behavior / Recorded Case (`rust/app-cases/`) | Rust Unit Test (`rs/src/main.rs`) |
| --- | --- |
| `cap-truncation` | `cap_keeps_head_60_tail_35` |
| `read-numbered` | `read_write_edit_preserves_crlf_and_checks_count`, `splitlines_handles_crlf_and_unicode_breaks` |
| `write-and-edit-crlf`, `edit-mismatch-error` | `read_write_edit_preserves_crlf_and_checks_count` |
| `files-glob-and-skip`, `grep-regex-fixed-ci-ctx` | `files_and_grep_skip_ignored_dirs_and_support_ctx_fixed_ci`, `fnmatch_globs_match_python` |
| `note-and-codemap` | `outline_and_def_name_cover_py_and_rust` |
| `expr-and-keep`, `sh-and-par`, `j-json-and-fallback`, `vars-empty`, `reset-clean`, `empty-stdin`, `sys-exit-zero`, `script-file-flag` | Covered end-to-end by `rust-anything app replay` |
| State key hashing, slice bounds, IPC framing | `sha1_matches_standard_vector`, `py_slice_matches_python_bounds`, `netstrings_roundtrip` |

## Deliberate Differences

- **In-process single-file I/O in warm worker:** `read()`, `write()`, and `edit()` run directly in-process in the warm worker (0.02 ms/file, avoiding 40+ socket round-trips in tight Python loops) while `fs_ops.rs` also implements and tests them natively in Rust for direct IPC callers; heavy multi-file/process helpers (`grep`, `files`, `jobs`, `codemap`, `note`) always dispatch into native Rust.
- **Warm per-session daemon (`worker.sock`):** Reuses one resident Python 3.14 worker per state folder (auto-exits after `CM_DAEMON_TTL` default `300s`, stopped immediately on `cm reset` or TTL expiry) to eliminate ~22 ms/step Python cold startup. Falls back automatically to one-shot `python3` over anonymous pipes when `CM_NO_DAEMON=1`, socket path exceeds 96 bytes, or `AF_UNIX` is blocked by a sandbox.
- **Python step evaluation stays CPython:** Because `code-mode` executes arbitrary user-supplied Python scripts (`ast.parse` / `exec` / `eval` / stdlib), the minimal Python script evaluator remains in `cm.py` while all CLI, state, IPC, search, file I/O, codemap, note, and parallel job helpers run natively in Rust.

## Preserved Quirks

- `grep()` on `"."` keeps the `./` prefix (`./src/x.py:1:...`), matching macOS `grep -rnIs`.
- `grep()` on a single file with `ctx > 0` still prints the filename prefix (`c.txt-1-before`, `c.txt:2:TARGET`).
- `grep()` only raises `RuntimeError` when an unreadable/missing path occurs **and** zero matches were produced overall.
- `edit()` preserves exact original line endings (CRLF / LF) and raises `ValueError` unless the anchor count matches.

## Verification

- `cargo fmt` — clean.
- `cargo clippy --all-targets -- -D warnings` — 0 warnings, 0 errors.
- `cargo test` — 9/9 passed (`0.00s`).
- `rust-anything app replay` against recorded baseline (`python3 skills/code-mode/scripts/cm.py`): 14/15 byte-identical; the sole diff on `edit-mismatch-error` is the line number inside `cm.py`'s own traceback while `ValueError: edit a.txt: 0 matches for the anchor, wanted 1` and exit code `1` match identically.
