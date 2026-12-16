// Finding 3 of the audit: on a phone every control is at least 44 CSS pixels high, and two buttons
// on one card, or in one line of a title page's box, and two controls of the bar that follow each
// other, are at least 8 pixels apart; with a mouse on
// a desktop nothing that can be pressed is under 32. A card's name, a link as high as its words, is
// the one exception, and only beside its poster, a link to the same page at least 44 by 44 (round
// 1 of task 10). Each spec keeps what it measured and checks that it measured every kind of control,
// and the exception used, before its final assertion.
import { test, expect } from '@playwright/test';
import { targetSizes } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, surveyEveryPage } from '../lib/survey.js';

const s = scenario(test, 'household');

const TALL = 44;
const APART = 8;

/**
 * Round 1 of task 10 (C-M1): the poster is the target that opens a title, so a card's name, a link
 * as high as its words, may be lower than the target only where a link to the same address in the
 * same card, its poster, is at least 44 by 44, in every project. Whether `target`, under `height`,
 * is let through so.
 */
const TWIN = 44;
const excusedName = (target, height) =>
  target.kind === 'card name' && target.height < height && !!target.twin && target.twin.width >= TWIN && target.twin.height >= TWIN;

test('finding 3: on a phone every control is 44 pixels high and two buttons side by side are 8 apart', async ({ page, context, isMobile }, testInfo) => {
  test.skip(!isMobile, 'measured on the two phone projects');
  test.setTimeout(SURVEY_TIMEOUT);
  const short = [];
  const close = [];
  const measured = {};
  const gapsMeasured = {};
  const lowest = {};
  const closest = {};
  // A filter as narrow as it is high would be a circle, the shape the pages keep for an initial.
  const round = [];
  // The names lower than the target, each let through beside its poster.
  const excused = [];
  await surveyEveryPage(page, context, s, async (name) => {
    const { found, gaps } = await page.evaluate(targetSizes);
    for (const target of found) {
      measured[target.kind] = (measured[target.kind] ?? 0) + 1;
      lowest[target.kind] = Math.min(lowest[target.kind] ?? Infinity, target.height);
      if (excusedName(target, TALL)) excused.push({ page: name, ...target });
      else if (target.height < TALL) short.push({ page: name, ...target, under: Math.round((TALL - target.height) * 10) / 10 });
      if (target.kind === 'filter pill' && target.width < TALL) round.push({ page: name, ...target });
    }
    for (const gap of gaps) {
      gapsMeasured[gap.where] = (gapsMeasured[gap.where] ?? 0) + 1;
      closest[gap.where] = Math.min(closest[gap.where] ?? Infinity, gap.gap);
      if (gap.gap < APART) close.push({ page: name, ...gap });
    }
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
  const gapSizes = {};
  for (const c of close) (gapSizes[c.where] ??= new Set()).add(c.gap);
  await keep(testInfo, 'finding-3', {
    measured,
    gapsMeasured,
    lowest,
    closest,
    byKind,
    short: [...lines.values()],
    gaps: Object.fromEntries(Object.entries(gapSizes).map(([k, v]) => [k, [...v].sort((a, b) => a - b)])),
    close,
    round,
    excused,
  });
  for (const kind of [
    'button',
    'navigation link',
    // Up to 48 rem the bar holds its last controls behind "Menu" (finding 36 of the follow-up).
    'menu',
    'filter pill',
    'view switch',
    'select',
    'text box',
    'checkbox label',
    // The reasons of a mark as bad.
    'radio button label',
    'standalone link',
    'card name',
  ]) {
    expect(measured[kind] ?? 0, kind).toBeGreaterThan(0);
  }
  for (const where of ['card', 'box', 'bar']) expect(gapsMeasured[where] ?? 0, `gaps on a ${where}`).toBeGreaterThan(0);
  // The exception is used, and only where the card's poster is the target.
  expect(excused.length).toBeGreaterThan(0);
  expect(short).toEqual([]);
  expect(close).toEqual([]);
  expect(round).toEqual([]);
});

// With a mouse on a wide screen the controls may be smaller, but nothing that can be pressed is
// under 32 pixels high, and two buttons side by side are still 8 apart.
const TALL_FINE = 32;

test('finding 3: with a fine pointer at a desktop width nothing that can be pressed is under 32 pixels', async ({ page, context, isMobile }, testInfo) => {
  test.skip(isMobile, 'measured on the two desktop projects');
  test.setTimeout(SURVEY_TIMEOUT);
  const media = await page.evaluate(() => ({
    fine: matchMedia('(pointer: fine)').matches,
    coarse: matchMedia('(pointer: coarse)').matches,
    narrow: matchMedia('(max-width: 40rem)').matches,
  }));
  expect(media).toEqual({ fine: true, coarse: false, narrow: false });
  const short = [];
  const close = [];
  const measured = {};
  const gapsMeasured = {};
  const lowest = {};
  const closest = {};
  const excused = [];
  await surveyEveryPage(page, context, s, async (name) => {
    const { found, gaps } = await page.evaluate(targetSizes);
    for (const target of found) {
      measured[target.kind] = (measured[target.kind] ?? 0) + 1;
      lowest[target.kind] = Math.min(lowest[target.kind] ?? Infinity, target.height);
      if (excusedName(target, TALL_FINE)) excused.push({ page: name, ...target });
      else if (target.height < TALL_FINE) short.push({ page: name, ...target });
    }
    for (const gap of gaps) {
      gapsMeasured[gap.where] = (gapsMeasured[gap.where] ?? 0) + 1;
      closest[gap.where] = Math.min(closest[gap.where] ?? Infinity, gap.gap);
      if (gap.gap < APART) close.push({ page: name, ...gap });
    }
  });
  await keep(testInfo, 'finding-3-desktop', { measured, gapsMeasured, lowest, closest, short, close, excused });
  for (const kind of ['button', 'navigation link', 'filter pill', 'view switch', 'select', 'text box', 'checkbox label', 'radio button label', 'standalone link', 'card name']) {
    expect(measured[kind] ?? 0, kind).toBeGreaterThan(0);
  }
  for (const where of ['card', 'box', 'bar']) expect(gapsMeasured[where] ?? 0, `gaps on a ${where}`).toBeGreaterThan(0);
  // The exception is used, and only where the card's poster is the target.
  expect(excused.length).toBeGreaterThan(0);
  expect(short).toEqual([]);
  expect(close).toEqual([]);
});
