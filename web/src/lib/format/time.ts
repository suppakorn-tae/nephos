/**
 * Times are stored and sent in UTC (RFC 3339 with `Z`, UX-08) and shown in the
 * person's time zone. `NEPHOS_DEFAULT_TZ` (UX-09) is the server's setting; this
 * module does not read it. Callers pass the zone, and `FALLBACK_TIME_ZONE`
 * (`Asia/Bangkok`) applies when none is given.
 */
export const FALLBACK_TIME_ZONE = 'Asia/Bangkok';

const LOCALE = 'en-GB';

/** Parse an RFC 3339 string or accept a `Date`. Returns `null` for anything invalid. */
export function toDate(value: string | number | Date): Date | null {
  const date = value instanceof Date ? value : new Date(value);
  return Number.isNaN(date.getTime()) ? null : date;
}

/** True if `timeZone` is a valid IANA name for this runtime. */
export function isValidTimeZone(timeZone: string): boolean {
  try {
    new Intl.DateTimeFormat(LOCALE, { timeZone });
    return true;
  } catch {
    return false;
  }
}

/** The zone label as the design shows it: "GMT+7", "GMT+5:30", "GMT" (UX-10). */
export function zoneLabel(timeZone: string, at: string | number | Date = new Date()): string {
  const date = toDate(at) ?? new Date();
  const part = new Intl.DateTimeFormat(LOCALE, { timeZone, timeZoneName: 'shortOffset' })
    .formatToParts(date)
    .find((candidate) => candidate.type === 'timeZoneName');
  // Intl says "GMT+0" for UTC and London in winter; the design says "GMT".
  return part ? part.value.replace(/^GMT[+-]0$/, 'GMT') : timeZone;
}

export interface FormatTimeOptions {
  timeZone?: string;
  /** Include the date. Default `false` (time only). */
  date?: boolean;
  /** Append the zone label ("21:31 GMT+7"). Default `true`. */
  zone?: boolean;
  seconds?: boolean;
}

/**
 * `formatDateTime('2026-12-05T14:31:00Z', { timeZone: 'Asia/Bangkok' })` is
 * `"21:31 GMT+7"`; with `date: true` it is `"5 Dec 2026, 21:31 GMT+7"`.
 * Returns `"-"` for an invalid value.
 */
export function formatDateTime(
  value: string | number | Date,
  {
    timeZone = FALLBACK_TIME_ZONE,
    date = false,
    zone = true,
    seconds = false,
  }: FormatTimeOptions = {},
): string {
  const instant = toDate(value);
  if (!instant) return '-';
  const text = new Intl.DateTimeFormat(LOCALE, {
    timeZone,
    ...(date ? { day: 'numeric', month: 'short', year: 'numeric' } : {}),
    hour: '2-digit',
    minute: '2-digit',
    ...(seconds ? { second: '2-digit' } : {}),
    hourCycle: 'h23',
  }).format(instant);
  return zone ? `${text} ${zoneLabel(timeZone, instant)}` : text;
}

const UNITS: ReadonlyArray<readonly [label: string, seconds: number]> = [
  ['d', 86_400],
  ['h', 3_600],
  ['min', 60],
];

/** "just now", "2 min ago", "2 h ago", "3 d ago", or "in 5 min". Older than 30 days: use the absolute time. */
export function formatRelative(
  value: string | number | Date,
  now: number | Date = Date.now(),
): string {
  const instant = toDate(value);
  const reference = toDate(now);
  if (!instant || !reference) return '-';
  const seconds = Math.round((reference.getTime() - instant.getTime()) / 1000);
  const abs = Math.abs(seconds);
  if (abs < 45) return 'just now';
  const [label, size] = UNITS.find(([, unitSeconds]) => abs >= unitSeconds) ?? UNITS[2]!;
  const amount = Math.max(1, Math.round(abs / size));
  return seconds >= 0 ? `${amount} ${label} ago` : `in ${amount} ${label}`;
}
