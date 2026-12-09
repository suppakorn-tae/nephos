// Playwright fixtures for the e2e tests: axe (WCAG 2.2 AA) runs on the page
// a test ended on, after every test; a violation fails the test.

import { test as base, expect, type Page } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';
import type { AxeResults } from 'axe-core';

// WCAG 2.2 AA plus the 2.1 additions axe knows about (AGENTS.md, Web).
const WCAG_TAGS: string[] = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'];

type Violation = AxeResults['violations'][number];
type Target = Violation['nodes'][number]['target'];

/** Renders an axe target as one readable line (shadow-DOM parts are nested). */
function describeTarget(target: Target): string {
  return target
    .map((part) => (Array.isArray(part) ? part.join(' ') : part))
    .join(' > ');
}

/**
 * Runs axe over `page` with the WCAG tags and fails with a readable list
 * (rule id, what axe says, first target) when anything violates. Call this
 * in the middle of a test after the page changed; the auto fixture below
 * covers the state a test ends on.
 */
export async function checkA11y(page: Page): Promise<void> {
  const results = await new AxeBuilder({ page }).withTags(WCAG_TAGS).analyze();
  if (results.violations.length > 0) {
    const lines = results.violations
      .map((violation) => {
        const target = violation.nodes[0]
          ? describeTarget(violation.nodes[0].target)
          : 'unknown target';
        return `- ${violation.id}: ${violation.help} (target: ${target})`;
      })
      .join('\n');
    throw new Error(
      `axe found ${results.violations.length} accessibility violation(s):\n${lines}`,
    );
  }
}

// The auto fixture: after every test, check the page the test ended on.
export const test = base.extend<{ a11y: void }>({
  a11y: [
    async ({ page }, use) => {
      await use();
      await checkA11y(page);
    },
    { auto: true },
  ],
});

export { expect };
