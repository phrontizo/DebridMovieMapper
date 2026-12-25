// A copy's page lets an admin keep a file whose languages fail the check, so no upgrade replaces
// it, and stop keeping it again (rules 33 to 37 of the unread-files design). Each goes through its
// confirming screen and leads back to the copy with what was done.
// It also says what each file scores (rule 33 of the points design).
import { test, expect } from '@playwright/test';
import { sidewaysScroll } from '../lib/inpage.js';
import { shotPath } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';
import { theme } from '../lib/survey.js';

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

// The five files of the pack: one of a kind the household marks "Never", three whose pictures DMM
// read, the last of them without its sound, and one it has not read. The screenshots are for people
// to look at.
test('each file of a copy says its kinds and its points, on a window of 320 pixels too', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  const size = page.viewportSize();
  for (const width of [320, size.width]) {
    await page.setViewportSize({ width, height: size.height });
    await page.goto(at(s, s.copies.pack));
    await expect(page.locator('.files p.kinds')).toHaveText([
      '1080p, BluRay, HEVC, Dolby Vision only, DTS-HD MA, 7.1: 1,155 points. You ruled out this kind: Dolby Vision only.',
      '1080p, BluRay, H.264, SDR, DD+, 5.1: 1,140 points.',
      '1080p, BluRay, HEVC, Dolby Vision with an HDR10 picture, FLAC or PCM, stereo: 1,155 points. DMM counts its English sound track.',
      '1080p, BluRay, H.264, SDR (not stated), sound not stated, channels not stated: 1,140 points. By its name only.',
      '1080p, BluRay, HEVC, HDR10, sound not read yet, channels not read yet: 1,155 points.',
    ]);
    // A dub with an English commentary is still a dub.
    const secondEpisode = page.locator('.files li').filter({ hasText: 'Zynd.Valley.S01E02' });
    await expect(secondEpisode).toContainText('Sound: Russian, English (commentary). Subtitles: English.');
    await expect(secondEpisode).toContainText('Its sound is not in the language set.');
    expect((await page.evaluate(sidewaysScroll)).overflow).toBeLessThanOrEqual(0);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await page.screenshot({ path: shotPath(testInfo, scheme, `copy-pack-scores-${width}`), fullPage: true });
    }
    await theme(page, 'light');
  }
  await page.setViewportSize(size);
});
