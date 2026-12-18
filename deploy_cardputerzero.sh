#!/bin/bash
set -euo pipefail

# Deploy DeskDive .deb to a live CardputerZero device with timestamped backup,
# APPLaunch user service restart, active check, and binary checksum verification.

HOST="${1:-${CP0_HOST:-192.168.199.179}}"
USER="${CP0_USER:-pi}"
ROOT="$(cd "$(dirname "$0")" && pwd)"
VER="$(python3 -c "import json; print(json.load(open('$ROOT/app-builder.json'))['version'])")"
DEB="$ROOT/dist/deskdive_${VER}_arm64.deb"

if [ ! -f "$DEB" ]; then
    echo "Package not found: $DEB — building first..."
    "$ROOT/packaging/build_deb.sh"
fi

SSH_BASE=(ssh -o StrictHostKeyChecking=no)
SCP_BASE=(scp -o StrictHostKeyChecking=no)
if [ -n "${SSHPASS:-}" ]; then
    SSH_BASE=(sshpass -e "${SSH_BASE[@]}")
    SCP_BASE=(sshpass -e "${SCP_BASE[@]}")
fi
run_ssh() { "${SSH_BASE[@]}" "${USER}@${HOST}" "$@"; }
run_scp() { "${SCP_BASE[@]}" "$@"; }

STAMP="$(date +%Y%m%d-%H%M%S)"
REMOTE_DEB="/tmp/deskdive_${VER}_arm64_${STAMP}.deb"

echo "[1/4] Backing up any currently installed DeskDive files on ${HOST}..."
run_ssh "
BACKUP=\"\$HOME/backups/deskdive-${STAMP}\"
mkdir -p \"\$BACKUP\"
for p in \
  /usr/bin/deskdive \
  /usr/share/APPLaunch/applications/deskdive.desktop \
  /usr/share/APPLaunch/bin/deskdive-gui \
  /usr/share/APPLaunch/apps/deskdive \
  /usr/share/APPLaunch/share/images/deskdive.png \
  \$HOME/.config/deskdive; do
  [ -e \"\$p\" ] && cp -a --parents \"\$p\" \"\$BACKUP/\" || true
done
dpkg-query -W -f='\${Package} \${Version}\n' deskdive 2>/dev/null > \"\$BACKUP/prev-version.txt\" || true
echo \"Backup saved to \$BACKUP\"
"

echo "[2/4] Uploading and installing $(basename "$DEB")..."
run_scp "$DEB" "${USER}@${HOST}:${REMOTE_DEB}"
run_ssh "
sudo dpkg -i '${REMOTE_DEB}' || sudo apt-get -f install -y
rm -f '${REMOTE_DEB}'
"

echo "[3/4] Restarting APPLaunch.service and verifying service state..."
run_ssh "
systemctl --user restart APPLaunch.service
sleep 1
systemctl --user is-active APPLaunch.service
"

echo "[4/4] Verifying deployed checksums..."
run_ssh "sha256sum /usr/bin/deskdive /usr/share/APPLaunch/bin/deskdive-gui /usr/share/APPLaunch/share/images/deskdive.png"
echo "Local staged checksums:"
shasum -a 256 "$ROOT/build/deb-stage/usr/bin/deskdive" "$ROOT/bin/deskdive-gui" "$ROOT/share/images/deskdive.png"
