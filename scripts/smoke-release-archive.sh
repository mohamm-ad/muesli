#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <archive>" >&2
  exit 1
fi

archive_path=$1
work_dir=$(mktemp -d)
export MUESLI_OUTPUT_ROOT="$work_dir/output"
daemon_pid=""
cleanup() {
  if [ -n "$daemon_pid" ]; then
    kill "$daemon_pid" 2>/dev/null || true
    wait "$daemon_pid" 2>/dev/null || true
  fi
  rm -rf "$work_dir"
}
trap cleanup EXIT INT TERM

tar -C "$work_dir" -xzf "$archive_path"
root_dir=$(find "$work_dir" -mindepth 1 -maxdepth 1 -type d | head -n 1)

if [ -z "$root_dir" ]; then
  echo "archive did not contain a root directory" >&2
  exit 1
fi

config_path="$root_dir/share/muesli/config.example.toml"

"$root_dir/bin/muesli" --config "$config_path" doctor >/dev/null

"$root_dir/bin/muesli" setup --help >/dev/null

"$root_dir/bin/muesli-daemon" --config "$config_path" serve &
daemon_pid=$!

socket_path="$MUESLI_OUTPUT_ROOT/.muesli/daemon.sock"
attempts=0
while [ ! -S "$socket_path" ] && [ "$attempts" -lt 50 ]; do
  sleep 0.1
  attempts=$((attempts + 1))
done

"$root_dir/bin/muesli" --config "$config_path" sessions >/dev/null
