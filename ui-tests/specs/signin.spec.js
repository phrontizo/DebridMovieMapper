// Signing in and out: a wrong password is refused, the right one lands where the code sends a
// signed-in user (their own watchlist, `/ui/watchlist`, or the page asked for), and signing out
// returns to sign-in.
import { test, expect } from '@playwright/test';
import { at, scenario } from '../lib/scenario.js';

const s = scenario(test, 'household');

async function fillIn(page, name, password) {
  await page.getByLabel('Name').fill(name);
  await page.getByLabel('Password').fill(password);
}

test('a wrong password is refused, the right one signs in, and signing out ends it', async ({ page }) => {
  const admin = s.users.admin;
  await page.goto(at(s, '/ui/signin'));
  await fillIn(page, admin.name, 'not-the-password');
  const refused = page.waitForResponse((r) => r.request().method() === 'POST');
  await page.getByRole('button', { name: 'Sign in' }).click();
  expect((await refused).status()).toBe(401);
  await expect(page.getByRole('alert')).toHaveText('Wrong name or password.');
  await expect(page.getByLabel('Name')).toHaveValue(admin.name);
  await expect(page.getByLabel('Password')).toHaveValue('');

  await page.getByLabel('Password').fill(admin.password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL(at(s, '/ui/watchlist'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('My watchlist');
  await expect(page.getByRole('banner')).toContainText(admin.name);
  // The navigation puts the user's own list first, and the library second.
  const links = page.getByRole('navigation', { name: 'Main' }).getByRole('link');
  await expect(links.nth(0)).toHaveText('My watchlist');
  await expect(links.nth(0)).toHaveAttribute('aria-current', 'page');
  await expect(links.nth(1)).toHaveText('Library');

  // On a phone the bar holds "Sign out" behind "Menu" (finding 36 of the follow-up).
  const menu = page.locator('header summary');
  if (await menu.isVisible()) await menu.click();
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page).toHaveURL(at(s, '/ui/signin'));
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  await page.goto(at(s, '/ui/watchlist'));
  await expect(page).toHaveURL(at(s, '/ui/signin?next=%2Fui%2Fwatchlist'));
});

test('a page asked for while signed out is where signing in leads', async ({ page }) => {
  const member = s.users.member;
  await page.goto(at(s, '/ui/library'));
  await expect(page).toHaveURL(at(s, '/ui/signin?next=%2Fui%2Flibrary'));
  await fillIn(page, member.name, member.password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL(at(s, '/ui/library'));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Library');
});
