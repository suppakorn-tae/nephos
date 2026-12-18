// Accessibility regression for #1028: after the create/delete project dialogs
// close, the page must stay axe-clean. The e2e lab failed here with
// aria-valid-attr-value (the dialog trigger kept stale open-state aria) and
// role-img-alt (leftover live-announcer nodes pointing at the unmounted submit
// button).
//
// jsdom has no layout, so axe's label-content-name-mismatch rule can only be
// "incomplete" in unit tests; the top-bar label fixes are verified against the
// rule's algorithm, not here.
// @vitest-environment jsdom
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import ProjectsPage from './page';

vi.mock('next/navigation', () => ({ useRouter: () => ({ refresh: vi.fn() }) }));

// Same tag set as web/e2e/fixtures.ts. Best-practice-only rules (e.g.
// empty-table-header for the actions column) are not part of the lab's check.
const labRunOptions = {
  runOnly: { type: 'tag' as const, values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] },
};

const project = { id: '0198a4b0-0000-7000-8000-000000000001', name: 'lab' };
const usage = {
  ...project,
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

function stubApi(mutate: () => Promise<Response>) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string) => {
      const request = typeof input === 'string' ? new Request(input) : input;
      if (request.method === 'GET') return Response.json(usage);
      return mutate();
    }),
  );
}

function renderPage() {
  return render(
    <ProjectProvider projects={[project]}>
      <ProjectsPage />
    </ProjectProvider>,
  );
}

/** Live-announcer nodes whose aria-labelledby target no longer exists. */
function danglingAnnouncerNodes(): HTMLElement[] {
  return [...document.querySelectorAll<HTMLElement>('div[role="img"][aria-labelledby]')].filter(
    (el) => !document.getElementById(el.getAttribute('aria-labelledby') ?? ''),
  );
}

afterEach(() => {
  vi.unstubAllGlobals();
  // react-aria leaves live-announcer portals in <body>; drop any whose
  // labelledby target is gone so the next test's axe run sees a clean document.
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
});

describe('projects page dialogs', () => {
  it('create: closing after a successful submit keeps the page axe-clean', async () => {
    // Hold the POST open so the dialog is still open when the button goes
    // pending — the transition that makes React Aria announce it.
    let resolvePost: () => void = () => {};
    const gate = new Promise<void>((resolve) => {
      resolvePost = resolve;
    });
    stubApi(async () => {
      await gate;
      return Response.json({ id: 'new', name: 'fresh' }, { status: 201 });
    });

    const user = userEvent.setup();
    renderPage();
    await user.click(screen.getByRole('button', { name: 'New Project' }));
    const dialog = await screen.findByRole('dialog', { name: 'Create Project' });
    await user.type(within(dialog).getByRole('textbox', { name: 'Name' }), 'e2e-vm-1');
    await user.click(within(dialog).getByRole('button', { name: 'Create' }));

    await waitFor(() =>
      expect(within(dialog).getByRole('button', { name: 'Create' }).getAttribute('aria-disabled')).toBe('true'),
    );
    resolvePost();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    // The trigger must not keep stale open-state aria after the dialog closes.
    const trigger = screen.getByRole('button', { name: 'New Project' });
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(trigger.getAttribute('aria-controls')).toBeNull();
    // No leftover role="img" nodes pointing at the unmounted submit button.
    expect(danglingAnnouncerNodes()).toHaveLength(0);
    await expectNoA11yViolations(document.body, labRunOptions);
  });

  it('create: a failed submit keeps the dialog open and the page axe-clean', async () => {
    stubApi(async () => Response.json({ title: 'nope' }, { status: 500 }));

    const user = userEvent.setup();
    renderPage();
    await user.click(screen.getByRole('button', { name: 'New Project' }));
    const dialog = await screen.findByRole('dialog', { name: 'Create Project' });
    await user.type(within(dialog).getByRole('textbox', { name: 'Name' }), 'e2e-vm-1');
    await user.click(within(dialog).getByRole('button', { name: 'Create' }));
    await screen.findByRole('alert');

    expect(danglingAnnouncerNodes()).toHaveLength(0);
    await expectNoA11yViolations(document.body, labRunOptions);
  });

  it('delete: closing after a successful delete keeps the page axe-clean', async () => {
    stubApi(async () => new Response(null, { status: 204 }));

    const user = userEvent.setup();
    renderPage();
    const row = screen.getByRole('row', { name: /lab/ });
    await user.click(within(row).getByRole('button', { name: 'Delete' }));
    const dialog = await screen.findByRole('alertdialog', { name: 'Delete Project' });
    await user.type(within(dialog).getByRole('textbox', { name: /Type lab to confirm/ }), 'lab');
    await user.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull());
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    expect(danglingAnnouncerNodes()).toHaveLength(0);
    await expectNoA11yViolations(document.body, labRunOptions);
  });
});