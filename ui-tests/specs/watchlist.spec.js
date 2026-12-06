// Findings 16 and 17 of the audit. My watchlist is in four groups, in order, each in alphabetical
// order inside, in the grid and in the rows, and a card there has no progress line that would
// only repeat its group's heading. A library card of a title the viewer lists shows the viewer's
// progress in the grid, in the text colour, as the first line under the name; a card of a title
// they do not list shows nobody's.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** The groups of the admin's watchlist, each with the household's keys of its titles, in order. */
const GROUPS = [
  ['Continue watching', ['partway', 'under_way']],
  ['Not started', ['downloading', 'kept', 'cannot_fetch', 'not_found', 'no_record', 'broken_poster', 'listed']],
  ['Up to date', ['up_to_date']],
  ['Watched', ['ended']],
];

/** Each group of the page: its heading, and the names on its cards, in order. */
function groupsOf(page) {
  return page.locator('section.group').evaluateAll((sections) =>
    sections.map((section) => [
      section.querySelector('h2').textContent.trim(),
      [...section.querySelectorAll('.card .name a')].map((a) => a.textContent.trim()),
    ]),
  );
}

/** The card of the household's title `key`. */
function card(page, key) {
  return page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${s.titles[key].name}\\b`) }),
  });
}

test("the admin's watchlist is in its four groups, in order, in the grid and in the rows", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/watchlist'));
  const want = GROUPS.map(([heading, keys]) => [heading, keys.map((key) => s.titles[key].name)]);
  // The headings a person sees, in order, with the titles that left the list after the groups.
  const headings = page.getByRole('heading', { level: 2 });
  const shown = [...GROUPS.map(([heading]) => heading), 'Left your list in the last 7 days'];
  await expect(headings).toHaveText(shown);
  expect(await groupsOf(page)).toEqual(want);
  for (const list of await page.locator('.titles').all()) await expect(list).toHaveClass(/\bgrid\b/);
  // A card says how far the admin has got, unless its line would only repeat its group's heading,
  // as every line under "Not started" would.
  for (const [heading, keys] of GROUPS) {
    for (const key of keys) {
      await expect(card(page, key)).toHaveCount(1);
      const line = card(page, key).locator('.progress');
      if (heading === 'Not started') await expect(line).toHaveCount(0);
      else await expect(line).toBeVisible();
    }
  }
  await expect(card(page, 'partway').locator('.progress')).toHaveText('Partway through');
  await expect(card(page, 'up_to_date').locator('.progress')).toHaveText('9 of 9 watched');

  // In the rows the groups stand as they were.
  await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Rows' }).click();
  for (const list of await page.locator('.titles').all()) await expect(list).toHaveClass(/\brows\b/);
  await expect(headings).toHaveText(shown);
  expect(await groupsOf(page)).toEqual(want);
  await expect(card(page, 'under_way').locator('.progress')).toBeVisible();
});

test('a library card of a title the viewer lists shows their progress in the grid, and no one else does', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/library'));
  await expect(page.locator('.titles')).toHaveClass(/\bgrid\b/);
  const slow = card(page, 'under_way');
  await expect(slow.locator('.progress')).toBeVisible();
  await expect(slow.locator('.progress')).toHaveText('6 of 12 watched');
  await expect(slow.locator('.coming')).toBeVisible();
  await expect(slow.locator('.coming')).toHaveText(/^S02E05 airs on \d{1,2} [A-Z][a-z]{2} \d{4}$/);
  // The progress is the first line under the name, in the colour of the name, where what is
  // coming is dimmed.
  const lines = await slow.locator('.info').evaluate((info) => {
    const colour = (selector) => getComputedStyle(info.querySelector(selector)).color;
    return {
      afterName: info.querySelector('.name').nextElementSibling.className,
      name: colour('.name'),
      progress: colour('.progress'),
      coming: colour('.coming'),
    };
  });
  expect(lines.afterName).toBe('progress');
  expect(lines.progress).toBe(lines.name);
  expect(lines.coming).not.toBe(lines.name);
  // A title the admin does not list shows no progress, though Jo and James list it.
  await expect(card(page, 'season_coming')).toHaveCount(1);
  await expect(card(page, 'season_coming').locator('.progress')).toHaveCount(0);
  // The kept title has no progress line on My watchlist, where "Not started" heads its group,
  // and here, with no such heading, its card says so.
  await expect(card(page, 'kept').locator('.progress')).toHaveText('Not started');

  // Jo lists Slow Rivers and has watched none of it, and sees Jo's own progress, not the admin's.
  await context.clearCookies();
  await signIn(context, s, 'member');
  await page.goto(at(s, '/ui/library'));
  await expect(card(page, 'under_way').locator('.progress')).toHaveText('Not started');
  await expect(card(page, 'season_coming').locator('.coming')).toHaveText(/^Season 2 coming on /);
  await expect(card(page, 'up_to_date')).toHaveCount(1);
  await expect(card(page, 'up_to_date').locator('.progress')).toHaveCount(0);
});
