#!/usr/bin/env bash
# Builds the base disk image: unattended install of Proxmox VE 9 from the official ISO under QEMU.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ -s "$PVE_BASE_IMAGE" ]; then
  log "base image already present ($PVE_BASE_IMAGE), nothing to install"
  exit 0
fi
ACCEL="$(qemu_accel)"
mkdir -p "$PVE_WORK"
cd "$PVE_WORK"
SECONDS=0

# 1. official ISO, verified against the pinned checksum
ISO="$PVE_WORK/proxmox-ve_${PVE_ISO_VERSION}.iso"
if [ ! -s "$ISO" ]; then
  log "downloading $PVE_ISO_URL"
  curl --fail --silent --show-error --location --retry 5 --retry-delay 5 -o "$ISO.part" "$PVE_ISO_URL"
  mv "$ISO.part" "$ISO"
fi
echo "$PVE_ISO_SHA256  $ISO" | sha256sum --check --status \
  || { log "ERROR: ISO checksum mismatch"; rm -f "$ISO"; exit 1; }
log "ISO verified ($SECONDS s)"

# 2. the assistant embeds the answer file into the ISO (needs xorriso)
if ! command -v proxmox-auto-install-assistant >/dev/null; then
  DEB="$PVE_WORK/assistant.deb"
  curl --fail --silent --show-error --location --retry 5 -o "$DEB" "$ASSISTANT_URL"
  echo "$ASSISTANT_SHA256  $DEB" | sha256sum --check --status \
    || { log "ERROR: assistant checksum mismatch"; exit 1; }
  sudo dpkg -i "$DEB"
fi
proxmox-auto-install-assistant validate-answer "$PVE_CI_DIR/answer.toml"
PREPARED="$PVE_WORK/prepared.iso"
rm -f "$PREPARED"
proxmox-auto-install-assistant prepare-iso "$ISO" --fetch-from iso \
  --answer-file "$PVE_CI_DIR/answer.toml" --output "$PREPARED" --tmp "$PVE_WORK"
log "ISO prepared ($SECONDS s)"

# 3. install into a fresh disk; power-off at the end of the installer ends QEMU
rm -f pve-base.part
qemu-img create -q -f qcow2 pve-base.part "$PVE_DISK_SIZE"
# shellcheck disable=SC2086
qemu-system-x86_64 $ACCEL -machine q35 -smp "$PVE_CPUS" -m "$PVE_MEM" \
  -display none -vga std -no-reboot \
  -monitor "unix:$PVE_WORK/install-monitor.sock,server,nowait" \
  -serial "file:$PVE_WORK/install-serial.log" \
  -drive "file=pve-base.part,if=virtio,format=qcow2,cache=unsafe" \
  -drive "file=$PREPARED,media=cdrom,readonly=on" -boot d \
  -nic user,model=virtio-net-pci &
QEMU_PID=$!

TIMEOUT="${PVE_INSTALL_TIMEOUT:-1500}"
while kill -0 "$QEMU_PID" 2>/dev/null; do
  if [ "$SECONDS" -gt "$TIMEOUT" ]; then
    log "ERROR: installer still running after ${TIMEOUT}s, giving up"
    kill "$QEMU_PID" || true
    exit 1
  fi
  # a screenshot every 30 s so a stuck installer can be diagnosed from the artifact
  echo "screendump $PVE_WORK/install-screen.ppm" | nc -U -N -w 2 "$PVE_WORK/install-monitor.sock" >/dev/null 2>&1 || true
  sleep 30
done
wait "$QEMU_PID" || { log "ERROR: QEMU exited with an error"; exit 1; }

mv pve-base.part "$PVE_BASE_IMAGE"
rm -f "$ISO" "$PREPARED"
log "install finished in $SECONDS s; base image $(du -h "$PVE_BASE_IMAGE" | cut -f1)"
