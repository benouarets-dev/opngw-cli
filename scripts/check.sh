#!/usr/bin/env bash
# All quality gates of opngw-cli. There is deliberately no CI: run this before every push and
# release tag; GitHub Actions only builds releases (.github/workflows/release.yml).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# rustup is keg-only in Homebrew
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"
export CARGO_INCREMENTAL=0

step() { printf '\n\033[1;34m==> %s\033[0m\n' "$*"; }

# The agent skills (benouarets-dev/opngw-skills) show `opngw` commands; tests/skills.rs parses
# them from a checkout next to this one (or OPNGW_SKILLS_DIR) and skips without it, so require it.
SKILLS="${OPNGW_SKILLS_DIR:-$ROOT/../opngw-skills}"
if [ "${OPNGW_SKIP_SKILLS:-0}" != 1 ]; then
  [ -f "$SKILLS/opngw/SKILL.md" ] || {
    echo "missing: opngw-skills next to this checkout (git clone https://github.com/benouarets-dev/opngw-skills ../opngw-skills), or OPNGW_SKIP_SKILLS=1" >&2
    exit 1
  }
  export OPNGW_SKILLS_DIR="$SKILLS"
fi

step "Rust: formatting"
cargo fmt --all --check

step "Rust: Clippy"
cargo clippy --all-targets --locked -- -D warnings

step "Rust: tests"
cargo test --locked

# opngw serves a vendored copy at <console>/cli/install (crates/opngw-control/assets/cli-install.sh);
# copy install.sh there after every change, opngw's tests fail on drift.
if [ -f install.sh ]; then
  step "install.sh: ShellCheck"
  if command -v shellcheck >/dev/null 2>&1; then
    shellcheck install.sh scripts/*.sh
  else
    echo "skipped: shellcheck not installed (brew install shellcheck)"
  fi
  VENDORED="${OPNGW_DIR:-$ROOT/../opngw}/crates/opngw-control/assets/cli-install.sh"
  if [ -f "$VENDORED" ] && ! cmp -s install.sh "$VENDORED"; then
    echo "note: $VENDORED differs from install.sh; copy it there and commit in opngw"
  fi
fi

step "Clean build artifacts"
"$ROOT/scripts/clean.sh"

printf '\n\033[1;32mAll gates green.\033[0m\n'
