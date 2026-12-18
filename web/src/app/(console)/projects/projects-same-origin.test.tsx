// @vitest-environment jsdom
// The Projects page reaches the API same-origin from the browser (create and delete),
// never through the absolute internal API URL, which the browser blocks cross-origin.

import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import ProjectsPage from './page';

vi.mock('next/navigation', () => ({ useRouter: () => ({ refresh: vi.fn() }) }));
afterEach(() => vi.unstubAllGlobals());

const project = { id: '0198a4b0-0000-7000-8000-000000000001', name: 'lab' };
const usage = {
  ...project,
  vms: 0,
  vcpu: 0,
  memory_mib: 0,
  disk_gib: 0,
  pseudo_public_ips: 0,
  vpcs: 0,
  subnets: 0,
  quota: {
    max_vcpu: null,
    max_memory_mib: null,
    max_disk_gib: null,
    max_pseudo_public_ips: null,
    max_vpcs: null,
    max_subnets_per_vpc: null,
  },
};

function stubFetch() {
  const calls: { method: string; url: string }[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string) => {
      const request = typeof input === 'string' ? new Request(input) : input;
      calls.push({ method: request.method, url: request.url });
      if (request.method === 'GET') return Response.json(usage);
      if (request.method === 'DELETE') return new Response(null, { status: 202 });
      return Response.json({ id: 'new', name: 'fresh' }, { status: 201 });
    }),
  );
  return calls;
}

function renderPage() {
  render(
    <ProjectProvider projects={[project]}>
      <ProjectsPage />
    </ProjectProvider>,
  );
}

function sameOrigin(url: string): boolean {
  const { origin, pathname } = new URL(url);
  return origin === window.location.origin && pathname.startsWith('/api/');
}

it('creates a project through a same-origin /api URL', async () => {
  const calls = stubFetch();
  renderPage();
  fireEvent.click(screen.getByRole('button', { name: 'New Project' }));
  const dialog = await screen.findByRole('dialog');
  fireEvent.change(within(dialog).getByRole('textbox', { name: 'Name' }), { target: { value: 'fresh' } });
  fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));

  await waitFor(() => expect(calls.some((call) => call.method === 'POST')).toBe(true));
  const post = calls.find((call) => call.method === 'POST');
  expect(sameOrigin(post?.url ?? '')).toBe(true);
  expect(post?.url).not.toContain('8080');
});

it('deletes a project through a same-origin /api URL', async () => {
  const calls = stubFetch();
  renderPage();
  const row = screen.getByRole('row', { name: /lab/ });
  fireEvent.click(within(row).getByRole('button', { name: 'Delete' }));
  const dialog = await screen.findByRole('alertdialog');
  fireEvent.change(within(dialog).getByRole('textbox'), { target: { value: 'lab' } });
  fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));

  await waitFor(() => expect(calls.some((call) => call.method === 'DELETE')).toBe(true));
  const del = calls.find((call) => call.method === 'DELETE');
  expect(sameOrigin(del?.url ?? '')).toBe(true);
  expect(del?.url).toContain(`/api/projects/${project.id}`);
});
