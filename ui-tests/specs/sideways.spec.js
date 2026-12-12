// Finding 11 of the audit, at the widths of a phone, a tablet and a small laptop. The first spec:
// no page scrolls sideways, and no table scrolls inside its box, since a table too wide for its
// width is drawn as blocks. The second: no box that scrolls or clips sideways hides a control, as
// the users page's table did. Each keeps what it measured and checks that it measured something.
// The third, at a phone's widths: the users pages, setup's users table and setup's library step
// draw a block for each user or title, in which every control can be reached and every form and
// tick is labelled. The fourth measures how wide a window the users table with its Jellyfin column
// needs, with a Jellyfin name of thirty characters among the choices and linked to a user, and that
// it fits just above the width at which it stops being drawn as blocks. The fifth, at a phone's
// widths: My watchlist's row of filters, with a filter for every state, lies inside the window and
// wraps onto more lines rather than push the page sideways.
import { test, expect } from '@playwright/test';
import { hiddenControls, reachableControls, sidewaysScroll } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';
import { walkSetup } from '../lib/setup.js';

const s = scenario(test, 'household');

// 769 is the first width above 48 rem, where the tables drawn as blocks are tables again.
const WIDTHS = [320, 360, 480, 600, 768, 769, 900, 1024];
const PHONES = [320, 360];

test('finding 11: at every width from 320 to 1024 pixels no page scrolls sideways and no table scrolls in its box', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const wide = [];
  const boxes = [];
  let measured = 0;
  await surveyEveryPage(page, context, s, async (name) => {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: size.height });
      const m = await page.evaluate(sidewaysScroll);
      measured += 1;
      if (m.overflow > 0) wide.push({ page: name, width, by: m.overflow, past: m.past });
      for (const box of m.scrollers) boxes.push({ page: name, width, ...box });
    }
    await page.setViewportSize(size);
  });
  await keep(testInfo, 'finding-11', { measured, pages: wide, scrollingBoxes: boxes });
  expect(measured).toBeGreaterThan(0);
  expect(wide).toEqual([]);
  expect(boxes).toEqual([]);
});

test('finding 11: at every width from 320 to 1024 pixels no box that scrolls or clips sideways hides a control', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const hidden = [];
  let boxes = 0;
  let checked = 0;
  await surveyEveryPage(page, context, s, async (name) => {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: size.height });
      const m = await page.evaluate(hiddenControls);
      boxes += m.boxes;
      checked += m.checked;
      for (const control of m.hidden) hidden.push({ page: name, width, ...control });
    }
    await page.setViewportSize(size);
  });
  const lines = new Map();
  for (const h of hidden) {
    const key = `${h.page}|${h.width}|${h.box}`;
    const line = lines.get(key) ?? { page: h.page, width: h.width, box: h.box, controls: 0, furthest: 0, names: [] };
    line.controls += 1;
    line.furthest = Math.max(line.furthest, h.by);
    if (!line.names.includes(h.name)) line.names.push(h.name);
    lines.set(key, line);
  }
  await keep(testInfo, 'finding-11-hidden', { boxes, checked, byBox: [...lines.values()], hidden });
  // Some controls were inside such a box: the tables' wrappers and the posters hold some.
  expect(checked).toBeGreaterThan(0);
  expect(hidden).toEqual([]);
});

/** How the users or titles of the table on the page are drawn, and whether each is labelled. */
function tableBlocks() {
  const rows = [...document.querySelectorAll('main table.list tbody tr')];
  const label = (cell) => getComputedStyle(cell, '::before').content.replace(/^"|"$/g, '');
  return rows.map((row) => ({
    display: getComputedStyle(row).display,
    // Each cell that holds a select, a text box or a tick, with the words that label it in the
    // block. A button says what it does, so a cell of a button alone needs no label.
    cells: [...row.cells]
      .filter((cell) => cell.querySelector('select, input:not([type="hidden"])'))
      .map((cell) => ({
        label: label(cell),
        ticks: [...cell.querySelectorAll('input[type="checkbox"]')].map((box) => (box.closest('label')?.innerText ?? '').trim()),
      })),
  }));
}

test('finding 11: at 320 and 360 pixels the users pages and setup draw a block for each user or title, with every control reachable and labelled', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const unreached = [];
  const unlabelled = [];
  const measured = {};
  const check = async (name, stacked) => {
    for (const width of PHONES) {
      await page.setViewportSize({ width, height: size.height });
      const controls = await page.evaluate(reachableControls);
      measured[`${name} ${width}`] = controls.length;
      for (const c of controls) if (!c.reached) unreached.push({ page: name, width, ...c });
      for (const row of await page.evaluate(tableBlocks)) {
        if (stacked && row.display !== 'block') unlabelled.push({ page: name, width, display: row.display });
        for (const cell of row.cells) {
          // A cell of forms is labelled by its column's name; a cell of ticks by each tick's words.
          if (cell.ticks.length > 0) {
            for (const tick of cell.ticks) if (!tick) unlabelled.push({ page: name, width, tick: 'no words' });
          } else if (stacked && (!cell.label || cell.label === 'none' || cell.label === 'normal')) {
            unlabelled.push({ page: name, width, cell: 'no label' });
          }
        }
      }
    }
    await page.setViewportSize(size);
  };
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/users'));
  await check('users', true);
  // With Jellyfin each row has a Jellyfin account cell, which holds a link form.
  const withJellyfin = await start('household-jellyfin');
  await context.clearCookies();
  await signIn(context, withJellyfin, 'admin');
  await page.goto(at(withJellyfin, '/ui/users'));
  await check('users-jellyfin', true);
  await walkSetup(page, await start('setup'), async (name) => {
    if (name === 'setup-users' || name === 'setup-library') await check(name, true);
  });
  await keep(testInfo, 'finding-11-blocks', { measured, unreached, unlabelled });
  expect(Object.keys(measured)).toHaveLength(8);
  for (const n of Object.values(measured)) expect(n).toBeGreaterThan(0);
  expect(unreached).toEqual([]);
  expect(unlabelled).toEqual([]);
});

/**
 * How wide the users table on the page is as a table, at its narrowest: the width it takes when
 * it is made as narrow as its words and controls allow, and the room its box has at this width.
 * Also whether each row is drawn as a table's row, and how wide each select that links a user to
 * a Jellyfin account is, with its greatest width.
 */
function usersTable() {
  const table = document.querySelector('main table.list');
  const box = table.closest('.scroll');
  const room = box.clientWidth;
  const rows = [...table.querySelectorAll('tbody tr')].map((row) => getComputedStyle(row).display);
  const selects = [...table.querySelectorAll('select[aria-label^="Jellyfin account of"]')].map((select) => ({
    width: select.getBoundingClientRect().width,
    maxWidth: getComputedStyle(select).maxWidth,
    options: [...select.options].map((o) => o.textContent.trim()),
  }));
  // The name of the account each user is linked to, drawn as words above the select, and the
  // least width those words can take in their cell, from a copy of them laid out as narrow as the
  // cell's rules let them break.
  const linked = [...table.querySelectorAll('td[data-label="Jellyfin account"]')].map((cell) => {
    const name = [...cell.childNodes]
      .filter((n) => n.nodeType === Node.TEXT_NODE)
      .map((n) => n.textContent.trim())
      .join('');
    const probe = document.createElement('span');
    probe.textContent = name;
    probe.style.setProperty('display', 'inline-block');
    probe.style.setProperty('width', 'min-content');
    cell.append(probe);
    const narrowest = probe.getBoundingClientRect().width;
    probe.remove();
    return { name, narrowest };
  });
  const shown = table.getBoundingClientRect().width;
  // Measured at its narrowest, where a cell's form may wrap its button under its control, and at
  // its widest, every form on one line; then put back as it was.
  const at = (width) => {
    table.style.setProperty('width', width);
    const r = table.getBoundingClientRect().width;
    table.style.removeProperty('width');
    return r;
  };
  const narrowest = at('min-content');
  const widest = at('max-content');
  return { room, shown, narrowest, widest, scrolls: box.scrollWidth > box.clientWidth, rows, selects, linked };
}

test('finding 11: the users table with its Jellyfin column fits as a table just above 48 rem, with a Jellyfin name of thirty characters', async ({ page, context }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium' && testInfo.project.name !== 'firefox', 'measured at desktop widths');
  const size = page.viewportSize();
  const measured = {};
  for (const [name, scenarioName] of [
    ['users', 'household'],
    ['users-jellyfin', 'household-jellyfin'],
  ]) {
    const there = await start(scenarioName);
    await context.clearCookies();
    await signIn(context, there, 'admin');
    await page.goto(at(there, '/ui/users'));
    for (const width of [769, 1024]) {
      await page.setViewportSize({ width, height: size.height });
      const m = await page.evaluate(usersTable);
      // The window the table needs, at its narrowest and with every form on one line: the table,
      // and what the page around its box takes.
      measured[`${name} ${width}`] = {
        ...m,
        window: Math.ceil(m.narrowest + width - m.room),
        windowOneLine: Math.ceil(m.widest + width - m.room),
      };
    }
    if (name === 'users-jellyfin') measured.longest = there.jellyfin.longest;
  }
  await page.setViewportSize(size);
  await keep(testInfo, 'finding-11-users-table', measured);
  expect(measured.longest).toHaveLength(30);
  for (const name of ['users', 'users-jellyfin']) {
    const m = measured[`${name} 769`];
    expect(m.rows.length, name).toBeGreaterThan(0);
    for (const display of m.rows) expect(display, name).toBe('table-row');
    expect(m.scrolls, name).toBe(false);
    expect(m.window, name).toBeLessThanOrEqual(769);
  }
  // The thirty-character name is among each select's choices, and widens no select past its
  // greatest width; it is also the name of a linked account, drawn as words that can break anywhere,
  // so they cannot widen the column past the select either.
  const jf = measured['users-jellyfin 1024'];
  expect(jf.selects.length).toBeGreaterThan(0);
  for (const select of jf.selects) {
    expect(select.options).toContain(measured.longest);
    expect(select.maxWidth).not.toBe('none');
    expect(select.width).toBeLessThanOrEqual(parseFloat(select.maxWidth) + 0.5);
  }
  const linked = jf.linked.find((l) => l.name === measured.longest);
  expect(linked).toBeTruthy();
  expect(linked.narrowest).toBeLessThanOrEqual(parseFloat(jf.selects[0].maxWidth));
});

/**
 * Where the row of filters on the page lies: the window's width, how far the page scrolls sideways,
 * and each filter's words, its left and right edges, and the top of its line.
 */
function filterRow() {
  const width = document.documentElement.clientWidth;
  const pills = [...document.querySelectorAll('nav.filters a.pill')].map((a) => {
    const r = a.getBoundingClientRect();
    return { words: a.textContent.trim(), left: r.left, right: r.right, top: Math.round(r.top) };
  });
  return { width, overflow: document.documentElement.scrollWidth - width, pills };
}

test("at 320 and 360 pixels My watchlist's row of filters fits the window, wrapping onto more lines", async ({ page, context }, testInfo) => {
  const size = page.viewportSize();
  await signIn(context, s, 'member');
  const measured = {};
  for (const path of ['/ui/watchlist', '/ui/watchlist?show=cannot-fetch']) {
    await page.goto(at(s, path));
    for (const width of PHONES) {
      await page.setViewportSize({ width, height: size.height });
      measured[`${path} ${width}`] = await page.evaluate(filterRow);
    }
  }
  await page.setViewportSize(size);
  await keep(testInfo, 'watchlist-filters-320', measured);
  expect(Object.keys(measured)).toHaveLength(4);
  for (const [where, m] of Object.entries(measured)) {
    // "All" and the four states of Jo's list.
    expect(m.pills, where).toHaveLength(5);
    expect(m.overflow, where).toBeLessThanOrEqual(0);
    for (const pill of m.pills) {
      expect(pill.left, `${where}: ${pill.words}`).toBeGreaterThanOrEqual(0);
      expect(pill.right, `${where}: ${pill.words}`).toBeLessThanOrEqual(m.width + 0.5);
    }
  }
  // At 320 pixels the five do not fit one line, so the row wraps rather than run past the edge.
  expect(new Set(measured['/ui/watchlist 320'].pills.map((p) => p.top)).size).toBeGreaterThan(1);
});
