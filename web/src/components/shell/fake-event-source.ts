// A controllable EventSource for tests: open, emit and fail on demand.

import type { EventSourceLike } from './live-events';

type Listener = (event: MessageEvent<string>) => void;

export class FakeEventSource implements EventSourceLike {
  static instances: FakeEventSource[] = [];
  static reset() {
    FakeEventSource.instances = [];
  }
  static get last(): FakeEventSource {
    const last = FakeEventSource.instances.at(-1);
    if (!last) throw new Error('No EventSource was created.');
    return last;
  }

  /** 0 connecting, 1 open, 2 closed (as `EventSource`). */
  readyState = 0;
  onopen: ((event: Event) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;
  closed = false;
  private listeners = new Map<string, Listener[]>();

  constructor(readonly url: string) {
    FakeEventSource.instances.push(this);
  }

  addEventListener(type: string, listener: Listener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  close() {
    this.closed = true;
    this.readyState = 2;
  }

  open() {
    this.readyState = 1;
    this.onopen?.(new Event('open'));
  }

  emit(type: string, data: string, lastEventId = '') {
    const event = new MessageEvent<string>(type, { data, lastEventId });
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }

  /** The browser is retrying by itself (it keeps Last-Event-ID). */
  failRetrying() {
    this.readyState = 0;
    this.onerror?.(new Event('error'));
  }

  /** The browser gave up, e.g. the endpoint answered 404 or 503. */
  failClosed() {
    this.readyState = 2;
    this.onerror?.(new Event('error'));
  }
}
