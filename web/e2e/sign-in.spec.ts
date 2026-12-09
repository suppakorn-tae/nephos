// The sign-in page: renders its fields and button; the axe auto fixture
// (e2e/fixtures.ts) checks accessibility after the test.

import { test, expect } from './fixtures';

test('sign-in page renders and is accessible', async ({ page }) => {
  await page.goto('/sign-in');
  await expect(page.getByRole('textbox', { name: 'Username' })).toBeVisible();
  await expect(page.getByLabel('Password')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
});
