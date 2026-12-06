// Finding 4 of the audit: in grid view, the name of each person who lists a title is in the card's
// text that assistive technology reads, and can be read without a pointer. The letters in circles
// are decoration, hidden from assistive technology, with no `title` to rely on. On My watchlist,
// where every title is the viewer's, a card names and circles only the others (finding 39 of the
// follow-up). The spec keeps what it measured before its final assertion.
//
// Who lists each title comes from the household itself, not from the page. What assistive
// technology reads of a card is taken from Playwright's snapshot of its accessibility tree, which
// leaves out what is not shown, and a `title` attribute, which shows only to a pointer that rests
// on it.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

const escape = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

test('finding 4: in grid view each lister is named in what assistive technology reads of the card', async ({ page, context }, testInfo) => {
  const byPath = new Map(Object.values(s.titles).map((t) => [t.path, t]));
  const unnamed = [];
  const circles = [];
  const yoursOnOwn = [];
  let checked = 0;
  // Each title and lister the household gives, and each one checked on some card.
  const given = Object.values(s.titles).flatMap((t) => t.listers.map((name) => `${t.name}: ${name}`));
  const seen = new Set();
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
      for (const card of await page.locator('.titles .card').all()) {
        const link = card.locator('.name a');
        if ((await link.count()) === 0) continue;
        const title = byPath.get(await link.getAttribute('href'));
        const initials = await card.locator('.initial').evaluateAll((spans) =>
          spans.map((span) => ({ title: span.getAttribute('title'), hidden: !!span.closest('[aria-hidden="true"]') })),
        );
        // On My watchlist the viewer is left out, since the page is their list, and no card there
        // says "your list".
        const own = path === '/ui/watchlist';
        const listers = (title?.listers ?? []).filter((name) => !(own && name === viewer));
        if (own && /\byour list\b/i.test(await card.innerText())) {
          yoursOnOwn.push({ viewer, title: title?.name ?? (await link.innerText()) });
        }
        // A circle for each lister, each one decoration.
        if (initials.length !== listers.length || initials.some((i) => i.title !== null || !i.hidden)) {
          circles.push({ viewer, page: path, title: title?.name ?? (await link.innerText()), listers, initials });
        }
        if (listers.length === 0) continue;
        const read = await card.ariaSnapshot();
        for (const name of listers) {
          checked += 1;
          seen.add(`${title.name}: ${name}`);
          const named = new RegExp(`\\b${escape(name)}\\b`).test(read);
          // The viewer's own entry is told as "your list", which says whose it is as well.
          const yours = name === viewer && /\byour list\b/i.test(read);
          if (!named && !yours) {
            unnamed.push({
              viewer,
              page: path,
              title: title.name,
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
    circles,
    yoursOnOwn,
    given,
  });
  // Every lister of every title the household gives was checked on some card.
  expect(given.length).toBeGreaterThan(0);
  expect([...seen].sort()).toEqual([...given].sort());
  expect(unnamed).toEqual([]);
  expect(circles).toEqual([]);
  expect(yoursOnOwn).toEqual([]);
});
