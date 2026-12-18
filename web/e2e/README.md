# End-to-end tests (Playwright + axe)

`pnpm e2e` runs the Playwright tests in this folder against a **running**
Nephos stack: the API (`nephos serve`) and the web dashboard. There is no
`webServer` block in `playwright.config.ts` — you start the stack yourself
(see below); in CI the workflow starts it. Every page a test visits is
checked with axe-core (WCAG 2.2 AA) after the test, and a violation fails
the test.

## Run it locally

1. **Postgres** — any instance works; the server applies the migrations on
   start-up. With Docker:

   ```sh
   docker run -d --name nephos-e2e-pg -e POSTGRES_PASSWORD=nephos -p 5432:5432 postgres:19
   ```

2. **A master key file** — the secret-encryption key (NFR-02): version 1
   JSON with one 256-bit key, base64-encoded (generate one with
   `openssl rand -base64 32`):

   ```sh
   mkdir -p /tmp/nephos-e2e
   cat > /tmp/nephos-e2e/master.key <<'EOF'
   {
     "version": 1,
     "active_key_id": "e2e",
     "keys": {
       "e2e": "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s="
     }
   }
   EOF
   chmod 600 /tmp/nephos-e2e/master.key
   ```

3. **The API** — build once from the repo root (`cargo build -p nephos`),
   then start it:

   ```sh
   NEPHOS_DATABASE_URL=postgres://postgres:nephos@localhost:5432/postgres \
   NEPHOS_MASTER_KEY_FILE=/tmp/nephos-e2e/master.key \
   ./target/debug/nephos serve
   ```

   The API listens on port 8080 (`NEPHOS_LISTEN` overrides).

4. **The web dashboard**:

   ```sh
   cd web
   pnpm install
   pnpm build && pnpm start
   ```

   The dashboard reaches the API at `http://localhost:8080`
   (`NEPHOS_API_URL` overrides).

5. **The tests**:

   ```sh
   pnpm e2e
   ```

   The tests default to `http://localhost:3000`; `NEPHOS_E2E_URL` points
   them at another web origin.

## Writing a test

Import `test` from `./fixtures`, not from `@playwright/test`: the fixture
file adds an auto fixture that runs axe on the page after every test. For a
check in the middle of a test (after a navigation or a state change), call
`checkA11y(page)` yourself.

## Lab-only tests

`create-vm.spec.ts` (#792) signs in as the bootstrap administrator, creates a
project and a Virtual Machine from the offered image, and waits for **Running**
(the PVE power state, not a guest boot). It needs the nested-Proxmox lab stack
(the `e2e-lab` workflow) and runs only when `NEPHOS_E2E_ADMIN_PASSWORD` is set
(`NEPHOS_E2E_ADMIN_USER` defaults to `admin`); without it the test is skipped,
so the Postgres-only `e2e` workflow stays green.

`make-public.spec.ts` (#793) makes its own project and Virtual Machine, opens
**Make public**, checks the port validation and asserts what the product answers.
The lab has no Cloudflare zone, so it asserts the API's refusal and an empty
Public Endpoints page; reaching a published hostname is out of scope (see the
spec header). It skips the same way without `NEPHOS_E2E_ADMIN_PASSWORD`.
