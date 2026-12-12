// @vitest-environment jsdom
// Verifies overview data, host capacity warnings, and partial API failures.

import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { prerender } from 'react-dom/static';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { components } from '@/api/schema';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import AdminPage from '../page';
import { Overview } from './overview';

vi.mock('react', async (importOriginal) => ({
  ...await importOriginal<typeof import('react')>(),
  Suspense: ({ children }: { children: React.ReactNode }) => children,
}));

vi.mock('next/headers', () => ({ cookies: async () => new Map() }));

afterEach(() => {
  vi.unstubAllGlobals();
});

const overview: components['schemas']['OverviewView'] = {
  projects: 2,
  vms: { total: 23, running: 18, stopped: 4, other: 1 },
  vpcs: 7,
  subnets: 44,
  subnet_slots: { used: 44, total: 256, free: 212, range: '172.16.0.0/16' },
  gateways: 5,
  hosts: [
    {
      id: 'node-1',
      name: 'node-1',
      maintenance: false,
      cpu_overcommit_ratio: 2,
      cpu_thread_limit: 50,
      cpu_threads: 64,
      memory_mib: 104 * 1024,
      vcpu_used: 84,
      vcpu_capacity: 100,
      memory_used_mib: 85 * 1024,
      memory_capacity_mib: 100 * 1024,
    },
    {
      id: 'node-2',
      name: 'node-2',
      maintenance: true,
      cpu_overcommit_ratio: 2,
      cpu_thread_limit: 50,
      cpu_threads: 64,
      memory_mib: 104 * 1024,
      vcpu_used: 105,
      vcpu_capacity: 100,
      memory_used_mib: 0,
      memory_capacity_mib: 0,
    },
  ],
};

const project: components['schemas']['ProjectUsageView'] = {
  id: 'lab',
  name: 'Lab',
  vms: 4,
  vcpu: 6,
  memory_mib: 1536,
  disk_gib: 80,
  vpcs: 1,
  subnets: 2,
  pseudo_public_ips: 0,
  quota: {
    max_vcpu: 12,
    max_memory_mib: 4096,
    max_disk_gib: null,
    max_vpcs: 0,
    max_pseudo_public_ips: null,
    max_subnets_per_vpc: null,
  },
};

function tile(label: string) {
  return within(screen.getByText(label, { selector: 'dt' }).closest('div')!);
}

describe('Administration overview', () => {
  it('keeps the admin links available when the overview API fails', async () => {
    vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
      const path = new URL(request.url).pathname;
      if (path === '/api/admin/overview') {
        return Response.json({ error: 'Service unavailable' }, { status: 503 });
      }
      expect(path).toBe('/api/admin/project-usage');
      return Response.json([project]);
    }));

    const { prelude } = await prerender(<AdminPage />);
    const container = document.createElement('div');
    container.innerHTML = await new Response(prelude).text();
    const page = within(container);

    expect(page.getByRole('heading', { name: 'Overview', level: 1 })).toBeTruthy();
    expect(page.getByRole('alert').textContent).toBe('Platform counts and host capacity could not be loaded.');
    expect(page.getByRole('grid', { name: 'Projects' })).toBeTruthy();
    expect(page.getByRole('link', { name: /^Users/ }).getAttribute('href')).toBe('/admin/users');
    expect(page.getByRole('link', { name: /^Sign-in providers/ }).getAttribute('href')).toBe('/admin/sign-in');
    expect(page.getByRole('link', { name: /^Image sources/ }).getAttribute('href')).toBe('/admin/images');
    expect(page.getByRole('link', { name: /^Shapes/ }).getAttribute('href')).toBe('/admin/shapes');
    expect(page.getByRole('link', { name: /^IP pools/ }).getAttribute('href')).toBe('/admin/ip-pools');
  });

  it('shows the project usage error alongside the available host capacity', () => {
    render(<Overview overview={overview} projects={undefined} />);

    const projects = within(screen.getByRole('region', { name: 'Projects' }));
    expect(projects.getByRole('alert').textContent).toBe('Project usage could not be loaded.');
    expect(screen.getByRole('grid', { name: 'Hosts' })).toBeTruthy();
  });

  it('renders the summary and platform counts', async () => {
    render(<Overview overview={overview} projects={[project]} />);

    expect(screen.getByText('2 hosts · 2 projects · 23 Virtual Machines')).toBeTruthy();
    expect(tile('Projects').getByText('2')).toBeTruthy();
    expect(tile('Virtual Machines').getByText('23')).toBeTruthy();
    expect(tile('Virtual Machines').getByText('18 running · 4 stopped · 1 other')).toBeTruthy();
    expect(tile('VPCs').getByText('7')).toBeTruthy();
    expect(tile('Subnets').getByText('44 of 256')).toBeTruthy();
    expect(tile('Subnets').getByText('212 /24s left')).toBeTruthy();
    expect(tile('Gateways').getByText('5')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows a maximum only for fields with a quota, including zero', () => {
    render(<Overview overview={overview} projects={[
      project,
      { ...project, id: 'web', name: 'Web', quota: null },
    ]} />);

    const table = within(screen.getByRole('grid', { name: 'Projects' }));
    const lab = within(table.getByRole('row', { name: /^Lab/ }));
    const web = within(table.getByRole('row', { name: /^Web/ }));
    expect(lab.getAllByRole('gridcell').map((cell) => cell.textContent)).toEqual([
      '4', '6 / 12', '1.5 GiB / 4 GiB', '80 GiB', '1 / 0', 'Edit quota',
    ]);
    expect(web.getAllByRole('gridcell').map((cell) => cell.textContent)).toEqual([
      '4', '6', '1.5 GiB', '80 GiB', '1', 'Edit quota',
    ]);
  });

  it('saves empty limits as null, converts memory, and warns below usage', async () => {
    const user = userEvent.setup();
    const fetchMock = vi.fn(async (request: Request) => {
      expect(request.method).toBe('PUT');
      expect(new URL(request.url).pathname).toBe('/api/admin/projects/lab/quota');
      expect(await request.json()).toEqual({
        max_vcpu: null, max_memory_mib: 2048, max_disk_gib: null,
        max_vpcs: 0, max_subnets_per_vpc: null, max_pseudo_public_ips: null,
      });
      return Response.json(project);
    });
    vi.stubGlobal('fetch', fetchMock);
    render(<Overview overview={overview} projects={[project]} />);
    await user.click(screen.getByRole('button', { name: 'Edit quota for Lab' }));
    const dialog = within(screen.getByRole('dialog'));
    expect(dialog.getByText(/blocks new resources; nothing running stops/)).toBeTruthy();
    await user.clear(dialog.getByLabelText('vCPU', { selector: 'input' }));
    const memory = dialog.getByLabelText('Memory (GiB)', { selector: 'input' });
    await user.clear(memory);
    await user.type(memory, '2');
    await user.click(dialog.getByRole('button', { name: 'Save' }));
    expect(fetchMock).toHaveBeenCalledOnce();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('removes every quota limit', async () => {
    const user = userEvent.setup();
    const fetchMock = vi.fn(async (request: Request) => {
      expect(Object.values(await request.json())).toEqual([null, null, null, null, null, null]);
      return Response.json(project);
    });
    vi.stubGlobal('fetch', fetchMock);
    render(<Overview overview={overview} projects={[project]} />);
    await user.click(screen.getByRole('button', { name: 'Edit quota for Lab' }));
    await user.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Remove quota' }));
    expect(fetchMock).toHaveBeenCalledOnce();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('warns at 85 percent and caps the fill when usage exceeds capacity', () => {
    render(<Overview overview={overview} projects={[]} />);

    const table = within(screen.getByRole('grid', { name: 'Hosts' }));
    const firstHost = within(table.getByRole('row', { name: /^node-1/ }));
    const secondHost = within(table.getByRole('row', { name: /^node-2/ }));
    expect(firstHost.getByText('Accepting')).toBeTruthy();
    expect(secondHost.getByText('Maintenance')).toBeTruthy();

    const cpu = firstHost.getByRole('progressbar', { name: 'vCPU' });
    const memory = firstHost.getByRole('progressbar', { name: 'Memory' });
    expect(cpu.getAttribute('aria-valuetext')).toBe('84 of 100');
    expect(cpu.querySelector('[style]')?.classList.contains('bg-(--ui-btn)')).toBe(true);
    expect(memory.getAttribute('aria-valuetext')).toBe('85 of 100 GiB, high usage');
    expect(memory.querySelector('[style]')?.classList.contains('bg-(--ui-warning)')).toBe(true);

    const overCapacity = secondHost.getByRole('progressbar', { name: 'vCPU' });
    expect(overCapacity.getAttribute('aria-valuenow')).toBe('100');
    expect(overCapacity.getAttribute('aria-valuetext')).toBe('105 of 100, high usage');
    expect(secondHost.getByRole('progressbar', { name: 'Memory' }).getAttribute('aria-valuenow')).toBe('0');
  });
});
