#!/usr/bin/env bash
# Deleting a project on the nested Proxmox leaves nothing behind (#796).
#
# Runs in the e2e-lab job after the Playwright step, against the running Nephos
# API, its Postgres and the single nested PVE node (the same SSH path as
# ci/pve). It makes its own project (so it is independent of the create-VM
# Playwright flow, whose project stays on the shared stack), gives it a
# Virtual Machine from the offered catalog image, waits until the VM is up, and
# records everything the project owns: its resources, the VMIDs behind them,
# their SDN zone and VNets, and its backup and image volumes. It then deletes
# the project through the API, waits for the delete to finish (the `projects`
# row goes), and asserts that nothing is left:
#
#   Postgres  no `projects`, `resources`, `image_releases`, `image_builds`,
#             `backups` row, and none of its VMIDs is still allocated;
#   PVE       no guest, pool member, SDN zone, VNet or subnet, security group,
#             IP set or storage volume (disk, cloud-init, backup, template)
#             that belongs to the project.
#
# "Belongs to the project" is judged two ways. Targeted: the IDs recorded from
# the database before the delete (VMIDs, `nephos-uid-<resource id>` tags, zone
# and VNet IDs, volume IDs, derived group names). Generic: any Nephos-owned
# object that appeared on PVE since a baseline taken just before the project
# was created and that no database row accounts for any more. The generic
# check catches an object the delete forgot even if the database lost track of
# it. Everything left is printed as a list, then the script exits non-zero.
#
# Environment (all optional when run in the e2e-lab job):
#   NEPHOS_API                    API base URL (default http://localhost:8080)
#   NEPHOS_BOOTSTRAP_PASSWORD     the bootstrap administrator's password; else
#   NEPHOS_SESSION                a session token for a signed-in administrator
#   NEPHOS_DB_URL                 psql connection (default the e2e-lab Postgres)
#   CHECK_VM_POWER                `running` (default) or `stopped`: the power
#                                 state the VM is created in and waited for
#   CHECK_UP_TIMEOUT_S            wait for the project's default network and the
#                                 VM (default 1500; a TCG guest boots slowly)
#   CHECK_DELETE_TIMEOUT_S        wait for the delete to finish (default 1500)
#   CHECK_SETTLE_TIMEOUT_S        how long PVE may take to show the last
#                                 removals after the row is gone (default 180)
# Never touches a real host: only the runner's localhost is involved.
set -euo pipefail
# shellcheck source=ci/lab/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

API="${NEPHOS_API:-http://localhost:8080}"
DB_URL="${NEPHOS_DB_URL:-postgres://postgres:postgres@localhost:5432/nephos}"
VM_POWER="${CHECK_VM_POWER:-running}"
UP_TIMEOUT_S="${CHECK_UP_TIMEOUT_S:-1500}"
DELETE_TIMEOUT_S="${CHECK_DELETE_TIMEOUT_S:-1500}"
SETTLE_TIMEOUT_S="${CHECK_SETTLE_TIMEOUT_S:-180}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
LEFTOVERS="$WORK/leftovers.txt"
SESSION=""
PROJECT_ID=""

fail() {
  log "ERROR: $*"
  exit 1
}

# --- helpers -----------------------------------------------------------------

db() { # db <sql> — one value per line, no headers; the e2e-lab Postgres
  PGPASSWORD="${PGPASSWORD:-postgres}" psql "$DB_URL" -X -At -v ON_ERROR_STOP=1 -c "$1"
}

# api <method> <path> [json body] — prints the body; fails on a non-2xx answer.
api() {
  local out="$WORK/api.out" code
  code=$(curl -s -o "$out" -w '%{http_code}' -X "$1" "$API$2" \
    -H "Cookie: __Host-nephos=$SESSION" -H 'Content-Type: application/json' \
    ${3:+-d "$3"})
  cat "$out"
  case "$code" in
    2??) ;;
    *)
      log "ERROR: $1 $2 answered $code: $(head -c 400 "$out")" >&2
      return 1
      ;;
  esac
}

pvj() { # pvj <pvesh path> — JSON from the nested PVE; a failed read is fatal,
  # because an empty answer would read as "nothing left"
  pve_ssh "pvesh get $1 --output-format json" ||
    fail "could not read $1 from the nested PVE"
}

sign_in() {
  if [ -n "${NEPHOS_BOOTSTRAP_PASSWORD:-}" ]; then
    local headers
    headers=$(curl -s -D - -o /dev/null -X POST "$API/api/auth/login" \
      -H 'Content-Type: application/json' \
      -d "{\"username\":\"admin\",\"password\":\"$NEPHOS_BOOTSTRAP_PASSWORD\"}" || true)
    # The cookie is `Secure`, which curl will not store over http, so the token
    # is replayed as an explicit Cookie header (as the e2e-lab image step does).
    SESSION=$(printf '%s\n' "$headers" | tr -d '\r' |
      sed -nE 's/^[Ss]et-[Cc]ookie: __Host-nephos=([^;]+).*/\1/p' | head -n1)
  fi
  if [ -z "$SESSION" ]; then
    SESSION="${NEPHOS_SESSION:-}"
  fi
  [ -n "$SESSION" ] || fail "no session: set NEPHOS_BOOTSTRAP_PASSWORD or NEPHOS_SESSION"
  api GET /api/projects >/dev/null || fail "the administrator session was refused"
}

# --- a snapshot of what Nephos owns on the nested PVE -------------------------
# One JSON document: guests, the pool's members, SDN zones/VNets/subnets,
# cluster firewall groups and IP sets, and the content of every storage.

pve_snapshot() { # pve_snapshot <output file>
  local out=$1 node pool content
  pool=$(db "select pool from proxmox_connections order by id limit 1")
  pool="${pool:-nephos}"
  node=$(pvj /nodes | jq -r '.[0].node')
  [ -n "$node" ] && [ "$node" != null ] || fail "the nested PVE lists no node"

  pvj '/cluster/resources --type vm' |
    jq '[.[] | {vmid, name, type, node, tags: (.tags // ""), pool: (.pool // "")}]' >"$WORK/s-guests.json"
  pvj "/pools/$pool" |
    jq '[(.members // [])[] | select(.vmid != null) | {vmid, type}]' >"$WORK/s-pool.json"
  pvj /cluster/sdn/zones | jq '[.[].zone]' >"$WORK/s-zones.json"
  pvj /cluster/sdn/vnets | jq '[.[].vnet]' >"$WORK/s-vnets.json"
  : >"$WORK/s-subnets.ndjson"
  # Lists go through arrays, not `while read`: ssh would swallow the loop's stdin.
  local vnet vnets storage storages
  mapfile -t vnets < <(jq -r '.[]' "$WORK/s-vnets.json")
  for vnet in "${vnets[@]}"; do
    [ -n "$vnet" ] || continue
    pvj "/cluster/sdn/vnets/$vnet/subnets" |
      jq -c --arg vnet "$vnet" '.[] | {vnet: $vnet, subnet: (.subnet // .cidr // .id // "?")}' \
        >>"$WORK/s-subnets.ndjson"
  done
  pvj /cluster/firewall/groups | jq '[.[].group]' >"$WORK/s-groups.json"
  pvj /cluster/firewall/ipset | jq '[.[].name]' >"$WORK/s-ipsets.json"

  # Storage content: an inactive or unreadable storage cannot hold a live
  # volume the API could see either, so it is skipped with a warning.
  : >"$WORK/s-volumes.ndjson"
  storages=$(pvj "/nodes/$node/storage" | jq -r '.[] | select((.active // 1) == 1 and (.enabled // 1) == 1) | .storage')
  mapfile -t storages <<<"$storages"
  for storage in "${storages[@]}"; do
    [ -n "$storage" ] || continue
    if content=$(pve_ssh "pvesh get /nodes/$node/storage/$storage/content --output-format json" 2>/dev/null); then
      printf '%s' "$content" |
        jq -c --arg storage "$storage" '.[] | {storage: $storage, volid, vmid: (.vmid // null), content: (.content // "")}' \
          >>"$WORK/s-volumes.ndjson"
    else
      log "WARNING: storage $storage has no readable content; skipped"
    fi
  done

  jq -n \
    --slurpfile guests "$WORK/s-guests.json" --slurpfile pool "$WORK/s-pool.json" \
    --slurpfile zones "$WORK/s-zones.json" --slurpfile vnets "$WORK/s-vnets.json" \
    --slurpfile groups "$WORK/s-groups.json" --slurpfile ipsets "$WORK/s-ipsets.json" \
    --slurpfile subnets "$WORK/s-subnets.ndjson" --slurpfile volumes "$WORK/s-volumes.ndjson" \
    '{guests: $guests[0], pool: $pool[0], zones: $zones[0], vnets: $vnets[0],
      groups: $groups[0], ipsets: $ipsets[0], subnets: $subnets, volumes: $volumes}' >"$out"
}

# --- what the database knows about the project --------------------------------

project_facts() { # project_facts <project id> — JSON of everything it owns
  local p=$1
  db "select json_build_object(
    'resources', coalesce((select json_agg(id) from resources where project_id = '$p'), '[]'::json),
    'builds', coalesce((select json_agg(b.id) from image_builds b
        join image_releases ir on ir.id = b.release_id where ir.project_id = '$p'), '[]'::json),
    'vmids', coalesce((select json_agg(distinct v) from (
        select v.vmid as v from virtual_machines v join resources r on r.id = v.id where r.project_id = '$p'
        union select g.ct_vmid from vpc_gateways g join resources r on r.id = g.id where r.project_id = '$p'
        union select g.stale_ct_vmid from vpc_gateways g join resources r on r.id = g.id where r.project_id = '$p'
        union select b.template_vmid from image_builds b
          join image_releases ir on ir.id = b.release_id where ir.project_id = '$p'
        union select b.vmid from backups b where b.project_id = '$p') x where v is not null), '[]'::json),
    'zones', coalesce((select json_agg(v.sdn_zone) from vpcs v
        join resources r on r.id = v.id where r.project_id = '$p'), '[]'::json),
    'vnets', coalesce((select json_agg(s.vnet_id) from subnets s
        join resources r on r.id = s.id where r.project_id = '$p'), '[]'::json),
    'volids', coalesce((select json_agg(x) from (
        select volid as x from backups where project_id = '$p'
        union select b.nas_volid from image_builds b
          join image_releases ir on ir.id = b.release_id where ir.project_id = '$p') y
        where x is not null), '[]'::json))"
}

# What the database still allocates, project-independent: the generic check
# treats an object the database still accounts for as someone else's.
db_known() { # db_known <output file>
  db "select json_build_object(
    'vmids', coalesce((select json_agg(vmid) from vmids), '[]'::json),
    'zones', coalesce((select json_agg(sdn_zone) from vpcs), '[]'::json),
    'vnets', coalesce((select json_agg(vnet_id) from subnets), '[]'::json))" >"$1"
}

# --- the assertions ------------------------------------------------------------

# pve_leftovers <baseline> <facts> <known> <now> — one line per leftover.
pve_leftovers() {
  local base=$1 facts=$2 known=$3 now=$4
  jq -r --slurpfile b "$base" --slurpfile f "$facts" --slurpfile k "$known" '
    ($f[0].vmids | map(tostring)) as $mine
    | ($f[0].resources) as $res
    | ($b[0].guests | map(.vmid | tostring)) as $base_vmids
    | ($k[0].vmids | map(tostring)) as $known_vmids
    | def owned_tag: ((. // "") | split(";") | index("nephos-managed")) != null;
      def project_tag($t): any($res[]; . as $r | ($t | split(";") | index("nephos-uid-" + $r)) != null);
      def new_unknown: (.vmid | tostring) as $v | ($v | IN($base_vmids[]) | not) and ($v | IN($known_vmids[]) | not);
    (.guests[]
      | select(((.vmid | tostring) | IN($mine[]))
               or project_tag(.tags)
               or ((.tags | owned_tag) and new_unknown))
      | "PVE guest \(.vmid) (\(.type), name \(.name // "?"), tags \(.tags), node \(.node))"),
    (.pool[]
      | select(((.vmid | tostring) | IN($mine[])) or new_unknown)
      | "PVE pool member \(.vmid) (\(.type))"),
    (.zones[]
      | select((. | IN($f[0].zones[])) or (startswith("nx") and (. | IN($b[0].zones[]) | not) and (. | IN($k[0].zones[]) | not)))
      | "PVE SDN zone \(.)"),
    (.vnets[]
      | select((. | IN($f[0].vnets[])) or (startswith("nx") and (. | IN($b[0].vnets[]) | not) and (. | IN($k[0].vnets[]) | not)))
      | "PVE SDN VNet \(.)"),
    (.subnets[]
      | select(.vnet | IN($f[0].vnets[]))
      | "PVE SDN subnet \(.subnet) on VNet \(.vnet)"),
    ($res | map("ng" + (gsub("-"; "") | .[-16:]))) as $groups
    | (.groups[]
      | select((. | IN($groups[])) or (startswith("ng") and (. | IN($b[0].groups[]) | not)))
      | "PVE security group \(.)"),
    (.ipsets[]
      | select(startswith("nx") and (. | IN($b[0].ipsets[]) | not))
      | "PVE IP set \(.)"),
    (.volumes[]
      | . as $v
      | select(((.vmid // -1) | tostring | IN($mine[]))
               or (.volid | IN($f[0].volids[]))
               or any($res[]; . as $r | $v.volid | contains($r))
               or (.vmid != null and ((.vmid | tostring) | IN($known_vmids[]) | not)
                   and (.volid | IN($b[0].volumes[].volid) | not)))
      | "PVE volume \(.volid) (\(.content), vmid \(.vmid // "-"))")
  ' "$now" 2>&1
}

# db_leftovers <project id> <facts> — one line per row that should be gone.
db_leftovers() {
  local p=$1 facts=$2 resources builds vmids
  # The quote character goes in through --arg: a literal ' inside the single-
  # quoted jq program below would end the bash string and mangle the program
  # (run 50502575027: the IN list came out as "+ . + , + . +").
  resources=$(jq -r --arg q "'" '(.resources // []) | map($q + . + $q) | join(",")' "$facts")
  builds=$(jq -r --arg q "'" '(.builds // []) | map($q + . + $q) | join(",")' "$facts")
  vmids=$(jq -r '.vmids | join(",")' "$facts")
  q() { # q <label> <count sql>
    local n
    n=$(db "$2")
    [ "$n" = 0 ] || printf 'DB %s: %s row(s)\n' "$1" "$n"
  }
  q "projects row $p" "select count(*) from projects where id = '$p'"
  q "resources of the project" "select count(*) from resources where project_id = '$p'"
  q "image_releases of the project" "select count(*) from image_releases where project_id = '$p'"
  q "backups of the project" "select count(*) from backups where project_id = '$p'"
  if [ -n "$resources" ]; then
    q "resources by recorded id" "select count(*) from resources where id in ($resources)"
    q "virtual_machines by recorded id" "select count(*) from virtual_machines where id in ($resources)"
    q "backups of the project's VMs" "select count(*) from backups where vm_id in ($resources)"
  fi
  if [ -n "$builds" ]; then
    q "image_builds of the project" "select count(*) from image_builds where id in ($builds)"
  fi
  q "image_builds without a release" "select count(*) from image_builds b where not exists (select 1 from image_releases r where r.id = b.release_id)"
  if [ -n "$vmids" ]; then
    q "vmids still allocated ($vmids)" "select count(*) from vmids where vmid in ($vmids)"
  fi
}

check_once() { # check_once <baseline> <project id> <facts> -> LEFTOVERS
  local base=$1 p=$2 facts=$3
  pve_snapshot "$WORK/now.json"
  db_known "$WORK/known.json"
  {
    db_leftovers "$p" "$facts"
    pve_leftovers "$base" "$facts" "$WORK/known.json" "$WORK/now.json"
  } >"$LEFTOVERS"
  [ ! -s "$LEFTOVERS" ]
}

# --- the flow --------------------------------------------------------------------

log "signing in"
sign_in

log "baseline: reading what Nephos owns on the nested PVE"
pve_snapshot "$WORK/baseline.json"

PROJECT_NAME="e2e-del-$(date +%s)"
log "creating project $PROJECT_NAME"
PROJECT_ID=$(api POST /api/projects "{\"name\":\"$PROJECT_NAME\"}" | jq -r '.id // empty') ||
  fail "could not create the project"
[[ "$PROJECT_ID" =~ ^[0-9a-f-]{36}$ ]] || fail "the project id is not a UUID: '$PROJECT_ID'"

# The default VPC and subnet are created by jobs after the project row.
SUBNET_ID=""
NETWORK_ERROR=""
subnet_ready() {
  # wait_for hides this function's output, so a failed network is recorded here
  # and reported after the wait ends (fail fast, not after the whole timeout).
  NETWORK_ERROR=$(db "select kind || ' ' || name || ': ' || coalesce(error_reason, '') from resources
                      where project_id = '$PROJECT_ID' and kind in ('vpc', 'subnet') and phase = 'error' limit 1")
  [ -z "$NETWORK_ERROR" ] || return 0
  SUBNET_ID=$(api GET "/api/projects/$PROJECT_ID/subnets" |
    jq -r '[.[] | select(.phase == "ready")][0].id // empty') || return 1
  [ -n "$SUBNET_ID" ]
}
wait_for "the project's default subnet" "$UP_TIMEOUT_S" subnet_ready ||
  fail "the default subnet never became ready (project $PROJECT_ID)"
[ -z "$NETWORK_ERROR" ] || fail "the project's default network failed: $NETWORK_ERROR"

# The image: the newest full/basic build of an offered release (the lab built
# one in the "Bootable image" steps), the way the Create VM page resolves
# `latest`.
FAMILIES=$(api GET /api/images/families)
BUILD_ID=$(printf '%s' "$FAMILIES" | jq -r '[.[] | select(.offered == true)] | sort_by(.is_default // false) | reverse | .[].id' |
  while IFS= read -r release; do
    id=$(api GET /api/images/builds | jq -r --arg r "$release" \
      '[.[] | select(.release_id == $r and (.test_result == "full" or .test_result == "basic"))] | sort_by(.pulled_at) | reverse | .[0].id // empty')
    if [ -n "$id" ]; then
      echo "$id $release"
      break
    fi
  done)
[ -n "$BUILD_ID" ] || fail "the catalog offers no tested image build"
RELEASE_ID=${BUILD_ID#* }
BUILD_ID=${BUILD_ID% *}
# The spec needs the login user; the Create VM page pre-fills the release's.
LOGIN_USER=$(printf '%s' "$FAMILIES" | jq -r --arg r "$RELEASE_ID" '.[] | select(.id == $r) | .login_user // empty')
LOGIN_USER="${LOGIN_USER:-debian}"
CLASS_ID=$(api GET /api/storage-classes | jq -r 'sort_by(.is_default) | reverse | .[0].id // empty')
[ -n "$CLASS_ID" ] || fail "there is no storage class"
# The smallest shape that boots: the Playwright flow's default-sized Virtual
# Machine (4 vCPU / 8192 MiB) is still running when this script runs (the spec
# has no teardown) and the lab host is seeded for exactly one of those, so a
# second default-sized one finds no vCPU or memory room (run 50500649260).
VCPU=1
MEMORY_MIB=512

# A throw-away key pair: the VM needs a login key; nobody logs in.
ssh-keygen -q -t ed25519 -N '' -C 'lab-delete-check' -f "$WORK/key" >/dev/null
# An 8 GiB disk, not the form default of 20: the lab's seeded fixtures storage
# is 32 GiB and the Playwright create-VM flow's VM already took 20 of it, so a
# second default-sized VM would find "no host has room". The size is irrelevant
# here — the check is that deleting the project leaves nothing behind.
BODY=$(jq -n --arg build "$BUILD_ID" --arg subnet "$SUBNET_ID" --arg class "$CLASS_ID" \
  --arg power "$VM_POWER" --arg login "$LOGIN_USER" --argjson vcpu "$VCPU" --argjson mem "$MEMORY_MIB" \
  --rawfile key "$WORK/key.pub" \
  '{name: "del-vm", spec: {image_build_id: $build, subnet_id: $subnet,
    boot_storage_class_id: $class, login_user: $login, vcpu: $vcpu, memory_mib: $mem, boot_disk_gib: 8,
    desired_power: $power, ssh_public_keys: [$key | rtrimstr("\n")]}}')
log "creating a Virtual Machine in $PROJECT_ID (power $VM_POWER)"
VM_ID=$(api POST "/api/projects/$PROJECT_ID/vm" "$BODY" | jq -r '.resource_id // empty') ||
  fail "could not create the Virtual Machine"
[ -n "$VM_ID" ] || fail "the VM create answered no resource id"

VM_FAILED=""
vm_up() {
  # wait_for hides this function's output, so a failed VM is recorded here and
  # reported after the wait ends.
  local row
  row=$(db "select r.phase || ' ' || v.power_state || ' ' || coalesce(r.error_reason, '') from resources r
            join virtual_machines v on v.id = r.id where r.id = '$VM_ID'")
  case "$row" in
    "error "* | *" error "*)
      VM_FAILED="$row"
      return 0
      ;;
  esac
  case "$VM_POWER" in
    running) [[ "$row" == "ready running"* ]] ;;
    *) [[ "$row" == "ready stopped"* ]] ;;
  esac
}
wait_for "the Virtual Machine ($VM_POWER)" "$UP_TIMEOUT_S" vm_up ||
  fail "the Virtual Machine never became $VM_POWER (project $PROJECT_ID)"
[ -z "$VM_FAILED" ] || fail "the Virtual Machine failed: $VM_FAILED (project $PROJECT_ID)"

log "recording what the project owns"
project_facts "$PROJECT_ID" >"$WORK/facts.json"
jq . "$WORK/facts.json"
[ "$(jq '.vmids | length' "$WORK/facts.json")" -ge 1 ] ||
  fail "the database records no VMID for the project's VM"
# The test only means something if the project's objects are on PVE now.
pve_snapshot "$WORK/before-delete.json"
db_known "$WORK/known.json"
pve_leftovers "$WORK/baseline.json" "$WORK/facts.json" "$WORK/known.json" "$WORK/before-delete.json" >"$WORK/present.txt" ||
  true
if ! grep -q '^PVE guest ' "$WORK/present.txt"; then
  fail "before the delete, PVE shows no guest for the project: the check would pass for nothing"
fi
log "before the delete, PVE holds for the project:"
cat "$WORK/present.txt"

log "deleting project $PROJECT_ID"
api DELETE "/api/projects/$PROJECT_ID" >/dev/null || fail "the project delete was refused"

project_gone() { [ "$(db "select count(*) from projects where id = '$PROJECT_ID'")" = 0 ]; }
if ! wait_for "the project delete to finish" "$DELETE_TIMEOUT_S" project_gone; then
  log "the projects row is still there; what remains:"
  db "select id, name, deleting_at from projects where id = '$PROJECT_ID'" || true
  db "select kind, name, phase, error_reason from resources where project_id = '$PROJECT_ID' order by created_at" || true
  fail "the project delete did not finish in $DELETE_TIMEOUT_S s"
fi

# The API must agree the project is gone.
status=$(curl -s -o /dev/null -w '%{http_code}' "$API/api/projects/$PROJECT_ID" \
  -H "Cookie: __Host-nephos=$SESSION")
[ "$status" = 404 ] || printf 'API: GET /api/projects/%s answered %s, not 404\n' "$PROJECT_ID" "$status" >>"$WORK/api-leftover.txt"

# PVE may take a moment to show the last removals (an SDN apply, a volume
# delete task), so look again for a while before calling anything a leftover.
deadline=$((SECONDS + SETTLE_TIMEOUT_S))
until check_once "$WORK/baseline.json" "$PROJECT_ID" "$WORK/facts.json"; do
  if [ "$SECONDS" -gt "$deadline" ]; then
    break
  fi
  log "still found $(wc -l <"$LEFTOVERS") leftover(s); looking again in 10 s"
  sleep 10
done

[ ! -s "$WORK/api-leftover.txt" ] || cat "$WORK/api-leftover.txt" >>"$LEFTOVERS"
if [ -s "$LEFTOVERS" ]; then
  log "ERROR: deleting project $PROJECT_ID ($PROJECT_NAME) left $(wc -l <"$LEFTOVERS") thing(s) behind:"
  sed 's/^/  - /' "$LEFTOVERS"
  exit 1
fi
log "OK: project $PROJECT_NAME is gone from the database and from the nested PVE; nothing is left"
