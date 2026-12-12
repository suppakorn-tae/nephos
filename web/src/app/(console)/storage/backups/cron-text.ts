// Plain-words text for a cron schedule (the pool backup job's `schedule`),
// so the page can say "Weekly · Sunday 03:00" instead of "0 3 * * 0".

const DAY_NAMES = [
  'Sunday',
  'Monday',
  'Tuesday',
  'Wednesday',
  'Thursday',
  'Friday',
  'Saturday',
] as const;

/** `03` stays `03`; a bare `9` becomes `09` so times read like clocks. */
function pad(value: string): string {
  return /^\d{1}$/.test(value) ? `0${value}` : value;
}

function timeText(hour: string, minute: string): string {
  return `${pad(hour)}:${pad(minute)}`;
}

/**
 * Human words for a five-field cron expression. Covers the schedules the
 * backup job realistically uses — every N minutes, hourly, daily, weekdays
 * and weekly at a fixed time — and returns the raw expression for anything
 * else, so nothing is ever mislabelled.
 */
export function cronToText(schedule: string): string {
  const fields = schedule.trim().split(/\s+/);
  if (fields.length !== 5) return schedule;
  const [minute, hour, dom, month, dow] = fields;
  // Destructuring a checked-length array still types each field as possibly
  // missing; this guard narrows them all to `string`.
  if (!minute || !hour || !dom || !month || !dow) return schedule;
  if (dom !== '*' || month !== '*') return schedule;

  if (minute.startsWith('*/')) {
    const every = Number(minute.slice(2));
    if (Number.isInteger(every) && every > 0 && every < 60 && hour === '*' && dow === '*') {
      return `Every ${every} minutes`;
    }
    return schedule;
  }
  if (/^\d+$/.test(minute) && hour === '*' && dow === '*') {
    return `Hourly at :${pad(minute)}`;
  }
  if (/^\d+$/.test(minute) && /^\d+$/.test(hour)) {
    const time = timeText(hour, minute);
    if (dow === '*') return `Daily · ${time}`;
    if (dow === '1-5') return `Weekdays · ${time}`;
    if (/^\d$/.test(dow)) {
      const day = Number(dow) % 7; // 0 and 7 are both Sunday.
      return `Weekly · ${DAY_NAMES[day]} ${time}`;
    }
  }
  return schedule;
}

/**
 * The one-line job summary the wireframe shows under the page title:
 * "Weekly · Sunday 03:00 · keep 2 · storage backup-nfs".
 */
export function jobSummary(schedule: string, retention: number, storage: string | null | undefined): string {
  const parts = [cronToText(schedule), `keep ${retention}`];
  parts.push(storage ? `storage ${storage}` : 'storage not set');
  return parts.join(' · ');
}