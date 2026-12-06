// Server-Sent Events connection to /api/events: reconnect with backoff, never noisy when the API is down.

export type LiveEventType = 'resource' | 'operation' | 'step' | 'resync';

export interface LiveEvent {
  type: LiveEventType;
  /** The outbox ID of the event; `null` for a synthetic `resync`. */
  id: string | null;
  /** Parsed JSON body (the raw text when it is not JSON). */
  data: unknown;
}

/** `connecting` before the first answer, `live` while the stream is open, `paused` after a failure. */
export type LiveStatus = 'connecting' | 'live' | 'paused';

/** The part of `EventSource` this module uses, so tests can pass a fake. */
export interface EventSourceLike {
  readonly readyState: number;
  onopen: ((event: Event) => void) | null;
  onerror: ((event: Event) => void) | null;
  addEventListener(type: string, listener: (event: MessageEvent<string>) => void): void;
  close(): void;
}

/** `EventSource.CLOSED`: the browser gave up (HTTP error, wrong content type) and will not retry. */
const CLOSED = 2;

const EVENT_TYPES: readonly LiveEventType[] = ['resource', 'operation', 'step', 'resync'];

export interface ConnectOptions {
  url: string;
  onEvent: (event: LiveEvent) => void;
  onStatus: (status: LiveStatus) => void;
  createEventSource?: (url: string) => EventSourceLike;
  /** First retry delay and the ceiling it doubles up to. */
  initialDelayMs?: number;
  maxDelayMs?: number;
  /** Returns 0..1; spreads retries out by +-20%. */
  random?: () => number;
}

function parseData(raw: string): unknown {
  try {
    return JSON.parse(raw);
  } catch {
    return raw;
  }
}

/**
 * Opens the event stream and keeps it open; returns a function that closes it.
 *
 * - While the browser is retrying by itself (`readyState` CONNECTING) it resends
 *   `Last-Event-ID`, so nothing is missed and we only report `paused`.
 * - When the browser gives up (`CLOSED`, e.g. the endpoint answered 404 or 503)
 *   we open a new `EventSource` after an exponential backoff. A new object
 *   cannot send `Last-Event-ID`, so once it opens we emit a synthetic `resync`
 *   and the readers refetch what they show.
 * - Nothing is logged: a down API is a state, not an error.
 */
export function connectLiveEvents(options: ConnectOptions): () => void {
  const {
    url,
    onEvent,
    onStatus,
    initialDelayMs = 1_000,
    maxDelayMs = 30_000,
    random = Math.random,
  } = options;
  const factory =
    options.createEventSource ??
    (typeof EventSource === 'undefined'
      ? null
      : (target: string) => new EventSource(target) as unknown as EventSourceLike);

  onStatus('connecting');
  if (!factory) {
    onStatus('paused');
    return () => {};
  }

  let source: EventSourceLike | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let attempt = 0;
  let stopped = false;
  let needsResync = false;
  let status: LiveStatus = 'connecting';

  const setStatus = (next: LiveStatus) => {
    if (status === next) return;
    status = next;
    onStatus(next);
  };

  const open = () => {
    timer = null;
    const current = factory(url);
    source = current;

    current.onopen = () => {
      if (stopped || source !== current) return;
      attempt = 0;
      if (needsResync) {
        needsResync = false;
        onEvent({ type: 'resync', id: null, data: null });
      }
      setStatus('live');
    };

    for (const type of EVENT_TYPES) {
      current.addEventListener(type, (message) => {
        if (stopped || source !== current) return;
        onEvent({ type, id: message.lastEventId || null, data: parseData(message.data) });
      });
    }

    current.onerror = () => {
      if (stopped || source !== current) return;
      setStatus('paused');
      if (current.readyState !== CLOSED) return; // the browser is retrying with Last-Event-ID
      current.close();
      source = null;
      needsResync = true;
      const base = Math.min(maxDelayMs, initialDelayMs * 2 ** attempt);
      attempt += 1;
      timer = setTimeout(open, Math.round(base * (0.8 + 0.4 * random())));
    };
  };

  /** Back online: skip the rest of the wait. */
  const onOnline = () => {
    if (stopped || timer === null) return;
    clearTimeout(timer);
    attempt = 0;
    open();
  };
  if (typeof window !== 'undefined') window.addEventListener('online', onOnline);

  open();

  return () => {
    stopped = true;
    if (timer !== null) clearTimeout(timer);
    if (typeof window !== 'undefined') window.removeEventListener('online', onOnline);
    source?.close();
    source = null;
  };
}
