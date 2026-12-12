// @vitest-environment jsdom
// Exercises machine and network join states through the public resource API.
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({ GET: vi.fn(), POST: vi.fn() }));
vi.mock('@/api/client', () => ({ createNephosClient: () => api }));
import { TailscaleButton } from './tailscale';

beforeEach(() => { api.GET.mockReset(); api.POST.mockReset(); });

describe.each(['machine', 'network'] as const)('%s Tailscale access', (target) => {
  const label = `Add this ${target}`;
  const spec = target === 'machine' ? { node_type: target, vm_id: 'target' } : { node_type: target, vpc_id: 'target' };

  it('starts idle, submits the correct target, and polls until successful', async () => {
    let created = false;
    let reads = 0;
    api.GET.mockImplementation(async (path: string) => {
      if (path === '/api/projects/{id}/{kind}') return { data: created ? [{ id: 'node' }] : [] };
      if (path === '/api/operations/{id}') return { data: { status: ++reads > 1 ? 'succeeded' : 'running' } };
      return { data: { spec, phase: reads > 0 ? 'ready' : 'provisioning', current_operation_id: 'op' } };
    });
    api.POST.mockImplementation(async () => { created = true; return { data: { resource_id: 'node', operation_id: 'op' } }; });
    render(<TailscaleButton projectId="project" targetId="target" target={target} />);
    const button = screen.getByRole('button', { name: label });
    await waitFor(() => expect((button as HTMLButtonElement).disabled).toBe(false));
    await userEvent.click(button);
    expect(api.POST).toHaveBeenCalledWith('/api/projects/{id}/{kind}', expect.objectContaining({ body: { spec } }));
    expect(await screen.findByText('Adding to Tailscale…')).toBeTruthy();
    expect(await screen.findByText('Added to Tailscale', {}, { timeout: 6000 })).toBeTruthy();
    expect((button as HTMLButtonElement).disabled).toBe(true);
  }, 10000);

  it('restores a failed operation and does not submit another join', async () => {
    api.GET.mockImplementation(async (path: string) => {
      if (path === '/api/projects/{id}/{kind}') return { data: [{ id: 'node' }] };
      if (path === '/api/operations/{id}') return { data: { status: 'failed', error_message: 'Join failed' } };
      return { data: { spec, phase: 'error', current_operation_id: 'op' } };
    });
    render(<TailscaleButton projectId="project" targetId="target" target={target} />);
    expect((await screen.findByRole('alert')).textContent).toContain('Join failed');
    expect((screen.getByRole('button', { name: label }) as HTMLButtonElement).disabled).toBe(true);
    expect(api.POST).not.toHaveBeenCalled();
  });

  it('fails closed when the existing status cannot be loaded', async () => {
    api.GET.mockResolvedValue({ error: { error: 'Status unavailable' } });
    render(<TailscaleButton projectId="project" targetId="target" target={target} />);
    expect((await screen.findByRole('alert')).textContent).toContain('Status unavailable');
    expect((screen.getByRole('button', { name: label }) as HTMLButtonElement).disabled).toBe(true);
  });
});
