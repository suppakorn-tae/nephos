// Numeric semver comparison for the Updates page (no external dependency).

function parse(version: string): { core: number[]; pre: string | null } {
  const [main = '', pre] = version.trim().replace(/^v/i, '').split('+')[0]!.split(/-(.*)/s);
  const core = main.split('.').map((part) => Number.parseInt(part, 10) || 0);
  return { core, pre: pre ? pre : null };
}

/** Negative when `a` is older than `b`, positive when newer, 0 when equal. A null version counts as none (oldest). */
export function compareVersions(a: string | null | undefined, b: string | null | undefined): number {
  if (a == null && b == null) return 0;
  if (a == null) return -1;
  if (b == null) return 1;
  const left = parse(a);
  const right = parse(b);
  for (let i = 0; i < Math.max(left.core.length, right.core.length); i++) {
    const diff = (left.core[i] ?? 0) - (right.core[i] ?? 0);
    if (diff !== 0) return diff;
  }
  // A pre-release sorts before its release.
  if (left.pre === right.pre) return 0;
  if (left.pre === null) return 1;
  if (right.pre === null) return -1;
  return left.pre < right.pre ? -1 : 1;
}
