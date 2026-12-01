// A title's page fills its "What is available to download" box from the fragment route, says so
// while the check runs and puts the link back when it fails (finding 7 of the audit), an admin's
// "Add to the list of" sits in one line with its button, and a poster whose address fails becomes
// the plain block with the title's name.
import { test, expect } from '@playwright/test';
import { BROKEN_POSTER } from '../lib/pages.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** The box of a title's page that says what is available to download. */
const availableBox = (page) =>
  page.locator('section').filter({ has: page.getByRole('heading', { name: 'What is available to download' }) });

test('finding 7: while the check runs the line says so, and the answer takes its place', async ({ page, context }) => {
  await signIn(context, s, 'member');
  let arrived;
  const first = new Promise((done) => {
    arrived = done;
  });
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  await page.route('**/availability', async (route) => {
    arrived();
    await released;
    await route.continue();
  });
  await page.goto(at(s, s.titles.fetching.path));
  await first;
  const line = availableBox(page).locator('.availability');
  await expect(line).toHaveText('Checking what can be downloaded…');
  // A screen reader hears the line when it changes, once the answer is in: the line is busy until
  // then.
  await expect(line).toHaveAttribute('aria-live', 'polite');
  await expect(line).toHaveAttribute('aria-busy', 'true');
  await expect(availableBox(page).getByRole('link', { name: 'Check what is available' })).toHaveCount(0);
  release();
  await expect(line).toHaveText(/^Available now/);
  await expect(line).not.toHaveAttribute('aria-busy', /.*/);
  await expect(line).toHaveAttribute('aria-live', 'polite');
});

test('finding 7: a check that fails puts the link back', async ({ page, context }) => {
  await signIn(context, s, 'member');
  // A request that never reaches the service, and one the service answers with an error.
  for (const fail of [(route) => route.abort(), (route) => route.fulfill({ status: 500, body: '' })]) {
    let release;
    const released = new Promise((done) => {
      release = done;
    });
    await page.route('**/availability', async (route) => {
      await released;
      await fail(route);
    });
    await page.goto(at(s, s.titles.fetching.path));
    const line = availableBox(page).locator('.availability');
    await expect(line).toHaveText('Checking what can be downloaded…');
    release();
    const link = line.getByRole('link', { name: 'Check what is available' });
    await expect(link).toBeVisible();
    await expect(link).toHaveAttribute('href', `${s.titles.fetching.path}?check=1`);
    await expect(line).toHaveText('Check what is available');
    await expect(line).not.toHaveAttribute('aria-busy', /.*/);
    await page.unroute('**/availability');
  }
});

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

test('on a desktop the select of the list to add to is as wide as its names, with its button beside it', async ({ page, context, isMobile }) => {
  test.skip(isMobile, 'a desktop width');
  await signIn(context, s, 'admin');
  await page.goto(at(s, s.titles.leaving.path));
  const form = page.locator('form.add-for');
  const [label, select, button] = await Promise.all(
    [form.locator('label'), form.getByLabel('Add to the list of'), form.getByRole('button', { name: 'Add' })].map((l) => l.boundingBox()),
  );
  const box = await page.locator('section.why').boundingBox();
  const overlaps = (a, b) => a.y < b.y + b.height && b.y < a.y + a.height;
  // One line: the label, the select and the button, in that order.
  expect(overlaps(label, select)).toBe(true);
  expect(overlaps(select, button)).toBe(true);
  expect(button.x).toBeGreaterThan(select.x + select.width);
  expect(Math.round(button.height)).toBe(Math.round(select.height));
  // The select is as wide as the longest name needs, not as wide as its box.
  expect(select.width).toBeLessThan(box.width / 2);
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
