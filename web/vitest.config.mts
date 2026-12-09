// Vitest test runner settings.

import { defineConfig } from 'vitest/config';

export default defineConfig({
  resolve: {
    alias: { '@': new URL('./src', import.meta.url).pathname },
  },
  test: {
    // Pure helpers run in Node. Component tests opt in with a
    // `// @vitest-environment jsdom` docblock on the first line.
    environment: 'node',
    include: ['src/**/*.test.{ts,tsx}', 'eslint/**/*.test.mjs'],
    // The Playwright specs in e2e/ run with `pnpm e2e`, never under vitest.
    exclude: ['e2e/**'],
    setupFiles: ['./vitest.setup.ts'],
  },
});
