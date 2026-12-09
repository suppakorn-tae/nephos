# deploy

One `docker compose up -d` runs Nephos (NFR-05): PostgreSQL, the `nephos`
server, the `nephos-web` dashboard and Caddy — TLS by Cloudflare DNS-01 —
all on one origin (`NEPHOS_DOMAIN`).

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

## Update

```sh
docker compose pull && docker compose up -d
```

Pin `NEPHOS_VERSION` in `.env` to a release tag instead of `latest` to control
upgrades.

## Notes

- `deploy/.env` and `deploy/master.key` are git-ignored; never commit them.
- `/healthz` and `/readyz` stay internal: Caddy only proxies `/api/*` and
  `/console/*` to the server and everything else to the dashboard.
- The host agent (`nephos-node`) is not part of the compose stack; it runs on
  the Proxmox hosts as a systemd service
  ([`nephos-node.service`](nephos-node.service)).
