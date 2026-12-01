// The marks the first review of the colour task asked for, as the browser paints them, in light and
// in dark: the outline of the viewer's own titles is one pixel wide, stands off the poster and is
// absent from My watchlist; a title's page carries its card's ribbon; a row's text box or select
// and its button are one height, and a label in a row is level with its control; a ticked box is
// in ink; and the move confirmation's caution is in the caution colour.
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
    // One pixel, so it is not the focus ring, which is two.
    for (const m of mine) expect(m, scheme).toEqual({ style: 'solid', width: '1px', offset: '2px', colour: accent });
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

// The titles whose card carries a ribbon, one of each kind.
const RIBBONED = ['leaving', 'not_found', 'kept', 'fetching', 'collection'];

test("a title's page carries the ribbon its card carries, on its poster, in light and in dark", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const read = (r) => ({ text: r.textContent, background: getComputedStyle(r).backgroundColor, colour: getComputedStyle(r).color });
  let compared = 0;
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    for (const key of RIBBONED) {
      await page.goto(at(s, '/ui/library'));
      const card = page.locator('article.card').filter({ has: page.locator(`.name a[href="${s.titles[key].path}"]`) });
      await expect(card, key).toHaveCount(1);
      const want = await card.locator('.ribbon').evaluate(read);
      await page.goto(at(s, s.titles[key].path));
      const ribbon = page.locator('.title-page .poster .ribbon');
      await expect(ribbon, key).toBeVisible();
      expect(await ribbon.evaluate(read), `${key} in ${scheme}`).toEqual(want);
      compared += 1;
    }
  }
  expect(compared).toBe(2 * RIBBONED.length);
});

test("a row's text box or select and the button beside it are one height", async ({ page, context, isMobile }) => {
  await signIn(context, s, 'admin');
  // The heights of a row's controls, in groups of those whose tops and bottoms overlap, which
  // share a line: on a phone a narrow block can wrap a button under its select, and only controls
  // side by side need to line up.
  const groups = async (row) =>
    row.evaluate((form) => {
      const boxes = [...form.querySelectorAll('input:not([type="hidden"]), select, button')]
        .map((c) => c.getBoundingClientRect())
        .filter((r) => r.height > 0)
        .map((r) => ({ top: r.top, bottom: r.bottom, height: Math.round(r.height * 10) / 10 }))
        .sort((a, b) => a.top - b.top);
      const found = [];
      for (const box of boxes) {
        const line = found.find((g) => g.some((o) => box.top < o.bottom && o.top < box.bottom));
        if (line) line.push(box);
        else found.push([box]);
      }
      return found.map((g) => g.map((b) => b.height));
    });
  await page.goto(at(s, '/ui/search'));
  const search = await groups(page.locator('form.search'));
  expect(search).toHaveLength(1);
  expect(search[0]).toHaveLength(2);
  expect(search[0][0]).toBe(search[0][1]);
  await page.goto(at(s, '/ui/users'));
  const rows = page.locator('form.row');
  expect(await rows.count()).toBeGreaterThan(0);
  let pairs = 0;
  for (const row of await rows.all()) {
    for (const line of await groups(row)) {
      if (line.length > 1) pairs += 1;
      for (const one of line) expect(one, JSON.stringify(line)).toBe(line[0]);
    }
  }
  // On a desktop every users row has its control and its button side by side.
  if (!isMobile) expect(pairs).toBeGreaterThan(0);
});

test("a label in a row has its words level with its control's", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/users'));
  const row = page.locator('form.row').filter({ has: page.getByLabel('Give them to') });
  const centres = await row.evaluate((form) => {
    const label = form.querySelector('label');
    const words = document.createRange();
    words.selectNodeContents(label);
    const w = words.getBoundingClientRect();
    const select = form.querySelector('select').getBoundingClientRect();
    return { words: w.top + w.height / 2, select: select.top + select.height / 2 };
  });
  expect(Math.abs(centres.words - centres.select), JSON.stringify(centres)).toBeLessThanOrEqual(2);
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
