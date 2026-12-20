<!-- Point users and operators to the first checks for common Nephos problems. -->
# Troubleshooting

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Create Virtual Machine fails

On the machine detail page, read the failure reason (`error_message`) and **What to do next** (`error_hint`) if shown.
Check that the form offers an image build and a subnet, and that the chosen shape fits the project quota.
See [Your first Virtual Machine](../user/quickstart.md) for setup and the [API guide](api.md#resources-and-operations) for operation errors.

## Console won't connect or keeps disconnecting

Choose **Reconnect**. Check that the machine is running and you have project write access.
Use **Serial** if the machine has a serial port, or try **Graphical**.
Use the browser console as your baseline. A **Basic** image only confirms console access.
See the [Virtual Machine console guide](../user/virtual-machines.md#console).

## Cannot reach a Virtual Machine

Check that your client has a network path to the machine and that firewall rules allow the traffic.
For SSH, also check that the guest runs an SSH service and accepts your login credentials.
See [networking and access paths](../concepts/networking.md#access-paths) and the checks for [pseudo-public IPs](../user/public-access.md#pseudo-public-ips),
[tailnet access](../user/public-access.md#tailscale), or HTTP via [Public Endpoints](../user/public-access.md#public-endpoints).

## Lost the private key

Nephos cannot recover a lost SSH private key. It shows generated private keys once and never stores them.
If you still have a guest login, try **Console**. Cloud-init installs the public key for the image's default user.
See [guest console login](../user/quickstart.md) and [SSH keys on a new Virtual Machine](../user/profile.md#keys-on-a-new-virtual-machine).

## Operation stuck or retrying

Find `operation_id` in the original API response or `current_operation_id` in the resource details.
Read `GET /api/operations/{id}` and check `status`, `steps`, `error_message` and `error_hint`.
Nephos retries from saved state and marks the operation `failed` if it runs out of retries. Avoid submitting the same change again.
See [Operation stuck or retrying](../operations/runbook.md#operation-stuck-or-retrying).

## Dashboard or API unreachable

Check both the dashboard and API from your usual LAN or tailnet connection.
Ask an administrator to check the Compose services `caddy`, `nephos-web` and `nephos` on the panel host.
Use the internal `/healthz` to check the server and `/readyz` to check its database connection.
See [Dashboard or API unavailable](../operations/runbook.md#dashboard-or-api-unavailable).

## Where to look

On the panel host, run `docker compose logs nephos` from the deployment directory for server logs.
Open the dashboard's notifications bell for project alerts. The Activity Log is **not available yet**.
Keep secrets and tokens out of issue reports and shared log excerpts.
See the [operator runbook](../operations/runbook.md) and [dashboard notifications](../user/dashboard.md#notifications-and-live-state).
