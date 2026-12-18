// The create-a-Virtual-Machine flow on the nested-Proxmox lab (#792): sign in,
// create a project, see its default subnet, create a Virtual Machine from the
// offered Debian build (#974) and wait until the console shows it Running.
//
// "Running" here is the PVE power state the product records, NOT a guest
// boot: the guest OS is not asserted (the lab guest runs under TCG). The
// project's default VPC and subnet are asserted only as rows that exist; the
// flow does not require the SDN provisioning to have finished. The subnet's
// row appears only after the engine provisions it, so that step polls with
// reloads rather than watching one page load.
//
// The flow needs the lab (a registered node and an offered image), so it runs
// only when NEPHOS_E2E_ADMIN_PASSWORD is set — the e2e-lab workflow passes the
// bootstrap administrator's one-time password. Plain `pnpm e2e` against the
// Postgres-only stack skips it.

import type { Page, Route } from '@playwright/test';
import { test, expect, checkA11y } from './fixtures';

const ADMIN_USER = process.env.NEPHOS_E2E_ADMIN_USER ?? 'admin';
const ADMIN_PASSWORD = process.env.NEPHOS_E2E_ADMIN_PASSWORD;

// A TCG-emulated clone and start under nested Proxmox is slow; the wait for
// Running gets most of the budget. A retry would repeat the whole flow, so it
// is off for this file.
const RUNNING_WAIT_MS = 20 * 60_000;
const TEST_TIMEOUT_MS = 25 * 60_000;
const POLL_INTERVAL_MS = 10_000;
// The default subnet's row appears only once the engine has provisioned it:
// the subnet provider allocates its CIDR after the VPC's SDN zone exists, and
// the lab took 36-60 s for that (CI run 50347918042). The detail page reads
// the VPC once on mount, so the step polls with reloads; the budget is about
// twice the observed worst case and still leaves room for the Running wait
// inside TEST_TIMEOUT_MS.
const SUBNET_WAIT_MS = 2 * 60_000;
// The lab API is slow (project creation queues engine jobs, lists wait on the
// shared Postgres and PVE), so UI assertions get far more than the 5 s default.
const UI_WAIT = { timeout: 60_000 };
const API_URL = process.env.NEPHOS_E2E_API_URL ?? 'http://localhost:8080';

/**
 * The dashboard's browser code calls `/api/...` on its own origin and expects a
 * reverse proxy in front of it (production); `next start` has no rewrite, and
 * the Create Project dialog even calls the API origin directly. The lab runs
 * the dashboard (:3000) and the API (:8080) side by side with no proxy, so this
 * stands in for it: every `/api/` request is answered by the API. The live
 * event stream cannot pass through `route.fetch` (it buffers), so it answers
 * 404 and the page falls back to the reload this test does.
 */
async function routeApiToStack(page: Page): Promise<void> {
  const handle = async (route: Route) => {
    const request = route.request();
    const url = new URL(request.url());
    const origin = request.headers()['origin'];
    const cors: Record<string, string> = origin
      ? {
          'access-control-allow-origin': origin,
          'access-control-allow-credentials': 'true',
          'access-control-allow-headers': request.headers()['access-control-request-headers'] ?? '*',
          'access-control-allow-methods': 'GET, POST, PUT, PATCH, DELETE, OPTIONS',
        }
      : {};
    if (url.pathname === '/api/events') {
      await route.fulfill({ status: 404, headers: cors });
      return;
    }
    if (request.method() === 'OPTIONS') {
      await route.fulfill({ status: 204, headers: cors });
      return;
    }
    const response = await route.fetch({ url: `${API_URL}${url.pathname}${url.search}` });
    await route.fulfill({ response, headers: { ...response.headers(), ...cors } });
  };
  await page.route(
    (url) =>
      url.pathname.startsWith('/api/') && [new URL(API_URL).port, new URL(process.env.NEPHOS_E2E_URL ?? 'http://localhost:3000').port].includes(url.port),
    handle,
  );
}

test.describe.configure({ retries: 0 });

test.skip(!ADMIN_PASSWORD, 'needs the lab stack: set NEPHOS_E2E_ADMIN_PASSWORD');

test('create a project and a Virtual Machine, and it reaches Running', async ({ page }) => {
  test.setTimeout(TEST_TIMEOUT_MS);
  const projectName = `e2e-vm-${Date.now().toString(36)}`;
  await routeApiToStack(page);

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
    await checkA11y(page);

    await page.getByRole('button', { name: /^Project:/ }).click();
    await page.getByRole('option', { name: projectName }).click(UI_WAIT);
    await expect(page.getByRole('button', { name: `Project: ${projectName}` })).toBeVisible(UI_WAIT);
  });

  await test.step('the default subnet row is visible', async () => {
    await page.goto('/networking/vpc');
    await page.getByRole('link', { name: 'default-vpc' }).click(UI_WAIT);
    // The project's default subnet resource exists from creation, but the
    // detail table lists the allocated `subnets` row, which the subnet
    // provider writes only after the VPC's SDN zone exists — tens of seconds
    // on the lab. The page reads the VPC once on mount (and the live stream
    // is 404 here), so poll with reloads, like the Running wait below,
    // instead of watching one stale fetch.
    const row = page.getByRole('row', { name: /default-subnet/ });
    const deadline = Date.now() + SUBNET_WAIT_MS;
    while (!(await row.isVisible()) && Date.now() < deadline) {
      await page.waitForTimeout(POLL_INTERVAL_MS);
      await page.reload();
      // Give the reloaded page's mount fetch a moment so the next check sees it.
      await page.waitForTimeout(1_000);
    }
    await expect(row).toBeVisible({ timeout: 5_000 });
    await checkA11y(page);
  });

  await test.step('create a Virtual Machine from the offered image', async () => {
    await page.goto('/compute/virtual-machines/new');
    await expect(page.getByRole('heading', { name: 'Create Virtual Machine' })).toBeVisible(UI_WAIT);
    // The lab offers the Debian build (#974); the form preselects the default
    // or first offered release, so the wizard only has to show one picked.
    const image = page.getByRole('region', { name: 'Image' });
    await expect(image.getByRole('radio', { checked: true })).toBeVisible(UI_WAIT);
    await checkA11y(page);

    await page.getByRole('button', { name: 'Create Virtual Machine' }).click();
    // The generated key pair is the default login; its one-time dialog gates
    // the move to the new machine's page.
    await page.getByRole('button', { name: 'I saved the key' }).click(UI_WAIT);
    await page.waitForURL(/\/compute\/virtual-machines\/[^/]+$/, UI_WAIT);
  });

  await test.step('the Virtual Machine reaches Running', async () => {
    const running = page.getByText('Running', { exact: true });
    const failed = page.getByText('Failed', { exact: true });
    const deadline = Date.now() + RUNNING_WAIT_MS;
    for (;;) {
      if (await running.first().isVisible()) break;
      if (await failed.first().isVisible()) {
        const reason = await page.getByRole('alert').allInnerTexts();
        throw new Error(`the Virtual Machine failed: ${reason.join(' | ')}`);
      }
      if (Date.now() > deadline) {
        throw new Error('the Virtual Machine did not reach Running in time');
      }
      // The page also updates from the live event stream; the periodic reload
      // is the backstop when an event is missed.
      await page.waitForTimeout(POLL_INTERVAL_MS);
      await page.reload();
    }
    await expect(running.first()).toBeVisible();
  });
});
