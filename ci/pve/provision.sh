#!/usr/bin/env bash
# Sets up the booted nested Proxmox VE for the contract tests and writes the PVE_CONTRACT_* variables.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SECRET="$(pve_ssh bash -s <"$PVE_CI_DIR/provision-remote.sh")"
[ -n "$SECRET" ] || { log "ERROR: no token secret returned"; exit 1; }
FINGERPRINT="$(openssl s_client -connect "127.0.0.1:${PVE_HTTPS_PORT}" </dev/null 2>/dev/null \
  | openssl x509 -noout -fingerprint -sha256 | cut -d= -f2)"

# The Proxmox node name, e.g. pve-contract: the download-url test addresses a specific node.
NODE="$(pve_ssh "pvesh get /nodes --output-format json | perl -MJSON::PP -0777 -ne 'print +(decode_json($_))[0]->{node}' 2>/dev/null || hostname -s")"
[ -n "$NODE" ] || { log "ERROR: could not determine the nested node name"; exit 1; }

# Fixture image for the download-url test: served from this branch on GitHub so the nested
# node can fetch it over HTTPS; the checksum is pinned below.
# GITHUB_HEAD_REF is the PR's branch name; GITHUB_REF_NAME is `pull/N/merge` on PR merge
# checkouts, which raw.githubusercontent.com cannot serve.
FIXTURE_REF="${GITHUB_HEAD_REF:-${GITHUB_REF_NAME:-main}}"
FIXTURE_REPO="${GITHUB_REPOSITORY:-suppakorn-tae/nephos}"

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
PVE_CONTRACT_NODE=${NODE}
PVE_CONTRACT_IMPORT_STORAGE=nephos-fixtures
PVE_CONTRACT_IMPORT_URL=https://raw.githubusercontent.com/${FIXTURE_REPO}/${FIXTURE_REF}/ci/pve/fixtures/nephos-contract.qcow2
PVE_CONTRACT_IMPORT_SHA256=1cf9628816a6a48f951f27c6bf3205f294978c359041499358a183814c101c97
PVE_CONTRACT_AGENT_VMID=19001
PVE_CONTRACT_CREATE_VMID=19002
ENV
log "provisioned; contract variables in $ENV_FILE (source it, or 'set -a; . file; set +a')"
if [ -n "${GITHUB_ENV:-}" ]; then cat "$ENV_FILE" >>"$GITHUB_ENV"; fi
