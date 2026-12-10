#!/usr/bin/env bash
# The five MTU assertions from issue #355, run after ci/lab/mtu.sh on the nested
# lab: (1) the zone MTU 1450 is applied at the host-side veth of the test
# container — PVE's net0 'mtu=' sets the veth, the container's eth0 keeps the
# distro default 1500 — (2) full-size (1450-byte) packets pass between the two
# containers on different nodes without fragmentation, (3) one byte more is
# refused with the zone limit's ICMP "Frag needed and DF set (mtu = 1450)",
# (4) a 50 MiB bulk TCP transfer between the containers completes within 120 s
# with the right byte count, (5) a full-size packet reaches "the internet"
# through the egress from #270. It also prints the underlay MTU of vmbr1 on
# both nodes and the VXLAN overhead. Each assertion is numbered with a clear
# failure message; never touches a real host. Exits non-zero when any
# assertion fails.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #355; the same addresses as ci/lab/README.md) ---
CT_A=10100             # the first test container, on node-2 (vpc.sh, #269)
CT_B=10101             # the second test container, on node-1 (mtu.sh, #355)
IP_A=172.16.4.10
IP_B=172.16.4.11
ZONE_MTU=1450          # the zone's MTU (vpc.sh), set on the host-side veth; the VXLAN overhead sits below it
PAYLOAD=1422           # 1450 - 28 (IP + ICMP header): the largest unfragmented ping
EGRESS_IP=203.0.113.1  # "the internet" — 203.0.113.1/32 on the router netns lo (#270)
BULK_MIB=50
BULK_BYTES=$((50 * 1024 * 1024))
BULK_PORT=5099
BULK_LIMIT_S=120

SECONDS=0
failures=""

note_fail() { # note_fail <assertion number> <message>
  failures="$failures $1"
  log "ASSERTION $1 FAILED: $2"
}

ct_running() { # ct_running <1|2> <ct> — is this container running on that node?
  lab_ssh "$1" pct status "$2" 2>/dev/null | grep -q running
}

# Both containers must exist and run (ci/lab/mtu.sh creates 10101); without
# them the assertions below could not pass, so stop here with a clear message.
wait_for "container $CT_B running on node-1" 120 ct_running 1 "$CT_B" || {
  log "ERROR: container $CT_B is not running on node-1 — run ci/lab/mtu.sh before ci/lab/check-mtu.sh"
  exit 1
}
wait_for "container $CT_A running on node-2" 120 ct_running 2 "$CT_A" || {
  log "ERROR: container $CT_A is not running on node-2 — run ci/lab/vpc.sh before ci/lab/check-mtu.sh"
  exit 1
}

# --- the numbers a reader needs: the underlay MTU and the VXLAN overhead ---
for n in 1 2; do
  underlay="$(lab_ssh "$n" 'ip -o link show vmbr1' |
    grep -oE 'mtu [0-9]+' | head -n 1 | awk '{ print $2 }')"
  [[ "$underlay" =~ ^[0-9]+$ ]] || {
    log "ERROR: could not read the MTU of vmbr1 on node-$n"
    exit 1
  }
  log "node-$n: vmbr1 underlay MTU $underlay; zone MTU $ZONE_MTU; VXLAN overhead $((underlay - ZONE_MTU))"
done

log "checking the VXLAN MTU on the lab (containers $CT_A at $IP_A on node-2 and $CT_B at $IP_B on node-1)"

# --- assertion 1: the zone MTU is applied at the host side of the container ---
# PVE's net0 'mtu=1450' sets the host-side veth of the container (veth<ct>i0,
# the name mtu.sh's diagnostics already rely on), while the container's eth0
# keeps the distro default 1500: the zone ceiling is enforced at the veth, one
# hop outside the container — which is where assertion 3's "Frag needed" comes
# from. Read the kernel's value so a silent PVE change fails here, loudly.
rc=0
out1="$(lab_ssh 2 cat "/sys/class/net/veth${CT_A}i0/mtu" 2>&1)" || rc=$?
if [ "$rc" -ne 0 ]; then
  note_fail 1 "reading veth${CT_A}i0 (the host side of container $CT_A's net0) on node-2 failed (exit $rc): $out1"
elif [ "$out1" = "$ZONE_MTU" ]; then
  log "ASSERTION 1 OK: node-2 veth${CT_A}i0 (host side of container $CT_A's net0) reports mtu $ZONE_MTU"
else
  note_fail 1 "node-2 veth${CT_A}i0 (host side of container $CT_A's net0) reports mtu '$out1', expected $ZONE_MTU"
fi

# --- assertion 2: full-size packets pass between the hosts, unfragmented ---
# -M do sets the don't-fragment flag; 1422 + 28 (IP + ICMP header) = 1450, the
# zone MTU. The two containers sit on different nodes, so the packets ride the
# VRF-VXLAN tunnel between them. Retried a few times: ARP for the gateway and
# the first conntrack entries settle right after the containers come up.
ok2=""
for attempt in 1 2 3; do
  if lab_ssh 2 pct exec "$CT_A" -- ping -c3 -W2 -M do -s "$PAYLOAD" "$IP_B" >/dev/null 2>&1; then
    ok2=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok2" ]; then
  log "ASSERTION 2 OK: $CT_A pings $IP_B with $((PAYLOAD + 28))-byte packets, no fragmentation (passed on attempt $ok2)"
else
  note_fail 2 "container $CT_A cannot ping $IP_B with DF-set $((PAYLOAD + 28))-byte packets after 3 attempts — the VXLAN path does not carry the zone MTU"
fi

# --- assertion 3: one byte more is refused by the zone limit ---
# 1423 + 28 = 1451 > 1450. The container's eth0 keeps the distro default 1500
# (PVE's net0 'mtu=' only sets the host-side veth), so the packet leaves the
# container and a 1450-MTU device on the path answers with ICMP "Frag needed
# and DF set (mtu = 1450)" — this proves the limit is really applied, not just
# that the big ping happens to work. A local EMSGSIZE ("message too long")
# would prove it too, so either refusal counts.
rc=0
out3="$(lab_ssh 2 pct exec "$CT_A" -- ping -c1 -W2 -M do -s "$((PAYLOAD + 1))" "$IP_B" 2>&1)" || rc=$?
if [ "$rc" -eq 0 ]; then
  note_fail 3 "the $((PAYLOAD + 29))-byte ping SUCCEEDED — the $ZONE_MTU limit is not applied: $out3"
elif printf '%s\n' "$out3" | grep -qiE "message too long|frag(mentation)? needed"; then
  log "ASSERTION 3 OK: the $((PAYLOAD + 29))-byte ping was refused — the $ZONE_MTU limit is applied: $(printf '%s\n' "$out3" | grep -iE 'message too long|frag(mentation)? needed' | head -n 1)"
else
  note_fail 3 "the $((PAYLOAD + 29))-byte ping failed but not with a refusal of the $ZONE_MTU limit (exit $rc): $out3"
fi

# --- assertion 4: bulk TCP across the hosts ---
# 50 MiB from 10101 (node-1) to 10100 (node-2) over TCP through the VXLAN: the
# receiver writes to a file and the sender shuts the connection down (-N), so
# both ends finish on their own (the exact command shape was verified locally
# with the same OpenBSD netcat). The byte count and the wall time are the
# assertion.
install_netcat() { # install_netcat <1|2> <ct> — netcat-openbsd inside the container
  local n=$1 ct=$2
  if lab_ssh "$n" "pct exec $ct -- dpkg -s netcat-openbsd" >/dev/null 2>&1; then
    log "node-$n: container $ct already has netcat-openbsd"
    return 0
  fi
  # The containers only have the VPC's egress (no route to the Debian mirrors),
  # so the .deb is downloaded on the node — its NIC 1 has the real internet, the
  # same path vpc.sh's FRR install uses — and pushed into the container.
  log "node-$n: downloading netcat-openbsd and pushing it into container $ct"
  lab_ssh "$n" bash -s -- "$ct" <<'REMOTE'
set -euo pipefail
ct=$1
cd /root
apt-get update -q >/dev/null 2>&1 || true
apt-get download netcat-openbsd >/dev/null
deb="$(ls -1 netcat-openbsd_*_amd64.deb 2>/dev/null | sort -V | tail -n 1 || true)"
[ -n "$deb" ] || { echo "no netcat-openbsd .deb downloaded into /root" >&2; exit 1; }
pct push "$ct" "$deb" /tmp/netcat-openbsd.deb
pct exec "$ct" -- dpkg -i /tmp/netcat-openbsd.deb
rm -f "$deb"
REMOTE
}
if install_netcat 2 "$CT_A" && install_netcat 1 "$CT_B"; then
  log "ASSERTION 4: sending ${BULK_MIB} MiB from $CT_B (node-1) to $CT_A (node-2) on port $BULK_PORT"
  # The receiver's hard kill must outlast the limit, or a slow-but-healthy path
  # dies before the verdict (#532: 150 > 120).
  lab_ssh 2 "pct exec $CT_A -- bash -c 'rm -f /tmp/mtu-bulk.bin; timeout 150 nc -l $BULK_PORT > /tmp/mtu-bulk.bin < /dev/null'" &
  rec_pid=$!
  # No readiness probe: a 'nc -z' would consume the one-shot listener (verified
  # locally). Give the listener a moment and retry the sender; a refused
  # connection just means "not up yet".
  sleep 3
  rc4=1
  t0=$SECONDS
  for attempt in 1 2 3; do
    rc4=0
    lab_ssh 1 "pct exec $CT_B -- bash -c 'dd if=/dev/zero bs=1M count=$BULK_MIB status=none | nc -N $IP_A $BULK_PORT'" || rc4=$?
    if [ "$rc4" -eq 0 ]; then break; fi
    if [ "$attempt" -lt 3 ]; then sleep 3; fi
  done
  elapsed=$((SECONDS - t0))
  rec_rc=0
  wait "$rec_pid" || rec_rc=$?
  size="$(lab_ssh 2 pct exec "$CT_A" -- stat -c %s /tmp/mtu-bulk.bin 2>/dev/null || echo 0)"
  lab_ssh 2 "pct exec $CT_A -- rm -f /tmp/mtu-bulk.bin" >/dev/null 2>&1 || true
  if [ "$rc4" -ne 0 ]; then
    note_fail 4 "the sender failed (exit $rc4) after ${elapsed}s — the bulk TCP path did not complete"
  elif [ "$rec_rc" -ne 0 ]; then
    note_fail 4 "the receiver failed (exit $rec_rc) after ${elapsed}s"
  elif [ "$size" != "$BULK_BYTES" ]; then
    note_fail 4 "the receiver wrote $size bytes, expected $BULK_BYTES"
  elif [ "$elapsed" -gt "$BULK_LIMIT_S" ]; then
    note_fail 4 "the transfer took ${elapsed}s, the limit is ${BULK_LIMIT_S}s"
  else
    log "ASSERTION 4 OK: ${BULK_MIB} MiB from $CT_B to $CT_A in ${elapsed}s, $size bytes received (limit ${BULK_LIMIT_S}s)"
  fi
else
  note_fail 4 "netcat-openbsd could not be installed in the containers"
fi

# --- assertion 5: full-size packets reach "the internet" through the egress ---
# The egress from #270 must carry the zone MTU: 1450-byte packets leave through
# the VIP owner's vmbr1.98 (SNAT to the shared egress address) and come back.
# Retried like check-egress.sh's assertion 1: the first conntrack entries
# settle right after the egress comes up.
ok5=""
for attempt in 1 2 3; do
  if lab_ssh 2 pct exec "$CT_A" -- ping -c3 -W2 -M do -s "$PAYLOAD" "$EGRESS_IP" >/dev/null 2>&1; then
    ok5=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok5" ]; then
  log "ASSERTION 5 OK: container $CT_A pings $EGRESS_IP with $((PAYLOAD + 28))-byte packets through the egress (passed on attempt $ok5)"
else
  note_fail 5 "container $CT_A cannot ping $EGRESS_IP with DF-set $((PAYLOAD + 28))-byte packets after 3 attempts — the egress path does not carry the zone MTU"
fi

if [ -n "$failures" ]; then
  log "RESULT: FAILED assertions:$failures"
  exit 1
fi
log "RESULT: all five MTU assertions passed (${SECONDS}s)"
