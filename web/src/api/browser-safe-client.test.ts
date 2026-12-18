// Guards the same-origin rule: a client component runs in the browser, where the
// absolute internal API URL is blocked cross-origin (#1019). Client components
// must build their API client with a same-origin base, never the default.

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { expect, it } from 'vitest';

function sourceFiles(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) return sourceFiles(path);
    return /\.tsx?$/.test(entry.name) && !/\.test\.tsx?$/.test(entry.name) ? [path] : [];
  });
}

it('no client component uses the default or absolute API base', () => {
  const root = new URL('..', import.meta.url).pathname;
  const offenders = sourceFiles(root).filter((file) => {
    const source = readFileSync(file, 'utf8');
    if (!/^['"]use client['"]/m.test(source.split('\n').slice(0, 12).join('\n'))) return false;
    return /createNephosClient\(\s*\)/.test(source) || /baseUrl:\s*DEFAULT_API_URL/.test(source);
  });
  expect(offenders).toEqual([]);
});
