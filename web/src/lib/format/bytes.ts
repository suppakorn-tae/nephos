/**
 * Binary units only (AGENTS.md): KiB, MiB, GiB, TiB, PiB; one KiB is 1024 B.
 * Never "MB"/"GB" for powers of 1024.
 */
export const BINARY_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'] as const;
export type BinaryUnit = (typeof BINARY_UNITS)[number];

const STEP = 1024;

export interface FormatBytesOptions {
  /** Most digits after the decimal point. Default 1; trailing zeros are dropped. */
  maxFractionDigits?: number;
  /** Force a unit instead of picking the largest that keeps the value >= 1. */
  unit?: BinaryUnit;
  /** BCP 47 locale for the number. Default `en-US` so server and browser agree. */
  locale?: string;
}

/**
 * `formatBytes(1536 * 1024 * 1024)` is `"1.5 GiB"`; `formatBytes(100 * 1024 ** 3)`
 * is `"100 GiB"`. Returns `"-"` for values that are not finite or are negative.
 */
export function formatBytes(bytes: number, options: FormatBytesOptions = {}): string {
  const { maxFractionDigits = 1, unit, locale = 'en-US' } = options;
  if (!Number.isFinite(bytes) || bytes < 0) return '-';

  let index = unit ? BINARY_UNITS.indexOf(unit) : 0;
  if (!unit) {
    while (index < BINARY_UNITS.length - 1 && bytes >= STEP ** (index + 1)) index += 1;
  }
  const digits = () => (index === 0 ? 0 : maxFractionDigits);
  let value = bytes / STEP ** index;
  if (!unit) {
    // Rounding can reach 1024 (1048575 B -> "1,024 KiB"); promote to the next unit.
    const factor = 10 ** digits();
    while (index < BINARY_UNITS.length - 1 && Math.round(value * factor) / factor >= STEP) {
      index += 1;
      value = bytes / STEP ** index;
    }
  }
  const text = new Intl.NumberFormat(locale, { maximumFractionDigits: digits() }).format(value);
  return `${text} ${BINARY_UNITS[index]}`;
}

/** Same, for a size given in MiB (the unit Proxmox and the API use for memory). */
export function formatMiB(mib: number, options: FormatBytesOptions = {}): string {
  return formatBytes(mib * STEP ** 2, options);
}

/** Same, for a size given in GiB (disks). */
export function formatGiB(gib: number, options: FormatBytesOptions = {}): string {
  return formatBytes(gib * STEP ** 3, options);
}

const UNIT_PATTERN = /^\s*(\d+(?:\.\d+)?)\s*(B|KiB|MiB|GiB|TiB|PiB)\s*$/;

/** Parse "512 MiB" / "1.5GiB" back to bytes, or `null`. Decimal units (MB, GB) are rejected on purpose. */
export function parseBytes(text: string): number | null {
  const match = UNIT_PATTERN.exec(text);
  if (!match) return null;
  const [, amount, unit] = match;
  const index = BINARY_UNITS.indexOf(unit as BinaryUnit);
  return Math.round(Number(amount) * STEP ** index);
}
