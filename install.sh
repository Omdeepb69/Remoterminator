#!/bin/bash
# Installs the Remoterminator agent for the current user. Safe to run again after an update.
set -euo pipefail
cd "$(dirname "$0")"
[ "$(id -u)" != 0 ] || { echo "Run this as yourself, not with sudo."; exit 1; }
command -v tailscale >/dev/null || { echo "Install Tailscale first: https://tailscale.com/download/linux"; exit 1; }
tailscale ip -4 >/dev/null 2>&1 || { echo "Tailscale is not connected. Run: sudo tailscale up"; exit 1; }

if [ ! -x agent/target/release/remoterminator ] || [ -n "$(find agent/src agent/Cargo.toml -newer agent/target/release/remoterminator -print -quit)" ]; then
  echo "Building the agent…"
  (cd agent && CARGO_TARGET_DIR=$PWD/target cargo build --release)
fi
install -Dm755 agent/target/release/remoterminator ~/.local/bin/remoterminator.new
mv -f ~/.local/bin/remoterminator.new ~/.local/bin/remoterminator

mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/remoterminator.service <<'U'
[Unit]
Description=Remoterminator agent (terminal access from your paired phone)
StartLimitIntervalSec=0

[Service]
Type=notify
ExecStart=%h/.local/bin/remoterminator run
Restart=always
RestartSec=3
WatchdogSec=90

[Install]
WantedBy=default.target
U
systemctl --user daemon-reload
systemctl --user enable remoterminator.service
systemctl --user restart remoterminator.service
# Start at boot, before anyone logs in.
loginctl enable-linger "$USER" || echo "Could not enable start at boot. Run: sudo loginctl enable-linger $USER"

echo
~/.local/bin/remoterminator status
echo
echo "Installed. Now pair your phone with: ~/.local/bin/remoterminator pair"
