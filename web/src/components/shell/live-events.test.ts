// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeEventSource } from './fake-event-source';
import { connectLiveEvents, eventsUrl, type LiveEvent, type LiveStatus } from './live-events';

function setup(extra: { initialDelayMs?: number; maxDelayMs?: number } = {}) {
  const events: LiveEvent[] = [];
  const statuses: LiveStatus[] = [];
  const stop = connectLiveEvents({
    url: '/api/events?project=p1',
    onEvent: (event) => events.push(event),
    onStatus: (status) => statuses.push(status),
    createEventSource: (url) => new FakeEventSource(url),
    random: () => 0.5, // no jitter
    ...extra,
  });
  return { events, statuses, stop };
}

describe('connectLiveEvents', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeEventSource.reset();
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('opens the stream, reports live and delivers parsed events with their ids', () => {
    const { events, statuses } = setup();
    expect(FakeEventSource.last.url).toBe('/api/events?project=p1');
    expect(statuses).toEqual(['connecting']);

    FakeEventSource.last.open();
    FakeEventSource.last.emit('resource', '{"kind":"vm","name":"web-1"}', '41');
    FakeEventSource.last.emit('step', 'not json', '42');
    FakeEventSource.last.emit('resync', '');

    expect(statuses).toEqual(['connecting', 'live']);
    expect(events).toEqual([
      { type: 'resource', id: '41', data: { kind: 'vm', name: 'web-1' } },
      { type: 'step', id: '42', data: 'not json' },
      { type: 'resync', id: null, data: '' },
    ]);
  });

  it('only pauses while the browser retries by itself, and does not open a second stream', () => {
    const { statuses } = setup();
    FakeEventSource.last.open();
    FakeEventSource.last.failRetrying();
    expect(statuses).toEqual(['connecting', 'live', 'paused']);
    vi.advanceTimersByTime(120_000);
    expect(FakeEventSource.instances).toHaveLength(1);

    FakeEventSource.last.open(); // the browser reconnected with Last-Event-ID
    expect(statuses.at(-1)).toBe('live');
  });

  it('retries with exponential backoff when the endpoint is down, quietly', () => {
    const errors = vi.spyOn(console, 'error').mockImplementation(() => {});
    const warnings = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const { statuses } = setup({ initialDelayMs: 1_000, maxDelayMs: 4_000 });

    FakeEventSource.last.failClosed();
    expect(statuses).toEqual(['connecting', 'paused']);
    expect(FakeEventSource.instances[0]?.closed).toBe(true);

    vi.advanceTimersByTime(999);
    expect(FakeEventSource.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(FakeEventSource.instances).toHaveLength(2);

    FakeEventSource.last.failClosed(); // waits 2 s
    vi.advanceTimersByTime(1_999);
    expect(FakeEventSource.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(FakeEventSource.instances).toHaveLength(3);

    FakeEventSource.last.failClosed(); // 4 s
    vi.advanceTimersByTime(4_000);
    expect(FakeEventSource.instances).toHaveLength(4);

    FakeEventSource.last.failClosed(); // capped at 4 s
    vi.advanceTimersByTime(4_000);
    expect(FakeEventSource.instances).toHaveLength(5);

    expect(statuses).toEqual(['connecting', 'paused']); // no flapping
    expect(errors).not.toHaveBeenCalled();
    expect(warnings).not.toHaveBeenCalled();
  });

  it('asks readers to refetch (resync) once a fresh stream opens, because Last-Event-ID is lost', () => {
    const { events, statuses } = setup();
    FakeEventSource.last.open();
    FakeEventSource.last.failClosed();
    vi.advanceTimersByTime(1_000);
    FakeEventSource.last.open();

    expect(events).toEqual([{ type: 'resync', id: null, data: null }]);
    expect(statuses.at(-1)).toBe('live');

    // The backoff starts over after a successful open.
    FakeEventSource.last.failClosed();
    vi.advanceTimersByTime(1_000);
    expect(FakeEventSource.instances).toHaveLength(3);
  });

  it('does not resync when the very first attempt succeeds', () => {
    const { events } = setup();
    FakeEventSource.last.open();
    expect(events).toEqual([]);
  });

  it('retries at once when the browser goes back online', () => {
    setup();
    FakeEventSource.last.failClosed();
    window.dispatchEvent(new Event('online'));
    expect(FakeEventSource.instances).toHaveLength(2);
  });

  it('stops for good when closed: no more events, no retry', () => {
    const { events, stop } = setup();
    FakeEventSource.last.open();
    const first = FakeEventSource.last;
    stop();
    expect(first.closed).toBe(true);
    first.emit('resource', '{}', '1');
    expect(events).toEqual([]);

    const second = setup();
    FakeEventSource.last.failClosed();
    second.stop();
    vi.advanceTimersByTime(60_000);
    expect(FakeEventSource.instances).toHaveLength(2);
  });

  it('reports paused when the browser has no EventSource', () => {
    const statuses: LiveStatus[] = [];
    vi.stubGlobal('EventSource', undefined);
    connectLiveEvents({ url: '/x', onEvent: () => {}, onStatus: (s) => statuses.push(s) });
    vi.unstubAllGlobals();
    expect(statuses).toEqual(['connecting', 'paused']);
  });

  it('reports unauthenticated and cancels the backoff when the stream answers 401', async () => {
    const fetchMock = vi.fn(async () => ({ status: 401, body: null }) as unknown as Response);
    vi.stubGlobal('fetch', fetchMock);
    const { statuses } = setup({ initialDelayMs: 1_000, maxDelayMs: 4_000 });

    FakeEventSource.last.failClosed();
    expect(statuses).toEqual(['connecting', 'paused']); // while the answer is read
    await vi.advanceTimersByTimeAsync(60_000);

    expect(statuses).toEqual(['connecting', 'paused', 'unauthenticated']);
    expect(FakeEventSource.instances).toHaveLength(1); // no retry storm
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/events?project=p1',
      expect.objectContaining({ credentials: 'same-origin' }),
    );
  });

  it('keeps the backoff for other HTTP errors, like 503', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ status: 503, body: null }) as unknown as Response));
    const { statuses } = setup({ initialDelayMs: 1_000, maxDelayMs: 4_000 });

    FakeEventSource.last.failClosed();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(FakeEventSource.instances).toHaveLength(2);
    expect(statuses).toEqual(['connecting', 'paused']);
  });

  it('keeps the backoff when the answer cannot be read (network down)', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('failed to fetch');
      }),
    );
    const { statuses } = setup({ initialDelayMs: 1_000, maxDelayMs: 4_000 });

    FakeEventSource.last.failClosed();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(FakeEventSource.instances).toHaveLength(2);
    expect(statuses).toEqual(['connecting', 'paused']);
  });
});

describe('eventsUrl', () => {
  it('appends project only when it is a UUID', () => {
    const id = '01953e66-7a14-7088-9a3c-2f4b6d8e0a12';
    expect(eventsUrl('/api/events')).toBe('/api/events');
    expect(eventsUrl('/api/events', null)).toBe('/api/events');
    expect(eventsUrl('/api/events', '')).toBe('/api/events');
    expect(eventsUrl('/api/events', 'default')).toBe('/api/events');
    expect(eventsUrl('/api/events', 'p-ml')).toBe('/api/events');
    expect(eventsUrl('/api/events', id)).toBe(`/api/events?project=${id}`);
  });
});
