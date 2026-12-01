// Every page of the scenarios, one after another in one tab: the sign-in page signed out, every
// page of the household as its admin, the page an unknown address answers, the two confirmation
// pages, the users page of the household with Jellyfin, the two pages a member sees differently,
// every setup screen of a fresh setup scenario, and setup's library step while the first read of
// the library runs. The specs that measure the whole UI and the screenshots use it.
import { householdPages, notFoundPage, signInPage } from './pages.js';
import { at, signIn, start } from './scenario.js';
import { walkSetup } from './setup.js';

/**
 * How long a test that surveys every page may take. Axe in Firefox takes about two and a half
 * minutes for every page in both themes on an eight-core machine; a CI runner is slower.
 */
export const SURVEY_TIMEOUT = 600_000;

/**
 * Load every page in `page`, call `visit(name)` on each, and return the names, in order: the
 * household's pages as the admin sees them, the page that confirms removing the member and the one
 * that confirms a move to another account, the users page of a fresh household with Jellyfin, as
 * its admin sees it, then the two a member sees differently, their watchlist and a title's page
 * with no admin's controls, then setup's screens.
 *
 * Setup's library step during the first read asks the browser to load it again every five
 * seconds (a `Refresh` header). The survey takes that page without the header, so it cannot load
 * again under a measurement; the page is otherwise as the service sends it.
 */
export async function surveyEveryPage(page, context, household, visit) {
  const visited = [];
  const shown = async (name) => {
    visited.push(name);
    await visit(name);
  };
  await context.clearCookies();
  await page.goto(at(household, signInPage.path(household)));
  await shown(signInPage.name);
  await signIn(context, household, 'admin');
  for (const p of [...householdPages, notFoundPage]) {
    await page.goto(at(household, p.path(household)));
    await shown(p.name);
  }
  // The two pages that ask to confirm, which only a link or a form reaches: removing the member,
  // and moving the library to another account. Neither changes anything until it is confirmed.
  await page.goto(at(household, '/ui/users'));
  const member = page.locator('tr').filter({ has: page.locator('td', { hasText: new RegExp(`^${household.users.member.name}$`) }) });
  await member.getByRole('link', { name: 'Remove' }).click();
  await page.getByRole('heading', { level: 1, name: `Remove ${household.users.member.name}` }).waitFor();
  await shown('user-remove');
  await page.goto(at(household, '/ui/settings'));
  await page.getByLabel('API token').fill(household.another_account_token);
  // The stored release search address can hold the old token, so a new token needs it cleared.
  await page.getByLabel('Clear the release search address').check();
  await page.getByRole('button', { name: 'Save debrid service and release search' }).click();
  await page.getByRole('heading', { level: 1, name: 'Move the library to another account?' }).waitFor();
  await shown('settings-move');
  // The users page draws its Jellyfin column, its link forms, "Clear password" and the Jellyfin
  // account of a new user only with Jellyfin. Every scenario's cookie is for 127.0.0.1, so the
  // household's member signs in again after it.
  const withJellyfin = await start('household-jellyfin');
  await context.clearCookies();
  await signIn(context, withJellyfin, 'admin');
  await page.goto(at(withJellyfin, '/ui/users'));
  await shown('users-jellyfin');
  await context.clearCookies();
  await signIn(context, household, 'member');
  for (const [name, path] of [
    ['watchlist-member', '/ui/watchlist'],
    ['title-listed-member', household.titles.listed.path],
  ]) {
    await page.goto(at(household, path));
    await shown(name);
  }
  await walkSetup(page, await start('setup'), shown);

  const reading = await start('setup-reading');
  const address = at(reading, '/ui/setup');
  await page.route(address, async (route) => {
    const response = await route.fetch();
    const headers = { ...response.headers() };
    delete headers.refresh;
    await route.fulfill({ response, headers });
  });
  await page.goto(address);
  await shown('setup-reading');
  await page.unroute(address);
  return visited;
}

/** The images the page loads lazily, loaded now, so a measurement or a screenshot sees them. */
export async function loadImages(page) {
  await page.evaluate(async () => {
    const images = [...document.images];
    for (const image of images) image.loading = 'eager';
    const settled = (image) =>
      new Promise((done) => {
        image.addEventListener('load', done, { once: true });
        image.addEventListener('error', done, { once: true });
      });
    const waits = images.filter((image) => !image.complete).map(settled);
    await Promise.race([Promise.all(waits), new Promise((done) => setTimeout(done, 5000))]);
  });
}

/** Show `page` in the light or the dark theme, as the device's setting would. */
export async function theme(page, scheme) {
  await page.emulateMedia({ colorScheme: scheme });
}
