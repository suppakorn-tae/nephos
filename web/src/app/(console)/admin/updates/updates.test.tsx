// @vitest-environment jsdom
// Verifies versions, the status line, Check now, the Update flow and the active-run banner.
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { Updates, type UpdatesOverview } from './updates';
import { compareVersions } from './version';

const push = vi.fn();
vi.mock('next/navigation', () => ({ useRouter: () => ({ push, refresh: vi.fn() }) }));

const release = { version: '0.10.0', published_at: '2026-12-01T10:00:00Z', notes: 'Line one\nLine two <b>x</b>' };
const base: UpdatesOverview = {
  panel_version: '0.9.0',
  agents: [
    { host_id: 'h1', name: 'node-1', agent_version: '0.9.0', agent_seen_at: '2026-12-15T10:00:00Z' },
    { host_id: 'h2', name: 'node-2', agent_version: '0.10.0', agent_seen_at: '2026-12-15T10:00:00Z' },
    { host_id: 'h3', name: 'node-3', agent_version: null, agent_seen_at: null },
  ],
  latest_release: release,
  active_run: null,
};
const run = {
  id: 'r1', target_version: '0.10.0', started_at: '2026-12-16T10:00:00Z', updated_at: '2026-12-16T10:00:00Z',
  started_by: 'u1', state: 'running', steps: {},
};

beforeEach(() => push.mockClear());
afterEach(() => { vi.unstubAllGlobals(); });

function mockFetch(status: number, body?: unknown) {
  const fetch = vi.fn(async (_request: Request) => body === undefined ? new Response(null, { status }) : Response.json(body, { status }));
  vi.stubGlobal('fetch', fetch);
  return fetch;
}
const url = (fetch: ReturnType<typeof mockFetch>) => new URL((fetch.mock.calls[0]![0] as Request).url).pathname;

it('compares versions numerically', () => {
  expect(compareVersions('0.10.0', '0.9.0')).toBeGreaterThan(0);
  expect(compareVersions('v1.2', '1.2.0')).toBe(0);
  expect(compareVersions('1.0.0-rc.1', '1.0.0')).toBeLessThan(0);
  expect(compareVersions(null, '0.1.0')).toBeLessThan(0);
});

it('says Up to date when no release is newer', () => {
  render(<Updates initialOverview={{ ...base, panel_version: '0.10.0' }} />);
  expect(screen.getByText('Up to date')).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Update' })).toBeNull();
});

it('says Up to date when there is no release', () => {
  render(<Updates initialOverview={{ ...base, latest_release: null }} />);
  expect(screen.getByText('Up to date')).toBeTruthy();
});

it('shows versions, notes as text and marks older agents', () => {
  render(<Updates initialOverview={base} />);
  expect(screen.getByText('Update available')).toBeTruthy();
  expect(screen.getByText('Not reported')).toBeTruthy();
  expect(screen.getByText(/Line one/).textContent).toContain('<b>x</b>');
  expect(within(screen.getByRole('row', { name: /node-1/ })).getByText('Behind')).toBeTruthy();
  expect(within(screen.getByRole('row', { name: /node-2/ })).queryByText('Behind')).toBeNull();
  expect(within(screen.getByRole('row', { name: /node-3/ })).queryByText('Behind')).toBeNull();
});

it('checks and updates the release in place', async () => {
  const fetch = mockFetch(200, { latest_release: { ...release, version: '0.11.0' } });
  render(<Updates initialOverview={base} />);
  await userEvent.setup().click(screen.getByRole('button', { name: 'Check now' }));
  await waitFor(() => expect(screen.getByText('0.11.0')).toBeTruthy());
  expect(url(fetch)).toBe('/api/admin/updates/check');
});

it('shows an alert when the check fails', async () => {
  mockFetch(502, { error: 'Feed unreachable' });
  render(<Updates initialOverview={base} />);
  await userEvent.setup().click(screen.getByRole('button', { name: 'Check now' }));
  expect((await screen.findByRole('alert')).textContent).toBe('Feed unreachable');
});

it('shows an alert on a network error', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('offline'); }));
  render(<Updates initialOverview={base} />);
  await userEvent.setup().click(screen.getByRole('button', { name: 'Check now' }));
  expect((await screen.findByRole('alert')).textContent).toContain('Could not check');
});

async function confirmUpdate() {
  const user = userEvent.setup();
  await user.click(screen.getByRole('button', { name: 'Update' }));
  const dialog = await screen.findByRole('dialog');
  expect(dialog.textContent).toContain('0.10.0');
  expect(dialog.textContent).toContain('restarts');
  await user.click(within(dialog).getByRole('button', { name: 'Start update' }));
}

it('starts a run and opens the run view', async () => {
  const fetch = mockFetch(201, run);
  render(<Updates initialOverview={base} />);
  await confirmUpdate();
  await waitFor(() => expect(push).toHaveBeenCalledWith('/admin/updates/run'));
  const request = fetch.mock.calls[0]![0] as Request;
  expect(new URL(request.url).pathname).toBe('/api/admin/updates/runs');
  expect(await request.clone().json()).toEqual({ target_version: '0.10.0' });
});

it('opens the run view when a run is already active (409)', async () => {
  mockFetch(409, { error: 'A run is active' });
  render(<Updates initialOverview={base} />);
  await confirmUpdate();
  await waitFor(() => expect(push).toHaveBeenCalledWith('/admin/updates/run'));
});

it('shows an inline error for an unknown release (422)', async () => {
  mockFetch(422, { error: 'Unknown release' });
  render(<Updates initialOverview={base} />);
  await confirmUpdate();
  expect((await screen.findByRole('alert')).textContent).toBe('Unknown release');
  expect(push).not.toHaveBeenCalled();
});

it('shows the active-run banner instead of the Update button', () => {
  render(<Updates initialOverview={{ ...base, active_run: run }} />);
  expect(screen.getByText('An update to 0.10.0 is in progress')).toBeTruthy();
  expect(screen.getByRole('link', { name: 'View the update run' }).getAttribute('href')).toBe('/admin/updates/run');
  expect(screen.queryByRole('button', { name: 'Update' })).toBeNull();
});

it('shows an alert when the overview failed to load', () => {
  render(<Updates initialOverview={undefined} />);
  expect(screen.getByRole('alert').textContent).toBe('Updates could not be loaded.');
});
