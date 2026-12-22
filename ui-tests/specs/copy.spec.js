// A copy's page lets an admin keep a file whose languages fail the check, so no upgrade replaces
// it, and stop keeping it again (rules 33 to 37 of the unread-files design). Each goes through its
// confirming screen and leads back to the copy with what was done.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** The line of the pack's file of S01E03, which has no subtitles in the language set. */
const thirdEpisode = (page) => page.locator('li').filter({ hasText: 'Zynd.Valley.S01E03' });

test('an admin keeps a file without the wanted subtitles, then stops keeping it', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const pack = s.copies.pack;
  await page.goto(at(s, pack));
  await expect(thirdEpisode(page)).toContainText('It has no subtitles in the language set.');

  await thirdEpisode(page).getByRole('link', { name: 'Keep this file anyway' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Keep this file anyway');
  await expect(page.getByRole('listitem').filter({ hasText: 'no upgrade replaces it' })).toHaveText(
    'DMM no longer judges it by its languages, and no upgrade replaces it.',
  );
  await page.getByRole('button', { name: 'Keep it' }).click();
  await expect(page).toHaveURL(at(s, `${pack}?did=kept&file=2`));
  await expect(page.getByRole('status')).toHaveText('Kept.');
  await expect(thirdEpisode(page)).toContainText(
    /Kept by \S+ on \d{1,2} [A-Z][a-z]{2}, though it has no subtitles in the language set\./,
  );

  await thirdEpisode(page).getByRole('link', { name: 'Stop keeping it' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Stop keeping it');
  await page.getByRole('button', { name: 'Stop keeping it' }).click();
  await expect(page).toHaveURL(at(s, `${pack}?did=unkept&file=2`));
  await expect(page.getByRole('status')).toHaveText('No longer kept.');
  await expect(thirdEpisode(page)).toContainText('It has no subtitles in the language set.');
  await expect(thirdEpisode(page).getByRole('link', { name: 'Keep this file anyway' })).toBeVisible();
});
