#!/usr/bin/env bash
# Add PencilBridge to the current user's application menu on Linux.
# Re-run after rebuilding or moving the project so the desktop entry points at the release binary.
set -euo pipefail

project="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exe="${1:-$project/target/release/pencilbridge}"
if [ ! -x "$exe" ]; then
  echo "Release binary not found: $exe" >&2
  echo "Build it first with: cargo build --release" >&2
  exit 1
fi
exe="$(readlink -f "$exe")"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
apps="$data_home/applications"
icons="$data_home/icons/hicolor/512x512/apps"
mkdir -p "$apps" "$icons"
cp "$project/web/icon-512.png" "$icons/pencilbridge.png"
cat > "$apps/pencilbridge.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=PencilBridge
Comment=Use an iPad + Apple Pencil as a LAN drawing tablet
Exec=$exe
Icon=pencilbridge
Terminal=false
Categories=Utility;Graphics;
StartupNotify=true
EOF
chmod +x "$apps/pencilbridge.desktop"
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$apps" >/dev/null 2>&1 || true
fi
echo "Installed $apps/pencilbridge.desktop -> $exe"
