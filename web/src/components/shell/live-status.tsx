// Subtle "live updates paused" indicator for the top bar.

'use client';

import { PauseIcon } from './icons';
import { useLiveStatus } from './live-events-provider';

/**
 * The region is always in the page so screen readers announce the change; it
 * is empty while updates flow. Shown only after a failure: never while the
 * first connection is still being made, and never for `unauthenticated` —
 * a visitor who is simply not signed in should not get a permanent notice.
 */
export function LiveStatus() {
  const status = useLiveStatus();
  return (
    <div role="status" className="flex items-center">
      {status === 'paused' ? (
        <span className="inline-flex items-center gap-1.5 px-3 text-xs text-[#9ba3b5]">
          <PauseIcon className="size-3.5" />
          Live updates paused
        </span>
      ) : null}
    </div>
  );
}
