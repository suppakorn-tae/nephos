#!/usr/bin/env bash
# Stops the two nested lab nodes started by ci/lab/boot.sh and tears down the
# runner-side lab network from ci/lab/net.sh (the cached base image stays untouched).
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

for n in 1 2; do
  pidfile="$(lab_pidfile "$n")"
  if [ -s "$pidfile" ]; then
    kill "$(cat "$pidfile")" 2>/dev/null || true
    rm -f "$pidfile"
  fi
  rm -f "$(lab_overlay "$n")"
done

# The runner-side network needs root; skip it silently where sudo is not available
# (the runner itself is throw-away, so leftovers die with it anyway).
if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
  sudo ip link del labbr0 2>/dev/null || true
  sudo ip link del veth-router 2>/dev/null || true
  sudo ip link del veth-homelan 2>/dev/null || true
  sudo ip tuntap del dev lab1 mode tap 2>/dev/null || true
  sudo ip tuntap del dev lab2 mode tap 2>/dev/null || true
  sudo ip netns del router 2>/dev/null || true
  sudo ip netns del homelan 2>/dev/null || true
fi

log "lab stopped"