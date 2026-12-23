// A Settings save that the page refuses marks the refused field and says why beside it. A change of
// the points that reaches copies in the library says what it does and asks before it is saved, and
// its four tables can be used on a window of 320 pixels.
import { test, expect } from '@playwright/test';
import { reachableControls, sidewaysScroll } from '../lib/inpage.js';
import { keep, shotPath } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';
import { askToChangeThePoints, theme } from '../lib/survey.js';

const s = scenario(test, 'household');

test('a refused save marks the refused field and says why beside it', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  const field = page.getByLabel('Library scan interval, in seconds');
  await field.fill('9');
  const saved = page.waitForResponse((r) => r.request().method() === 'POST');
  await page.getByRole('button', { name: 'Save advanced' }).click();
  expect((await saved).status()).toBe(400);

  const refused = page.getByLabel('Library scan interval, in seconds');
  await expect(refused).toHaveAttribute('aria-invalid', 'true');
  await expect(refused).toHaveValue('9');
  await expect(refused).toHaveAccessibleDescription(/Type a whole number of seconds, 10 or more\./);
  // The message is beside the field: in the same block, right after it.
  const block = page.locator('.field').filter({ has: refused });
  await expect(block.locator('.problem')).toHaveText('Type a whole number of seconds, 10 or more.');
  await expect(page.getByRole('alert')).toBeVisible();
  // The fields the save did not refuse are not marked.
  await expect(page.getByLabel('Watchlist interval, in seconds')).not.toHaveAttribute('aria-invalid', 'true');
});

/** The value of the token `name` as the page computes a colour, `rgb(r, g, b)`. */
async function token(page, name) {
  return page.evaluate((name) => {
    const probe = document.createElement('span');
    probe.style.setProperty('color', `var(${name})`);
    document.body.append(probe);
    const colour = getComputedStyle(probe).color;
    probe.remove();
    return colour;
  }, name);
}

/** The contrast of two colours as the page computes them, `rgb(r, g, b)` (WCAG 2). */
function contrast(a, b) {
  const lum = (text) => {
    const [r, g, bl] = text.match(/[\d.]+/g).slice(0, 3).map(Number).map((c) => {
      const v = c / 255;
      return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * bl;
  };
  const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

/**
 * Turn "Remove duplicates" off in a household of the test's own, whose Settings page then draws the
 * tick to turn it on again. Leaves the page there, and gives the tick.
 */
async function stopRemovingDuplicates(page, context) {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, '/ui/settings'));
  await page.getByLabel('Remove duplicates').uncheck();
  await page.getByRole('button', { name: 'Save upgrades and clean-up' }).click();
  const tick = page.getByLabel('I have read what removing duplicates deletes.');
  await tick.waitFor();
  return tick;
}

// Fix round 1 of task 11 (F-I1): the stylesheet draws the box, so the rule that edges a refused
// field in the problem colour reaches a refused tick too, and its box is marked as a refused text
// box is, at 3 to 1 or more against the page.
test("a refused tick's words and its box's edge are in the problem colour, with the keyboard's focus and without it", async ({ page, context }, testInfo) => {
  // A switch that deletes, turned on again without the tick that says what it deletes was read.
  const tick = await stopRemovingDuplicates(page, context);
  await page.getByLabel('Remove duplicates').check();
  await page.getByRole('button', { name: 'Save upgrades and clean-up' }).click();
  await expect(tick).toHaveAttribute('aria-invalid', 'true');
  const label = page.locator('label.check').filter({ has: tick });
  const other = page.locator('label.check').filter({ has: page.getByLabel('Clear the release search address') });
  const edges = {};
  for (const scheme of ['light', 'dark']) {
    await page.emulateMedia({ colorScheme: scheme });
    const problem = await token(page, '--problem');
    await page.locator('h1').click();
    expect(await label.evaluate((l) => getComputedStyle(l).color), scheme).toBe(problem);
    // The refused box's edge is in the problem colour, and stands out from the page.
    const edge = await tick.evaluate((t) => getComputedStyle(t).borderTopColor);
    const paper = await token(page, '--bg');
    edges[scheme] = { edge, problem, paper, ratio: contrast(edge, paper) };
    expect(edge, `${scheme}: the box's edge`).toBe(problem);
    expect(contrast(edge, paper), `${scheme}: the box's edge against the page`).toBeGreaterThanOrEqual(3);
    // A tick the save did not refuse keeps the text colour.
    expect(await other.evaluate((l) => getComputedStyle(l).color), scheme).toBe(await token(page, '--text'));
    await tick.focus();
    await page.keyboard.press('Shift+Tab');
    await page.keyboard.press('Tab');
    await expect(tick).toBeFocused();
    expect(await tick.evaluate((t) => t.matches(':focus-visible')), scheme).toBe(true);
    expect(await label.evaluate((l) => getComputedStyle(l).color), `${scheme}, focused`).toBe(problem);
  }
  await keep(testInfo, 'followup-35-refused-box', edges);
});

test('a change of the points says what it does to the library, and is saved once it is confirmed', async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, '/ui/settings'));
  await askToChangeThePoints(page);
  const counts = page.getByRole('main').getByRole('listitem');
  await expect(counts.first()).toHaveText(
    // One of the household's copies is of a title that is leaving, which DMM fetches nothing for.
    /^\d+ copies are of a kind you rule out\. DMM replaces \d+ of them when it finds a release you allow\.$/,
  );
  await expect(counts.nth(1)).toHaveText(/^\d+ copies lose points\.$/);
  await expect(page.getByText('Nothing in the library changes for a day')).toBeVisible();

  // The way back saves nothing.
  await page.getByRole('link', { name: 'Back to the settings' }).click();
  const height = page.getByRole('textbox', { name: /^1080p/ });
  await expect(height).toHaveValue('1080');

  // From the keyboard alone: the number, its tick, and the two buttons.
  await height.focus();
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.type('900');
  await page.keyboard.press('Tab');
  await page.keyboard.press('Space');
  await expect(page.getByRole('checkbox', { name: 'Never: 1080p' })).toBeChecked();
  await page.keyboard.press('Enter');
  await page.getByRole('heading', { level: 1, name: 'Change the points?' }).waitFor();
  const save = page.getByRole('button', { name: 'Save' });
  await save.focus();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('status')).toHaveText(/^The points are saved\./);
  await expect(height).toHaveValue('900');
  await expect(page.getByRole('checkbox', { name: 'Never: 1080p' })).toBeChecked();
});

test('the four tables of the points can be used on a window of 320 pixels', async ({ page, context }, testInfo) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  const size = page.viewportSize();
  const group = page.getByRole('region', { name: 'Points' });
  const measured = {};
  for (const width of [320, size.width]) {
    await page.setViewportSize({ width, height: size.height });
    await page.goto(at(h, '/ui/settings'));
    await page.getByRole('textbox', { name: /^AV1/ }).fill('many');
    await page.getByRole('button', { name: 'Save points' }).click();
    const refused = page.getByRole('textbox', { name: /^AV1/ });
    await expect(refused).toHaveAccessibleDescription(
      'Many players cannot play it. Type a whole number from -10,000 to 10,000.',
    );
    await expect(group.getByRole('table')).toHaveCount(4);
    // Not read through `group`: in Playwright 1.65.1 its Firefox crashes when one locator found by
    // the role of a region is both counted and read with `evaluateAll`, on any page.
    const rows = await page.locator('table.points tbody tr:not(.under)').evaluateAll((rows) =>
      rows.map((row) => {
        const [kind, number, never] = [...row.cells].map((cell) => cell.getBoundingClientRect());
        const box = row.querySelector('input[type="text"]').getBoundingClientRect();
        const tick = row.querySelector('label.cell').getBoundingClientRect();
        return {
          words: row.cells[0].textContent.trim(),
          kind: kind.width,
          number: box.width,
          tick: { width: tick.width, height: tick.height },
          inOrder: kind.right <= number.left + 0.5 && number.right <= never.left + 0.5,
        };
      }),
    );
    const sideways = await page.evaluate(sidewaysScroll);
    const unreached = (await page.evaluate(reachableControls)).filter((c) => !c.reached);
    measured[width] = { rows, sideways, unreached };
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      await group.screenshot({ path: shotPath(testInfo, scheme, `settings-points-group-${width}`) });
    }
    await theme(page, 'light');
    expect(rows).toHaveLength(20);
    for (const row of rows) {
      expect(row.inOrder, JSON.stringify(row)).toBe(true);
      expect(row.kind, JSON.stringify(row)).toBeGreaterThanOrEqual(80);
      // "-10000" fits, and the tick has a finger's width.
      expect(row.number, JSON.stringify(row)).toBeGreaterThanOrEqual(72);
      expect(row.tick.width, JSON.stringify(row)).toBeGreaterThanOrEqual(44);
    }
    expect(sideways.overflow).toBeLessThanOrEqual(0);
    expect(unreached).toEqual([]);
  }
  await page.setViewportSize({ width: 320, height: size.height });
  await page.goto(at(h, '/ui/settings'));
  await askToChangeThePoints(page);
  expect((await page.evaluate(sidewaysScroll)).overflow).toBeLessThanOrEqual(0);
  await page.screenshot({ path: shotPath(testInfo, 'light', 'settings-points-320'), fullPage: true });
  await page.setViewportSize(size);
  await keep(testInfo, 'points-320', measured);
});

test("a switch's box is level with the first line of its label, on a phone too", async ({ page, context }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  await stopRemovingDuplicates(page, context);
  const placed = await page.locator('.setting-fields label.check').evaluateAll((labels) =>
    labels.map((label) => {
      const box = label.querySelector('input').getBoundingClientRect();
      const words = document.createRange();
      words.setStart(label.querySelector('input').nextSibling, 0);
      words.setEndAfter(label.lastChild);
      const first = words.getClientRects()[0];
      const middle = first.top + first.height / 2;
      return {
        label: label.textContent.trim().slice(0, 40),
        lines: Math.round(words.getBoundingClientRect().height / first.height),
        level: box.top <= middle && middle <= box.bottom,
      };
    }),
  );
  expect(placed.length).toBeGreaterThan(0);
  // Some label wraps at this width, so the check reaches a box beside two lines.
  expect(placed.some((p) => p.lines > 1), JSON.stringify(placed)).toBe(true);
  for (const p of placed) expect(p.level, JSON.stringify(p)).toBe(true);
});
