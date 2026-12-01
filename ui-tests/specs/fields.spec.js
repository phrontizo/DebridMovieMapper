// Finding 22 of the audit: the rules of a settings field hold on setup's connections screen as on
// the Settings page. A text box is no wider there than on the Settings page, a group's fields no
// wider than a section of the Settings page, the "Set" badge has its frame, a caution note is in
// the caution colour, and a refused field carries its mark.
import { test, expect } from '@playwright/test';
import { keep } from '../lib/measure.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';
import { SETUP_ADMIN } from '../lib/setup.js';

const s = scenario(test, 'household');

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

/** What the marks of the field named `name` look like: its width, its badge and its edge. */
async function field(page, name) {
  const box = page.locator(`.field [name="${name}"]`);
  return box.evaluate((el) => {
    const cs = getComputedStyle(el);
    const badge = el.closest('.field').querySelector('.state');
    const b = badge && getComputedStyle(badge);
    return {
      width: Math.round(el.getBoundingClientRect().width),
      maxWidth: cs.maxWidth,
      badge: b && { style: b.borderTopStyle, width: b.borderTopWidth },
      border: cs.borderTopColor,
      outline: { style: cs.outlineStyle, width: cs.outlineWidth, colour: cs.outlineColor },
    };
  });
}

test("finding 22: setup's connections screen draws its fields as the Settings page does", async ({ page, context, isMobile }, testInfo) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  const settings = await field(page, 'token');
  const width = (selector) => page.locator(selector).first().evaluate((el) => Math.round(el.getBoundingClientRect().width));
  const section = await width('.settings section');

  await context.clearCookies();
  const setup = await start('setup');
  await page.goto(at(setup, '/ui/setup'));
  await page.getByLabel('Name').fill(SETUP_ADMIN.name);
  await page.getByLabel('Password', { exact: true }).fill(SETUP_ADMIN.password);
  await page.getByRole('button', { name: 'Next: connections' }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Connections' })).toBeVisible();
  const caution = page.locator('p.caution').first();
  const shown = {
    // A group's fields, and so its hints' lines, are no wider than a section of the Settings page.
    fields: await width('.setting-fields'),
    section,
    field: await field(page, 'token'),
    caution: await caution.evaluate((p) => ({ text: p.textContent, colour: getComputedStyle(p).color })),
    cautionToken: await token(page, '--caution'),
  };

  // A value the field refuses: the screen comes back with the field marked.
  await page.getByLabel('Time between release searches, in milliseconds').fill('soon');
  await page.getByRole('button', { name: 'Next: users' }).click();
  const refused = page.getByLabel('Time between release searches, in milliseconds');
  await expect(refused).toHaveAttribute('aria-invalid', 'true');
  // The mark is read with the focus elsewhere, since a focused field shows the focus ring instead.
  await page.locator('h1').click();
  const marked = await field(page, 'scraper_min_interval_ms');
  const problem = await token(page, '--problem');

  await keep(testInfo, 'finding-22', { settings, shown, marked, problem });
  // The field's rule holds on both pages. On a phone the Settings page's box narrows its field
  // further, so the widths themselves are compared on a desktop, where the rule alone sets them.
  expect(shown.field.maxWidth).toBe(settings.maxWidth);
  expect(shown.field.width).toBeLessThanOrEqual(parseFloat(settings.maxWidth));
  if (!isMobile) expect(shown.field.width).toBeLessThanOrEqual(settings.width);
  expect(shown.fields).toBeLessThanOrEqual(shown.section);
  expect(shown.field.badge).toEqual({ style: 'solid', width: '1px' });
  expect(shown.caution.colour).toBe(shown.cautionToken);
  expect(marked.border).toBe(problem);
  expect(marked.outline).toEqual({ style: 'solid', width: '1px', colour: problem });
});
