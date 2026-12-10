#!/usr/bin/env bash
# Measures what a cluster-wide SDN apply does to traffic that is already
# running on the nested lab (issue #356, spike R-02 / AD-05): the issue's
# background pings from container 10100 run while three rounds each create a
# throwaway VNet, apply the SDN (PUT /cluster/sdn — the call AD-05's applier
# makes), wait for the task, delete the VNet and apply again; every apply is
# timed from its call to its task finishing. One table is printed (round,
# apply seconds, lost pings, longest gap per target); the run fails only when
# any longest gap between replies exceeds 5 s — a running VM should not
# notice an apply — otherwise the numbers are recorded even with small loss.
# Runs after check-mtu.sh; never touches a real host; safe to re-run.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #356; the same addresses as ci/lab/README.md) ---
CT_ID=10100             # the test container, on node-2 (vpc.sh, #269)
CT_CROSS=10101          # the second container, on node-1 (mtu.sh, #355)
IP_CROSS=172.16.4.11    # its address: the cross-host ping target
EGRESS_IP=203.0.113.1   # "the internet" — 203.0.113.1/32 on the router netns lo (#270)
ZONE=labz               # the EVPN zone (vpc.sh)
TMP_VNET=labtmp         # the throwaway VNet each round creates and deletes
TMP_VNET_TAG=5099       # its VNI: outside the 1000..5095 window Nephos allocates from
ROUNDS=3
PING_INTERVAL=0.2       # the issue's traffic shape: ping -i 0.2 -w 120 <target>
PING_WINDOW=120
GAP_LIMIT_S=5           # a running VM should not notice an apply

SECONDS=0
failures=""

note_fail() { # note_fail <assertion number> <message>
  failures="$failures $1"
  log "ASSERTION $1 FAILED: $2"
}

fail() {
  log "ERROR: $*"
  exit 1
}

[ "$ROUNDS" -eq 3 ] || fail "ROUNDS must be 3 — the ping analysis hard-codes the three round windows"

# --- the SDN calls: the exact shapes vpc.sh and pve-client's sdn module use ---
vnet_exists() { lab_ssh 1 pvesh get "/cluster/sdn/vnets/$TMP_VNET" >/dev/null 2>&1; }

# Staged by 'pvesh create' (PUT /cluster/sdn/vnets); live only after an apply.
create_tmp_vnet() {
  lab_ssh 1 pvesh create /cluster/sdn/vnets \
    --vnet "$TMP_VNET" --zone "$ZONE" --tag "$TMP_VNET_TAG"
}

delete_tmp_vnet() {
  lab_ssh 1 pvesh delete "/cluster/sdn/vnets/$TMP_VNET"
}

# sdn_apply_timed — the cluster-wide apply: 'pvesh set /cluster/sdn' is the
# PUT /cluster/sdn PveClient::apply_sdn calls (AD-05). 'pvesh set' streams the
# task's log lines before printing the UPID (vpc.sh), so keep the whole output
# for the error message but act on the UPID line only; then poll the task like
# vpc.sh's wait_sdn_task, every second so the recorded time is within a second
# of the task's end. Prints "<start> <end> <upid>" — the apply's task time,
# start → end, in wall-clock seconds (from the API call to the observed end).
sdn_apply_timed() {
  local t0 t1 state upid node out deadline
  t0=$(date +%s)
  out="$(lab_ssh 1 pvesh set /cluster/sdn 2>&1)" || true
  upid="$(printf '%s\n' "$out" | grep '^UPID:' | tail -n 1 || true)"
  case "$upid" in
    UPID:*) ;;
    *) fail "no UPID in the response to 'pvesh set /cluster/sdn': $out" ;;
  esac
  node="${upid#UPID:}"
  node="${node%%:*}"
  deadline=$((SECONDS + 300))
  while :; do
    state="$(lab_ssh 1 pvesh get "/nodes/$node/tasks/$upid/status" --output-format json 2>/dev/null |
      perl -MJSON::PP -0777 -ne '
        my $t = eval { decode_json($_) };
        next unless $t;
        print(($t->{status} // ""), " ", ($t->{exitstatus} // ""), "\n");' 2>/dev/null)" || state=""
    if [ "${state%% *}" = "stopped" ]; then
      case "${state#stopped }" in
        OK | WARNINGS*)
          t1=$(date +%s)
          printf '%s %s %s\n' "$t0" "$t1" "$upid"
          return 0
          ;;
        *)
          log "ERROR: the SDN apply task ended with exit status '${state#stopped }'"
          lab_ssh 1 pvesh get "/nodes/$node/tasks/$upid" || true
          exit 1
          ;;
      esac
    fi
    if [ "$SECONDS" -gt "$deadline" ]; then
      log "ERROR: the SDN apply task did not finish within 300 s"
      lab_ssh 1 pvesh get "/nodes/$node/tasks/$upid" || true
      exit 1
    fi
    sleep 1
  done
}

# --- the running traffic: the issue's exact ping command, one line per arrival ---
# Every output line is prefixed with its arrival time (epoch seconds) so the
# analysis below can measure the gaps between replies; iputils ping line-buffers
# its stdout (checked locally by piping it), so lines arrive as they are printed.
start_ping() { # start_ping <target> <outfile>
  local target=$1 file=$2
  log "starting the background ping to $target (every ${PING_INTERVAL}s for ${PING_WINDOW}s)"
  lab_ssh 2 pct exec "$CT_ID" -- ping -i "$PING_INTERVAL" -w "$PING_WINDOW" "$target" \
    2>/dev/null |
    while IFS= read -r line; do
      printf '%s %s\n' "$(date +%s.%3N)" "$line"
    done >"$file"
}

# analyze_ping <file> — the numbers for one target. Prints:
#   REPLIES <n>                             replies found in the file
#   STATS <xmit> <recv> <maxgap> <tail>     ping's own totals; the longest gap
#                                           between any two replies; the seconds
#                                           silent after the last reply
#   ROUND <r> <lost> <gap>                  per round: pings lost and the
#                                           longest gap, attributed to the round
#                                           whose window contains the reply that
#                                           ended the gap (losses before the
#                                           first reply count into round 1,
#                                           after the last into round 3)
#   FILETIME <t>                            when the file's last line arrived
analyze_ping() {
  awk -v r1s="${W0[1]}" -v r1e="${W1[1]}" \
      -v r2s="${W0[2]}" -v r2e="${W1[2]}" \
      -v r3s="${W0[3]}" -v r3e="${W1[3]}" '
    BEGIN { recv = -1 }
    {
      t = $1 + 0
      lastt = t
      line = $0
      sub(/^[^ ]+ /, "", line) # strip the arrival-time prefix
      if (match(line, /icmp_seq=[0-9]+/)) {
        n++
        rt[n] = t
        rs[n] = substr(line, RSTART + 9, RLENGTH - 9) + 0
      } else if (line ~ /packets transmitted/) {
        split(line, p, /, /)
        xmit = p[1] + 0
        recv = p[2] + 0
      }
    }
    END {
      printf "REPLIES %d\n", n + 0
      if (n == 0) {
        print "STATS 0 -1 0 0"
        print "FILETIME 0"
        exit
      }
      ws[1] = r1s + 0; we[1] = r1e + 0
      ws[2] = r2s + 0; we[2] = r2e + 0
      ws[3] = r3s + 0; we[3] = r3e + 0
      lost[1] = rs[1] - 1
      lost[2] = 0
      lost[3] = 0
      gap[1] = 0
      gap[2] = 0
      gap[3] = 0
      maxgap = 0
      for (i = 2; i <= n; i++) {
        g = rt[i] - rt[i - 1]
        k = rs[i] - rs[i - 1] - 1
        if (k < 0) k = 0
        r = (rt[i] < ws[1]) ? 1 : (rt[i] <= we[1]) ? 1 : (rt[i] <= we[2]) ? 2 : 3
        lost[r] += k
        if (g > gap[r]) gap[r] = g
        if (g > maxgap) maxgap = g
      }
      if (xmit > rs[n]) lost[3] += xmit - rs[n]
      printf "STATS %d %d %.2f %.2f\n", xmit, recv, maxgap, lastt - rt[n]
      for (i = 1; i <= 3; i++) printf "ROUND %d %d %.2f\n", i, lost[i], gap[i]
      printf "FILETIME %.2f\n", lastt
    }
  ' "$1"
}

# --- 0. the state the measurement needs ---
log "measuring the SDN apply impact on the lab (CT $CT_ID pings $IP_CROSS and $EGRESS_IP every ${PING_INTERVAL}s)"

lab_ssh 1 pvesh get "/cluster/sdn/zones/$ZONE" >/dev/null 2>&1 ||
  fail "zone $ZONE does not exist — run ci/lab/vpc.sh first"
ct_running() { lab_ssh "$1" pct status "$2" 2>/dev/null | grep -q running; }
wait_for "container $CT_ID running on node-2" 120 ct_running 2 "$CT_ID" ||
  fail "container $CT_ID is not running on node-2 — run ci/lab/vpc.sh first"
wait_for "container $CT_CROSS running on node-1" 120 ct_running 1 "$CT_CROSS" ||
  fail "container $CT_CROSS is not running on node-1 — run ci/lab/mtu.sh first"

# Idempotent: clean up a leftover throwaway VNet from an interrupted run first
# (untimed), so the rounds always start from the same state and a re-run gives
# the same result.
if vnet_exists; then
  log "leftover vnet $TMP_VNET from an earlier run — deleting it and applying once (untimed cleanup)"
  delete_tmp_vnet
  sdn_apply_timed >/dev/null
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"; jobs -p 2>/dev/null | xargs -r kill 2>/dev/null || true' EXIT

# --- 1. the running traffic, in the background, for the whole measurement ---
start_ping "$IP_CROSS" "$work/ping-cross.txt" &
start_ping "$EGRESS_IP" "$work/ping-egress.txt" &
# A moment for the first replies before round 1: the ssh and pct exec startups
# take a couple of seconds, and the rounds should run against an established
# baseline (the paths themselves are warm from the MTU step).
sleep 3

# --- 2. three rounds: create -> apply -> delete -> apply, every apply timed ---
declare -a A1 A2 W0 W1
for round in $(seq 1 "$ROUNDS"); do
  vnet_exists && fail "round $round: vnet $TMP_VNET exists unexpectedly — the previous round did not delete it"
  log "round $round/$ROUNDS: creating the throwaway vnet $TMP_VNET (tag $TMP_VNET_TAG) in zone $ZONE"
  create_tmp_vnet
  log "round $round: applying the SDN — the create is staged, 'pvesh set /cluster/sdn' makes it live"
  # The apply runs in a command substitution: its exit 1 would only kill the
  # subshell and the read would then succeed empty — a failed apply recorded
  # as 0 s, the run passing falsely. Capture; on failure the function's own
  # error detail was captured too (log writes to stdout), so show it, then abort.
  apply_out="$(sdn_apply_timed)" || {
    if [ -n "$apply_out" ]; then printf '%s\n' "$apply_out"; fi
    fail "round $round: the SDN apply after the create failed — aborting; a failed apply must not be recorded as 0 s"
  }
  read -r s e u <<<"$apply_out"
  A1[round]=$((e - s))
  W0[round]=$s
  log "round $round: the apply after the create ran ${A1[round]}s (task $u)"
  log "round $round: deleting vnet $TMP_VNET and applying again"
  delete_tmp_vnet
  # As above: a failed apply must abort the run, not record 0 s.
  apply_out="$(sdn_apply_timed)" || {
    if [ -n "$apply_out" ]; then printf '%s\n' "$apply_out"; fi
    fail "round $round: the SDN apply after the delete failed — aborting; a failed apply must not be recorded as 0 s"
  }
  read -r s e u <<<"$apply_out"
  A2[round]=$((e - s))
  W1[round]=$e
  log "round $round: the apply after the delete ran ${A2[round]}s (task $u); the round ran ${W0[round]} to ${W1[round]}"
done

# --- 3. the pings finish on their own (-w); read their files ---
log "the rounds are done; waiting for the ${PING_WINDOW}s ping windows to close"
wait

T_NAMES=("$IP_CROSS" "$EGRESS_IP")
T_FILES=("$work/ping-cross.txt" "$work/ping-egress.txt")
declare -A LOST GAP XMIT RECV MAXG TAIL FILETIME REPLIES

for i in 0 1; do
  analysis="$(analyze_ping "${T_FILES[$i]}")"
  read -r _ xmit recv maxgap tail_ <<<"$(printf '%s\n' "$analysis" | grep '^STATS ' || true)" || true
  XMIT[$i]=${xmit:-0}
  RECV[$i]=${recv:--1}
  MAXG[$i]=${maxgap:-0}
  TAIL[$i]=${tail_:-0}
  read -r _ repl_ <<<"$(printf '%s\n' "$analysis" | grep '^REPLIES ' || true)" || true
  REPLIES[$i]=${repl_:-0}
  read -r _ ft_ <<<"$(printf '%s\n' "$analysis" | grep '^FILETIME ' || true)" || true
  FILETIME[$i]=${ft_:-0}
  for r in 1 2 3; do
    # The ROUND line has four fields (label, round, lost, gap) — read eats the
    # label and the round number it repeats, or the values land in the wrong
    # variables.
    read -r _ _r lost gap <<<"$(printf '%s\n' "$analysis" | grep "^ROUND $r " || true)" || true
    LOST[$i,$r]=${lost:--}
    GAP[$i,$r]=${gap:--}
  done
done

# --- 4. one table: round, apply seconds, lost pings, longest gap ---
log "=== the SDN apply measurement (a running VM should not notice an apply: no gap over ${GAP_LIMIT_S}s) ==="
{
  printf '%-6s %-14s %-9s %-6s %-15s\n' round target apply_s lost longest_gap_s
  for r in $(seq 1 "$ROUNDS"); do
    for i in 0 1; do
      printf '%-6s %-14s %-9s %-6s %-15s\n' \
        "$r" "${T_NAMES[$i]}" "${A1[$r]}+${A2[$r]}" "${LOST[$i,$r]}" "${GAP[$i,$r]}"
    done
  done
}

for i in 0 1; do
  if [ "${RECV[$i]}" -ge 0 ]; then
    # The ${VAR[$i]} form inside $(( )): a bare subscript (XMIT[i]) silently
    # evaluates to 0 for an associative array.
    log "target ${T_NAMES[$i]}: ${XMIT[$i]} transmitted, ${RECV[$i]} received ($(( ${XMIT[$i]} - ${RECV[$i]} )) lost), longest gap between replies ${MAXG[$i]} s, silent ${TAIL[$i]} s after the last reply"
  else
    log "target ${T_NAMES[$i]}: the ping file has no statistics line — the measurement is incomplete (assertion 1)"
  fi
done

# --- assertion 1: the measurement itself is sound — both ping files complete
# (ping's own statistics parsed, at least one reply each), and the last round
# ended while the pings were still running (otherwise the table would miss the
# later applies).
for i in 0 1; do
  if [ "${RECV[$i]}" -lt 0 ] || [ "${XMIT[$i]}" -le 0 ] || [ "${REPLIES[$i]}" -le 0 ]; then
    note_fail 1 "the ping file for ${T_NAMES[$i]} is incomplete (${REPLIES[$i]} replies, statistics missing) — the ssh stream or the container failed during the ${PING_WINDOW}s window"
  elif ! awk -v w="${W1[3]}" -v f="${FILETIME[$i]}" 'BEGIN { exit !(f - w >= 2) }'; then
    note_fail 1 "the last round ended at ${W1[3]} but the pings for ${T_NAMES[$i]} stopped at ${FILETIME[$i]} — raise PING_WINDOW (currently ${PING_WINDOW}s) so every apply runs against traffic"
  fi
done

# --- assertion 2: the issue's limit — a running VM should not notice an apply,
# so no longest gap between replies may exceed the limit. Small loss passes:
# the numbers are the point.
for i in 0 1; do
  if awk -v g="${MAXG[$i]}" -v l="$GAP_LIMIT_S" 'BEGIN { exit !(g > l) }'; then
    note_fail 2 "the longest gap between replies to ${T_NAMES[$i]} was ${MAXG[$i]} s — a running VM noticed the applies (limit ${GAP_LIMIT_S} s)"
  fi
done

# --- assertion 3: the loss stays small — a path that was down for most of the
# run would hide gaps behind its own silence, so it fails here instead of
# passing with a big hole in the numbers.
for i in 0 1; do
  if [ "${RECV[$i]}" -lt 0 ] || [ $(( ${RECV[$i]} * 2 )) -lt "${XMIT[$i]}" ]; then
    note_fail 3 "${T_NAMES[$i]} received ${RECV[$i]} of ${XMIT[$i]} packets — the path was down for most of the run; that is not small loss, investigate before trusting the table"
  fi
done

# The lab is left as it was found: no throwaway VNet, the last apply done.
if vnet_exists; then
  note_fail 1 "vnet $TMP_VNET still exists after the rounds — the lab was not left clean"
fi

if [ -n "$failures" ]; then
  log "RESULT: FAILED assertions:$failures (the table above still shows what was measured)"
  exit 1
fi
worst="$(awk -v a="${MAXG[0]}" -v b="${MAXG[1]}" 'BEGIN { printf "%.2f", (a > b) ? a : b }')"
log "RESULT: the SDN apply measurement passed — ${ROUNDS} rounds, $((ROUNDS * 2)) applies, worst gap between replies ${worst}s (limit ${GAP_LIMIT_S}s), total ${SECONDS}s"
