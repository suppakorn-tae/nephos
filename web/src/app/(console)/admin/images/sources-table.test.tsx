// @vitest-environment jsdom
// Admin image sources table: lists sources, adds, saves an edit, deletes,
// shows releases.

import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast, Toaster } from '@/components/ui/toast';
import type { components } from '@/api/schema';
import { SourcesTable } from './sources-table';

type SourceView = components['schemas']['SourceView'];
type FamilyView = components['schemas']['FamilyView'];

const SOURCE_ID = '019a0000-0000-7000-8000-000000000001';
const NEW_SOURCE_ID = '019a0000-0000-7000-8000-000000000002';
const RELEASE_ID = '019a0000-0000-7000-8000-0000000000aa';

function sourceView(overrides: Partial<SourceView> = {}): SourceView {
  return {
    id: SOURCE_ID,
    name: 'ubuntu-lts',
    source_kind: 'ubuntu',
    distro: 'ubuntu',
    track: 'lts',
    offered: 3,
    update_rule: 'releases_security',
    keep_builds: 3,
    default_login_user: 'ubuntu',
    enabled: true,
    default_release_id: RELEASE_ID,
    index_url: null,
    ...overrides,
  };
}

function familyView(overrides: Partial<FamilyView> = {}): FamilyView {
  return {
    id: RELEASE_ID,
    source_id: SOURCE_ID,
    distro: 'ubuntu',
    release: '24.04',
    display_name: 'Ubuntu 24.04 LTS',
    offered: true,
    is_default: true,
    logo: 'ubuntu',
    codename: 'noble',
    ...overrides,
  };
}

/**
 * A fetch stub answering the calls the page makes: the releases of the
 * source, the PATCH, the POST that creates and the DELETE that removes a
 * source. Records every request for assertions. `options.deleteError` makes
 * the DELETE fail with that API error instead of a 204.
 */
function stubApi(
  sources: SourceView[],
  releases: FamilyView[],
  options: { deleteError?: string } = {},
) {
  const requests: { method: string; path: string; body: Record<string, unknown> | null }[] = [];
  const fetchMock = vi.fn(async (input: Request | string, init?: RequestInit) => {
    // openapi-fetch hands us a constructed Request; fall back to input + init.
    const request = input instanceof Request ? input : new Request(input, init);
    const url = new URL(request.url);
    const body = request.body
      ? (JSON.parse(await request.clone().text()) as Record<string, unknown>)
      : null;
    requests.push({ method: request.method, path: url.pathname, body });
    if (request.method === 'GET' && url.pathname === `/api/images/sources/${SOURCE_ID}/releases`) {
      return Response.json(releases);
    }
    if (request.method === 'PATCH' && url.pathname === `/api/images/sources/${SOURCE_ID}`) {
      const updated = sources.find((s) => s.id === SOURCE_ID)!;
      return Response.json({ ...updated, ...body });
    }
    if (request.method === 'POST' && url.pathname === '/api/images/sources') {
      const created: SourceView = {
        ...sourceView(),
        ...(body as Partial<SourceView>),
        id: NEW_SOURCE_ID,
      };
      return Response.json(created, { status: 201 });
    }
    if (request.method === 'DELETE' && url.pathname === `/api/images/sources/${SOURCE_ID}`) {
      if (options.deleteError) {
        return Response.json({ error: options.deleteError }, { status: 404 });
      }
      return new Response(null, { status: 204 });
    }
    return Response.json({ error: `unexpected ${request.method} ${url.pathname}` }, { status: 404 });
  });
  vi.stubGlobal('fetch', fetchMock);
  return { requests };
}

beforeAll(() => {
  process.env.NEPHOS_API_URL = 'http://api.test';
});

afterEach(() => {
  act(() => toast.clear());
  // react-aria leaves live-announcer portals in <body>; drop any whose
  // labelledby target is gone so the next test's axe run sees a clean document.
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
  vi.unstubAllGlobals();
});

describe('SourcesTable', () => {
  it('lists the sources with the fields the API returns', async () => {
    render(<SourcesTable initialSources={[sourceView({ keep_builds: 2 })]} />);
    expect(await screen.findByText('ubuntu-lts')).toBeTruthy();
    expect(screen.getByText('Releases + security')).toBeTruthy();
    expect(screen.getByText('lts')).toBeTruthy();
    expect(screen.getByText('3')).toBeTruthy();
    expect(screen.getByText('2')).toBeTruthy();
    expect(screen.getByText('Yes')).toBeTruthy();
    // The default release id is shown, truncated.
    expect(screen.getByTitle(RELEASE_ID)).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('saves an edit through PATCH and updates the row', async () => {
    const { requests } = stubApi([sourceView()], [familyView()]);
    const user = userEvent.setup();
    render(
      <>
        <SourcesTable initialSources={[sourceView()]} />
        <Toaster />
      </>,
    );

    await user.click(await screen.findByRole('button', { name: /Edit/ }));
    await user.click(await screen.findByRole('button', { name: /Update rule/ }));
    const listbox = await screen.findByRole('listbox');
    await user.click(within(listbox).getByRole('option', { name: 'Manual' }));
    await user.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => {
      const patch = requests.find((r) => r.method === 'PATCH');
      expect(patch).toBeTruthy();
      expect(patch!.path).toBe(`/api/images/sources/${SOURCE_ID}`);
      expect(patch!.body).toMatchObject({
        name: 'ubuntu-lts',
        source_kind: 'ubuntu',
        track: 'lts',
        update_rule: 'manual',
        keep_builds: 3,
        offered: 3,
        enabled: true,
        default_release_id: RELEASE_ID,
      });
    });
    // The table row now shows the new rule.
    expect(await screen.findByText('Manual')).toBeTruthy();
    expect(screen.getByText('Source updated')).toBeTruthy();
  });

  it('shows the releases of the source with the default marked', async () => {
    const { requests } = stubApi([sourceView()], [
      familyView(),
      familyView({
        id: '019a0000-0000-7000-8000-0000000000ab',
        release: '22.04',
        display_name: 'Ubuntu 22.04 LTS',
        codename: 'jammy',
        is_default: false,
      }),
    ]);
    const user = userEvent.setup();
    render(<SourcesTable initialSources={[sourceView()]} />);

    await user.click(await screen.findByRole('button', { name: /Edit/ }));
    // Scope to the releases list: the Select also renders a hidden native
    // <select> whose options carry the same labels.
    const releasesRegion = await screen.findByRole('region', { name: 'Releases' });
    expect(within(releasesRegion).getByText('Ubuntu 24.04 LTS')).toBeTruthy();
    expect(within(releasesRegion).getByText('Ubuntu 22.04 LTS')).toBeTruthy();
    expect(within(releasesRegion).getByText('Default')).toBeTruthy();
    expect(requests).toContainEqual(
      expect.objectContaining({
        method: 'GET',
        path: `/api/images/sources/${SOURCE_ID}/releases`,
      }),
    );
    // The default release is preselected in the form.
    const defaultSelect = screen.getByRole('button', { name: /Default release/ });
    expect(defaultSelect.textContent).toContain('Ubuntu 24.04 LTS');
    await expectNoA11yViolations();
  });

  it('creates a source through POST and adds the row', async () => {
    const { requests } = stubApi([sourceView()], [familyView()]);
    const user = userEvent.setup();
    render(
      <>
        <SourcesTable initialSources={[sourceView()]} />
        <Toaster />
      </>,
    );

    await user.click(await screen.findByRole('button', { name: /Add source/ }));
    const dialog = await screen.findByRole('dialog', { name: 'Add source' });
    await expectNoA11yViolations();

    await user.type(within(dialog).getByLabelText('Name'), 'debian-bookworm');
    await user.type(within(dialog).getByLabelText('Distro'), 'debian');
    await user.type(within(dialog).getByLabelText('Default login user'), 'debian');
    await user.click(within(dialog).getByRole('button', { name: /Source kind/ }));
    const listbox = await screen.findByRole('listbox');
    await user.click(within(listbox).getByRole('option', { name: 'Debian' }));
    await user.click(within(dialog).getByRole('button', { name: 'Add source' }));

    await waitFor(() => {
      const post = requests.find((r) => r.method === 'POST');
      expect(post).toBeTruthy();
      expect(post!.path).toBe('/api/images/sources');
      expect(post!.body).toMatchObject({
        name: 'debian-bookworm',
        distro: 'debian',
        source_kind: 'debian',
        default_login_user: 'debian',
        track: 'lts',
        update_rule: 'releases_security',
        offered: 3,
        keep_builds: 3,
        enabled: true,
        index_url: null,
        default_release_id: null,
      });
    });
    // The table now lists both sources.
    const table = screen.getByRole('grid', { name: 'Image sources' });
    expect(await within(table).findByText('debian-bookworm')).toBeTruthy();
    expect(within(table).getByText('ubuntu-lts')).toBeTruthy();
    expect(screen.getByText('Source added')).toBeTruthy();
  });

  it('asks to confirm a delete by typing the source name', async () => {
    stubApi([sourceView()], [familyView()]);
    const user = userEvent.setup();
    render(
      <>
        <SourcesTable initialSources={[sourceView()]} />
        <Toaster />
      </>,
    );

    await user.click(await screen.findByRole('button', { name: /Edit/ }));
    await user.click(await screen.findByRole('button', { name: 'Delete' }));

    const confirm = await screen.findByRole('alertdialog', { name: 'Delete source' });
    expect(within(confirm).getByText('Type ubuntu-lts to confirm')).toBeTruthy();
    const confirmButton = within(confirm).getByRole('button', { name: 'Delete' });
    expect(confirmButton.hasAttribute('disabled')).toBe(true);

    // A wrong name does not enable the button; the exact one does.
    const nameInput = within(confirm).getByLabelText('Type ubuntu-lts to confirm');
    await user.type(nameInput, 'wrong');
    expect(confirmButton.hasAttribute('disabled')).toBe(true);
    await user.clear(nameInput);
    await user.type(nameInput, 'ubuntu-lts');
    expect(confirmButton.hasAttribute('disabled')).toBe(false);
    await expectNoA11yViolations();
  });

  it('deletes the source once the name is typed', async () => {
    const { requests } = stubApi([sourceView()], [familyView()]);
    const user = userEvent.setup();
    render(
      <>
        <SourcesTable initialSources={[sourceView()]} />
        <Toaster />
      </>,
    );

    await user.click(await screen.findByRole('button', { name: /Edit/ }));
    await user.click(await screen.findByRole('button', { name: 'Delete' }));
    const confirm = await screen.findByRole('alertdialog', { name: 'Delete source' });
    await user.type(within(confirm).getByLabelText('Type ubuntu-lts to confirm'), 'ubuntu-lts');
    await user.click(within(confirm).getByRole('button', { name: 'Delete' }));

    await waitFor(() => {
      const del = requests.find((r) => r.method === 'DELETE');
      expect(del).toBeTruthy();
      expect(del!.path).toBe(`/api/images/sources/${SOURCE_ID}`);
    });
    // The row is gone and the table is empty again.
    expect(await screen.findByText('No image sources')).toBeTruthy();
    expect(screen.getByText('Source deleted')).toBeTruthy();
  });

  it('shows the API error inline when the delete fails', async () => {
    stubApi([sourceView()], [familyView()], {
      deleteError: 'the source does not exist',
    });
    const user = userEvent.setup();
    render(
      <>
        <SourcesTable initialSources={[sourceView()]} />
        <Toaster />
      </>,
    );

    await user.click(await screen.findByRole('button', { name: /Edit/ }));
    await user.click(await screen.findByRole('button', { name: 'Delete' }));
    const confirm = await screen.findByRole('alertdialog', { name: 'Delete source' });
    await user.type(within(confirm).getByLabelText('Type ubuntu-lts to confirm'), 'ubuntu-lts');
    await user.click(within(confirm).getByRole('button', { name: 'Delete' }));

    // The error shows inside the dialog, which stays open; the row remains.
    expect((await screen.findByRole('alert')).textContent).toContain('the source does not exist');
    expect(screen.getByRole('alertdialog', { name: 'Delete source' })).toBeTruthy();
    // The open dialogs hide the page behind them from role queries.
    const table = screen.getByRole('grid', { name: 'Image sources', hidden: true });
    expect(within(table).getByText('ubuntu-lts')).toBeTruthy();
  });
});