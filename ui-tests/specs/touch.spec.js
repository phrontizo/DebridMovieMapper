// Finding 3 of the audit: on a phone every control is at least 44 CSS pixels high, and two buttons
// on one card are at least 8 pixels apart. Expected to fail until the task that mends it removes
// the mark.
import { test, expect } from '@playwright/test';
import { targetSizes } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';

const s = scenario(test, 'household');

const TALL = 44;
const APART = 8;

test.fail('finding 3: on a phone every control is 44 pixels high and two buttons on a card are 8 apart', async ({ page, context, isMobile }, testInfo) => {
  test.skip(!isMobile, 'measured on the two phone projects');
  test.setTimeout(SURVEY_TIMEOUT);
  const short = [];
  const close = [];
  let measured = 0;
  await surveyEveryPage(page, context, s, async (name) => {
    const { found, gaps } = await page.evaluate(targetSizes);
    measured += found.length;
    for (const target of found.filter((t) => t.height < TALL)) short.push({ page: name, ...target, under: Math.round((TALL - target.height) * 10) / 10 });
    for (const gap of gaps.filter((g) => g.gap < APART)) close.push({ page: name, ...gap });
  });
  // One line for each kind of control, size and name, with the pages it is on.
  const lines = new Map();
  for (const t of short) {
    const key = `${t.kind}|${t.name}|${t.height}`;
    const line = lines.get(key) ?? { kind: t.kind, name: t.name, height: t.height, under: t.under, pages: [] };
    if (!line.pages.includes(t.page)) line.pages.push(t.page);
    lines.set(key, line);
  }
  const byKind = {};
  for (const t of short) {
    const k = (byKind[t.kind] ??= { count: 0, lowest: t.height, highest: t.height });
    k.count += 1;
    k.lowest = Math.min(k.lowest, t.height);
    k.highest = Math.max(k.highest, t.height);
  }
  const gaps = [...new Set(close.map((c) => c.gap))].sort((a, b) => a - b);
  await keep(testInfo, 'finding-3', { measured, byKind, short: [...lines.values()], cardGaps: gaps, close });
  expect(short).toEqual([]);
  expect(close).toEqual([]);
});
