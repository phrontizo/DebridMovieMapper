// Findings 41 and 42 of the follow-up to the audit, on the cards of a list of titles.
//
// Finding 41, at the widths of a phone, a tablet and a small laptop, on every page the survey
// visits: in one row of a grid the names of the cards start at one height, a link or the name of an
// unmatched item alike; a year is never outside its name's link; and the space under a name is the
// same whether the name runs to one line or more. The poster is the target that opens a title
// (round 1 of task 10, C-M1), so a name's link, as high and as wide as its words, may be lower than
// the target only where a link to the same address in the same card, its poster, is at least 44 by
// 44 pixels. The spec keeps what it measured and checks that it measured a row that holds an
// unmatched item's name beside a link, on a member's library (`library-member`), and names of one
// line and of more under the same kind of line.
//
// Finding 42, with the pages' script and without it: "Keep forever" on a card in the middle of the
// library, whose text starts below the first screen, comes back to the page with the card's text a
// step of the spacing scale below the window's edge, where a scroll that stopped at the end of the
// page would not put it, and the notice of the change in the card and inside the window; on a short
// phone's window, 360 by 560, the same on a card with a long line; on a low window, a phone held
// sideways at 740 by 340, the same with the low window's room, the card's name, buttons and notice
// all in view; in the rows view the same; and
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
  // The pages with a row that holds a plain name beside a title's link.
  const plainOn = [];
  await surveyEveryPage(page, context, s, async (name) => {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: size.height });
      const m = await page.evaluate(cardNames);
      for (const row of m.rows) {
        measured.rows += 1;
        measured.names += row.length;
        if (row.some((c) => c.link) && row.some((c) => !c.link)) {
          measured.rowsWithAPlainName += 1;
          if (!plainOn.includes(name)) plainOn.push(name);
        }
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
  await keep(testInfo, 'followup-41', { measured, plainOn, under: spread, uneven, low, wide, outside });
  expect(measured.rows).toBeGreaterThan(0);
  expect(measured.years).toBeGreaterThan(0);
  // A member's library holds an unmatched item, whose name is no link, in a row with a title's; an
  // admin's leads to the item's copy's page.
  expect(measured.rowsWithAPlainName).toBeGreaterThan(0);
  expect(plainOn).toContain('library-member');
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
 * The room, in rem, that the tallest notice a card can carry needs in the narrowest card: a notice
 * in a card stands this far above the window's bottom when the browser lands on it, its scroll
 * margin being the window's height less it (round 2 of task 10). The spec of that room measures
 * it: 220 pixels for the household's longest name and the longest sentence in a card of 9 rem, so
 * 14 rem, 224 pixels.
 */
const ROOM = 14;

/**
 * The room, in rem, a notice in a card is given on a low window, no higher than 30 rem, such as a
 * phone held sideways (the carry-over of task 10's last review): there the 14 rem would leave the
 * card's name above the window, so the notice stands this far above the window's bottom, and the
 * name, the buttons and the notice are in view.
 */
const LOW_ROOM = 6;

/** The sentences a notice in a card can say of a title, after its name (`watchlist::ListDone`). */
const DONE = [
  'is on your list.',
  'is back on your list.',
  'is off your list.',
  'is kept forever.',
  'is no longer kept forever.',
  'was already on your list, so nothing changed.',
  'is not on your list, so nothing changed.',
  'was already kept forever, so nothing changed.',
  'was not kept forever, so nothing changed.',
];

/**
 * Press "Keep forever" on the card of the household's title `key` in the library, the page at its
 * top and the card's text below the first screen, and check where the browser lands, round 2 of
 * task 10: on the card's notice, which carries the card's id, its top the room a notice needs
 * above the window's bottom (within a pixel), its bottom inside the window, with the page able to
 * scroll further, so that the margin and not the end of the page placed it; the card's name and its
 * buttons inside the window, and, on a desktop's window of 1280 by 800, its poster too; "Stop
 * keeping" in the card. On a window no higher than 30 rem the room is the low window's
 * ([`LOW_ROOM`]). The positions are checked softly, so that a run without the change reports each
 * that fails.
 * `rows` presses "Rows" first, so that the stored view is applied as the page comes back. Returns
 * what it measured.
 */
async function keepAndLand(page, context, key, { script, rows = false, size = null }) {
  const soft = expect.configure({ soft: true });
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
  const before = page.locator(`article#${id}`);
  await expect(before).toHaveCount(1);
  const text = await placed(before.locator('.info'));
  expect(text.scrolled, 'the page is at its top before the press').toBe(0);
  expect(text.top, "the card's text starts below the first screen").toBeGreaterThan(text.window);

  await before.getByRole('button', { name: 'Keep forever' }).click();
  await page.waitForURL(at(h, `/ui/library?did=kept&title=${titleValue(title.path)}#${id}`));
  await page.waitForLoadState('load');
  if (rows) await expect(page.locator('.titles')).toHaveClass(/\brows\b/);
  const card = page.locator('article.card').filter({ has: page.locator(`a[href="${title.path}"]`) });
  await expect(card).toHaveCount(1);
  const notice = card.getByRole('status');
  await expect(notice).toHaveText(`${title.name} is kept forever.`);
  await expect(page.getByRole('status')).toHaveCount(1);
  await expect(card.getByRole('button', { name: 'Stop keeping' })).toBeVisible();
  const spots = {
    notice: await placed(notice),
    name: await placed(card.locator('.name')),
    buttons: await placed(card.locator('.buttons')),
    poster: await placed(card.locator('.poster')),
    posterLink: await card.locator('.poster a').boundingBox(),
    holdsId: await notice.evaluate((el, want) => el.id === want, id),
    low: await page.evaluate(() => matchMedia('(max-height: 30rem)').matches),
  };
  const room = (spots.low ? LOW_ROOM : ROOM) * spots.notice.rem;
  const want = spots.notice.window - room;
  const desktop = !size && !test.info().project.use.isMobile;
  const out = { project: test.info().project.name, key, script, rows, size, before: text.top, room, want, ...spots };
  soft(spots.holdsId, "the notice carries the card's id").toBe(true);
  soft(spots.notice.further, 'the page could scroll further, so the margin placed the notice').toBeGreaterThan(1);
  soft(Math.abs(spots.notice.top - want), `the notice's top is ${spots.notice.top}, the window less the room ${want}`).toBeLessThanOrEqual(1);
  soft(spots.notice.bottom, "the notice's bottom is inside the window").toBeLessThanOrEqual(spots.notice.window);
  soft(shown(spots.name), `the name, at ${spots.name.top} to ${spots.name.bottom}, is inside the window`).toBe(true);
  soft(shown(spots.buttons), `the buttons, at ${spots.buttons.top} to ${spots.buttons.bottom}, are inside the window`).toBe(true);
  if (desktop) soft(shown(spots.poster), `the poster, at ${spots.poster.top} to ${spots.poster.bottom}, is inside the window`).toBe(true);
  if (rows) {
    // In the rows the poster is still the target that opens the title: at least 44 by 44.
    soft(spots.posterLink.width).toBeGreaterThanOrEqual(TWIN);
    soft(spots.posterLink.height).toBeGreaterThanOrEqual(TWIN);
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

    // A phone held sideways: the window is no higher than 30 rem, so the notice takes the low
    // window's room, and the card's name, its buttons and the notice are all in view (the
    // carry-over of task 10's last review).
    test(`finding 42 of the follow-up: on a low window of 740 by 340 a card's name, buttons and notice are in the window (${how})`, async ({ page, context }, testInfo) => {
      await keep(
        testInfo,
        `followup-42-low-${script ? 'script' : 'no-script'}`,
        await keepAndLand(page, context, 'not_found', { script, size: { width: 740, height: 340 } }),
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

// Round 2 of task 10: the room a notice in a card is given above the window's bottom holds the
// tallest notice a card can carry, each sentence a change of a list can say after the household's
// longest name, in the narrowest card, one column of the grid's least width, 9 rem. The notice is
// drawn for the measurement beside the page's own cards and taken away again; the spec keeps the
// height of each.
test('finding 42 of the follow-up: the room under a notice in a card holds the tallest notice, in the narrowest card', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/library'));
  const name = s.titles.long_name.name;
  const m = await page.evaluate((sentences) => {
    const rem = parseFloat(getComputedStyle(document.documentElement).fontSize);
    const list = document.createElement('div');
    list.className = 'titles grid';
    const card = document.createElement('article');
    card.className = 'card';
    card.style.setProperty('width', '9rem');
    const info = document.createElement('div');
    info.className = 'info';
    card.append(info);
    list.append(card);
    document.querySelector('main').append(list);
    const heights = sentences.map((sentence) => {
      const notice = document.createElement('p');
      notice.className = 'notice good';
      notice.textContent = sentence;
      info.replaceChildren(notice);
      return { sentence, height: notice.getBoundingClientRect().height, margin: getComputedStyle(notice).scrollMarginTop };
    });
    const width = card.getBoundingClientRect().width;
    list.remove();
    return { rem, width, window: innerHeight, heights };
  }, DONE.map((done) => `${name} ${done}`));
  const tallest = Math.max(...m.heights.map((x) => x.height));
  await keep(testInfo, 'followup-42-room', { ...m, tallest, room: ROOM * m.rem });
  expect(m.width).toBe(9 * m.rem);
  expect(tallest, `the tallest notice, ${tallest} pixels, fits the room of ${ROOM} rem`).toBeLessThanOrEqual(ROOM * m.rem);
  // The margin the stylesheet gives the notice is the window less the room.
  for (const x of m.heights) expect(parseFloat(x.margin)).toBeCloseTo(m.window - ROOM * m.rem, 0);
});

// The rows view needs the script, which applies the stored choice of "Rows" after the browser may
// already have gone to the fragment (round 1 of task 10, C-M4).
test('finding 42 of the follow-up: in the rows view "Keep forever" comes back to its card at the margin, its notice in the window', async ({ page, context }, testInfo) => {
  await keep(testInfo, 'followup-42-rows', await keepAndLand(page, context, 'under_way', { script: true, rows: true }));
});

// Rule 14 of the watchlist-fetch-states design: a show's line names the episodes it is missing by
// state. The longest the household draws is Zodiac Coast's in the admin's library, after the two
// lists it is on, and Jo's own list draws it before the other list. At 320 pixels, in the grid and
// in the rows, the line stays inside its card and the page does not scroll sideways.
test("the longest line of a show's missing episodes fits its card at 320 pixels", async ({ page, context }, testInfo) => {
  const size = page.viewportSize();
  await page.setViewportSize({ width: 320, height: size.height });
  const title = s.titles.missing_episodes;
  const episodes = 'S02E01 not found yet, S02E02 being fetched, S02E03 waiting to be fetched. DMM keeps looking.';
  // The text is measured, not the paragraph's box, which is as wide as its column whatever its
  // words do. `.reason` does not wrap inside a word, so a word wider than the grid's narrowest
  // column spills out of the paragraph (`spills`), and in the rows it widens the text's column
  // past the card, which takes the text's own box (a range over it) out of the card's (`inside`).
  const fits = (card) =>
    card.evaluate((el) => {
      const box = el.getBoundingClientRect();
      const reason = el.querySelector('.reason');
      const range = document.createRange();
      range.selectNodeContents(reason);
      const text = range.getBoundingClientRect();
      const root = document.documentElement;
      return {
        inside: text.left >= box.left - 0.5 && text.right <= box.right + 0.5,
        spills: reason.scrollWidth - reason.clientWidth,
        sideways: root.scrollWidth - root.clientWidth,
      };
    });
  const seen = [];
  for (const [who, path, line] of [
    ['admin', '/ui/library', `On James's and Jo's lists, ${episodes}`],
    ['member', '/ui/watchlist', `${episodes} Also on James's list.`],
  ]) {
    await context.clearCookies();
    await signIn(context, s, who);
    await page.goto(at(s, path));
    const card = page.locator(`article#${cardId(title.path)}`);
    await expect(card.locator('.reason')).toHaveText(line);
    await expect(card.locator('.ribbon')).toHaveText('Not found yet');
    for (const view of ['Grid', 'Rows']) {
      await page.getByRole('group', { name: 'View' }).getByRole('button', { name: view }).click();
      await expect(page.locator('.titles').first()).toHaveClass(new RegExp(`\\b${view.toLowerCase()}\\b`));
      const m = await fits(card);
      seen.push({ who, path, view, ...m });
      expect(m.inside, `${path} in ${view}: the line's text stays inside its card`).toBe(true);
      expect(m.spills, `${path} in ${view}: the line's text stays inside its paragraph`).toBeLessThanOrEqual(0);
      expect(m.sideways, `${path} in ${view}: the page does not scroll sideways`).toBeLessThanOrEqual(0);
    }
  }
  await keep(testInfo, 'missing-episodes-line', seen);
  await page.setViewportSize(size);
});
