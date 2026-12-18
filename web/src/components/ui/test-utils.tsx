import axe from 'axe-core';
import { expect } from 'vitest';

/**
 * Run axe on the whole document (portals included) and fail with a readable
 * list of violations. Colour contrast is off here because jsdom has no layout
 * or styles; contrast is checked by hand against the tokens (see tokens.css).
 * Pass `runOptions` to narrow the run, e.g. the e2e lab's WCAG tag filter
 * (`web/e2e/fixtures.ts`) when a page has known best-practice-only findings.
 */
export async function expectNoA11yViolations(
  root: Element = document.body,
  runOptions?: Parameters<typeof axe.run>[1],
): Promise<void> {
  const result = await axe.run(root, {
    rules: {
      'color-contrast': { enabled: false },
      region: { enabled: false },
    },
    ...runOptions,
  });
  const summary = result.violations.map(
    (violation) =>
      `${violation.id}: ${violation.help}\n` +
      violation.nodes.map((node) => `  ${node.html}`).join('\n'),
  );
  expect(summary, summary.join('\n')).toEqual([]);
}
