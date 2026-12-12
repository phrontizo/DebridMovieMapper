// Findings 16 and 17 of the audit, and 16, 39 and 40 of its follow-up. My watchlist is in four
// groups, what a person picks up next first, each in an order of its own, in the grid and in the
// rows, and a card there has no progress line that would only repeat its group's heading. A card
// there names only the others who list its title, and a show under way says where the viewer
// stopped. A library card of a title the viewer lists shows the viewer's progress in the grid, in
// the text colour, as the first line under the name; a card of a title they do not list shows
// nobody's. Each filter of My watchlist shows the titles its count says, in the order of the whole
// list.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/**
 * The groups of the admin's watchlist, each with the household's keys of its titles, in order:
 * under "Continue watching" the show played an hour ago before the film stopped a day ago, and
 * under "Not started" the titles put on the list most recently first, the two put on it a day ago
 * by name.
 */
const GROUPS = [
  ['Continue watching', ['under_way', 'partway']],
  ['Up to date', ['up_to_date']],
  ['Not started', ['fetching', 'no_record', 'cannot_fetch', 'not_found', 'broken_poster', 'listed', 'kept']],
  ['Watched', ['ended']],
];

/**
 * Each group of the page: its heading, and the names on its cards, in order. A card's name link
 * holds its year after the name (finding 41 of the follow-up), which the name here leaves out.
 */
function groupsOf(page) {
  return page.locator('section.group').evaluateAll((sections) =>
    sections.map((section) => [
      section.querySelector('h2').textContent.trim(),
      [...section.querySelectorAll('.card .name a')].map((a) => {
        const name = a.cloneNode(true);
        name.querySelector('.year')?.remove();
        return name.textContent.trim();
      }),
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
  // The show under way says where the admin stopped; the one they are up to date with, what airs
  // next.
  await expect(card(page, 'under_way').locator('.coming')).toHaveText('Last watched S01E06');
  await expect(card(page, 'up_to_date').locator('.coming')).toHaveText(/^S02E04 airs on \d{1,2} [A-Z][a-z]{2} \d{4}$/);
  // Every title here is the admin's, so a card names only the others who list it, after its
  // state, and one nobody else lists and with no state has no such line.
  // Jo keeps Slow Rivers and the admin does not, so its line says whose keep it is; Far Meadow's
  // state holds a colon, so the other list follows as a sentence of its own.
  await expect(card(page, 'under_way').locator('.reason')).toHaveText("Also on Jo's list, where it is kept forever");
  await expect(card(page, 'cannot_fetch').locator('.reason')).toHaveText(
    "Cannot be fetched: its details are incomplete. Also on Jo's list.",
  );
  await expect(card(page, 'listed').locator('.reason')).toHaveText("Also on James's and Jo's lists");
  await expect(card(page, 'kept').locator('.reason')).toHaveText('Kept forever');
  await expect(card(page, 'partway').locator('.reason')).toHaveCount(0);
  expect((await page.locator('.titles').allTextContents()).join('\n')).not.toMatch(/your list/i);

  // In the rows the groups stand as they were.
  await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Rows' }).click();
  for (const list of await page.locator('.titles').all()) await expect(list).toHaveClass(/\brows\b/);
  await expect(headings).toHaveText(shown);
  expect(await groupsOf(page)).toEqual(want);
  await expect(card(page, 'under_way').locator('.progress')).toBeVisible();
  await expect(card(page, 'under_way').locator('.reason')).toBeVisible();
});

test('a library card of a title the viewer lists shows their progress in the grid, and no one else does', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/library'));
  await expect(page.locator('.titles')).toHaveClass(/\bgrid\b/);
  const slow = card(page, 'under_way');
  await expect(slow.locator('.progress')).toBeVisible();
  await expect(slow.locator('.progress')).toHaveText('6 of 12 watched');
  await expect(slow.locator('.coming')).toBeVisible();
  // The admin is partway through the show, so the card says where they stopped, as on My
  // watchlist (finding 40 of the follow-up).
  await expect(slow.locator('.coming')).toHaveText('Last watched S01E06');
  // Jo keeps it and the admin does not, which the line says after the lists.
  await expect(slow.locator('.reason')).toHaveText("On your list and Jo's, kept forever by Jo");
  // The progress is the first line under the name, in the colour of the name, where the line of
  // where the viewer stopped is dimmed.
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
  // Jo has not started it, so Jo's card says what airs next.
  await expect(card(page, 'under_way').locator('.coming')).toHaveText(/^S02E05 airs on \d{1,2} [A-Z][a-z]{2} \d{4}$/);
  await expect(card(page, 'season_coming').locator('.coming')).toHaveText(/^Season 2 coming on /);
  await expect(card(page, 'up_to_date')).toHaveCount(1);
  await expect(card(page, 'up_to_date').locator('.progress')).toHaveCount(0);
});

/** The names on the cards of the page, in order, without the year their links hold. */
function namesOf(page) {
  return page.locator('article.card .name a').evaluateAll((links) =>
    links.map((a) => {
      const name = a.cloneNode(true);
      name.querySelector('.year')?.remove();
      return name.textContent.trim();
    }),
  );
}

/**
 * The filters of Jo's watchlist, in the order the row draws them after "All": the value each names
 * in the address, its words, and the household's titles it holds. Zodiac Coast has an episode in
 * each of the first three states, so it is under each of them (rules 16 to 18 of the
 * watchlist-fetch-states design).
 */
const FILTERS = [
  ['fetching', 'Fetching', ['missing_episodes']],
  ['waiting', 'Waiting', ['waiting', 'missing_episodes']],
  ['not-found', 'Not found yet', ['missing_episodes']],
  ['cannot-fetch', 'Cannot be fetched', ['cannot_fetch', 'missing_cannot_fetch']],
];

test("each filter of My watchlist shows the titles its count says, in the whole list's order", async ({ page, context }) => {
  await signIn(context, s, 'member');
  await page.goto(at(s, '/ui/watchlist'));
  const row = page.getByRole('navigation', { name: 'Filter' });
  const whole = await namesOf(page);
  await expect(row.getByRole('link')).toHaveText([
    `All ${whole.length}`,
    ...FILTERS.map(([, label, keys]) => `${label} ${keys.length}`),
  ]);
  await expect(row.locator('[aria-current="true"]')).toHaveText(`All ${whole.length}`);
  for (const [value, label, keys] of FILTERS) {
    const link = row.getByRole('link', { name: new RegExp(`^${label} \\d+$`) });
    const count = Number((await link.textContent()).match(/\d+$/)[0]);
    await link.click();
    await expect(page).toHaveURL(at(s, `/ui/watchlist?show=${value}`));
    await expect(row.locator('[aria-current="true"]')).toHaveText(`${label} ${count}`);
    await expect(page.locator('article.card')).toHaveCount(count);
    // The cards it holds, as one list with no group heading, in the order of the whole list.
    const names = keys.map((key) => s.titles[key].name);
    expect(await namesOf(page)).toEqual(whole.filter((name) => names.includes(name)));
    await expect(page.getByRole('heading', { level: 2 })).toHaveCount(0);
    await expect(page.locator('.titles')).toHaveCount(1);
  }
  await row.getByRole('link', { name: /^All \d+$/ }).click();
  await expect(page).toHaveURL(at(s, '/ui/watchlist'));
  expect(await namesOf(page)).toEqual(whole);
});

// James's "Fetching" holds three cards, the most any filter of the household holds, so the order
// is checked on more than two. He has a password and no session of the scenario's, so he signs in
// through the form.
test("a filter reached with Tab and followed with Enter keeps the whole list's order", async ({ page }) => {
  const james = s.users.other;
  await page.goto(at(s, '/ui/signin'));
  await page.getByLabel('Name').fill(james.name);
  await page.getByLabel('Password').fill(james.password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL(at(s, '/ui/watchlist'));
  const whole = await namesOf(page);
  const row = page.getByRole('navigation', { name: 'Filter' });
  const fetching = row.getByRole('link', { name: /^Fetching \d+$/ });
  const count = Number((await fetching.textContent()).match(/\d+$/)[0]);
  expect(count).toBeGreaterThanOrEqual(3);

  // From the keyboard: "All" first, then Tab onto "Fetching", the next link, and Enter.
  await row.getByRole('link', { name: /^All \d+$/ }).focus();
  await page.keyboard.press('Tab');
  await expect(fetching).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL(at(s, '/ui/watchlist?show=fetching'));
  await expect(page.locator('article.card')).toHaveCount(count);
  const names = await namesOf(page);
  expect(names).toEqual(whole.filter((name) => names.includes(name)));
});
