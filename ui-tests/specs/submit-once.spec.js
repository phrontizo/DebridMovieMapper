// A second press of a submit button while the first form is on its way sends no second request.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

// Without app.js each of the four browsers sends the form twice when it is pressed twice like
// this, so the spec measures the script's guard and not the browser's own.
test('a second press of a submit button sends no second request', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const name = s.titles.leaving.name;
  await page.goto(at(s, '/ui/library'));
  const posts = [];
  page.on('request', (req) => {
    if (req.method() === 'POST') posts.push(req.url());
  });
  // The answer is held back, so the second press comes while the first is on its way.
  await page.route('**/ui/list/add', async (route) => {
    await new Promise((done) => setTimeout(done, 1500));
    await route.continue().catch(() => {});
  });
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }),
  });
  const add = card.getByRole('button', { name: 'Add to my list' });
  await add.scrollIntoViewIfNeeded();
  const box = await add.boundingBox();
  const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];
  // Two presses of the pointer, a third of a second apart. A locator's click would wait for the
  // page the first press leads to, so the second would never meet the first on its way.
  await page.mouse.click(x, y);
  await page.waitForTimeout(300);
  await page.mouse.click(x, y);
  await expect(card.getByRole('button', { name: 'Remove' })).toBeVisible();
  expect(posts).toEqual([at(s, '/ui/list/add')]);
});
