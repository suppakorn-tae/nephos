// @vitest-environment jsdom
// Exercises the snapshot section through the generated browser client.

import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { createNephosClient } from '@/api/client';
import { createSnapshotApi } from './snapshot-api';
import { SnapshotsSection } from './snapshots-section';

const path = '/api/projects/project-1/vm/vm-1/snapshots';
const snapshot = { id: 'snap-1', name: 'before-upgrade', vm: 'vm-1', created_at: '2026-12-10T10:00:00Z' };
const json = (data: unknown, status = 200) => Response.json(data, { status });

function setup(handler: (request: Request) => Response | Promise<Response>) {
  const fetcher = vi.fn(async (input: RequestInfo | URL) => handler(input as Request));
  const api = createSnapshotApi(createNephosClient({ baseUrl: 'http://nephos.example.com', fetch: fetcher }));
  render(<SnapshotsSection projectId="project-1" vmId="vm-1" canEdit running api={api} />);
  return { fetcher, user: userEvent.setup() };
}

const cases = {
  take: { button: 'Take snapshot', confirm: 'Take snapshot', method: 'POST', url: path },
  rollback: { button: 'Roll back — before-upgrade', confirm: 'Roll back', method: 'POST', url: `${path}/snap-1/rollback` },
  delete: { button: 'Delete — before-upgrade', confirm: 'Delete snapshot', method: 'DELETE', url: `${path}/snap-1` },
  restore: { button: 'Restore as new — before-upgrade', confirm: 'Restore', method: 'POST', url: `${path}/snap-1/restore` },
} as const;

async function openAction(user: ReturnType<typeof userEvent.setup>, kind: keyof typeof cases) {
  await screen.findByText(snapshot.name);
  await user.click(screen.getByRole('button', { name: cases[kind].button }));
  const dialog = within(screen.getByRole(kind === 'rollback' || kind === 'delete' ? 'alertdialog' : 'dialog'));
  const confirm = dialog.getByRole('button', { name: cases[kind].confirm });
  if (kind === 'rollback') expect(dialog.getByText(/will stop before rolling back/)).toBeTruthy();
  if (kind !== 'rollback') {
    expect(confirm.hasAttribute('disabled')).toBe(true);
    const input = dialog.getByRole('textbox', { name: kind === 'take' ? 'Snapshot name' : undefined });
    const text = { take: 'after-upgrade', delete: snapshot.name, restore: 'recovered-machine' }[kind];
    await user.type(input, text);
  }
  return { confirm, dialog };
}

describe('SnapshotsSection', () => {
  it('fails closed on a list error and retries to an empty state', async () => {
    let attempts = 0;
    const { user } = setup(() => ++attempts === 1 ? json({ error: 'Project unavailable' }, 404) : json([]));
    expect(await screen.findByText('Project unavailable')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Take snapshot' }).hasAttribute('disabled')).toBe(true);
    await user.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByText('No snapshots yet')).toBeTruthy();
  });

  it('takes a named snapshot with description and memory, and polls while the request is pending', async () => {
    const created = { ...snapshot, id: 'snap-2', name: 'after-upgrade' };
    let rows = [snapshot];
    let finish!: (response: Response) => void;
    const pending = new Promise<Response>((resolve) => { finish = resolve; });
    const { fetcher, user } = setup((request) => request.method === 'GET' ? json(rows) : pending);
    const { confirm, dialog } = await openAction(user, 'take');
    await user.type(dialog.getByRole('textbox', { name: 'Description (optional)' }), 'Upgrade complete');
    await user.click(dialog.getByRole('checkbox', { name: 'Include memory (RAM)' }));
    await user.click(confirm);
    await waitFor(() => expect(fetcher.mock.calls.filter(([request]) => (request as Request).method === 'GET')).toHaveLength(2), { timeout: 4000 });
    const write = fetcher.mock.calls.at(1)?.[0];
    if (!(write instanceof Request)) throw new Error('No snapshot write was sent.');
    expect(new URL(write.url).pathname).toBe(path);
    expect(write.method).toBe('POST');
    expect(await write.json()).toEqual({ name: 'after-upgrade', description: 'Upgrade complete', vmstate: true });
    rows = [snapshot, created];
    await act(async () => finish(json(created, 201)));
    expect(await screen.findByText(created.name)).toBeTruthy();
    expect(screen.getByText('Snapshot taken.')).toBeTruthy();
  }, 8000);

  it.each(['rollback', 'delete'] as const)('runs %s after confirmation and refreshes the list', async (kind) => {
    let rows = [snapshot];
    const { user, fetcher } = setup((request) => {
      if (request.method === 'GET') return json(rows);
      if (kind === 'rollback') return json({ message: 'The Virtual Machine was stopped before the roll back.' });
      rows = [];
      return new Response(null, { status: 204 });
    });
    const { confirm } = await openAction(user, kind);
    await user.click(confirm);
    expect(await screen.findByText(kind === 'rollback' ? /stopped before the roll back/ : 'Snapshot deleted.')).toBeTruthy();
    const sent = fetcher.mock.calls.map(([request]) => request as Request);
    expect(sent.map((request) => [request.method, new URL(request.url).pathname])).toEqual([
      ['GET', path], [cases[kind].method, cases[kind].url], ['GET', path],
    ]);
    if (kind === 'delete') expect(screen.queryByText(snapshot.name)).toBeNull();
  });

  it.each(['succeeded', 'failed'] as const)('tracks the queued restore until it has %s', async (status) => {
    const { user, fetcher } = setup((request) => {
      if (request.url.endsWith('/api/operations/op-1')) {
        return json({ status, error_message: 'The clone failed.' });
      }
      if (request.method === 'GET') return json([snapshot]);
      return json({ operation_id: 'op-1', resource_id: 'vm-2' }, 202);
    });
    const { confirm } = await openAction(user, 'restore');
    await user.click(confirm);
    expect(await screen.findByText('Restoring as a new Virtual Machine…')).toBeTruthy();
    expect(screen.queryByRole('link', { name: 'Open Virtual Machine' })).toBeNull();
    const write = fetcher.mock.calls.at(1)?.[0];
    if (!(write instanceof Request)) throw new Error('No snapshot write was sent.');
    expect(new URL(write.url).pathname).toBe(cases.restore.url);
    expect(write.method).toBe('POST');
    expect(await write.json()).toEqual({ name: 'recovered-machine' });
    if (status === 'succeeded') {
      const link = await screen.findByRole('link', { name: 'Open Virtual Machine' }, { timeout: 4000 });
      expect(link.getAttribute('href')).toBe('/compute/virtual-machines/vm-2');
    } else {
      expect(await screen.findByText('The clone failed.', {}, { timeout: 4000 })).toBeTruthy();
      expect(screen.queryByRole('link', { name: 'Open Virtual Machine' })).toBeNull();
    }
    expect(fetcher.mock.calls.filter(([request]) => (request as Request).url.endsWith(path))).toHaveLength(3);
  }, 8000);

  it.each([
    ['take', 409, 'Snapshot name already exists'],
    ['rollback', 502, 'Proxmox could not roll back'],
    ['delete', 409, 'Snapshot is in use by a restore'],
    ['restore', 422, 'Project quota exceeded'],
  ] as const)('keeps the %s dialog open and shows the API error', async (kind, status, error) => {
    const { user } = setup((request) => request.method === 'GET' ? json([snapshot]) : json({ error }, status));
    const { dialog, confirm } = await openAction(user, kind);
    await user.click(confirm);
    expect(await dialog.findByRole('alert')).toHaveProperty('textContent', error);
    expect(confirm.hasAttribute('disabled')).toBe(false);
  });

  it('blocks further writes after an ambiguous timeout', async () => {
    const { user } = setup((request) => request.method === 'GET' ? json([snapshot]) : json({ error: 'Proxmox task is still running' }, 504));
    const { confirm } = await openAction(user, 'rollback');
    await user.click(confirm);
    expect(await screen.findByText(/The outcome is unconfirmed/)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Take snapshot' }).hasAttribute('disabled')).toBe(true);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });
});
