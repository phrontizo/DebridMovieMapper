// Every page of both scenarios, one after another in one tab: the sign-in page signed out, every
// page of the household as its admin, the page an unknown address answers, then every setup
// screen of a fresh setup scenario. The specs that measure the whole UI and the screenshots use it.
import { householdPages, notFoundPage, signInPage } from './pages.js';
import { at, signIn, start } from './scenario.js';
import { walkSetup } from './setup.js';

/**
 * How long a test that surveys every page may take. Axe in Firefox takes about two and a half
 * minutes for every page in both themes on an eight-core machine; a CI runner is slower.
 */
export const SURVEY_TIMEOUT = 600_000;

/**
 * Load every page of `household` and of a fresh setup scenario in `page`, and call `visit(name)`
 * on each: the pages as the admin sees them, then the two a member sees differently, their
 * watchlist and a title's page with no admin's controls.
 */
export async function surveyEveryPage(page, context, household, visit) {
  await context.clearCookies();
  await page.goto(at(household, signInPage.path(household)));
  await visit(signInPage.name);
  await signIn(context, household, 'admin');
  for (const p of [...householdPages, notFoundPage]) {
    await page.goto(at(household, p.path(household)));
    await visit(p.name);
  }
  await context.clearCookies();
  await signIn(context, household, 'member');
  for (const [name, path] of [
    ['watchlist-member', '/ui/watchlist'],
    ['title-listed-member', household.titles.listed.path],
  ]) {
    await page.goto(at(household, path));
    await visit(name);
  }
  await walkSetup(page, await start('setup'), visit);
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
