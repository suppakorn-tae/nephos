// @vitest-environment jsdom
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type { ApiResult } from '../vm-api';
import { Providers, view } from '../test-support';
import type { SecurityGroupsApi } from './security-groups-api';
import { SecurityGroupsSection } from './security-groups-section';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

vi.setConfig({ testTimeout: 20_000 });

const group = (id: string, name: string) => view({ id, name, kind: 'secgroup' });
const GROUPS = [group('g-1', 'web'), group('g-2', 'ssh'), group('g-3', 'db')];

function setup(over: Partial<SecurityGroupsApi> = {}, attached: string[] = ['g-1', 'g-2']) {
  // A stateful fake: a successful PATCH is what the next read returns.
  let current = attached;
  let applied = true;
  const api: SecurityGroupsApi = {
    attached: vi.fn(async () => ({ data: { ids: current, pending: !applied }, error: null })),
    groups: vi.fn(async () => ({ data: GROUPS, error: null })),
    setGroups: vi.fn(async (_p: string, _v: string, ids: readonly string[]) => {
      current = [...ids];
      applied = false;
      return { data: null, error: null };
    }),
    ...over,
  };
  const utils = render(
    <Providers>
      <SecurityGroupsSection projectId="p-1" vmId="vm-1" api={api} />
    </Providers>,
  );
  return { api, ...utils };
}

describe('SecurityGroupsSection', () => {
  it('lists the attached groups in order, each linking to the groups page', async () => {
    const { container } = setup();
    const items = await screen.findAllByRole('listitem');
    expect(items.map((item) => within(item).getByRole('link').textContent)).toEqual(['web', 'ssh']);
    expect(within(items[0]!).getByRole('link').getAttribute('href')).toBe('/networking/security-groups');
    expect(screen.getByText('Applied')).toBeTruthy();
    await expectNoA11yViolations(container);
  });

  it('shows Pending while the newest change is not applied', async () => {
    setup({ attached: vi.fn(async () => ({ data: { ids: ['g-1'], pending: true }, error: null })) });
    expect(await screen.findByText('Pending')).toBeTruthy();
  });

  it('shows the empty state with Attach', async () => {
    setup({}, []);
    expect(await screen.findByText('No security groups. The VPC firewall still applies.')).toBeTruthy();
    await waitFor(() => expect(screen.getByRole('button', { name: 'Attach' }).hasAttribute('disabled')).toBe(false));
  });

  it('attaches a group by PATCHing the full ordered list', async () => {
    const user = userEvent.setup();
    const { api } = setup();
    await screen.findByText('web');
    await waitFor(() => expect(screen.getByRole('button', { name: 'Attach' }).hasAttribute('disabled')).toBe(false));
    await user.click(screen.getByRole('button', { name: 'Attach' }));
    await user.click(await screen.findByRole('button', { name: /Security group to attach/ }));
    const options = await screen.findAllByRole('option');
    expect(options.map((option) => option.textContent)).toEqual(['db']);
    await user.click(options[0]!);
    await waitFor(() => expect(api.setGroups).toHaveBeenCalledWith('p-1', 'vm-1', ['g-1', 'g-2', 'g-3']));
    expect(await screen.findByText('db')).toBeTruthy();
    expect(screen.getByText('Pending')).toBeTruthy();
  });

  it('detaches one group, and the last one sends an empty list', async () => {
    const user = userEvent.setup();
    const { api } = setup({}, ['g-1']);
    await user.click(await screen.findByRole('button', { name: 'Detach web' }));
    await waitFor(() => expect(api.setGroups).toHaveBeenCalledWith('p-1', 'vm-1', []));
    expect(await screen.findByText('No security groups. The VPC firewall still applies.')).toBeTruthy();
  });

  it('shows the API message and keeps the list when the PATCH fails', async () => {
    const user = userEvent.setup();
    setup({
      setGroups: vi.fn(async () => ({
        data: null,
        error: { status: 409, message: 'a security group is being deleted; pick another' },
      })),
    });
    await user.click(await screen.findByRole('button', { name: 'Detach web' }));
    expect((await screen.findByRole('alert')).textContent).toBe('a security group is being deleted; pick another');
    const items = screen.getAllByRole('listitem');
    expect(items.map((item) => item.textContent)).toEqual(['webDetach', 'sshDetach']);
    expect(screen.getByRole('button', { name: 'Detach web' }).hasAttribute('disabled')).toBe(false);
  });

  it('disables the controls while a change is saving', async () => {
    const user = userEvent.setup();
    let finish: () => void = () => {};
    setup({
      setGroups: vi.fn(
        () =>
          new Promise<ApiResult<null>>((resolve) => {
            finish = () => resolve({ data: null, error: null });
          }),
      ),
    });
    await user.click(await screen.findByRole('button', { name: 'Detach web' }));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Detach ssh' }).hasAttribute('disabled')).toBe(true));
    expect(screen.getByRole('button', { name: 'Attach' }).hasAttribute('disabled')).toBe(true);
    finish();
    await waitFor(() => expect(screen.getByRole('button', { name: 'Detach ssh' }).hasAttribute('disabled')).toBe(false));
  });
});
