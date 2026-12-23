#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"
git pull --ff-only
cargo build --release
install -Dm755 target/release/lumen "$HOME/.local/bin/lumen"
systemctl --user restart lumen.timer
systemctl --user start --no-block lumen.service
