// Finding 8 of the audit: the footer's About link leads somewhere. It is drawn only for a signed-in
// user, whom only a finished setup serves, and leads to the About page; a page drawn for nobody, the
// sign-in page, a setup screen or an error page with no session, has no footer link. Each spec
// keeps what it saw.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** What the page's footer holds: whether there is one, its links and any link named About. */
const footerOf = (page) =>
  page.evaluate(() => ({
    footer: document.querySelectorAll('footer').length,
    links: [...document.querySelectorAll('footer a')].map((a) => `${a.textContent.trim()} ${a.getAttribute('href')}`),
    about: [...document.querySelectorAll('a')].filter((a) => a.textContent.trim() === 'About').length,
  }));

test('finding 8: a page drawn for nobody has no footer link', async ({ page }, testInfo) => {
  const nobody = {};
  await page.goto(at(s, '/ui/signin'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Sign in');
  nobody['sign-in'] = await footerOf(page);

  // The webhook's address read with a GET answers the page for an address with none, with no
  // session.
  const missing = await page.goto(at(s, '/ui/api/jellyfin/webhook/no-such-secret'));
  expect(missing.status()).toBe(404);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Not found');
  nobody.error = await footerOf(page);

  const setup = await start('setup');
  await page.goto(at(setup, '/ui/setup'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('First-start setup');
  nobody.setup = await footerOf(page);

  await keep(testInfo, 'finding-8', nobody);
  const none = { footer: 0, links: [], about: 0 };
  expect(nobody).toEqual({ 'sign-in': none, error: none, setup: none });
});

test('finding 8: a signed-in user has the footer link, and it leads to the About page', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'member');
  await page.goto(at(s, '/ui/library'));
  const seen = await footerOf(page);
  const about = page.locator('footer').getByRole('link', { name: 'About' });
  await expect(about).toHaveCount(1);
  await about.click();
  await expect(page).toHaveURL(at(s, '/ui/about'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('About');
  await keep(testInfo, 'finding-8-signed-in', { library: seen, ledTo: new URL(page.url()).pathname });
  expect(seen).toEqual({ footer: 1, links: ['About /ui/about'], about: 1 });
});
