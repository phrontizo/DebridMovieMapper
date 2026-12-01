// A walk through first-start setup on a fresh `setup` scenario, from the admin's screen to the
// confirmation, as an admin would take it: every screen is shown once.
import { expect } from '@playwright/test';
import { at } from './scenario.js';

/** The admin and the user the walk adds. */
export const SETUP_ADMIN = { name: 'Sam', password: 'password1' };
export const SETUP_USER = { name: 'Robin', password: 'password2' };

/** The screens in the order the walk shows them, each with the step the list at the top marks. */
export const SETUP_SCREENS = [
  ['setup-admin', 'Admin'],
  ['setup-connections', 'Connections'],
  ['setup-users', 'Users'],
  ['setup-trakt', 'Trakt lists'],
  ['setup-library', 'Existing library'],
  ['setup-finished', 'Finished titles'],
  ['setup-settings', 'Settings'],
  ['setup-confirm', 'Confirm'],
];

async function onStep(page, label) {
  await expect(page.locator('[aria-current="step"]')).toHaveText(new RegExp(`^\\d+ ${label}$`));
}

/**
 * Walk setup scenario `s` from its first screen to the confirmation, calling `visit(name)` on each
 * screen once it is shown. `visit` may measure, change the theme or the window, or take a
 * screenshot, and must leave the page as it found it.
 */
export async function walkSetup(page, s, visit = async () => {}) {
  const steps = new Map(SETUP_SCREENS);
  const shown = async (name) => {
    await onStep(page, steps.get(name));
    await visit(name);
  };

  await page.goto(at(s, '/ui/setup'));
  await shown('setup-admin');
  await page.getByLabel('Name').fill(SETUP_ADMIN.name);
  await page.getByLabel('Password', { exact: true }).fill(SETUP_ADMIN.password);
  await page.getByRole('button', { name: 'Next: connections' }).click();

  await shown('setup-connections');
  // The settings record holds the token and the key, so going on tests those, with nothing typed.
  await page.getByRole('button', { name: 'Next: users' }).click();

  await onStep(page, steps.get('setup-users'));
  await page.getByLabel('Name').fill(SETUP_USER.name);
  await page.getByLabel('Password (optional with a Jellyfin account)').fill(SETUP_USER.password);
  await page.getByRole('button', { name: 'Add user' }).click();
  await expect(page.getByRole('cell', { name: SETUP_USER.name, exact: true })).toBeVisible();
  // Shown with a second user, whose row has a Remove button the first user's has not.
  await shown('setup-users');
  await page.getByRole('button', { name: 'Next: Trakt lists' }).click();

  await shown('setup-trakt');
  await page.getByLabel(s.trakt, { exact: true }).selectOption({ label: SETUP_ADMIN.name });
  await page.getByRole('button', { name: 'Next: existing library' }).click();

  await shown('setup-library');
  await page.getByRole('button', { name: 'Next: finished titles' }).click();

  await shown('setup-finished');
  await expect(page.getByRole('checkbox', { name: `Take ${s.finished} off the lists` })).toBeChecked();
  await page.getByRole('button', { name: 'Next: settings' }).click();

  await shown('setup-settings');
  await page.getByRole('button', { name: 'Next: confirm' }).click();

  await shown('setup-confirm');
}
