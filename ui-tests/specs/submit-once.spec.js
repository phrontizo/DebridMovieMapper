// A second press of a submit button while the first form is on its way sends no second request.
// Its twin shows the measurement can fail: without app.js the same two presses send the form twice.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/**
 * Press `name`'s "Add to my list" on the library page twice: the first press, then the second once
 * the first request has reached the route that holds it, then let it go and wait for the page it
 * leads to. Returns every POST the page sent. A locator's click would wait for the page the first
 * press leads to, so the presses go through the pointer.
 */
async function pressTwice(page, name) {
  const posts = [];
  page.on('request', (req) => {
    if (req.method() === 'POST') posts.push(req.url());
  });
  let arrived;
  const first = new Promise((done) => {
    arrived = done;
  });
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  await page.route('**/ui/list/add', async (route) => {
    arrived();
    await released;
    await route.continue().catch(() => {});
  });
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }),
  });
  const add = card.getByRole('button', { name: 'Add to my list' });
  await add.scrollIntoViewIfNeeded();
  const box = await add.boundingBox();
  const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];
  await page.mouse.click(x, y);
  await first;
  await page.mouse.click(x, y);
  release();
  await expect(card.getByRole('button', { name: 'Remove' })).toBeVisible();
  return posts;
}

test('a second press of a submit button sends no second request', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/library'));
  const posts = await pressTwice(page, s.titles.leaving.name);
  expect(posts).toEqual([at(s, '/ui/list/add')]);
});

test('without the script, the same two presses send the form twice', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.route('**/ui/static/app.js*', (route) => route.abort());
  await page.goto(at(s, '/ui/library'));
  const posts = await pressTwice(page, s.titles.collection.name);
  expect(posts).toEqual([at(s, '/ui/list/add'), at(s, '/ui/list/add')]);
});
