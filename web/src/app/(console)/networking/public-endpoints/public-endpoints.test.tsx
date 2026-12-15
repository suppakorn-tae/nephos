// @vitest-environment jsdom
// Exercises publishing and unpublishing through the public route API client.

import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, assert, expect, it, vi } from 'vitest';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { VmDetail } from '../../compute/virtual-machines/[vmId]/vm-detail';
import { fakeApi, PROJECT, Providers, view } from '../../compute/virtual-machines/test-support';
import { PublishedRoutes } from './published-routes';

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

const routesPath = `/api/projects/${PROJECT.id}/route`;
const accepted = () => Response.json({ resource_id: 'route-1' }, { status: 202 });

it.each(['', 'app.example.com'])('publishes a route with hostname "%s"', async (hostname) => {
  const fetch = vi.fn(async (request: Request) => {
    if (new URL(request.url).pathname !== routesPath) return Response.json([]);
    return accepted();
  });
  vi.stubGlobal('fetch', fetch);
  const user = userEvent.setup();
  render(<VmDetail api={fakeApi()} />, { wrapper: Providers });

  const trigger = await screen.findByRole('button', { name: 'Make public' });
  trigger.focus();
  await user.keyboard('{Enter}');
  const dialog = within(screen.getByRole('dialog', { name: 'Make public' }));
  const port = dialog.getByRole('textbox', { name: 'Port' });
  expect(document.activeElement).toBe(port);
  expect(dialog.getByText('Leave blank to use dev-1-demo.<apps-domain>.')).toBeTruthy();
  await user.keyboard('8080');
  if (hostname) await user.type(dialog.getByRole('textbox', { name: 'Hostname (optional)' }), hostname);
  await user.click(dialog.getByRole('button', { name: 'Publish route' }));
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  const posts = fetch.mock.calls.map(([request]) => request).filter((request) => request.method === 'POST');
  expect(posts).toHaveLength(1);
  const [post] = posts;
  assert(post);
  expect(new URL(post.url).pathname).toBe(routesPath);
  expect(await post.json()).toEqual({
    parent_id: 'vm-1',
    spec: { vm_id: 'vm-1', port: 8080, ...(hostname ? { hostname } : {}) },
  });
  expect(document.activeElement).toBe(trigger);
});

it.each([
  [409, 'This hostname is already published.'],
  [422, 'This hostname is outside the project’s allowed zones.'],
])('keeps the dialog open and displays the %s create error', async (status, error) => {
  vi.stubGlobal('fetch', vi.fn(async (request: Request) =>
    request.method === 'POST' ? Response.json({ error }, { status }) : Response.json([]),
  ));
  const user = userEvent.setup();
  render(<VmDetail api={fakeApi()} />, { wrapper: Providers });
  await user.click(await screen.findByRole('button', { name: 'Make public' }));
  const dialog = within(screen.getByRole('dialog', { name: 'Make public' }));
  const port = dialog.getByRole<HTMLInputElement>('textbox', { name: 'Port' });
  const hostname = dialog.getByRole<HTMLInputElement>('textbox', { name: 'Hostname (optional)' });
  await user.type(port, '443');
  await user.type(hostname, 'app.example.com');
  await user.click(dialog.getByRole('button', { name: 'Publish route' }));
  expect((await dialog.findByRole('alert')).textContent).toBe(error);
  expect(port.value).toBe('443');
  expect(hostname.value).toBe('app.example.com');
});

it('requests unpublication and shows the empty state after the route is removed', async () => {
  const row = view({ id: 'route-1', kind: 'route', name: 'route-generated', parent_id: 'vm-1' });
  let phase = 'ready';
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === 'DELETE') {
      phase = 'deleting';
      return accepted();
    }
    if (request.url.endsWith('/route-1')) {
      return Response.json({ ...row, phase, conditions: [], spec: { hostname: 'app.example.com', port: 8080 } });
    }
    return Response.json(phase === 'removed' ? [] : [{ ...row, phase }]);
  });
  vi.stubGlobal('fetch', fetch);
  const user = userEvent.setup();
  render(<PublishedRoutes />, { wrapper: Providers });
  expect(await screen.findByText('Port 8080 · Public')).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Make private: app.example.com' }));
  const dialog = within(screen.getByRole('dialog', { name: 'Make route private?' }));
  expect(fetch.mock.calls.some(([request]) => request.method === 'DELETE')).toBe(false);
  await user.click(dialog.getByRole('button', { name: 'Make private' }));
  expect(await screen.findByText('Port 8080 · Making private')).toBeTruthy();
  const deletes = fetch.mock.calls.map(([request]) => request).filter((request) => request.method === 'DELETE');
  expect(deletes.map((request) => new URL(request.url).pathname)).toEqual([`${routesPath}/route-1`]);

  phase = 'removed';
  act(() => {
    FakeEventSource.last.open();
    FakeEventSource.last.emit('resource', '{}', '1');
  });
  expect(await screen.findByText(/No published routes/)).toBeTruthy();
});

it('shows an empty list for a project with no routes', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => Response.json([])));
  render(<PublishedRoutes />, { wrapper: Providers });
  expect(await screen.findByText(/No published routes/)).toBeTruthy();
  expect(screen.queryByRole('button', { name: /Make private/ })).toBeNull();
});
