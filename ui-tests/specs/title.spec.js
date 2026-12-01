// A title's page fills its "What is available to download" box from the fragment route, and a
// poster whose address fails becomes the plain block with the title's name.
import { test, expect } from '@playwright/test';
import { BROKEN_POSTER } from '../lib/pages.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

test('the availability box is filled from the fragment route', async ({ page, context }) => {
  await signIn(context, s, 'member');
  const title = s.titles.fetching;
  const fragment = page.waitForResponse((r) => r.url().endsWith(`${title.path}/availability`));
  await page.goto(at(s, title.path));
  const answer = await fragment;
  expect(answer.status()).toBe(200);
  const sentence = (await answer.text()).match(/^<p class="availability">(.*)<\/p>$/)?.[1];
  expect(sentence).toBeTruthy();
  const box = page.locator('section').filter({
    has: page.getByRole('heading', { name: 'What is available to download' }),
  });
  await expect(box.locator('.availability')).toHaveText(sentence);
  await expect(box.getByRole('link', { name: 'Check what is available' })).toHaveCount(0);
});

test('a poster that fails to load becomes the block with the title', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const name = s.titles.broken_poster.name;
  const failed = page.waitForResponse((r) => r.url().endsWith(BROKEN_POSTER));

  await page.goto(at(s, s.titles.broken_poster.path));
  expect((await failed).status()).toBe(404);
  const poster = page.locator('.title-page .poster');
  await expect(poster).toHaveClass(/\bnoposter\b/);
  await expect(poster.locator('img')).toBeHidden();
  await expect(poster.locator('.fallback')).toBeVisible();
  await expect(poster.locator('.fallback')).toHaveText(name);

  // On a card the image loads lazily, so the card is brought into view first.
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }),
  });
  await card.scrollIntoViewIfNeeded();
  const cardPoster = card.locator('.poster');
  await expect(cardPoster).toHaveClass(/\bnoposter\b/);
  await expect(cardPoster.locator('.fallback')).toBeVisible();
  await expect(cardPoster.locator('.fallback')).toHaveText(name);
  await expect(cardPoster.locator('img')).toBeHidden();
});
