// Hook: runs a refetch when the live event stream reports a change, coalescing bursts.

'use client';

import { useEffect, useRef } from 'react';
import { useLiveEvents } from '@/components/shell/live-events-provider';

/** Any resource, operation, step or resync event re-reads what the page shows (UX-06). */
export function useLiveRefresh(refetch: () => void, delayMs = 150): void {
  const latest = useRef(refetch);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => {
    latest.current = refetch;
  });
  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
    },
    [],
  );
  useLiveEvents(() => {
    if (timer.current) return;
    timer.current = setTimeout(() => {
      timer.current = null;
      latest.current();
    }, delayMs);
  });
}
