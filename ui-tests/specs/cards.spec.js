// Findings 41 and 42 of the follow-up to the audit, on the cards of a list of titles.
//
// Finding 41, at the widths of a phone, a tablet and a small laptop, on every page the survey
// visits: in one row of a grid the names of the cards start at one height, a link or the name of an
// unmatched item alike; a year is never outside its name's link; and the space under a name is the
// same whether the name runs to one line or more. The poster is the target that opens a title
// (round 1 of task 10, C-M1), so a name's link, as high and as wide as its words, may be lower than
// the target only where a link to the same address in the same card, its poster, is at least 44 by
// 44 pixels. The spec keeps what it measured and checks that it measured a row that holds an
// unmatched item's name beside a link, and names of one line and of more under the same kind of
// line.
//
// Finding 42, with the pages' script and without it: "Keep forever" on a card in the middle of the
// library, whose text starts below the first screen, comes back to the page with the card's text a
// step of the spacing scale below the window's edge, where a scroll that stopped at the end of the
// page would not put it, and the notice of the change in the card and inside the window; on a short
// phone's window, 360 by 560, the same on a card with a long line; in the rows view the same; and
// "Remove" on a card of My watchlist, and on one of the library's "On my list", takes the card
// away, and the page comes back at its top, the notice under the heading and inside the window.
import { test, expect } from '@playwright/test';
import { cardNames } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { at, end, scenario, signIn, start } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';

const s = scenario(test, 'household');

// As finding 11's specs measure: a phone, a tablet and a small laptop, 769 the first width above
// 48 rem.
const WIDTHS = [320, 360, 480, 600, 768, 769, 900, 1024];

/** The least size of the poster that stands in for a name as the target, in every project. */
const TWIN = 44;

test('finding 41 of the follow-up: in one row of a grid the names start at one height, the space under a name does not hang on its lines, and a year is never outside its name', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const uneven = [];
  const low = [];
  const wide = [];
  const outside = [];
  // The space under a name, by what comes under it, for names of one line and of more.
  const under = {};
  const measured = { rows: 0, names: 0, years: 0, rowsWithAPlainName: 0, excused: 0 };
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
          // A name's link lower than the target is let through only beside its poster, a link to
          // the same address in the same card at least 44 by 44.
          if (c.link && c.linkHeight < m.target - 0.5) {
            if (c.twin && c.twin.width >= TWIN && c.twin.height >= TWIN) measured.excused += 1;
            else low.push({ page: name, width, target: m.target, ...c });
          }
          if (c.link && c.linkWidth > c.wordsWidth + 1) wide.push({ page: name, width, ...c });
          if (c.under !== null) {
            const kind = (under[c.next] ??= { oneLine: [], more: [] });
            (c.lines > 1 ? kind.more : kind.oneLine).push(c.under);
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
  const spread = Object.fromEntries(
    Object.entries(under).map(([next, { oneLine, more }]) => {
      const all = [...oneLine, ...more];
      const range = (xs) => (xs.length ? [Math.min(...xs), Math.max(...xs)] : null);
      return [next, { oneLine: range(oneLine), more: range(more), names: all.length, by: Math.round((Math.max(...all) - Math.min(...all)) * 10) / 10 }];
    }),
  );
  await keep(testInfo, 'followup-41', { measured, under: spread, uneven, low, wide, outside });
  expect(measured.rows).toBeGreaterThan(0);
  expect(measured.years).toBeGreaterThan(0);
  // The library holds an unmatched item, whose name is no link, in a row with a title's.
  expect(measured.rowsWithAPlainName).toBeGreaterThan(0);
  // Names of one line and of more were measured above the same kind of line.
  expect(Object.values(spread).some((k) => k.oneLine && k.more)).toBe(true);
  expect(uneven).toEqual([]);
  expect(low).toEqual([]);
  expect(wide).toEqual([]);
  expect(outside).toEqual([]);
  for (const [next, k] of Object.entries(spread)) expect(k.by, `the space under a name above ${next}`).toBeLessThanOrEqual(1);
});

/** The id of the card of the title whose page is `path`, as `card-m-301`. */
const cardId = (path) => path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, 'card-$1-$2');

/** The value a list change's address gives the title whose page is `path`, as `m.301`. */
const titleValue = (path) => path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, '$1.$2');

/**
 * The box of the element `locator` finds, in the window, with the window's height, how far the
 * page is scrolled and how much further it could scroll, and the size of a rem.
 */
const placed = (locator) =>
  locator.evaluate((el) => {
    const r = el.getBoundingClientRect();
    const root = document.documentElement;
    return {
      top: r.top,
      bottom: r.bottom,
      window: innerHeight,
      scrolled: scrollY,
      further: root.scrollHeight - innerHeight - scrollY,
      rem: parseFloat(getComputedStyle(root).fontSize),
    };
  });

/** Whether a box `placed` gave is wholly inside the window. */
const shown = (box) => box.top >= 0 && box.bottom <= box.window;

/**
 * Press "Keep forever" on the card of the household's title `key` in the library, whose text must
 * start below the first screen, and check where the browser lands: the element the address's
 * fragment names, the card's text now that the card carries the notice, a step of the spacing scale
 * (1 rem) below the window's edge, with the page able to scroll further, so that the scroll stopped
 * at the margin and not at the end of the page; the notice in the card and inside the window.
 * `rows` presses "Rows" first, so that the stored view is applied as the page comes back. Returns
 * what it measured.
 */
async function keepAndLand(page, context, key, { script, rows = false, size = null }) {
  const h = await start('household');
  await signIn(context, h, 'admin');
  // Without the script: the pages' own script is refused, as submit-once.spec.js refuses it, so
  // that the spec can still measure inside the page.
  if (!script) await page.route('**/ui/static/app.js*', (route) => route.abort());
  if (size) await page.setViewportSize(size);
  const title = h.titles[key];
  const id = cardId(title.path);
  await page.goto(at(h, '/ui/library'));
  if (rows) {
    await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Rows' }).click();
    await expect(page.locator('.titles')).toHaveClass(/\brows\b/);
  }
  const card = page.locator(`article#${id}`);
  await expect(card).toHaveCount(1);
  const text = await placed(card.locator('.info'));
  expect(text.top, "the card's text starts below the first screen").toBeGreaterThan(text.window);

  await card.getByRole('button', { name: 'Keep forever' }).click();
  await page.waitForURL(at(h, `/ui/library?did=kept&title=${titleValue(title.path)}#${id}`));
  if (rows) await expect(page.locator('.titles')).toHaveClass(/\brows\b/);
  const landed = page.locator(`#${id}`);
  await expect(landed).toHaveCount(1);
  const notice = landed.getByRole('status');
  await expect(notice).toHaveText(`${title.name} is kept forever.`);
  await expect(page.getByRole('status')).toHaveCount(1);
  await expect.poll(async () => shown(await placed(notice)), { message: 'the notice is inside the window' }).toBe(true);
  const spot = await placed(landed);
  const out = { project: test.info().project.name, key, script, rows, size, before: text.top, landed: spot };
  expect(Math.abs(spot.top - spot.rem), `the landing is ${spot.top}, the margin ${spot.rem}`).toBeLessThanOrEqual(1);
  expect(spot.further, 'the page could scroll further, so the margin stopped the scroll').toBeGreaterThan(1);
  if (rows) {
    // In the rows the poster is still the target that opens the title: at least 44 by 44.
    const poster = await page.locator(`article:has(#${id}) .poster a`).boundingBox();
    out.poster = poster;
    expect(poster.width).toBeGreaterThanOrEqual(TWIN);
    expect(poster.height).toBeGreaterThanOrEqual(TWIN);
  }
  await end(h);
  return out;
}

for (const script of [true, false]) {
  const how = script ? 'with the script' : 'without the script';

  test.describe(how, () => {
    test(`finding 42 of the follow-up: "Keep forever" in the middle of the library comes back to its card at the margin, its notice in the card (${how})`, async ({ page, context }, testInfo) => {
      await keep(testInfo, `followup-42-middle-${script ? 'script' : 'no-script'}`, await keepAndLand(page, context, 'under_way', { script }));
    });

    test(`finding 42 of the follow-up: on a window of 360 by 560 a card with a long line comes back with its notice in the window (${how})`, async ({ page, context }, testInfo) => {
      await keep(
        testInfo,
        `followup-42-short-${script ? 'script' : 'no-script'}`,
        await keepAndLand(page, context, 'not_found', { script, size: { width: 360, height: 560 } }),
      );
    });

    for (const [where, path, key] of [
      ['My watchlist', '/ui/watchlist', 'ended'],
      ['the library\'s "On my list"', '/ui/library?show=mine', 'up_to_date'],
    ]) {
      test(`finding 42 of the follow-up: "Remove" on a card of ${where} comes back to the top, its notice under the heading (${how})`, async ({ page, context }) => {
        const h = await start('household');
        await signIn(context, h, 'admin');
        if (!script) await page.route('**/ui/static/app.js*', (route) => route.abort());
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

// The rows view needs the script, which applies the stored choice of "Rows" after the browser may
// already have gone to the fragment (round 1 of task 10, C-M4).
test('finding 42 of the follow-up: in the rows view "Keep forever" comes back to its card at the margin, its notice in the window', async ({ page, context }, testInfo) => {
  await keep(testInfo, 'followup-42-rows', await keepAndLand(page, context, 'under_way', { script: true, rows: true }));
});
