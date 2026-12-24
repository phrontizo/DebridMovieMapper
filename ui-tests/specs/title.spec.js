// A title's page fills its "What can be fetched" box from the fragment route, says so
// while the check runs and, when it fails, says that too and puts the link back (finding 7 of the
// audit, and the small fault the follow-up files under it), an admin's
// "Add to the list of" sits in one line with its button, and a poster whose address fails becomes
// the plain block with the title's name. Finding 7's specs keep what the line said and carried.
// An admin's page lists a title's releases on asking, with how each scored, and a pick says how far
// it has got; a member's page has none of it. A release of a kind on "Never" can be picked anyway,
// the list of an episode the search numbers differently says so, and a copy that lost its
// episodes is said once.
import { test, expect } from '@playwright/test';
import { sidewaysScroll } from '../lib/inpage.js';
import { keep, shotPath } from '../lib/measure.js';
import { BROKEN_POSTER } from '../lib/pages.js';
import { at, end, scenario, signIn, start } from '../lib/scenario.js';
import { theme } from '../lib/survey.js';

/** What the line of the availability box says and carries now. */
const lineState = (line) =>
  line.evaluate((p) => ({
    text: p.textContent.trim(),
    links: p.querySelectorAll('a').length,
    live: p.getAttribute('aria-live'),
    busy: p.getAttribute('aria-busy'),
  }));

const s = scenario(test, 'household');

/** The box of a title's page that says what can be fetched. */
const availableBox = (page) =>
  page.locator('section').filter({ has: page.getByRole('heading', { name: 'What can be fetched' }) });

test('finding 7: while the check runs the line says so, and the answer takes its place', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'member');
  let arrived;
  const first = new Promise((done) => {
    arrived = done;
  });
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  await page.route('**/availability', async (route) => {
    arrived();
    await released;
    await route.continue();
  });
  await page.goto(at(s, s.titles.waiting.path));
  await first;
  const line = availableBox(page).locator('.availability');
  await expect(line).toHaveText('Checking what can be fetched…');
  // The markup asks assistive technology to announce the line when it changes, and the busy mark
  // asks it to wait until the answer is in.
  await expect(line).toHaveAttribute('aria-live', 'polite');
  await expect(line).toHaveAttribute('aria-busy', 'true');
  await expect(availableBox(page).getByRole('link', { name: 'Check what can be fetched' })).toHaveCount(0);
  const checking = await lineState(line);
  release();
  await expect(line).toHaveText(/^Available now/);
  await expect(line).not.toHaveAttribute('aria-busy', /.*/);
  await expect(line).toHaveAttribute('aria-live', 'polite');
  await keep(testInfo, 'finding-7', { checking, answered: await lineState(line) });
});

// The small fault the follow-up files under finding 7: a check that failed said nothing. It now says
// so beside the link it puts back, in the words written where the line is drawn.
test('finding 7: a check that fails says so and puts the link back', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'member');
  const seen = {};
  // A request that never reaches the service, one the service answers with an error, one answered
  // with a redirect, as to sign-in once a session has ended, and one answered with something that
  // is not the fragment.
  const failures = {
    aborted: (route) => route.abort(),
    'answered 500': (route) => route.fulfill({ status: 500, body: '' }),
    // The session ends while the check is held, so the service itself answers with its redirect.
    redirected: async (route) => {
      await context.clearCookies();
      await route.continue();
    },
    'not the fragment': (route) =>
      route.fulfill({ status: 200, contentType: 'text/html', body: '<!DOCTYPE html><html><body><h1>Sign in</h1></body></html>' }),
  };
  for (const [name, fail] of Object.entries(failures)) {
    await signIn(context, s, 'member');
    let release;
    const released = new Promise((done) => {
      release = done;
    });
    await page.route('**/availability', async (route) => {
      await released;
      await fail(route);
    });
    await page.goto(at(s, s.titles.waiting.path));
    const line = availableBox(page).locator('.availability');
    await expect(line, name).toHaveText('Checking what can be fetched…');
    const checking = await lineState(line);
    release();
    const link = line.getByRole('link', { name: 'Check what can be fetched' });
    await expect(link, name).toBeVisible();
    await expect(link, name).toHaveAttribute('href', `${s.titles.waiting.path}?check=1`);
    await expect(line.getByText('DMM could not check. Try again.', { exact: true }), name).toBeVisible();
    await expect(line, name).toHaveText('DMM could not check. Try again. Check what can be fetched');
    await expect(line, name).not.toHaveAttribute('aria-busy', /.*/);
    seen[name] = { checking, after: await lineState(line) };
    await page.unroute('**/availability');
  }
  await keep(testInfo, 'finding-7-failures', seen);
  expect(Object.keys(seen)).toHaveLength(4);
});

test('the availability box is filled from the fragment route', async ({ page, context }) => {
  await signIn(context, s, 'member');
  const title = s.titles.waiting;
  const fragment = page.waitForResponse((r) => r.url().endsWith(`${title.path}/availability`));
  await page.goto(at(s, title.path));
  const answer = await fragment;
  expect(answer.status()).toBe(200);
  const sentence = (await answer.text()).match(/^<p class="availability">(.*)<\/p>$/)?.[1];
  expect(sentence).toBeTruthy();
  const box = page.locator('section').filter({
    has: page.getByRole('heading', { name: 'What can be fetched' }),
  });
  await expect(box.locator('.availability')).toHaveText(sentence);
  await expect(box.getByRole('link', { name: 'Check what can be fetched' })).toHaveCount(0);
});

test('on a desktop the select of the list to add to is as wide as its names, with its button beside it', async ({ page, context, isMobile }) => {
  test.skip(isMobile, 'a desktop width');
  await signIn(context, s, 'admin');
  await page.goto(at(s, s.titles.leaving.path));
  const form = page.locator('form.add-for');
  const [label, select, button] = await Promise.all(
    [form.locator('label'), form.getByLabel('Add to the list of'), form.getByRole('button', { name: 'Add' })].map((l) => l.boundingBox()),
  );
  const box = await page.locator('section.why').boundingBox();
  const overlaps = (a, b) => a.y < b.y + b.height && b.y < a.y + a.height;
  // One line: the label, the select and the button, in that order.
  expect(overlaps(label, select)).toBe(true);
  expect(overlaps(select, button)).toBe(true);
  expect(button.x).toBeGreaterThan(select.x + select.width);
  expect(Math.round(button.height)).toBe(Math.round(select.height));
  // The select is as wide as the longest name needs, not as wide as its box.
  expect(select.width).toBeLessThan(box.width / 2);
});

/**
 * Finding 50 of the follow-up: the rules of the search page's foot spaced a title's overview too,
 * 24 pixels below the row above it where its own margin of 1 em gave 16, with none below it. On a
 * title the library does not hold, with an overview and no trailer: the space from the row above
 * the overview's area, the lowest bottom of the page's parts that end above it, to the overview;
 * the space under the overview to the end of its area; and, where its area ends the title's block,
 * as on a phone, the space to "Who lists it", the overview's margin and the box's 1.5 rem.
 */
function overviewSpacing() {
  const box = (el) => el.getBoundingClientRect();
  const article = document.querySelector('article.title-page');
  const more = article.querySelector(':scope > .more');
  const overview = more.querySelector('.overview');
  const top = box(more).top;
  const above = Math.max(
    ...[...article.children].filter((el) => el !== more && box(el).height > 0 && box(el).bottom <= top + 0.5).map((el) => box(el).bottom),
  );
  const why = document.querySelector('section.why');
  return {
    em: parseFloat(getComputedStyle(overview).fontSize),
    rem: parseFloat(getComputedStyle(document.documentElement).fontSize),
    above: box(overview).top - above,
    below: box(more).bottom - box(overview).bottom,
    areaEndsBlock: Math.abs(box(article).bottom - box(more).bottom) < 0.5,
    toWhy: box(why).top - box(overview).bottom,
  };
}

test('finding 50 of the follow-up: a title\'s overview keeps its own margins, apart from the search page\'s foot', async ({ page, context, isMobile }, testInfo) => {
  await signIn(context, s, 'member');
  await page.goto(at(s, s.titles.waiting.path));
  await expect(page.locator('.title-page .overview')).toBeVisible();
  await expect(page.locator('.title-page .trailer')).toHaveCount(0);
  const spacing = await page.evaluate(overviewSpacing);
  await keep(testInfo, 'followup-50', spacing);
  expect(spacing.em).toBeGreaterThan(0);
  expect(spacing.above).toBeCloseTo(spacing.em, 0);
  expect(spacing.below).toBeCloseTo(spacing.em, 0);
  // On a phone the overview's area runs across the width under the poster and ends the block.
  if (isMobile) expect(spacing.areaEndsBlock).toBe(true);
  if (spacing.areaEndsBlock) expect(spacing.toWhy).toBeCloseTo(spacing.em + 1.5 * spacing.rem, 0);
});

test('a poster that fails to load becomes the block with the title', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const name = s.titles.broken_poster.name;
  const failed = page.waitForResponse((r) => r.url().endsWith(BROKEN_POSTER));

  await page.goto(at(s, s.titles.broken_poster.path));
  expect((await failed).status()).toBe(404);
  const poster = page.locator('.title-page .poster');
  await expect(poster).toHaveClass(/\bnoposter\b/);
  await expect(poster.locator('img')).toBeHidden();
  await expect(poster.locator('.fallback')).toBeVisible();
  await expect(poster.locator('.fallback')).toHaveText(name);

  // On a card the image loads lazily, so the card is brought into view first.
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }),
  });
  await card.scrollIntoViewIfNeeded();
  const cardPoster = card.locator('.poster');
  await expect(cardPoster).toHaveClass(/\bnoposter\b/);
  await expect(cardPoster.locator('.fallback')).toBeVisible();
  await expect(cardPoster.locator('.fallback')).toHaveText(name);
  await expect(cardPoster.locator('img')).toBeHidden();
});

// Rules 57 and 58 of the torrent-holds-files design. The household holds a set of three films DMM
// fetched for The Lighthouse Keeper, which James lists. The page of a film of the set that nobody
// lists says what its card says, that the set keeps it and with which film, says it again as a
// sentence under "Who lists it", and its copy's line says it is part of the set and came with that
// film.
test("a film a set keeps says why it stays, and its copy's line says how it came", async ({ page, context }) => {
  await signIn(context, s, 'member');
  const title = s.titles.in_a_set;
  const stays = 'In a set with The Lighthouse Keeper, so it stays';
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${title.name}\\b`) }),
  });
  await expect(card.locator('.reason')).toHaveText(stays);
  await expect(card.locator('.ribbon')).toHaveText('In a set');

  await page.goto(at(s, title.path));
  await expect(page.locator('.title-page .status')).toHaveText(stays);
  await expect(page.locator('.title-page .poster .ribbon')).toHaveText('In a set');
  await expect(page.locator('section.why li')).toHaveText([
    'It is on no list, but stays: it is part of a set with The Lighthouse Keeper, and leaves when the set does.',
  ]);
  const holds = page.locator('section').filter({ has: page.getByRole('heading', { name: 'What the library holds' }) });
  await expect(holds.getByRole('listitem')).toHaveText([
    'Film · 1080p BluRay · part of a set of 3 films · came with The Lighthouse Keeper',
  ]);
});

// Rules 13 to 15 of the watchlist-fetch-states design. The household holds the first season of
// Zodiac Coast, which Jo and James list, and a copy of S02E02 coming in; the episode monitor
// planned S02E01, which a search missed, and S02E03. Its card and its page say the same line, the
// missing episodes by state after the lists, under the ribbon of the first state, and the page
// draws both copies.
test("a show's page names the episodes it is missing, as its card does", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const title = s.titles.missing_episodes;
  const line =
    "On James's and Jo's lists, S02E01 not found yet, S02E02 being fetched, S02E03 waiting to be fetched. DMM keeps looking.";
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${title.name}\\b`) }),
  });
  await expect(card.locator('.reason')).toHaveText(line);
  await expect(card.locator('.ribbon')).toHaveText('Not found yet');

  await page.goto(at(s, title.path));
  await expect(page.locator('.title-page .status')).toHaveText(line);
  await expect(page.locator('.title-page .poster .ribbon')).toHaveText('Not found yet');
  const holds = page.locator('section').filter({ has: page.getByRole('heading', { name: 'What the library holds' }) });
  expect((await holds.getByRole('listitem').allTextContents()).sort()).toEqual([
    '1 episode, season 2 · 1080p BluRay · being fetched',
    '6 episodes, season 1 · 1080p BluRay · added directly',
  ]);
});

// Ruling 23 of the torrent-holds-files plan. The household holds a film added at the debrid
// service in one torrent with a second film whose names give no year, which DMM could not split.
// Nobody lists it and its delay ran out long ago. Its card and its page say it stays, the page
// says why under "Who lists it", the Leaving filter leaves it out, and its copy's line reads as
// that of any film added at the debrid service.
test('a film in a set DMM could not split says it stays, and why', async ({ page, context }) => {
  await signIn(context, s, 'member');
  const title = s.titles.unsplit_set;
  const stays = 'In a set DMM could not split, so it stays';
  const nameIs = page.getByRole('heading', { name: new RegExp(`^${title.name}\\b`) });
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({ has: nameIs });
  await expect(card.locator('.reason')).toHaveText(stays);
  await expect(card.locator('.ribbon')).toHaveText('In a set');
  await page.goto(at(s, '/ui/library?show=leaving'));
  await expect(page.locator('article.card').filter({ has: nameIs })).toHaveCount(0);

  await page.goto(at(s, title.path));
  await expect(page.locator('.title-page .status')).toHaveText(stays);
  await expect(page.locator('.title-page .poster .ribbon')).toHaveText('In a set');
  await expect(page.locator('section.why li')).toHaveText([
    'It is on no list, but stays: its copy is in a set whose other films DMM could not tell apart, and DMM never removes such a set.',
  ]);
  const holds = page.locator('section').filter({ has: page.getByRole('heading', { name: 'What the library holds' }) });
  await expect(holds.getByRole('listitem')).toHaveText(['Film · 1080p BluRay · added directly']);
});

// Rules 1 to 9 of the releases design. James lists Zwart Hall, which the library holds in one of
// the seven releases the search finds; one of the others failed a check, and the admin turned
// another away. Opening the page lists nothing; "Show the releases" lists them all, best
// first, with the copy the library holds marked, the one that failed a check and the one turned
// away saying so, and the camera recording and the two releases of a kind on "Never", 2160p and
// Dolby Vision only, greyed at the end, each with what dropped it. The camera recording has nothing
// to press; each of the other two offers "Pick anyway" with the sentence that says DMM replaces it,
// and "Never fetch this" (rule 32 of the points design). The page lands on the list, which sits at
// its end, so the press shows what it did.
test("an admin's page lists a film's releases on asking, with their marks, the filtered ones greyed", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const film = s.releases.film;
  await page.goto(at(s, film.path));
  await expect(page.locator('li.release')).toHaveCount(0);
  await page.getByRole('button', { name: 'Show the releases' }).click();
  await expect(page).toHaveURL(/[?&]releases=1/);
  await expect(page).toHaveURL(/#releases$/);
  await expect(page.locator('section#releases h2')).toBeInViewport();
  const lines = page.locator('li.release');
  await expect(lines).toHaveCount(7);
  await expect(page.locator('section.releases p.dim')).toHaveText('7 releases found, best first.');
  const line = (name) => lines.filter({ has: page.locator('p.name', { hasText: new RegExp(`^${name.replaceAll('.', '\\.')}$`) }) });
  await expect(line('Zwart.Hall.2015.1080p.BluRay.x264').locator('.mark')).toContainText(['In the library']);
  await expect(line('Zwart.Hall.2015.1080p.BluRay.x265.HDR').locator('.mark')).toHaveText([/^Failed a check on .+: its sound is not in the language set$/]);
  const turned = line('Zwart.Hall.2015.1080p.WEB.x264');
  await expect(turned.locator('.mark')).toHaveText([/^Never fetched since .+: Poor picture$/]);
  await expect(turned.getByRole('button')).toHaveText(['Allow again']);
  await expect(line('Zwart.Hall.2015.1080p.WEB-DL.x265').getByRole('button')).toHaveText(['Pick this release', 'Never fetch this']);
  // The filtered lines come last, greyed, each naming what dropped it; only those a setting alone
  // drops have buttons.
  const filtered = page.locator('li.release.filtered');
  await expect(filtered.locator('p.filter')).toHaveText(['A camera recording']);
  await expect(filtered.filter({ hasText: 'A camera recording' }).getByRole('button')).toHaveCount(0);
  const in2160p = line('Zwart.Hall.2015.2160p.REMUX.HEVC');
  await expect(in2160p.locator('.mark')).toHaveText(['Never fetched: 2160p']);
  await expect(in2160p.getByRole('button')).toHaveText(['Pick anyway', 'Never fetch this']);
  await expect(in2160p.locator('.actions .hint')).toHaveText('DMM replaces it when a release of a kind you allow turns up.');
  // The one of a ruled-out kind says which among its marks, and what it scored.
  const ruledOut = line('Zwart.Hall.2015.1080p.WEB-DL.DV.x265');
  await expect(ruledOut).toHaveClass(/filtered/);
  await expect(ruledOut.locator('.mark')).toHaveText(['Never fetched: Dolby Vision only']);
  await expect(ruledOut.getByRole('button')).toHaveText(['Pick anyway', 'Never fetch this']);
  await expect(ruledOut.locator('.actions .hint')).toHaveText('DMM replaces it when a release of a kind you allow turns up.');
  await ruledOut.getByText('How it scored').click();
  const noSound = ['Sound not stated', 'Channels not stated'];
  await expect(ruledOut.locator('dl dt')).toHaveText(['1080p', 'WEB', 'HEVC', 'Dolby Vision only (never)', ...noSound, 'Points']);
  await expect(lines.last()).toHaveClass(/filtered/);
  // How a line scored opens under it: the six kinds with their points, and the total.
  const held = line('Zwart.Hall.2015.1080p.BluRay.x264');
  await held.getByText('How it scored').click();
  await expect(held.locator('dl dt').first()).toBeVisible();
  await expect(held.locator('dl dt')).toHaveText(['1080p', 'BluRay', 'H.264', 'SDR (not stated)', ...noSound, 'Points']);
  await expect(held.locator('dl dd')).toHaveText(['+1,080', '+60', '+0', '+0', '+0', '+0', '1,140']);
  // The releases DMM never fetches for the film, under the list.
  const never = page.locator('section.turned-away');
  await expect(never.getByRole('heading')).toHaveText('Releases DMM never fetches for this title');
  await expect(never.getByRole('listitem')).toHaveCount(1);
});

// Rule 31 of the points design: "How it scored" opens from the keyboard under each release that has
// one, and its rows and sentences fit a window of 320 pixels, the longest name of a kind among them.
// The screenshots are for people to look at.
test('how each release scored opens from the keyboard and fits a window of 320 pixels', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  const size = page.viewportSize();
  for (const width of [320, size.width]) {
    await page.setViewportSize({ width, height: size.height });
    await page.goto(at(s, `${s.releases.film.path}?releases=1`));
    const opened = page.locator('details.scored');
    // All seven but the camera recording.
    await expect(opened).toHaveCount(6);
    for (const details of await opened.all()) {
      await details.locator('summary').focus();
      await page.keyboard.press('Enter');
      await expect(details).toHaveAttribute('open', '');
      await expect(details.locator('dd')).toHaveCount(7);
    }
    await expect(opened.first().locator('p')).toHaveText(['Ready now']);
    // The points stand in one column inside the window, beside names that may wrap.
    const placed = await opened.locator('dl').evaluateAll((lists) =>
      lists.map((list) => ({
        rights: [...list.querySelectorAll('dd')].map((dd) => Math.round(dd.getBoundingClientRect().right)),
        edge: list.closest('li').getBoundingClientRect().right,
      })),
    );
    for (const { rights, edge } of placed) {
      expect(new Set(rights).size, JSON.stringify(rights)).toBe(1);
      expect(rights[0]).toBeLessThanOrEqual(Math.ceil(edge));
    }
    expect((await page.evaluate(sidewaysScroll)).overflow).toBeLessThanOrEqual(0);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.locator('section#releases').screenshot({ path: shotPath(testInfo, scheme, `title-releases-scored-${width}`) });
    }
    await theme(page, 'light');
  }
  await page.setViewportSize(size);
});

// Rule 33 of the releases design: a member's page of the same film has no box of releases, even
// when its address asks for the list, and no release's name.
test("a member's page has no releases, even when its address asks for them", async ({ page, context }) => {
  await signIn(context, s, 'member');
  await page.goto(at(s, `${s.releases.film.path}?releases=1`));
  await expect(page.getByRole('heading', { level: 1 })).toContainText(s.releases.film.name);
  await expect(page.locator('section.releases')).toHaveCount(0);
  await expect(page.locator('section.turned-away')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Show the releases' })).toHaveCount(0);
  await expect(page.locator('body')).not.toContainText('Zwart.Hall');
});

// Decision 16 of the releases design: the list of an episode of Zwin Estuary says what each release
// holds, the pack of its first season counting the six episodes TMDB lists, and the release of
// several seasons says it cannot be picked and offers no pick.
test("an episode's list says what each release holds", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, s.releases.show.path));
  await expect(page.getByLabel('Season')).toHaveValue('1');
  await expect(page.getByLabel('Episode')).toHaveValue('1');
  await page.getByLabel('Episode').fill('2');
  await page.getByRole('button', { name: 'Show the releases' }).click();
  await expect(page).toHaveURL(/[?&]episode=2/);
  const facts = page.locator('li.release p.facts');
  await expect(facts).toHaveCount(3);
  const said = await facts.allTextContents();
  expect(said.some((t) => t.startsWith('This episode · 1080p'))).toBe(true);
  expect(said.some((t) => t.startsWith('Season 1, all 6 episodes · 1080p'))).toBe(true);
  const several = page.locator('li.release').filter({ hasText: 'Seasons 1 to 3' });
  await expect(several.locator('p.hint')).toHaveText('This release holds several seasons, so it cannot be picked.');
  await expect(several.getByRole('button')).toHaveText(['Never fetch this']);
});

// Rules 10 and 21 and decision 22 of the releases design: a pick leads back to the title, which
// says DMM fetches it and how far it has got; the household's Zwolle Point, whose pick is being
// fetched, says so on its copy's line, and the ribbon of each page reads "Fetching".
test("a pick leads back to the title, which says how far it has got", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, `${h.releases.film.path}?releases=1`));
  const line = page.locator('li.release').filter({ has: page.locator('p.name', { hasText: /^Zwart\.Hall\.2015\.1080p\.WEB-DL\.x265$/ }) });
  await line.getByRole('button', { name: 'Pick this release' }).click();
  await expect(page).toHaveURL(/[?&]did=picked/);
  await expect(page.getByRole('status')).toHaveText('DMM fetches the release you picked. This page says how far it has got.');
  const holds = page.locator('section.holds');
  await expect(holds.getByRole('listitem')).toContainText(['Picked: waiting to be fetched']);
  await expect(page.locator('.title-page .poster .ribbon')).toHaveText('Fetching');

  await page.goto(at(h, h.releases.picked.path));
  await expect(page.locator('section.holds').getByRole('listitem')).toContainText(['Film · 1080p BluRay · Picked: being fetched (42%)']);
  await expect(page.locator('.title-page .poster .ribbon')).toHaveText('Fetching');
  await end(h);
});

// Rule 32 of the points design: a release of a resolution on "Never" is picked from the keyboard.
// Its "Pick anyway" comes before its "Never fetch this" in the order Tab takes, Enter presses it,
// and the pick leads back to the title as a pick of an allowed release does.
test('a release of a resolution on Never is picked anyway from the keyboard', async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, `${h.releases.film.path}?releases=1`));
  const in2160p = page.locator('li.release.filtered').filter({ has: page.locator('p.name', { hasText: /^Zwart\.Hall\.2015\.2160p\.REMUX\.HEVC$/ }) });
  const anyway = in2160p.getByRole('button', { name: 'Pick anyway' });
  await in2160p.getByRole('button', { name: 'Never fetch this' }).focus();
  await page.keyboard.press('Shift+Tab');
  await expect(anyway).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL(/[?&]did=picked/);
  await expect(page.getByRole('status')).toHaveText('DMM fetches the release you picked. This page says how far it has got.');
  await expect(page.locator('section.holds').getByRole('listitem')).toContainText(['Picked: waiting to be fetched']);
  await end(h);
});

// Rule 22 of the episode numbering design: the search knows Zyrn Fjord's S01E05 as S02E02, and the
// list of that episode says so once, above the list.
test("an episode the search numbers differently says what the search knows it as", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const numbered = s.numbered;
  await page.goto(at(s, numbered.show.path));
  await page.getByLabel('Season').fill(String(numbered.season));
  await page.getByLabel('Episode').fill(String(numbered.episode));
  await page.getByRole('button', { name: 'Show the releases' }).click();
  await expect(page).toHaveURL(new RegExp(`[?&]episode=${numbered.episode}`));
  const said = page.locator('section.releases p.hint', { hasText: 'The search knows' });
  await expect(said).toHaveText(`The search knows this episode as ${numbered.search_knows}.`);
  await expect(said).toBeInViewport();
  const before = await said.evaluate((p) => Boolean(p.compareDocumentPosition(document.querySelector('ol.releases')) & Node.DOCUMENT_POSITION_FOLLOWING));
  expect(before).toBe(true);
});

// Rule 13 of the episode numbering design, at a phone's width: Zyrn Fjord's one copy lost its
// episodes. An admin's page of the show lists it by its line, a link to the copy's page, with the
// sentence that says so once under it, and the copy's page says so too, under the show it holds;
// neither page scrolls sideways. A member's page of the show says nothing of the copy, and draws no
// empty box of what the library holds.
test('a copy that lost its episodes is said once, at a phone\'s width', async ({ page, context }) => {
  const lost = 'None of the episodes in this copy is one TMDB lists, so they are not in the library. Correct it if you know which they are.';
  const line = 'Episodes not known · 1080p BluRay · added directly';
  await page.setViewportSize({ width: 320, height: 640 });
  await signIn(context, s, 'admin');
  await page.goto(at(s, s.numbered.show.path));
  const holds = page.locator('section.holds');
  await expect(holds.getByRole('listitem')).toHaveText([`${line}${lost}`]);
  await expect(holds.locator('li p.lost')).toHaveText(lost);
  await expect(page.getByText(lost)).toHaveCount(1);
  const link = holds.getByRole('link', { name: line });
  await expect(link).toHaveAttribute('href', s.numbered.copy);
  expect((await page.evaluate(sidewaysScroll)).overflow).toBe(0);
  await link.click();
  await expect(page).toHaveURL(at(s, s.numbered.copy));
  await expect(page.locator('section.held p.lost')).toHaveText(lost);
  await expect(page.getByText(lost)).toHaveCount(1);
  expect((await page.evaluate(sidewaysScroll)).overflow).toBe(0);

  await context.clearCookies();
  await signIn(context, s, 'member');
  await page.goto(at(s, s.numbered.show.path));
  await expect(page.getByRole('heading', { level: 1 })).toContainText(s.numbered.show.name);
  await expect(page.locator('body')).not.toContainText('None of the episodes');
  await expect(page.locator('a[href^="/ui/copy/"]')).toHaveCount(0);
  await expect(page.locator('section.holds')).toHaveCount(0);
});
