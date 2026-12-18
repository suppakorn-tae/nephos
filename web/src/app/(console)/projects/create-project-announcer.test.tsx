// Accessibility regression for the e2e lab (PR #1013, run 50332723419): the
// "create a project and a Virtual Machine" test threw at create-vm.spec.ts:98
// — the axe check on /projects right after the create-project dialog closes —
// with `role-img-alt` on a leftover React Aria live-announcer node.
//
// Root cause: React Aria inserts the *first* live-announcer node of a browser
// session ~100 ms after announce() runs (the LiveAnnouncer waits for the live
// region to attach). When the lab API answers the POST inside that window, the
// dialog closes first, so the dialog's AnnouncerCleanup sweeps an empty set and
// the node then lands pointing at the already-unmounted Create button — a
// dangling div[role="img"] that fails axe for up to 7 s. The shared AnnouncerGuard
// (mounted once in ConsoleShell) sweeps such nodes whenever they land.
//
// The submit below is focused and clicked natively, outside RTL's act wrapper
// like a real browser click: React Aria's announce() then sees
// IS_REACT_ACT_ENVIRONMENT as undefined and takes the production path (the
// ~100 ms delayed insert). Under act() the node would be inserted synchronously
// and the dialog's own cleanup would catch it — which is why the earlier unit
// repro (#1030) passed while the lab still failed.
// @vitest-environment jsdom
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleShell } from '@/components/shell/console-shell';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { STATIC_KINDS } from '@/components/shell/kinds';
import type { Project, ShellUser } from '@/components/shell/shell-types';
import { ThemeProvider } from '@/components/theme-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import ProjectsPage from './page';

vi.mock('next/navigation', () => ({
  usePathname: () => '/projects',
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
}));

// Same tag set as web/e2e/fixtures.ts. Best-practice-only rules (e.g.
// empty-table-header for the actions column) are not part of the lab's check.
const labRunOptions = {
  runOnly: { type: 'tag' as const, values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] },
};

const PROJECT: Project = { id: '0198a4b0-0000-7000-8000-000000000001', name: 'lab' };
const USER: ShellUser = { name: 'Tae Krabtong', email: 'tae@example.com', isAdmin: true };
const usage = {
  ...PROJECT,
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

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** Live-announcer nodes whose aria-labelledby target no longer exists. */
function danglingAnnouncerNodes(): HTMLElement[] {
  return [...document.querySelectorAll<HTMLElement>('div[role="img"][aria-labelledby]')].filter(
    (el) => !document.getElementById(el.getAttribute('aria-labelledby') ?? ''),
  );
}

beforeEach(() => {
  FakeEventSource.reset();
  vi.stubGlobal('EventSource', FakeEventSource);
  // The lab API answers the create POST well inside the ~100 ms window the
  // first announcer node takes to land, so the dialog closes before it.
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string) => {
      const request = typeof input === 'string' ? new Request(input) : input;
      const url = new URL(request.url);
      if (request.method === 'POST' && url.pathname === '/api/projects') {
        return Response.json({ id: 'fresh', name: 'e2e-vm-1' }, { status: 201 });
      }
      if (url.pathname.endsWith('/usage')) return Response.json(usage);
      if (url.pathname === '/api/notifications') return Response.json([]);
      return new Response('{}', { status: 200, headers: { 'content-type': 'application/json' } });
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  // react-aria leaves live-announcer portals in <body>; drop any whose
  // labelledby target is gone so the next run's axe sees a clean document.
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
});

describe('create-project dialog live announcer', () => {
  it('keeps /projects axe-clean when the dialog closes inside the announcer insert window', async () => {
    render(
      <ThemeProvider>
        <ConsoleShell kinds={STATIC_KINDS} projects={[PROJECT]} user={USER} initialProjectId={PROJECT.id}>
          <ProjectsPage />
        </ConsoleShell>
      </ThemeProvider>,
    );

    const user = userEvent.setup();
    await user.click(screen.getByRole('button', { name: 'New Project' }));
    const dialog = await screen.findByRole('dialog', { name: 'Create Project' });
    await user.type(within(dialog).getByRole('textbox', { name: 'Name' }), 'e2e-vm-1');

    // Focus and click natively (outside act): the production announce path.
    const create = within(dialog).getByRole('button', { name: 'Create' });
    create.focus();
    await sleep(30); // let the focus state commit outside act
    create.click(); // activation behaviour submits the form
    // The POST resolves and the dialog closes; the delayed announcer node lands
    // ~100 ms after the click. Before the guard it stays, dangling; with it the
    // observer sweeps it as it lands. Deliberately NOT wrapped in act(): inside
    // act() React Aria announces synchronously and the dialog's own cleanup
    // catches the node, which would hide the production bug this guards against.
    await sleep(450);

    await expectNoA11yViolations(document.body, labRunOptions);
    expect(danglingAnnouncerNodes()).toHaveLength(0);
  });
});