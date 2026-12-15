// The Search page and a change's search for the right title search as the person types: once the
// box has rested for 400 ms with two characters or more, app.js asks for the address a press of
// Search would load and draws the answer's results in place of the page's own, with no press and
// no new history entry. The specs hold, fail or let through the page's own requests with
// `page.route` where a test needs an answer to come late or not at all.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn, start } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** What the Search page says when nothing matches a query with no year. */
const NO_MATCH = 'Nothing matches that. Check the spelling, or try the title in its original language.';

/** Longer than the 400 ms a search waits for the typing to stop, so a search that was to come has come. */
const QUIET = 1_000;

const box = (page) => page.locator('form[data-live] input[type="search"]');
const button = (page) => page.locator('form[data-live] button');
const cards = (page) => page.locator('#results .titles .card');

/** The searches the page's script asks for, as `URL`s, from now on. */
function searchesAsked(page) {
  const asked = [];
  page.on('request', (r) => {
    if (r.resourceType() === 'fetch') asked.push(new URL(r.url()));
  });
  return asked;
}

/**
 * Hold every search the page's script asks for until it is let go; a page's own load goes through.
 * Returns the held requests, each with its URL and a `release` that lets it go on, `fail` that
 * fails it, and `arrived`, a promise of the next one held.
 */
async function holdSearches(page) {
  const held = [];
  let next;
  const arrival = () => new Promise((done) => (next = done));
  held.arrived = arrival();
  await page.route(
    (url) => url.pathname === '/ui/search' || url.pathname.endsWith('/change'),
    (route) => {
      if (route.request().resourceType() !== 'fetch') return route.continue();
      const one = {
        url: new URL(route.request().url()),
        // A search the page has stopped meanwhile can no longer be let go, and nothing waits for it.
        release: () => route.continue().catch(() => {}),
        fail: () => route.abort().catch(() => {}),
      };
      held.push(one);
      const done = next;
      held.arrived = arrival();
      done(one);
    },
  );
  return held;
}

/** How the search form's button and the form stand now. */
const looks = (page) =>
  page.locator('form[data-live]').evaluate((form) => {
    const b = form.querySelector('button');
    return {
      words: b.textContent.trim(),
      busy: form.getAttribute('aria-busy'),
      sizes: b.style.minWidth + b.style.minHeight,
    };
  });

/** Type `words` in the search box as a person does, a key at a time. */
async function type(page, words) {
  await box(page).focus();
  await box(page).pressSequentially(words);
}

test.beforeEach(async ({ context }) => {
  await signIn(context, s, 'admin');
});

test('typing a search, without a press, draws its cards and puts its address in place of the page\'s, the box as it was', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  const asked = searchesAsked(page);
  const length = await page.evaluate(() => history.length);
  // A mark the page loses if it is loaded again.
  await page.evaluate(() => (window.dmmSamePage = true));
  await type(page, s.searches.several);
  await expect(page.getByRole('heading', { name: /^The Quiet Harbour\b/ })).toBeVisible();
  for (const name of ['Harbour Master', 'Harbour Lights', 'A Harbour in Winter']) {
    await expect(page.getByRole('heading', { name: new RegExp(`^${name}\\b`) })).toBeVisible();
  }
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  expect(await page.evaluate(() => history.length)).toBe(length);
  expect(await page.evaluate(() => window.dmmSamePage)).toBe(true);
  // One search, once the typing stopped.
  expect(asked.map((u) => u.search)).toEqual([`?q=${s.searches.several}`]);
  await expect(box(page)).toHaveValue(s.searches.several);
  await expect(box(page)).toBeFocused();
  const caret = await box(page).evaluate((el) => [el.selectionStart, el.selectionEnd, el.value.length]);
  expect(caret).toEqual([s.searches.several.length, s.searches.several.length, s.searches.several.length]);
  // The view switch of the cards drawn works, as on a page loaded.
  await expect(page.getByRole('button', { name: 'Rows' })).toBeVisible();
  await page.getByRole('button', { name: 'Rows' }).click();
  await expect(page.locator('#results .titles')).toHaveClass(/\brows\b/);
});

test('one character asks nothing, and words equal to those whose results are shown ask nothing again', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  const asked = searchesAsked(page);
  await type(page, s.searches.several.slice(0, 1));
  await page.waitForTimeout(QUIET);
  expect(asked).toEqual([]);
  await box(page).pressSequentially(s.searches.several.slice(1));
  await expect(cards(page).first()).toBeVisible();
  expect(asked).toHaveLength(1);
  // A space at the end, then the same words typed again, ask nothing.
  await box(page).press('End');
  await box(page).pressSequentially(' ');
  await page.waitForTimeout(QUIET);
  await box(page).press('Backspace');
  await box(page).press('Backspace');
  await box(page).pressSequentially(s.searches.several.slice(-1));
  await page.waitForTimeout(QUIET);
  expect(asked).toHaveLength(1);
});

test('an answer held while newer words are typed and drawn does not replace the newer list when it comes', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  const held = await holdSearches(page);
  let arrived = held.arrived;
  await type(page, s.searches.none);
  const old = await arrived;
  expect(old.url.searchParams.get('q')).toBe(s.searches.none);
  arrived = held.arrived;
  await box(page).fill(s.searches.several);
  const newer = await arrived;
  expect(newer.url.searchParams.get('q')).toBe(s.searches.several);
  await newer.release();
  await expect(cards(page).first()).toBeVisible();
  const count = await cards(page).count();
  await old.release();
  await page.waitForTimeout(QUIET);
  await expect(cards(page)).toHaveCount(count);
  await expect(page.locator('#results')).not.toContainText(NO_MATCH);
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  expect(await looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
});

test('while a search is on its way the button says it is searching and the form is busy, and both are at rest after the answer and after a failure', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  const held = await holdSearches(page);
  let arrived = held.arrived;
  await type(page, s.searches.several);
  const first = await arrived;
  const waiting = await looks(page);
  expect(waiting.words).toBe('Searching…');
  expect(waiting.busy).toBe('true');
  expect(waiting.sizes).not.toBe('');
  await first.release();
  await expect(cards(page).first()).toBeVisible();
  expect(await looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
  const count = await cards(page).count();

  arrived = held.arrived;
  await box(page).fill(s.searches.none);
  const failing = await arrived;
  expect((await looks(page)).words).toBe('Searching…');
  await failing.fail();
  await expect.poll(() => looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
  // The list and the address are as they were.
  await expect(cards(page)).toHaveCount(count);
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
});

// A results region the service never draws, so a page that shows its words drew an answer the
// script should have refused.
const FOREIGN = '<div id="results" data-said="9 results."><p>Not the service\'s answer</p></div>';
for (const [what, answer] of [
  ['a status other than 200', { status: 500, contentType: 'text/html; charset=utf-8', body: `<!DOCTYPE html><html><body>${FOREIGN}</body></html>` }],
  ['a type other than HTML', { status: 200, contentType: 'application/json', body: `<!DOCTYPE html><html><body>${FOREIGN}</body></html>` }],
  ['a page with no results region', { status: 200, contentType: 'text/html; charset=utf-8', body: '<!DOCTYPE html><html><body><main><h1>Search</h1><p>Not the service\'s answer</p></main></body></html>' }],
]) {
  test(`an answer with ${what} is not drawn: the list stays as it was and the button is at rest`, async ({ page }) => {
    await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
    await expect(cards(page).first()).toBeVisible();
    const count = await cards(page).count();
    let answered;
    const asked = new Promise((done) => (answered = done));
    await page.route(
      (url) => url.pathname === '/ui/search',
      async (route) => {
        if (route.request().resourceType() !== 'fetch') return route.continue();
        await route.fulfill(answer);
        answered();
      },
    );
    await box(page).fill(s.searches.none);
    await asked;
    await expect.poll(() => looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
    await expect(cards(page)).toHaveCount(count);
    await expect(page.getByText('Not the service\'s answer')).toHaveCount(0);
    await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
    await expect(page.locator('#results-said')).toHaveText('');
  });
}

/** A search form at rest: Search's own words, no busy mark and no size of the script's. */
const REST = { words: 'Search', busy: null, sizes: '' };

test('an answer that redirects is not drawn, even to a search that has results: the list stays as it was and the button is at rest', async ({ page, browserName }) => {
  test.skip(browserName === 'webkit', 'Playwright cannot answer a request with a redirect in WebKit ("Cannot fulfill with redirect status").');
  await page.goto(at(s, `/ui/search?q=${s.searches.none}`));
  await expect(page.locator('#results p.dim')).toHaveText(NO_MATCH);
  let answered;
  const asked = new Promise((done) => (answered = done));
  let first = true;
  await page.route(
    (url) => url.pathname === '/ui/search',
    async (route) => {
      if (route.request().resourceType() !== 'fetch' || !first) return route.continue();
      first = false;
      await route.fulfill({ status: 303, headers: { location: `/ui/search?q=${s.searches.several}` } });
      answered();
    },
  );
  await box(page).fill(s.searches.several);
  await asked;
  await expect.poll(() => looks(page)).toEqual(REST);
  await page.waitForTimeout(QUIET);
  await expect(cards(page)).toHaveCount(0);
  await expect(page.locator('#results p.dim')).toHaveText(NO_MATCH);
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.none}`));
});

test('an answer that holds other markup beside its results region puts only the region in the page', async ({ page }) => {
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(cards(page).first()).toBeVisible();
  await page.route(
    (url) => url.pathname === '/ui/search',
    (route) => {
      if (route.request().resourceType() !== 'fetch') return route.continue();
      return route.fulfill({
        status: 200,
        contentType: 'text/html; charset=utf-8',
        body:
          '<!DOCTYPE html><html><body><main><h1>Search</h1><p class="notice">A notice beside the region</p>' +
          '<ul class="titles"><li>A second list</li></ul><script>window.dmmRan = true;</script>' +
          '<div id="results" data-said="1 result."><p class="dim">Only the region</p></div></main></body></html>',
      });
    },
  );
  await box(page).fill(s.searches.none);
  await expect(page.locator('#results')).toHaveText('Only the region');
  await expect(page.locator('#results-said')).toHaveText('1 result.');
  await expect(page.getByText('A notice beside the region')).toHaveCount(0);
  await expect(page.getByText('A second list')).toHaveCount(0);
  await expect(page.locator('main script')).toHaveCount(0);
  expect(await page.evaluate(() => window.dmmRan ?? null)).toBe(null);
  await expect(page.locator('h1')).toHaveCount(1);
});

for (const press of ['a card\'s add', 'a card\'s link']) {
  test(`${press} pressed while a search is on its way stops the search: its answer is never drawn while the next page loads`, async ({ page }) => {
    await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
    await expect(cards(page).first()).toBeVisible();
    const count = await cards(page).count();
    const held = await holdSearches(page);
    // The page cancels the press's navigation once the script has seen the press, so that it
    // stays to be read when the answer comes, as it would while the next page loads.
    await page.evaluate((kind) => window.addEventListener(kind, (event) => event.preventDefault()), press === 'a card\'s add' ? 'submit' : 'click');
    const arrived = held.arrived;
    await box(page).fill(s.searches.none);
    const on = await arrived;
    if (press === 'a card\'s add') await page.getByRole('button', { name: 'Add to my list' }).first().click();
    else await cards(page).first().getByRole('link').first().click();
    await on.release();
    await page.waitForTimeout(QUIET);
    await expect(cards(page)).toHaveCount(count);
    await expect(page.locator('#results')).not.toContainText(NO_MATCH);
    await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
    expect(await looks(page)).toEqual(REST);
  });
}

test('a search with no answer after a minute is stopped, and its button is at rest, as a press\'s is', async ({ page }) => {
  await page.clock.install();
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(cards(page).first()).toBeVisible();
  const count = await cards(page).count();
  const held = await holdSearches(page);
  const arrived = held.arrived;
  await box(page).fill(s.searches.none);
  await page.clock.runFor(500);
  const on = await arrived;
  expect((await looks(page)).words).toBe('Searching…');
  await page.clock.runFor(59_000);
  expect((await looks(page)).words).toBe('Searching…');
  await page.clock.runFor(1_500);
  await expect.poll(() => looks(page)).toEqual(REST);
  // The search was stopped: let go now, its answer is never drawn.
  await on.release();
  await page.waitForTimeout(QUIET);
  await expect(cards(page)).toHaveCount(count);
  await expect(page.locator('#results')).not.toContainText(NO_MATCH);
});

test('an answer drawn while focus is in the old results puts focus back in the box, the caret at the end', async ({ page }) => {
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(cards(page).first()).toBeVisible();
  const held = await holdSearches(page);
  const arrived = held.arrived;
  await box(page).fill(s.searches.none);
  const on = await arrived;
  const link = cards(page).first().getByRole('link').first();
  await link.focus();
  await expect(link).toBeFocused();
  await on.release();
  await expect(page.locator('#results p.dim')).toHaveText(NO_MATCH);
  await expect(box(page)).toBeFocused();
  const caret = await box(page).evaluate((el) => [el.selectionStart, el.selectionEnd, el.value.length]);
  expect(caret).toEqual([s.searches.none.length, s.searches.none.length, s.searches.none.length]);
});

test('words in the box at load that its results do not show, as a browser puts typed words back, are searched once', async ({ page }) => {
  // The nearest to a browser putting typed words back: the box's value is set once the page is
  // parsed, before the deferred script runs.
  await page.addInitScript((words) => {
    document.addEventListener('readystatechange', () => {
      if (document.readyState !== 'interactive') return;
      const b = document.querySelector('form[data-live] input[type="search"]');
      if (b) b.value = words;
    });
  }, s.searches.several);
  const asked = searchesAsked(page);
  await page.goto(at(s, '/ui/search'));
  await expect(box(page)).toHaveValue(s.searches.several);
  await expect(cards(page).first()).toBeVisible();
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  await page.waitForTimeout(QUIET);
  expect(asked.map((u) => u.searchParams.get('q'))).toEqual([s.searches.several]);
});

test('words in the box of a page back from the browser\'s cache that its results do not show are searched once', async ({ page }) => {
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(cards(page).first()).toBeVisible();
  const asked = searchesAsked(page);
  // Words in the box with no `input`, then the page brought back.
  await box(page).evaluate((el, words) => (el.value = words), s.searches.none);
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })));
  await expect(page.locator('#results p.dim')).toHaveText(NO_MATCH);
  await page.waitForTimeout(QUIET);
  expect(asked.map((u) => u.searchParams.get('q'))).toEqual([s.searches.none]);
});

for (const [device, size] of [
  ['a phone', { width: 360, height: 740 }],
  ['a desktop', { width: 1280, height: 800 }],
]) {
  test(`on ${device} the box keeps its width while a search waits, typed or pressed, with the stylesheet slow to come`, async ({ page }) => {
    await page.setViewportSize(size);
    // WebKit can run the deferred script before the stylesheet applies; a stylesheet held back
    // a moment makes that sure, so a width measured without the stylesheet shows here.
    await page.route('**/ui/static/app.css*', async (route) => {
      await new Promise((done) => setTimeout(done, 500));
      await route.continue();
    });
    await page.goto(at(s, '/ui/search'));
    const width = () => box(page).evaluate((el) => el.getBoundingClientRect().width);
    const rest = await width();
    const held = await holdSearches(page);
    const arrived = held.arrived;
    await type(page, s.searches.several);
    const on = await arrived;
    expect((await looks(page)).words).toBe('Searching…');
    expect(await width()).toBeCloseTo(rest, 1);
    await on.release();
    await expect(cards(page).first()).toBeVisible();
    await expect.poll(() => looks(page)).toEqual(REST);
    expect(await width()).toBeCloseTo(rest, 1);

    // Pressed, with the navigation cancelled once the script has seen the press, so that the
    // page stays waiting to be measured.
    await page.evaluate(() => window.addEventListener('submit', (event) => event.preventDefault()));
    await button(page).click();
    expect((await looks(page)).words).toBe('Searching…');
    expect(await width()).toBeCloseTo(rest, 1);
  });
}

test('emptying the box empties the results and takes the query out of the address', async ({ page }) => {
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(cards(page).first()).toBeVisible();
  const asked = searchesAsked(page);
  await box(page).fill('');
  await expect(cards(page)).toHaveCount(0);
  await expect(page.locator('#results')).toBeEmpty();
  await expect(page).toHaveURL(at(s, '/ui/search'));
  expect(asked).toEqual([]);
});

test('a reload of the address a search set shows the same results, and a page back from the browser\'s cache has its button at rest', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  await type(page, s.searches.several);
  await expect(cards(page).first()).toBeVisible();
  const names = await cards(page).locator('h3').allTextContents();
  await page.reload();
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  expect(await cards(page).locator('h3').allTextContents()).toEqual(names);
  await expect(box(page)).toHaveValue(s.searches.several);

  // Left with a search on its way and brought back from the cache: at rest, and the search on its
  // way is never drawn.
  const held = await holdSearches(page);
  const arrived = held.arrived;
  await box(page).fill(s.searches.none);
  const on = await arrived;
  expect((await looks(page)).words).toBe('Searching…');
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })));
  expect(await looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
  await on.release();
  await page.waitForTimeout(QUIET);
  expect(await cards(page).locator('h3').allTextContents()).toEqual(names);
  await page.unrouteAll({ behavior: 'ignoreErrors' });

  // Back to it from another page: the address the search set, and the button at rest.
  await page.goto(at(s, '/ui/search'));
  await type(page, s.searches.several);
  await expect(cards(page).first()).toBeVisible();
  await page.goto(at(s, '/ui/library'));
  await page.goBack();
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(cards(page).first()).toBeVisible();
  expect(await looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
});

for (const how of ['Search', 'Enter']) {
  test(`pressing ${how} while a search is on its way loads the page the press asks for`, async ({ page }) => {
    await page.goto(at(s, '/ui/search'));
    const held = await holdSearches(page);
    const arrived = held.arrived;
    await type(page, s.searches.several);
    const on = await arrived;
    await page.evaluate(() => (window.dmmSamePage = true));
    const loaded = page.waitForEvent('load');
    if (how === 'Search') await button(page).click();
    else await box(page).press('Enter');
    await loaded;
    await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
    expect(await page.evaluate(() => window.dmmSamePage ?? null)).toBe(null);
    await expect(cards(page).first()).toBeVisible();
    expect(await looks(page)).toEqual({ words: 'Search', busy: null, sizes: '' });
    await on.release();
  });
}

test('words an input method composes are searched once, after the composition ends', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  const asked = searchesAsked(page);
  await box(page).focus();
  await box(page).dispatchEvent('compositionstart');
  await box(page).pressSequentially(s.searches.several);
  await page.waitForTimeout(QUIET);
  expect(asked).toEqual([]);
  await box(page).dispatchEvent('compositionend');
  await expect(cards(page).first()).toBeVisible();
  await page.waitForTimeout(QUIET);
  expect(asked.map((u) => u.searchParams.get('q'))).toEqual([s.searches.several]);
});

test('after a search drawn as the person typed, a card\'s add adds the title and comes back to that search, and a notice under the heading goes with the old results', async ({ page, context }) => {
  // A scenario of its own, since the add changes a list.
  const own = await start('household');
  await signIn(context, own, 'admin');
  const wanted = own.titles.search_only.name;
  const value = own.titles.search_only.path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, '$1.$2');
  const id = own.titles.search_only.path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, 'card-$1-$2');
  await page.goto(at(own, '/ui/search'));
  await type(page, own.searches.several);
  const card = page.locator('article.card').filter({ has: page.getByRole('heading', { name: new RegExp(`^${wanted}\\b`) }) });
  await card.getByRole('button', { name: 'Add to my list' }).click();
  await expect(page).toHaveURL(at(own, `/ui/search?q=${own.searches.several}&did=added&title=${value}#${id}`));
  await expect(page.getByRole('status')).toHaveText(`${wanted} is on your list.`);

  // The notice of a change drawn under the heading, with nothing searched for, goes once a search
  // is drawn.
  await page.goto(at(own, `/ui/search?did=added&title=${value}`));
  await expect(page.locator('h1 + .notice')).toHaveText(`${wanted} is on your list.`);
  await type(page, own.searches.several);
  await expect(cards(page).first()).toBeVisible();
  await expect(page.locator('.notice')).toHaveCount(0);
  await expect(page).toHaveURL(at(own, `/ui/search?q=${own.searches.several}`));
});

test('the line that announces says how many results were drawn, or the sentence drawn in their place', async ({ page }) => {
  await page.goto(at(s, '/ui/search'));
  const said = page.locator('#results-said');
  await expect(said).toHaveText('');
  await expect(said).toHaveAttribute('aria-live', 'polite');
  await type(page, s.searches.several);
  await expect(cards(page).first()).toBeVisible();
  const n = await cards(page).count();
  await expect(said).toHaveText(n === 1 ? '1 result.' : `${n} results.`);
  await box(page).fill(s.searches.none);
  await expect(page.locator('#results p.dim')).toHaveText(NO_MATCH);
  await expect(said).toHaveText(NO_MATCH);
  // Out of sight, and in the page's text.
  const box_ = await said.boundingBox();
  expect(box_.width * box_.height).toBeLessThanOrEqual(1);
});

test('an admin\'s search for a copy\'s right title draws the titles found as the person types, its hidden fields sent with it', async ({ page }) => {
  const change = `${s.copies.corrected}/change?file=0`;
  await page.goto(at(s, change));
  const asked = searchesAsked(page);
  await type(page, s.searches.several);
  await expect(page.locator('#results ul.picks li').first()).toBeVisible();
  expect(asked.map((u) => u.pathname + u.search)).toEqual([`${s.copies.corrected}/change?file=0&q=${s.searches.several}`]);
  await expect(page).toHaveURL(at(s, `${change}&q=${s.searches.several}`));
  await expect(page.locator('#results ul.picks a').first()).toHaveAttribute('href', new RegExp(`^${s.copies.corrected}/change\\?file=0&to=`));
  // Every line the list holds is counted, the one DMM shows the copy as now, without a link, too.
  const lines = await page.locator('#results ul.picks li').count();
  expect(lines).toBeGreaterThan(await page.locator('#results ul.picks a').count());
  await expect(page.locator('#results-said')).toHaveText(lines === 1 ? '1 result.' : `${lines} results.`);
});

test('a member\'s search for what a title on her list really is draws the titles found as she types', async ({ page, context }) => {
  await context.clearCookies();
  await signIn(context, s, 'member');
  const change = `${s.own_changes.film.path}/change`;
  await page.goto(at(s, change));
  const asked = searchesAsked(page);
  await type(page, s.searches.several);
  await expect(page.locator('#results ul.picks li').first()).toBeVisible();
  expect(asked.map((u) => u.pathname + u.search)).toEqual([`${change}?q=${s.searches.several}`]);
  await expect(page).toHaveURL(at(s, `${change}?q=${s.searches.several}`));
});

test('without the script, typing asks nothing and draws nothing', async ({ browser }) => {
  const context = await browser.newContext({ javaScriptEnabled: false });
  await signIn(context, s, 'admin');
  const page = await context.newPage();
  await page.goto(at(s, '/ui/search'));
  const asked = [];
  page.on('request', (r) => asked.push(r.url()));
  await box(page).focus();
  await box(page).pressSequentially(s.searches.several);
  await page.waitForTimeout(QUIET);
  expect(asked).toEqual([]);
  await expect(cards(page)).toHaveCount(0);
  await expect(page).toHaveURL(at(s, '/ui/search'));
  await context.close();
});
