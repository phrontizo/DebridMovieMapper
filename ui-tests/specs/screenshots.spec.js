// A screenshot of every page of both scenarios, in each project, in light and in dark, as
// target/ui-tests/shots/<project>/<light|dark>/<page>.png. On the two desktops the pages of the
// three tables that turn into blocks are also taken at a tablet's width and a small laptop's, as
// <page>-768.png and <page>-1024.png. They are compared with nothing: they are for people to look
// at.
import { test } from '@playwright/test';
import { shotPath } from '../lib/measure.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, loadImages, surveyEveryPage, theme } from '../lib/survey.js';

const s = scenario(test, 'household');

// The pages whose table is drawn as blocks up to a width, or could need to be.
const TABLES = ['users', 'users-jellyfin', 'finished', 'setup-library'];
const WIDTHS = [768, 1024];

test('every page in light and in dark', async ({ page, context, isMobile }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const size = page.viewportSize();
  await surveyEveryPage(page, context, s, async (name) => {
    await loadImages(page);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, name), fullPage: true });
      if (!isMobile && TABLES.includes(name)) {
        for (const width of WIDTHS) {
          await page.setViewportSize({ width, height: size.height });
          await page.screenshot({ path: shotPath(testInfo, scheme, `${name}-${width}`), fullPage: true });
        }
        await page.setViewportSize(size);
      }
    }
    await theme(page, 'light');
  });
});
