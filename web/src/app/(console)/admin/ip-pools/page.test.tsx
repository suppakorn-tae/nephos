// @vitest-environment jsdom
// Exercises administrator IP pool management and API failures.
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import IpPoolsPage from './page';

const pool = { id: 'pool-1', name: 'Example', subnet: '10.10.40.0/24', range_start: '10.10.40.10', range_end: '10.10.40.20', gateway: '10.10.40.1', vlan_id: 10, exclusions: ['10.10.40.11'], enabled: true, used: 2, size: 10 };
afterEach(() => vi.unstubAllGlobals());

it('lists usage and supports edit and confirmed delete, including conflict', async () => {
  const user = userEvent.setup();
  let conflict = true;
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json([pool]);
    if (request.method === 'PUT') {
      expect(await request.json()).toMatchObject({ name: 'Updated', enabled: false, vlan_id: 10, exclusions: ['10.10.40.11'] });
      return Response.json({ ...pool, name: 'Updated', enabled: false });
    }
    if (conflict) { conflict = false; return Response.json({ error: 'Pool is in use' }, { status: 409 }); }
    return new Response(null, { status: 204 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<IpPoolsPage />);
  const row = await screen.findByRole('row', { name: /Example/ });
  expect(within(row).getByText('2 / 10')).toBeTruthy();
  expect(within(row).getByText('10.10.40.0/24')).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Edit Example' }));
  const name = screen.getByRole('textbox', { name: 'Name' });
  await user.clear(name); await user.type(name, 'Updated');
  await user.click(screen.getByRole('checkbox', { name: 'Enabled' }));
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(await screen.findByRole('button', { name: 'Delete Updated' })).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Delete Updated' }));
  await user.type(screen.getByRole('textbox', { name: 'Type Updated to confirm' }), 'Updated');
  await user.click(screen.getByRole('button', { name: 'Delete pool' }));
  expect((await screen.findByRole('alert')).textContent).toBe('Pool is in use');
  await user.click(screen.getByRole('button', { name: 'Delete pool' }));
  expect(await screen.findByText('No IP pools')).toBeTruthy();
});

it('validates required fields and VLAN, shows API errors and creates a pool', async () => {
  const user = userEvent.setup();
  let fail = true;
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json([]);
    expect(await request.json()).toEqual({ name: 'Example', subnet: '10.10.40.0/24', range_start: '10.10.40.10', range_end: '10.10.40.20', gateway: '10.10.40.1', vlan_id: 10, exclusions: ['10.10.40.11'] });
    if (fail) { fail = false; return Response.json({ error: 'Invalid range' }, { status: 400 }); }
    return Response.json(pool, { status: 201 });
  }));
  render(<IpPoolsPage />);
  await screen.findByText('No IP pools');
  await user.click(screen.getByRole('button', { name: 'Create pool' }));
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(screen.getAllByText('This field is required.')).toHaveLength(5);
  const entries = [['Name', 'Example'], ['Subnet (CIDR)', '10.10.40.0/24'], ['Range start', '10.10.40.10'], ['Range end', '10.10.40.20'], ['Gateway', '10.10.40.1'], ['VLAN ID', '5000'], ['Excluded addresses', '10.10.40.11']] as const;
  for (const [label, value] of entries) await user.type(screen.getByRole('textbox', { name: label }), value);
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(screen.getByText('Enter a VLAN ID from 1 to 4094.')).toBeTruthy();
  await user.clear(screen.getByRole('textbox', { name: 'VLAN ID' }));
  await user.type(screen.getByRole('textbox', { name: 'VLAN ID' }), '10');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect((await screen.findByRole('alert')).textContent).toBe('Invalid range');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(await screen.findByRole('row', { name: /Example/ })).toBeTruthy();
});

it('shows a load error instead of an empty list', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => new Response(null, { status: 403 })));
  render(<IpPoolsPage />);
  expect((await screen.findByRole('alert')).textContent).toContain('could not be loaded');
});
