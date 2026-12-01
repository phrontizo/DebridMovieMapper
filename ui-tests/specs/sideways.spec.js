// Finding 11 of the audit, at the widths of a phone, a tablet and a small laptop. The first spec:
// no page scrolls sideways, and no table scrolls inside its box, since a table too wide for its
// width is drawn as blocks. The second: no box that scrolls or clips sideways hides a control, as
// the users page's table did. Each keeps what it measured and checks that it measured something.
// The third, at a phone's widths: the users page, setup's users table and setup's library step draw
// a block for each user or title, in which every control can be reached and every form and tick
// is labelled.
import { test, expect } from '@playwright/test';
import { hiddenControls, reachableControls, sidewaysScroll } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';
import { walkSetup } from '../lib/setup.js';

const s = scenario(test, 'household');

const WIDTHS = [320, 360, 480, 600, 768, 900, 1024];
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

test('finding 11: under 40 rem the users page and setup draw a block for each user or title, with every control reachable and labelled', async ({ page, context }, testInfo) => {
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
  await walkSetup(page, await start('setup'), async (name) => {
    if (name === 'setup-users' || name === 'setup-library') await check(name, true);
  });
  await keep(testInfo, 'finding-11-blocks', { measured, unreached, unlabelled });
  expect(Object.keys(measured)).toHaveLength(6);
  for (const n of Object.values(measured)) expect(n).toBeGreaterThan(0);
  expect(unreached).toEqual([]);
  expect(unlabelled).toEqual([]);
});
