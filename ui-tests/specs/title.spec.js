// A title's page fills its "What can be fetched" box from the fragment route, says so
// while the check runs and, when it fails, says that too and puts the link back (finding 7 of the
// audit, and the small fault the follow-up files under it), an admin's
// "Add to the list of" sits in one line with its button, and a poster whose address fails becomes
// the plain block with the title's name. Finding 7's specs keep what the line said and carried.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { BROKEN_POSTER } from '../lib/pages.js';
import { at, scenario, signIn } from '../lib/scenario.js';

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
