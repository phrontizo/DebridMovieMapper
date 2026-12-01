// Finding 4 of the audit: in grid view, the name of each person who lists a title is in the card's
// text that assistive technology reads, and can be read without a pointer. The spec keeps what it
// measured and only then marks itself as expected to fail, until the task that mends the finding
// removes the mark.
//
// What assistive technology reads of a card is taken from Playwright's snapshot of its
// accessibility tree, which leaves out what is not shown, such as the reason line the grid hides,
// and a `title` attribute, which shows only to a pointer that rests on it.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

const escape = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

test('finding 4: in grid view each lister is named in what assistive technology reads of the card', async ({ page, context }, testInfo) => {
  const unnamed = [];
  let checked = 0;
  for (const who of ['admin', 'member']) {
    await context.clearCookies();
    await signIn(context, s, who);
    const viewer = s.users[who].name;
    for (const path of ['/ui/library', '/ui/watchlist', `/ui/search?q=${s.searches.several}`]) {
      await page.goto(at(s, path));
      // My watchlist has a list for each of its groups; every one is in the grid.
      const lists = await page.locator('.titles').all();
      expect(lists.length, path).toBeGreaterThan(0);
      for (const list of lists) await expect(list).toHaveClass(/\bgrid\b/);
      for (const card of await page.locator('.titles .card').filter({ has: page.locator('.initial') }).all()) {
        const read = await card.ariaSnapshot();
        const title = (await card.locator('.name').innerText()).trim();
        for (const name of await card.locator('.initial').evaluateAll((spans) => spans.map((span) => span.title))) {
          checked += 1;
          const named = new RegExp(`\\b${escape(name)}\\b`).test(read);
          // The viewer's own entry is told as "your list", which says whose it is as well.
          const yours = name === viewer && /\byour list\b/i.test(read);
          if (!named && !yours) {
            unnamed.push({
              viewer,
              page: path,
              title,
              lister: name,
              read: read
                .split('\n')
                .filter((l) => !l.includes('/url:'))
                .join(' '),
            });
          }
        }
      }
    }
  }
  await keep(testInfo, 'finding-4', {
    checked,
    unnamed: unnamed.length,
    unnamedViewers: unnamed.filter((u) => u.lister === u.viewer).length,
    unnamedOthers: unnamed.filter((u) => u.lister !== u.viewer).length,
    cards: unnamed,
  });
  expect(checked).toBeGreaterThan(0);
  test.fail(true, 'finding 4');
  expect(unnamed).toEqual([]);
});
