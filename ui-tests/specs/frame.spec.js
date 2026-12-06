// Findings 36 and 43 of the follow-up, on the frame of every page.
//
// Finding 36: the bar is one row at every width the suite measures, for an admin and for a member.
// Up to 48 rem it holds My watchlist, Library, Search and "Menu", an empty `details` whose `summary`
// opens what else the bar holds: an admin's Users, Finished titles and Settings, then the person's
// name and "Sign out". Opened on a phone's window, every control of the bar is at least 44 pixels
// high and 8 from its neighbour, and the current page is marked inside the group as it is in the
// row. Above 48 rem "Menu" is not drawn and the bar shows everything it holds, as it did before.
//
// Finding 43: every page's title ends with " · DMM", and DMM is named once on every page, in plain
// text and never as a link: at the start of the bar above 48 rem, in the footer up to 48 rem, where
// the bar's one row has no room for it, and above the heading of a page drawn without the bar.
//
// Each spec keeps what it measured and checks that it measured something before its final
// assertion.
import { test, expect } from '@playwright/test';
import { frameLook } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';

const s = scenario(test, 'household');

// As finding 11's specs measure: a phone, a tablet and a small laptop, 769 the first width above
// 48 rem, the bar's breakpoint; and 700, between 40 rem and 48, where an admin's full row wrapped
// into two before "Menu" moved to 48 rem.
const WIDTHS = [320, 360, 480, 600, 700, 768, 769, 900, 1024];

/** The widest window on which the bar holds its last controls behind "Menu": 48 rem, at 16 pixels. */
const MENU_UP_TO = 768;

/** A target's least height under a finger or on a narrow screen, and the least gap between two. */
const TALL = 44;
const APART = 8;

/** The page each person is shown: an admin on the users page, whose link is in the group. */
const PAGES = { admin: '/ui/users', member: '/ui/watchlist' };

test('finding 36 of the follow-up: the bar is one row at every width, for an admin and for a member', async ({ page, context }, testInfo) => {
  const size = page.viewportSize();
  const seen = [];
  for (const who of ['admin', 'member']) {
    await context.clearCookies();
    await signIn(context, s, who);
    await page.goto(at(s, PAGES[who]));
    for (const width of [size.width, ...WIDTHS]) {
      await page.setViewportSize({ width, height: size.height });
      const look = await page.evaluate(frameLook);
      seen.push({ who, width, height: look.bar.height, rows: look.bar.rows, nameBeside: look.bar.nameBeside, menu: look.menu });
    }
    await page.setViewportSize(size);
  }
  await keep(testInfo, 'followup-36-rows', seen);
  expect(seen).toHaveLength(2 * (WIDTHS.length + 1));
  for (const one of seen) {
    const at = `${one.who} at ${one.width}`;
    expect(one.rows, at).toHaveLength(1);
    // DMM's name stands beside that row above 48 rem, and up to it the bar does not show it.
    expect(one.nameBeside, at).toBe(one.width <= MENU_UP_TO ? null : true);
    // "Menu" is drawn, closed, up to 48 rem only.
    expect(one.menu, at).toEqual({ drawn: one.width <= MENU_UP_TO, open: false });
  }
});

test('finding 36 of the follow-up: on a phone\'s window "Menu" opens what else the bar holds, each control a target 8 pixels from the next', async ({ page, context, isMobile }, testInfo) => {
  const size = page.viewportSize();
  // The phones show it at their own width; a desktop's window is made a phone's width.
  if (!isMobile) await page.setViewportSize({ width: 390, height: size.height });
  const seen = {};
  for (const who of ['admin', 'member']) {
    await context.clearCookies();
    await signIn(context, s, who);
    await page.goto(at(s, PAGES[who]));
    const closed = await page.evaluate(frameLook);
    const menu = page.locator('header.bar summary');
    await expect(menu).toHaveText('Menu');
    if (isMobile) await menu.tap();
    else await menu.click();
    const open = await page.evaluate(frameLook);
    if (isMobile) await menu.tap();
    else await menu.click();
    const shut = await page.evaluate(frameLook);
    seen[who] = { closed, open, shut };
  }
  await keep(testInfo, 'followup-36-menu', seen);
  const group = {
    admin: ['Users', 'Finished titles', 'Settings', 'Sign out'],
    member: ['Sign out'],
  };
  for (const [who, { closed, open, shut }] of Object.entries(seen)) {
    // Closed, the bar is one row: the three pages and "Menu".
    expect(closed.bar.rows, who).toEqual([['My watchlist', 'Library', 'Search', 'Menu']]);
    expect(closed.hidden, who).toEqual(group[who]);
    // Open, what it holds is drawn below the row, every control of the bar a target, 8 apart.
    expect(open.menu, who).toEqual({ drawn: true, open: true });
    expect(open.hidden, who).toEqual([]);
    expect(open.controls.map((c) => c.words), who).toEqual(['My watchlist', 'Library', 'Search', 'Menu', ...group[who]]);
    expect(open.bar.rows.length, who).toBeGreaterThan(1);
    for (const c of open.controls) expect(c.height, `${who}: ${c.words}`).toBeGreaterThanOrEqual(TALL);
    expect(open.gaps.length, who).toBe(open.controls.length - 1);
    for (const g of open.gaps) expect(g.gap, `${who}: ${g.between.join(' and ')}`).toBeGreaterThanOrEqual(APART);
    // The current page is marked inside the group as in the row: an admin's Users, a member's
    // My watchlist.
    const current = open.controls.filter((c) => c.current === 'page');
    expect(current.map((c) => c.words), who).toEqual([who === 'admin' ? 'Users' : 'My watchlist']);
    expect(current[0].colour, who).toBe(open.accent);
    expect(current[0].weight, who).toBe('600');
    // Pressed again, "Menu" closes it.
    expect(shut.menu, who).toEqual({ drawn: true, open: false });
    expect(shut.hidden, who).toEqual(group[who]);
  }
});

test('finding 36 of the follow-up: above 48 rem the bar draws no "Menu" and shows everything it holds', async ({ page, context, isMobile }, testInfo) => {
  test.skip(isMobile, 'a desktop width');
  await signIn(context, s, 'admin');
  await page.goto(at(s, PAGES.admin));
  const look = await page.evaluate(frameLook);
  await keep(testInfo, 'followup-36-wide', look);
  expect(look.menu).toEqual({ drawn: false, open: false });
  expect(look.hidden).toEqual([]);
  expect(look.bar.rows).toEqual([['My watchlist', 'Library', 'Search', 'Users', 'Finished titles', 'Settings', s.users.admin.name, 'Sign out']]);
  expect(look.bar.nameBeside).toBe(true);
  expect(look.dmm.map((d) => d.where)).toEqual(['bar']);
});

test('finding 43 of the follow-up: every width names DMM once, in plain text, and the title ends with " · DMM"', async ({ page, context }, testInfo) => {
  const size = page.viewportSize();
  const seen = [];
  await signIn(context, s, 'member');
  await page.goto(at(s, '/ui/library'));
  for (const width of [size.width, ...WIDTHS]) {
    await page.setViewportSize({ width, height: size.height });
    const look = await page.evaluate(frameLook);
    seen.push({ width, title: look.title, dmm: look.dmm });
  }
  await page.setViewportSize(size);
  await keep(testInfo, 'followup-43-widths', seen);
  expect(seen).toHaveLength(WIDTHS.length + 1);
  for (const one of seen) {
    expect(one.title, `at ${one.width}`).toBe('Library · DMM');
    // At the start of the bar above 48 rem, in the footer up to it, and never a link.
    expect(
      one.dmm.map((d) => ({ where: d.where, link: d.link })),
      `at ${one.width}`,
    ).toEqual([{ where: one.width <= MENU_UP_TO ? 'footer' : 'bar', link: false }]);
  }
});

test('finding 43 of the follow-up: a page drawn without the bar names DMM above its heading', async ({ page }, testInfo) => {
  const setup = await start('setup');
  const seen = {};
  for (const [name, address, title] of [
    ['signin', at(s, '/ui/signin'), 'Sign in · DMM'],
    ['setup', at(setup, '/ui/setup'), 'Setup · DMM'],
    // The webhook's address read with a GET answers the page for an address with none, with no
    // session (finding 8's spec reads it too).
    ['not-found', at(s, '/ui/api/jellyfin/webhook/no-such-secret'), 'Not found · DMM'],
  ]) {
    await page.goto(address);
    const look = await page.evaluate(frameLook);
    seen[name] = look;
    expect(look.title, name).toBe(title);
    expect(look.bar, name).toBeNull();
    expect(look.dmm.map((d) => ({ where: d.where, link: d.link })), name).toEqual([{ where: 'header', link: false }]);
    expect(look.heading, name).not.toBeNull();
    expect(look.dmm[0].bottom, `${name}: DMM above the heading`).toBeLessThanOrEqual(look.heading.top);
  }
  await keep(testInfo, 'followup-43-no-bar', seen);
  expect(Object.keys(seen)).toHaveLength(3);
});
