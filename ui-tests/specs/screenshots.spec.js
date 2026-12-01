// A screenshot of every page of both scenarios, in each project, in light and in dark, as
// target/ui-tests/shots/<project>/<light|dark>/<page>.png. On the two desktops the pages of the
// three tables that turn into blocks are also taken at a tablet's width and a small laptop's, as
// <page>-768.png and <page>-1024.png. Each page that draws the notice of a change is also taken with
// one, as <page>-notice.png. They are compared with nothing: they are for people to look at.
import { test, expect } from '@playwright/test';
import { shotPath } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';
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

/** The card of the title whose name starts with `name`. */
const card = (page, name) =>
  page.locator('article.card').filter({ has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }) });

// Each page that draws the notice of a change, with one (findings 32 and 33), as <page>-notice.png:
// the library, My watchlist, the search page, a title's page and the users page, each after a
// change made with one of its own buttons, each in a household of its own.
test('each page that draws a notice, with one, in light and in dark', async ({ page, context }, testInfo) => {
  test.setTimeout(120_000);
  for (const [name, path, press] of [
    ['library', () => '/ui/library?show=leaving', (h) => card(page, h.titles.leaving.name).getByRole('button', { name: 'Add to my list' }).click()],
    ['watchlist', () => '/ui/watchlist', () => page.locator('.left').getByRole('button', { name: 'Put back' }).first().click()],
    [
      'search',
      (h) => `/ui/search?q=${h.searches.several}`,
      (h) => card(page, h.titles.search_only.name).getByRole('button', { name: 'Add to my list' }).click(),
    ],
    ['title-listed', (h) => h.titles.listed.path, () => page.locator('.why li').first().getByRole('button', { name: 'Keep forever' }).click()],
    [
      'users',
      () => '/ui/users',
      async (h) => {
        const role = page.getByLabel(`Role of ${h.users.member.name}`);
        await role.selectOption('admin');
        await page.locator('tr').filter({ has: role }).getByRole('button', { name: 'Change' }).click();
      },
    ],
  ]) {
    const h = await start('household');
    await context.clearCookies();
    await signIn(context, h, 'admin');
    await page.goto(at(h, path(h)));
    await press(h);
    await expect(page.getByRole('status')).toHaveCount(1);
    await loadImages(page);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, `${name}-notice`), fullPage: true });
    }
    await theme(page, 'light');
  }
});
