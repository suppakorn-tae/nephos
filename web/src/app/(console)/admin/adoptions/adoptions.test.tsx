// @vitest-environment jsdom
// Exercises adoption selection, decisions, and failures through the public API.
import { render, screen, waitFor, within, cleanup } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { Adoptions } from './adoptions';

afterEach(() => { cleanup(); sessionStorage.clear(); vi.unstubAllGlobals(); });

function api(status = 'running', fail = '') {
  return vi.fn(async (request: Request) => {
    const path = new URL(request.url).pathname;
    if (fail && path.endsWith(fail)) return Response.json({ error: 'Request failed' }, { status: 409 });
    if (request.method === 'POST') return Response.json({ adoption_id: 'adoption', operation_id: path.endsWith('adoptions') ? 'copy' : 'decision' }, { status: 202 });
    if (path.endsWith('/candidates')) return Response.json([{ vmid: 101, node: 'node-1', name: 'Original', status: 'running', disks: {}, nics: {} }]);
    if (path.endsWith('/projects')) return Response.json([{ id: 'project', name: 'Project' }]);
    if (path.endsWith('/subnets')) return Response.json([{ id: 'subnet', name: 'Subnet', vpc_name: 'Network', cidr: '10.10.40.0/24', phase: 'ready' }]);
    if (path.includes('/operations/')) return Response.json({ id: 'copy', status, action: 'adoption_prepare', resource_kind: 'virtual_machine', resource_name: 'Original', created_at: '2026-01-01T00:00:00Z', steps: status === 'succeeded' ? [{ name: 'awaiting_confirm', outcome: 'ok', seq: 0, started_at: '2026-01-01T00:00:00Z' }] : [] });
    return new Response(null, { status: 404 });
  });
}

async function choose(user: ReturnType<typeof userEvent.setup>, label: string, option: RegExp) {
  await user.click(screen.getByRole('button', { name: new RegExp(label + '$') }));
  await user.click(await screen.findByRole('option', { name: option }));
}
async function start(user: ReturnType<typeof userEvent.setup>) {
  await choose(user, 'Original Virtual Machine', /Original/);
  await choose(user, 'Project', /Project/);
  await choose(user, 'Subnet', /Subnet/);
  await user.click(screen.getByRole('button', { name: 'Start adoption' }));
}

it('lists opted-in candidates, starts a copy and keeps confirmation disabled while running', async () => {
  const fetch = api(); vi.stubGlobal('fetch', fetch);
  const user = userEvent.setup(); render(<Adoptions />);
  expect(await screen.findByText(/Move the original Virtual Machine/)).toBeTruthy();
  await start(user);
  expect(await screen.findByText('Operation: running')).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Confirm adoption' }).hasAttribute('disabled')).toBe(true);
  const request = fetch.mock.calls.map(([r]) => r).find((r) => r.method === 'POST')!;
  expect(await request.json()).toEqual({ source_vmid: 101, project_id: 'project', subnet_id: 'subnet', name: 'Original' });
  await user.click(screen.getByRole('button', { name: 'Roll back' }));
  await waitFor(() => expect(fetch.mock.calls.some(([r]) => r.url.endsWith('/adoption/rollback'))).toBe(true));
});

it('hides the new-address warning until a subnet is picked, then shows the CIDR', async () => {
  vi.stubGlobal('fetch', api());
  const user = userEvent.setup(); render(<Adoptions />);
  await screen.findByRole('button', { name: /Original Virtual Machine$/ });
  await choose(user, 'Project', /Project/);
  expect(screen.queryByRole('note')).toBeNull();
  await choose(user, 'Subnet', /Subnet/);
  const note = screen.getByRole('note');
  expect(note.textContent).toContain('new IP from 10.10.40.0/24');
  expect(note.textContent).toContain('DNS, firewall rules');
});

it('requires a dialog warning before confirming the ready copy', async () => {
  const fetch = api('succeeded'); vi.stubGlobal('fetch', fetch);
  const user = userEvent.setup(); render(<Adoptions />);
  await screen.findByRole('button', { name: /Original Virtual Machine$/ });
  await start(user);
  await waitFor(() => expect(screen.getByRole('button', { name: 'Confirm adoption' }).hasAttribute('disabled')).toBe(false));
  await user.click(screen.getByRole('button', { name: 'Confirm adoption' }));
  const dialog = screen.getByRole('alertdialog');
  expect(within(dialog).getByText(/stopped and deleted/)).toBeTruthy();
  expect(within(dialog).getByText(/Nephos pool/)).toBeTruthy();
  expect(within(dialog).getByText(/new IP from 10\.10\.40\.0\/24/)).toBeTruthy();
  await user.click(within(dialog).getByRole('button', { name: 'Stop and delete original' }));
  await waitFor(() => expect(fetch.mock.calls.some(([r]) => r.url.endsWith('/adoption/confirm'))).toBe(true));
});

it('shows API errors without starting adoption', async () => {
  vi.stubGlobal('fetch', api('running', '/adoptions'));
  const user = userEvent.setup(); render(<Adoptions />);
  await screen.findByRole('button', { name: /Original Virtual Machine$/ });
  await start(user);
  expect((await screen.findByRole('alert')).textContent).toContain('Request failed');
  expect(screen.queryByText(/Operation:/)).toBeNull();
});
