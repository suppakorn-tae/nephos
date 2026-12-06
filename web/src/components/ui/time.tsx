'use client';

import { createContext, useContext, useSyncExternalStore, type ReactNode } from 'react';
import { Focusable, TooltipTrigger } from 'react-aria-components';
import { FALLBACK_TIME_ZONE, formatDateTime, formatRelative, toDate } from '@/lib/format';
import { Tooltip } from './tooltip';

const TimeZoneContext = createContext<string>(FALLBACK_TIME_ZONE);

/** Provide the person's zone (profile setting, else the server default `NEPHOS_DEFAULT_TZ`). */
export function TimeZoneProvider({
  timeZone,
  children,
}: {
  timeZone: string;
  children: ReactNode;
}) {
  return <TimeZoneContext.Provider value={timeZone}>{children}</TimeZoneContext.Provider>;
}

export function useTimeZone(): string {
  return useContext(TimeZoneContext);
}

const MINUTE = 60_000;

function subscribeMinute(onChange: () => void) {
  const id = setInterval(onChange, MINUTE);
  return () => clearInterval(id);
}

/** Current time rounded to the minute; `null` on the server so hydration matches. */
function useNow(enabled: boolean): number | null {
  return useSyncExternalStore(
    enabled ? subscribeMinute : () => () => {},
    () => (enabled ? Math.floor(Date.now() / MINUTE) * MINUTE : null),
    () => null,
  );
}

/**
 * A timestamp in the user's zone with the zone label ("21:31 GMT+7"). With
 * `relative` it reads "2 h ago" and the exact time shows on hover and keyboard
 * focus (UX-10). Renders the exact time until the browser knows "now".
 */
export function Time({
  value,
  relative = false,
  date = true,
  timeZone,
}: {
  value: string | number | Date;
  relative?: boolean;
  /** Include the date in the exact form. */
  date?: boolean;
  timeZone?: string;
}) {
  const contextZone = useTimeZone();
  const zone = timeZone ?? contextZone;
  const now = useNow(relative);
  const instant = toDate(value);
  if (!instant) return <span>-</span>;

  const exact = formatDateTime(instant, { timeZone: zone, date, seconds: false });
  if (!relative || now === null) {
    return <time dateTime={instant.toISOString()}>{exact}</time>;
  }
  return (
    <TooltipTrigger delay={300}>
      <Focusable>
        <time
          dateTime={instant.toISOString()}
          tabIndex={0}
          className="cursor-default underline decoration-dotted decoration-border-strong underline-offset-4 outline-none data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-2 data-[focus-visible]:outline-focus"
        >
          {formatRelative(instant, now)}
        </time>
      </Focusable>
      <Tooltip>{exact}</Tooltip>
    </TooltipTrigger>
  );
}
