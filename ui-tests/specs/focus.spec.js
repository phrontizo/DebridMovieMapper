// Finding 9 of the audit: on the Settings page, a refused field that takes focus from the keyboard
// shows an outline at least 2 pixels wide in the accent colour. The spec keeps what it measured
// and only then marks itself as expected to fail, until the task that mends the finding removes
// the mark.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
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
  test.fail(true, 'finding 9');
  for (const m of Object.values(measured)) {
    expect(m.outlineStyle).not.toBe('none');
    expect(parseFloat(m.outlineWidth)).toBeGreaterThanOrEqual(2);
    expect(m.outlineColor).toBe(rgb(m.accent));
  }
});
