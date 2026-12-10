// A walk through first-start setup on a fresh `setup` scenario, from the admin's screen to the
// confirmation, as an admin would take it: every screen is shown once.
import { expect } from '@playwright/test';
import { at } from './scenario.js';

/** The admin and the user the walk adds. */
export const SETUP_ADMIN = { name: 'Sam', password: 'password1' };
export const SETUP_USER = { name: 'Robin', password: 'password2' };

/**
 * The screens in the order the walk shows them, each with the step the list at the top marks, what
 * the walk does on arriving before the screen is shown (`arrive`), and what takes it on to the next
 * screen (`leave`), for setup scenario `s`.
 */
const SCREENS = [
  {
    name: 'setup-admin',
    step: 'Admin',
    // The admin is linked to the scenario's Jellyfin account, whose history has a film watched.
    leave: async (page, s) => {
      await page.getByLabel('Name').fill(SETUP_ADMIN.name);
      await page.getByLabel('Password', { exact: true }).fill(SETUP_ADMIN.password);
      await page.getByLabel('Jellyfin account (optional)').selectOption({ label: s.jellyfin_account });
      await page.getByRole('button', { name: 'Next: connections' }).click();
    },
  },
  {
    name: 'setup-connections',
    step: 'Connections',
    // The settings record holds the token and the key, so going on tests those, with nothing typed.
    leave: (page) => page.getByRole('button', { name: 'Next: users' }).click(),
  },
  {
    name: 'setup-users',
    step: 'Users',
    // Shown with a second user, whose row has a Remove button the first user's has not.
    arrive: async (page) => {
      await page.getByLabel('Name').fill(SETUP_USER.name);
      // The setup scenario has Jellyfin, so the field is optional with a Jellyfin account
      // (finding 37 of the follow-up); the new user is linked to none.
      await page.getByLabel('Password (optional with a Jellyfin account)', { exact: true }).fill(SETUP_USER.password);
      await page.getByRole('button', { name: 'Add user' }).click();
      await expect(page.getByRole('cell', { name: SETUP_USER.name, exact: true })).toBeVisible();
    },
    leave: (page) => page.getByRole('button', { name: 'Next: existing library' }).click(),
  },
  {
    name: 'setup-library',
    step: 'Existing library',
    leave: (page) => page.getByRole('button', { name: 'Next: finished titles' }).click(),
  },
  {
    name: 'setup-finished',
    step: 'Finished titles',
    leave: async (page, s) => {
      await expect(page.getByRole('checkbox', { name: `Take ${s.finished} off the lists` })).toBeChecked();
      await page.getByRole('button', { name: 'Next: settings' }).click();
    },
  },
  {
    name: 'setup-settings',
    step: 'Settings',
    leave: (page) => page.getByRole('button', { name: 'Next: confirm' }).click(),
  },
  { name: 'setup-confirm', step: 'Confirm' },
];

/** The screens in the order the walk shows them, each with the step the list at the top marks. */
export const SETUP_SCREENS = SCREENS.map(({ name, step }) => [name, step]);

async function onStep(page, label) {
  await expect(page.locator('[aria-current="step"]')).toHaveText(new RegExp(`^\\d+ ${label}$`));
}

/**
 * Walk setup scenario `s` from its first screen to the confirmation, calling `visit(name)` on each
 * screen once it is shown and its page has loaded. `visit` may measure, change the theme or the
 * window, or take a screenshot, and must leave the page as it found it. With `until`, the name of
 * a screen, the walk stops once that screen is shown and visited. With `from`, the name of the
 * screen the page shows now, as an earlier walk of `s` left it, the walk goes on from there
 * instead of from the first screen, and visits only the screens after it.
 */
export async function walkSetup(page, s, visit = async () => {}, until = null, from = null) {
  const start = from ? SCREENS.findIndex((screen) => screen.name === from) : -1;
  if (from) {
    if (start < 0 || !SCREENS[start].leave) throw new Error(`setup has no screen ${from} to go on from`);
    await onStep(page, SCREENS[start].step);
    await SCREENS[start].leave(page, s);
  } else {
    await page.goto(at(s, '/ui/setup'));
  }
  for (const screen of SCREENS.slice(start + 1)) {
    if (screen.arrive) {
      await onStep(page, screen.step);
      await screen.arrive(page, s);
    }
    await onStep(page, screen.step);
    // The step list marks the screen as soon as the parser reaches it, which can be before the
    // page's stylesheet has loaded, and a measure taken then lays the page out with the browser's
    // own styles: in WebKit a button with its own padding and edge (task 11b of the follow-up). So
    // the screen is shown once its page has loaded, as `goto` shows a page.
    await page.waitForLoadState('load');
    await visit(screen.name);
    if (screen.name === until || !screen.leave) return;
    await screen.leave(page, s);
  }
}
