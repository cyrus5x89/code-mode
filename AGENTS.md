# code-mode (`cm`)

- Antigravity (`agy`) ONLY: never install or symlink `code-mode` into OpenCode, Codex, or shared cross-harness skill dirs.
- Primary runner is the Rust binary (`rs/bin/cm`); `skills/code-mode/scripts/cm.py` is the Python fallback and helper runtime (`par(...)` takes varargs, never a list).
- Keep code, scripts, and skill docs in clean ASCII English.
- Build and verify: `CARGO_BUILD_JOBS=2 cargo test --manifest-path rs/Cargo.toml` and `./install.sh`.
