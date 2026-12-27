#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 || ! $1 =~ ^v?[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.+-]+)?$ ]]; then
    printf 'Usage: %s <release-tag> (for example, v0.2.0)\n' "${0##*/}" >&2
    exit 1
fi

if [[ $(uname -s) != Darwin || $(uname -m) != arm64 ]]; then
    printf 'Run this script in a native Apple Silicon macOS shell.\n' >&2
    exit 1
fi

tag=$1
repository=git@github.com:deshaion/deshcmd-plugin-media-viewer.git
target=aarch64-apple-darwin
output="$PWD"
workspace=$(mktemp -d "$output/.package-macos-arm64.XXXXXX")
trap 'rm -rf -- "$workspace"' EXIT

# Fetch the full tag ref so a branch with the same name cannot select the source.
git init --quiet "$workspace/source"
cd -- "$workspace/source"
git fetch --depth=1 --no-tags "$repository" "refs/tags/$tag"
git checkout --quiet --detach 'FETCH_HEAD^{commit}'

export CARGO_TARGET_DIR="$PWD/target"

plugin_id=$(jq -er '.id' plugin.json)
version=$(jq -er '.version' plugin.json)
library=$(jq -er --arg target "$target" '.libraries[$target]' plugin.json)
if [[ ${tag#v} != "$version" ]]; then
    printf 'Release tag %s must match plugin.json version %s.\n' "$tag" "$version" >&2
    exit 1
fi

rustup target add --toolchain stable "$target"
cargo +stable build --locked --release --lib --target "$target"
cargo +stable test --locked --release --target "$target"

archive_name="$plugin_id-$version-$target.zip"
archive="$output/$archive_name"
staging="$workspace/package"

mkdir -p -- "$staging/$plugin_id"
cp -- plugin.json "$CARGO_TARGET_DIR/$target/release/$library" "$staging/$plugin_id/"
(
    cd -- "$staging"
    zip -qr "$archive_name" "$plugin_id"
)
mv -f -- "$staging/$archive_name" "$archive"
printf 'Package created at %s\n' "$archive"
