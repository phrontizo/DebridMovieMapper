// Finding 8 of the audit: the footer's About link leads somewhere. It is drawn only for a signed-in
// user, whom only a finished setup serves, and leads to the About page; a page drawn for nobody, the
// sign-in page, a setup screen or an error page with no session, has no footer link.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn, start } from '../lib/scenario.js';

const s = scenario(test, 'household');

test('finding 8: a page drawn for nobody has no footer link', async ({ page }) => {
  const nobody = [];
  await page.goto(at(s, '/ui/signin'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Sign in');
  nobody.push(['sign-in', await page.locator('footer a').count(), await page.getByRole('link', { name: 'About' }).count()]);

  // The webhook's address read with a GET answers the page for an address with none, with no
  // session.
  const missing = await page.goto(at(s, '/ui/api/jellyfin/webhook/no-such-secret'));
  expect(missing.status()).toBe(404);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Not found');
  nobody.push(['error', await page.locator('footer a').count(), await page.getByRole('link', { name: 'About' }).count()]);

  const setup = await start('setup');
  await page.goto(at(setup, '/ui/setup'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('First-start setup');
  nobody.push(['setup', await page.locator('footer a').count(), await page.getByRole('link', { name: 'About' }).count()]);

  expect(nobody).toEqual([
    ['sign-in', 0, 0],
    ['error', 0, 0],
    ['setup', 0, 0],
  ]);
});

test('finding 8: a signed-in user has the footer link, and it leads to the About page', async ({ page, context }) => {
  await signIn(context, s, 'member');
  await page.goto(at(s, '/ui/library'));
  const about = page.locator('footer').getByRole('link', { name: 'About' });
  await expect(about).toHaveCount(1);
  await about.click();
  await expect(page).toHaveURL(at(s, '/ui/about'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('About');
});
