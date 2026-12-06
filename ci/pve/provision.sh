#!/usr/bin/env bash
# Sets up the booted nested Proxmox VE for the contract tests and writes the PVE_CONTRACT_* variables.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SECRET="$(pve_ssh bash -s <"$PVE_CI_DIR/provision-remote.sh")"
[ -n "$SECRET" ] || { log "ERROR: no token secret returned"; exit 1; }
FINGERPRINT="$(openssl s_client -connect "127.0.0.1:${PVE_HTTPS_PORT}" </dev/null 2>/dev/null \
  | openssl x509 -noout -fingerprint -sha256 | cut -d= -f2)"

echo "::add-mask::$SECRET"
ENV_FILE="$PVE_WORK/contract.env"
umask 077
cat >"$ENV_FILE" <<ENV
PVE_CONTRACT_URL=https://127.0.0.1:${PVE_HTTPS_PORT}
PVE_CONTRACT_TOKEN_ID=nephos@pve!panel
PVE_CONTRACT_TOKEN_SECRET=${SECRET}
PVE_CONTRACT_FINGERPRINT=${FINGERPRINT}
PVE_CONTRACT_TEMPLATE_VMID=10000
PVE_CONTRACT_NEW_VMID=19000
PVE_CONTRACT_SDN_CONTROLLER=evpn1
ENV
log "provisioned; contract variables in $ENV_FILE (source it, or 'set -a; . file; set +a')"
if [ -n "${GITHUB_ENV:-}" ]; then cat "$ENV_FILE" >>"$GITHUB_ENV"; fi
