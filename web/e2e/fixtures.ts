// Playwright fixtures for the e2e tests: axe (WCAG 2.2 AA) runs on the page
// a test ended on, after every test; a violation fails the test.

import { test as base, expect, type Page, type Route } from '@playwright/test';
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
  // Next.js can leave the document without a <title> for a moment while it
  // re-renders after a router.refresh() (e.g. right after a create); axe's
  // document-title rule flags that race (runs 50502575027, 50505515975). Give
  // the title a moment; if it never arrives, axe still reports it.
  await page.waitForFunction(() => document.title !== '', { timeout: 15_000 }).catch(() => {});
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

// The lab API's address. The dashboard's browser code calls `/api/...` on its
// own origin and expects a reverse proxy in front of it (production);
// `next start` has no rewrites, and the Create Project dialog even calls the
// API origin directly. The lab runs the dashboard (:3000) and the API (:8080)
// side by side with no proxy, so `routeApiToStack` below stands in for it.
const API_URL = process.env.NEPHOS_E2E_API_URL ?? 'http://localhost:8080';

/**
 * Stands in for the production reverse proxy in the lab: every `/api/` request
 * the page makes to the dashboard origin is answered by the API. Without this
 * the lab specs' client-side API calls hit `next start`, which has no `/api`
 * route (run 50502577905: the delete spec's project create never reached the
 * API and its dialog stayed pending). The live event stream cannot pass
 * through `route.fetch` (it buffers), so it answers 404 and the page falls
 * back to the periodic reload it already does.
 */
export async function routeApiToStack(page: Page): Promise<void> {
  const handle = async (route: Route) => {
    const request = route.request();
    const url = new URL(request.url());
    const origin = request.headers()['origin'];
    const cors: Record<string, string> = origin
      ? {
          'access-control-allow-origin': origin,
          'access-control-allow-credentials': 'true',
          'access-control-allow-headers': request.headers()['access-control-request-headers'] ?? '*',
          'access-control-allow-methods': 'GET, POST, PUT, PATCH, DELETE, OPTIONS',
        }
      : {};
    if (url.pathname === '/api/events') {
      await route.fulfill({ status: 404, headers: cors });
      return;
    }
    if (request.method() === 'OPTIONS') {
      await route.fulfill({ status: 204, headers: cors });
      return;
    }
    const response = await route.fetch({ url: `${API_URL}${url.pathname}${url.search}` });
    await route.fulfill({ response, headers: { ...response.headers(), ...cors } });
  };
  await page.route(
    (url) =>
      url.pathname.startsWith('/api/') && [new URL(API_URL).port, new URL(process.env.NEPHOS_E2E_URL ?? 'http://localhost:3000').port].includes(url.port),
    handle,
  );
}
