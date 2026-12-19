// The make-public flow on the nested-Proxmox lab (#793): sign in, create a
// project and a Virtual Machine, open its "Make public" dialog, publish a port
// and check what the product does with the request.
//
// What "public" means in Nephos: a route is a Cloudflare tunnel ingress rule
// plus a proxied DNS record in a Cloudflare zone (nephos-prov-route). The lab
// has no Cloudflare account, no zone and no path from the runner to the
// internet edge, and the route provider talks to the real Cloudflare API (there
// is no base-URL override on that path; the NEPHOS_CLOUDFLARE_API_BASE override
// covers only the admin connection routes). Registering a fake connection would
// also make every VPC try to create a real tunnel and break the VPC and Virtual
// Machine flows that share this stack. So no traffic can be generated, and this
// spec does NOT claim that a published port is reachable. It asserts the real
// product behaviour up to the Cloudflare boundary, through the UI:
//
//   - the dialog opens only for a ready Virtual Machine (the button is enabled
//     only then) and validates the port client-side (empty and out-of-range);
//   - the request reaches the API, which checks the Virtual Machine belongs to
//     the project and resolves the hostname against the project's Cloudflare
//     zones. With no default zone (the lab) the API refuses, and the dialog
//     shows that reason as an alert; the Public Endpoints page then lists no
//     route (nothing half-created);
//   - if a default zone IS configured (a lab that grows a Cloudflare fixture),
//     the same flow asserts the accepted path instead: the confirmation toast,
//     and a route row for `<machine>-<project>.<zone>` on port 8080 on the
//     Public Endpoints page. Reaching that hostname is still out of scope.
//
// The spec is independent of create-vm.spec.ts: it signs in itself and makes
// its own timestamped project and Virtual Machine, so it passes whether or not
// that spec ran first. The e2e-lab workflow runs the suite with one worker, so
// the two specs never boot a TCG guest at the same time on the single node.
//
// It needs the lab (a registered node and an offered image), so it runs only
// when NEPHOS_E2E_ADMIN_PASSWORD is set; plain `pnpm e2e` against the
// Postgres-only stack skips it.

import { test, expect, checkA11y, routeApiToStack } from './fixtures';

const ADMIN_USER = process.env.NEPHOS_E2E_ADMIN_USER ?? 'admin';
const ADMIN_PASSWORD = process.env.NEPHOS_E2E_ADMIN_PASSWORD;

// A TCG-emulated clone and start under nested Proxmox is slow, and the Make
// public button is enabled only once the Virtual Machine is ready. A retry would
// repeat the whole flow, so it is off for this file.
const READY_WAIT_MS = 20 * 60_000;
const TEST_TIMEOUT_MS = 25 * 60_000;
const POLL_INTERVAL_MS = 10_000;
const PUBLISH_WAIT_MS = 30_000;
const PORT = '8080';
// The default subnet's row appears only once the engine has provisioned it
// (the subnet provider allocates its CIDR after the VPC's SDN zone exists);
// the create-vm spec measured 36-60 s on the lab. The Virtual Machine form
// needs that subnet, so the step below waits for it like the other specs do.
const SUBNET_WAIT_MS = 2 * 60_000;
// Waits for data-dependent state (rows the API fills after a write, dialogs
// the server answers) — the lab's TCG stack answers slowly.
const UI_WAIT = { timeout: 60_000 };

test.describe.configure({ retries: 0 });

test.skip(!ADMIN_PASSWORD, 'needs the lab stack: set NEPHOS_E2E_ADMIN_PASSWORD');

test('make a Virtual Machine port public through the dialog', async ({ page }) => {
  test.setTimeout(TEST_TIMEOUT_MS);
  // The lab serves the dashboard with `next start`, which has no /api route:
  // the client's fetches are forwarded to the stack the same way create-vm
  // does, or every write (project, Virtual Machine, publication) sits pending.
  await routeApiToStack(page);
  const projectName = `e2e-pub-${Date.now().toString(36)}`;

  await test.step('sign in as the bootstrap administrator', async () => {
    await page.goto('/sign-in');
    await page.getByRole('textbox', { name: 'Username' }).fill(ADMIN_USER);
    await page.getByLabel('Password').fill(ADMIN_PASSWORD ?? '');
    await page.getByRole('button', { name: 'Sign in' }).click();
    await page.waitForURL((url) => url.pathname === '/', UI_WAIT);
    await expect(page.getByRole('button', { name: /^Project:/ })).toBeVisible(UI_WAIT);
  });

  await test.step('create a project and switch to it', async () => {
    await page.goto('/projects');
    await page.getByRole('button', { name: 'New Project' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('textbox', { name: 'Name' }).fill(projectName);
    await dialog.getByRole('button', { name: 'Create', exact: true }).click();
    await expect(dialog).toBeHidden(UI_WAIT);
    await expect(page.getByRole('row', { name: new RegExp(projectName) })).toBeVisible(UI_WAIT);

    await page.getByRole('button', { name: /^Project:/ }).click();
    await page.getByRole('option', { name: projectName }).click();
    await expect(page.getByRole('button', { name: `Project: ${projectName}` })).toBeVisible(UI_WAIT);
  });

  await test.step('the default subnet row is visible', async () => {
    await page.goto('/networking/vpc');
    await page.getByRole('link', { name: 'default-vpc' }).click(UI_WAIT);
    // The project's default subnet resource exists from creation, but the
    // detail table lists the allocated `subnets` row, which the subnet
    // provider writes only after the VPC's SDN zone exists — tens of seconds
    // on the lab. The Virtual Machine form needs that subnet: creating it
    // about 30 s after the project was refused 422 (run 50507740169). Poll
    // with reloads, like the create-vm spec does.
    const row = page.getByRole('row', { name: /default-subnet/ });
    const deadline = Date.now() + SUBNET_WAIT_MS;
    while (!(await row.isVisible()) && Date.now() < deadline) {
      await page.waitForTimeout(POLL_INTERVAL_MS);
      await page.reload();
      await page.waitForTimeout(1_000);
    }
    await expect(row).toBeVisible({ timeout: 5_000 });
  });

  await test.step('create a Virtual Machine from the offered image', async () => {
    await page.goto('/compute/virtual-machines/new');
    await expect(page.getByRole('heading', { name: 'Create Virtual Machine' })).toBeVisible(UI_WAIT);
    const image = page.getByRole('region', { name: 'Image' });
    await expect(image.getByRole('radio', { checked: true })).toBeVisible(UI_WAIT);
    // The smallest shape: the create flow's Virtual Machine (default shape,
    // 4 vCPU / 8192 MiB) is still running when this spec runs, and placement
    // charges each placed machine the per-VM memory overhead on top of its
    // request, so a second default-sized one finds no room beside it.
    // n1.micro (1 vCPU / 1024 MiB) fits. The shape cards are React Aria
    // radios with visually hidden inputs, so the click goes on the card's
    // text (what the form's own tests do), not on the radio role.
    await page.getByText('n1.micro', { exact: true }).click(UI_WAIT);

    await page.getByRole('button', { name: 'Create Virtual Machine' }).click();
    // The generated key pair is the default login; its one-time dialog gates
    // the move to the new machine's page.
    await page.getByRole('button', { name: 'I saved the key' }).click();
    await page.waitForURL(/\/compute\/virtual-machines\/[^/]+$/);
  });

  const makePublic = page.getByRole('button', { name: 'Make public' });
  let machineName = '';

  await test.step('the Make public button is enabled once the machine is ready', async () => {
    const failed = page.getByText('Failed', { exact: true });
    const deadline = Date.now() + READY_WAIT_MS;
    for (;;) {
      // The button only exists on the machine page; while the page is still
      // the form (the URL wait above matches it too), a throw keeps the loop
      // polling instead of failing the test.
      if (await makePublic.isEnabled().catch(() => false)) break;
      if (await failed.first().isVisible()) {
        const reason = await page.getByRole('alert').allInnerTexts();
        throw new Error(`the Virtual Machine failed: ${reason.join(' | ')}`);
      }
      if (Date.now() > deadline) {
        throw new Error('the Virtual Machine did not become ready in time');
      }
      // The page also updates from the live event stream; the periodic reload
      // is the backstop when an event is missed.
      await page.waitForTimeout(POLL_INTERVAL_MS);
      await page.reload();
    }
    await expect(makePublic).toBeEnabled();
    machineName = (await page.getByRole('heading', { level: 1 }).innerText()).trim();
    expect(machineName).not.toBe('');
  });

  const dialog = page.getByRole('dialog', { name: 'Make public' });

  await test.step('the dialog validates the port before it calls the API', async () => {
    await makePublic.click();
    await expect(dialog).toBeVisible(UI_WAIT);
    await expect(dialog.getByText(`Expose a port on ${machineName} to the internet.`)).toBeVisible(UI_WAIT);
    await checkA11y(page);

    const invalid = dialog.getByText('Enter a whole number from 1 to 65535.');
    await dialog.getByRole('button', { name: 'Publish route' }).click();
    await expect(invalid).toBeVisible();
    await dialog.getByRole('textbox', { name: 'Port' }).fill('70000');
    await dialog.getByRole('button', { name: 'Publish route' }).click();
    await expect(invalid).toBeVisible();
  });

  let accepted = false;

  await test.step('publish the port and see the answer of the product', async () => {
    await dialog.getByRole('textbox', { name: 'Port' }).fill(PORT);
    await dialog.getByRole('button', { name: 'Publish route' }).click();

    const refusal = dialog.getByRole('alert');
    const toast = page.getByText('Publication requested', { exact: true });
    await expect(refusal.or(toast).first()).toBeVisible({ timeout: PUBLISH_WAIT_MS });

    if (await toast.first().isVisible()) {
      // A default Cloudflare zone is configured: the route was accepted.
      accepted = true;
      await expect(dialog).toBeHidden();
    } else {
      // The lab has no Cloudflare zone, so the API refuses with its reason and
      // the dialog stays open on the same form (UX-03: what, and what to do).
      await expect(refusal).toContainText('this project cannot use the default apps domain');
      await checkA11y(page);
      await dialog.getByRole('button', { name: 'Cancel' }).click();
      await expect(dialog).toBeHidden();
    }
  });

  await test.step('the Public Endpoints page matches what the product said', async () => {
    await page.goto('/networking/public-endpoints');
    await expect(page.getByRole('heading', { name: 'Public Endpoints' })).toBeVisible(UI_WAIT);
    if (accepted) {
      const row = page.getByRole('listitem').filter({ hasText: `${machineName}-${projectName}.` });
      await expect(row).toBeVisible(UI_WAIT);
      await expect(row).toContainText(`Port ${PORT}`);
    } else {
      // Nothing half-created: a refused publication leaves no route behind.
      await expect(page.getByText('No published routes.')).toBeVisible(UI_WAIT);
    }
    await checkA11y(page);
  });
});
