// Every page of the household loads cleanly, for the admin and for a member, and so does the users
// page of the household with Jellyfin: status 200, no console error, no refused request, no
// violation of the content security policy, and the stylesheet and the script loaded from their
// fingerprinted addresses.
import { test, expect } from '@playwright/test';
import { BROKEN_POSTER, POLICY, householdPages, signInPage } from '../lib/pages.js';
import { at, scenario, signIn, start } from '../lib/scenario.js';
import { loadImages } from '../lib/survey.js';
import { watchPage } from '../lib/watch.js';

const s = scenario(test, 'household');

const STYLESHEET = /^\/ui\/static\/app\.css\?v=[0-9a-f]{16}$/;
const SCRIPT = /^\/ui\/static\/app\.js\?v=[0-9a-f]{16}$/;

/** Load `path` of scenario `there`, the household by default, in a fresh page and check all of the above. */
async function loadsCleanly(page, path, there = s) {
  const problems = await watchPage(page, { allow: [BROKEN_POSTER] });
  const assets = new Map();
  page.on('response', (resp) => {
    const url = new URL(resp.url());
    if (url.pathname.startsWith('/ui/static/')) assets.set(url.pathname + url.search, resp);
  });
  const resp = await page.goto(at(there, path));
  expect(resp.status()).toBe(200);
  expect(resp.headers()['content-security-policy']).toBe(POLICY);
  // Every poster, also one below the fold that would load only once scrolled to.
  await loadImages(page);
  await page.waitForLoadState('networkidle');

  const css = await page.locator('link[rel="stylesheet"]').getAttribute('href');
  const js = await page.locator('script[src]').getAttribute('src');
  expect(css).toMatch(STYLESHEET);
  expect(js).toMatch(SCRIPT);
  for (const [address, type] of [
    [css, 'text/css'],
    [js, 'text/javascript'],
  ]) {
    const asset = assets.get(address);
    expect(asset, `${address} was fetched`).toBeTruthy();
    expect(asset.status()).toBe(200);
    expect(asset.headers()['content-type']).toContain(type);
  }
  // The stylesheet applies: the page's body has none of the browser's own margin.
  expect(await page.evaluate(() => getComputedStyle(document.body).marginTop)).toBe('0px');
  expect(problems).toEqual([]);
}

for (const who of ['admin', 'member']) {
  for (const p of householdPages.filter((p) => who === 'admin' || p.member)) {
    test(`${p.name} loads cleanly for the ${who}`, async ({ page, context }) => {
      await signIn(context, s, who);
      await loadsCleanly(page, p.path(s));
    });
  }
}

test('the sign-in page loads cleanly for someone signed out', async ({ page }) => {
  await loadsCleanly(page, signInPage.path(s));
});

test('the users page with Jellyfin loads cleanly for the admin', async ({ page, context }) => {
  const withJellyfin = await start('household-jellyfin');
  await signIn(context, withJellyfin, 'admin');
  await loadsCleanly(page, '/ui/users', withJellyfin);
});

// The check above sees a violation only if the event reaches it, so this one makes a violation
// happen: a style element is inline, and the policy allows styles only from the service's files.
test('a violation of the policy is seen when one happens', async ({ page, context }) => {
  await signIn(context, s, 'member');
  const problems = await watchPage(page);
  await page.goto(at(s, '/ui/about'));
  await page.evaluate(() => {
    const style = document.createElement('style');
    style.textContent = 'body { color: red; }';
    document.head.append(style);
  });
  await expect.poll(() => problems.join('\n')).toContain('policy violation: style-src');
});
