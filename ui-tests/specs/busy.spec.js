// Finding 6 of the audit: a form that waits on another service says so while it waits. The button
// pressed shows the words its form carries (`data-busy`), keeps its size, its edge and the contrast
// of its words, and cannot be pressed again; the form is marked busy for assistive technology; the
// request carries the pressed button's name and value; and a page the browser's history brings back
// has its buttons as they were. Then every form of every page the survey visits is held to the
// list of forms that wait, and every button has a plain pressed state. Each spec keeps what it
// measured before its final assertion.
//
// While a navigation the suite holds is on its way, Chromium answers nothing from the page, not an
// evaluation, a change of theme nor a screenshot; Firefox and WebKit answer all three. So a press
// that is sent is measured from inside the page, as app.js leaves it, and reported in a console
// message ([`recordOnSend`]); and the look of the waiting state in each theme, and the screenshots,
// come from a press whose sending the spec cancels once app.js has handled it ([`cancelNextSend`]).
import { test, expect } from '@playwright/test';
import { buttonLook } from '../lib/inpage.js';
import { keep, shotPath } from '../lib/measure.js';
import { at, signIn, start } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage, theme } from '../lib/survey.js';
import { walkSetup } from '../lib/setup.js';

/**
 * Hold every request to `pattern` at the browser until `release` is called, and keep the body of
 * each. `first` settles once the first one has arrived.
 */
async function hold(page, pattern) {
  const sent = [];
  let arrived;
  const first = new Promise((done) => {
    arrived = done;
  });
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  await page.route(pattern, async (route) => {
    sent.push(route.request().postData() ?? '');
    arrived();
    await released;
    await route.continue().catch(() => {});
  });
  return { sent, first, release };
}

/**
 * Press `button` through the pointer, at the middle of its box, which `box` gives while the page
 * waits for a navigation: a locator, and so its click, would wait for the page the press leads to.
 */
async function press(page, button, box = null) {
  if (!box) {
    await button.scrollIntoViewIfNeeded();
    box = await button.boundingBox();
  }
  await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  return box;
}

/**
 * Make [`buttonLook`] callable from inside every page `page` loads from now on, as
 * `window.dmmButtonLook`. An init script runs outside the page's content security policy.
 */
async function lookFromInside(page) {
  await page.addInitScript({ content: `window.dmmButtonLook = ${buttonLook.toString()};` });
}

/**
 * When the next form is sent, once app.js has handled the press, look at each button
 * `selectors` names from inside the page and report it in a console message. Resolves, once the
 * listener is in the page, with `{ looks }`, a promise of the looks by the keys of `selectors`.
 * Needs [`lookFromInside`] before the page was loaded.
 */
async function recordOnSend(page, selectors) {
  const seen = new Promise((done) => {
    const heard = (message) => {
      const text = message.text();
      if (!text.startsWith('dmm-look:')) return;
      page.off('console', heard);
      done(JSON.parse(text.slice('dmm-look:'.length)));
    };
    page.on('console', heard);
  });
  await page.evaluate((selectors) => {
    // The window hears a submit after the document, where app.js listens.
    window.addEventListener(
      'submit',
      () => {
        const looks = Object.fromEntries(Object.entries(selectors).map(([key, s]) => [key, window.dmmButtonLook(s)]));
        console.log(`dmm-look:${JSON.stringify(looks)}`);
      },
      { once: true },
    );
  }, selectors);
  return { looks: seen };
}

/** Cancel the next form's sending once app.js has handled the press, so the page stays waiting. */
async function cancelNextSend(page) {
  await page.evaluate(() => {
    window.addEventListener('submit', (event) => event.preventDefault(), { once: true });
  });
}

/** The least height of what can be pressed, in this project. */
const target = (isMobile) => (isMobile ? 44 : 32);

test('finding 6: "Link" says it is linking while Jellyfin answers, keeps its size, and is sent once', async ({ page, context, isMobile }, testInfo) => {
  const s = await start('household-jellyfin');
  await signIn(context, s, 'admin');
  await lookFromInside(page);
  const member = s.users.member.name;
  const account = s.jellyfin.accounts[member];
  const select = page.getByLabel(`Jellyfin account of ${member}`);
  const form = page.locator('form.row').filter({ has: select });
  const button = form.locator('button');

  // The look of the waiting state in each theme, on a press whose sending is cancelled.
  await page.goto(at(s, '/ui/users'));
  await select.selectOption({ label: account });
  const rest = await button.evaluate(buttonLook);
  await cancelNextSend(page);
  await press(page, button);
  await expect(form).toHaveAttribute('aria-busy', 'true');
  await expect(form.getByRole('button', { name: 'Linking…' })).toBeVisible();
  const busy = {};
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    busy[scheme] = await button.evaluate(buttonLook);
    // The window, where the press left the button.
    await page.screenshot({ path: shotPath(testInfo, scheme, 'users-jellyfin-linking') });
  }
  await theme(page, 'light');
  // A page the browser brings back from its back-forward cache shows its buttons as before the
  // press. Not every engine keeps such a page, so the event it sends is sent here as well.
  await page.evaluate(() => window.dispatchEvent(new Event('pageshow')));
  const shownAgain = await button.evaluate(buttonLook);

  // The press that is sent, measured as it is sent; a second press while it is on its way sends
  // nothing.
  await page.goto(at(s, '/ui/users'));
  await select.selectOption({ label: account });
  // A mark on the page as it is now, which a page the history restores still has.
  await page.evaluate(() => {
    window.dmmBeforePress = true;
  });
  const selector = `form[action="${await form.getAttribute('action')}"] button`;
  const recorded = await recordOnSend(page, { link: selector });
  const held = await hold(page, '**/ui/users/*/link');
  const box = await press(page, button);
  await held.first;
  const sending = (await recorded.looks).link;
  await press(page, button, box);
  held.release();
  await expect(page.getByRole('status')).toHaveText(new RegExp(`^${member} is linked to Jellyfin\\.`));
  await page.unroute('**/ui/users/*/link');

  // Back in the history, the button has its own words and can be pressed.
  await page.goBack();
  await expect(page).toHaveURL(at(s, '/ui/users'));
  const restored = await page.evaluate(() => window.dmmBeforePress === true);
  const back = await button.evaluate(buttonLook);
  const again = await hold(page, '**/ui/users/*/link');
  await press(page, button);
  await again.first;
  again.release();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Users');

  await keep(testInfo, 'finding-6', { rest, busy, sending, shownAgain, back, restoredFromCache: restored, sent: held.sent });
  for (const [where, look] of Object.entries({ ...busy, sending })) {
    expect(look.words, where).toBe('Linking…');
    expect(look.disabled, where).toBe('true');
    expect(look.formBusy, where).toBe('true');
    // Nothing beside it moves: the same box, in the same place.
    expect(look.width, where).toBeCloseTo(rest.width, 1);
    expect(look.height, where).toBeCloseTo(rest.height, 1);
    expect(look.left, where).toBeCloseTo(rest.left, 1);
    expect(look.height, where).toBeGreaterThanOrEqual(target(isMobile));
    expect(look.wordsRatio, where).toBeGreaterThanOrEqual(4.5);
    expect(look.edgeRatio, where).toBeGreaterThanOrEqual(3);
    expect(look.transform, where).toBe('none');
  }
  expect(held.sent).toHaveLength(1);
  expect(held.sent[0]).toContain(`jellyfin=jf-${account}`);
  for (const look of [shownAgain, back]) {
    expect(look.words).toBe('Link');
    expect(look.disabled).toBeNull();
    expect(look.formBusy).toBeNull();
    expect(look.width).toBeCloseTo(rest.width, 1);
  }
  expect(again.sent).toHaveLength(1);
});

test('finding 6: of two submit buttons the one pressed says it is saving, and the request carries its value', async ({ page }, testInfo) => {
  const s = await start('setup');
  await lookFromInside(page);
  await walkSetup(page, s, async () => {}, 'setup-library');
  const form = 'form[action="/ui/setup/library"]';
  const selectors = { mine: `${form} button[value="mine"]`, next: `${form} button[value="next"]` };
  const mine = page.locator(selectors.mine);
  const next = page.locator(selectors.next);
  await expect(mine).toHaveAccessibleName('Put everything with no list on mine');
  await expect(next).toHaveAccessibleName('Next: finished titles');
  const rest = { mine: await mine.evaluate(buttonLook), next: await next.evaluate(buttonLook) };
  const nextBox = await next.boundingBox();

  const recorded = await recordOnSend(page, selectors);
  const held = await hold(page, '**/ui/setup/library');
  await press(page, mine);
  await held.first;
  const busy = await recorded.looks;
  // The other button cannot be pressed either: a press of it sends nothing.
  await press(page, next, nextBox);
  held.release();
  await expect(page.locator('[aria-current="step"]')).toHaveText(/^\d+ Existing library$/);
  await page.unroute('**/ui/setup/library');

  const recordedNext = await recordOnSend(page, selectors);
  const after = await hold(page, '**/ui/setup/library');
  await press(page, next);
  await after.first;
  const nextBusy = (await recordedNext.looks).next;
  after.release();
  await expect(page.locator('[aria-current="step"]')).toHaveText(/^\d+ Finished titles$/);

  await keep(testInfo, 'finding-6-two-buttons', { rest, busy, nextBusy, sent: [...held.sent, ...after.sent] });
  expect(held.sent).toHaveLength(1);
  expect(held.sent[0]).toMatch(/(^|&)action=mine(&|$)/);
  expect(after.sent).toHaveLength(1);
  expect(after.sent[0]).toMatch(/(^|&)action=next(&|$)/);
  // The pressed button shows the form's words; the other keeps its own.
  expect(busy.mine.words).toBe('Saving…');
  expect(busy.next.words).toBe('Next: finished titles');
  for (const key of ['mine', 'next']) {
    expect(busy[key].disabled, key).toBe('true');
    expect(busy[key].formBusy, key).toBe('true');
    expect(busy[key].width, key).toBeCloseTo(rest[key].width, 1);
    expect(busy[key].height, key).toBeCloseTo(rest[key].height, 1);
    expect(busy[key].left, key).toBeCloseTo(rest[key].left, 1);
  }
  expect(nextBusy.words).toBe('Saving…');
  expect(nextBusy.width).toBeCloseTo(rest.next.width, 1);
});

/**
 * The words a form shows while it waits, as `docs/modules/ui.md` lists the forms that wait on
 * another service, or `null` for a form that does not. A form's words are the same whichever of its
 * buttons is pressed.
 */
function waitsWith(form) {
  const { method, action, jellyfin, labels } = form;
  if (method === 'GET') return action === '/ui/search' ? 'Searching…' : null;
  if (action === '/ui/signin') return 'Signing in…';
  if (action === '/ui/list/add') return labels.includes('Put back') ? 'Putting back…' : 'Adding…';
  if (/^\/ui\/settings\/(debrid|tmdb|jellyfin)$/.test(action)) return 'Testing and saving…';
  if (action === '/ui/settings/confirm') return 'Moving…';
  // Adding a user waits on Jellyfin only where a Jellyfin account can be chosen.
  if (action === '/ui/users/add') return jellyfin ? 'Adding…' : null;
  if (/^\/ui\/users\/[0-9a-f]{16}\/link$/.test(action)) return 'Linking…';
  if (action === '/ui/setup/admin') return jellyfin ? 'Saving…' : null;
  if (action === '/ui/setup/users/add') return jellyfin ? 'Adding…' : null;
  if (action === '/ui/setup/connections') return 'Testing the connections…';
  if (action === '/ui/setup/library' || action === '/ui/setup/finished') return 'Saving…';
  if (action === '/ui/setup/confirm') return 'Finishing setup…';
  return null;
}

test('finding 6: every form that waits on another service carries its words, and no other form does', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const household = await start('household');
  const wrong = [];
  const seen = {};
  await surveyEveryPage(page, context, household, async (name) => {
    // A form's `action` is read from its attribute: a button named "action", as setup's library
    // step has, takes the place of the form's own property.
    const forms = await page.evaluate(() =>
      [...document.forms].map((f) => ({
        method: (f.getAttribute('method') ?? 'get').toUpperCase(),
        action: new URL(f.getAttribute('action') ?? '', location.href).pathname,
        busy: f.getAttribute('data-busy'),
        jellyfin: !!f.querySelector('select[name="jellyfin"]'),
        labels: [...f.querySelectorAll('button')].map((b) => {
          const copy = b.cloneNode(true);
          copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
          return copy.textContent.trim();
        }),
      })),
    );
    for (const form of forms) {
      const want = waitsWith(form);
      const rule = `${form.method} ${form.action.replace(/[0-9a-f]{16}/, '{id}')}${want ? ` ${want}` : ''}`;
      seen[rule] = (seen[rule] ?? 0) + 1;
      if (form.busy !== want) wrong.push({ page: name, ...form, want });
    }
  });
  await keep(testInfo, 'finding-6-forms', { seen, wrong });
  // The forms that wait which the survey draws: every one but setup's two that wait only with
  // Jellyfin, which the setup scenario does not have.
  for (const rule of [
    'GET /ui/search Searching…',
    'POST /ui/signin Signing in…',
    'POST /ui/list/add Adding…',
    'POST /ui/list/add Putting back…',
    'POST /ui/settings/debrid Testing and saving…',
    'POST /ui/settings/tmdb Testing and saving…',
    'POST /ui/settings/jellyfin Testing and saving…',
    'POST /ui/settings/confirm Moving…',
    'POST /ui/users/add Adding…',
    'POST /ui/users/{id}/link Linking…',
    'POST /ui/setup/connections Testing the connections…',
    'POST /ui/setup/library Saving…',
    'POST /ui/setup/finished Saving…',
    'POST /ui/setup/confirm Finishing setup…',
  ]) {
    expect(seen[rule] ?? 0, rule).toBeGreaterThan(0);
  }
  expect(wrong).toEqual([]);
});

/** The value of the token `name` as the page computes a colour, as `buttonLook` writes it. */
async function tokenHex(page, name) {
  return page.evaluate((name) => {
    const probe = document.createElement('span');
    probe.style.setProperty('color', `var(${name})`);
    document.body.append(probe);
    const colour = getComputedStyle(probe).color;
    probe.remove();
    const v = colour.match(/\d+(\.\d+)?/g).slice(0, 3).map(Number);
    return `#${v.map((c) => Math.round(c).toString(16).padStart(2, '0')).join('')}`;
  }, name);
}

test('every button has a plain pressed state, from the tokens, that moves nothing', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  const buttons = {
    filled: page.locator('form.search button'),
    plain: page.locator('.titles .card .buttons button').first(),
    view: page.locator('.view-switch button[data-view="rows"]'),
  };
  const looks = {};
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    const want = { fill: await tokenHex(page, '--bg-bar'), ink: await tokenHex(page, '--text') };
    for (const [kind, button] of Object.entries(buttons)) {
      await button.scrollIntoViewIfNeeded();
      const rest = await button.evaluate(buttonLook);
      const box = await button.boundingBox();
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down();
      const pressed = await button.evaluate(buttonLook);
      // Let go away from the button, so the press does nothing.
      await page.mouse.move(1, 1);
      await page.mouse.up();
      looks[`${kind} ${scheme}`] = { want, rest, pressed };
    }
  }
  await theme(page, 'light');
  await keep(testInfo, 'pressed', looks);
  expect(Object.keys(looks)).toHaveLength(6);
  for (const [where, { want, rest, pressed }] of Object.entries(looks)) {
    expect(pressed.fill, where).toBe(want.fill);
    expect(pressed.ink, where).toBe(want.ink);
    expect(pressed.wordsRatio, where).toBeGreaterThanOrEqual(4.5);
    expect(pressed.edgeRatio, where).toBeGreaterThanOrEqual(3);
    expect(pressed.transform, where).toBe('none');
    for (const side of ['left', 'top', 'width', 'height']) expect(pressed[side], `${where} ${side}`).toBeCloseTo(rest[side], 1);
  }
});
