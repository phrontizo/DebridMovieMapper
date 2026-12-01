// The Grid and Rows switch changes the view, and the choice survives a reload.
import { test, expect } from '@playwright/test';
import { at, scenario, signIn } from '../lib/scenario.js';

const s = scenario(test, 'household');

test('the view switch changes the view and the choice survives a reload', async ({ page, context }) => {
  // The admin, whose watchlist has a title in each of its four groups.
  await signIn(context, s, 'admin');
  await page.goto(at(s, '/ui/library'));
  const view = page.getByRole('group', { name: 'View' });
  const titles = page.locator('.titles');
  await expect(view).toBeVisible();
  await expect(titles).toHaveClass(/\bgrid\b/);
  await expect(view.getByRole('button', { name: 'Grid' })).toHaveAttribute('aria-pressed', 'true');
  // The grid shows the reason line, which names who lists a title, and leaves out the quality.
  await expect(page.locator('.titles .reason').first()).toBeVisible();
  await expect(page.locator('.titles .detail').first()).toBeHidden();

  await view.getByRole('button', { name: 'Rows' }).click();
  await expect(titles).toHaveClass(/\brows\b/);
  await expect(titles).not.toHaveClass(/\bgrid\b/);
  await expect(view.getByRole('button', { name: 'Rows' })).toHaveAttribute('aria-pressed', 'true');
  await expect(view.getByRole('button', { name: 'Grid' })).toHaveAttribute('aria-pressed', 'false');
  // The rows write out the reason line, as the grid does, and the quality of a copy, which the
  // grid hides.
  await expect(page.locator('.titles .reason').first()).toBeVisible();
  await expect(page.locator('.titles .detail').first()).toBeVisible();

  await page.reload();
  await expect(titles).toHaveClass(/\brows\b/);
  await expect(view.getByRole('button', { name: 'Rows' })).toHaveAttribute('aria-pressed', 'true');
  // The choice holds on every page with the list, and on My watchlist for the list of each group.
  await page.goto(at(s, '/ui/watchlist'));
  const lists = page.locator('.titles');
  await expect(lists).toHaveCount(4);
  for (const list of await lists.all()) await expect(list).toHaveClass(/\brows\b/);

  await page.getByRole('group', { name: 'View' }).getByRole('button', { name: 'Grid' }).click();
  await page.reload();
  await expect(lists).toHaveCount(4);
  for (const list of await lists.all()) await expect(list).toHaveClass(/\bgrid\b/);
});
