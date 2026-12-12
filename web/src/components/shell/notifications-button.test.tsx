// @vitest-environment jsdom
// The notifications bell (MON-05): the unread count on the bell, the feed in
// the popover, and mark read on interaction. The API is mocked with a
// stubbed global fetch, like the other shell tests.

import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { NotificationsButton } from './notifications-button';

const HOUR = 3_600_000;

const ALERT_A = {
  id: '019b1c00-0000-7000-8000-0000000000a1',
  project_id: '019b1c00-0000-7000-8000-000000000001',
  resource_id: '019b1c00-0000-7000-8000-0000000000b1',
  alert_type: 'vm_stopped',
  message: 'web-1 stopped unexpectedly',
  raised_at: new Date(Date.now() - 5 * HOUR).toISOString(),
  read_at: null,
};

const ALERT_B = {
  id: '019b1c00-0000-7000-8000-0000000000a2',
  project_id: '019b1c00-0000-7000-8000-000000000001',
  resource_id: '019b1c00-0000-7000-8000-0000000000b2',
  alert_type: 'fs_full',
  message: 'data-1 filesystem over 90%',
  raised_at: new Date(Date.now() - 26 * HOUR).toISOString(),
  read_at: new Date(Date.now() - HOUR).toISOString(),
};

interface ApiOptions {
  notifications?: unknown[];
  failList?: boolean;
  failMark?: boolean;
}

interface ApiMock {
  calls: string[];
}

/** Stubs global fetch with a tiny router over the two feed endpoints. */
function mockApi(options: ApiOptions = {}): ApiMock {
  const calls: string[] = [];
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? 'GET';
    calls.push(`${method} ${url}`);
    if (method === 'POST' && /\/api\/notifications\/[^/]+\/read$/.test(url)) {
      return options.failMark
        ? new Response(null, { status: 500 })
        : new Response(null, { status: 204 });
    }
    if (method === 'GET' && url.split('?')[0] === '/api/notifications') {
      if (options.failList) return new Response(null, { status: 503 });
      return new Response(JSON.stringify(options.notifications ?? []), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }
    return new Response(null, { status: 404 });
  });
  vi.stubGlobal('fetch', fetchMock);
  return { calls };
}

function bell(name: string) {
  return screen.findByRole('button', { name });
}

async function openPopover(bellName = 'Notifications') {
  const user = userEvent.setup();
  await user.click(await bell(bellName));
  return screen.findByRole('dialog', { name: 'Notifications' });
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('NotificationsButton', () => {
  it('shows the unread count on the bell', async () => {
    mockApi({ notifications: [ALERT_A, { ...ALERT_B, read_at: null }] });
    render(<NotificationsButton />);
    const button = await bell('Notifications, 2 unread');
    expect(button).toBeTruthy();
    // The badge itself is decorative; the count lives in the accessible name.
    expect(screen.getByText('2').closest('span')?.getAttribute('aria-hidden')).toBe('true');
  });

  it('shows no count when everything is read', async () => {
    mockApi({ notifications: [ALERT_B] });
    render(<NotificationsButton />);
    await bell('Notifications');
    expect(screen.queryByText('1')).toBeNull();
  });

  it('lists the alerts with their type and time in the popover', async () => {
    mockApi({ notifications: [ALERT_A, ALERT_B] });
    render(<NotificationsButton />);
    await bell('Notifications, 1 unread');
    await openPopover('Notifications, 1 unread');
    expect(screen.getByText('web-1 stopped unexpectedly')).toBeTruthy();
    expect(screen.getByText('data-1 filesystem over 90%')).toBeTruthy();
    expect(screen.getByText(/Virtual Machine stopped unexpectedly/)).toBeTruthy();
    expect(screen.getByText(/Filesystem over 90%/)).toBeTruthy();
    // Each row carries the alert's instant; the attribute is the exact time.
    expect(document.querySelector(`time[datetime="${ALERT_A.raised_at}"]`)).toBeTruthy();
    expect(document.querySelector(`time[datetime="${ALERT_B.raised_at}"]`)).toBeTruthy();
    // The read alert is offered no action; the unread one is.
    expect(
      screen.getByRole('button', { name: 'Mark as read: web-1 stopped unexpectedly' }),
    ).toBeTruthy();
    const readRow = screen.getByRole('button', { name: 'data-1 filesystem over 90%' });
    expect(readRow.hasAttribute('disabled')).toBe(true);
  });

  it('marks an alert read when it is activated', async () => {
    const { calls } = mockApi({ notifications: [ALERT_A, ALERT_B] });
    render(<NotificationsButton />);
    await bell('Notifications, 1 unread');
    const user = userEvent.setup();
    await user.click(await bell('Notifications, 1 unread'));
    await screen.findByRole('dialog', { name: 'Notifications' });

    await user.click(screen.getByRole('button', { name: 'Mark as read: web-1 stopped unexpectedly' }));

    await waitFor(() =>
      expect(calls).toContain(`POST /api/notifications/${ALERT_A.id}/read`),
    );
    // The row is read: no longer actionable (its label drops the action).
    expect(
      screen.queryByRole('button', { name: 'Mark as read: web-1 stopped unexpectedly' }),
    ).toBeNull();
    const marked = screen.getByRole('button', { name: 'web-1 stopped unexpectedly' });
    expect(marked.hasAttribute('disabled')).toBe(true);
    // Close the popover before checking the bell: React Aria hides the
    // trigger from assistive tech while the open dialog holds focus. With
    // the dialog closed, the bell shows zero unread (no count in its name).
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await bell('Notifications');
    expect(
      screen.queryByRole('button', { name: 'Notifications, 1 unread' }),
    ).toBeNull();
  });

  it('opens with the keyboard', async () => {
    mockApi({ notifications: [ALERT_A] });
    render(<NotificationsButton />);
    const button = await bell('Notifications, 1 unread');
    button.focus();
    const user = userEvent.setup();
    await user.keyboard('{Enter}');
    await screen.findByRole('dialog', { name: 'Notifications' });
    expect(screen.getByText('web-1 stopped unexpectedly')).toBeTruthy();
  });

  it('keeps the real empty state', async () => {
    mockApi({ notifications: [] });
    render(<NotificationsButton />);
    await bell('Notifications');
    await openPopover();
    expect(
      screen.getByText(
        'You are all caught up. Finished operations and alerts will show up here.',
      ),
    ).toBeTruthy();
  });

  it('shows an unavailable notice when the feed fails', async () => {
    mockApi({ failList: true });
    render(<NotificationsButton />);
    await bell('Notifications');
    await openPopover();
    expect(screen.getByText('Notifications are unavailable right now.')).toBeTruthy();
  });

  it('reloads the feed when marking read fails', async () => {
    const { calls } = mockApi({ notifications: [ALERT_A], failMark: true });
    render(<NotificationsButton />);
    await bell('Notifications, 1 unread');
    const user = userEvent.setup();
    await user.click(await bell('Notifications, 1 unread'));
    await screen.findByRole('dialog', { name: 'Notifications' });
    await user.click(screen.getByRole('button', { name: 'Mark as read: web-1 stopped unexpectedly' }));

    // Mount, open, and the reload after the failed mark.
    await waitFor(() =>
      expect(calls.filter((call) => call === 'GET /api/notifications').length).toBeGreaterThanOrEqual(3),
    );
    // The reloaded feed still shows the alert as unread, so it stays actionable.
    expect(
      screen.getByRole('button', { name: 'Mark as read: web-1 stopped unexpectedly' }),
    ).toBeTruthy();
  });
});