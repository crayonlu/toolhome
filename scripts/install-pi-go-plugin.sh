#!/usr/bin/env bash
# Install the toolhome-status plugin into pi-go's plugin directory.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest="${PI_GO_HOME:-$HOME/.pi-go}/plugins/toolhome-status"
mkdir -p "$(dirname "$dest")"
rm -rf "$dest"
cp -R "$root/plugins/toolhome-status" "$dest"
echo "installed $dest"
