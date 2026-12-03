#!/usr/bin/env bash
# Packs a built `opngw` binary as a release archive with its SHA-256 sum:
#   dist/opngw-<version>-<target>.tar.gz (.zip for Windows) and <archive>.sha256
#
#   scripts/package.sh <target> <binary> <version> [out-dir, default dist]
#
# Used by .github/workflows/release.yml and scripts/publish.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
[[ $# -ge 3 ]] || { echo "usage: $0 <target> <binary> <version> [out-dir]" >&2; exit 2; }
target=$1 binary=$2 version=$3 out=${4:-dist}
[[ -f "$binary" ]] || { echo "no binary at $binary" >&2; exit 1; }

name="opngw-$version-$target"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
cp "$binary" "$stage/"
chmod 755 "$stage/$(basename "$binary")"
cp "$ROOT/LICENSE" "$ROOT/README.md" "$stage/"
mkdir -p "$out"
out="$(cd "$out" && pwd)"

case "$target" in
  *windows*)
    archive="$name.zip"
    rm -f "$out/$archive"
    if command -v zip >/dev/null 2>&1; then
      (cd "$stage" && zip -q "$out/$archive" ./*)
    elif command -v 7z >/dev/null 2>&1; then
      (cd "$stage" && 7z a -tzip -bso0 "$out/$archive" ./* >/dev/null)
    else
      echo "missing: zip or 7z" >&2
      exit 1
    fi
    ;;
  *)
    archive="$name.tar.gz"
    tar -C "$stage" -czf "$out/$archive" opngw LICENSE README.md
    ;;
esac

if command -v sha256sum >/dev/null 2>&1; then
  sum="$(sha256sum "$out/$archive" | cut -d ' ' -f 1)"
else
  sum="$(shasum -a 256 "$out/$archive" | cut -d ' ' -f 1)"
fi
printf '%s  %s\n' "$sum" "$archive" >"$out/$archive.sha256"
echo "$out/$archive"
