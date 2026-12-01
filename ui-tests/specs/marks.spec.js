// The marks the first review of the colour task asked for, as the browser paints them, in light and
// in dark: the outline of the viewer's own titles stands off the poster and is absent from My
// watchlist; a title's page carries its card's ribbon; a row's text box or select and its button
// are one height; a ticked box is in ink; and the move confirmation's caution is in the caution
// colour.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';
import { theme } from '../lib/survey.js';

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

test("the outline of the viewer's own titles stands off the poster, and My watchlist has none", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    await page.goto(at(s, '/ui/library'));
    const accent = await token(page, '--accent');
    const mine = await page.locator('.titles .card.mine .poster').evaluateAll((posters) =>
      posters.map((p) => {
        const cs = getComputedStyle(p);
        return { style: cs.outlineStyle, width: cs.outlineWidth, offset: cs.outlineOffset, colour: cs.outlineColor };
      }),
    );
    expect(mine.length, scheme).toBeGreaterThan(0);
    for (const m of mine) expect(m, scheme).toEqual({ style: 'solid', width: '2px', offset: '2px', colour: accent });
    const others = await page.locator('.titles .card:not(.mine) .poster').evaluateAll((posters) =>
      posters.map((p) => getComputedStyle(p).outlineStyle),
    );
    expect(others.length, scheme).toBeGreaterThan(0);
    for (const o of others) expect(o, scheme).toBe('none');

    await page.goto(at(s, '/ui/watchlist'));
    const listed = await page.locator('.titles .card .poster').evaluateAll((posters) =>
      posters.map((p) => getComputedStyle(p).outlineStyle),
    );
    expect(listed.length, scheme).toBeGreaterThan(0);
    for (const o of listed) expect(o, scheme).toBe('none');
  }
});

test("a title's page carries the ribbon its card carries, on its poster", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({ has: page.getByRole('heading', { name: new RegExp(`^${s.titles.leaving.name}\\b`) }) });
  const want = await card.locator('.ribbon').evaluate((r) => ({ text: r.textContent, background: getComputedStyle(r).backgroundColor }));
  await page.goto(at(s, s.titles.leaving.path));
  const ribbon = page.locator('.title-page .poster .ribbon');
  await expect(ribbon).toBeVisible();
  expect(await ribbon.evaluate((r) => ({ text: r.textContent, background: getComputedStyle(r).backgroundColor }))).toEqual(want);
});

test("a row's text box or select and the button beside it are one height", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  // The heights of a row's controls, line by line: on a phone a narrow cell wraps a users row's
  // button under its select, and only controls side by side need to line up.
  const lines = async (row) =>
    row.evaluate((form) => {
      const byTop = new Map();
      for (const c of form.querySelectorAll('input:not([type="hidden"]), select, button')) {
        const r = c.getBoundingClientRect();
        const top = Math.round(r.top);
        byTop.set(top, [...(byTop.get(top) ?? []), Math.round(r.height)]);
      }
      return [...byTop.values()];
    });
  await page.goto(at(s, '/ui/search'));
  const search = await lines(page.locator('form.search'));
  expect(search).toHaveLength(1);
  expect(search[0]).toHaveLength(2);
  expect(search[0][0]).toBe(search[0][1]);
  await page.goto(at(s, '/ui/users'));
  const rows = page.locator('form.row');
  expect(await rows.count()).toBeGreaterThan(0);
  for (const row of await rows.all()) {
    for (const line of await lines(row)) {
      for (const one of line) expect(one, JSON.stringify(line)).toBe(line[0]);
    }
  }
});

test('a ticked box is in ink, in light and in dark', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    const ink = await token(page, '--text');
    const ticked = page.locator('input[type="checkbox"]:checked').first();
    await expect(ticked).toBeVisible();
    expect(await ticked.evaluate((box) => getComputedStyle(box).accentColor), scheme).toBe(ink);
  }
});

test("the move confirmation's caution is in the caution colour", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  await page.getByLabel('API token').fill(s.another_account_token);
  // The stored release search address can hold the old token, so a new token needs it cleared.
  await page.getByLabel('Clear the release search address').check();
  await page.getByRole('button', { name: 'Save debrid service and release search' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Move the library to another account?');
  const caution = page.locator('.settings > .caution');
  await expect(caution).toBeVisible();
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    expect(await caution.evaluate((p) => getComputedStyle(p).color), scheme).toBe(await token(page, '--caution'));
  }
});
