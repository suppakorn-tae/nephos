# nephos-proto

Wire types between the panel and `nephos-node`, the host agent on each Proxmox
host (**AD-03**). This crate is the one owner of the agent protocol: the panel
encodes these types, the agent decodes them, and both compile against the same
definitions instead of re-implementing a JSON shape twice.

**Hotspot.** A change here is a contract change. Read
[Changing the protocol](#changing-the-protocol) before editing.

**No I/O**: no database, network, Proxmox or filesystem access. The types are
plain `serde` structs and enums with `Clone`, `Debug`, `PartialEq`, `Eq`. The only
dependencies are `serde`, `serde_json` (the wire format is JSON: `decode` and
`peek_protocol_version` need it), `thiserror` and `nephos-core` (for `ResourceId`).

## What travels

| Message | Direction | Meaning |
|---|---|---|
| `EnrolmentRequest` | agent → panel | single-use, 15-minute token (`agent_enrolment_tokens`), hostname, node name, agent version, PEM certificate signing request (`Debug` redacts the token) |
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

## Receiving a message

Decode through `decode`, not by hand: rules 1 and 4 need the version *before* the
message, and a body that fails to decode cannot tell you why. `decode` peeks the
envelope, refuses a different major, decodes, and returns the `MessageRejected`
to answer with on failure. Use `peek_protocol_version` only when you want the
version for your own decoder or for logging.

```rust
let config: DesiredHostConfig = match nephos_proto::decode(body, PROTOCOL_VERSION) {
    Ok(config) => config,
    Err(rejected) => return respond_4xx(rejected), // RejectReason says what to do
};
config.check_supported_by(PROTOCOL_VERSION)?; // rule 3: decode != permission to act
config.validate()?;
```

`AgentReport::check_supported_by` is the panel-side counterpart: it returns the
`Compatibility`, so the panel can tell whether it is seeing a newer agent's
report (which is fine — it uses the parts it knows).

## Protocol version and the compatibility rule

`PROTOCOL_VERSION` is what this build implements — currently **1.2**.
`ProtocolVersion` is a `major.minor` pair, and **every message carries
`protocol_version`** in the same envelope shape (`{"major": 1, "minor": 0}`) in
every version. That fixed envelope is what makes rule 1 and rule 4 possible.

1. **`major` must match.** A different major names an incompatible generation and
   is never interpreted. The receiver answers `MessageRejected` with
   `RejectReason::UnknownMajor`: the panel does this for a report, the agent for a
   config. Bump the major for anything a receiver cannot ignore — a field's
   meaning changes, a field becomes required, a value's type changes.
2. **A `minor` bump may only change what a receiver can degrade safely**, because
   decoding is all-or-nothing: serde fails the whole body on one value it does not
   know. What is safe:
   - **new optional fields** — older receivers ignore them;
   - **new values of the report-side enums** — `ApplyOutcome`, `Severity`,
     `ConfigSection`, `VrrpState` and `RejectReason` each carry an `#[serde(other)]
     Unknown` fallback, so a newer-minor report still decodes and its known facts
     (applied version, ARP results, gateway health) survive.
   What is **not** safe: **anything a receiver must act on**, in particular a new
   `NatRule` kind. An agent cannot apply a rule it does not understand, and
   dropping it silently would be worse, so such a config fails to decode and is
   refused with `RejectReason::UnsupportedMinor` (rule 4) instead of being
   half-applied. Adding one needs the roll-out order below, like a major bump.
3. **A receiver only acts on what it implements.** An agent must not apply a
   `DesiredHostConfig` written in a newer minor than it implements: it keeps the
   previous config and reports `outcome: rejected`, `refused_version: <config
   version>` and a `protocol`-section error naming both versions — never a guess
   at what a new field means. `DesiredHostConfig::check_supported_by` is that
   check; call it right after decoding and before touching the host. A report is a
   fact, not a request, so the panel **does** accept a newer-minor report and uses
   the parts it knows.
4. **Nothing is guessed.** A body this build cannot decode is refused, never
   half-applied: `RejectReason::UnsupportedMinor` when it claims a newer minor
   (most likely a value added since this build), `RejectReason::Malformed`
   otherwise. A body with no readable version envelope cannot be classified and is
   always `Malformed`, with `ProtocolVersion::UNKNOWN` (0.0) as the received
   version. A **missing required field is always a decode error** — never read as
   "empty", or an absent section would silently mean "delete everything".

Practical consequences:

- `Unknown` enum variants are **receive-only**: they are what a newer peer's
  value decodes to, and a conforming sender never writes them. Treat an unknown
  value as "something newer" and keep the rest of the message.
- `MessageRejected` is for "I cannot interpret this". "I understood it but will
  not apply it" is an `AgentReport` with `outcome: rejected`, because the panel
  needs the per-section facts together with the refusal.

## Rolling out a version

Running VMs are safe across a version change (NFR-01: nothing they need goes
through the panel), but not every change is order-free:

- **Report-side change** (new report fields or new report enum values): deploy the
  **panel first**. It accepts a newer-minor report and uses the old fields it
  understands.
- **Config-side change** (a new optional config field): deploy the **agents
  first**. Until they are upgraded, an old agent refuses the newer-minor config and
  keeps its last applied revision — nothing breaks, but the change does not land.
  So the panel must keep writing the old minor until the agents are upgraded; a
  panel that starts writing a new minor too early stalls them.
- **A new `NatRule` kind, or a major bump**: both ends together. The panel must
  not send a config to an agent whose major it no longer speaks, and an old agent
  must not be expected to approximate a rule shape it does not know.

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
`EnrolmentRequest::validate`, `EnrolmentResponse::validate`,
`MessageRejected::validate`) check the invariants the docs state — non-empty
identifiers, VRRP ids in range and unique per interface, reservations unique,
`/24` subnets, an absolute `https` panel URL — so a bad config fails at the
sender. They are not a policy engine and never decide what should be in the
config.

## Behaviour the agent derives, not wire fields

These are stated in the docs but are agent behaviour or fixed policy, so they are
deliberately not on the wire (they are called out here so #30–#32 do not have to
guess):

- **dnsmasq lease time is 7 days** (AD-06) and there is no dynamic range: it is a
  fixed policy value, so `GatewayConfig` carries the reservations, DNS domain and
  MTU option 26 only. Change the docs before changing the agent constant.
- **`vpc_guard`** — drop private ranges except the pseudo-public pool (NET-04) —
  and **hairpin** — traffic from inside a VPC is rewritten on the exit node
  (IP-07) — are derived: the VPC range is panel configuration, and hairpin applies
  to *every* 1:1 mapping, so neither is a per-rule switch.
- **The ARP probe schedule** (IP-06) is carried as `ArpProbeTarget.interval_seconds`
  because issue #29 asks for intervals on the wire; how often to retry and when
  to give up stays agent policy.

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

1. Decide the bump. Optional field or a report-side enum value → **minor**.
   Anything a receiver must act on, or a required/renamed field → **major**.
   Renaming a field is a major bump even when it is an `Option`: an old receiver
   silently reads the missing key as `None` and would lose the value.
2. Update the types and `PROTOCOL_VERSION`.
3. Update the pinned JSON in `tests/wire_format.rs` — that test *is* the wire
   contract; a diff there is the contract change, so say so in the PR.
4. Add a round-trip/forward-compat case for the new behaviour.
5. State in the PR what contract changed and who is affected (`nephos-node`, the
   panel's agent endpoints, and the tests in dependent crates).

## Tests

No JSON-Schema generator is a workspace dependency, so the schema is pinned by
tests instead:

- the exact JSON of every message (`tests/wire_format.rs`) — field names, order
  and value shapes are the contract;
- the exact wire value of **every** enum variant, including the receive-only
  `Unknown` ones and both `NatRule` tags;
- a round trip of every message through `serde_json`;
- unknown fields are ignored (rules 2), including fields nested in a rule and in
  a gateway;
- a newer-minor report with unknown enum values decodes, keeps its known facts,
  and is accepted by the panel; a newer-minor config decodes but is refused for
  apply;
- from raw bytes: a different major, a missing/wrong version envelope, an unknown
  `NatRule` kind and a missing required field are refused with the reason the
  rule prescribes;
- validation unit tests next to the types, including the redacting `Debug` of the
  enrolment token and the panel URL shape check.
