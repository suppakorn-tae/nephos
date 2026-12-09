// Playwright settings for the end-to-end tests in e2e/: chromium against a
// stack started outside (locally by hand, in CI by the workflow). No
// `webServer` block on purpose — the stack is already running when tests
// start (see e2e/README.md).

import { defineConfig, devices } from '@playwright/test';

export default defineConfig({
  testDir: './e2e',
  use: {
    baseURL: process.env.NEPHOS_E2E_URL ?? 'http://localhost:3000',
    trace: 'retain-on-failure',
  },
  projects: [
    {
      name: 'chromium',
      use: { ...devices['Desktop Chrome'] },
    },
  ],
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? 'github' : 'list',
});
