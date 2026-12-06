// @vitest-environment jsdom
// The "Live updates paused" notice in the top bar: shown on failure, suppressed when not signed in.

import { act, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeEventSource } from './fake-event-source';
import { LiveEventsProvider } from './live-events-provider';
import { LiveStatus } from './live-status';

// A stable identity, so the provider does not tear the stream down on re-render.
const createFake = (url: string) => new FakeEventSource(url);

function renderWithStream() {
  render(
    <LiveEventsProvider createEventSource={createFake}>
      <LiveStatus />
    </LiveEventsProvider>,
  );
}

beforeEach(() => {
  FakeEventSource.reset();
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('LiveStatus', () => {
  it('shows nothing while the first connection is being made or updates flow', () => {
    renderWithStream();
    expect(screen.getByRole('status').textContent).toBe('');
    act(() => FakeEventSource.last.open());
    expect(screen.getByRole('status').textContent).toBe('');
    expect(FakeEventSource.instances).toHaveLength(1);
  });

  it('shows a subtle notice when the stream fails with a retryable error', () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => ({ status: 503, body: null }) as unknown as Response),
    );
    renderWithStream();
    act(() => FakeEventSource.last.failClosed());
    expect(screen.getByRole('status').textContent).toBe('Live updates paused');
    expect(FakeEventSource.instances).toHaveLength(1);
  });

  it('suppresses the notice when the stream answers 401 (the visitor is not signed in)', async () => {
    const fetchMock = vi.fn(async () => ({ status: 401, body: null }) as unknown as Response);
    vi.stubGlobal('fetch', fetchMock);
    renderWithStream();
    act(() => FakeEventSource.last.failClosed());
    expect(screen.getByRole('status').textContent).toBe('Live updates paused'); // in the meantime
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe(''));
    expect(FakeEventSource.instances).toHaveLength(1); // the backoff was cancelled
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});
