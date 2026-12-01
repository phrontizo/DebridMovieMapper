// A search finds titles; adding one puts it on My watchlist; removing it moves it to "Left your
// list in the last 7 days"; "Put back" returns it.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** The card of the title whose name starts with `name`. */
function card(page, name) {
  return page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${name}\\b`) }),
  });
}

test('a title found, added, removed and put back is where each step says', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const wanted = s.titles.search_only.name;
  await page.goto(at(s, '/ui/search'));
  await page.getByLabel('Search for a film or show').fill(s.searches.several);
  await page.getByRole('button', { name: 'Search', exact: true }).click();
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  for (const name of ['The Quiet Harbour', 'Harbour Master', 'Harbour Lights', 'A Harbour in Winter', 'Harbour of Glass']) {
    await expect(card(page, name)).toHaveCount(1);
  }
  await expect(card(page, wanted)).toContainText('Not in the library');

  await card(page, wanted).getByRole('button', { name: 'Add to my list' }).click();
  await expect(page).toHaveURL(at(s, `/ui/search?q=${s.searches.several}`));
  await expect(card(page, wanted).getByRole('button', { name: 'Remove' })).toBeVisible();

  await page.getByRole('navigation', { name: 'Main' }).getByRole('link', { name: 'My watchlist' }).click();
  await expect(page).toHaveURL(at(s, '/ui/watchlist'));
  await expect(card(page, wanted)).toHaveCount(1);

  await card(page, wanted).getByRole('button', { name: 'Remove' }).click();
  await expect(page).toHaveURL(at(s, '/ui/watchlist'));
  await expect(card(page, wanted)).toHaveCount(0);
  const left = page.locator('section').filter({
    has: page.getByRole('heading', { name: 'Left your list in the last 7 days' }),
  });
  const line = left.getByRole('listitem').filter({ hasText: wanted });
  await expect(line).toContainText('You removed it on');

  await line.getByRole('button', { name: 'Put back' }).click();
  await expect(page).toHaveURL(at(s, '/ui/watchlist'));
  await expect(card(page, wanted)).toHaveCount(1);
  await expect(left.getByRole('listitem').filter({ hasText: wanted })).toHaveCount(0);
});
