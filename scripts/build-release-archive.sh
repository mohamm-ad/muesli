#!/bin/sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
target_dir=${CARGO_TARGET_DIR:-"$repo_root/target"}
dist_dir=${1:-"$repo_root/dist"}
version=$(awk -F '"' '/^version = / { print $2; exit }' "$repo_root/apps/tui/Cargo.toml")

mkdir -p "$dist_dir"

case "$(uname -s)" in
  Darwin)
    archive_suffix="macos-arm64"
    helper_name="museli-capture-macos-helper"
    scratch_path="$target_dir/museli-capture-macos-swift"

    cargo build --release -p museli -p museli-daemon
    xcrun swift build \
      --configuration release \
      --product "$helper_name" \
      --package-path "$repo_root/crates/capture-macos/swift-helper" \
      --scratch-path "$scratch_path"
    helper_dir=$(xcrun swift build \
      --show-bin-path \
      --configuration release \
      --package-path "$repo_root/crates/capture-macos/swift-helper" \
      --scratch-path "$scratch_path")
    helper_path="$helper_dir/$helper_name"
    ;;
  Linux)
    archive_suffix="linux-x86_64"
    helper_name="museli-capture-linux-helper"

    cargo build --release -p museli -p museli-daemon -p meeting-capture-linux --bin "$helper_name"
    helper_path="$target_dir/release/$helper_name"
    ;;
  *)
    echo "unsupported packaging host: $(uname -s)" >&2
    exit 1
    ;;
esac

stage_dir="$dist_dir/museli-$version-$archive_suffix"
archive_path="$dist_dir/museli-$version-$archive_suffix.tar.gz"

rm -rf "$stage_dir"
mkdir -p "$stage_dir/bin" "$stage_dir/share/museli"

cp "$target_dir/release/museli" "$stage_dir/bin/"
cp "$target_dir/release/museli-daemon" "$stage_dir/bin/"
cp "$helper_path" "$stage_dir/bin/"
cp "$repo_root/examples/config.example.toml" "$stage_dir/share/museli/config.example.toml"
cp "$repo_root/README.md" "$stage_dir/README.md"
cp "$repo_root/LICENSE" "$stage_dir/LICENSE"

tar -C "$dist_dir" -czf "$archive_path" "$(basename "$stage_dir")"
printf '%s\n' "$archive_path"
