// The create-a-Virtual-Machine flow on the nested-Proxmox lab (#792): sign in,
// create a project, see its default subnet, create a Virtual Machine from the
// offered Debian build (#974) and wait until the console shows it Running.
//
// "Running" here is the PVE power state the product records, NOT a guest
// boot: the guest OS is not asserted (the lab guest runs under TCG). The
// project's default VPC and subnet are asserted only as rows that exist; the
// flow does not require the SDN provisioning to have finished.
//
// The flow needs the lab (a registered node and an offered image), so it runs
// only when NEPHOS_E2E_ADMIN_PASSWORD is set — the e2e-lab workflow passes the
// bootstrap administrator's one-time password. Plain `pnpm e2e` against the
// Postgres-only stack skips it.

import { test, expect, checkA11y } from './fixtures';

const ADMIN_USER = process.env.NEPHOS_E2E_ADMIN_USER ?? 'admin';
const ADMIN_PASSWORD = process.env.NEPHOS_E2E_ADMIN_PASSWORD;

// A TCG-emulated clone and start under nested Proxmox is slow; the wait for
// Running gets most of the budget. A retry would repeat the whole flow, so it
// is off for this file.
const RUNNING_WAIT_MS = 20 * 60_000;
const TEST_TIMEOUT_MS = 25 * 60_000;
const POLL_INTERVAL_MS = 10_000;

test.describe.configure({ retries: 0 });

test.skip(!ADMIN_PASSWORD, 'needs the lab stack: set NEPHOS_E2E_ADMIN_PASSWORD');

test('create a project and a Virtual Machine, and it reaches Running', async ({ page }) => {
  test.setTimeout(TEST_TIMEOUT_MS);
  const projectName = `e2e-vm-${Date.now().toString(36)}`;

  await test.step('sign in as the bootstrap administrator', async () => {
    await page.goto('/sign-in');
    await page.getByRole('textbox', { name: 'Username' }).fill(ADMIN_USER);
    await page.getByLabel('Password').fill(ADMIN_PASSWORD ?? '');
    await page.getByRole('button', { name: 'Sign in' }).click();
    await page.waitForURL((url) => url.pathname === '/');
    await expect(page.getByRole('button', { name: /^Project:/ })).toBeVisible();
  });

  await test.step('create a project and switch to it', async () => {
    await page.goto('/projects');
    await page.getByRole('button', { name: 'New Project' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('textbox', { name: 'Name' }).fill(projectName);
    await dialog.getByRole('button', { name: 'Create', exact: true }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole('row', { name: new RegExp(projectName) })).toBeVisible();
    await checkA11y(page);

    await page.getByRole('button', { name: /^Project:/ }).click();
    await page.getByRole('option', { name: projectName }).click();
    await expect(page.getByRole('button', { name: `Project: ${projectName}` })).toBeVisible();
  });

  await test.step('the default subnet row is visible', async () => {
    await page.goto('/networking/vpc');
    await page.getByRole('link', { name: 'default-vpc' }).click();
    await expect(page.getByRole('row', { name: /default-subnet/ })).toBeVisible();
    await checkA11y(page);
  });

  await test.step('create a Virtual Machine from the offered image', async () => {
    await page.goto('/compute/virtual-machines/new');
    await expect(page.getByRole('heading', { name: 'Create Virtual Machine' })).toBeVisible();
    // The lab offers the Debian build (#974); the form preselects the default
    // or first offered release, so the wizard only has to show one picked.
    const image = page.getByRole('region', { name: 'Image' });
    await expect(image.getByRole('radio', { checked: true })).toBeVisible();
    await checkA11y(page);

    await page.getByRole('button', { name: 'Create Virtual Machine' }).click();
    // The generated key pair is the default login; its one-time dialog gates
    // the move to the new machine's page.
    await page.getByRole('button', { name: 'I saved the key' }).click();
    await page.waitForURL(/\/compute\/virtual-machines\/[^/]+$/);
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
