// @vitest-environment jsdom
// Covers the admin Hosts page and capacity edit workflow.

import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import type { components } from '@/api/schema';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import HostsPage from './page';
import { HostsTable } from './hosts-table';

vi.mock('next/headers', () => ({ cookies: async () => new Map() }));
const { refresh } = vi.hoisted(() => ({ refresh: vi.fn() }));
vi.mock('next/navigation', () => ({ useRouter: () => ({ refresh }) }));

afterEach(() => {
  vi.unstubAllGlobals();
  refresh.mockClear();
});

const host: components['schemas']['HostCapacityView'] = {
  id: 'node-1',
  name: 'node-1',
  maintenance: false,
  cpu_overcommit_ratio: 1.5,
  cpu_thread_limit: 32,
  cpu_threads: 40,
  memory_mib: 128 * 1024,
  vcpu_used: 40,
  vcpu_capacity: 48,
  memory_used_mib: 70 * 1024,
  memory_capacity_mib: 124 * 1024,
};

it('lists hosts from the overview with placement status, ratio and capacity bars', async () => {
  const fetch = vi.fn(async (request: Request) => {
    expect(new URL(request.url).pathname).toBe('/api/admin/overview');
    return Response.json({
      hosts: [host, { ...host, id: 'node-2', name: 'node-2', maintenance: true }],
    });
  });
  vi.stubGlobal('fetch', fetch);
  const { container } = render(await HostsPage());
  expect(fetch).toHaveBeenCalledOnce();
  const row = within(screen.getByRole('row', { name: /node-1/ }));
  expect(row.getByText('Accepting')).toBeTruthy();
  expect(row.getByText('1.5×')).toBeTruthy();
  expect(row.getByRole('progressbar', { name: 'vCPU for node-1' }).getAttribute('aria-valuetext'))
    .toBe('40 of 48');
  expect(row.getByRole('progressbar', { name: 'Memory for node-1' }).getAttribute('aria-valuetext'))
    .toBe('70 of 124 GiB');
  expect(within(screen.getByRole('row', { name: /node-2/ })).getByText('Draining')).toBeTruthy();
  await expectNoA11yViolations(container);
});

it('updates the vCPU preview and rounds the lowest ratio up as the thread limit changes', async () => {
  const user = userEvent.setup();
  render(<HostsTable hosts={[host]} />);
  await user.click(screen.getByRole('button', { name: 'Edit node-1' }));
  const panel = screen.getByRole('dialog', { name: 'Host node-1' });
  expect(within(panel).getByText('32 threads × 1.5 = 48 vCPU')).toBeTruthy();
  expect(within(panel).getByText('Lowest allowed now: 1.25×')).toBeTruthy();
  const ratio = within(panel).getByRole('textbox', { name: 'CPU overcommit ratio' });
  await user.clear(ratio);
  await user.type(ratio, '2');
  expect(within(panel).getByText('32 threads × 2 = 64 vCPU')).toBeTruthy();
  const threads = within(panel).getByRole('textbox', { name: 'Nephos may use (threads)' });
  await user.clear(threads);
  await user.type(threads, '30');
  expect(within(panel).getByText('30 threads × 2 = 60 vCPU')).toBeTruthy();
  expect(within(panel).getByText('Lowest allowed now: 1.34×')).toBeTruthy();
  await expectNoA11yViolations(panel);
});

it('shows the API validation message inline and leaves the draft open', async () => {
  const user = userEvent.setup();
  const error = 'ratio too low: 40 vCPU are already given out; minimum is 1.25×';
  const fetch = vi.fn(async (request: Request) => {
    expect(request.method).toBe('PATCH');
    expect(new URL(request.url).pathname).toBe('/api/admin/hosts/node-1');
    expect(await request.json()).toEqual({ cpu_overcommit_ratio: 1 });
    return Response.json({ error }, { status: 400 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<HostsTable hosts={[host]} />);
  await user.click(screen.getByRole('button', { name: 'Edit node-1' }));
  const ratio = screen.getByRole('textbox', { name: 'CPU overcommit ratio' });
  await user.clear(ratio);
  await user.type(ratio, '1');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect((await screen.findByRole('alert')).textContent).toBe(error);
  expect(screen.getByRole('dialog')).toBeTruthy();
  expect((ratio as HTMLInputElement).value).toBe('1');
  expect(refresh).not.toHaveBeenCalled();
});

it('saves changed limits and placement state, then refreshes the table', async () => {
  const user = userEvent.setup();
  const fetch = vi.fn(async (request: Request) => {
    expect(await request.json()).toEqual({
      cpu_thread_limit: 30,
      memory_limit_mib: 100.5 * 1024,
      maintenance: true,
    });
    return new Response(null, { status: 204 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<HostsTable hosts={[host]} />);
  await user.click(screen.getByRole('button', { name: 'Edit node-1' }));
  const threads = screen.getByRole('textbox', { name: 'Nephos may use (threads)' });
  await user.clear(threads);
  await user.type(threads, '30');
  const memory = screen.getByRole('textbox', { name: 'Nephos may use (GiB memory)' });
  await user.clear(memory);
  await user.type(memory, '100.5');
  await user.click(screen.getByRole('switch', { name: 'Accept new Virtual Machines' }));
  expect(screen.getByText('Draining')).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Save' }));
  await waitFor(() => expect(refresh).toHaveBeenCalledOnce());
  expect(screen.queryByRole('dialog')).toBeNull();
});

it('shows the exit priority in the table, "No" for an unmarked host', () => {
  render(<HostsTable hosts={[{ ...host, exit_priority: 105 }, { ...host, id: 'node-2', name: 'node-2' }]} />);
  expect(within(screen.getByRole('row', { name: /node-1/ })).getByText('Priority 105')).toBeTruthy();
  expect(within(screen.getByRole('row', { name: /node-2/ })).getByText('No')).toBeTruthy();
});

it('marks a host as an exit node with a priority', async () => {
  const user = userEvent.setup();
  const fetch = vi.fn(async (request: Request) => {
    expect(request.method).toBe('PUT');
    expect(new URL(request.url).pathname).toBe('/api/admin/hosts/node-1/exit-priority');
    expect(await request.json()).toEqual({ exit_priority: 105 });
    return new Response(null, { status: 204 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<HostsTable hosts={[host]} />);
  await user.click(screen.getByRole('button', { name: 'Edit node-1' }));
  await user.click(screen.getByRole('switch', { name: 'Use as an exit node' }));
  const priority = screen.getByRole('textbox', { name: 'Exit priority' });
  await user.clear(priority);
  await user.type(priority, '255');
  expect(screen.getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(true);
  await user.clear(priority);
  await user.type(priority, '105');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  await waitFor(() => expect(refresh).toHaveBeenCalledOnce());
  expect(fetch).toHaveBeenCalledOnce();
});

it('clears the exit mark and shows the API error when it fails', async () => {
  const user = userEvent.setup();
  const fetch = vi.fn(async (request: Request) => {
    expect(request.method).toBe('DELETE');
    expect(new URL(request.url).pathname).toBe('/api/admin/hosts/node-1/exit-priority');
    return Response.json({ error: 'no host has this id' }, { status: 404 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<HostsTable hosts={[{ ...host, exit_priority: 105 }]} />);
  await user.click(screen.getByRole('button', { name: 'Edit node-1' }));
  expect(screen.getByRole('textbox', { name: 'Exit priority' })).toBeTruthy();
  await user.click(screen.getByRole('switch', { name: 'Use as an exit node' }));
  expect(screen.queryByRole('textbox', { name: 'Exit priority' })).toBeNull();
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect((await screen.findByRole('alert')).textContent).toBe('no host has this id');
  expect(refresh).not.toHaveBeenCalled();
});
