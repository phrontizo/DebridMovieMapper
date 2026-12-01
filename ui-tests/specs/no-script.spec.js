// With JavaScript off: the pages load, a form posts and redirects, the Grid and Rows switch is
// absent, and the availability link works as a plain link.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

test.use({ javaScriptEnabled: false });

test('the pages load and the switch that needs the script is absent', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  for (const [path, heading] of [
    ['/ui/library', 'Library'],
    ['/ui/watchlist', 'My watchlist'],
    [`/ui/search?q=${s.searches.several}`, 'Search'],
    [s.titles.listed.path, s.titles.listed.name],
    ['/ui/settings', 'Settings'],
  ]) {
    const resp = await page.goto(at(s, path));
    expect(resp.status(), path).toBe(200);
    await expect(page.getByRole('heading', { level: 1 })).toContainText(heading);
    await expect(page.getByRole('group', { name: 'View' })).toBeHidden();
  }
});

test('a form posts and redirects', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const name = s.titles.collection.name;
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }),
  });
  const posted = page.waitForResponse((r) => r.request().method() === 'POST');
  await card.getByRole('button', { name: 'Add to my list' }).click();
  const answer = await posted;
  expect(answer.status()).toBe(303);
  expect(answer.headers().location).toBe('/ui/library');
  await expect(page).toHaveURL(at(s, '/ui/library'));
  await expect(card.getByRole('button', { name: 'Remove' })).toBeVisible();
});

test('the availability link works as a plain link', async ({ page, context }) => {
  await signIn(context, s, 'member');
  const title = s.titles.fetching;
  await page.goto(at(s, title.path));
  const box = page.locator('section').filter({
    has: page.getByRole('heading', { name: 'What is available to download' }),
  });
  await box.getByRole('link', { name: 'Check what is available' }).click();
  await expect(page).toHaveURL(at(s, `${title.path}?check=1`));
  await expect(box.locator('.availability')).toHaveText(/^Available now/);
  await expect(box.getByRole('link', { name: 'Check what is available' })).toHaveCount(0);
});
