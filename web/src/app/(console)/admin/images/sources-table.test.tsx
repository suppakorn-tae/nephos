// @vitest-environment jsdom
// Admin image sources table: lists sources, saves an edit, shows releases.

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
 * A fetch stub answering the two calls the page makes: the releases of the
 * source and the PATCH. Records every request for assertions.
 */
function stubApi(sources: SourceView[], releases: FamilyView[]) {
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
});