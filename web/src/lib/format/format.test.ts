import { describe, expect, it } from 'vitest';
import { formatBytes, formatGiB, formatMiB, parseBytes } from './bytes';
import { formatDateTime, formatRelative, isValidTimeZone, zoneLabel } from './time';

describe('formatBytes (binary units)', () => {
  it('picks the largest unit that keeps the value at 1 or more', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1023)).toBe('1,023 B');
    expect(formatBytes(1024)).toBe('1 KiB');
    expect(formatBytes(1024 ** 2)).toBe('1 MiB');
    expect(formatBytes(1.5 * 1024 ** 3)).toBe('1.5 GiB');
    expect(formatBytes(100 * 1024 ** 3)).toBe('100 GiB');
    expect(formatBytes(2 * 1024 ** 4)).toBe('2 TiB');
    expect(formatBytes(3 * 1024 ** 5)).toBe('3 PiB');
  });

  it('never uses decimal (MB/GB) names', () => {
    for (const exponent of [1, 2, 3, 4, 5]) {
      expect(formatBytes(1024 ** exponent)).toMatch(/iB$/);
    }
  });

  it('rounds, and can force a unit', () => {
    expect(formatBytes(1234567, { maxFractionDigits: 2 })).toBe('1.18 MiB');
    expect(formatBytes(1234567)).toBe('1.2 MiB');
    expect(formatBytes(1024 ** 3, { unit: 'MiB' })).toBe('1,024 MiB');
  });

  it('handles MiB and GiB inputs', () => {
    expect(formatMiB(2048)).toBe('2 GiB');
    expect(formatMiB(512)).toBe('512 MiB');
    expect(formatGiB(100)).toBe('100 GiB');
    expect(formatGiB(2048)).toBe('2 TiB');
  });

  it('returns a dash for values that make no sense', () => {
    expect(formatBytes(Number.NaN)).toBe('-');
    expect(formatBytes(-1)).toBe('-');
    expect(formatBytes(Number.POSITIVE_INFINITY)).toBe('-');
  });

  it('parses binary units and rejects decimal ones', () => {
    expect(parseBytes('512 MiB')).toBe(512 * 1024 ** 2);
    expect(parseBytes('1.5GiB')).toBe(1.5 * 1024 ** 3);
    expect(parseBytes('1 GB')).toBeNull();
    expect(parseBytes('lots')).toBeNull();
  });
});

describe('time formatting (UTC to the user zone)', () => {
  const instant = '2026-12-05T14:31:00Z';

  it('shows the zone label (UX-10)', () => {
    expect(formatDateTime(instant, { timeZone: 'Asia/Bangkok' })).toBe('21:31 GMT+7');
    expect(formatDateTime(instant, { timeZone: 'UTC' })).toBe('14:31 GMT');
    expect(formatDateTime(instant, { timeZone: 'Asia/Kolkata' })).toBe('20:01 GMT+5:30');
    expect(formatDateTime(instant, { timeZone: 'America/New_York' })).toBe('09:31 GMT-5');
  });

  it('can include the date, seconds, and leave the label off', () => {
    expect(formatDateTime(instant, { timeZone: 'Asia/Bangkok', date: true })).toBe(
      '5 Dec 2026, 21:31 GMT+7',
    );
    expect(
      formatDateTime('2026-12-05T14:31:09Z', { timeZone: 'UTC', seconds: true, zone: false }),
    ).toBe('14:31:09');
  });

  it('crosses the date line correctly', () => {
    expect(formatDateTime('2026-12-05T20:00:00Z', { timeZone: 'Asia/Bangkok', date: true })).toBe(
      '6 Dec 2026, 03:00 GMT+7',
    );
  });

  it('follows daylight saving, so the label changes', () => {
    expect(zoneLabel('Europe/London', '2026-07-01T12:00:00Z')).toBe('GMT+1');
    expect(zoneLabel('Europe/London', '2026-12-01T12:00:00Z')).toBe('GMT');
  });

  it('promotes to the next unit when rounding reaches 1024', () => {
    expect(formatBytes(1048575)).toBe('1 MiB');
    expect(formatBytes(1024 ** 3 - 1)).toBe('1 GiB');
    expect(formatBytes(1023.96)).toBe('1 KiB');
    expect(formatBytes(1048575, { unit: 'KiB' })).toBe('1,024 KiB');
  });

  it('defaults to Asia/Bangkok and survives bad input', () => {
    expect(formatDateTime(instant)).toBe('21:31 GMT+7');
    expect(formatDateTime('nope')).toBe('-');
    expect(isValidTimeZone('Asia/Bangkok')).toBe(true);
    expect(isValidTimeZone('Mars/Olympus')).toBe(false);
  });

  it('formats relative times', () => {
    const now = Date.parse('2026-12-05T14:31:00Z');
    expect(formatRelative('2026-12-05T14:30:50Z', now)).toBe('just now');
    expect(formatRelative('2026-12-05T14:29:00Z', now)).toBe('2 min ago');
    expect(formatRelative('2026-12-05T12:31:00Z', now)).toBe('2 h ago');
    expect(formatRelative('2026-12-02T14:31:00Z', now)).toBe('3 d ago');
    expect(formatRelative('2026-12-05T14:36:00Z', now)).toBe('in 5 min');
    expect(formatRelative('x', now)).toBe('-');
  });
});
