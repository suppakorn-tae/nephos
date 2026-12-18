// @vitest-environment jsdom
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ThemeProvider } from '@/components/theme-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { ConsoleShell } from './console-shell';
import { FakeEventSource } from './fake-event-source';
import { STATIC_KINDS } from './kinds';
import { LiveEventsProvider, useLiveEvents } from './live-events-provider';
import type { LiveEvent } from './live-events';
import type { Project, ShellUser } from './shell-types';

const navigation = vi.hoisted(() => ({
  pathname: '/compute/virtual-machines',
  push: vi.fn(),
  refresh: vi.fn(),
}));

vi.mock('next/navigation', () => ({
  usePathname: () => navigation.pathname,
  useRouter: () => ({ push: navigation.push, refresh: navigation.refresh }),
}));

// Project ids are UUIDs (AD-09); the stream only accepts a UUID `project`.
const PROJECTS: Project[] = [
  { id: '01953e66-7a14-7088-9a3c-2f4b6d8e0a12', name: 'ml' },
  { id: '01953e66-7a14-7088-9a3c-2f4b6d8e0a2b', name: 'web' },
  { id: '01953e66-7a14-7088-9a3c-2f4b6d8e0a3c', name: 'lab' },
];
const [ML, WEB, LAB] = PROJECTS.map((p) => p.id);
const USER: ShellUser = { name: 'Tae Krabtong', email: 'tae@example.com', isAdmin: true };

function renderShell(props: { user?: ShellUser; initialProjectId?: string } = {}) {
  return render(
    <ThemeProvider>
      <ConsoleShell
        kinds={STATIC_KINDS}
        projects={PROJECTS}
        user={props.user ?? USER}
        initialProjectId={props.initialProjectId}
      >
        <h1>Virtual Machines</h1>
      </ConsoleShell>
    </ThemeProvider>,
  );
}

beforeEach(() => {
  FakeEventSource.reset();
  vi.stubGlobal('EventSource', FakeEventSource);
  navigation.pathname = '/compute/virtual-machines';
  navigation.push.mockClear();
  navigation.refresh.mockClear();
  localStorage.clear();
  document.cookie = 'nephos-project=; max-age=0; path=/';
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('console shell', () => {
  it('has no axe violations and the expected landmarks', async () => {
    renderShell();
    expect(screen.getByRole('banner')).toBeTruthy();
    expect(screen.getByRole('navigation', { name: 'Services' })).toBeTruthy();
    expect(screen.getByRole('main')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('puts the skip link first in the tab order and moves focus to main', async () => {
    const user = userEvent.setup();
    renderShell();
    await user.tab();
    const skip = screen.getByRole('link', { name: 'Skip to main content' });
    expect(document.activeElement).toBe(skip);
    await user.keyboard('{Enter}');
    // jsdom does not follow hash links; the target must at least be focusable.
    const main = screen.getByRole('main');
    expect(main.id).toBe('main-content');
    expect(main.tabIndex).toBe(-1);
  });

  it('tabs through the top bar in reading order before the sidebar', async () => {
    const user = userEvent.setup();
    renderShell();
    const names: string[] = [];
    for (let i = 0; i < 10; i += 1) {
      await user.tab();
      const el = document.activeElement as HTMLElement;
      names.push(el.getAttribute('aria-label') ?? el.textContent?.trim().replace(/\s+/g, ' ') ?? '');
    }
    expect(names).toEqual([
      'Skip to main content',
      'Open navigation', // hidden from 1280 px up (xl:hidden)
      '', // logo link (its accessible name is the image alt)
      'Services',
      'Project: ml',
      'Search, open command palette',
      'Notifications',
      'Theme',
      'Account: Tae Krabtong',
      'Dashboard', // first sidebar link
    ]);
  });
});

describe('sidebar', () => {
  it('lists services as groups of links and marks the current page', () => {
    renderShell();
    const nav = screen.getByRole('navigation', { name: 'Services' });
    const compute = within(nav).getByRole('list', { name: 'Compute' });
    expect(within(compute).getAllByRole('link').map((a) => a.textContent)).toEqual([
      'Virtual Machines',
      'Images',
      'Devices',
    ]);
    const networking = within(nav).getByRole('list', { name: 'Networking' });
    expect(within(networking).getByRole('link', { name: 'VPC Networks' })).toBeTruthy();
    expect(within(networking).getByRole('link', { name: 'Subnets' })).toBeTruthy();

    const current = within(nav).getAllByRole('link', { current: 'page' });
    expect(current.map((a) => a.textContent)).toEqual(['Virtual Machines']);
    expect(within(nav).getByRole('link', { name: 'Administration' }).getAttribute('href')).toBe(
      '/admin',
    );
  });

  it('marks the Dashboard on / and hides Administration from non-admins', () => {
    navigation.pathname = '/';
    renderShell({ user: { ...USER, isAdmin: false } });
    const nav = screen.getByRole('navigation', { name: 'Services' });
    expect(within(nav).getAllByRole('link', { current: 'page' }).map((a) => a.textContent)).toEqual([
      'Dashboard',
    ]);
    expect(within(nav).queryByRole('link', { name: 'Administration' })).toBeNull();
  });

  it('is reachable and operable by keyboard alone', async () => {
    const user = userEvent.setup();
    renderShell();
    const nav = screen.getByRole('navigation', { name: 'Services' });
    const links = within(nav).getAllByRole('link');
    links[0]?.focus();
    await user.tab();
    expect(document.activeElement).toBe(links[1]);
    await user.tab({ shift: true });
    expect(document.activeElement).toBe(links[0]);
  });
});

describe('project switcher', () => {
  it('opens with the keyboard, filters as you type and switches the project', async () => {
    const user = userEvent.setup();
    renderShell({ initialProjectId: ML });
    const trigger = screen.getByRole('button', { name: 'Project: ml' });
    trigger.focus();
    await user.keyboard('{Enter}');

    const dialog = await screen.findByRole('dialog', { name: 'Switch project' });
    const search = within(dialog).getByRole('searchbox', { name: 'Search projects' });
    await waitFor(() => expect(document.activeElement).toBe(search));
    expect(within(dialog).getAllByRole('option').map((o) => o.textContent)).toEqual([
      'ml, current',
      'web',
      'lab',
    ]);
    await expectNoA11yViolations();

    await user.keyboard('we');
    expect(within(dialog).getAllByRole('option').map((o) => o.textContent)).toEqual(['web']);
    await user.keyboard('{ArrowDown}{Enter}');

    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Switch project' })).toBeNull());
    expect(screen.getByRole('button', { name: 'Project: web' })).toBeTruthy();
    expect(document.cookie).toContain(`nephos-project=${WEB}`);
    expect(navigation.refresh).toHaveBeenCalledOnce();
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Project: web' })));
  });

  it('says so when nothing matches, and Escape closes it', async () => {
    const user = userEvent.setup();
    renderShell();
    await user.click(screen.getByRole('button', { name: /^Project:/ }));
    await screen.findByRole('dialog', { name: 'Switch project' });
    await user.keyboard('zzz');
    expect(await screen.findByText('No matching projects.')).toBeTruthy();
    await user.keyboard('{Escape}'); // clears the search first
    expect(await screen.findAllByRole('option')).toHaveLength(3);
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Switch project' })).toBeNull());
  });

  it('connects the live stream for the chosen project and reconnects on a switch', async () => {
    const user = userEvent.setup();
    renderShell({ initialProjectId: ML });
    expect(FakeEventSource.last.url).toBe(`/api/events?project=${ML}`);
    await user.click(screen.getByRole('button', { name: 'Project: ml' }));
    await user.click(await screen.findByRole('option', { name: 'lab' }));
    await waitFor(() => expect(FakeEventSource.last.url).toBe(`/api/events?project=${LAB}`));
    expect(FakeEventSource.instances[0]?.closed).toBe(true);
  });
});

describe('top bar menus', () => {
  it('Services menu lists every service page and navigates with Enter', async () => {
    const user = userEvent.setup();
    renderShell();
    const trigger = screen.getByRole('button', { name: 'Services' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const menu = await screen.findByRole('menu');
    expect(within(menu).getByRole('menuitem', { name: 'Virtual Machines' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Security Groups' })).toBeTruthy();
    await expectNoA11yViolations();
    await user.keyboard('{ArrowDown}{Enter}');
    await waitFor(() => expect(navigation.push).toHaveBeenCalledWith('/compute/images'));
  });

  it('theme menu shows the choice, sets it and returns focus to the button', async () => {
    const user = userEvent.setup();
    renderShell();
    const trigger = screen.getByRole('button', { name: 'Theme' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const menu = await screen.findByRole('menu');
    const items = within(menu).getAllByRole('menuitemradio');
    expect(items.map((i) => [i.textContent, i.getAttribute('aria-checked')])).toEqual([
      ['System', 'true'],
      ['Light', 'false'],
      ['Dark', 'false'],
    ]);
    await expectNoA11yViolations();
    await user.keyboard('{ArrowDown}{ArrowDown}{Enter}');
    await waitFor(() => expect(localStorage.getItem('nephos-theme')).toBe('dark'));
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });

  it('notifications bell opens an empty state and Escape closes it', async () => {
    // The bell loads its feed from the API on mount; an empty feed shows the
    // empty state this test is about.
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) =>
        String(input).includes('/api/notifications')
          ? new Response('[]', { status: 200, headers: { 'content-type': 'application/json' } })
          : new Response('{}', { status: 200, headers: { 'content-type': 'application/json' } }),
      ),
    );
    const user = userEvent.setup();
    renderShell();
    const bell = screen.getByRole('button', { name: 'Notifications' });
    bell.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: 'Notifications' });
    expect(within(dialog).getByText(/all caught up/)).toBeTruthy();
    await expectNoA11yViolations();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(bell));
  });

  it('user menu shows the account and keeps unavailable actions disabled', async () => {
    const user = userEvent.setup();
    renderShell();
    await user.click(screen.getByRole('button', { name: 'Account: Tae Krabtong' }));
    const menu = await screen.findByRole('menu');
    expect(within(menu).getByText('tae@example.com')).toBeTruthy();
    const signOut = within(menu).getByRole('menuitem', { name: 'Sign out' });
    expect(signOut.getAttribute('aria-disabled')).toBeNull();
    await expectNoA11yViolations();
  });
});

describe('navigation drawer', () => {
  it('opens from the menu button with the same links, and closes on Escape or on choosing a page', async () => {
    const user = userEvent.setup();
    renderShell();
    const open = screen.getByRole('button', { name: 'Open navigation' });
    await user.click(open);
    const dialog = await screen.findByRole('dialog', { name: 'Navigation' });
    expect(within(dialog).getByRole('link', { name: 'Block Volumes' })).toBeTruthy();
    await expectNoA11yViolations();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Navigation' })).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(open));

    await user.click(open);
    const again = await screen.findByRole('dialog', { name: 'Navigation' });
    await user.click(within(again).getByRole('link', { name: 'Block Volumes' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Navigation' })).toBeNull());
  });
});

describe('live updates', () => {
  it('shows nothing while updates flow and a subtle notice when the stream is down', async () => {
    vi.useFakeTimers();
    renderShell();
    const status = screen.getByRole('status');
    expect(status.textContent).toBe('');
    act(() => FakeEventSource.last.open());
    expect(status.textContent).toBe('');

    act(() => FakeEventSource.last.failClosed());
    expect(status.textContent).toBe('Live updates paused');

    act(() => {
      vi.advanceTimersByTime(1_500);
    });
    act(() => FakeEventSource.last.open());
    expect(status.textContent).toBe('');
    vi.useRealTimers();
  });

  it('does not show the notice before the first connection answers', () => {
    renderShell();
    expect(screen.getByRole('status').textContent).toBe('');
  });

  it('omits the project parameter when the project id is not a UUID', () => {
    // The placeholder project list ships id `default`; the API rejects that.
    render(
      <LiveEventsProvider project="default" createEventSource={(url) => new FakeEventSource(url)}>
        null
      </LiveEventsProvider>,
    );
    expect(FakeEventSource.last.url).toBe('/api/events');
  });

  it('hands events to children', () => {
    const seen: LiveEvent[] = [];
    function Reader() {
      useLiveEvents((event) => seen.push(event));
      return null;
    }
    render(
      <LiveEventsProvider project="p1" createEventSource={(url) => new FakeEventSource(url)}>
        <Reader />
      </LiveEventsProvider>,
    );
    act(() => {
      FakeEventSource.last.open();
      FakeEventSource.last.emit('operation', '{"id":"op-1","state":"running"}', '7');
    });
    expect(seen).toEqual([{ type: 'operation', id: '7', data: { id: 'op-1', state: 'running' } }]);
  });
});


describe('command palette', () => {
  it('opens with shortcuts, filters and navigates with the keyboard', async () => {
    const user = userEvent.setup();
    renderShell();
    await user.keyboard('{Control>}k{/Control}');
    const search = await screen.findByRole('searchbox', { name: 'Search navigation' });
    expect(document.activeElement).toBe(search);
    await user.type(search, 'Virtual Machines');
    await user.keyboard('{ArrowDown}{Enter}');
    expect(navigation.push).toHaveBeenCalledWith('/compute/virtual-machines');
    await user.keyboard('{Meta>}k{/Meta}');
    expect(await screen.findByRole('dialog', { name: 'Command palette' })).toBeTruthy();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Command palette' })).toBeNull());
  });

  it('opens from the button and limits administration pages to administrators', async () => {
    const user = userEvent.setup();
    const view = renderShell({ user: { ...USER, isAdmin: false } });
    await user.click(screen.getByRole('button', { name: 'Search, open command palette' }));
    await user.type(await screen.findByRole('searchbox', { name: 'Search navigation' }), 'Provisioning statistics');
    expect(screen.getByText('No matching pages.')).toBeTruthy();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Command palette' })).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Search, open command palette' })));
    view.unmount();
    renderShell();
    await user.click(screen.getByRole('button', { name: 'Search, open command palette' }));
    await user.type(await screen.findByRole('searchbox', { name: 'Search navigation' }), 'Provisioning statistics');
    expect(screen.getByRole('option', { name: 'Provisioning statistics' })).toBeTruthy();
  });
});
