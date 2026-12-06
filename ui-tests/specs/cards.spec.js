// Findings 41 and 42 of the follow-up to the audit, on the cards of a list of titles.
//
// Finding 41, at the widths of a phone, a tablet and a small laptop, on every page the survey
// visits: in one row of a grid the names of the cards start at one height, a link or the name of an
// unmatched item alike, each name's box is as high as a target, and a year is never outside its
// name's link. The spec keeps what it measured and checks that it measured a row that holds an
// unmatched item's name beside a link.
//
// Finding 42, with the pages' script and without it: "Keep forever" on a card below the first
// screen of the library comes back to the page at that card, with the notice of the change in the
// card and inside the window; "Remove" on a card of My watchlist, and on one of the library's "On
// my list", takes the card away, and the page comes back at its top, the notice under the heading
// and inside the window.
import { test, expect } from '@playwright/test';
import { cardNames } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { at, end, scenario, signIn, start } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';

const s = scenario(test, 'household');

// As finding 11's specs measure: a phone, a tablet and a small laptop, 769 the first width above
// 48 rem.
const WIDTHS = [320, 360, 480, 600, 768, 769, 900, 1024];

test('finding 41 of the follow-up: in one row of a grid the names start at one height, and a year is never outside its name', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const uneven = [];
  const low = [];
  const outside = [];
  const measured = { rows: 0, names: 0, years: 0, rowsWithAPlainName: 0 };
  await surveyEveryPage(page, context, s, async (name) => {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: size.height });
      const m = await page.evaluate(cardNames);
      for (const row of m.rows) {
        measured.rows += 1;
        measured.names += row.length;
        if (row.some((c) => c.link) && row.some((c) => !c.link)) measured.rowsWithAPlainName += 1;
        const tops = row.map((c) => c.wordsTop);
        if (Math.max(...tops) - Math.min(...tops) > 1) {
          uneven.push({ page: name, width, names: row.map((c) => `${c.name} at ${c.wordsTop}`) });
        }
        for (const c of row) {
          if (c.nameHeight < m.target - 0.5 || (c.link && c.linkHeight < m.target - 0.5)) {
            low.push({ page: name, width, target: m.target, ...c });
          }
        }
      }
      for (const y of m.years) {
        measured.years += 1;
        if (y.inLink === false || !y.inBox) outside.push({ page: name, width, ...y });
      }
    }
    await page.setViewportSize(size);
  });
  await keep(testInfo, 'followup-41', { measured, uneven, low, outside });
  expect(measured.rows).toBeGreaterThan(0);
  expect(measured.years).toBeGreaterThan(0);
  // The library holds an unmatched item, whose name is no link, in a row with a title's.
  expect(measured.rowsWithAPlainName).toBeGreaterThan(0);
  expect(uneven).toEqual([]);
  expect(low).toEqual([]);
  expect(outside).toEqual([]);
});

/** The id of the card of the title whose page is `path`, as `card-m-301`. */
const cardId = (path) => path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, 'card-$1-$2');

/** The value a list change's address gives the title whose page is `path`, as `m.301`. */
const titleValue = (path) => path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, '$1.$2');

/** The box of the element `locator` finds, in the window, with the window's height and scroll. */
const placed = (locator) =>
  locator.evaluate((el) => {
    const r = el.getBoundingClientRect();
    return { top: r.top, bottom: r.bottom, window: innerHeight, scrolled: scrollY };
  });

/** Whether a box `placed` gave is wholly inside the window. */
const shown = (box) => box.top >= 0 && box.bottom <= box.window;

for (const script of [true, false]) {
  const how = script ? 'with the script' : 'without the script';
  // Without the script: the pages' own script is refused, as submit-once.spec.js refuses it, so
  // that the spec can still measure inside the page.
  const withoutTheScript = async (page) => {
    if (!script) await page.route('**/ui/static/app.js*', (route) => route.abort());
  };

  test.describe(how, () => {
    test(`finding 42 of the follow-up: "Keep forever" below the first screen of the library comes back to its card, its notice in the card (${how})`, async ({ page, context }) => {
      // A household of its own, since the test changes a list.
      const h = await start('household');
      await signIn(context, h, 'admin');
      await withoutTheScript(page);
      const title = h.titles.up_to_date;
      await page.goto(at(h, '/ui/library'));
      const card = page.locator(`#${cardId(title.path)}`);
      await expect(card).toHaveCount(1);
      const before = await placed(card);
      expect(before.scrolled).toBe(0);
      expect(before.top, 'the card starts below the first screen').toBeGreaterThan(before.window);

      await card.getByRole('button', { name: 'Keep forever' }).click();
      await page.waitForURL(at(h, `/ui/library?did=kept&title=${titleValue(title.path)}#${cardId(title.path)}`));
      const notice = card.getByRole('status');
      await expect(notice).toHaveText(`${title.name} is kept forever.`);
      await expect(page.getByRole('status')).toHaveCount(1);
      await expect(card.getByRole('button', { name: 'Stop keeping' })).toBeVisible();
      // The browser has landed on the card: it starts inside the window, and its notice is seen.
      await expect.poll(async () => shown(await placed(notice)), { message: 'the notice is inside the window' }).toBe(true);
      const after = await placed(card);
      expect(after.scrolled, 'the page is scrolled to the card').toBeGreaterThan(0);
      expect(after.top).toBeGreaterThanOrEqual(0);
      expect(after.top).toBeLessThan(after.window);
      await end(h);
    });

    for (const [where, path, key] of [
      ['My watchlist', '/ui/watchlist', 'ended'],
      ['the library\'s "On my list"', '/ui/library?show=mine', 'up_to_date'],
    ]) {
      test(`finding 42 of the follow-up: "Remove" on a card of ${where} comes back to the top, its notice under the heading (${how})`, async ({ page, context }) => {
        const h = await start('household');
        await signIn(context, h, 'admin');
        await withoutTheScript(page);
        const title = h.titles[key];
        await page.goto(at(h, path));
        const card = page.locator(`#${cardId(title.path)}`);
        await expect(card).toHaveCount(1);
        await card.getByRole('button', { name: 'Remove' }).click();
        const joined = path.includes('?') ? '&' : '?';
        await page.waitForURL(at(h, `${path}${joined}did=removed&title=${titleValue(title.path)}#${cardId(title.path)}`));
        // The card is gone, so the id names nothing, and the notice stands under the heading.
        await expect(card).toHaveCount(0);
        const notice = page.locator('h1 + [role="status"]');
        await expect(notice).toHaveText(`${title.name} is off your list.`);
        await expect(page.getByRole('status')).toHaveCount(1);
        const box = await placed(notice);
        expect(box.scrolled, 'the page stays at its top').toBe(0);
        expect(shown(box), 'the notice is inside the window').toBe(true);
        await end(h);
      });
    }
  });
}
