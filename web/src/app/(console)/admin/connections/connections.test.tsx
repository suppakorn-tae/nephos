// @vitest-environment jsdom
// Tests administrator connection operations and credential handling.
import { render, screen, within, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { Connections } from './connections';

afterEach(() => vi.unstubAllGlobals());

it('validates and creates a Cloudflare connection without displaying its token', async () => {
  const user = userEvent.setup();
  let created = false;
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    if (request.method === 'POST') {
      expect(await request.json()).toEqual({ name: 'Example', account_id: 'account', api_token: 'secret-token' });
      created = true;
      return Response.json({ id: 'c', name: 'Example', account_id: 'account', zones: [] }, { status: 201 });
    }
    return Response.json(request.url.includes('cloudflare') && created ? [{ id: 'c', name: 'Example', account_id: 'account', zones: [] }] : []);
  }));
  render(<Connections />);
  await screen.findByText('No Cloudflare connections.');
  await user.click(screen.getByRole('button', { name: 'Add Cloudflare connection' }));
  await user.click(screen.getByRole('button', { name: 'Create connection' }));
  expect(screen.getAllByText('This field is required.')).toHaveLength(3);
  await user.type(screen.getByLabelText('Name'), 'Example');
  await user.type(screen.getByLabelText('Account ID'), 'account');
  await user.type(screen.getByLabelText('API token'), 'secret-token');
  await user.click(screen.getByRole('button', { name: 'Create connection' }));
  expect(await screen.findByText('Account ID: account')).toBeTruthy();
  expect(screen.queryByText('secret-token')).toBeNull();
  expect(screen.queryByLabelText('API token')).toBeNull();
});

it('syncs and selects a default zone and confirms deletion with conflict handling', async () => {
  const user = userEvent.setup();
  let deleted = false;
  let conflict = true;
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json(request.url.includes('cloudflare') && !deleted ? [{ id: 'c', name: 'Example', account_id: 'account', zones: [{ id: 'z', name: 'example.com', is_default: false }] }] : []);
    if (request.method === 'DELETE') {
      if (conflict) { conflict = false; return Response.json({ error: 'Connection is in use' }, { status: 409 }); }
      deleted = true;
    }
    return new Response(null, { status: 204 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<Connections />);
  await screen.findByText('example.com');
  await user.click(screen.getByRole('button', { name: 'Sync zones' }));
  await waitFor(() => expect(fetch.mock.calls.some(([request]) => request.url.endsWith('/c/sync'))).toBe(true));
  await user.click(screen.getByRole('button', { name: 'Set default' }));
  await waitFor(() => expect(fetch.mock.calls.some(([request]) => request.url.endsWith('/z/default'))).toBe(true));
  await user.click(screen.getByRole('button', { name: 'Delete' }));
  const dialog = screen.getByRole('alertdialog');
  await user.type(within(dialog).getByRole('textbox', { name: 'Type Example to confirm' }), 'Example');
  await user.click(within(dialog).getByRole('button', { name: 'Delete connection' }));
  expect(await screen.findByText('Connection is in use')).toBeTruthy();
  await user.click(within(dialog).getByRole('button', { name: 'Delete connection' }));
  expect(await screen.findByText('No Cloudflare connections.')).toBeTruthy();
});

it('creates and deletes a Tailscale connection without exposing its secret', async () => {
  const user = userEvent.setup();
  let created = false;
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    if (request.method === 'POST') {
      expect(await request.json()).toMatchObject({ name: 'Tailnet', tailnet: 'example.com', oauth_client_id: 'client', oauth_client_secret: 'private-secret' });
      created = true; return Response.json({}, { status: 201 });
    }
    if (request.method === 'DELETE') { created = false; return new Response(null, { status: 204 }); }
    return Response.json(request.url.includes('tailscale') && created ? [{ id: 't', name: 'Tailnet', tailnet: 'example.com', device_tag: 'tag:nephos', project_id: null }] : []);
  }));
  render(<Connections />);
  await screen.findByText('No Tailscale connections.');
  await user.click(screen.getByRole('button', { name: 'Add Tailscale connection' }));
  await user.click(screen.getByRole('button', { name: 'Create connection' }));
  expect(screen.getAllByText('This field is required.')).toHaveLength(4);
  for (const [label, value] of [['Name', 'Tailnet'], ['Tailnet', 'example.com'], ['OAuth client ID', 'client'], ['OAuth client secret', 'private-secret']] as const) await user.type(screen.getByLabelText(label), value);
  await user.click(screen.getByRole('button', { name: 'Create connection' }));
  expect(await screen.findByText(/example.com · tag:nephos/)).toBeTruthy();
  expect(screen.queryByLabelText('OAuth client secret')).toBeNull();
  await user.click(screen.getByRole('button', { name: 'Delete' }));
  const dialog = screen.getByRole('alertdialog');
  await user.type(within(dialog).getByRole('textbox', { name: 'Type Tailnet to confirm' }), 'Tailnet');
  await user.click(within(dialog).getByRole('button', { name: 'Delete connection' }));
  expect(await screen.findByText('No Tailscale connections.')).toBeTruthy();
});
