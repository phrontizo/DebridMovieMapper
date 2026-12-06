// A screenshot of every page of both scenarios, in each project, in light and in dark, as
// target/ui-tests/shots/<project>/<light|dark>/<page>.png. On the two desktops the pages of the
// three tables that turn into blocks are also taken at a tablet's width and a small laptop's, as
// <page>-768.png and <page>-1024.png. On `chromium` and `iphone`, My watchlist is also taken in the
// rows view, as watchlist-rows.png. Each page that draws the notice of a change is also taken with
// one, as <page>-notice.png, and as the window showed it, as <page>-notice-window.png. They are
// compared with nothing: they are for people to look at.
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
  // The survey shows every list in the grid, the view a page opens in. My watchlist in the rows
  // view, as the admin of the same household, on one desktop and one phone (round 1 of task 9):
  // the choice is kept in this browser only, so nothing the other pages show changes.
  if (['chromium', 'iphone'].includes(testInfo.project.name)) {
    await context.clearCookies();
    await signIn(context, s, 'admin');
    await page.goto(at(s, '/ui/watchlist'));
    await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Rows' }).click();
    for (const list of await page.locator('.titles').all()) await expect(list).toHaveClass(/\brows\b/);
    await loadImages(page);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, 'watchlist-rows'), fullPage: true });
    }
    await theme(page, 'light');
  }
});

/** The card of the title whose name starts with `name`. */
const card = (page, name) =>
  page.locator('article.card').filter({ has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }) });

// Each page that draws the notice of a change, with one (findings 32 and 33), as <page>-notice.png:
// the library, My watchlist, the search page, a title's page and the users page, each after a
// change made with one of its own buttons, each in a household of its own. A change made from a card
// comes back to that card with the notice in it, when the page still draws the card, and to the top
// with the notice under the heading, when it does not (finding 42 of the follow-up): `library` and
// `watchlist-removed` show the second, `library-kept`, `library-rows-kept` (in the rows view),
// `library-short-kept` (on a window of 360 by 560), `watchlist` (after "Put back") and `search` the
// first. Each is also taken as the window shows it where the browser landed, as
// <page>-notice-window.png.
test('each page that draws a notice, with one, in light and in dark', async ({ page, context }, testInfo) => {
  test.setTimeout(240_000);
  const size = page.viewportSize();
  const keepSlowRivers = (h) => card(page, h.titles.under_way.name).getByRole('button', { name: 'Keep forever' }).click();
  for (const [name, path, press, how = {}] of [
    ['library', () => '/ui/library?show=leaving', (h) => card(page, h.titles.leaving.name).getByRole('button', { name: 'Add to my list' }).click()],
    ['library-kept', () => '/ui/library', keepSlowRivers],
    [
      'library-rows-kept',
      () => '/ui/library',
      async (h) => {
        await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Rows' }).click();
        await keepSlowRivers(h);
      },
    ],
    [
      'library-short-kept',
      () => '/ui/library',
      (h) => card(page, h.titles.not_found.name).getByRole('button', { name: 'Keep forever' }).click(),
      { size: { width: 360, height: 560 } },
    ],
    ['watchlist', () => '/ui/watchlist', () => page.locator('.left').getByRole('button', { name: 'Put back' }).first().click()],
    [
      'watchlist-removed',
      () => '/ui/watchlist',
      (h) => card(page, h.titles.ended.name).getByRole('button', { name: 'Remove' }).click(),
    ],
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
    await page.setViewportSize(how.size ?? size);
    await page.goto(at(h, path(h)));
    await press(h);
    await expect(page.getByRole('status')).toHaveCount(1);
    await page.waitForLoadState('load');
    await loadImages(page);
    // Both themes' windows first, as the browser landed, since a full-length screenshot can move the
    // page: on the android project it does, and a dark window taken after the light full length
    // showed somewhere else (the carry-over of task 10's last review).
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, `${name}-notice-window`) });
    }
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, `${name}-notice`), fullPage: true });
    }
    await theme(page, 'light');
  }
  await page.setViewportSize(size);
});
