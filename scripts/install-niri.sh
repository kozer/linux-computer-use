#!/usr/bin/env bash
set -euo pipefail
task_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
task_data="${XDG_DATA_HOME:-$HOME/.local/share}/niri-computer-use"
task_target="${CARGO_TARGET_DIR:-$task_root/target}"
task_profile="${NIRI_BUILD_PROFILE:-release}"
case "$task_profile" in
  release) cargo build --manifest-path "$task_root/Cargo.toml" --locked --release --bin computer-use-linux --bin niri-clipboard --bin computer-use-linux-indicator ;;
  debug) cargo build --manifest-path "$task_root/Cargo.toml" --locked --bin computer-use-linux --bin niri-clipboard --bin computer-use-linux-indicator ;;
  *) echo 'NIRI_BUILD_PROFILE must be debug or release' >&2; exit 2 ;;
esac
install -d "$task_data/bin"
for task_binary in computer-use-linux niri-clipboard computer-use-linux-indicator; do
  task_staging="$(mktemp "$task_data/bin/.${task_binary}.XXXXXX")"
  install -m755 "$task_target/$task_profile/$task_binary" "$task_staging"
  mv -f -- "$task_staging" "$task_data/bin/$task_binary"
done
"$task_data/bin/computer-use-linux" setup
"$task_data/bin/computer-use-linux" doctor
echo "Installed $task_data/bin/computer-use-linux"
