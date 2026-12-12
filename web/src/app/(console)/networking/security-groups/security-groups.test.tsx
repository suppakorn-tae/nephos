// @vitest-environment jsdom
// Exercises the security groups page through the public resource client.
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, assert, expect, it, vi } from 'vitest';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { PROJECT, Providers, view } from '../../compute/virtual-machines/test-support';
import SecurityGroupsPage from './page';
import { blankRule } from './rules';

vi.mock('next/navigation', () => ({ useRouter: () => ({ refresh: vi.fn() }) }));
afterEach(() => vi.unstubAllGlobals());

const path = `/api/projects/${PROJECT.id}/secgroup`;
const web = view({ kind: 'secgroup', id: 'group-web', name: 'sg-web' });
const bastion = view({ kind: 'secgroup', id: 'group-bastion', name: 'sg-bastion' });
const deleting = view({ kind: 'secgroup', id: 'group-old', name: 'sg-old', phase: 'deleting' });
const inbound = { ...blankRule('in'), protocol: 'tcp', ports: '22', peer_group_id: bastion.id };
const outbound = { ...blankRule('out'), action: 'drop', protocol: 'icmp', peer_cidr: '10.10.40.0/24' };
const accepted = () => Response.json({ resource_id: web.id }, { status: 202 });

function setup(handler: (request: Request) => Response | Promise<Response>) {
  const fetch = vi.fn(handler);
  vi.stubGlobal('fetch', fetch);
  render(<SecurityGroupsPage />, { wrapper: Providers });
  return { user: userEvent.setup(), requests: () => fetch.mock.calls.map(([request]) => request) };
}

async function select(user: ReturnType<typeof userEvent.setup>, label: RegExp, option: string) {
  await user.click(screen.getByRole('button', { name: label }));
  await user.click(await screen.findByRole('option', { name: option }));
}

it('lists and filters the groups from the selected project', async () => {
  const { user, requests } = setup(() => Response.json([web, bastion]));
  const table = within(await screen.findByRole('grid', { name: 'Security groups' }));
  expect(await table.findByText('sg-web')).toBeTruthy();
  expect(table.getByText('sg-bastion')).toBeTruthy();
  expect(requests().map((request) => new URL(request.url).pathname)).toEqual([path]);
  await user.type(screen.getByRole('textbox', { name: 'Search security groups' }), 'bastion');
  expect(table.queryByText('sg-web')).toBeNull();
});

it('creates a group with the exact generic API spec and refreshes the list', async () => {
  let created = false;
  const { user, requests } = setup((request) => {
    if (request.method === 'POST') {
      created = true;
      return accepted();
    }
    return Response.json(created ? [{ ...web, phase: 'pending' }] : []);
  });
  expect(await screen.findByText('This project has no security groups')).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Create security group' }));
  const dialog = within(screen.getByRole('dialog'));
  await user.type(dialog.getByRole('textbox', { name: 'Name' }), 'sg-web');
  await user.click(dialog.getByRole('button', { name: 'Add inbound rule' }));
  await select(user, /Protocol/, 'TCP');
  await select(user, /Source type/, 'IPv4 CIDR');
  await user.type(dialog.getByRole('textbox', { name: 'IPv4 CIDR' }), '10.10.40.19/24');
  await user.type(dialog.getByRole('textbox', { name: 'Ports' }), '443');
  await user.click(dialog.getByRole('button', { name: 'Apply rule' }));
  expect(dialog.getByText('Allow TCP on port 443 from 10.10.40.0/24')).toBeTruthy();
  await user.click(dialog.getByRole('button', { name: 'Create security group' }));
  expect(await screen.findByText('sg-web')).toBeTruthy();
  expect(screen.getByText('pending')).toBeTruthy();
  const post = requests().find((request) => request.method === 'POST');
  assert(post);
  expect(new URL(post.url).pathname).toBe(path);
  expect(await post.json()).toEqual({
    name: 'sg-web',
    spec: { rules: [{ ...blankRule('in'), protocol: 'tcp', ports: '443', peer_cidr: '10.10.40.0/24' }] },
  });
});

it('edits and replaces rules while preserving their order and peer group IDs', async () => {
  const { user, requests } = setup((request) => {
    if (request.method === 'PATCH') return accepted();
    if (request.url.endsWith(`/${web.id}`)) {
      return Response.json({ ...web, spec: { rules: [outbound, inbound] } });
    }
    return Response.json([web, bastion, deleting]);
  });
  await user.click(await screen.findByRole('button', { name: 'Edit rules for sg-web' }));
  const dialog = within(screen.getByRole('dialog'));
  expect(await dialog.findByText('Allow TCP on port 22 from sg-bastion')).toBeTruthy();
  expect(dialog.getByText('Drop ICMP to 10.10.40.0/24')).toBeTruthy();
  await user.click(dialog.getByRole('button', { name: 'Edit inbound rule 1' }));
  await user.click(dialog.getByRole('button', { name: /Peer security group/ }));
  expect(screen.queryByRole('option', { name: 'sg-web' })).toBeNull();
  expect(screen.queryByRole('option', { name: 'sg-old' })).toBeNull();
  await user.click(screen.getByRole('option', { name: 'sg-bastion' }));
  const ports = dialog.getByRole('textbox', { name: 'Ports' });
  await user.clear(ports);
  await user.type(ports, '2222');
  await user.click(dialog.getByRole('button', { name: 'Apply rule' }));
  await user.click(dialog.getByRole('button', { name: 'Save changes' }));
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  const patch = requests().find((request) => request.method === 'PATCH');
  assert(patch);
  expect(new URL(patch.url).pathname).toBe(`${path}/${web.id}`);
  expect(await patch.json()).toEqual({ name: web.name, spec: { rules: [outbound, { ...inbound, ports: '2222' }] } });
});

it('requires typed confirmation, requests deletion and refreshes on resource events', async () => {
  let phase = 'ready';
  const { user, requests } = setup((request) => {
    if (request.method === 'DELETE') {
      phase = 'deleting';
      return accepted();
    }
    if (request.url.endsWith(`/${web.id}`)) return Response.json({ ...web, spec: { rules: [] } });
    return Response.json(phase === 'removed' ? [] : [{ ...web, phase }]);
  });
  await user.click(await screen.findByRole('button', { name: 'Delete sg-web' }));
  const dialog = within(screen.getByRole('alertdialog', { name: 'Delete security group' }));
  const confirm = dialog.getByRole<HTMLButtonElement>('button', { name: 'Delete security group' });
  expect(confirm.disabled).toBe(true);
  await user.type(dialog.getByRole('textbox', { name: 'Type sg-web to confirm' }), 'sg-web');
  await user.click(confirm);
  expect(await screen.findByText('Deleting')).toBeTruthy();
  expect(requests().filter((request) => request.method === 'DELETE').map((request) => new URL(request.url).pathname)).toEqual([`${path}/${web.id}`]);
  phase = 'removed';
  act(() => {
    FakeEventSource.last.open();
    FakeEventSource.last.emit('resource', '{}', '1');
  });
  expect(await screen.findByText('This project has no security groups')).toBeTruthy();
});

it('blocks invalid names, CIDRs, ports and comments before sending a write', async () => {
  const { user, requests } = setup(() => Response.json([]));
  await screen.findByText('This project has no security groups');
  await user.click(screen.getByRole('button', { name: 'Create security group' }));
  const dialog = within(screen.getByRole('dialog'));
  await user.type(dialog.getByRole('textbox', { name: 'Name' }), 'Invalid');
  await user.click(dialog.getByRole('button', { name: 'Create security group' }));
  expect(dialog.getByText(/Use 1–63 lowercase/)).toBeTruthy();
  await user.click(dialog.getByRole('button', { name: 'Add outbound rule' }));
  await select(user, /Protocol/, 'UDP');
  await select(user, /Destination type/, 'IPv4 CIDR');
  await user.type(dialog.getByRole('textbox', { name: 'IPv4 CIDR' }), '2001:db8::/64');
  await user.type(dialog.getByRole('textbox', { name: 'Ports' }), '100-99');
  await user.type(dialog.getByRole('textbox', { name: 'Comment' }), ' invalid');
  await user.click(dialog.getByRole('button', { name: 'Apply rule' }));
  expect(dialog.getByText('Enter a valid IPv4 CIDR.')).toBeTruthy();
  expect(dialog.getByText('Enter a port or range from 1 to 65535.')).toBeTruthy();
  expect(dialog.getByText(/Use up to 150 printable/)).toBeTruthy();
  expect(requests().every((request) => request.method === 'GET')).toBe(true);
});

it('blocks replacement and deletion when the rule set is unavailable', async () => {
  const { user, requests } = setup((request) =>
    Response.json(request.url.endsWith(`/${web.id}`) ? { ...web, spec: null } : [web]),
  );
  await user.click(await screen.findByRole('button', { name: 'Edit rules for sg-web' }));
  const dialog = within(screen.getByRole('dialog'));
  expect((await dialog.findByRole('alert')).textContent).toMatch(/rules are unavailable/);
  expect(dialog.queryByRole('button', { name: 'Save changes' })).toBeNull();
  await user.click(dialog.getByRole('button', { name: 'Cancel' }));
  await user.click(await screen.findByRole('button', { name: 'Delete sg-web' }));
  const confirmation = within(screen.getByRole('alertdialog', { name: 'Delete security group' }));
  await user.type(confirmation.getByRole('textbox'), 'sg-web');
  await user.click(confirmation.getByRole('button', { name: 'Delete security group' }));
  expect((await confirmation.findByRole('alert')).textContent).toMatch(/rules are unavailable/);
  expect(requests().every((request) => request.method === 'GET')).toBe(true);
});

it('keeps the draft open and displays the API error if create is unavailable', async () => {
  const { user } = setup((request) => request.method === 'POST'
    ? Response.json({ error: 'This kind is not writable yet' }, { status: 501 })
    : Response.json([]));
  await screen.findByText('This project has no security groups');
  await user.click(screen.getByRole('button', { name: 'Create security group' }));
  const dialog = within(screen.getByRole('dialog'));
  const name = dialog.getByRole<HTMLInputElement>('textbox', { name: 'Name' });
  await user.type(name, 'sg-web');
  await user.click(dialog.getByRole('button', { name: 'Create security group' }));
  expect((await dialog.findByRole('alert')).textContent).toBe('This kind is not writable yet');
  expect(name.value).toBe('sg-web');
});
