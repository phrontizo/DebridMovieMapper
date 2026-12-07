// A Settings save that the page refuses marks the refused field and says why beside it.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';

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

// Fix round 1 of task 11 (F-I1): the stylesheet draws the box, so the rule that edges a refused
// field in the problem colour reaches a refused tick too, and its box is marked as a refused text
// box is, at 3 to 1 or more against the page.
test("a refused tick's words and its box's edge are in the problem colour, with the keyboard's focus and without it", async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  // A switch that deletes, turned on without the tick that says what it deletes was read.
  await page.getByLabel('Replace copies above the highest resolution').check();
  await page.getByRole('button', { name: 'Save upgrades and clean-up' }).click();
  const tick = page.getByLabel('I have read what replacing copies above the highest resolution deletes.');
  await expect(tick).toHaveAttribute('aria-invalid', 'true');
  const label = page.locator('label.check').filter({ has: tick });
  const other = page.locator('label.check').filter({ has: page.getByLabel('Prefer HDR') });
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

test("a switch's box is level with the first line of its label, on a phone too", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.setViewportSize({ width: 360, height: 800 });
  await page.goto(at(s, '/ui/settings'));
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
