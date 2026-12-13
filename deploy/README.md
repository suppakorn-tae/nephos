# deploy

One `docker compose up -d` runs Nephos (NFR-05): PostgreSQL, the `nephos`
server, the `nephos-web` dashboard and Caddy — TLS by Cloudflare DNS-01 —
all on one origin (`NEPHOS_DOMAIN`).

## System requirements

**Panel machine** (runs the Compose stack)

| | Minimum | Recommended |
|---|---|---|
| CPU | 2 vCPU | 2–4 vCPU |
| Memory | 2 GiB | 4 GiB |
| Disk | 20 GB | 40 GB (database, backups, agent binaries) |

**Proxmox hosts** (each node with `nephos-node`)

| | Minimum | Recommended |
|---|---|---|
| Memory | 16 GiB | 32 GiB or more |
| CPU | 4 threads | 8 threads or more |
| Nodes | 1 | 2 or more (a gateway moves to another node when its node fails; two exit nodes, NET-12) |

**Nephos limits per host** (Admin → Hosts, CAP-02/08/09). Nephos never places beyond them:

- **Threads**: default all threads. Lower it to keep cores for your own work (placement only; VMs are not pinned).
- **Memory**: default the host's memory minus 4 GiB. What is left outside the limit must cover:
  - Proxmox itself: about 1.5–2 GiB.
  - ZFS: the ARC limit (Proxmox defaults to 10 % of RAM, at most 16 GiB).
  - Ceph: about 4–5 GiB per OSD on that node.
  - **VMs and containers Nephos does not manage on that node** (for example your own workstation VM). Nephos cannot see them (its Proxmox token is limited to its own pool, ISO-02), so the limit is how it leaves room for them.
- **Disk, per storage**: optional cap in GiB for what Nephos puts on each storage.

A Proxmox node that runs no `nephos-node` agent is never used by Nephos and needs nothing here.

These numbers are a starting point; they will be replaced by measured figures.

## Install

1. Copy the environment template and fill it in: the public domain, a strong
   `POSTGRES_PASSWORD`, and a Cloudflare API token with **Zone → DNS → Edit**
   for the domain's zone (DNS-01 challenges):

   ```sh
   cp .env.example .env
   $EDITOR .env
   ```

2. Create the master key file for secret encryption (NFR-02). It is a
   version-1 JSON keyring (see
   [`crates/platform/nephos-store/src/secrets/keys.rs`](../crates/platform/nephos-store/src/secrets/keys.rs)),
   not raw bytes:

   ```sh
   printf '{"version":1,"active_key_id":"k1","keys":{"k1":"%s"}}\n' "$(head -c 32 /dev/urandom | base64)" > master.key && chmod 600 master.key
   ```

3. Bring the whole stack up:

   ```sh
   docker compose up -d
   ```

   Caddy obtains the certificate on first start, so no DNS record needs to
   exist yet; point an A/AAAA record for `NEPHOS_DOMAIN` at the host so users
   can reach it.

4. On the first start the server prints the one-time password of the
   `NEPHOS_BOOTSTRAP_ADMIN` account — save it from the logs:

   ```sh
   docker compose logs nephos
   ```

5. Open `https://<NEPHOS_DOMAIN>` and sign in with the bootstrap admin.

### Proxmox host agent

On each Proxmox host that runs `nephos-node`, install `iputils-arping` and
`strace` before starting or updating the agent. The agent uses `strace` to
verify that an ARP probe completed without an interruption before reporting
the address as free.

```sh
apt-get install iputils-arping strace
```

Follow the enrolment instructions in [`nephos-node.service`](nephos-node.service).
The agent runs as root and the unit permits the packet sockets used by `arping`.

On an existing host, after installing the packages above, run these commands
from the updated release's `deploy/` directory to install the unit, reload
systemd, and restart the agent.

```sh
install -m 0644 nephos-node.service /etc/systemd/system/nephos-node.service
systemctl daemon-reload
systemctl restart nephos-node
```

Restarting with the previously installed unit leaves the `AF_PACKET`
permission unset, so `arping` cannot open its packet sockets.

## Update

```sh
docker compose pull && docker compose up -d
```

GitHub releases use tags such as `vX.Y.Z`. Pin `NEPHOS_VERSION` in `.env` to the matching image tag `X.Y.Z` to control upgrades.
With the downloaded agent and its `.minisig` file together, verify it before installing with `minisign -V -p nephos-release.pub -m nephos-node-x86_64-linux`.

## Notes

- `deploy/.env` and `deploy/master.key` are git-ignored; never commit them.
- `/healthz` and `/readyz` stay internal: Caddy only proxies `/api/*` and
  `/console/*` to the server and everything else to the dashboard.
- The host agent (`nephos-node`) is not part of the compose stack; it runs on
  the Proxmox hosts as a systemd service
  ([`nephos-node.service`](nephos-node.service)).
