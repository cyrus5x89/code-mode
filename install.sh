#!/usr/bin/env bash
# Install the code-mode skill strictly for Antigravity (agy) on macOS/Unix, build the Rust runtime (rs/),
# put `cm` on PATH (~/.local/bin/cm), and remove any legacy cross-harness symlinks so other harnesses
# (Codex CLI, OpenCode, etc.) do not load it.
# Re-running is safe (and rebuilds); an existing real directory/file is never overwritten or removed.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
src="$here/skills/code-mode"

link() {   # link <target> <path>
  if [ -L "$2" ]; then
    ln -sfn "$1" "$2"
  elif [ -e "$2" ]; then
    echo "skip $2 (real folder/file, left alone)"
    return
  else
    ln -s "$1" "$2"
  fi
  echo "$2 -> $1"
}

unlink_if_symlink() {
  if [ -L "$1" ]; then
    rm -f "$1"
    echo "removed legacy symlink $1"
  fi
}

mkdir -p ~/.gemini/config/skills ~/.local/bin
link "$src" ~/.gemini/config/skills/code-mode

# Clean up any legacy symlinks from cross-harness stores or non-Antigravity harnesses.
unlink_if_symlink ~/.agents/skills/code-mode
unlink_if_symlink ~/.local/share/agent-skills-store/code-mode
unlink_if_symlink ~/.codex/skills/code-mode
unlink_if_symlink ~/.config/opencode/skills/code-mode

if python3 "$src/scripts/cm.py" --build; then
  link "$here/rs/bin/cm" ~/.local/bin/cm
else
  echo "cm: no Rust build (see above), cm runs in Python"
  link "$src/scripts/cm.py" ~/.local/bin/cm
fi
