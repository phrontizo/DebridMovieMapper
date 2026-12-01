// First-start setup can be walked from its first screen to "Finish setup", after which the admin
// it made signs in. Nothing on the way logs an error, refuses a request or breaks the policy.
import { test, expect } from '@playwright/test';
import { at, start } from '../lib/scenario.js';
import { SETUP_ADMIN, walkSetup } from '../lib/setup.js';
import { watchPage } from '../lib/watch.js';

test('setup can be walked from its first screen to "Finish setup"', async ({ page }) => {
  const s = await start('setup');
  const problems = await watchPage(page);
  await walkSetup(page, s);

  // Sam's Trakt list holds two of the three films and nobody has started the third, so all three
  // were suggested for Sam's list; the finished titles screen took the one Sam has watched off it.
  const summary = page.locator('ul.summary');
  await expect(summary.getByRole('listitem').nth(0)).toHaveText('2 titles go on a list.');
  await expect(summary.getByRole('listitem').nth(1)).toHaveText(
    /^1 title goes on no list and leaves the library on \d{1,2} \w+ \d{4}\.$/,
  );
  await page.getByRole('button', { name: 'Finish setup' }).click();
  await expect(page).toHaveURL(at(s, '/ui/signin?next=%2Fui%2Flibrary'));

  await page.getByLabel('Name').fill(SETUP_ADMIN.name);
  await page.getByLabel('Password').fill(SETUP_ADMIN.password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL(at(s, '/ui/library'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Library');
  // The setup pages are gone once setup is finished.
  await page.goto(at(s, '/ui/setup'));
  await expect(page).toHaveURL(at(s, '/ui/library'));
  expect(problems).toEqual([]);
});
