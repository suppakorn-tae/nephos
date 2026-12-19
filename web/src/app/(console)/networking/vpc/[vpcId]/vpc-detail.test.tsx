// @vitest-environment jsdom
// The subnet table renders exactly what the API returns for the VPC: a row per
// subnet, or the empty state while the engine provisions the default subnet.
// The e2e lab's "default subnet row" failure (CI run 50347918042) was the API
// returning no subnets during that provisioning window — not a rendering bug;
// these two cases pin the contract the e2e step polls for.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';
import { ProjectProvider } from '@/components/shell/project-provider';
import type { SubnetView, VpcDetailView } from '@/api/networking';
import { VpcDetail } from './vpc-detail';

const { getVpc, createSubnet, get, put, post } = vi.hoisted(() => ({
  getVpc: vi.fn(),
  createSubnet: vi.fn(),
  get: vi.fn(),
  put: vi.fn(),
  post: vi.fn(),
}));

vi.mock('@/api/networking', () => ({ getVpc, createSubnet }));
vi.mock('@/api/client', () => ({
  createNephosClient: () => ({ GET: get, PUT: put, POST: post }),
}));
vi.mock('next/navigation', () => ({
  useParams: () => ({ vpcId: 'vpc-1' }),
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  usePathname: () => '/networking/vpc/vpc-1',
}));

const PROJECT = { id: '0198a4b0-7000-8000-8000-000000000001', name: 'lab' };

const DEFAULT_SUBNET: SubnetView = {
  id: '0198a4b0-7000-8000-8000-000000000002',
  name: 'default-subnet',
  cidr: '172.16.5.0/24',
  gateway_ip: null,
  snat: true,
  created_at: '2026-12-18T17:31:20Z',
};

function vpcView(subnets: readonly SubnetView[]): VpcDetailView {
  return {
    id: 'vpc-1',
    name: 'default-vpc',
    cidr: '172.16.0.0/16',
    subnet_count: subnets.length,
    created_at: '2026-12-18T17:31:20Z',
    subnets,
  };
}

function renderDetail() {
  return render(
    <ProjectProvider projects={[PROJECT]}>
      <VpcDetail />
    </ProjectProvider>,
  );
}

beforeEach(() => {
  getVpc.mockReset();
  createSubnet.mockReset();
  get.mockReset();
  put.mockReset();
  post.mockReset();
  // TailscaleButton lists the project's tsnodes; the firewall editor reads
  // the firewall. Both stay inert for the subnet-table assertions.
  get.mockImplementation(async (_path, options) => {
    const params = (options as { params?: { path?: Record<string, string> } } | undefined)?.params
      ?.path;
    if (params?.kind === 'tsnode') return { data: [], error: null, status: 200 };
    return {
      data: { defaults: 'deny inbound, allow outbound', inbound: [], outbound: [] },
      error: null,
      status: 200,
    };
  });
});

afterEach(cleanup);

describe('VpcDetail subnet table', () => {
  it('renders a row for every subnet the API returns', async () => {
    getVpc.mockResolvedValue({ data: vpcView([DEFAULT_SUBNET]), error: null, status: 200 });
    renderDetail();
    const row = await screen.findByRole('row', { name: /default-subnet/ });
    expect(row.textContent).toContain('172.16.5.0/24');
    expect(getVpc).toHaveBeenCalledWith(PROJECT.id, 'vpc-1');
  });

  it('shows the empty state while the API returns no subnets yet', async () => {
    getVpc.mockResolvedValue({ data: vpcView([]), error: null, status: 200 });
    renderDetail();
    expect(await screen.findByText('No subnets yet')).toBeTruthy();
    expect(screen.queryAllByRole('row', { name: /default-subnet/ })).toHaveLength(0);
  });
});