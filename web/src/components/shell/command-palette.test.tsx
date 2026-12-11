// Exercises common palette actions through keyboard navigation.
// @vitest-environment jsdom
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { CommandPalette } from './command-palette';

const actions = vi.hoisted(() => ({ push: vi.fn(), setProject: vi.fn(), setPreference: vi.fn(), signOut: vi.fn(), projects: [{ id: 'p1', name: 'Example' }] }));
vi.mock('next/navigation', () => ({ useRouter: () => ({ push: actions.push }) }));
vi.mock('./project-provider', () => ({ useProject: () => ({ projects: actions.projects, setProject: actions.setProject }) }));
vi.mock('@/components/theme-provider', () => ({ useTheme: () => ({ resolvedTheme: 'light', setPreference: actions.setPreference }) }));
vi.mock('@/app/(auth)/sign-in/actions', () => ({ signOut: actions.signOut }));

beforeEach(() => { vi.clearAllMocks(); actions.projects = [{ id: 'p1', name: 'Example' }]; });

async function activate(query: string) {
  const user = userEvent.setup();
  await user.keyboard('{Control>}k{/Control}');
  await user.type(await screen.findByRole('searchbox', { name: 'Search navigation' }), query);
  await user.keyboard('{ArrowDown}{Enter}');
  await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Command palette' })).toBeNull());
}

describe('palette actions', () => {
  it('opens the existing creation page', async () => {
    render(<CommandPalette groups={[]} showAdmin={false} />);
    await activate('Create Virtual Machine');
    expect(actions.push).toHaveBeenCalledWith('/compute/virtual-machines/new');
  });
  it('switches an accessible project', async () => {
    render(<CommandPalette groups={[]} showAdmin={false} />);
    await activate('Example');
    expect(actions.setProject).toHaveBeenCalledWith('p1');
  });
  it('toggles the resolved theme', async () => {
    render(<CommandPalette groups={[]} showAdmin={false} />);
    await activate('Toggle theme');
    expect(actions.setPreference).toHaveBeenCalledWith('dark');
  });
  it('calls the existing sign-out action', async () => {
    render(<CommandPalette groups={[]} showAdmin={false} />);
    await activate('Sign out');
    expect(actions.signOut).toHaveBeenCalledOnce();
  });
  it('handles no projects and hides admin pages from non-admins', async () => {
    actions.projects = [];
    const user = userEvent.setup();
    const view = render(<CommandPalette groups={[]} showAdmin={false} />);
    await user.keyboard('{Control>}k{/Control}');
    await user.type(await screen.findByRole('searchbox', { name: 'Search navigation' }), 'Provisioning statistics');
    expect(screen.queryByRole('option', { name: 'Provisioning statistics' })).toBeNull();
    view.unmount();
    render(<CommandPalette groups={[]} showAdmin />);
    await user.keyboard('{Control>}k{/Control}');
    await user.type(await screen.findByRole('searchbox', { name: 'Search navigation' }), 'Provisioning statistics');
    expect(screen.getByRole('option', { name: 'Provisioning statistics' })).toBeTruthy();
  });
});
