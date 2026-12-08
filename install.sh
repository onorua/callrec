#!/bin/sh
# Build, install the binary and the systemd user service, and start it.
set -eu
cd "$(dirname "$0")"
cargo install --path . --locked
mkdir -p ~/.config/callrec/hooks.d ~/.config/systemd/user
[ -f ~/.config/callrec/config.toml ] || cp contrib/config.toml ~/.config/callrec/config.toml
cp contrib/callrec.service ~/.config/systemd/user/callrec.service
systemctl --user daemon-reload
systemctl --user enable --now callrec.service
systemctl --user --no-pager status callrec.service | head -5
echo "Logs: journalctl --user -u callrec -f"
