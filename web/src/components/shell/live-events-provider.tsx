// React context that exposes the live event stream and its status to the console.

'use client';

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';
import {
  connectLiveEvents,
  eventsUrl,
  type EventSourceLike,
  type LiveEvent,
  type LiveStatus,
} from './live-events';

export type LiveEventListener = (event: LiveEvent) => void;

interface LiveEventsContextValue {
  status: LiveStatus;
  subscribe: (listener: LiveEventListener) => () => void;
}

const LiveEventsContext = createContext<LiveEventsContextValue | null>(null);

export interface LiveEventsProviderProps {
  /**
   * Only events of this project (`/api/events?project=`); the parameter is
   * sent only when the id is a UUID, as the API requires. Reconnects on change.
   */
  project?: string | undefined;
  /** Same-origin path of the stream; Caddy routes `/api` to the server. */
  path?: string;
  /** For tests. */
  createEventSource?: (url: string) => EventSourceLike;
  children: ReactNode;
}

/**
 * One SSE stream per tab (docs/architecture.md, Dashboard). Children read
 * events with `useLiveEvents` and the connection state with `useLiveStatus`;
 * the stream is down-tolerant, see `connectLiveEvents`.
 */
export function LiveEventsProvider({
  project,
  path = '/api/events',
  createEventSource,
  children,
}: LiveEventsProviderProps) {
  const [status, setStatus] = useState<LiveStatus>('connecting');
  const listeners = useRef(new Set<LiveEventListener>());
  const url = eventsUrl(path, project);

  useEffect(() => {
    const options = {
      url,
      onStatus: setStatus,
      onEvent: (event: LiveEvent) => {
        for (const listener of listeners.current) listener(event);
      },
    };
    return connectLiveEvents(createEventSource ? { ...options, createEventSource } : options);
  }, [url, createEventSource]);

  const subscribe = useCallback((listener: LiveEventListener) => {
    listeners.current.add(listener);
    return () => {
      listeners.current.delete(listener);
    };
  }, []);

  const value = useMemo(() => ({ status, subscribe }), [status, subscribe]);
  return <LiveEventsContext.Provider value={value}>{children}</LiveEventsContext.Provider>;
}

function useLiveContext(): LiveEventsContextValue {
  const context = useContext(LiveEventsContext);
  if (!context) throw new Error('Live events hooks must be used inside <LiveEventsProvider>.');
  return context;
}

/** Whether live updates are flowing. */
export function useLiveStatus(): LiveStatus {
  return useLiveContext().status;
}

/**
 * Calls `listener` for every event (`resource`, `operation`, `step`, `resync`).
 * The latest `listener` is always used, so it need not be memoised.
 */
export function useLiveEvents(listener: LiveEventListener): void {
  const { subscribe } = useLiveContext();
  const latest = useRef(listener);
  useEffect(() => {
    latest.current = listener;
  });
  useEffect(() => subscribe((event) => latest.current(event)), [subscribe]);
}
