// A screenshot of every page of both scenarios, in each project, in light and in dark, as
// target/ui-tests/shots/<project>/<light|dark>/<page>.png. They are compared with nothing: they are
// for people to look at.
import { test } from '@playwright/test';
import { shotPath } from '../lib/measure.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, loadImages, surveyEveryPage, theme } from '../lib/survey.js';

const s = scenario(test, 'household');

test('every page in light and in dark', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  await surveyEveryPage(page, context, s, async (name) => {
    await loadImages(page);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, name), fullPage: true });
    }
    await theme(page, 'light');
  });
});
