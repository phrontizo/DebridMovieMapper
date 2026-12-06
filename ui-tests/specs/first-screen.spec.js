// Finding 10 of the audit: on a phone, a title's name and its add button are inside the first
// screen of its page, and the poster beside them is small, with its ribbon whole inside it. Finding
// 36 of the follow-up: on a phone the bar is one row, for an admin and for a member, where the
// admin's was three. Each spec keeps what it measured before its final assertion.
import { test, expect } from '@playwright/test';
import { frameLook } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

test('finding 36 of the follow-up: on a phone the bar is one row, for an admin and for a member', async ({ page, context, isMobile }, testInfo) => {
  test.skip(!isMobile, 'measured on the two phone projects');
  const seen = {};
  for (const who of ['admin', 'member']) {
    await context.clearCookies();
    await signIn(context, s, who);
    for (const [name, path] of [
      ['watchlist', '/ui/watchlist'],
      ['title', s.titles.listed.path],
    ]) {
      await page.goto(at(s, path));
      const look = await page.evaluate(frameLook);
      seen[`${who} ${name}`] = { screen: await page.evaluate(() => innerHeight), height: look.bar.height, rows: look.bar.rows };
    }
  }
  await keep(testInfo, 'followup-36-first-screen', seen);
  expect(Object.keys(seen)).toHaveLength(4);
  for (const [where, one] of Object.entries(seen)) expect(one.rows, where).toHaveLength(1);
});

// The titles the admin does not list, whose pages have the add button.
const NOT_LISTED = ['leaving', 'waiting', 'collection', 'long_name', 'no_poster', 'season_coming', 'search_only'];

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
  for (const p of pages) {
    expect(p.nameBottom, `${p.title}: the name`).toBeLessThanOrEqual(p.screen);
    expect(p.buttonBottom, `${p.title}: the add button`).toBeLessThanOrEqual(p.screen);
  }
});

// The titles whose page carries a ribbon, one of each kind, and the one with no poster.
const RIBBONED = [
  'leaving',
  'not_found',
  'cannot_fetch',
  'kept',
  'waiting',
  'fetching',
  'collection',
  'search_only',
  'no_poster',
];

test("finding 10: on a phone a title's poster is small, and its ribbon lies inside it and shows all its words", async ({ page, context, isMobile }, testInfo) => {
  test.skip(!isMobile, 'measured on the two phone projects');
  await signIn(context, s, 'admin');
  const posters = [];
  for (const key of RIBBONED) {
    await page.goto(at(s, s.titles[key].path));
    const poster = page.locator('.title-page .poster');
    const ribbon = poster.locator('.ribbon');
    const box = await poster.boundingBox();
    const rem = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize));
    const one = { title: key, posterWidth: Math.round(box.width), rem };
    if ((await ribbon.count()) > 0) {
      const r = await ribbon.boundingBox();
      Object.assign(one, {
        ribbon: await ribbon.innerText(),
        inside: r.x >= box.x - 0.5 && r.y >= box.y - 0.5 && r.x + r.width <= box.x + box.width + 0.5 && r.y + r.height <= box.y + box.height + 0.5,
        // Every word shows: nothing of the ribbon's text is cut off at its own edge.
        whole: await ribbon.evaluate((el) => el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight),
      });
    }
    posters.push(one);
  }
  await keep(testInfo, 'finding-10-poster', posters);
  expect(posters.filter((p) => p.ribbon).length).toBe(RIBBONED.length - 1);
  for (const p of posters) {
    expect(p.posterWidth, `${p.title}: the poster`).toBeLessThanOrEqual(8 * p.rem);
    if (p.ribbon) {
      expect(p.inside, `${p.title}: the ribbon inside the poster`).toBe(true);
      expect(p.whole, `${p.title}: the ribbon's words`).toBe(true);
    }
  }
});
