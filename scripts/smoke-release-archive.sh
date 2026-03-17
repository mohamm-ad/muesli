#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <archive>" >&2
  exit 1
fi

archive_path=$1
work_dir=$(mktemp -d)
trap 'rm -rf "$work_dir"' EXIT INT TERM

tar -C "$work_dir" -xzf "$archive_path"
root_dir=$(find "$work_dir" -mindepth 1 -maxdepth 1 -type d | head -n 1)

if [ -z "$root_dir" ]; then
  echo "archive did not contain a root directory" >&2
  exit 1
fi

helper_path=$(find "$root_dir/bin" -maxdepth 1 -type f -name 'museli-capture-*' | head -n 1)
config_path="$root_dir/share/museli/config.example.toml"

MUSELI_DAEMON_BIN="$root_dir/bin/museli-daemon" \
MUSELI_CAPTURE_HELPER="$helper_path" \
"$root_dir/bin/museli" --config "$config_path" doctor >/dev/null

"$root_dir/bin/museli" setup --help >/dev/null

MUSELI_DAEMON_BIN="$root_dir/bin/museli-daemon" \
MUSELI_CAPTURE_HELPER="$helper_path" \
"$root_dir/bin/museli" --config "$config_path" sessions >/dev/null
