#!/bin/sh
# Builds microforge's wicket program (mf-7b2.7) from one commit: deploy/wicket/build.sh [<commit>]
# (default: main, or HEAD outside a clone with one). Builds a static mf (musl, so no glibc to match
# the image's) from that commit's tree (git archive, so nothing uncommitted goes in) into program/
# beside this file, next to mf-start. That directory is mf.yaml's program.source: no image build, no
# root. Prints the source digest to pin as program.digest.
#
# Needs: rustup target add x86_64-unknown-linux-musl, and a C compiler (gcc) for ring.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
rev=${1:-$(git -C "$repo" rev-parse --verify -q main || git -C "$repo" rev-parse HEAD)}
sha=$(git -C "$repo" rev-parse "$rev^{commit}")
src=$(mktemp -d)
trap 'rm -rf "$src"' EXIT
git -C "$repo" archive "$sha" | tar -x -C "$src"
target=x86_64-unknown-linux-musl
(cd "$src" && CC_x86_64_unknown_linux_musl=${CC_x86_64_unknown_linux_musl:-gcc} \
  CARGO_TARGET_DIR="$repo/target" cargo build --release --locked --target "$target")
install -m 0755 "$repo/target/$target/release/mf" "$here/program/mf"
strip "$here/program/mf" 2>/dev/null || true
printf '%s\n' "$sha" > "$here/program/COMMIT"
"$here/program/mf" --version
echo "built program/mf from $sha"
if command -v wicket >/dev/null; then
  echo "pin it in mf.yaml as program.digest: $(wicket program digest "$here/program" 2>&1)"
fi
