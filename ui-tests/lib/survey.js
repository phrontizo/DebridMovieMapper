// Every page of the scenarios, one after another in one tab: the sign-in page signed out, every
// page of the household as its admin, the page an unknown address answers, the three confirmation
// pages, the users page of the household with Jellyfin, the Settings page after a finished move,
// the three pages a member sees differently, the member's change of a title on her own list,
// every setup screen of a fresh setup scenario, and setup's library step while the first read of
// the library runs. The specs that measure the whole UI, the screenshots and the walk that presses
// every control use it.
import { householdPages, notFoundPage, signInPage } from './pages.js';
import { at, signIn, start } from './scenario.js';
import { SETUP_SCREENS, walkSetup } from './setup.js';

/**
 * How long a test that surveys every page may take. Axe in Firefox takes about two and a half
 * minutes for every page in both themes on an eight-core machine; a CI runner is slower.
 */
export const SURVEY_TIMEOUT = 600_000;

const stop = (name, scenario, who, show) => ({ name, scenario, who, show });

/** Show `path`, or the path `path(s)` gives in scenario `s`. */
const go = (path) => (page, s) => page.goto(at(s, typeof path === 'function' ? path(s) : path));

/**
 * On the Settings page: rule H.264 out and lower 1080p, which nearly every copy of the household is
 * of, and send the form, which the screen that asks to confirm answers.
 */
export async function askToChangeThePoints(page) {
  await page.getByRole('checkbox', { name: 'Never: H.264' }).check();
  await page.getByRole('textbox', { name: /^1080p/ }).fill('900');
  await page.getByRole('button', { name: 'Save points' }).click();
  await page.getByRole('heading', { level: 1, name: 'Change the points?' }).waitFor();
}

/**
 * The survey's stops, in the order it visits them. Each is a page: its name, the scenario it is in
 * (`household`, `household-jellyfin`, `household-moved`, `setup` or `setup-reading`), who is
 * signed in there (`admin`, `member`, or `null` for nobody), and `show(page, s, after)`, which
 * shows it in `page`, signed in as `who` in scenario `s`. `after` is the name of the stop the page
 * shows now, when that stop is the one before it in the same scenario, or `null` for a scenario
 * nothing has been shown in.
 *
 * Setup's library step during the first read asks the browser to load it again every five
 * seconds (a `Refresh` header). Its stop takes that page without the header, so it cannot load
 * again under a measurement or a press; the page is otherwise as the service sends it.
 */
export const STOPS = [
  stop(signInPage.name, 'household', null, go(signInPage.path)),
  ...[...householdPages, notFoundPage].map((p) => stop(p.name, 'household', 'admin', go(p.path))),
  // The three pages that ask to confirm, which only a link or a form reaches: removing the member,
  // moving the library to another account, and changing the points of kinds the library holds. None
  // changes anything until it is confirmed.
  stop('user-remove', 'household', 'admin', async (page, s) => {
    await page.goto(at(s, '/ui/users'));
    const member = page.locator('tr').filter({ has: page.locator('td', { hasText: new RegExp(`^${s.users.member.name}$`) }) });
    await member.getByRole('link', { name: 'Remove' }).click();
    await page.getByRole('heading', { level: 1, name: `Remove ${s.users.member.name}` }).waitFor();
  }),
  stop('settings-move', 'household', 'admin', async (page, s) => {
    await page.goto(at(s, '/ui/settings'));
    await page.getByLabel('API token').fill(s.another_account_token);
    // The stored release search address can hold the old token, so a new token needs it cleared.
    await page.getByLabel('Clear the release search address').check();
    await page.getByRole('button', { name: 'Save debrid service and release search' }).click();
    await page.getByRole('heading', { level: 1, name: 'Move the library to another account?' }).waitFor();
  }),
  stop('settings-points', 'household', 'admin', async (page, s) => {
    await page.goto(at(s, '/ui/settings'));
    await askToChangeThePoints(page);
  }),
  // The users page draws its Jellyfin column, its link forms, "Clear password" and the Jellyfin
  // account of a new user only with Jellyfin.
  stop('users-jellyfin', 'household-jellyfin', 'admin', go('/ui/users')),
  // The Settings page draws the line of a finished move, with its "Dismiss", only after a move.
  stop('settings-moved', 'household-moved', 'admin', go('/ui/settings')),
  stop('watchlist-member', 'household', 'member', go('/ui/watchlist')),
  // A member's library, whose unmatched item's name is plain words: an admin's leads to the
  // item's copy's page.
  stop('library-member', 'household', 'member', go('/ui/library')),
  stop('title-listed-member', 'household', 'member', go((s) => s.titles.listed.path)),
  // A title on the member's own list that she has started, which she may say is something else:
  // her show's page with its two links, the episodes of it she started, and the screen that
  // confirms her film is Harbour Master.
  stop('title-correctable-member', 'household', 'member', go((s) => s.own_changes.show.path)),
  stop('title-started-member', 'household', 'member', go((s) => `${s.own_changes.show.path}/started`)),
  stop('title-change-confirm-member', 'household', 'member', go((s) => `${s.own_changes.film.path}/change?to=m.301`)),
  // Each setup screen is walked to from the first, or from the screen before it.
  ...SETUP_SCREENS.map(([name]) =>
    stop(name, 'setup', null, (page, s, after) => walkSetup(page, s, async () => {}, name, after)),
  ),
  stop('setup-reading', 'setup-reading', null, async (page, s) => {
    const address = at(s, '/ui/setup');
    await page.route(address, async (route) => {
      const response = await route.fetch();
      const headers = { ...response.headers() };
      delete headers.refresh;
      await route.fulfill({ response, headers });
    });
    await page.goto(address);
    await page.unroute(address);
  }),
];

/**
 * Sign `who` in to `context` in scenario `s`, or nobody: every scenario's cookie is for 127.0.0.1,
 * so the cookies of the one before go first.
 */
export async function signedIn(context, s, who) {
  await context.clearCookies();
  if (who) await signIn(context, s, who);
}

/**
 * Load every page of [`STOPS`] in `page`, call `visit(name)` on each, and return the names, in
 * order. The household's stops are all in `household`; each other scenario is started fresh the
 * first time the survey comes to it, and its stops follow one another in it.
 */
export async function surveyEveryPage(page, context, household, visit) {
  const visited = [];
  const started = { household };
  let here = null;
  for (const next of STOPS) {
    started[next.scenario] ??= await start(next.scenario);
    const s = started[next.scenario];
    const same = here?.scenario === next.scenario;
    if (!same || here.who !== next.who) await signedIn(context, s, next.who);
    await next.show(page, s, same ? here.name : null);
    visited.push(next.name);
    await visit(next.name);
    here = next;
  }
  return visited;
}

/**
 * In the page: ask for every image of it, a lazy one too, and resolve, with nothing, once each has
 * loaded or failed. In every engine of the suite a lazy image the page has not asked for yet is not
 * `complete`, and is still not right after its `loading` is set to `eager`, so it is waited for
 * (task 11b of the follow-up). Each caller gives up on the wait in its own way.
 */
export async function askForEveryImage() {
  const images = [...document.images];
  for (const image of images) image.loading = 'eager';
  const settled = (image) =>
    new Promise((done) => {
      image.addEventListener('load', done, { once: true });
      image.addEventListener('error', done, { once: true });
      if (image.complete) done();
    });
  await Promise.all(images.filter((image) => !image.complete).map(settled));
}

/**
 * The images the page loads lazily, loaded now, so a measurement or a screenshot sees them. The
 * wait gives up after five seconds and says nothing: a survey measures the page as it stands, a
 * poster's box has its size before the poster has loaded, and a poster that never loads fails
 * `pages.spec.js`, which waits for the network to go quiet and watches every request.
 */
export async function loadImages(page) {
  const waited = page.evaluate(askForEveryImage);
  // A failure after the five seconds is no one's to answer.
  waited.catch(() => {});
  let limit;
  try {
    await Promise.race([waited, new Promise((done) => (limit = setTimeout(done, 5000)))]);
  } finally {
    clearTimeout(limit);
  }
}

/** Show `page` in the light or the dark theme, as the device's setting would. */
export async function theme(page, scheme) {
  await page.emulateMedia({ colorScheme: scheme });
}
