// Finding 11 of the audit, in two specs, at 320 and at 360 pixels wide. The first: no page scrolls
// sideways, which setup's users and Trakt tables, each in a box that scrolls on its own, mend. The
// second: no box that scrolls on its own hides a control, as the users page's table does. Each
// keeps what it measured and checks that it measured something; the second then marks itself as
// expected to fail, until the task that mends the rest of the finding removes the mark.
import { test, expect } from '@playwright/test';
import { hiddenControls, sidewaysScroll } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';

const s = scenario(test, 'household');

const WIDTHS = [320, 360];

test('finding 11: at 320 and 360 pixels wide no page scrolls sideways', async ({ page, context }, testInfo) => {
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
});

test('finding 11: at 320 and 360 pixels wide no box that scrolls on its own hides a control', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const hidden = [];
  let boxes = 0;
  await surveyEveryPage(page, context, s, async (name) => {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: size.height });
      const m = await page.evaluate(hiddenControls);
      boxes += m.boxes;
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
  await keep(testInfo, 'finding-11-hidden', { boxes, byBox: [...lines.values()], hidden });
  expect(boxes).toBeGreaterThan(0);
  test.fail(true, 'finding 11');
  expect(hidden).toEqual([]);
});
