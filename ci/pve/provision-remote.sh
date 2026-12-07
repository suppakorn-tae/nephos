#!/usr/bin/env bash
# Runs ON the nested Proxmox VE (piped through ssh by provision.sh): pool, role, user, token, template.
# Idempotent; prints only the new API token secret on stdout.
set -euo pipefail

POOL=nephos
TAG=nephos-managed
ROLE=Nephos
USERID='nephos@pve'
TOKEN=panel
TEMPLATE_VMID=10000
STORAGE=local-lvm

# What the Nephos token may do (ISO-02): manage VMs and read the pool, on the pool and on the
# storages where VM disks and fixture images live (plus read-only Sys.Audit, see below).
# Nothing on other VMs. VM.Console is needed for console tickets (termproxy/vncproxy 403
# without it). Datastore.AllocateSpace covers removing the volume the download-url
# contract test cleans up; Datastore.AllocateTemplate is needed to start a download-url
# import; Datastore.Allocate is needed to list storage contents (storage_content);
# there is no Datastore.Delete privilege in Proxmox VE 9.
PRIVS='Pool.Audit,Pool.Allocate,VM.Allocate,VM.Audit,VM.Clone,VM.PowerMgmt,VM.Config.CDROM,VM.Config.CPU,VM.Config.Cloudinit,VM.Config.Disk,VM.Config.HWType,VM.Config.Memory,VM.Config.Network,VM.Config.Options,Datastore.Audit,Datastore.Allocate,Datastore.AllocateSpace,Datastore.AllocateTemplate,VM.Console'

pvesh get "/pools/$POOL" >/dev/null 2>&1 || pvesh create /pools --poolid "$POOL" >&2
pveum role add "$ROLE" --privs "$PRIVS" >&2 2>/dev/null || pveum role modify "$ROLE" --privs "$PRIVS" >&2
# Proxmox 9.3 answers GET /version (which pve-client calls) only with Sys.Audit on "/". That is
# read-only node information, not access to any VM; kept as its own role so it stays visible.
AUDIT_ROLE=NephosNodeAudit
pveum role add "$AUDIT_ROLE" --privs Sys.Audit >&2 2>/dev/null || pveum role modify "$AUDIT_ROLE" --privs Sys.Audit >&2
pveum user add "$USERID" --comment 'Nephos contract tests' >&2 2>/dev/null || true
pveum user token remove "$USERID" "$TOKEN" >&2 2>/dev/null || true
SECRET=$(pveum user token add "$USERID" "$TOKEN" --privsep 1 --output-format json | perl -MJSON -0777 -ne 'print decode_json($_)->{value}')
for path in "/pool/$POOL" "/storage/$STORAGE"; do
  pveum acl modify "$path" --roles "$ROLE" --users "$USERID" >&2
  pveum acl modify "$path" --roles "$ROLE" --tokens "$USERID!$TOKEN" >&2
done
pveum acl modify / --roles "$AUDIT_ROLE" --users "$USERID" >&2
pveum acl modify / --roles "$AUDIT_ROLE" --tokens "$USERID!$TOKEN" >&2

# SDN (NET-01, NET-06): the token manages zones, VNets and subnets and applies the cluster SDN.
# That is `SDN.*` on `/sdn` only, a separate role so it stays visible.
SDN_ROLE=NephosSdn
pveum role add "$SDN_ROLE" --privs 'SDN.Allocate,SDN.Audit,SDN.Use' >&2 2>/dev/null || pveum role modify "$SDN_ROLE" --privs 'SDN.Allocate,SDN.Audit,SDN.Use' >&2
pveum acl modify /sdn --roles "$SDN_ROLE" --users "$USERID" >&2
pveum acl modify /sdn --roles "$SDN_ROLE" --tokens "$USERID!$TOKEN" >&2

# FIXTURE ONLY, PENDING A DECISION (issue #24): Proxmox answers 403 "Permission check failed (/,
# Sys.Modify)" when the token creates a cluster security group or IP set, so the contract test of
# those calls needs Sys.Modify on "/". That is broader than ISO-02 allows and is NOT what the
# product token gets until Tae decides (alternatives: per-VM rules only, or a second credential).
# Remove this block, and the test `firewall_groups_and_ipsets`, if the answer is no.
FW_ROLE=NephosClusterFirewallFixture
pveum role add "$FW_ROLE" --privs 'Sys.Modify' >&2 2>/dev/null || pveum role modify "$FW_ROLE" --privs 'Sys.Modify' >&2
pveum acl modify / --roles "$FW_ROLE" --users "$USERID" >&2
pveum acl modify / --roles "$FW_ROLE" --tokens "$USERID!$TOKEN" >&2

# EVPN needs FRR on the node and one EVPN controller that every zone refers to. Nephos never creates
# the controller (it is shared); the installer does, so the fixture does the same: fixed private ASN,
# peers = this node's own address (a one-node cluster).
if ! dpkg -s frr >/dev/null 2>&1; then
  # the enterprise repository answers 401 without a subscription; the Debian ones are enough
  apt-get update -q >&2 || true
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q frr frr-pythontools >&2
fi
NODE_IP=$(ip -4 route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n1)
if ! pvesh get /cluster/sdn/controllers/evpn1 >/dev/null 2>&1; then
  pvesh create /cluster/sdn/controllers --controller evpn1 --type evpn --asn 65000 --peers "$NODE_IP" >&2
fi

# A tiny tagged template in the pool. Nested KVM is not available inside the nested VM, so the
# guests run under software emulation (kvm=0); an empty 1 GiB disk is enough for clone/start/stop.
if ! qm status "$TEMPLATE_VMID" >/dev/null 2>&1; then
  qm create "$TEMPLATE_VMID" --name nephos-template --memory 128 --cores 1 --cpu qemu64 --kvm 0 \
    --ostype l26 --scsihw virtio-scsi-single --scsi0 "$STORAGE:1" --pool "$POOL" --tags "$TAG" >&2
  qm template "$TEMPLATE_VMID" >&2
fi
# Guest-agent-enabled template for the guest-agent contract test (issue #131): --agent 1
# opens the guest-agent channel so a clone can run qemu-guest-agent once the guest OS has it.
qm set "$TEMPLATE_VMID" --agent 1 >&2
# Contract-test fixtures (issue #131): an import-capable directory storage for the
# download-url test. Proxmox fetches the fixture image itself from PVE_CONTRACT_IMPORT_URL
# (served from this branch on GitHub); this script only has to provide the storage and the
# datastore privileges (Datastore.AllocateSpace to import and clean up).
FIXTURE_STORAGE=nephos-fixtures
FIXTURE_DIR=/var/lib/pve-fixtures
mkdir -p "$FIXTURE_DIR"
if ! pvesh get "/storage/$FIXTURE_STORAGE" >/dev/null 2>&1; then
  # pvesh create /storage does not accept the dir-storage --dir option in
  # Proxmox VE 9, so use pvesm add instead (same underlying config).
  pvesm add dir "$FIXTURE_STORAGE" --path "$FIXTURE_DIR" --content import,images >&2
fi
pveum acl modify "/storage/$FIXTURE_STORAGE" --roles "$ROLE" --users "$USERID" >&2
pveum acl modify "/storage/$FIXTURE_STORAGE" --roles "$ROLE" --tokens "$USERID!$TOKEN" >&2

# leftovers of a previous failed run of the lifecycle test are removed by the test itself

echo "$SECRET"
