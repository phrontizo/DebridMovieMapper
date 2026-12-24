// A collection's page: its films in order of release, a film added from its card, which comes back
// to that card with the notice of the change in it, the button that adds the rest of the films, the
// Grid and Rows switch, and the page when TMDB gives no answer; and the two ways to it, from a film's
// page and from a search. The films, the card's add and the two ways are checked without the pages'
// script too, and no-script.spec.js presses the button without it. The search and the film's page are
// kept at 1280 and 390 pixels as search-collection-*.png, search-collection-rows-*.png and
// title-in-a-collection-*.png. The collection's page is also kept as a
// phone's width shows it, in every project, as shots/<project>/<light|dark>/collection-390.png and
// collection-rows-390.png, after a press of the button as collection-added-390.png, and at the
// desktop's width as collection-added-1280.png, without an answer as collection-failing-390.png, and
// then with the notice of a change as collection-failing-notice-390.png.
import { test, expect } from '@playwright/test';
import { shotPath } from '../lib/measure.js';
import { at, end, scenario, signIn, start } from '../lib/scenario.js';
import { loadImages, theme } from '../lib/survey.js';

const s = scenario(test, 'household');

const FILMS = ['Harbour of Glass (1998)', 'Harbour Bells (2011)', 'Harbour Master (2018)', 'The Quiet Harbour (2019)'];

for (const script of [true, false]) {
  const how = script ? 'with the script' : 'without the script';

  test.describe(how, () => {
    test.use({ javaScriptEnabled: script });

    test(`a collection's films stand in order of release (${how})`, async ({ page, context }) => {
      await signIn(context, s, 'admin');
      await page.goto(at(s, s.collection.path));
      await expect(page).toHaveTitle(`${s.collection.name} · DMM`);
      await expect(page.getByRole('heading', { level: 1 })).toHaveText(s.collection.name);
      await expect(page.locator('.collection .count')).toHaveText('4 films, 1998 to 2019');
      await expect(page.locator('.titles .card .name')).toHaveText(FILMS);
      // The admin lists the last of them only.
      await expect(page.getByRole('button', { name: 'Add to my list' })).toHaveCount(3);
      await expect(page.locator('#card-m-101').getByRole('button', { name: 'Remove' })).toBeVisible();
    });

    test(`a film's page leads to the collection it is in (${how})`, async ({ page, context }) => {
      await signIn(context, s, 'admin');
      await page.goto(at(s, s.titles.search_only.path));
      const line = page.locator('.kind + .part-of');
      await expect(line).toHaveText(`Part of ${s.collection.name}`);
      await line.getByRole('link', { name: s.collection.name }).click();
      await expect(page).toHaveURL(at(s, s.collection.path));
      await expect(page.getByRole('heading', { level: 1 })).toHaveText(s.collection.name);
    });

    test(`a search for a collection's name shows it above the film, and leads to it (${how})`, async ({ page, context }) => {
      await signIn(context, s, 'admin');
      await page.goto(at(s, '/ui/search'));
      await page.getByLabel('Search for a film or show').fill(s.searches.collection);
      // With the script the results come as the person types.
      if (!script) await page.getByRole('button', { name: 'Search', exact: true }).click();
      const row = page.locator('#results .collections li');
      await expect(row).toHaveCount(1);
      await expect(row.locator('p')).toHaveText('Collection · 4 films, 1998 to 2019');
      const film = page.locator('#results .titles .card');
      await expect(film).toHaveCount(1);
      await expect(film.locator('.name')).toHaveText('Harbour Master (2018)');
      expect((await row.boundingBox()).y).toBeLessThan((await film.boundingBox()).y);
      if (script) await expect(page.locator('#results-said')).toHaveText('1 collection, 1 result.');
      await row.getByRole('link', { name: s.collection.name }).click();
      await expect(page).toHaveURL(at(s, s.collection.path));
      await expect(page.getByRole('heading', { level: 1 })).toHaveText(s.collection.name);
    });

    test(`a film added from its card comes back to that card with the notice (${how})`, async ({ page, context }) => {
      const h = await start('household');
      await signIn(context, h, 'admin');
      await page.goto(at(h, h.collection.path));
      await page.locator('#card-m-304').getByRole('button', { name: 'Add to my list' }).click();
      await expect(page).toHaveURL(at(h, `${h.collection.path}?did=added&title=m.304#card-m-304`));
      const card = page.locator('.titles .card').nth(1);
      await expect(card.locator('.name')).toHaveText('Harbour Bells (2011)');
      const notice = card.getByRole('status');
      await expect(notice).toHaveText('Harbour Bells is on your list.');
      await expect(notice).toBeInViewport();
      await expect(page.getByRole('status')).toHaveCount(1);
      await expect(card.getByRole('button', { name: 'Remove' })).toBeVisible();
      await end(h);
    });
  });
}

test("a collection's button adds the films not on the list", async ({ page, context }, testInfo) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, h.collection.path));
  await page.getByRole('button', { name: 'Add the 3 films not on your list' }).click();
  await expect(page).toHaveURL(at(h, `${h.collection.path}?added=303%2C304%2C301`));
  await expect(page.locator('h1 + .notice')).toHaveText('Added 3 films to your list.');
  await expect(page.getByRole('status')).toHaveCount(1);
  await expect(page.getByRole('button', { name: /^Add/ })).toHaveCount(0);
  await expect(page.locator('.titles .card').getByRole('button', { name: 'Remove' })).toHaveCount(4);
  await page.setViewportSize({ width: 1280, height: 800 });
  await shots(page, testInfo, 'collection-added', 1280);
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await fits(page)).toBe(true);
  await shots(page, testInfo, 'collection-added');
  await end(h);
});

test("the Grid and Rows switch changes a collection's view", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, s.collection.path));
  const view = page.getByRole('group', { name: 'View' });
  const titles = page.locator('.titles');
  await expect(titles).toHaveClass(/\bgrid\b/);
  await view.getByRole('button', { name: 'Rows' }).click();
  await expect(titles).toHaveClass(/\brows\b/);
  await expect(view.getByRole('button', { name: 'Rows' })).toHaveAttribute('aria-pressed', 'true');
  await view.getByRole('button', { name: 'Grid' }).click();
  await expect(titles).toHaveClass(/\bgrid\b/);
});

/** Keep the page as it is now, full length, in light and in dark, as <name>-<width>.png. */
async function shots(page, testInfo, name, width = 390) {
  await loadImages(page);
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    await page.screenshot({ path: shotPath(testInfo, scheme, `${name}-${width}`), fullPage: true });
  }
  await theme(page, 'light');
}

/** Whether the page is no wider than its window. */
const fits = (page) => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);

test("the switch leaves the collections of a search as they are, and they and a film's line fit a phone's width", async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  const search = at(s, `/ui/search?q=${encodeURIComponent(s.searches.collection)}`);
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 844 });
    await page.goto(search);
    const row = page.locator('.collections li');
    // Where the poster, the name and the line stand in the row, and how large they are.
    const parts = () => row.evaluate((li) => [...li.querySelectorAll('.poster, h3, p')].map((el) => {
      const [a, b] = [el.getBoundingClientRect(), li.getBoundingClientRect()];
      return [a.left - b.left, a.top - b.top, a.width, a.height].map(Math.round);
    }));
    const view = page.getByRole('group', { name: 'View' });
    await view.getByRole('button', { name: 'Grid' }).click();
    const inGrid = await parts();
    expect(inGrid).toHaveLength(3);
    expect(await fits(page)).toBe(true);
    await shots(page, testInfo, 'search-collection', width);
    await view.getByRole('button', { name: 'Rows' }).click();
    expect(await parts()).toEqual(inGrid);
    expect(await fits(page)).toBe(true);
    await shots(page, testInfo, 'search-collection-rows', width);
    await view.getByRole('button', { name: 'Grid' }).click();
    await page.goto(at(s, s.titles.search_only.path));
    expect(await fits(page)).toBe(true);
    await shots(page, testInfo, 'title-in-a-collection', width);
  }
});

test("a collection fits a phone's width in both views, and so does the page TMDB gave no answer for", async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(at(s, s.collection.path));
  expect(await fits(page)).toBe(true);
  await shots(page, testInfo, 'collection');
  await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Rows' }).click();
  await expect(page.locator('.titles')).toHaveClass(/\brows\b/);
  expect(await fits(page)).toBe(true);
  await shots(page, testInfo, 'collection-rows');

  const failing = await page.goto(at(s, s.collection.failing));
  expect(failing.status()).toBe(503);
  await expect(page.locator('main .problem')).toHaveText('TMDB gave no answer, so this collection could not be read. Try again.');
  expect(await fits(page)).toBe(true);
  await shots(page, testInfo, 'collection-failing');
  const [again] = await Promise.all([
    page.waitForResponse((r) => new URL(r.url()).pathname === s.collection.failing),
    page.getByRole('link', { name: 'Try again.' }).click(),
  ]);
  expect(again.status()).toBe(503);

  // The page after a change says what the change did, and its link keeps saying it.
  const changed = `${s.collection.failing}?did=added&title=m.101`;
  await page.goto(at(s, changed));
  await expect(page.locator('h1 + .notice')).toHaveText('The Quiet Harbour is on your list.');
  await expect(page.getByRole('link', { name: 'Try again.' })).toHaveAttribute('href', `${changed}#card-m-101`);
  expect(await fits(page)).toBe(true);
  await shots(page, testInfo, 'collection-failing-notice');
});
