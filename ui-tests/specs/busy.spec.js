// Finding 6 of the audit: a form that waits on another service says so while it waits. The button
// pressed shows the words its form carries (`data-busy`) and cannot be pressed again; at rest it is
// as wide as its own words need, and while it waits it keeps at least that width, its height and
// its line, and grows by the difference when its waiting words are longer, its left edge moving
// only where a text box or a select of its form gives way, and in a table only inside its own form,
// so that no column of the table moves; the form is marked
// busy for assistive technology; the request carries the pressed button's name and value; and only
// a page the browser brings back from its back-forward cache has its buttons put back. Then every
// form of every page the survey visits is held to two lists, the forms that wait and the forms that
// do not, every waiting button is measured at every width of the suite, and every button has a
// plain pressed state. Each spec keeps what it measured before its final assertion.
//
// While a navigation the suite holds is on its way, Chromium answers nothing from the page, not an
// evaluation, a change of theme nor a screenshot; Firefox and WebKit answer all three. So a press
// that is sent is measured from inside the page, as app.js leaves it, and reported in a console
// message ([`recordOnSend`]); and the look of the waiting state in each theme, and the screenshots,
// come from a press whose sending the spec cancels once app.js has handled it ([`cancelNextSend`]).
import { test, expect } from '@playwright/test';
import { buttonLook, waitingGrowth } from '../lib/inpage.js';
import { keep, shotPath } from '../lib/measure.js';
import { BROKEN_POSTER } from '../lib/pages.js';
import { at, signIn, start } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, askForEveryImage, surveyEveryPage, theme } from '../lib/survey.js';
import { walkSetup } from '../lib/setup.js';
import { watchPage } from '../lib/watch.js';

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
 * `window.dmmButtonLook`, and report in a console message the button each click lands on, by its
 * value or its words. An init script runs outside the page's content security policy.
 */
async function lookFromInside(page) {
  await page.addInitScript({ content: `window.dmmButtonLook = ${buttonLook.toString()};` });
  await page.addInitScript(() => {
    document.addEventListener(
      'click',
      (event) => {
        const button = event.target.closest?.('button');
        console.log(`dmm-click:${button ? button.value || button.textContent.trim() : event.target.tagName}`);
      },
      true,
    );
  });
}

/** The buttons the clicks on `page` landed on, as [`lookFromInside`] reports them. */
function clicksOn(page) {
  const clicks = [];
  page.on('console', (message) => {
    const text = message.text();
    if (text.startsWith('dmm-click:')) clicks.push(text.slice('dmm-click:'.length));
  });
  return clicks;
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

/** Send `page` the event a page shown again sends: from the back-forward cache with `persisted`. */
async function pageshow(page, persisted) {
  await page.evaluate((persisted) => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted })), persisted);
}

/** The top of each of `selectors`' elements in the page, rounded, to see whether one changes line. */
async function linesOf(page, selectors) {
  return page.evaluate(
    (selectors) => selectors.map((s) => Math.round(document.querySelector(s).getBoundingClientRect().top + window.scrollY)),
    selectors,
  );
}

/** The least height of what can be pressed, in this project. */
const target = (isMobile) => (isMobile ? 44 : 32);

/** Where each cell of each row of the page's tables starts, rounded to a tenth of a pixel. */
function cellStarts() {
  return [...document.querySelectorAll('table tr')].map((tr) =>
    [...tr.cells].map((cell) => Math.round(cell.getBoundingClientRect().left * 10) / 10),
  );
}

/** The cells of `now` that start more than half a pixel from where they start in `then`. */
function cellsMoved(then, now) {
  const moved = [];
  then.forEach((row, r) =>
    row.forEach((left, c) => {
      const there = now[r]?.[c];
      if (there === undefined || Math.abs(there - left) > 0.5) moved.push({ row: r, cell: c, rest: left, waiting: there ?? null });
    }),
  );
  return moved;
}

test('finding 6: "Link" says it is saving while Jellyfin answers, grows by its words, and is sent once', async ({ page, context, isMobile }, testInfo) => {
  const s = await start('household-jellyfin');
  await signIn(context, s, 'admin');
  const member = s.users.member.name;
  const account = s.jellyfin.accounts[member];
  const select = page.getByLabel(`Jellyfin account of ${member}`);
  const form = page.locator('form.row').filter({ has: select });
  const button = form.locator('button');

  // At rest the button is as wide as without the script, which keeps no room for its waiting words.
  const plain = await context.newPage();
  await plain.route('**/ui/static/app.js*', (route) => route.abort());
  await plain.goto(at(s, '/ui/users'));
  const withoutScript = await plain.getByLabel(`Jellyfin account of ${member}`).locator('xpath=..').locator('button').evaluate(buttonLook);
  await plain.close();

  // The screenshots of the waiting state, on a page of their own: in WebKit Playwright's screenshot
  // adds a style element of its own, which the page's policy refuses, and the watch below would
  // take that for the page's fault.
  const shots = await context.newPage();
  await shots.goto(at(s, '/ui/users'));
  await shots.getByLabel(`Jellyfin account of ${member}`).selectOption({ label: account });
  await cancelNextSend(shots);
  await press(shots, shots.getByLabel(`Jellyfin account of ${member}`).locator('xpath=..').locator('button'));
  await expect(shots.locator('form[aria-busy="true"]')).toHaveCount(1);
  for (const scheme of ['light', 'dark']) {
    await theme(shots, scheme);
    // The window, where the press left the button.
    await shots.screenshot({ path: shotPath(testInfo, scheme, 'users-jellyfin-linking') });
  }
  await shots.close();

  // Every press below is made under the watch for violations of the content security policy: the
  // script sets the button's least width and height as properties of its style.
  const problems = await watchPage(page);
  await lookFromInside(page);
  await page.goto(at(s, '/ui/users'));
  await select.selectOption({ label: account });
  const action = await form.getAttribute('action');
  const selector = `form[action="${action}"] button`;
  const row = [`form[action="${action}"] select`, selector];
  const rest = await button.evaluate(buttonLook);
  const restLines = await linesOf(page, row);
  const restCells = await page.evaluate(cellStarts);

  // The look of the waiting state in each theme, on a press whose sending is cancelled.
  await cancelNextSend(page);
  await press(page, button);
  await expect(form).toHaveAttribute('aria-busy', 'true');
  await expect(form.getByRole('button', { name: 'Saving…' })).toBeVisible();
  const busy = {};
  for (const scheme of ['light', 'dark']) {
    await theme(page, scheme);
    busy[scheme] = await button.evaluate(buttonLook);
  }
  await theme(page, 'light');
  const busyLines = await linesOf(page, row);
  const busyCells = await page.evaluate(cellStarts);
  // The page's own `pageshow`, as at the end of its first load, leaves the form waiting.
  await pageshow(page, false);
  const afterFirstShow = await button.evaluate(buttonLook);
  // A page the browser brings back from its back-forward cache shows its buttons as before the
  // press, and its form can be sent again. Not every engine keeps such a page, so the event it
  // sends is sent here.
  await pageshow(page, true);
  const shownAgain = await button.evaluate(buttonLook);

  // That press, which is sent, is measured as it is sent; a second press while it is on its way
  // sends nothing.
  await page.evaluate(() => {
    // A mark on the page as it is now, which a page the history restores still has.
    window.dmmBeforePress = true;
  });
  const recorded = await recordOnSend(page, { link: selector });
  const held = await hold(page, '**/ui/users/*/link');
  const box = await press(page, button);
  await held.first;
  const sending = (await recorded.looks).link;
  await press(page, button, box);
  await expect.poll(() => held.sent.length, { timeout: 2_000 }).toBe(2).catch(() => {});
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

  await keep(testInfo, 'finding-6', {
    withoutScript,
    rest,
    busy,
    afterFirstShow,
    sending,
    shownAgain,
    back,
    lines: { rest: restLines, busy: busyLines },
    cells: { rest: restCells, busy: busyCells, moved: cellsMoved(restCells, busyCells) },
    restoredFromCache: restored,
    sent: held.sent,
    problems,
  });
  // No engine refused the least width set from the script, nor anything else.
  expect(problems).toEqual([]);
  expect(rest.width).toBeCloseTo(withoutScript.width, 1);
  expect(rest.words).toBe('Link');
  expect(rest.ownMinWidth).toBe('');
  for (const [where, look] of Object.entries({ ...busy, afterFirstShow, sending })) {
    expect(look.words, where).toBe('Saving…');
    expect(look.disabled, where).toBe('true');
    expect(look.formBusy, where).toBe('true');
    // It keeps its height and grows to fit its waiting words. The select at its left gives way
    // inside the form: its left edge moves only leftward, by no more than it grew.
    expect(look.width, where).toBeGreaterThanOrEqual(rest.width - 0.5);
    expect(look.height, where).toBeCloseTo(rest.height, 1);
    expect(look.left, where).toBeLessThanOrEqual(rest.left + 0.5);
    expect(rest.left - look.left, where).toBeLessThanOrEqual(look.width - rest.width + 0.5);
    expect(look.height, where).toBeGreaterThanOrEqual(target(isMobile));
    expect(look.wordsRatio, where).toBeGreaterThanOrEqual(4.5);
    expect(look.edgeRatio, where).toBeGreaterThanOrEqual(3);
    expect(look.transform, where).toBe('none');
  }
  // Nothing in the row went to another line.
  expect(busyLines).toEqual(restLines);
  // At a desktop's width, where the users table is a table, no column starts anywhere else: the
  // form keeps its width and the select beside the button gives way inside it.
  if (!isMobile) {
    expect(restCells.length).toBeGreaterThan(1);
    expect(cellsMoved(restCells, busyCells)).toEqual([]);
  }
  expect(held.sent).toHaveLength(1);
  expect(held.sent[0]).toContain(`jellyfin=jf-${account}`);
  for (const look of [shownAgain, back]) {
    expect(look.words).toBe('Link');
    expect(look.disabled).toBeNull();
    expect(look.formBusy).toBeNull();
    expect(look.ownMinWidth).toBe('');
    expect(look.width).toBeCloseTo(rest.width, 1);
  }
  expect(again.sent).toHaveLength(1);
});

/**
 * Walk setup to its library step and make the window tall enough to hold both buttons of its
 * form, so that a press of either lands on it while the page waits; returns the two buttons, their
 * selectors and their boxes, each checked to be where its press lands.
 */
async function atTheLibraryStep(page) {
  const s = await start('setup');
  await walkSetup(page, s, async () => {}, 'setup-library');
  const size = page.viewportSize();
  await page.setViewportSize({ width: size.width, height: 1600 });
  await page.evaluate(() => window.scrollTo(0, 0));
  const form = 'form[action="/ui/setup/library"]';
  const selectors = { mine: `${form} button[value="mine"]`, next: `${form} button[value="next"]` };
  const mine = page.locator(selectors.mine);
  const next = page.locator(selectors.next);
  const boxes = { mine: await mine.boundingBox(), next: await next.boundingBox() };
  const landing = await page.evaluate(
    ([boxes, selectors]) =>
      Object.fromEntries(
        Object.entries(boxes).map(([key, b]) => [
          key,
          document.elementFromPoint(b.x + b.width / 2, b.y + b.height / 2)?.closest('button') === document.querySelector(selectors[key]),
        ]),
      ),
    [boxes, selectors],
  );
  return { mine, next, selectors, boxes, landing };
}

test('finding 6: of two submit buttons the one pressed says it is saving, and the request carries its value', async ({ page }, testInfo) => {
  await lookFromInside(page);
  const clicks = clicksOn(page);
  const { mine, next, selectors, boxes, landing } = await atTheLibraryStep(page);
  // Only the presses below count, not the walk's.
  clicks.length = 0;
  await expect(mine).toHaveAccessibleName('Put everything with no list on mine');
  await expect(next).toHaveAccessibleName('Next: finished titles');
  const rest = { mine: await mine.evaluate(buttonLook), next: await next.evaluate(buttonLook) };

  const recorded = await recordOnSend(page, selectors);
  const held = await hold(page, '**/ui/setup/library');
  await press(page, mine, boxes.mine);
  await held.first;
  const busy = await recorded.looks;
  // The other button cannot be pressed either: a press of it sends nothing.
  await press(page, next, boxes.next);
  await expect.poll(() => clicks.length).toBe(2);
  await expect.poll(() => held.sent.length, { timeout: 2_000 }).toBe(2).catch(() => {});
  const pressed = [...clicks];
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

  await keep(testInfo, 'finding-6-two-buttons', { landing, pressed, rest, busy, nextBusy, sent: [...held.sent, ...after.sent] });
  // Each press landed on the button it was meant for.
  expect(landing).toEqual({ mine: true, next: true });
  expect(pressed).toEqual(['mine', 'next']);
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
    expect(busy[key].width, key).toBeGreaterThanOrEqual(rest[key].width - 0.5);
    expect(busy[key].height, key).toBeCloseTo(rest[key].height, 1);
    expect(busy[key].left, key).toBeCloseTo(rest[key].left, 1);
    expect(busy[key].top, key).toBeCloseTo(rest[key].top, 1);
  }
  expect(nextBusy.words).toBe('Saving…');
  expect(nextBusy.width).toBeGreaterThanOrEqual(rest.next.width - 0.5);
});

test('without the script, the two presses of a two-button form send it twice', async ({ page }) => {
  await page.route('**/ui/static/app.js*', (route) => route.abort());
  await lookFromInside(page);
  const clicks = clicksOn(page);
  const { mine, next, boxes, landing } = await atTheLibraryStep(page);
  clicks.length = 0;
  const held = await hold(page, '**/ui/setup/library');
  await press(page, mine, boxes.mine);
  await held.first;
  await press(page, next, boxes.next);
  await expect.poll(() => held.sent.length).toBe(2);
  await expect.poll(() => clicks.length).toBe(2);
  const pressed = [...clicks];
  held.release();
  await expect(page.locator('[aria-current="step"]')).toBeVisible();
  expect(landing).toEqual({ mine: true, next: true });
  expect(pressed).toEqual(['mine', 'next']);
  expect(held.sent[0]).toMatch(/(^|&)action=mine(&|$)/);
  expect(held.sent[1]).toMatch(/(^|&)action=next(&|$)/);
});

// Once a press has sent its form, no engine of the suite fires the page's own `load`, nor the
// `pageshow` that follows it: Firefox and WebKit stop the page's loading, and Chromium loads the
// image it was waiting for but fires neither event. So the press made here before `load` is one whose
// sending is cancelled once app.js has handled it, and the page goes on to load.
test('finding 6: a press made before the page has loaded still waits once it has, and a second press sends nothing', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await lookFromInside(page);
  const clicks = clicksOn(page);
  const button = '.title-page .buttons button';
  // What the page shows each time it is shown, from inside it.
  const shows = [];
  page.on('console', (message) => {
    const text = message.text();
    if (text.startsWith('dmm-shown:')) shows.push(JSON.parse(text.slice('dmm-shown:'.length)));
  });
  await page.addInitScript((button) => {
    window.addEventListener('pageshow', (event) => {
      // Looked at once app.js has handled the event too.
      setTimeout(() => {
        const look = document.querySelector(button) ? window.dmmButtonLook(button) : null;
        console.log(`dmm-shown:${JSON.stringify({ persisted: event.persisted, look })}`);
      }, 0);
    });
  }, button);
  // The poster holds the page's `load`, and so its `pageshow`, until it is let go.
  const poster = await hold(page, '**/ui/posters/**');
  await page.goto(at(s, s.titles.leaving.path), { waitUntil: 'domcontentloaded' });
  await poster.first;
  await cancelNextSend(page);
  await press(page, page.locator(button));
  const pressed = await page.evaluate((b) => window.dmmButtonLook(b), button);
  poster.release();
  await expect.poll(() => shows.length, { timeout: 15_000 }).toBeGreaterThan(0);
  // A second press after the page has loaded sends nothing: the spec gives a request two seconds to
  // arrive. It is made where the button is now that the poster is in, and the point pressed is
  // checked to lie on the button, as the click reports. Only that press counts.
  clicks.length = 0;
  const box = await page.locator(button).boundingBox();
  const landing = await page.evaluate(
    ([b, s]) => document.elementFromPoint(b.x + b.width / 2, b.y + b.height / 2)?.closest('button') === document.querySelector(s),
    [box, button],
  );
  const add = await hold(page, '**/ui/list/add');
  await press(page, null, box);
  await expect.poll(() => clicks.length).toBe(1);
  await expect.poll(() => add.sent.length, { timeout: 2_000 }).toBe(1).catch(() => {});
  const sent = [...add.sent];
  add.release();
  await keep(testInfo, 'finding-6-before-load', { pressed, shows, landing, clicks, sent });
  expect(landing).toBe(true);
  expect(clicks).toEqual(['Adding…']);
  expect(pressed.words).toBe('Adding…');
  expect(shows).toHaveLength(1);
  expect(shows[0].persisted).toBe(false);
  expect(shows[0].look.words).toBe('Adding…');
  expect(shows[0].look.disabled).toBe('true');
  expect(shows[0].look.formBusy).toBe('true');
  expect(sent).toEqual([]);
});

/**
 * The small fault the follow-up files under finding 6: a press whose request the person stops in
 * the browser left its button waiting, with no page to come, until the page was loaded again. Now,
 * after a minute with no new page, app.js puts the form back as a restore from the back-forward
 * cache does. A form marked as one whose work can rightly take minutes (`data-busy-long`) is left
 * waiting. The specs cancel the sending once app.js has handled the press, which leaves the page as
 * a stopped request leaves it, and move the clock the suite controls.
 */
const MINUTE = 60_000;

/** How the button `selector` finds stands now, and its form, from inside the page. */
const stands = (page, selector) =>
  page.evaluate((s) => {
    const button = document.querySelector(s);
    return {
      words: button.textContent.replace(/\s+/g, ' ').trim(),
      disabled: button.getAttribute('aria-disabled'),
      busy: button.form.getAttribute('aria-busy'),
      sent: button.form.dataset.sent ?? null,
      sizes: button.style.minWidth + button.style.minHeight + button.form.style.flexWrap + button.form.style.maxWidth,
    };
  }, selector);

/** A form at rest: its button's own words, no mark, no size of the script's, and not sent. */
const atRest = (words) => ({ words, disabled: null, busy: null, sent: null, sizes: '' });

/** The forms the minute is tried on: one that asks TMDB for a search, and one that asks it for a title. */
const TIMED = [
  {
    name: 'search',
    path: () => '/ui/search',
    ready: (page, s) => page.getByLabel('Search for a film or show').fill(s.searches.several),
    button: 'form.search button',
    own: 'Search',
    busy: 'Searching…',
    request: (url) => new URL(url).pathname === '/ui/search' && new URL(url).searchParams.has('q'),
  },
  {
    name: 'add',
    path: (s) => s.titles.leaving.path,
    ready: async () => {},
    button: '.title-page .buttons button',
    own: 'Add to my list',
    busy: 'Adding…',
    request: (url) => new URL(url).pathname === '/ui/list/add',
  },
];

test('the small fault under finding 6 of the follow-up: a form stopped on its way still waits at 59 seconds, is put back after a minute, and can be pressed again', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await page.clock.install();
  const seen = {};
  for (const form of TIMED) {
    await page.goto(at(s, form.path(s)));
    await form.ready(page, s);
    await cancelNextSend(page);
    await page.locator(form.button).click();
    const pressed = await stands(page, form.button);
    await page.clock.runFor(MINUTE - 1_000);
    const at59 = await stands(page, form.button);
    await page.clock.runFor(1_500);
    const at60 = await stands(page, form.button);
    // Pressed again, the form is sent. A button still marked as one that cannot be pressed is one
    // Playwright will not click, so the press is given five seconds.
    const again = page
      .waitForRequest((r) => r.isNavigationRequest() && form.request(r.url()), { timeout: 5_000 })
      .then((r) => r.url(), () => null);
    const clicked = await page
      .locator(form.button)
      .click({ timeout: 5_000 })
      .then(() => true, () => false);
    const sent = (await again) !== null;
    if (sent) await page.waitForLoadState('load');
    seen[form.name] = { pressed, at59, at60, clicked, sent, ended: new URL(page.url()).pathname };
  }
  await keep(testInfo, 'followup-6-minute', seen);
  const soft = expect.configure({ soft: true });
  for (const form of TIMED) {
    const one = seen[form.name];
    soft(one.pressed, form.name).toMatchObject({ words: form.busy, disabled: 'true', busy: 'true', sent: 'yes' });
    soft(one.at59, `${form.name} at 59 seconds`).toMatchObject({ words: form.busy, disabled: 'true', busy: 'true', sent: 'yes' });
    soft(one.at60, `${form.name} at 60.5 seconds`).toEqual(atRest(form.own));
    soft(one.sent, `${form.name} pressed again`).toBe(true);
  }
});

test('the small fault under finding 6 of the follow-up: a form marked as one that can take minutes still waits after a minute', async ({ page }, testInfo) => {
  await page.clock.install();
  const { selectors } = await atTheLibraryStep(page);
  await cancelNextSend(page);
  await page.locator(selectors.next).click();
  const pressed = await stands(page, selectors.next);
  await page.clock.runFor(2 * MINUTE);
  const later = await stands(page, selectors.next);
  const marked = await page.evaluate(() => document.querySelector('form[action="/ui/setup/library"]').hasAttribute('data-busy-long'));
  await keep(testInfo, 'followup-6-long', { marked, pressed, later });
  expect(marked).toBe(true);
  expect(pressed).toMatchObject({ words: 'Saving…', disabled: 'true', busy: 'true', sent: 'yes' });
  expect(later).toEqual(pressed);
});

test('the small fault under finding 6 of the follow-up: a page that arrives is not disturbed by the minute', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await page.clock.install();
  await page.goto(at(s, '/ui/search'));
  await page.getByLabel('Search for a film or show').fill(s.searches.several);
  await page.locator('form.search button').click();
  await page.waitForURL(at(s, `/ui/search?q=${s.searches.several}`));
  await page.waitForLoadState('load');
  const arrived = { at: page.url(), form: await stands(page, 'form.search button'), cards: await page.locator('.titles .card').count() };
  const navigations = [];
  page.on('request', (r) => {
    if (r.isNavigationRequest()) navigations.push(r.url());
  });
  await page.clock.runFor(2 * MINUTE);
  const later = { at: page.url(), form: await stands(page, 'form.search button'), cards: await page.locator('.titles .card').count() };
  await keep(testInfo, 'followup-6-arrived', { arrived, later, navigations });
  expect(arrived.form).toEqual(atRest('Search'));
  expect(arrived.cards).toBeGreaterThan(0);
  expect(later).toEqual(arrived);
  expect(navigations).toEqual([]);
});

/**
 * Finding 45 of the follow-up: "More results" reads the whole view again from TMDB, and so says,
 * as the Search button does, that it is searching while the page it leads to is read. How the
 * link stands now, from inside the page: its words, its marks, the least sizes app.js set on it,
 * its box, and the boxes of what stands around it, which must not move.
 */
const MORE = 'p.alone a[data-busy]';

function moreStands(selector) {
  const link = document.querySelector(selector);
  const box = (el) => {
    const r = el.getBoundingClientRect();
    return { left: r.left + scrollX, top: r.top + scrollY, width: r.width, height: r.height };
  };
  const cards = [...document.querySelectorAll('.titles .card')];
  return {
    words: link.textContent.replace(/\s+/g, ' ').trim(),
    busy: link.getAttribute('aria-busy'),
    disabled: link.getAttribute('aria-disabled'),
    sent: link.dataset.sent ?? null,
    sizes: link.style.minWidth + link.style.minHeight,
    link: box(link),
    around: {
      heading: box(document.querySelector('h1')),
      count: box(document.querySelector('.search-more .count')),
      paragraph: box(link.parentElement),
      lastCard: box(cards[cards.length - 1]),
      footer: box(document.querySelector('footer')),
    },
  };
}

/** A link at rest: its own words, no mark and no size of the script's. */
const linkAtRest = (words) => ({ words, busy: null, disabled: null, sent: null, sizes: '' });

/** Cancel the next click's navigation once app.js has handled it, so the page stays waiting. */
async function cancelNextClick(page) {
  await page.evaluate(() => {
    // The window hears a click after the document, where app.js listens.
    window.addEventListener('click', (event) => event.preventDefault(), { once: true });
  });
}

/**
 * Make [`moreStands`] callable from inside every page `page` loads from now on, as
 * `window.dmmMoreStands`. An init script runs outside the page's content security policy.
 */
async function moreFromInside(page) {
  await page.addInitScript({ content: `window.dmmMoreStands = ${moreStands.toString()};` });
}

/**
 * When the next click is made, once app.js has handled it, report how "More results" stands in a
 * console message, since Chromium answers nothing from a page whose navigation is held. Resolves,
 * once the listener is in the page, with `{ stands }`, a promise of what it reported. Needs
 * [`moreFromInside`] before the page was loaded.
 */
async function moreOnClick(page) {
  const seen = new Promise((done) => {
    const heard = (message) => {
      const text = message.text();
      if (!text.startsWith('dmm-more:')) return;
      page.off('console', heard);
      done(JSON.parse(text.slice('dmm-more:'.length)));
    };
    page.on('console', heard);
  });
  await page.evaluate((selector) => {
    // The window hears a click after the document, where app.js listens.
    window.addEventListener('click', () => console.log(`dmm-more:${JSON.stringify(window.dmmMoreStands(selector))}`), { once: true });
  }, MORE);
  return { stands: seen };
}

/** Whether `url` is the search page's view of `pages` pages. */
const viewOf = (pages) => (url) => {
  const u = new URL(url);
  return u.pathname === '/ui/search' && u.searchParams.get('pages') === String(pages);
};

test('finding 45 of the follow-up: "More results" says it is searching while TMDB is asked, moves nothing, and is followed once', async ({ page, context, isMobile }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  const search = at(s, `/ui/search?q=${s.searches.several}`);
  const link = page.locator(MORE);

  // The look of the waiting link in each theme, on a press whose navigation is cancelled, on a page
  // of its own, as the screenshots of "Link" are taken.
  const shots = await context.newPage();
  await shots.goto(search);
  await shots.locator(MORE).scrollIntoViewIfNeeded();
  await cancelNextClick(shots);
  await shots.locator(MORE).click();
  await expect(shots.locator(MORE)).toHaveText('Searching…');
  const looks = {};
  for (const scheme of ['light', 'dark']) {
    await theme(shots, scheme);
    looks[scheme] = await shots.locator(MORE).evaluate(buttonLook);
    await shots.screenshot({ path: shotPath(testInfo, scheme, 'search-more-searching') });
  }
  await shots.close();

  const problems = await watchPage(page);
  await moreFromInside(page);
  await page.goto(search);
  await link.scrollIntoViewIfNeeded();
  // Each page is brought to rest before the press that leaves it, as the walk brings it: a lazy
  // poster that scrolling asked for after the load event, still loading when the page is left, is
  // stopped by the browser, and WebKit reports "Load request cancelled" for it (fix round 1 of
  // task 13, seen once in 80 runs on the iPhone).
  await page.evaluate(askForEveryImage);
  const rest = await page.evaluate(moreStands, MORE);

  // A press whose navigation is cancelled, as a stopped request leaves the page.
  await cancelNextClick(page);
  const box = await press(page, link);
  const waiting = await page.evaluate(moreStands, MORE);
  // The page's own `pageshow` leaves it waiting; one from the back-forward cache puts it back.
  await pageshow(page, false);
  const afterFirstShow = await page.evaluate(moreStands, MORE);
  await pageshow(page, true);
  const shownAgain = await page.evaluate(moreStands, MORE);

  // The press that is followed, held at the browser while the view of two pages is asked for, is
  // measured as it is made; a second press while it waits asks for nothing.
  const recorded = await moreOnClick(page);
  const asked = [];
  let arrived;
  const first = new Promise((done) => {
    arrived = done;
  });
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  await page.route(viewOf(2), async (route) => {
    asked.push(route.request().url());
    arrived();
    await released;
    await route.continue().catch(() => {});
  });
  await press(page, null, box);
  await first;
  const sending = await recorded.stands;
  await press(page, null, box);
  await expect.poll(() => asked.length, { timeout: 2_000 }).toBe(2).catch(() => {});
  const sent = [...asked];
  release();
  await page.waitForURL(viewOf(2));
  await expect(page.locator('.titles .card')).toHaveCount(6);
  await page.unroute(viewOf(2));
  await page.evaluate(askForEveryImage);

  // Back in the history the link reads "More results" again, and is followed.
  await page.goBack();
  await expect(page).toHaveURL(search);
  await page.evaluate(askForEveryImage);
  const back = await page.evaluate(moreStands, MORE);
  await link.click();
  await page.waitForURL(viewOf(2));

  await keep(testInfo, 'followup-45', { rest, waiting, afterFirstShow, shownAgain, sending, sent, back, looks, problems });
  expect(problems).toEqual([]);
  expect(rest).toMatchObject(linkAtRest('More results'));
  for (const [where, look] of Object.entries({ waiting, afterFirstShow, sending })) {
    expect(look, where).toMatchObject({ words: 'Searching…', busy: 'true', disabled: 'true', sent: 'yes' });
    // It keeps its height and at least its width, and stays where it was.
    expect(look.link.width, where).toBeGreaterThanOrEqual(rest.link.width - 0.5);
    expect(look.link.height, where).toBeCloseTo(rest.link.height, 1);
    expect(look.link.left, where).toBeCloseTo(rest.link.left, 1);
    expect(look.link.top, where).toBeCloseTo(rest.link.top, 1);
    // Nothing else on the page moves.
    for (const [part, at] of Object.entries(rest.around)) {
      for (const side of ['left', 'top', 'width', 'height']) {
        expect(look.around[part][side], `${where}: ${part} ${side}`).toBeCloseTo(at[side], 1);
      }
    }
  }
  expect(rest.link.height).toBeGreaterThanOrEqual(target(isMobile));
  for (const [scheme, look] of Object.entries(looks)) {
    expect(look.words, scheme).toBe('Searching…');
    expect(look.wordsRatio, scheme).toBeGreaterThanOrEqual(4.5);
  }
  expect(shownAgain).toMatchObject(linkAtRest('More results'));
  expect(shownAgain.link.width).toBeCloseTo(rest.link.width, 1);
  expect(sent).toHaveLength(1);
  expect(back).toMatchObject(linkAtRest('More results'));
});

test('finding 45 of the follow-up: "More results" stopped on its way still waits at 59 seconds, is put back after a minute, and can be followed again', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await page.clock.install();
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  const link = page.locator(MORE);
  await link.scrollIntoViewIfNeeded();
  await cancelNextClick(page);
  await link.click();
  const pressed = await page.evaluate(moreStands, MORE);
  await page.clock.runFor(MINUTE - 1_000);
  const at59 = await page.evaluate(moreStands, MORE);
  await page.clock.runFor(1_500);
  const at60 = await page.evaluate(moreStands, MORE);
  const again = page
    .waitForRequest((r) => r.isNavigationRequest() && viewOf(2)(r.url()), { timeout: 5_000 })
    .then((r) => r.url(), () => null);
  await link.click({ timeout: 5_000 });
  const sent = (await again) !== null;
  await keep(testInfo, 'followup-45-minute', { pressed, at59, at60, sent });
  expect(pressed).toMatchObject({ words: 'Searching…', busy: 'true', disabled: 'true', sent: 'yes' });
  expect(at59).toMatchObject({ words: 'Searching…', busy: 'true', disabled: 'true', sent: 'yes' });
  expect(at60).toMatchObject(linkAtRest('More results'));
  expect(sent).toBe(true);
});

test('a title found by a copy\'s search says it is checking while the screen it leads to is read', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await page.goto(at(s, `${s.copies.corrected}/change?file=0&q=${s.searches.several}`));
  const link = page.locator('ul.picks a[data-busy]').first();
  await link.scrollIntoViewIfNeeded();
  const rest = { words: (await link.textContent()).trim(), busy: await link.getAttribute('aria-busy') };
  await cancelNextClick(page);
  await link.click();
  const pressed = await link.evaluate((a) => ({
    words: a.textContent.trim(),
    busy: a.getAttribute('aria-busy'),
    disabled: a.getAttribute('aria-disabled'),
  }));
  await keep(testInfo, 'copy-pick-checking', { rest, pressed });
  expect(rest.busy).toBeNull();
  expect(rest.words).not.toBe('Checking…');
  expect(pressed).toEqual({ words: 'Checking…', busy: 'true', disabled: 'true' });
});

/**
 * Fix round 1 of task 13, M-1: a press of "More results" with a key held, which opens it elsewhere,
 * is left to the browser, at rest and while the link waits: app.js neither marks the link for it
 * nor stops it. The spec holds Control down over a press of the pointer at the link's middle (a
 * locator's click would wait for a link marked as one that cannot be pressed), and a listener on
 * the window, which hears the click after app.js, notes whether its default was stopped and then
 * stops it, so that no tab opens.
 */
test('finding 45 of the follow-up: a press that opens "More results" elsewhere is left to the browser, at rest and while it waits', async ({ page, context }, testInfo) => {
  const s = await start('household');
  await signIn(context, s, 'admin');
  await page.goto(at(s, `/ui/search?q=${s.searches.several}`));
  const link = page.locator(MORE);
  await link.scrollIntoViewIfNeeded();
  const box = await link.boundingBox();
  const elsewhere = async () => {
    await page.evaluate(() => {
      window.dmmHeard = null;
      window.addEventListener(
        'click',
        (event) => {
          window.dmmHeard = { prevented: event.defaultPrevented, ctrl: event.ctrlKey };
          event.preventDefault();
        },
        { once: true },
      );
    });
    await page.keyboard.down('Control');
    await press(page, null, box);
    await page.keyboard.up('Control');
    return { heard: await page.evaluate(() => window.dmmHeard), stands: await page.evaluate(moreStands, MORE) };
  };
  const atRestPress = await elsewhere();
  // Pressed plainly, its navigation cancelled, it waits.
  await cancelNextClick(page);
  await press(page, null, box);
  const waiting = await page.evaluate(moreStands, MORE);
  const waitingPress = await elsewhere();
  await keep(testInfo, 'followup-45-elsewhere', { atRestPress, waiting, waitingPress });
  expect(atRestPress.heard).toEqual({ prevented: false, ctrl: true });
  expect(atRestPress.stands).toMatchObject(linkAtRest('More results'));
  expect(waiting).toMatchObject({ words: 'Searching…', busy: 'true', disabled: 'true', sent: 'yes' });
  expect(waitingPress.heard).toEqual({ prevented: false, ctrl: true });
  expect(waitingPress.stands).toMatchObject({ words: 'Searching…', busy: 'true', disabled: 'true', sent: 'yes' });
});

/** A waiting form whose work can rightly take minutes, which app.js leaves waiting past its minute. */
const LONG = 'long';

/**
 * Every form the pages draw, on one of two lists: those that wait on another service, each with
 * the words its pressed button shows, and [`LONG`] for one that can rightly wait minutes, and those
 * that do not, each with the reason. A form is known by its method, its address and, where the
 * address alone does not tell, whether it offers a Jellyfin account. A form on neither list fails
 * the spec, so a new form cannot be left off.
 */
const WAITS = [
  ['GET', /^\/ui\/search$/, null, 'Searching…'],
  ['POST', /^\/ui\/signin$/, null, 'Signing in…'],
  ['POST', /^\/ui\/list\/add$/, (f) => !f.labels.includes('Put back'), 'Adding…'],
  ['POST', /^\/ui\/list\/add$/, (f) => f.labels.includes('Put back'), 'Putting back…'],
  // The rest of a collection's films, which reads from TMDB each film whose record is gone.
  ['POST', /^\/ui\/collection\/\d+\/add$/, null, 'Adding…'],
  ['POST', /^\/ui\/settings\/(debrid|tmdb|jellyfin)$/, null, 'Saving…'],
  ['POST', /^\/ui\/settings\/confirm$/, null, 'Moving…'],
  // The screen that asks before the points are changed, whose save can count the library again.
  ['POST', /^\/ui\/settings\/points$/, (f) => f.labels.includes('Save'), 'Saving…'],
  ['POST', /^\/ui\/users\/add$/, (f) => f.jellyfin, 'Adding…'],
  ['POST', /^\/ui\/users\/[0-9a-f]{16}\/link$/, null, 'Saving…'],
  ['POST', /^\/ui\/setup\/admin$/, (f) => f.jellyfin, 'Saving…'],
  ['POST', /^\/ui\/setup\/users\/add$/, (f) => f.jellyfin, 'Adding…'],
  ['POST', /^\/ui\/setup\/connections$/, null, 'Testing the connections…'],
  // A copy's change: the search for the right title, and the season and episode of a show for one
  // file, which the confirming screen reads from TMDB; and the two confirming forms, which read
  // TMDB again and write the change.
  ['GET', /^\/ui\/copy\/[0-9a-f]{16}\/change$/, (f) => f.labels.includes('Search'), 'Searching…'],
  ['GET', /^\/ui\/copy\/[0-9a-f]{16}\/change$/, (f) => f.labels.includes('Next'), 'Checking…'],
  ['POST', /^\/ui\/copy\/[0-9a-f]{16}\/change$/, null, 'Changing…'],
  ['POST', /^\/ui\/copy\/[0-9a-f]{16}\/undo$/, null, 'Removing…'],
  // A mark of a copy as bad, which reads the lists and the records to say what DMM does next, and
  // writes the mark.
  ['POST', /^\/ui\/copy\/[0-9a-f]{16}\/bad$/, null, 'Marking…'],
  // A keep of a copy's file whatever its languages, which reads the languages, the marks and the
  // slots before it writes the decision and the slots; and its end.
  ['POST', /^\/ui\/copy\/[0-9a-f]{16}\/keep$/, null, 'Keeping…'],
  ['POST', /^\/ui\/copy\/[0-9a-f]{16}\/unkeep$/, null, 'Stopping…'],
  // A member's change of a title on her own list, the same three steps as a copy's change.
  ['GET', /^\/ui\/title\/[ms]\/\d+\/change$/, (f) => f.labels.includes('Search'), 'Searching…'],
  ['GET', /^\/ui\/title\/[ms]\/\d+\/change$/, (f) => f.labels.includes('Next'), 'Checking…'],
  ['POST', /^\/ui\/title\/[ms]\/\d+\/change$/, null, 'Changing…'],
  // An admin's list of a title's releases, which reads TMDB and searches, and a pick, which reads
  // the lists, the records and the corrections before it records anything.
  ['GET', /^\/ui\/title\/[ms]\/\d+$/, null, 'Searching…'],
  ['POST', /^\/ui\/title\/[ms]\/\d+\/pick$/, null, 'Picking…'],
  // Setup's watch-reading forms can rightly take minutes, and carry the mark (`data-busy-long`)
  // that keeps app.js from putting them back after its minute (the small fault under finding 6
  // of the follow-up).
  ['POST', /^\/ui\/setup\/(library|finished)$/, null, 'Saving…', LONG],
  ['POST', /^\/ui\/setup\/confirm$/, null, 'Finishing setup…', LONG],
];
const WAITS_ON_NOTHING = [
  ['POST', /^\/ui\/signout$/, null, 'removes the session'],
  ['POST', /^\/ui\/list\/(keep|remove)$/, null, 'a change of a list in the store'],
  ['POST', /^\/ui\/settings\/(quality|library|upgrades|advanced)$/, null, 'a save of values, tested by nothing'],
  ['POST', /^\/ui\/settings\/points$/, (f) => f.labels.includes('Save points'), 'reads the store'],
  ['POST', /^\/ui\/settings\/move-seen$/, null, 'dismisses a line'],
  ['POST', /^\/ui\/users\/add$/, (f) => !f.jellyfin, 'no Jellyfin account to read'],
  ['POST', /^\/ui\/users\/direct-add$/, null, 'a setting in the store'],
  ['POST', /^\/ui\/users\/[0-9a-f]{16}\/(role|password|remove)$/, null, 'a change of a user in the store'],
  ['POST', /^\/ui\/finished$/, null, 'reads and changes the store'],
  ['POST', /^\/ui\/setup\/admin$/, (f) => !f.jellyfin, 'no Jellyfin account to read'],
  ['POST', /^\/ui\/setup\/users\/add$/, (f) => !f.jellyfin, 'no Jellyfin account to read'],
  ['POST', /^\/ui\/setup\/(back|users\/remove|users\/done|settings)$/, null, 'a change of the draft'],
  ['POST', /^\/ui\/title\/[ms]\/\d+\/(never|allow)$/, null, 'a change of the releases turned away, in the store'],
];

const listed = (list, form) =>
  list.filter(([method, path, when]) => method === form.method && path.test(form.action) && (!when || when(form)));

/**
 * A kind of form that waits: its method, its address with a user's id as `{id}`, and with a title's
 * as `{id}` in the list of its releases and its pick, which every admin's title page draws, and its
 * words.
 */
const waitingKind = (method, path, words) =>
  `${method} ${path.replace(/[0-9a-f]{16}/, '{id}').replace(/^(\/ui\/title\/[ms]\/)\d+(\/pick)?$/, '$1{id}$2')}: ${words}`;

/**
 * Every form of the page as the two lists know it: its method, its address, the words it carries,
 * whether it offers a Jellyfin account, and its buttons' words. A form's `action` is read from its
 * attribute: a button named "action", as setup's library step has, takes the place of the form's
 * own property.
 */
function formKinds() {
  return [...document.forms].map((f) => ({
    method: (f.getAttribute('method') ?? 'get').toUpperCase(),
    action: new URL(f.getAttribute('action') ?? '', location.href).pathname,
    busy: f.getAttribute('data-busy'),
    long: f.hasAttribute('data-busy-long'),
    jellyfin: !!f.querySelector('select[name="jellyfin"]'),
    labels: [...f.querySelectorAll('button')].map((b) => b.textContent.trim()),
  }));
}

/**
 * The thirty kinds of form that wait which the survey draws, by address: every one of [`WAITS`],
 * setup's two that wait only with Jellyfin included, since the setup scenario has Jellyfin, but a
 * member's search and season and episode forms, since the survey shows only her confirming screen,
 * that of her film, the household's film 120. The household's collection is 9001.
 */
const WAITING_SEEN = [
  'GET /ui/search: Searching…',
  'POST /ui/signin: Signing in…',
  'POST /ui/list/add: Adding…',
  'POST /ui/list/add: Putting back…',
  'POST /ui/collection/9001/add: Adding…',
  'POST /ui/settings/debrid: Saving…',
  'POST /ui/settings/tmdb: Saving…',
  'POST /ui/settings/jellyfin: Saving…',
  'POST /ui/settings/confirm: Moving…',
  'POST /ui/settings/points: Saving…',
  'POST /ui/users/add: Adding…',
  'POST /ui/users/{id}/link: Saving…',
  'POST /ui/setup/admin: Saving…',
  'POST /ui/setup/users/add: Adding…',
  'POST /ui/setup/connections: Testing the connections…',
  'GET /ui/copy/{id}/change: Searching…',
  'GET /ui/copy/{id}/change: Checking…',
  'POST /ui/copy/{id}/change: Changing…',
  'POST /ui/copy/{id}/undo: Removing…',
  'POST /ui/copy/{id}/bad: Marking…',
  'POST /ui/copy/{id}/keep: Keeping…',
  'POST /ui/copy/{id}/unkeep: Stopping…',
  'POST /ui/title/m/120/change: Changing…',
  'GET /ui/title/m/{id}: Searching…',
  'GET /ui/title/s/{id}: Searching…',
  'POST /ui/title/m/{id}/pick: Picking…',
  'POST /ui/title/s/{id}/pick: Picking…',
  'POST /ui/setup/library: Saving…, long',
  'POST /ui/setup/finished: Saving…, long',
  'POST /ui/setup/confirm: Finishing setup…, long',
];

test('finding 6: every form is on one of two lists, and carries the words its list gives', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const household = await start('household');
  const wrong = [];
  const unknown = [];
  const seen = {};
  await surveyEveryPage(page, context, household, async (name) => {
    const forms = await page.evaluate(formKinds);
    for (const form of forms) {
      const waits = listed(WAITS, form);
      const not = listed(WAITS_ON_NOTHING, form);
      if (waits.length + not.length !== 1) {
        unknown.push({ page: name, ...form, on: waits.length + not.length });
        continue;
      }
      const [method, , , said, long] = waits[0] ?? not[0];
      const want = waits.length ? said : null;
      const wantLong = waits.length > 0 && long === LONG;
      const rule = waitingKind(method, form.action, waits.length ? `${said}${wantLong ? ', long' : ''}` : `none (${said})`);
      seen[rule] = (seen[rule] ?? 0) + 1;
      if (form.busy !== want || form.long !== wantLong) wrong.push({ page: name, ...form, want, wantLong });
    }
  });
  await keep(testInfo, 'finding-6-forms', { seen, wrong, unknown });
  const waitingSeen = Object.keys(seen).filter((rule) => !rule.includes(': none ('));
  expect(waitingSeen.sort()).toEqual([...WAITING_SEEN].sort());
  expect(unknown).toEqual([]);
  expect(wrong).toEqual([]);
});

const WIDTHS = [320, 360, 480, 600, 768, 769, 900, 1024];

/**
 * The rows that wrap for the wait, by the button's own words and the width, in every project: the
 * button stands in running text, where a wrap is how text wraps. `docs/modules/ui.md` lists them.
 */
const WRAPS = [['Put back', 360]];

const wraps = (m) => WRAPS.some(([own, width]) => own === m.own && width === m.width);

/**
 * What the ruling holds a waiting button to, broken in `m`: the words it shows and gets back, the
 * same height and no narrower than at rest; its line and the lines of its row, but in a row listed
 * in [`WRAPS`]; the same left edge, unless a text box or a select of its form at its left can give
 * way, when the edge moves only leftward and by no more than the button grew; in a cell laid out as
 * a table's cell, its form where it started and the button inside the form's box at rest, and
 * every cell of the table where it started, so that the button moves only inside its own form; and
 * after the restore, its width, no least width, no width or wrapping set on its form, no busy or
 * disabled mark.
 */
function breaks(m) {
  const broken = [];
  if (m.shown !== m.busy) broken.push('the waiting words');
  if (m.restoredWords !== m.own) broken.push('its own words back');
  if (Math.abs(m.waiting.height - m.rest.height) > 0.5) broken.push('the same height');
  if (m.waiting.width < m.rest.width - 0.5) broken.push('no narrower');
  if (!wraps(m)) {
    if (Math.abs(m.waiting.top - m.rest.top) > 0.5 || m.moved.length) broken.push('the same lines');
    const moved = m.waiting.left - m.rest.left;
    if (m.givesWay ? moved > 0.5 || -moved > m.waiting.width - m.rest.width + 0.5 : Math.abs(moved) > 0.5) {
      broken.push('the left edge');
    }
  }
  if (m.inTable) {
    const { rest, waiting } = m.form;
    if (['left', 'top'].some((side) => Math.abs(waiting[side] - rest[side]) > 0.5)) broken.push('its form');
    const inside =
      m.waiting.left >= rest.left - 0.5 &&
      m.waiting.left + m.waiting.width <= rest.left + rest.width + 0.5 &&
      m.waiting.top >= rest.top - 0.5 &&
      m.waiting.top + m.waiting.height <= rest.top + rest.height + 0.5;
    if (!inside) broken.push('inside its form');
    if (m.cellsMoved.length) broken.push('the columns');
  }
  if (Math.abs(m.restored.width - m.rest.width) > 0.5) broken.push('its width back');
  if (m.leftOwnMinWidth !== '' || m.leftFormWrap !== '' || m.leftFormWidth !== '') broken.push('no style left');
  if (m.formBusyAfter !== null || m.disabledAfter !== null) broken.push('no mark left');
  return broken;
}

test('finding 6: at every width each waiting button keeps its height, its line and its edge as the rules allow, with no policy refused', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const household = await start('household');
  const problems = await watchPage(page, { allow: [BROKEN_POSTER] });
  const size = page.viewportSize();
  const measured = [];
  // The kinds of waiting form the pages draw.
  const drawn = new Set();
  await surveyEveryPage(page, context, household, async (name) => {
    for (const form of await page.evaluate(formKinds)) {
      if (form.busy) drawn.add(waitingKind(form.method, form.action, form.busy));
    }
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: size.height });
      for (const m of await page.evaluate(waitingGrowth)) measured.push({ page: name, width, ...m });
    }
    await page.setViewportSize(size);
  });
  const pressed = measured.filter((m) => !m.skipped);
  const pressedKinds = new Set(pressed.map((m) => waitingKind(m.kind.method, m.kind.path, m.busy)));
  const broken = pressed
    .map((m) => ({
      page: m.page,
      width: m.width,
      own: m.own,
      breaks: breaks(m),
      rest: m.rest,
      waiting: m.waiting,
      moved: m.moved,
      form: m.form,
      cellsMoved: m.cellsMoved,
    }))
    .filter((m) => m.breaks.length);
  // Each button that grows, by how much at each width, where its edge moved and where its row
  // wrapped.
  const grows = {};
  for (const m of pressed.filter((m) => m.growth > 0.5)) {
    const key = `${m.own} → ${m.busy}`;
    const g = (grows[key] ??= { pages: [], widths: {}, edge: {}, wraps: [] });
    if (!g.pages.includes(m.page)) g.pages.push(m.page);
    g.widths[m.width] = m.growth;
    const edge = Math.round((m.waiting.left - m.rest.left) * 10) / 10;
    if (edge) g.edge[m.width] = edge;
    if (Math.abs(m.waiting.top - m.rest.top) > 0.5 || m.moved.length) {
      if (!g.wraps.some((w) => w.width === m.width)) g.wraps.push({ page: m.page, width: m.width });
    }
  }
  const listedSeen = WRAPS.map(([own, width]) => pressed.some((m) => m.own === own && m.width === width));
  const policy = problems.filter((p) => p.startsWith('policy violation'));
  const skipped = measured.filter((m) => m.skipped);
  await keep(testInfo, 'finding-6-growth', {
    pressed: pressed.length,
    skipped,
    drawn: [...drawn].sort(),
    pressedKinds: [...pressedKinds].sort(),
    grows,
    broken,
    policy,
  });
  expect(pressed.length).toBeGreaterThan(0);
  // Every waiting button was pressed, and every kind of waiting form the survey draws was among
  // them: a form the press would not send is skipped, and a skipped form fails the spec.
  expect(skipped).toEqual([]);
  expect(drawn.size).toBeGreaterThan(0);
  expect([...pressedKinds].sort()).toEqual([...drawn].sort());
  expect(listedSeen.every(Boolean)).toBe(true);
  expect(policy).toEqual([]);
  expect(broken).toEqual([]);
});

/**
 * The words a button of `own` would have held room for at `ab8d144`, where the Settings page's
 * connection saves said "Testing and saving…" and "Link" said "Linking…".
 */
const OLD_WORDS = { 'Save debrid service and release search': 'Testing and saving…', 'Save TMDB key': 'Testing and saving…', 'Save Jellyfin': 'Testing and saving…', Link: 'Linking…' };

/**
 * On the pages that hold the buttons whose waiting words are longer than their own: each such
 * button's width at rest with the script and without it, the width the room for the waiting words
 * gave it at `ab8d144`, worked out from its padding, its edge and the width of those words in its
 * face, and its width while it waits.
 *
 * With each button, what gave it its width, so that a width that differs names its cause: the
 * page's state (whether the document and its stylesheet had loaded, whether the pointer is coarse,
 * how wide the window is) and the button's padding, edge, face, and whether it was hovered, held
 * down or focused. A button measured before its stylesheet has loaded has the browser's own padding
 * and edge (task 11b of the follow-up).
 */
function restWidths(oldWords) {
  const canvas = document.createElement('canvas').getContext('2d');
  const sheets = [...document.querySelectorAll('link[rel="stylesheet"]')];
  const state = {
    readyState: document.readyState,
    stylesheets: sheets.length,
    stylesheetsLoaded: sheets.filter((link) => link.sheet !== null).length,
    coarse: matchMedia('(pointer: coarse)').matches,
    innerWidth,
  };
  return [...document.querySelectorAll('form[data-busy]')].flatMap((form) =>
    [...form.elements]
      .filter((el) => el.tagName === 'BUTTON' && el.type === 'submit' && el.getBoundingClientRect().width > 0)
      .map((button) => {
        const cs = getComputedStyle(button);
        canvas.font = cs.font;
        const own = button.textContent.trim();
        const frame = ['paddingLeft', 'paddingRight', 'borderLeftWidth', 'borderRightWidth'].reduce((sum, p) => sum + parseFloat(cs[p]), 0);
        const width = button.getBoundingClientRect().width;
        const roomFor = (words) => Math.max(width, frame + canvas.measureText(words).width);
        return {
          action: form.getAttribute('action').replace(/[0-9a-f]{16}/, '{id}'),
          live: form.hasAttribute('data-live'),
          own,
          busy: form.dataset.busy,
          width,
          then: roomFor(oldWords[own] ?? form.dataset.busy),
          waiting: roomFor(form.dataset.busy),
          look: {
            ...state,
            padding: `${cs.paddingLeft} ${cs.paddingRight}`,
            edge: `${cs.borderLeftWidth} ${cs.borderRightWidth}`,
            font: cs.font,
            hover: button.matches(':hover'),
            active: button.matches(':active'),
            focus: button.matches(':focus'),
          },
        };
      }),
  );
}

// On a form that searches as the person types, Search waits at every pause, so with the script it
// is at rest as wide as its waiting words need, the room the page without the script would give
// them, and nothing moves while it waits (the coordinator's ruling on the review of the search as
// you type, 15 December 2026); every other waiting button is as wide as without the script.
test('finding 6: at rest a waiting button is as wide as without the script, and a search as you type\'s Search as its waiting words need', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const withJellyfin = await start('household-jellyfin');
  // The pages, in the household with Jellyfin, which has every page of the household too.
  const pages = [
    `/ui/search?q=${withJellyfin.searches.several}`,
    '/ui/users',
    withJellyfin.titles.leaving.path,
    '/ui/watchlist',
    '/ui/settings',
  ];
  await signIn(context, withJellyfin, 'admin');
  // A second page of the same context, whose script never loads.
  const plainPage = await context.newPage();
  await plainPage.route('**/ui/static/app.js*', (route) => route.abort());
  const found = [];
  const add = (where, script, none) => {
    script.forEach(({ look, ...b }, i) =>
      found.push({
        page: where,
        ...b,
        withoutScript: none[i]?.width ?? null,
        waitingWithoutScript: none[i]?.waiting ?? null,
        look: { script: look, withoutScript: none[i]?.look ?? null },
      }),
    );
  };
  for (const path of pages) {
    await page.goto(at(withJellyfin, path));
    await plainPage.goto(at(withJellyfin, path));
    add(path, await page.evaluate(restWidths, OLD_WORDS), await plainPage.evaluate(restWidths, OLD_WORDS));
  }
  // Setup's connections screen and its confirmation, walked with the script and without it, each
  // measured once its page has loaded (`walkSetup` waits for that).
  for (const name of ['setup-connections', 'setup-confirm']) {
    const looks = [];
    for (const p of [page, plainPage]) {
      await p.context().clearCookies();
      await walkSetup(p, await start('setup'), async () => {}, name);
      looks.push(await p.evaluate(restWidths, OLD_WORDS));
    }
    add(name, looks[0], looks[1]);
  }
  await plainPage.close();
  const longer = found.filter((b) => b.then > b.width + 0.5);
  const wanted = (b) => (b.live ? b.waitingWithoutScript : b.withoutScript);
  const differ = found.filter((b) => b.withoutScript === null || Math.abs(b.width - wanted(b)) > 0.5);
  await keep(testInfo, 'finding-6-rest-widths', { longer, differ, found });
  expect(found.length).toBeGreaterThan(0);
  expect(longer.length).toBeGreaterThan(0);
  // The search page's Search is measured, and its waiting words are longer than its own.
  expect(found.filter((b) => b.live && b.waitingWithoutScript > b.withoutScript + 0.5).length).toBeGreaterThan(0);
  expect(differ).toEqual([]);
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
