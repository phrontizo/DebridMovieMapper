// A search page the address points into, with a card's fragment, lands on that card: "More
// results", a list change made from a card of a search, and the way back from a refused one, lead
// to the card, and the search box does not take focus there. A box that takes focus as the page
// loads (`autofocus`) can win over the scroll to the fragment in WebKit and leave the person at
// the top of the page, so the page draws the box without it when its address is one of those
// landings.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn, start } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** Presses of "More results" made in a row. */
const PRESSES = 10;

/** How long a browser is given to bring the card into the window after the page loads. */
const SETTLE = 2_000;

const box = (page) => page.locator('form.search input[type="search"]');

/**
 * Deliver each search page `card` names a card for in two parts, as a slow network can: a script
 * the parser waits for stands right before that card, so the browser draws the page above it, and
 * the box, before the card exists. CI's trace showed the box focused and the card out of the
 * window; a local run, which gets the whole page at once, shows it only this way. A page without
 * that card is delivered as it came, and the card it lacked is kept in the list this returns, which
 * `landed` fails on at once.
 */
async function arriveInTwoParts(page, card) {
  const missing = [];
  await page.route('**/ui/static/held.js', async (route) => {
    await new Promise((done) => setTimeout(done, 700));
    await route.fulfill({ status: 200, contentType: 'text/javascript', body: '' });
  });
  await page.route(
    (url) => url.pathname === '/ui/search' && card(url) !== null,
    async (route) => {
      if (route.request().resourceType() !== 'document') return route.fallback();
      const response = await route.fetch();
      const text = await response.text();
      const id = card(new URL(route.request().url()));
      const named = text.indexOf(`id="${id}"`);
      const at = named < 0 ? -1 : text.lastIndexOf('<article', named);
      if (at < 0) {
        missing.push(`the card ${id} is not on ${route.request().url()}`);
        return route.fulfill({ response, body: text });
      }
      const body = `${text.slice(0, at)}<script src="/ui/static/held.js"></script>${text.slice(at)}`;
      await route.fulfill({ response, body });
    },
  );
  return missing;
}

/**
 * Where the page stands once the card its address names had the time to come into the window:
 * whether its top is in the window, and whether the search box has focus. A card that
 * `arriveInTwoParts` did not find on the page (`missing`) fails the test here.
 */
async function landed(page, missing) {
  expect(missing).toEqual([]);
  await page
    .waitForFunction(
      () => {
        const el = document.getElementById(decodeURIComponent(location.hash.slice(1)));
        const top = el ? el.getBoundingClientRect().top : -1;
        return top >= 0 && top < innerHeight;
      },
      null,
      { timeout: SETTLE },
    )
    .catch(() => {});
  // A scroll the box's focus causes can come after the card was in the window.
  await page.waitForTimeout(300);
  return page.evaluate(() => {
    const id = decodeURIComponent(location.hash.slice(1));
    const el = document.getElementById(id);
    const top = el ? el.getBoundingClientRect().top : null;
    return {
      card: id,
      top: top === null ? null : Math.round(top),
      inWindow: top !== null && top >= 0 && top < innerHeight,
      boxFocused: document.activeElement === document.querySelector('form.search input[type="search"]'),
    };
  });
}

test.beforeEach(async ({ context }) => {
  await signIn(context, s, 'admin');
});

test(`"More results" pressed ${PRESSES} times lands each time on its card, with the search box not focused`, async ({ page }) => {
  test.setTimeout(PRESSES * 10_000);
  // TMDB refuses the second page, so the page falls back to the first and "More results" asks
  // again, with `again` and the fragment of the last card it shows.
  const from = at(s, `/ui/search?q=${s.searches.more_failing}&pages=2`);
  await page.goto(from);
  const href = await page.getByRole('link', { name: 'More results' }).getAttribute('href');
  expect(href).toMatch(/[?&]again=1#card-[ms]-\d+$/);
  const target = href.split('#')[1];
  const missing = await arriveInTwoParts(page, (url) => (url.searchParams.has('again') ? target : null));
  const presses = [];
  for (let i = 0; i < PRESSES; i++) {
    await page.goto(from);
    const loaded = page.waitForEvent('load');
    await page.getByRole('link', { name: 'More results' }).click();
    await loaded;
    presses.push(await landed(page, missing));
  }
  const missed = presses.filter((p) => !p.inWindow || p.boxFocused);
  expect(missed, `${missed.length} of ${PRESSES} presses missed: ${JSON.stringify(presses)}`).toEqual([]);
  // The box keeps its words.
  await expect(box(page)).toHaveValue(s.searches.more_failing);
});

test('a list change made from a card of a search lands on that card, with the search box not focused', async ({ page, context }) => {
  // A scenario of its own, since the add changes a list.
  const own = await start('household');
  await signIn(context, own, 'admin');
  const missing = await arriveInTwoParts(page, (url) => {
    const title = url.searchParams.get('title');
    return url.searchParams.has('did') && title ? `card-${title.replace('.', '-')}` : null;
  });
  await page.goto(at(own, `/ui/search?q=${own.searches.several}`));
  // The last card that can be added, the furthest down the page.
  const loaded = page.waitForEvent('load');
  await page.getByRole('button', { name: 'Add to my list' }).last().click();
  await loaded;
  expect(page.url()).toMatch(/[?&]did=added&title=[ms]\.\d+#card-[ms]-\d+$/);
  expect(await landed(page, missing)).toMatchObject({ inWindow: true, boxFocused: false });
  await expect(box(page)).toHaveValue(own.searches.several);
});

test('the way back from a refused list change made on a search lands on its card, with the search box not focused', async ({ page }) => {
  const from = at(s, `/ui/search?q=${s.searches.several}`);
  // The last card that can be added, the furthest down the page, whose way back names it.
  const form = page.locator('form:has(button:text-is("Add to my list"))').last();
  await page.goto(from);
  const back = await form.locator('input[name="back"]').inputValue();
  const target = back.split('#')[1];
  expect(target).toMatch(/^card-[ms]-\d+$/);
  const missing = await arriveInTwoParts(page, (url) => (url.searchParams.has('card') ? target : null));
  const presses = [];
  for (let i = 0; i < 3; i++) {
    await page.goto(from);
    // A form without its title cannot be read, so the route refuses it and links back.
    await form.locator('input[name="tmdb_id"]').evaluate((input) => input.remove());
    let loaded = page.waitForEvent('load');
    await form.getByRole('button', { name: 'Add to my list' }).click();
    await loaded;
    loaded = page.waitForEvent('load');
    await page.getByRole('link', { name: 'Back to the page you came from.' }).click();
    await loaded;
    expect(page.url()).toMatch(/[?&]card=1#card-[ms]-\d+$/);
    presses.push(await landed(page, missing));
  }
  const missed = presses.filter((p) => !p.inWindow || p.boxFocused);
  expect(missed, `${missed.length} of 3 missed: ${JSON.stringify(presses)}`).toEqual([]);
  await expect(box(page)).toHaveValue(s.searches.several);
});

test('a plain search, and the search page with nothing searched for, focus the search box', async ({ page }) => {
  for (const path of ['/ui/search', `/ui/search?q=${s.searches.several}`]) {
    await page.goto(at(s, path));
    await expect(box(page)).toBeFocused();
  }
});
