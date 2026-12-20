<!-- Guide to external connections, Virtual Machine adoption, drift and provisioning statistics for administrators. -->
# Connections and adoptions

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Connections

Open **Administration → Connections** (`/admin/connections`).

### Cloudflare

1. Choose **Add Cloudflare connection**. Enter a **Name**, **Account ID**
    and **API token**, then choose **Create connection**. Nephos verifies the
    token with Cloudflare and fetches the zones it can see for that account.
    Creation requires at least one visible zone. Nephos stores the token
    encrypted and the API never returns it.

    **Expected result.** The connection shows its account ID and zones.

2. In **Zones**, choose **Set default** beside the zone you want projects to
    use when they have no explicit zone limits.

    **Expected result.** The chosen zone shows **(Default)**. It replaces any
    previous global default.

3. After changing which zones the token can see, choose **Sync zones** on the
    connection. Nephos adds newly visible zones, updates zone names and removes
    zones the token no longer sees, keeping any zone a published route still uses.

    **Expected result.** The connection shows the refreshed zone list.

### Tailscale

1. Choose **Add Tailscale connection**. Enter a **Name**, **Tailnet**,
    **OAuth client ID** and **OAuth client secret**. Set **Device tag** if
    you need a different tag from the default. Enter a **Project ID (optional)**
    to scope the connection to a project, or leave it blank to make it the
    global fallback for projects without their own connection.
2. Choose **Create connection**. Nephos verifies the OAuth client with
    Tailscale and stores the secret encrypted. The API never returns the secret.

    **Expected result.** The connection shows its tailnet, device tag and
    project or **Global** scope.

### Remove a connection

Choose **Delete** on the connection and follow the **Delete connection**
dialog. Nephos refuses to delete a Cloudflare connection with published routes
or a Tailscale connection that nodes still use.

## Adoptions

Nephos's normal Virtual Machine operations require the Nephos pool, the Nephos
management tag and a Proxmox ID in the Nephos range. Those guards keep other
Virtual Machines outside Nephos's control (ISO-01). Adoption (UC-19) is the
explicit exception an administrator initiates by moving the original into the
Nephos pool. Candidate discovery only reads the configuration and status of
machines in that pool. Nephos stops and deletes the original only after you
confirm adoption.

1. In Proxmox, move the original into the Nephos pool. Open **Administration →
    Virtual Machine adoption** (`/admin/adoptions`). **Original Virtual Machine**
    lists machines in the pool without the Nephos management tag. Each entry
    shows the name, node, Proxmox ID and power status.
2. Select the original, choose a **Project** and a ready **Subnet**, and check
    the **Virtual Machine name**. Choose **Start adoption** and follow **Adoption
    progress**.

    **Expected result.** Nephos prepares a stopped full clone with a new Proxmox
    ID in the Nephos range. The clone keeps the guest's disk data and supported
    devices. Preparation refuses unsupported hardware such as USB passthrough
    or disks it cannot verify. Nephos moves the copy's primary network interface
    to the selected network and reserves a new address from the subnet. The copy
    starts with its network links down. Check that the guest uses DHCP before
    connecting it, and update any DNS records, firewall rules and clients that
    use the old address.

3. Wait for preparation to succeed and review the copy. Choose **Confirm
    adoption**, then **Stop and delete original** to proceed. Nephos verifies the
    original's identity and adds its management tag to the copy. It stops and
    deletes the original in Proxmox, then makes the copy available in the project
    after verifying that deletion succeeded.

    **Expected result.** The confirmation operation succeeds and the project
    lists the adopted Virtual Machine.

To cancel before confirmation, choose **Roll back**. Nephos waits for any
in-progress clone and removes the verified copy if it exists. After cleanup,
Nephos releases the reserved Proxmox ID and address. The original stays in
Proxmox. When confirmation or rollback succeeds, choose **Start another
adoption** to return to the candidate list.

If the guest already runs Tailscale, its identity stays on the cloned disks.
Automatic enrollment or creation of a new Nephos link to that device is **not
available yet** through adoption.

## Drift

Open `/admin/drift` as an administrator. **Drift** shows **Findings** and
**Repairs** from the audit log, newest first, with up to 100 of each. The report
is read-only.

- **Findings** shows `missing`, `extra` or `changed` resources. The table shows
  the Proxmox ID, resource, Proxmox name, node, project ID and recorded time
  where available. For SDN zones, **Differing fields** lists the configuration
  keys that differ.
- **Repairs** shows the recorded repair action alongside the finding kind,
  Virtual Machine, Proxmox ID and name, project ID and recorded time. An audit
  entry records a repair decision. Automatic drift repairs in Proxmox are
  **not available yet**.

## Provisioning statistics

Open **Administration → Provisioning statistics** (`/admin/provisioning`). The
table groups successful Virtual Machine creates that finished in the last 30
days by **Image build**, **Host** and **Step**. Each row shows how many runs
completed that step successfully, plus the median and 95th-percentile step
durations in seconds.

Choose **Download CSV** for `provisioning-stats.csv`. The file covers the same
30-day window and includes `image`, `host`, `step`, `runs`, `median_seconds`
and `p95_seconds`.

## Related guides

- [Public access](public-access.md) covers publishing endpoints and Tailscale enrollment.
- [Networking concepts](../concepts/networking.md) explains VPCs and subnets.
- [Administration](administration.md) covers the other administrator controls.
