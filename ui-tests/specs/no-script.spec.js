// With JavaScript off: the pages load, a form posts and redirects, every form that waits on another
// service (finding 6 of the audit) posts and redirects as before, the Grid and Rows switch is
// absent, My watchlist's filters work as plain links, and the availability link works as a plain
// link.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn, start } from '../lib/scenario.js';
import { walkSetup } from '../lib/setup.js';
import { askToChangeThePoints } from '../lib/survey.js';

const s = scenario(test, 'household');

test.use({ javaScriptEnabled: false });

/** `text` as a regular expression that matches it as it is, whatever characters it holds. */
function literally(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/**
 * What the request `send` makes to `path` with `method` is answered with: its status and where it
 * leads. It comes back once the page the answer leads to is shown and has loaded. A press does not
 * wait for that page, and in WebKit a click can return before its form is even sent, so a step
 * taken at once could find the page the press was made on, or have its `goto` cut short by the
 * navigation still under way.
 */
async function answer(page, method, path, send) {
  const [resp] = await Promise.all([
    page.waitForResponse((r) => r.request().method() === method && new URL(r.url()).pathname === path),
    // The next page the tab shows is the one the press leads to. A wait for the address in the
    // answer could not tell that page from the one pressed on where a redirect leads back to the
    // same address, and would miss it where that address redirects again, as the end of setup
    // leads on to signing in.
    page.waitForEvent('framenavigated', (frame) => frame === page.mainFrame()),
    send(),
  ]);
  await page.waitForLoadState('load');
  return { status: resp.status(), location: resp.headers().location ?? null };
}

test('every form that waits on another service posts and redirects, in the household', async ({ page }) => {
  // A household of its own, since the test changes lists and settings the file's other tests share.
  const h = await start('household');
  const admin = h.users.admin;
  await page.goto(at(h, '/ui/signin'));
  await page.getByLabel('Name').fill(admin.name);
  await page.getByLabel('Password').fill(admin.password);
  const signedIn = await answer(page, 'POST', '/ui/signin', () => page.getByRole('button', { name: 'Sign in' }).click());
  expect(signedIn).toEqual({ status: 303, location: '/ui/watchlist' });
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('My watchlist');

  await page.goto(at(h, '/ui/search'));
  await page.getByLabel('Search for a film or show').fill(h.searches.several);
  const searched = await answer(page, 'GET', '/ui/search', () => page.getByRole('button', { name: 'Search' }).click());
  expect(searched.status).toBe(200);
  await expect(page.locator('.titles .card').first()).toBeVisible();
  // "More results", which says it is searching with the script (finding 45 of the follow-up), is a
  // plain link without it, and leads to one page more.
  const cards = await page.locator('.titles .card').count();
  const more = await answer(page, 'GET', '/ui/search', () => page.getByRole('link', { name: 'More results' }).click());
  expect(more.status).toBe(200);
  expect(new URL(page.url()).searchParams.get('pages')).toBe('2');
  await expect(page.locator('.titles .card')).toHaveCount(cards + 1);

  await page.goto(at(h, '/ui/watchlist'));
  const putBack = await answer(page, 'POST', '/ui/list/add', () =>
    page.locator('.left').getByRole('button', { name: 'Put back' }).first().click(),
  );
  // Back to the watchlist, with what the change did beside it (finding 33), at the card the title
  // has now (finding 42 of the follow-up). The one title the watchlist offers to put back is the
  // one leaving.
  const value = (path) => path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, '$1.$2');
  const card = (path) => path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, 'card-$1-$2');
  expect(putBack).toEqual({
    status: 303,
    location: `/ui/watchlist?did=back&title=${value(h.titles.leaving.path)}#${card(h.titles.leaving.path)}`,
  });

  // "Add to the list of" on the page of a title Alex alone lists, onto the list of the user its
  // select offers first, James.
  await page.goto(at(h, h.titles.kept.path));
  const addedFor = await answer(page, 'POST', '/ui/list/add', () =>
    page.locator('form.add-for').getByRole('button', { name: 'Add' }).click(),
  );
  expect(addedFor).toEqual({
    status: 303,
    location: `${h.titles.kept.path}?did=added&title=${value(h.titles.kept.path)}&user=${h.users.other.id}`,
  });

  await page.goto(at(h, '/ui/settings'));
  await page.getByLabel('TMDB API key').fill('k-typed');
  const tmdb = await answer(page, 'POST', '/ui/settings/tmdb', () => page.getByRole('button', { name: 'Save TMDB key' }).click());
  expect(tmdb.status).toBe(303);
  expect(tmdb.location).toMatch(/^\/ui\/settings\b/);
  await page.getByLabel('Time between release searches, in milliseconds').fill('1500');
  const debrid = await answer(page, 'POST', '/ui/settings/debrid', () =>
    page.getByRole('button', { name: 'Save debrid service and release search' }).click(),
  );
  expect(debrid.status).toBe(303);
  expect(debrid.location).toMatch(/^\/ui\/settings\b/);
});

test('every form that waits on another service posts and redirects, with Jellyfin', async ({ page, context }) => {
  const jf = await start('household-jellyfin');
  await signIn(context, jf, 'admin');
  await page.goto(at(jf, '/ui/users'));
  const member = jf.users.member.name;
  await page.getByLabel(`Jellyfin account of ${member}`).selectOption({ label: jf.jellyfin.accounts[member] });
  const linked = await answer(page, 'POST', `/ui/users/${await linkTarget(page, member)}/link`, () =>
    page.locator('form.row').filter({ has: page.getByLabel(`Jellyfin account of ${member}`) }).getByRole('button', { name: 'Link' }).click(),
  );
  expect(linked.status).toBe(303);
  expect(linked.location).toMatch(/^\/ui\/users\?linked=/);
  await expect(page.getByRole('status')).toHaveText(new RegExp(`^${member} is linked to Jellyfin\\.`));

  // A user with a Jellyfin account and no password of their own.
  await page.getByLabel('Name', { exact: true }).fill('Robin');
  // An account nobody is linked to, whose name is no user's.
  await page.getByLabel('Jellyfin account (optional)').selectOption({ label: jf.jellyfin.free });
  const added = await answer(page, 'POST', '/ui/users/add', () => page.getByRole('button', { name: 'Add user' }).click());
  expect(added.status).toBe(303);
  expect(added.location).toMatch(/^\/ui\/users\b/);
  await expect(page.getByRole('cell', { name: 'Robin', exact: true })).toBeVisible();

  await page.goto(at(jf, '/ui/settings'));
  await page.getByLabel('Library folder in Jellyfin').fill('/media/library');
  const saved = await answer(page, 'POST', '/ui/settings/jellyfin', () => page.getByRole('button', { name: 'Save Jellyfin' }).click());
  expect(saved.status).toBe(303);
  expect(saved.location).toMatch(/^\/ui\/settings\b/);
});

/** The id of the user `name`, from the address of their row's link form. */
async function linkTarget(page, name) {
  const action = await page
    .locator('form.row')
    .filter({ has: page.getByLabel(`Jellyfin account of ${name}`) })
    .getAttribute('action');
  return action.split('/')[3];
}

test('the confirmation of a move posts and redirects', async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, '/ui/settings'));
  await page.getByLabel('API token').fill(h.another_account_token);
  // The stored release search address can hold the old token, so a new token needs it cleared.
  await page.getByLabel('Clear the release search address').check();
  await page.getByRole('button', { name: 'Save debrid service and release search' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Move the library to another account?');
  const moved = await answer(page, 'POST', '/ui/settings/confirm', () => page.getByRole('button', { name: 'Move the library' }).click());
  expect(moved.status).toBe(303);
  expect(moved.location).toMatch(/^\/ui\/settings\b/);
});

test('a change of the points asks, and its confirmation posts and redirects', async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  await page.goto(at(h, '/ui/settings'));
  await askToChangeThePoints(page);
  await expect(page.getByRole('main').getByRole('listitem').first()).toHaveText(/^\d+ copies are of a kind you rule out\./);
  const saved = await answer(page, 'POST', '/ui/settings/points', () => page.getByRole('button', { name: 'Save' }).click());
  expect(saved).toEqual({ status: 303, location: '/ui/settings?saved=points' });
  await expect(page.getByRole('textbox', { name: /^1080p/ })).toHaveValue('900');
});

test("a copy's change and the removal of a correction post and redirect", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  const copy = h.copies.corrected;
  // The search for the right title, its result, and the screen that confirms the change.
  await page.goto(at(h, `${copy}/change?file=0`));
  await page.getByLabel('Search for the film or show it really is').fill(h.searches.several);
  const searched = await answer(page, 'GET', `${copy}/change`, () => page.getByRole('button', { name: 'Search' }).click());
  expect(searched.status).toBe(200);
  await page.getByRole('link', { name: 'Harbour Master (2018) · Film' }).click();
  await expect(page.getByRole('button', { name: 'Change it' })).toBeVisible();
  const changed = await answer(page, 'POST', `${copy}/change`, () => page.getByRole('button', { name: 'Change it' }).click());
  expect(changed).toEqual({ status: 303, location: `${copy}?did=changed&file=0` });
  await expect(page.getByRole('status')).toHaveText(/^Changed: .+ is now the film Harbour Master \(2018\)\.$/);

  await page.goto(at(h, `${copy}/undo?file=1`));
  const undone = await answer(page, 'POST', `${copy}/undo`, () => page.getByRole('button', { name: 'Remove the correction' }).click());
  expect(undone).toEqual({ status: 303, location: `${copy}?did=undone&file=1` });
  await expect(page.getByRole('status')).toHaveText(/^Correction removed: .+ again\.$/);
});

test("a copy's mark as bad of one episode posts and redirects", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  const pack = h.copies.pack;
  // The pack's page leads to the form of its third episode's file.
  await page.goto(at(h, pack));
  await page.locator(`a[href="${pack}/bad?file=2"]`).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Mark this episode as bad');
  await page.getByLabel('Poor picture').check();
  const marked = await answer(page, 'POST', `${pack}/bad`, () => page.getByRole('button', { name: 'Mark as bad' }).click());
  expect(marked).toEqual({ status: 303, location: `${pack}?did=bad&file=2` });
  await expect(page.getByRole('status')).toHaveText('S01E03 marked as bad. DMM fetches a replacement and keeps this copy until one passes its checks.');
  await expect(page.getByRole('link', { name: 'Pick another release for S01E03' })).toHaveAttribute(
    'href',
    `${h.titles.marked_show.path}?season=1&episode=3#releases`,
  );
});

test("a member's change of a title on her own list posts and redirects", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'member');
  const film = h.own_changes.film.path;
  // From the film's page, the search for what it really is, its result, and the confirming screen.
  await page.goto(at(h, film));
  await page.getByRole('link', { name: `This is not ${h.own_changes.film.name}?` }).click();
  await page.getByLabel('Search for the film or show it really is').fill(h.searches.several);
  const searched = await answer(page, 'GET', `${film}/change`, () => page.getByRole('button', { name: 'Search' }).click());
  expect(searched.status).toBe(200);
  await page.getByRole('link', { name: 'Harbour Master (2018) · Film' }).click();
  await expect(page.getByRole('button', { name: 'Change it' })).toBeVisible();
  const changed = await answer(page, 'POST', `${film}/change`, () => page.getByRole('button', { name: 'Change it' }).click());
  expect(changed).toEqual({ status: 303, location: `${film}?did=changed&to=m.301` });
  await expect(page.getByRole('status')).toHaveText(
    `Changed: what DMM showed as ${h.own_changes.film.name} (2016) is now the film Harbour Master (2018).`,
  );
});

test("an admin's list of a title's releases is asked for, and a pick posts and redirects", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  const film = h.releases.film.path;
  await page.goto(at(h, film));
  const listed = await answer(page, 'GET', film, () => page.getByRole('button', { name: 'Show the releases' }).click());
  expect(listed.status).toBe(200);
  expect(new URL(page.url()).searchParams.get('releases')).toBe('1');
  await expect(page.locator('li.release')).toHaveCount(7);
  const line = page.locator('li.release').filter({ has: page.locator('p.name', { hasText: /^Zwart\.Hall\.2015\.1080p\.WEB-DL\.x265$/ }) });
  const picked = await answer(page, 'POST', `${film}/pick`, () => line.getByRole('button', { name: 'Pick this release' }).click());
  expect(picked).toEqual({ status: 303, location: `${film}?did=picked` });
  await expect(page.getByRole('status')).toHaveText('DMM fetches the release you picked. This page says how far it has got.');
});

// Rule 32 of the points design: "Pick anyway" on a release of a resolution on "Never" posts and
// redirects as "Pick this release" does.
test("an admin's pick of a release of a resolution on Never posts and redirects", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  const film = h.releases.film.path;
  await page.goto(at(h, `${film}?releases=1`));
  const in2160p = page.locator('li.release.filtered').filter({ has: page.locator('p.name', { hasText: /^Zwart\.Hall\.2015\.2160p\.REMUX\.HEVC$/ }) });
  await expect(in2160p.locator('.mark')).toHaveText('Never fetched: 2160p');
  const picked = await answer(page, 'POST', `${film}/pick`, () => in2160p.getByRole('button', { name: 'Pick anyway' }).click());
  expect(picked).toEqual({ status: 303, location: `${film}?did=picked` });
  await expect(page.getByRole('status')).toHaveText('DMM fetches the release you picked. This page says how far it has got.');
});

// Rules 31 and 32 of the points design: a release of a ruled-out kind says what it scored, and its
// "Pick anyway" posts and redirects too.
test("an admin's pick of a release of a ruled-out kind posts and redirects", async ({ page, context }) => {
  const h = await start('household');
  await signIn(context, h, 'admin');
  const film = h.releases.film.path;
  await page.goto(at(h, `${film}?releases=1`));
  const ruledOut = page.locator('li.release.filtered').filter({ has: page.locator('p.name', { hasText: /^Zwart\.Hall\.2015\.1080p\.WEB-DL\.DV\.x265$/ }) });
  await ruledOut.getByText('How it scored').click();
  await expect(ruledOut.getByText('Dolby Vision only (never)')).toBeVisible();
  const picked = await answer(page, 'POST', `${film}/pick`, () => ruledOut.getByRole('button', { name: 'Pick anyway' }).click());
  expect(picked).toEqual({ status: 303, location: `${film}?did=picked` });
  await expect(page.getByRole('status')).toHaveText('DMM fetches the release you picked. This page says how far it has got.');
});

test('every setup form that waits on another service posts and redirects', async ({ page }) => {
  const setup = await start('setup');
  const posts = [];
  page.on('response', (r) => {
    const url = new URL(r.url());
    if (r.request().method() === 'POST' && url.pathname.startsWith('/ui/setup/')) {
      posts.push({ path: url.pathname, status: r.status() });
    }
  });
  await walkSetup(page, setup, async () => {}, 'setup-library');
  const form = page.locator('form[action="/ui/setup/library"]');
  // The press leads back to this screen at the same address, so the step marked cannot show that
  // its page has come; `answer` waits for that page.
  const mine = await answer(page, 'POST', '/ui/setup/library', () =>
    form.getByRole('button', { name: 'Put everything with no list on mine' }).click(),
  );
  expect(mine).toEqual({ status: 303, location: '/ui/setup' });
  const marker = page.locator('[aria-current="step"]');
  await expect(marker).toHaveText(/^\d+ Existing library$/);
  await form.getByRole('button', { name: /^Next: / }).click();
  await expect(marker).not.toHaveText(/^\d+ Existing library$/);
  await page.waitForLoadState('load');
  // The screens that follow, each sent with its own button, up to the end of setup. Each press is
  // followed to the next screen before the page is looked at again: a click does not wait for the
  // page it leads to, so the screen it left could still be there. The screen is looked at once its
  // page has loaded, since the step is marked at the top before the buttons below it are parsed.
  for (let step = 0; step < 3 && (await page.getByRole('button', { name: 'Finish setup' }).count()) === 0; step++) {
    const here = (await marker.textContent()).trim();
    await page.locator('main form').filter({ has: page.locator('button.primary') }).getByRole('button', { name: /^Next: / }).click();
    await expect(marker).not.toHaveText(here);
    await page.waitForLoadState('load');
  }
  const finished = await answer(page, 'POST', '/ui/setup/confirm', () => page.getByRole('button', { name: 'Finish setup' }).click());
  // Finishing setup leads to My watchlist, where a person starts (finding 16 of the follow-up).
  expect(finished).toEqual({ status: 303, location: '/ui/watchlist' });
  const sent = new Set(posts.map((p) => p.path));
  for (const path of ['/ui/setup/connections', '/ui/setup/library', '/ui/setup/finished', '/ui/setup/confirm']) {
    expect(sent.has(path), path).toBe(true);
  }
  for (const p of posts) expect(p.status, p.path).toBe(303);
});

test('the pages load and the switch that needs the script is absent', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  for (const [path, heading] of [
    ['/ui/library', 'Library'],
    ['/ui/watchlist', 'My watchlist'],
    [`/ui/search?q=${s.searches.several}`, 'Search'],
    [s.titles.listed.path, s.titles.listed.name],
    ['/ui/settings', 'Settings'],
  ]) {
    const resp = await page.goto(at(s, path));
    expect(resp.status(), path).toBe(200);
    await expect(page.getByRole('heading', { level: 1 })).toContainText(heading);
    await expect(page.getByRole('group', { name: 'View' })).toBeHidden();
  }
});

test('a form posts and redirects', async ({ page, context }) => {
  await signIn(context, s, 'admin');
  const name = s.titles.in_a_set.name;
  await page.goto(at(s, '/ui/library'));
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${literally(name)}\\b`) }),
  });
  const posted = page.waitForResponse((r) => r.request().method() === 'POST');
  await card.getByRole('button', { name: 'Add to my list' }).click();
  const answer = await posted;
  expect(answer.status()).toBe(303);
  // Back to the library, with what the change did beside it, which the page says (finding 33), at
  // the card the change was made from, which holds the notice (finding 42 of the follow-up).
  const value = s.titles.in_a_set.path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, '$1.$2');
  const id = s.titles.in_a_set.path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, 'card-$1-$2');
  expect(answer.headers().location).toBe(`/ui/library?did=added&title=${value}#${id}`);
  await expect(page).toHaveURL(at(s, `/ui/library?did=added&title=${value}#${id}`));
  await expect(card.getByRole('status')).toHaveText(`${name} is on your list.`);
  await expect(page.getByRole('status')).toHaveCount(1);
  await expect(card.getByRole('button', { name: 'Remove' })).toBeVisible();
});

test("a collection's button posts and redirects", async ({ page, context }) => {
  // A household of its own, since the test changes a list the file's other tests share.
  const h = await start('household');
  await signIn(context, h, 'admin');
  const { path } = h.collection;
  await page.goto(at(h, path));
  const added = await answer(page, 'POST', `${path}/add`, () => page.getByRole('button', { name: 'Add the 3 films not on your list' }).click());
  expect(added).toEqual({ status: 303, location: `${path}?added=303%2C304%2C301` });
  await expect(page.getByRole('status')).toHaveText('Added 3 films to your list.');
  await expect(page.getByRole('button', { name: /^Add/ })).toHaveCount(0);
});

test("My watchlist's filters work as plain links, and a removal under one comes back to it", async ({ page, context }) => {
  // A household of its own, since the test changes a list the file's other tests share.
  const h = await start('household');
  await signIn(context, h, 'member');
  await page.goto(at(h, '/ui/watchlist'));
  const row = page.getByRole('navigation', { name: 'Filter' });
  const all = await page.locator('article.card').count();
  const waiting = row.getByRole('link', { name: /^Waiting \d+$/ });
  const count = Number((await waiting.textContent()).match(/\d+$/)[0]);
  expect(count).toBeGreaterThan(0);
  await waiting.click();
  await expect(page).toHaveURL(at(h, '/ui/watchlist?show=waiting'));
  await expect(row.locator('[aria-current="true"]')).toHaveText(`Waiting ${count}`);
  await expect(page.locator('article.card')).toHaveCount(count);

  // "Remove" on the film that waits comes back to the filter, with the notice under the heading,
  // since its card is gone (rule 19 of the watchlist-fetch-states design).
  const title = h.titles.waiting;
  const card = page.locator('article.card').filter({
    has: page.getByRole('heading', { name: new RegExp(`^${literally(title.name)}\\b`) }),
  });
  const removed = await answer(page, 'POST', '/ui/list/remove', () => card.getByRole('button', { name: 'Remove' }).click());
  const value = title.path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, '$1.$2');
  const id = title.path.replace(/^\/ui\/title\/([ms])\/(\d+)$/, 'card-$1-$2');
  expect(removed).toEqual({ status: 303, location: `/ui/watchlist?show=waiting&did=removed&title=${value}#${id}` });
  await expect(page.getByRole('status')).toHaveText(`${title.name} is off your list.`);
  await expect(row.locator('[aria-current="true"]')).toHaveText(`Waiting ${count - 1}`);
  await expect(page.locator('article.card')).toHaveCount(count - 1);

  // The page ends with a line that counts what left the list, the film just removed among them,
  // and leads to the whole list, where "Left your list in the last 7 days" holds it.
  const line = page.locator('p', { hasText: /^\d+ titles? left your list in the last 7 days\./ });
  await expect(line).toHaveCount(1);
  await line.getByRole('link', { name: 'Show the whole list.' }).click();
  await expect(page).toHaveURL(at(h, '/ui/watchlist'));
  await expect(page.locator('article.card')).toHaveCount(all - 1);
  await expect(page.locator('section.left')).toContainText(title.name);
});

test('the availability link works as a plain link', async ({ page, context }) => {
  await signIn(context, s, 'member');
  const title = s.titles.waiting;
  await page.goto(at(s, title.path));
  const box = page.locator('section').filter({
    has: page.getByRole('heading', { name: 'What can be fetched' }),
  });
  await box.getByRole('link', { name: 'Check what can be fetched' }).click();
  await expect(page).toHaveURL(at(s, `${title.path}?check=1`));
  await expect(box.locator('.availability')).toHaveText(/^Available now/);
  await expect(box.getByRole('link', { name: 'Check what can be fetched' })).toHaveCount(0);
});
