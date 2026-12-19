// The delete-everything flow on the nested-Proxmox lab (#794): sign in, create
// its own project and Virtual Machine (the #792 steps), then delete the Virtual
// Machine and the project through the console's confirm dialogs and assert that
// nothing is left: the project is gone from the list and from `GET /api/projects`,
// the delete operation reached a terminal state, and no resource of the project
// remains.
//
// The spec is independent of create-vm.spec.ts: the lab stack is shared, so it
// makes its own timestamped project and cleans up only what it made.
//
// The flow needs the lab (a registered node and an offered image), so it runs
// only when NEPHOS_E2E_ADMIN_PASSWORD is set — the e2e-lab workflow passes the
// bootstrap administrator's one-time password. Plain `pnpm e2e` against the
// Postgres-only stack skips it.

import type { Page } from '@playwright/test';
import { test, expect, checkA11y, routeApiToStack } from './fixtures';

const ADMIN_USER = process.env.NEPHOS_E2E_ADMIN_USER ?? 'admin';
const ADMIN_PASSWORD = process.env.NEPHOS_E2E_ADMIN_PASSWORD;

// A TCG-emulated clone, start and teardown under nested Proxmox are slow. A
// retry would repeat the whole flow, so it is off for this file.
const RUNNING_WAIT_MS = 20 * 60_000;
// The default subnet's row appears only once the engine has provisioned it
// (the subnet provider allocates its CIDR after the VPC's SDN zone exists);
// the create-vm spec measured 36-60 s on the lab.
const SUBNET_WAIT_MS = 2 * 60_000;
const VM_DELETE_WAIT_MS = 15 * 60_000;
const PROJECT_DELETE_WAIT_MS = 15 * 60_000;
const TEST_TIMEOUT_MS = 60 * 60_000;
const POLL_INTERVAL_MS = 10_000;
// The lab API is slow (project creation queues engine jobs, lists wait on the
// shared Postgres and PVE), so UI assertions get far more than the 5 s default.
const UI_WAIT = { timeout: 60_000 };

// Resource kinds a fresh project can hold (the VM, its default network and the
// things created next to it). After the project delete, every one must be empty.
const KINDS = ['vm', 'vpc', 'subnet', 'secgroup', 'volume', 'ip'];

test.describe.configure({ retries: 0 });

test.skip(!ADMIN_PASSWORD, 'needs the lab stack: set NEPHOS_E2E_ADMIN_PASSWORD');

interface ProjectRow {
  id: string;
  name: string;
}

interface OperationRow {
  status: string;
  finished_at: string | null;
  error_message: string | null;
}

/** The session cookie(s) of the signed-in page, as one Cookie header for API reads. */
async function cookieHeader(page: Page): Promise<string> {
  const cookies = await page.context().cookies();
  return cookies.map((cookie) => `${cookie.name}=${cookie.value}`).join('; ');
}

// The lab API's address. `page.request` runs outside the browser, so it does
// not pass through `routeApiToStack` (which only stands in for browser
// requests); API reads go to the API origin directly with the page's cookie.
const API_URL = process.env.NEPHOS_E2E_API_URL ?? 'http://localhost:8080';

/** GETs a console API path as the signed-in user. */
async function apiGet(page: Page, path: string): Promise<{ status: number; body: unknown }> {
  const response = await page.request.get(`${API_URL}${path}`, { headers: { Cookie: await cookieHeader(page) } });
  const text = await response.text();
  let body: unknown = null;
  try {
    body = text ? JSON.parse(text) : null;
  } catch {
    body = text;
  }
  return { status: response.status(), body };
}

async function listProjects(page: Page): Promise<ProjectRow[]> {
  const { status, body } = await apiGet(page, '/api/projects');
  expect(status, 'GET /api/projects').toBe(200);
  return body as ProjectRow[];
}

/** Polls `check` until it returns true; throws `message` once `waitMs` has passed. */
async function pollUntil(
  page: Page,
  waitMs: number,
  message: string,
  check: () => Promise<boolean>,
): Promise<void> {
  const deadline = Date.now() + waitMs;
  for (;;) {
    if (await check()) return;
    if (Date.now() > deadline) throw new Error(message);
    await page.waitForTimeout(POLL_INTERVAL_MS);
  }
}

test('delete a Virtual Machine and its project, and nothing is left', async ({ page }) => {
  test.setTimeout(TEST_TIMEOUT_MS);
  await routeApiToStack(page);
  const projectName = `e2e-del-${Date.now().toString(36)}`;
  let projectId = '';
  let vmId = '';
  let vmName = '';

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

    const created = (await listProjects(page)).find((project) => project.name === projectName);
    expect(created, `the API lists ${projectName}`).toBeDefined();
    projectId = created?.id ?? '';
  });

  await test.step('the default subnet row is visible', async () => {
    await page.goto('/networking/vpc');
    await page.getByRole('link', { name: 'default-vpc' }).click(UI_WAIT);
    // The project's default subnet resource exists from creation, but the
    // detail table lists the allocated `subnets` row, which the subnet
    // provider writes only after the VPC's SDN zone exists — tens of seconds
    // on the lab. The Virtual Machine form needs that subnet: the create POST
    // was refused 422 about 30 s after the project (run 50507740169). Poll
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
    // 4 vCPU / 8192 MiB) is still running when this spec runs, and the lab
    // host leaves 4 vCPU threads and 1024 MiB beside it (the workflow seeds 8
    // threads and a 9216 MiB limit) — a second default-sized one would find
    // no room. n1.micro (1 vCPU / 1024 MiB) fits exactly. The shape cards are
    // React Aria radios with visually hidden inputs, so the click goes on the
    // card's text (what the form's own tests do), not on the radio role.
    await page.getByText('n1.micro', { exact: true }).click(UI_WAIT);

    await page.getByRole('button', { name: 'Create Virtual Machine' }).click();
    // The generated key pair is the default login; its one-time dialog gates
    // the move to the new machine's page.
    await page.getByRole('button', { name: 'I saved the key' }).click();
    // The form lives at /compute/virtual-machines/new, and the machine page's
    // URL shape also matches that path, so the wait must exclude it: taking
    // the id and name off the form page captured "new" and "Create Virtual
    // Machine" (run 50522426620: the confirm dialog is named after the real
    // machine, so the stale values never matched).
    await page.waitForURL(
      (url) => {
        const path = url.pathname;
        return (
          /\/compute\/virtual-machines\/[^/]+$/.test(path) && path !== '/compute/virtual-machines/new'
        );
      },
      UI_WAIT,
    );
    // The URL changes before the machine loads; the Delete button is the
    // first thing that only exists once it has, and the heading then holds
    // the machine's name.
    await expect(page.getByRole('button', { name: 'Delete', exact: true })).toBeVisible(UI_WAIT);
    vmId = new URL(page.url()).pathname.split('/').pop() ?? '';
    vmName = (await page.getByRole('heading', { level: 1 }).innerText()).trim();
    expect(vmId).not.toBe('');
    expect(vmName).not.toBe('');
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
      await page.waitForTimeout(POLL_INTERVAL_MS);
      await page.reload();
    }
    await expect(running.first()).toBeVisible();
    await checkA11y(page);
  });

  let deleteOperationId = '';
  await test.step('delete the Virtual Machine through the confirm dialog', async () => {
    await page.getByRole('button', { name: 'Delete', exact: true }).click();
    const dialog = page.getByRole('alertdialog', { name: `Delete ${vmName}?` });
    await expect(dialog).toBeVisible();
    // The confirm button stays disabled until the exact name is typed.
    const confirm = dialog.getByRole('button', { name: 'Delete', exact: true });
    await expect(confirm).toBeDisabled();
    await dialog.getByRole('textbox', { name: `Type ${vmName} to confirm` }).fill(vmName);
    await expect(confirm).toBeEnabled();

    const deleteResponse = page.waitForResponse(
      (response) =>
        response.request().method() === 'DELETE' &&
        response.url().endsWith(`/api/projects/${projectId}/vm/${vmId}`),
    );
    await confirm.click();
    const response = await deleteResponse;
    expect(response.status(), 'DELETE the Virtual Machine').toBe(202);
    const body = (await response.json()) as { operation_id?: string | null };
    deleteOperationId = body.operation_id ?? '';
    expect(deleteOperationId, 'the delete returns its operation id').not.toBe('');
    await expect(dialog).toBeHidden(UI_WAIT);
  });

  await test.step('the Virtual Machine delete finishes and the machine is gone', async () => {
    let operation: OperationRow | null = null;
    await pollUntil(page, VM_DELETE_WAIT_MS, 'the Virtual Machine delete did not finish in time', async () => {
      const { status, body } = await apiGet(page, `/api/operations/${deleteOperationId}`);
      expect(status, 'GET the delete operation').toBe(200);
      operation = body as OperationRow;
      return operation.finished_at !== null;
    });
    const finished = operation as OperationRow | null;
    expect(finished?.status, `the delete operation ended ${finished?.error_message ?? ''}`).toBe('succeeded');

    const detail = await apiGet(page, `/api/projects/${projectId}/vm/${vmId}`);
    expect(detail.status, 'the deleted Virtual Machine is gone from the API').toBe(404);
    const list = await apiGet(page, `/api/projects/${projectId}/vm`);
    expect(list.body, 'the project has no Virtual Machine left').toEqual([]);

    // The detail page says so, and the list no longer shows the machine.
    // A fresh read of a deleted machine is a plain 404, which renders the
    // "not found" block: the "has been deleted" state only renders in the
    // session that deleted it (refs gate the 404 handling), and the lab's
    // route helper 404s the live stream, so that session state cannot be
    // reached here (runs 50526184743, 50528618214).
    await page.reload();
    await expect(page.getByText('Virtual Machine not found')).toBeVisible(UI_WAIT);
    await page.goto('/compute/virtual-machines');
    await expect(page.getByRole('heading', { name: 'Virtual Machines' }).first()).toBeVisible();
    await expect(page.getByRole('row', { name: new RegExp(vmName) })).toHaveCount(0);
  });

  await test.step('delete the project through the confirm dialog', async () => {
    await page.goto('/projects');
    const row = page.getByRole('row', { name: new RegExp(projectName) });
    await expect(row).toBeVisible(UI_WAIT);
    await checkA11y(page);
    await row.getByRole('button', { name: 'Delete' }).click();

    const dialog = page.getByRole('alertdialog', { name: 'Delete Project' });
    await expect(dialog).toBeVisible();
    const confirm = dialog.getByRole('button', { name: 'Delete', exact: true });
    await expect(confirm).toBeDisabled();
    await dialog.getByRole('textbox', { name: `Type ${projectName} to confirm` }).fill(projectName);
    await expect(confirm).toBeEnabled();
    await confirm.click();
    await expect(dialog).toBeHidden(UI_WAIT);
  });

  await test.step('the project is gone from the list and the API', async () => {
    // The row leaves the list as soon as the project starts deleting.
    await expect(page.getByRole('row', { name: new RegExp(projectName) })).toHaveCount(0);
    await pollUntil(page, PROJECT_DELETE_WAIT_MS, 'the project did not leave GET /api/projects', async () => {
      const projects = await listProjects(page);
      return !projects.some((project) => project.id === projectId || project.name === projectName);
    });
    const direct = await apiGet(page, `/api/projects/${projectId}`);
    expect(direct.status, 'GET the deleted project').toBe(404);
  });

  await test.step('the teardown finishes and no resource of the project remains', async () => {
    // The project leaves the list when deletion starts; the engine then removes
    // what it held (the default VPC and subnet, the SDN objects on Proxmox) and
    // finally the project row. The administrator may still read resources of a
    // project by id, so wait until every kind is empty.
    await pollUntil(page, PROJECT_DELETE_WAIT_MS, 'the project teardown did not finish in time', async () => {
      for (const kind of KINDS) {
        const { status, body } = await apiGet(page, `/api/projects/${projectId}/${kind}`);
        if (status !== 200 || !Array.isArray(body) || body.length > 0) return false;
      }
      return true;
    });

    // The Virtual Machine's delete operation is still terminal and succeeded;
    // operations outlive the project they belonged to.
    const { status, body } = await apiGet(page, `/api/operations/${deleteOperationId}`);
    expect(status).toBe(200);
    expect((body as OperationRow).status).toBe('succeeded');

    // The console list still has no row for it.
    await page.goto('/projects');
    await expect(page.getByRole('heading', { name: 'Projects' })).toBeVisible();
    await expect(page.getByRole('row', { name: new RegExp(projectName) })).toHaveCount(0);
  });
});
