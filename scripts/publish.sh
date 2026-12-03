#!/usr/bin/env bash
# Publishes an opngw CLI release from this Mac: the archives of every target, their SHA-256 sums,
# checksums.txt, the GitHub release and the Homebrew formula. Normally a pushed tag v<version>
# does this in GitHub Actions (.github/workflows/release.yml); this script is the fallback.
#
#   scripts/publish.sh                            # version from Cargo.toml; tags v<version>
#   OPNGW_PUBLISH_DRY_RUN=1 scripts/publish.sh    # build and pack everything, publish nothing
#
# A version X.Y.Z is a final release (formula updated); X.Y.Z-beta.N a GitHub prerelease.
# macOS targets build natively, Linux (musl, static) with cargo-zigbuild, Windows with cargo-xwin
# (skipped with a warning when cargo-xwin is missing; OPNGW_PUBLISH_REQUIRE_WINDOWS=1 fails then).
#
# Needs: rustup, zig, cargo-zigbuild, git, and gh signed in with push rights on
# benouarets-dev/opngw-cli and benouarets-dev/homebrew-tap.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"

REPO=benouarets-dev/opngw-cli
TAP=benouarets-dev/homebrew-tap
DRY_RUN="${OPNGW_PUBLISH_DRY_RUN:-0}"

step() { printf '\n\033[1;34m==> %s\033[0m\n' "$*"; }
require() { command -v "$1" >/dev/null 2>&1 || { echo "missing: $1" >&2; exit 1; }; }
for tool in rustup cargo zig cargo-zigbuild git gh; do require "$tool"; done
[[ "$(uname -s)" == Darwin ]] || { echo "publish.sh builds the macOS targets natively: run it on a Mac" >&2; exit 1; }

version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
tag="v${version}"
if [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  prerelease=()
elif [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+-[0-9A-Za-z.-]+$ ]]; then
  prerelease=(--prerelease)
else
  echo "version $version is neither X.Y.Z nor X.Y.Z-beta.N" >&2
  exit 1
fi
if [[ "$DRY_RUN" != 1 ]]; then
  [[ -z "$(git status --porcelain --untracked-files=no)" ]] || { echo "commit your changes first" >&2; exit 1; }
  if gh release view "$tag" -R "$REPO" >/dev/null 2>&1; then
    echo "release $tag exists; raise the version in Cargo.toml" >&2
    exit 1
  fi
fi

WORK="$ROOT/target/publish/$version"
DIST="$WORK/dist"
rm -rf "$WORK"
mkdir -p "$WORK/src" "$DIST"
step "opngw CLI ${version}: sources (HEAD, committed state only)"
git archive HEAD | tar -x -C "$WORK/src"
# One build directory outside the fresh sources, so a second run compiles only what changed.
export CARGO_TARGET_DIR="$ROOT/target/publish/cargo"

build() { # target command…
  local target=$1
  shift
  rustup target add "$target" >/dev/null
  (cd "$WORK/src" && "$@" --release --locked --target "$target")
}
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  step "Build $target"
  build "$target" cargo build
  scripts/package.sh "$target" "$CARGO_TARGET_DIR/$target/release/opngw" "$version" "$DIST" >/dev/null
done
for target in aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
  step "Build $target (cargo-zigbuild, static)"
  build "$target" cargo zigbuild
  scripts/package.sh "$target" "$CARGO_TARGET_DIR/$target/release/opngw" "$version" "$DIST" >/dev/null
done
target=x86_64-pc-windows-msvc
if command -v cargo-xwin >/dev/null 2>&1; then
  step "Build $target (cargo-xwin)"
  build "$target" cargo xwin build
  scripts/package.sh "$target" "$CARGO_TARGET_DIR/$target/release/opngw.exe" "$version" "$DIST" >/dev/null
elif [[ "${OPNGW_PUBLISH_REQUIRE_WINDOWS:-0}" == 1 ]]; then
  echo "missing: cargo-xwin (cargo install --locked cargo-xwin) for $target" >&2
  exit 1
else
  printf '\033[1;33mwarning:\033[0m no cargo-xwin: the release has no %s archive\n' "$target" >&2
fi

step "checksums.txt"
(cd "$DIST" && cat ./*.sha256 | sort -k 2 >checksums.txt && shasum -a 256 -c checksums.txt)
scripts/formula.sh "$version" "$DIST/checksums.txt" >"$WORK/opngw.rb"

if [[ "$DRY_RUN" == 1 ]]; then
  step "Dry run: nothing published; archives in $DIST, formula in $WORK/opngw.rb"
  exit 0
fi

step "GitHub release ${tag}"
git rev-parse -q --verify "refs/tags/$tag" >/dev/null || git tag -a "$tag" -m "opngw-cli $version"
git push -q origin "$tag"
notes="Install or update:
\`\`\`
brew install benouarets-dev/tap/opngw
curl -fsSL https://opngw.com/install | sh
\`\`\`
Or download the archive for your platform below and check it against \`checksums.txt\`."
gh release create "$tag" -R "$REPO" --title "opngw CLI $version" --notes "$notes" \
  ${prerelease[@]+"${prerelease[@]}"} "$DIST"/*

if [[ ${#prerelease[@]} -gt 0 ]]; then
  step "Published opngw CLI $version (prerelease; Homebrew formula unchanged)"
  exit 0
fi
step "Homebrew formula (${TAP})"
gh repo clone "$TAP" "$WORK/tap" -- -q
mkdir -p "$WORK/tap/Formula"
cp "$WORK/opngw.rb" "$WORK/tap/Formula/opngw.rb"
(
  cd "$WORK/tap"
  git add Formula/opngw.rb
  if git diff --cached --quiet; then
    echo "formula already at $version"
  else
    git commit -q -m "opngw $version"
    git push -q origin HEAD
  fi
)
step "Published opngw CLI $version"
