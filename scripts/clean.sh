#!/usr/bin/env bash
# Removes build artifacts that are no longer needed (incremental caches, build-script output,
# debug symbol bundles, old test binaries). Release archives in dist/ are kept.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

dir="${CARGO_TARGET_DIR:-target}"
if [ -d "$dir" ]; then
  find "$dir" -maxdepth 3 -type d \( -name incremental -o -name build -o -name '*.dSYM' \) -prune -exec rm -rf {} +
  # Prune hashed test binaries and rlib/rmeta artifacts older than 24 h.
  find "$dir" -maxdepth 4 -path '*/deps/*' -mtime +1 -delete 2>/dev/null || true
  du -sh "$dir" 2>/dev/null || true
fi
