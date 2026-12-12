// The cron humanizer (#762): plain words for the schedules the pool backup
// job realistically uses, and the raw expression for anything else.

import { describe, expect, it } from 'vitest';
import { cronToText, jobSummary } from './cron-text';

describe('cronToText', () => {
  it('reads a weekly schedule, Sunday at 03:00', () => {
    expect(cronToText('0 3 * * 0')).toBe('Weekly · Sunday 03:00');
    expect(cronToText('0 3 * * 7')).toBe('Weekly · Sunday 03:00');
    expect(cronToText('30 22 * * 5')).toBe('Weekly · Friday 22:30');
  });

  it('reads a daily and a weekday schedule', () => {
    expect(cronToText('0 3 * * *')).toBe('Daily · 03:00');
    expect(cronToText('15 6 * * 1-5')).toBe('Weekdays · 06:15');
  });

  it('reads hourly and every-N-minutes schedules', () => {
    expect(cronToText('15 * * * *')).toBe('Hourly at :15');
    expect(cronToText('0 * * * *')).toBe('Hourly at :00');
    expect(cronToText('*/15 * * * *')).toBe('Every 15 minutes');
  });

  it('keeps the raw expression for anything it does not read', () => {
    // A day-of-month schedule, a month field, a range and garbage all stay raw:
    // never mislabel a schedule.
    expect(cronToText('0 3 1 * *')).toBe('0 3 1 * *');
    expect(cronToText('0 3 * 1 *')).toBe('0 3 * 1 *');
    expect(cronToText('0 3 * * 1,3')).toBe('0 3 * * 1,3');
    expect(cronToText('@daily')).toBe('@daily');
    expect(cronToText('not a cron')).toBe('not a cron');
    expect(cronToText('*/0 * * * *')).toBe('*/0 * * * *');
  });

  it('pads single-digit times like clocks', () => {
    expect(cronToText('5 9 * * *')).toBe('Daily · 09:05');
  });
});

describe('jobSummary', () => {
  it('composes the wireframe one-liner', () => {
    expect(jobSummary('0 3 * * 0', 2, 'backup-nfs')).toBe(
      'Weekly · Sunday 03:00 · keep 2 · storage backup-nfs',
    );
  });

  it('says when no storage is set', () => {
    expect(jobSummary('0 3 * * *', 14, null)).toBe('Daily · 03:00 · keep 14 · storage not set');
  });
});