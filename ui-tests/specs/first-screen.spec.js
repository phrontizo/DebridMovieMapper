// Finding 10 of the audit: on a phone, a title's name and its add button are inside the first
// screen of its page. The spec keeps what it measured and only then marks itself as expected to
// fail, until the task that mends the finding removes the mark.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

// The titles the admin does not list, whose pages have the add button.
const NOT_LISTED = ['leaving', 'fetching', 'collection', 'long_name', 'no_poster', 'season_coming', 'search_only'];

test("finding 10: on a phone a title's name and its add button are on the first screen", async ({ page, context, isMobile }, testInfo) => {
  test.skip(!isMobile, 'measured on the two phone projects');
  await signIn(context, s, 'admin');
  const pages = [];
  for (const key of NOT_LISTED) {
    await page.goto(at(s, s.titles[key].path));
    const add = page.locator('.title-page').getByRole('button', { name: 'Add to my list' });
    await expect(add).toBeVisible();
    const screen = await page.evaluate(() => window.innerHeight);
    const name = await page.getByRole('heading', { level: 1 }).boundingBox();
    const button = await add.boundingBox();
    pages.push({
      title: key,
      screen,
      nameBottom: Math.round(name.y + name.height),
      buttonBottom: Math.round(button.y + button.height),
      below: Math.max(0, Math.round(button.y + button.height - screen)),
    });
  }
  await keep(testInfo, 'finding-10', pages);
  expect(pages).toHaveLength(NOT_LISTED.length);
  test.fail(true, 'finding 10');
  for (const p of pages) {
    expect(p.nameBottom, `${p.title}: the name`).toBeLessThanOrEqual(p.screen);
    expect(p.buttonBottom, `${p.title}: the add button`).toBeLessThanOrEqual(p.screen);
  }
});
