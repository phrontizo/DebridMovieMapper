// Findings 36 and 43 of the follow-up, on the frame of every page.
//
// Finding 36: the bar is one row at every width the suite measures, for an admin and for a member.
// Up to 48 rem it holds My watchlist, Library, Search and "Menu", an empty `details` whose `summary`
// opens what else the bar holds: an admin's Users, Finished titles and Settings, then the person's
// name and "Sign out". Opened on a phone's window, every control of the bar is at least 44 pixels
// high and 8 from its neighbour, and the current page is marked inside the group as it is in the
// row. Above 48 rem "Menu" is not drawn and the bar shows everything it holds, as it did before,
// with DMM's name set further from the first link than the links stand apart. A name of 40
// characters in one word breaks inside the open group at 320 pixels. Axe, with every rule it runs
// by default, finds nothing against the bar, closed or open.
//
// Finding 43: every page's title ends with " · DMM", and DMM is named once on every page, in plain
// text and never as a link: at the start of the bar above 48 rem, in the footer up to 48 rem, where
// the bar's one row has no room for it, and above the heading of a page drawn without the bar.
//
// Each spec keeps what it measured and checks that it measured something before its final
// assertion.
import { test, expect } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';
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

/** The least height of a target in this window: 44 under a finger or under 40 rem, else 32. */
const targetHere = (page) => page.evaluate(() => (matchMedia('(pointer: coarse), (max-width: 40rem)').matches ? 44 : 32));

test('finding 36 of the follow-up: up to 48 rem "Menu" opens what else the bar holds, each control a target 8 pixels from the next', async ({ page, context, isMobile }, testInfo) => {
  const size = page.viewportSize();
  // The phones show it at their own width. A desktop's window is made a phone's width, and then
  // 700 pixels, between 40 and 48 rem, where "Menu" is drawn with a mouse's targets.
  const widths = isMobile ? [size.width] : [390, 700];
  const seen = {};
  for (const width of widths) {
    await page.setViewportSize({ width, height: size.height });
    for (const who of ['admin', 'member']) {
      await context.clearCookies();
      await signIn(context, s, who);
      await page.goto(at(s, PAGES[who]));
      const target = await targetHere(page);
      const closed = await page.evaluate(frameLook);
      const menu = page.locator('header.bar summary');
      await expect(menu).toHaveText('Menu');
      if (isMobile) await menu.tap();
      else await menu.click();
      const open = await page.evaluate(frameLook);
      if (isMobile) await menu.tap();
      else await menu.click();
      const shut = await page.evaluate(frameLook);
      seen[`${who} at ${width}`] = { who, width, target, closed, open, shut };
    }
  }
  await page.setViewportSize(size);
  await keep(testInfo, 'followup-36-menu', seen);
  expect(Object.keys(seen)).toHaveLength(2 * widths.length);
  const group = {
    admin: ['Users', 'Finished titles', 'Settings', 'Sign out'],
    member: ['Sign out'],
  };
  for (const [at, { who, target, closed, open, shut }] of Object.entries(seen)) {
    // Closed, the bar is one row: the three pages and "Menu".
    expect(closed.bar.rows, at).toEqual([['My watchlist', 'Library', 'Search', 'Menu']]);
    expect(closed.hidden, at).toEqual(group[who]);
    // Open, what it holds is drawn below the row, every control of the bar a target, 8 apart.
    expect(open.menu, at).toEqual({ drawn: true, open: true });
    expect(open.hidden, at).toEqual([]);
    expect(open.controls.map((c) => c.words), at).toEqual(['My watchlist', 'Library', 'Search', 'Menu', ...group[who]]);
    expect(open.bar.rows.length, at).toBeGreaterThan(1);
    for (const c of open.controls) expect(c.height, `${at}: ${c.words}`).toBeGreaterThanOrEqual(target);
    expect(open.gaps.length, at).toBe(open.controls.length - 1);
    for (const g of open.gaps) expect(g.gap, `${at}: ${g.between.join(' and ')}`).toBeGreaterThanOrEqual(APART);
    // The current page is marked inside the group as in the row: an admin's Users, a member's
    // My watchlist.
    const current = open.controls.filter((c) => c.current === 'page');
    expect(current.map((c) => c.words), at).toEqual([who === 'admin' ? 'Users' : 'My watchlist']);
    expect(current[0].colour, at).toBe(open.accent);
    expect(current[0].weight, at).toBe('600');
    // Pressed again, "Menu" closes it.
    expect(shut.menu, at).toEqual({ drawn: true, open: false });
    expect(shut.hidden, at).toEqual(group[who]);
  }
});

// Fix round 1 (F-M3): a name may be 40 characters, and a name of one word must break inside the
// open group rather than push the page sideways on a window of 320 pixels. The household's admin
// adds a user of such a name, 40 characters, on the users page, who then signs in. "Sign out"
// beside the name keeps its one line, where its form once shrank with the name and broke it in two
// (task 12 of the follow-up fixes).
test('finding 36 of the follow-up: a name of 40 characters in one word breaks in the open group at 320 pixels', async ({ page, context, isMobile }, testInfo) => {
  const h = await start('household');
  const name = 'Constantinopolitanischerdudelsackpfeifen';
  const password = 'password7';
  await signIn(context, h, 'admin');
  await page.goto(at(h, '/ui/users'));
  await page.locator('#name').fill(name);
  await page.locator('#password').fill(password);
  await page.getByRole('button', { name: 'Add user' }).click();
  await expect(page.getByRole('status')).toContainText(name);
  await context.clearCookies();
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto(at(h, '/ui/signin'));
  await page.getByLabel('Name').fill(name);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL(at(h, '/ui/watchlist'));
  const menu = page.locator('header.bar summary');
  if (isMobile) await menu.tap();
  else await menu.click();
  const look = await page.evaluate(frameLook);
  const sideways = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  const nameBox = await page.locator('header.bar .who span').boundingBox();
  await keep(testInfo, 'followup-36-long-name', { sideways, nameBox, look });
  expect(look.menu).toEqual({ drawn: true, open: true });
  expect(sideways, 'the page scrolls sideways by').toBe(0);
  expect(nameBox.x + nameBox.width, "the name's right edge").toBeLessThanOrEqual(320);
  const signOut = look.controls.find((c) => c.words === 'Sign out');
  expect(signOut?.lines, '"Sign out" runs on this many lines').toBe(1);
  for (const c of look.controls) expect(c.height, c.words).toBeGreaterThanOrEqual(TALL);
  for (const g of look.gaps) expect(g.gap, g.between.join(' and ')).toBeGreaterThanOrEqual(APART);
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
  // DMM's name stands further from the first link than two links stand apart, so that it does not
  // read as a seventh link (fix round 1, F-M8).
  expect(look.bar.nameGap, `the name's gap, the links' ${look.bar.linksGap}`).toBeGreaterThanOrEqual(look.bar.linksGap + 8);
});

// Fix round 1 (F-M5): axe, with every rule it runs by default, over the bar's element, closed and
// open, finds no violation and leaves nothing incomplete: an empty `details` whose `summary` opens
// the group after it is nothing axe speaks against. The phones show "Menu" at their own width; a
// desktop shows it on a phone's window and draws the full row at its own.
test('finding 36 of the follow-up: axe finds nothing against the bar, with "Menu" closed and open', async ({ page, context, isMobile }, testInfo) => {
  const size = page.viewportSize();
  const seen = {};
  for (const who of ['admin', 'member']) {
    await context.clearCookies();
    await signIn(context, s, who);
    for (const width of isMobile ? [size.width] : [390, size.width]) {
      await page.setViewportSize({ width, height: size.height });
      await page.goto(at(s, PAGES[who]));
      const menu = page.locator('header.bar summary');
      const states = (await menu.isVisible()) ? ['closed', 'open'] : ['closed'];
      for (const state of states) {
        if (state === 'open') {
          if (isMobile) await menu.tap();
          else await menu.click();
        }
        const results = await new AxeBuilder({ page }).include('header.bar').analyze();
        seen[`${who} ${width} ${state}`] = {
          violations: results.violations.map((v) => ({ id: v.id, nodes: v.nodes.map((n) => n.html.slice(0, 120)) })),
          incomplete: results.incomplete.map((v) => ({ id: v.id, nodes: v.nodes.map((n) => n.html.slice(0, 120)) })),
          passes: results.passes.map((v) => v.id),
        };
      }
    }
  }
  await page.setViewportSize(size);
  await keep(testInfo, 'followup-36-axe', seen);
  expect(Object.keys(seen).length).toBeGreaterThan(0);
  // On a window where "Menu" is drawn, axe checked its name.
  expect(Object.entries(seen).some(([k, v]) => k.endsWith('open') && v.passes.includes('summary-name'))).toBe(true);
  for (const [where, v] of Object.entries(seen)) {
    expect(v.violations, where).toEqual([]);
    expect(v.incomplete, where).toEqual([]);
  }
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
