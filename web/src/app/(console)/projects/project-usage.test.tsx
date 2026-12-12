// @vitest-environment jsdom
// Exercises quota states on the Projects page.

import { render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { components } from '@/api/schema';
import { ProjectProvider } from '@/components/shell/project-provider';
import ProjectsPage from './page';

vi.mock('next/navigation', () => ({ useRouter: () => ({ refresh: vi.fn() }) }));
afterEach(() => vi.unstubAllGlobals());

const project = { id: 'lab', name: 'Lab' };
const usage = {
  ...project,
  vms: 4,
  vcpu: 17,
  memory_mib: 1536,
  disk_gib: 30,
  pseudo_public_ips: 0,
  vpcs: 1,
  subnets: 1,
  quota: {
    max_vcpu: 20,
    max_memory_mib: 1024,
    max_disk_gib: null,
    max_pseudo_public_ips: 0,
    max_vpcs: null,
    max_subnets_per_vpc: null,
  },
} satisfies components['schemas']['ProjectUsageView'];

function renderPage() {
  render(<ProjectProvider projects={[project]}><ProjectsPage /></ProjectProvider>);
  return within(screen.getByRole('region', { name: 'Usage versus quota' }));
}

it('shows near-limit, over-limit, at-limit and unlimited metrics', async () => {
  const fetch = vi.fn(async (_request: Request) => Response.json(usage));
  vi.stubGlobal('fetch', fetch);
  const panel = renderPage();

  const vcpu = await panel.findByRole('progressbar', { name: 'vCPU' });
  expect(vcpu.getAttribute('aria-valuetext')).toBe('17 / 20, Near limit');
  expect(within(vcpu).getByText('Near limit')).toBeTruthy();
  const memory = panel.getByRole('progressbar', { name: 'Memory' });
  expect(memory.getAttribute('aria-valuetext')).toBe('1,536 / 1,024 MiB, Over limit');
  expect(memory.getAttribute('aria-valuenow')).toBe('100');
  expect(within(memory).getByText('Over limit')).toBeTruthy();
  const ips = panel.getByRole('progressbar', { name: 'Pseudo-public IPs' });
  expect(ips.getAttribute('aria-valuetext')).toBe('0 / 0, At limit');
  expect(panel.getByText('30 GiB used · Unlimited')).toBeTruthy();
  expect(fetch.mock.calls[0]?.[0].url).toMatch(/\/api\/projects\/lab\/usage$/);
});

it('shows disk over limit when live volumes raise usage above the disk quota', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => Response.json({
    ...usage, disk_gib: 110, quota: { ...usage.quota, max_disk_gib: 100 },
  })));
  const panel = renderPage();
  const disk = await panel.findByRole('progressbar', { name: 'Disk' });
  expect(disk.getAttribute('aria-valuetext')).toBe('110 / 100 GiB, Over limit');
  expect(within(disk).getByText('Over limit')).toBeTruthy();
});

it('shows every metric as unlimited when the project has no quota', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => Response.json({ ...usage, quota: null })));
  const panel = renderPage();
  expect(await panel.findByText('17 used · Unlimited')).toBeTruthy();
  expect(panel.getByText('1,536 MiB used · Unlimited')).toBeTruthy();
  expect(panel.getByText('30 GiB used · Unlimited')).toBeTruthy();
  expect(panel.getByText('0 used · Unlimited')).toBeTruthy();
  expect(panel.queryByRole('progressbar')).toBeNull();
  expect(panel.queryByText(/^(Near|At|Over) limit$/)).toBeNull();
});

it('shows an unavailable state when access is denied', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => Response.json({ error: 'Not found' }, { status: 404 })));
  const panel = renderPage();
  expect((await panel.findByRole('alert')).textContent).toBe('Project usage is unavailable.');
  expect(panel.queryByText(/Unlimited/)).toBeNull();
});
