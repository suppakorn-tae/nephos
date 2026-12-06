#!/usr/bin/env bash
# Stops the nested Proxmox VE started by boot.sh (the base image stays untouched).
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
if [ -s "$PVE_WORK/qemu.pid" ]; then
  kill "$(cat "$PVE_WORK/qemu.pid")" 2>/dev/null || true
  rm -f "$PVE_WORK/qemu.pid"
fi
rm -f "$PVE_OVERLAY"
