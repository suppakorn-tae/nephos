// @vitest-environment jsdom
// Component coverage of the personal token lifecycle.

import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import type { components } from '@/api/schema';
import { TokensClient } from './tokens-client';

const active: components['schemas']['ApiTokenView'] = {
  id: '11111111-1111-7111-8111-111111111111',
  name: 'Build script',
  created_at: '2026-01-01T00:00:00Z',
  expires_at: '2099-01-01T00:00:00Z',
  last_used_at: null,
  revoked_at: null,
};
const expired = { ...active, id: 'expired', name: 'Old script', expires_at: '2026-02-01T00:00:00Z' };
const revoked = { ...expired, id: 'revoked', name: 'Retired script', revoked_at: '2026-01-02T00:00:00Z' };

afterEach(() => vi.unstubAllGlobals());

it('shows a new token once, copies it, and discards it when the dialog closes', async () => {
  const user = userEvent.setup();
  const clipboard = vi.spyOn(navigator.clipboard, 'writeText');
  const secret = 'fixture-one-time-token';
  const create = vi.fn();
  let rows: typeof active[] = [];
  vi.stubGlobal('fetch', async (request: Request) => {
    expect(new URL(request.url).pathname).toBe('/api/profile/tokens');
    if (request.method === 'POST') {
      create(await request.json());
      rows = [active];
      return Response.json({ id: active.id, name: active.name, expires_at: active.expires_at, token: secret }, { status: 201 });
    }
    return Response.json(rows);
  });

  render(<TokensClient />);
  await screen.findByText('No API tokens yet');
  const trigger = screen.getByRole('button', { name: 'Create token' });
  trigger.focus();
  await user.keyboard('{Enter}');
  const dialog = within(await screen.findByRole('dialog', { name: 'Create token' }));
  const name = dialog.getByRole('textbox', { name: 'Name' });
  const submit = dialog.getByRole('button', { name: 'Create token' });
  expect(document.activeElement).toBe(name);
  expect(dialog.getByRole('button', { name: /Expiry/ }).textContent).toContain('30 days');

  await user.type(name, '   ');
  await user.click(submit);
  expect(dialog.getByText('Enter a name with 1 to 64 characters.')).toBeTruthy();
  expect(create).not.toHaveBeenCalled();

  await user.clear(name);
  await user.type(name, 'x'.repeat(65));
  await user.click(submit);
  expect(create).not.toHaveBeenCalled();

  await user.clear(name);
  await user.type(name, '  Build script  ');
  await user.click(submit);
  const result = within(await screen.findByRole('dialog', { name: 'API token created' }));
  expect(create).toHaveBeenCalledExactlyOnceWith({ name: 'Build script', expires_in_days: 30 });
  expect(result.getByText("Copy it now. You won't see it again.")).toBeTruthy();
  const field = result.getByRole<HTMLInputElement>('textbox', { name: 'Token' });
  expect(field.value).toBe(secret);
  expect(field.readOnly).toBe(true);
  await user.click(result.getByRole('button', { name: 'Copy' }));
  expect(clipboard).toHaveBeenCalledExactlyOnceWith(secret);
  expect(await result.findByText('Token copied.')).toBeTruthy();

  await user.keyboard('{Escape}');
  await waitFor(() => expect(screen.queryByDisplayValue(secret)).toBeNull());
  await screen.findByText('Build script');
  await waitFor(() => expect(document.activeElement).toBe(trigger));
  await user.keyboard('{Enter}');
  expect(await screen.findByRole('dialog', { name: 'Create token' })).toBeTruthy();
  expect(screen.queryByDisplayValue(secret)).toBeNull();
});

it('asks before revoking, keeps the dialog open on failure, and refreshes on success', async () => {
  const user = userEvent.setup();
  const remove = vi.fn()
    .mockReturnValueOnce(Response.json({}, { status: 500 }))
    .mockImplementationOnce(() => {
      row = { ...active, revoked_at: '2026-01-02T00:00:00Z' };
      return new Response(null, { status: 204 });
    });
  let row = active;
  vi.stubGlobal('fetch', async (request: Request) => request.method === 'DELETE'
    ? remove(new URL(request.url).pathname)
    : Response.json([row]));

  render(<TokensClient />);
  const revoke = await screen.findByRole('button', { name: 'Revoke Build script' });
  await user.click(revoke);
  let dialog = within(await screen.findByRole('alertdialog', { name: 'Revoke API token' }));
  expect(remove).not.toHaveBeenCalled();
  await user.click(dialog.getByRole('button', { name: 'Cancel' }));
  expect(remove).not.toHaveBeenCalled();

  await user.click(revoke);
  dialog = within(await screen.findByRole('alertdialog', { name: 'Revoke API token' }));
  await user.click(dialog.getByRole('button', { name: 'Revoke' }));
  await dialog.findByRole('alert');
  expect(dialog.getByRole('alert').textContent).toBe('Could not revoke the token. Try again.');
  await user.click(dialog.getByRole('button', { name: 'Revoke' }));
  expect(await screen.findByText('Revoked')).toBeTruthy();
  expect(remove.mock.calls).toEqual(Array.from({ length: 2 }, () => [`/api/profile/tokens/${active.id}`]));
  expect(screen.queryByRole('button', { name: 'Revoke Build script' })).toBeNull();
});

it('maps status labels to each token and gives revoked precedence over expired', async () => {
  vi.stubGlobal('fetch', async () => Response.json([active, expired, revoked]));
  render(<TokensClient />);
  const grid = within(await screen.findByRole('grid', { name: 'API tokens' }));
  for (const [token, label] of [[active, 'Active'], [expired, 'Expired'], [revoked, 'Revoked']] as const) {
    const row = within(await grid.findByRole('row', { name: token.name }));
    expect(row.getByText(label)).toBeTruthy();
  }
  expect(grid.getAllByRole('button', { name: /Revoke/ })).toHaveLength(1);
});

it('shows loading and list errors, and retries to an empty state', async () => {
  const user = userEvent.setup();
  const load = vi.fn()
    .mockResolvedValueOnce(Response.json({}, { status: 500 }))
    .mockResolvedValueOnce(Response.json([]));
  vi.stubGlobal('fetch', load);
  render(<TokensClient />);
  expect(screen.getByRole('status', { name: 'Loading' })).toBeTruthy();
  expect((await screen.findByRole('alert')).textContent).toBe('Could not load API tokens.');
  await user.click(screen.getByRole('button', { name: 'Retry' }));
  expect(await screen.findByText('No API tokens yet')).toBeTruthy();
});
