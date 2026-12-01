// A Settings save that the page refuses marks the refused field and says why beside it.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

test('a refused save marks the refused field and says why beside it', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  const field = page.getByLabel('Library scan interval, in seconds');
  await field.fill('9');
  const saved = page.waitForResponse((r) => r.request().method() === 'POST');
  await page.getByRole('button', { name: 'Save advanced' }).click();
  expect((await saved).status()).toBe(400);

  const refused = page.getByLabel('Library scan interval, in seconds');
  await expect(refused).toHaveAttribute('aria-invalid', 'true');
  await expect(refused).toHaveValue('9');
  await expect(refused).toHaveAccessibleDescription(/Type a whole number of seconds, 10 or more\./);
  // The message is beside the field: in the same block, right after it.
  const block = page.locator('.field').filter({ has: refused });
  await expect(block.locator('.problem')).toHaveText('Type a whole number of seconds, 10 or more.');
  await expect(page.getByRole('alert')).toBeVisible();
  // The fields the save did not refuse are not marked.
  await expect(page.getByLabel('Watchlist interval, in seconds')).not.toHaveAttribute('aria-invalid', 'true');
});
