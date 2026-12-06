# nephos-proto

Wire types between the panel and `nephos-node`, the host agent on each Proxmox
host (**AD-03**). This crate is the one owner of the agent protocol: the panel
encodes these types, the agent decodes them, and both compile against the same
definitions instead of re-implementing a JSON shape twice.

**Hotspot.** A change here is a contract change. Read
[Changing the protocol](#changing-the-protocol) before editing.

**No I/O**: no database, network, Proxmox or filesystem access. The types are
plain `serde` structs and enums with `Clone`, `Debug`, `PartialEq`, `Eq`.

## What travels

| Message | Direction | Meaning |
|---|---|---|
| `EnrolmentRequest` | agent → panel | single-use, 15-minute token (`agent_enrolment_tokens`), hostname, node name, agent version, PEM certificate signing request |
| `EnrolmentResponse` | panel → agent | client certificate signed by the panel CA, CA bundle to trust, panel URL |
| `DesiredHostConfig` | panel → agent | the complete desired state for one host: NAT rules, VRF egress routes, keepalived instances, gateway configs, ARP probe targets |
| `AgentReport` | agent → panel | applied config version, per-section errors/warnings, keepalived state, ARP-probe results, gateway health |
| `MessageRejected` | either way | "I will not interpret this", with the reason and both protocol versions |

Each message is the body of one HTTPS request or response. The transport, the
mutual-TLS identity and the CA machinery are not in this crate.

A `DesiredHostConfig` is **complete for the host**, not a delta: a section that is
empty means "nothing of this kind", so applying the same config twice gives the
same result (ARC-03) and removing a rule is the next config version. The agent
turns the config into commands itself (scope: desired state only, never
arbitrary commands).

Both exit nodes receive the same NAT and keepalived content in their configs;
only the VRRP master holds the addresses, so a takeover is keepalived moving
them (AD-03). The difference between the two hosts is `exit_priority`, which
arrives as `KeepalivedInstance.priority`.

## Protocol version and the compatibility rule

`PROTOCOL_VERSION` is what this build implements — currently **1.0**.
`ProtocolVersion` is a `major.minor` pair, and **every message carries
`protocol_version`**, so both ends can decide before reading anything else.

1. **`major` must match.** A different major names an incompatible generation
   and is never interpreted. The receiver answers `MessageRejected` with
   `RejectReason::UnknownMajor`: the panel does this for a report, the agent for a
   config. Bump the major only for a change a receiver cannot ignore — a field's
   meaning changes, a field becomes required, a value type changes.
2. **A newer `minor` is accepted, not rejected.** A minor bump may only add
   optional fields, new values of an existing enum, or new optional sections; it
   never changes what an existing field means. Receivers ignore fields they do not
   know, so a message from a newer peer still decodes. That is what makes rolling
   upgrades safe: running VMs never wait for the panel and the agent (NFR-01).
3. **A receiver only acts on what it implements.** An agent must not apply a
   `DesiredHostConfig` written in a newer minor than it implements. It keeps the
   previous config, and reports `outcome: rejected`,
   `refused_version: <config version>` and a `protocol`-section error naming both
   versions — never a guess at what a new field means. Call
   `DesiredHostConfig::check_supported_by` right after decoding, before touching
   the host. A report is a fact, not a request, so the panel accepts a
   newer-minor report and ignores the parts it does not know.
4. **Nothing is guessed.** A body this build cannot decode is refused, never
   half-applied: `RejectReason::UnsupportedMinor` when it claims a newer minor
   (most likely an enum value added since this build), `RejectReason::Malformed`
   otherwise. `classify_decode_failure` implements this decision. Read
   `protocol_version` from the raw JSON first, then decode, so a decode failure
   can still be answered with the right reason. A **missing required field is
   always a decode error** — never read as "empty", or an absent section would
   silently mean "delete everything".

Practical consequences:

- a **minor** bump needs no coordination — deploy the panel first or the agent
  first, both orders are safe;
- a **major** bump needs both ends upgraded together, and the panel should stop
  handing config to an agent whose major it no longer speaks instead of letting
  it refuse forever;
- the `MessageRejected` type is for "I cannot interpret this". "I understood it
  but will not apply it" is an `AgentReport` with `outcome: rejected`, because the
  panel needs the per-section facts together with the refusal.

## Units and optionality

- Addresses and prefixes are `std::net` types, so nothing has to re-parse a
  string; IPv4 is used where the data plane is IPv4 only (VPC subnets are always
  `/24`, NET-02), `IpAddr` where the egress network may be dual stack.
- VRF routing-table ids are the VPC's `vpcs.vrf_vni` (1–16777215, NET-01).
- MTUs are bytes: `VPC_MTU` is 1450 (AD-12), checked against `MTU_MIN`/`MTU_MAX`.
- Intervals are seconds; config versions are monotonic `u64`s from
  `hosts.config_version` / `vpc_gateways.config_version`.
- A field that is not always meaningful is `Option<…>` and documented on the
  field; a section is a `Vec` that is complete for the host.

Validation helpers (`DesiredHostConfig::validate`, `AgentReport::validate`,
`EnrolmentRequest::validate`, `MessageRejected::validate`) check the invariants
the docs state — non-empty identifiers, VRRP ids in range and unique per
interface, reservations unique, `/24` subnets — so a bad config fails at the
sender. They are not a policy engine and never decide what should be in the
config.

## Deliberately not here yet

- The panel CA, certificate issuance and mutual-TLS transport (later issues). The
  enrolment messages carry PEM strings only; the private key never crosses the
  wire — the agent sends a CSR.
- Tunnel and tailscale configuration for the gateway container: phase 2. Phase 1
  gateways need DHCP reservations, DNS and MTU 1450, so `GatewayConfig` is exactly
  that; adding fields later is a minor bump.
- Any firewall rule types: the VPC firewall is applied through the Proxmox API
  (FW-03), not by the agent.

## Changing the protocol

1. Decide the bump: additive → **minor**; anything a receiver cannot ignore →
   **major**.
2. Update the types and `PROTOCOL_VERSION`.
3. Update the pinned JSON in `tests/wire_format.rs` — that test *is* the wire
   contract; a diff there is the contract change, so say so in the PR.
4. Add a round-trip/forward-compat case if the change is about compatibility.
5. State in the PR what contract changed and who is affected (`nephos-node`, the
   panel's agent endpoints, and the tests in dependent crates).

## Tests

No JSON-Schema generator is a workspace dependency, so the schema is pinned by
tests instead:

- the exact JSON of every message (`tests/wire_format.rs`) — field names, order
  and value shapes are the contract;
- a round trip of every message through `serde_json`;
- unknown fields are ignored (rules 2 and 3, including fields nested in a rule
  and in a gateway);
- a newer minor decodes but is refused for apply, and a newer-minor report is
  accepted;
- a different major, an unknown rule kind and a missing required field are
  refused, with the reason the rule prescribes.