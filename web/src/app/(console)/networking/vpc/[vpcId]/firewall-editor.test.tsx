// @vitest-environment jsdom
// Exercises firewall rule editing and ordered replacement through the API client.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { FirewallEditor } from './firewall-editor';

const { get, put } = vi.hoisted(() => ({ get: vi.fn(), put: vi.fn() }));
vi.mock('@/api/client', () => ({ createNephosClient: () => ({ GET: get, PUT: put }) }));
const ssh = { action: 'accept', protocol: 'tcp', peer: '203.0.113.0/24', ports: '22', comment: null };
const dns = { action: 'drop', protocol: 'udp', peer: null, ports: '53', comment: null };
const firewall = () => ({ defaults: 'deny inbound, allow outbound', inbound: [ssh, dns], outbound: [] });

afterEach(cleanup);
beforeEach(() => { get.mockReset(); put.mockReset(); });

describe('FirewallEditor', () => {
  it('shows loading, defaults, ordered sentences and empty directions', async () => {
    let resolve!: (value: unknown) => void;
    get.mockReturnValue(new Promise((r) => { resolve = r; }));
    render(<FirewallEditor projectId="project" vpcId="vpc" />);
    expect(screen.getByRole('status').textContent).toContain('Loading');
    resolve({ data: firewall() });
    expect(await screen.findByText('Allow TCP 22 from 203.0.113.0/24')).toBeTruthy();
    expect(screen.getByText('Default: deny inbound, allow outbound')).toBeTruthy();
    expect(screen.getByText('No outbound rules. The default applies.')).toBeTruthy();
    expect(screen.getAllByRole('listitem').map((item) => item.textContent)).toEqual([
      expect.stringContaining('Allow TCP 22'), expect.stringContaining('Drop UDP 53'),
    ]);
  });

  it('edits, adds, deletes, reorders and saves both complete lists', async () => {
    get.mockResolvedValue({ data: firewall() });
    put.mockImplementation(async (_path, options) => ({ data: { ...firewall(), ...options.body } }));
    const user = userEvent.setup();
    render(<FirewallEditor projectId="project" vpcId="vpc" />);
    await screen.findByText('Allow TCP 22 from 203.0.113.0/24');
    await user.click(screen.getByRole('button', { name: 'Edit inbound rule 1' }));
    await user.clear(screen.getByLabelText('Ports'));
    await user.type(screen.getByLabelText('Ports'), '443');
    await user.click(screen.getByRole('button', { name: 'Apply rule' }));
    expect(screen.getByText('Allow TCP 443 from 203.0.113.0/24')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Move inbound rule 2 up' }));
    expect(screen.getAllByRole('listitem')[0]?.textContent).toContain('Drop UDP 53');
    await user.click(screen.getByRole('button', { name: 'Add outbound rule' }));
    await user.click(screen.getByRole('button', { name: 'Apply rule' }));
    await user.click(screen.getByRole('button', { name: 'Delete inbound rule 2' }));
    await user.click(screen.getByRole('button', { name: 'Save firewall rules' }));
    expect(put).toHaveBeenCalledWith('/api/projects/{id}/vpcs/{vpc_id}/firewall', expect.objectContaining({
      params: { path: { id: 'project', vpc_id: 'vpc' } },
      body: { inbound: [dns], outbound: [{ action: 'accept', protocol: 'any', peer: null, ports: null, comment: null }] },
    }));
  });

  it('shows inline CIDR and port errors and keeps the editor open', async () => {
    get.mockResolvedValue({ data: firewall() });
    const user = userEvent.setup();
    render(<FirewallEditor projectId="project" vpcId="vpc" />);
    await screen.findByText('Allow TCP 22 from 203.0.113.0/24');
    await user.click(screen.getByRole('button', { name: 'Edit inbound rule 1' }));
    await user.clear(screen.getByLabelText('Source CIDR'));
    await user.type(screen.getByLabelText('Source CIDR'), 'bad');
    await user.clear(screen.getByLabelText('Ports'));
    await user.type(screen.getByLabelText('Ports'), '70000');
    await user.click(screen.getByRole('button', { name: 'Apply rule' }));
    const editor = screen.getByRole('group', { name: 'Edit inbound rule' });
    expect(within(editor).getByText('Enter a valid IPv4 CIDR.')).toBeTruthy();
    expect(within(editor).getByText(/Enter a valid port/)).toBeTruthy();
    expect(put).not.toHaveBeenCalled();
  });

  it('retries load failures and preserves edits on save failure', async () => {
    get.mockResolvedValueOnce({ error: { error: 'Load failed' } }).mockResolvedValueOnce({ data: firewall() });
    put.mockResolvedValue({ error: { error: 'Save failed' } });
    const user = userEvent.setup();
    render(<FirewallEditor projectId="project" vpcId="vpc" />);
    expect((await screen.findByRole('alert')).textContent).toContain('Load failed');
    await user.click(screen.getByRole('button', { name: 'Try again' }));
    await screen.findByText('Allow TCP 22 from 203.0.113.0/24');
    await user.click(screen.getByRole('button', { name: 'Delete inbound rule 1' }));
    await user.click(screen.getByRole('button', { name: 'Save firewall rules' }));
    expect((await screen.findByRole('alert')).textContent).toContain('Save failed');
    expect(screen.queryByText('Allow TCP 22 from 203.0.113.0/24')).toBeNull();
    expect(screen.getByRole('button', { name: 'Save firewall rules' }).hasAttribute('disabled')).toBe(false);
  });
});
