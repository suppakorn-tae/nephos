// @vitest-environment jsdom
// Exercises the public IP workflows against the generated client's HTTP contract.

import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { VmDetail } from '../../compute/virtual-machines/[vmId]/vm-detail';
import { fakeApi, PROJECT, Providers, view } from '../../compute/virtual-machines/test-support';
import PublicIpsPage from './page';

vi.mock('next/navigation', () => ({
  useParams: () => ({ vmId: 'vm-1' }),
  useRouter: () => ({ refresh: vi.fn() }),
}));

// The Add-ons card (rendered by VmDetail) calls createVmAddonsApi() at module
// scope; stub it so jsdom never hits a relative URL.
vi.mock('../../compute/virtual-machines/[vmId]/vm-addons-api', () => ({
  createVmAddonsApi: vi.fn(() => ({
    addons: vi.fn(async () => ({ data: [], error: null })),
    catalog: vi.fn(async () => ({ data: [], error: null })),
    install: vi.fn(async () => ({ data: { job_id: 'job-1' }, error: null })),
  })),
}));

afterEach(() => vi.unstubAllGlobals());

const poolId = '0190a000-0000-7000-8000-000000000002';
const collection = `/api/projects/${PROJECT.id}/ip`;
const address = '10.10.40.100';
const quotaError = "the project's pseudo-public IP quota would be exceeded; release a pseudo-public IP or raise the quota";

function fakeServer({ allocated = true, quota = false, admin = true } = {}) {
  let phase = 'ready';
  let target: string | null = null;
  const writes: unknown[] = [];
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    const path = new URL(request.url).pathname;
    const row = () => view({ id: 'ip-1', kind: 'ip', name: 'ip-1', phase });
    if (path === '/api/admin/ip-pools') {
      return admin ? Response.json([
        { id: poolId, name: 'Office LAN', subnet: '10.10.40.0/24', enabled: true },
        { id: 'disabled-pool', name: 'Disabled pool', enabled: false },
      ]) : Response.json({ error: 'Forbidden' }, { status: 403 });
    }
    if (path === `/api/projects/${PROJECT.id}/vm`) return Response.json([view()]);
    if (request.method === 'GET' && path === collection) return Response.json(allocated ? [row()] : []);
    if (request.method === 'GET' && path === `${collection}/ip-1`) {
      return Response.json({ ...row(), conditions: [], spec: { pool_id: poolId, address, vm_id: target } });
    }
    if (request.method === 'POST' && path === collection) {
      writes.push(['POST', path, await request.json()]);
      if (quota) return Response.json({ error: quotaError }, { status: 422 });
      allocated = true;
    } else if (request.method === 'PATCH' && path === `${collection}/ip-1`) {
      const body = await request.json();
      writes.push(['PATCH', path, body]);
      target = body.spec.vm_id;
    } else if (request.method === 'DELETE' && path === `${collection}/ip-1`) {
      writes.push(['DELETE', path]);
      phase = 'deleting';
    } else {
      return Response.json([]);
    }
    return Response.json({ resource_id: 'ip-1' }, { status: 202 });
  }));
  return writes;
}

it('allocates from an explicitly selected enabled pool', async () => {
  const writes = fakeServer({ allocated: false });
  const user = userEvent.setup();
  render(<PublicIpsPage />, { wrapper: Providers });
  await screen.findByText('No public IPs allocated');
  await user.click(screen.getByRole('button', { name: 'Allocate public IP' }));
  await user.click(await screen.findByRole('button', { name: /IP pool/ }));
  expect(screen.queryByRole('option', { name: 'Disabled pool' })).toBeNull();
  await user.click(screen.getByRole('option', { name: /Office LAN/ }));
  await user.click(screen.getByRole('button', { name: 'Allocate' }));

  expect(await screen.findByRole('rowheader', { name: address })).toBeTruthy();
  expect(writes).toEqual([['POST', collection, { spec: { pool_id: poolId } }]]);
});

it('shows the quota error and retains the entered pool ID for project members', async () => {
  const writes = fakeServer({ allocated: false, quota: true, admin: false });
  const user = userEvent.setup();
  render(<PublicIpsPage />, { wrapper: Providers });
  await screen.findByText('No public IPs allocated');
  await user.click(screen.getByRole('button', { name: 'Allocate public IP' }));
  const dialog = within(screen.getByRole('dialog', { name: 'Allocate public IP' }));
  const field = await dialog.findByRole<HTMLInputElement>('textbox', { name: 'IP pool ID' });
  expect(writes).toEqual([]);
  await user.type(field, poolId);
  await user.click(dialog.getByRole('button', { name: 'Allocate' }));

  expect((await dialog.findByRole('alert')).textContent).toBe(quotaError);
  expect(field.value).toBe(poolId);
  expect(writes).toEqual([['POST', collection, { spec: { pool_id: poolId } }]]);
});

it('attaches to the open Virtual Machine and detaches with an explicit null', async () => {
  const writes = fakeServer();
  const user = userEvent.setup();
  render(<VmDetail api={fakeApi()} />, { wrapper: Providers });
  const section = within(await screen.findByRole('region', { name: 'Public IPs' }));
  await user.click(await section.findByRole('button', { name: /Unattached public IP/ }));
  await user.click(screen.getByRole('option', { name: address }));
  await user.click(section.getByRole('button', { name: 'Attach' }));
  await user.click(await section.findByRole('button', { name: `Detach ${address}` }));
  await section.findByText('No public IPs assigned to this Virtual Machine');

  expect(writes).toEqual([
    ['PATCH', `${collection}/ip-1`, { spec: { vm_id: 'vm-1' } }],
    ['PATCH', `${collection}/ip-1`, { spec: { vm_id: null } }],
  ]);
});

it('attaches and detaches from the project inventory', async () => {
  const writes = fakeServer();
  const user = userEvent.setup();
  render(<PublicIpsPage />, { wrapper: Providers });
  await user.click(await screen.findByRole('button', { name: /Virtual Machine for 10\.10\.40\.100/ }));
  await user.click(screen.getByRole('option', { name: 'dev-1' }));
  await user.click(screen.getByRole('button', { name: 'Attach' }));
  await user.click(await screen.findByRole('button', { name: `Detach ${address}` }));
  await screen.findByRole('gridcell', { name: 'Unattached' });

  expect(writes).toEqual([
    ['PATCH', `${collection}/ip-1`, { spec: { vm_id: 'vm-1' } }],
    ['PATCH', `${collection}/ip-1`, { spec: { vm_id: null } }],
  ]);
});

it('releases after typed confirmation and shows the pending release', async () => {
  const writes = fakeServer();
  const user = userEvent.setup();
  render(<PublicIpsPage />, { wrapper: Providers });
  await user.click(await screen.findByRole('button', { name: `Release ${address}` }));
  const dialog = within(screen.getByRole('alertdialog', { name: `Release ${address}?` }));
  expect(writes).toEqual([]);
  await user.type(dialog.getByRole('textbox', { name: `Type ${address} to confirm` }), address);
  await user.click(dialog.getByRole('button', { name: 'Release' }));

  expect(await screen.findByText('Releasing')).toBeTruthy();
  expect(writes).toEqual([['DELETE', `${collection}/ip-1`]]);
});
