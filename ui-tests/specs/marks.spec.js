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
const RIBBONED = ['leaving', 'not_found', 'cannot_fetch', 'kept', 'waiting', 'fetching', 'collection'];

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
  // Every row form of the page, "Give them to" among them, lines up.
  const rows = page.locator('form.row');
  expect(await rows.count()).toBeGreaterThan(0);
  for (const row of await rows.all()) {
    for (const line of await groups(row)) {
      for (const one of line) expect(one, JSON.stringify(line)).toBe(line[0]);
    }
  }
  // Each user's row of the table, one for each user of the household: on a desktop each of its
  // forms that has a select or a text box has it side by side with its button, one height.
  const users = page.locator('table.list tbody tr');
  expect(await users.count()).toBe(Object.keys(s.users).length);
  for (const user of await users.all()) {
    const name = (await user.locator('td').first().innerText()).trim();
    let pairs = 0;
    for (const form of await user.locator('form.row').all()) {
      const control = (await form.locator('input:not([type="hidden"]), select').count()) > 0;
      const lines = await groups(form);
      const paired = lines.some((line) => line.length > 1);
      if (paired) pairs += 1;
      if (!isMobile && control) expect(paired, `${name}: ${JSON.stringify(lines)}`).toBe(true);
    }
    if (!isMobile) expect(pairs, name).toBeGreaterThan(0);
  }
});

test("a focused card name's ring stands a step of the scale off the outline of the poster above it", async ({ page, context }) => {
  await signIn(context, s, 'admin');
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    await page.goto(at(s, '/ui/library'));
    const name = page.locator('.titles .card.mine .name a').first();
    // Focus from the keyboard: to the element before it, then Tab onto the name.
    await name.focus();
    await page.keyboard.press('Shift+Tab');
    await page.keyboard.press('Tab');
    await expect(name).toBeFocused();
    const gap = await name.evaluate((a) => {
      const ring = getComputedStyle(a);
      const top = a.getBoundingClientRect().top - parseFloat(ring.outlineOffset) - parseFloat(ring.outlineWidth);
      const poster = a.closest('.card').querySelector('.poster');
      const line = getComputedStyle(poster);
      const bottom = poster.getBoundingClientRect().bottom + parseFloat(line.outlineOffset) + parseFloat(line.outlineWidth);
      const step = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--space-1')) * 16;
      return { between: top - bottom, step, focusVisible: a.matches(':focus-visible') };
    });
    expect(gap.focusVisible, scheme).toBe(true);
    expect(gap.between, `${scheme}: ${JSON.stringify(gap)}`).toBeGreaterThanOrEqual(gap.step);
  }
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

// The stylesheet draws the box (finding 35 of the follow-up), so a ticked box's fill and edge are in
// ink, and its tick in the page's colour, as words on a filled colour are.
test('a ticked box is in ink, in light and in dark', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/settings'));
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    const ink = await token(page, '--text');
    const paper = await token(page, '--bg');
    const ticked = page.locator('input[type="checkbox"]:checked').first();
    await expect(ticked).toBeVisible();
    const look = await ticked.evaluate((box) => ({
      fill: getComputedStyle(box).backgroundColor,
      edge: getComputedStyle(box).borderTopColor,
      tick: getComputedStyle(box, '::before').borderBottomColor,
    }));
    expect(look, scheme).toEqual({ fill: ink, edge: ink, tick: paper });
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
