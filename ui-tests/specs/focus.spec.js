// Finding 9 of the audit: on the Settings page, a refused field that takes focus from the keyboard
// shows an outline at least 2 pixels wide in the accent colour, the focus ring every control shows.
// The box the stylesheet draws for a tick (finding 35 of the follow-up) shows the same ring, and
// under forced colours is the browser's own box again. Each spec keeps what it measured before its
// final assertion.
import { test, expect } from '@playwright/test';
import { keep, shotPath } from '../lib/measure.js';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

/** A colour as the page computes it, from a `#rrggbb` value or an `rgb()` one. */
function rgb(text) {
  const hex = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(text.trim());
  if (hex) return `rgb(${hex.slice(1).map((h) => parseInt(h, 16)).join(', ')})`;
  return text.trim();
}

test('finding 9: a refused Settings field focused from the keyboard has a 2 pixel outline in the accent colour', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  await page.getByLabel('Library scan interval, in seconds').fill('9');
  await page.getByRole('button', { name: 'Save advanced' }).click();
  const field = page.getByLabel('Library scan interval, in seconds');
  await expect(field).toHaveAttribute('aria-invalid', 'true');

  const measured = {};
  for (const scheme of ['light', 'dark']) {
    await page.emulateMedia({ colorScheme: scheme });
    // Focus comes from the keyboard: to the field before it, then Tab onto this one.
    await field.focus();
    await page.keyboard.press('Shift+Tab');
    await page.keyboard.press('Tab');
    await expect(field).toBeFocused();
    measured[scheme] = await field.evaluate((el) => {
      const cs = getComputedStyle(el);
      return {
        focusVisible: el.matches(':focus-visible'),
        outlineStyle: cs.outlineStyle,
        outlineWidth: cs.outlineWidth,
        outlineColor: cs.outlineColor,
        accent: getComputedStyle(document.documentElement).getPropertyValue('--accent').trim(),
        problem: getComputedStyle(document.documentElement).getPropertyValue('--problem').trim(),
      };
    });
  }
  await keep(testInfo, 'finding-9', measured);
  for (const m of Object.values(measured)) expect(m.focusVisible).toBe(true);
  for (const m of Object.values(measured)) {
    expect(m.outlineStyle).not.toBe('none');
    expect(parseFloat(m.outlineWidth)).toBeGreaterThanOrEqual(2);
    expect(m.outlineColor).toBe(rgb(m.accent));
  }
});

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

// Fix round 1 of task 11: the box the stylesheet draws (finding 35 of the follow-up) keeps the
// pages' focus ring, 2 pixels in the accent, at 3 to 1 or more against the page, in light and in
// dark. The iphone project keeps a picture of it.
test('finding 35 of the follow-up: a box focused from the keyboard has the 2 pixel ring in the accent, 3 to 1 against the page', async ({ page, context }, testInfo) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  const box = page.getByLabel('Clear the release search address');
  const measured = {};
  for (const scheme of ['light', 'dark']) {
    await page.emulateMedia({ colorScheme: scheme });
    await box.focus();
    await page.keyboard.press('Shift+Tab');
    await page.keyboard.press('Tab');
    await expect(box).toBeFocused();
    measured[scheme] = await box.evaluate((el) => {
      const cs = getComputedStyle(el);
      const probe = document.createElement('span');
      probe.style.setProperty('color', 'var(--bg)');
      document.body.append(probe);
      const paper = getComputedStyle(probe).color;
      probe.remove();
      return {
        focusVisible: el.matches(':focus-visible'),
        appearance: cs.appearance,
        outlineStyle: cs.outlineStyle,
        outlineWidth: cs.outlineWidth,
        outlineColor: cs.outlineColor,
        accent: getComputedStyle(document.documentElement).getPropertyValue('--accent').trim(),
        paper,
      };
    });
    measured[scheme].ratio = contrast(measured[scheme].outlineColor, measured[scheme].paper);
    if (testInfo.project.name === 'iphone') {
      const label = await page.locator('label.check').filter({ has: box }).boundingBox();
      await page.screenshot({
        path: shotPath(testInfo, scheme, 'settings-box-focus'),
        clip: { x: Math.max(0, label.x - 8), y: Math.max(0, label.y - 8), width: label.width + 16, height: label.height + 16 },
      });
    }
  }
  await keep(testInfo, 'followup-35-focus', measured);
  for (const [scheme, m] of Object.entries(measured)) {
    expect(m.appearance, scheme).toBe('none');
    expect(m.focusVisible, scheme).toBe(true);
    expect(m.outlineStyle, scheme).toBe('solid');
    expect(parseFloat(m.outlineWidth), scheme).toBeGreaterThanOrEqual(2);
    expect(m.outlineColor, scheme).toBe(rgb(m.accent));
    expect(m.ratio, scheme).toBeGreaterThanOrEqual(3);
  }
});

// Fix round 1 of task 11: under forced colours, as Windows' high contrast sets them, the box is the
// browser's own again, in the system's colours. Chromium is the engine that emulates forced colours.
test("finding 35 of the follow-up: under forced colours a box is the browser's own", async ({ page, context }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', 'Chromium emulates forced colours');
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  const box = page.getByLabel('Clear the release search address');
  const seen = {};
  for (const forcedColors of ['none', 'active']) {
    await page.emulateMedia({ forcedColors });
    seen[forcedColors] = await box.evaluate((el) => ({
      appearance: getComputedStyle(el).appearance,
      forced: matchMedia('(forced-colors: active)').matches,
    }));
  }
  await keep(testInfo, 'followup-35-forced', seen);
  expect(seen.none).toEqual({ appearance: 'none', forced: false });
  expect(seen.active).toEqual({ appearance: 'auto', forced: true });
});
