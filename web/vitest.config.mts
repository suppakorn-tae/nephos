// Vitest test runner settings.

import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    // Pure helpers only for now: no DOM environment means a fast, empty setup.
    environment: 'node',
    include: ['src/**/*.test.{ts,tsx}', 'eslint/**/*.test.mjs'],
  },
});
