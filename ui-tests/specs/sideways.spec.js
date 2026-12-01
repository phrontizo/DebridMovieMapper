// Finding 11 of the audit: at 320 and at 360 pixels wide, no page scrolls sideways. A table in a
// box that scrolls on its own does not move the page, so it does not count; such boxes are kept
// in the measurements all the same, since what they hide is the rest of the finding. Expected to
// fail until the task that mends it removes the mark.
import { test, expect } from '@playwright/test';
import { sidewaysScroll } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';

const s = scenario(test, 'household');

test.fail('finding 11: at 320 and 360 pixels wide no page scrolls sideways', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  const wide = [];
  const boxes = [];
  await surveyEveryPage(page, context, s, async (name) => {
    for (const width of [320, 360]) {
      await page.setViewportSize({ width, height: size.height });
      const measured = await page.evaluate(sidewaysScroll);
      if (measured.overflow > 0) wide.push({ page: name, width, by: measured.overflow, past: measured.past });
      for (const box of measured.scrollers) boxes.push({ page: name, width, ...box });
    }
    await page.setViewportSize(size);
  });
  await keep(testInfo, 'finding-11', { pages: wide, scrollingBoxes: boxes });
  expect(wide).toEqual([]);
});
