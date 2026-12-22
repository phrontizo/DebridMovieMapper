// Findings 1 and 2 of the audit, which it could only work out from the stylesheet: the contrast
// of text, and of the edges of the controls, on every page of both scenarios, in light and in dark.
// Finding 2's spec also reads each checkbox's edge, unticked and ticked, from a screenshot of the
// box (finding 35 of the follow-up), and each radio button's, unchosen and chosen, the same way.
// A text axe could not check fails finding 1's spec as a text that fails the contrast does, and so
// does a kind of ribbon axe did not check in either theme.
// Then finding 13: no page has more than one filled button. Each spec keeps what it measured and
// checks that it measured something before its final assertion.
import { test, expect } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';
import { controlEdges, tickBoxes } from '../lib/inpage.js';
import { keep } from '../lib/measure.js';
import { hexOf, markInside, mostAgainst, readPng } from '../lib/png.js';
import { scenario } from '../lib/scenario.js';
import { SURVEY_TIMEOUT, loadImages, surveyEveryPage, theme } from '../lib/survey.js';

const s = scenario(test, 'household');

/** `items` grouped by `key`, each group with its count and the pages it was seen on. */
function grouped(items, key) {
  const groups = new Map();
  for (const item of items) {
    const k = key(item);
    const group = groups.get(k) ?? { ...item, count: 0, pages: [] };
    group.count += 1;
    if (!group.pages.includes(item.page)) group.pages.push(item.page);
    groups.set(k, group);
  }
  return [...groups.values()].map(({ page, ...rest }) => rest);
}

// A node axe reports as incomplete is one whose contrast it could not work out, so nothing has
// checked it. The spec fails on such a node unless axe's reason for it is here, with a sentence that
// says why axe cannot check a node of that kind and what checks it instead. The list is empty: every
// text of every page is checked.
const LET_THROUGH = {};

// The words of every kind of ribbon the household shows, "Leaving" without its date. Axe must have
// checked each of them in each theme, "Cannot be fetched" and "Waiting" among them (findings 34 and
// 37 of the follow-up).
const RIBBONS = [
  'Kept',
  'Leaving',
  'Waiting',
  'Fetching',
  'Not found yet',
  'Cannot be fetched',
  'In a set',
  'Unmatched',
  'Not in the library',
];

// The start of the markup of two parts of a title's releases drawn in the dim colour: the line
// that names the filter a greyed release was dropped by, and a mark. Axe must have checked each of
// them in each theme.
const RELEASE_PARTS = ['<p class="filter">', '<span class="mark">'];

/** The words of the ribbon a node of axe's is, "Leaving" without its date, or undefined. */
const ribbonWords = (html) => {
  const words = /class="ribbon ribbon-[a-z]+"[^>]*>([^<]+)</.exec(html)?.[1];
  return words?.startsWith('Leaving ') ? 'Leaving' : words;
};

test('finding 1: axe finds no colour contrast violation on any page, in light and in dark, and checks every text', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const violations = [];
  const incomplete = [];
  const checked = {};
  // Nodes checked and nodes incomplete by axe's reason, in each theme.
  const counts = { light: { checked: 0, incomplete: {} }, dark: { checked: 0, incomplete: {} } };
  // The kinds of ribbon axe checked, by their words, in each theme.
  const ribbons = { light: new Set(), dark: new Set() };
  // The greyed line of a release a filter dropped, and the marks of a release, which axe checked,
  // in each theme.
  const releaseParts = { light: new Set(), dark: new Set() };
  const visited = await surveyEveryPage(page, context, s, async (name) => {
    await loadImages(page);
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      const results = await new AxeBuilder({ page }).withRules(['color-contrast']).analyze();
      const nodes = (list) => list.flatMap((rule) => rule.nodes);
      // A node axe could not check does not count as checked.
      const checkedNodes = [results.passes, results.violations].flatMap(nodes);
      checked[`${name} ${scheme}`] = checkedNodes.length;
      counts[scheme].checked += checked[`${name} ${scheme}`];
      for (const node of checkedNodes) {
        const words = ribbonWords(node.html);
        if (words) ribbons[scheme].add(words);
        const part = RELEASE_PARTS.find((p) => node.html.startsWith(p));
        if (part) releaseParts[scheme].add(part);
      }
      for (const node of nodes(results.incomplete)) {
        const why = node.any[0]?.data?.messageKey ?? 'no reason given';
        counts[scheme].incomplete[why] = (counts[scheme].incomplete[why] ?? 0) + 1;
      }
      for (const [list, into] of [
        [results.violations, violations],
        [results.incomplete, incomplete],
      ]) {
        for (const node of nodes(list)) {
          const d = node.any[0]?.data ?? {};
          into.push({
            page: name,
            scheme,
            element: node.target.join(' '),
            html: node.html.slice(0, 120),
            text: d.fgColor,
            background: d.bgColor,
            ratio: d.contrastRatio,
            needed: d.expectedContrastRatio,
            fontSize: d.fontSize,
            fontWeight: d.fontWeight,
            why: d.messageKey ?? 'no reason given',
          });
        }
      }
    }
    await theme(page, 'light');
  });
  await keep(testInfo, 'finding-1', {
    pairs: grouped(violations, (v) => `${v.scheme} ${v.text} ${v.background} ${v.fontSize} ${v.fontWeight}`).map(
      ({ element, html, why, ...pair }) => ({ ...pair, example: html }),
    ),
    unchecked: grouped(incomplete, (v) => `${v.scheme} ${v.why} ${v.element}`).map(({ why, element, scheme, count, pages }) => ({
      why,
      element,
      scheme,
      count,
      pages,
    })),
    counts,
    checked,
    ribbons: { light: [...ribbons.light].sort(), dark: [...ribbons.dark].sort() },
    releaseParts: { light: [...releaseParts.light].sort(), dark: [...releaseParts.dark].sort() },
    violations,
  });
  // Every page, in each theme, had text for axe to check.
  expect(Object.keys(checked)).toHaveLength(visited.length * 2);
  for (const [where, count] of Object.entries(checked)) expect(count, where).toBeGreaterThan(0);
  // Every kind of ribbon was checked in each theme.
  for (const scheme of ['light', 'dark']) expect([...ribbons[scheme]].sort(), scheme).toEqual([...RIBBONS].sort());
  // The greyed lines and the marks of a title's releases were checked in each theme.
  for (const scheme of ['light', 'dark']) expect([...releaseParts[scheme]].sort(), scheme).toEqual([...RELEASE_PARTS].sort());
  expect(violations).toEqual([]);
  const notChecked = grouped(
    incomplete.filter((node) => !Object.hasOwn(LET_THROUGH, node.why)),
    (v) => `${v.scheme} ${v.why} ${v.element}`,
  ).map(({ why, element, scheme, count, pages }) => ({ why, element, scheme, count, pages }));
  expect(notChecked).toEqual([]);
});

/**
 * The edge of each checkbox drawn on the page, unticked and ticked, and of each radio button,
 * unchosen and chosen, against the colour behind it,
 * read from a screenshot of the box: the pixel that stands out most, its edge when unticked and its
 * fill when ticked (finding 35 of the follow-up). A box in the browser's own look is drawn by the
 * engine, whose edge no computed style gives, so the screenshot is what is measured, in every
 * project. Each box is put back as it was.
 */
async function tickEdges(page) {
  const edges = [];
  for (const type of ['checkbox', 'radio']) {
    const boxes = page.locator(`input[type="${type}"]`);
    for (const box of (await page.evaluate(tickBoxes, type)).filter((b) => b.drawn)) {
      const el = boxes.nth(box.index);
      // Choosing a radio button clears the others of its group, so every box of this type is put
      // back as it was, not only the one measured.
      const before = await page.evaluate((t) => [...document.querySelectorAll(`input[type="${t}"]`)].map((input) => input.checked), type);
      for (const ticked of [false, true]) {
        await el.evaluate((input, on) => {
          input.checked = on;
        }, ticked);
        const img = readPng(await el.screenshot());
        const most = mostAgainst(img, box.behind);
        const kind = type === 'checkbox' ? (ticked ? 'ticked box' : 'unticked box') : ticked ? 'chosen radio button' : 'unchosen radio button';
        edges.push({
          kind,
          name: box.name,
          border: hexOf(most.colour),
          fill: '',
          behind: hexOf(box.behind),
          ratio: most.ratio,
          shown: Math.round(most.ratio * 100) / 100,
          appearance: box.appearance,
          size: `${box.width}x${box.height}`,
          // How much of a ticked box's middle stands out from its fill: the tick. A radio button
          // has no fill: how much of its middle stands out from the page's colour, its dot.
          tick: ticked ? Math.round(markInside(img, type === 'checkbox' ? most.colour : box.behind) * 100) / 100 : null,
        });
      }
      await page.evaluate(
        ([t, states]) => {
          document.querySelectorAll(`input[type="${t}"]`).forEach((input, i) => {
            input.checked = states[i];
          });
        },
        [type, before],
      );
    }
  }
  return edges;
}

test('finding 2: the edge of every text box, select, plain button, "Menu", checkbox, ticked and unticked, and radio button, chosen and unchosen, has 3 to 1 against what is behind it, in light and in dark', async ({ page, context, isMobile }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const edges = [];
  await surveyEveryPage(page, context, s, async (name) => {
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      for (const edge of await page.evaluate(controlEdges)) edges.push({ page: name, scheme, ...edge });
      for (const edge of await tickEdges(page)) edges.push({ page: name, scheme, ...edge });
    }
    await theme(page, 'light');
  });
  const faint = edges.filter((e) => e.kind !== 'filled button' && e.ratio < 3);
  const measured = {};
  for (const e of edges) measured[e.kind] = (measured[e.kind] ?? 0) + 1;
  // The lowest edge of each kind of control in each theme, so the file says how near 3 to 1 the
  // pages come once nothing is faint.
  const lowest = {};
  for (const e of edges) {
    const key = `${e.scheme} ${e.kind}`;
    if (!lowest[key] || e.ratio < lowest[key].unrounded) {
      lowest[key] = { unrounded: e.ratio, ratio: e.shown, page: e.page, control: e.name, border: e.border, fill: e.fill, behind: e.behind };
    }
  }
  await keep(testInfo, 'finding-2', {
    pairs: grouped(faint, (e) => `${e.scheme} ${e.kind} ${e.border} ${e.fill} ${e.behind}`).map(
      ({ name, ratio, ...pair }) => ({ ...pair, example: name }),
    ),
    measured,
    lowest: Object.fromEntries(Object.entries(lowest).map(([key, { unrounded, ...rest }]) => [key, rest])),
    faint,
  });
  for (const kind of ['text box', 'select', 'plain button', 'filled button', 'unticked box', 'ticked box', 'unchosen radio button', 'chosen radio button']) {
    expect(measured[kind] ?? 0, kind).toBeGreaterThan(0);
  }
  // The phones draw "Menu", the one edge of their bar while it is closed (fix round 1 of task 11,
  // F-M4); the desktops' windows are wider than 48 rem and draw none.
  if (isMobile) expect(measured.menu ?? 0, 'menu').toBeGreaterThan(0);
  expect(faint).toEqual([]);
  // Every ticked box shows its tick over its fill, and every chosen radio button its dot.
  expect(edges.filter((e) => ['ticked box', 'chosen radio button'].includes(e.kind) && !(e.tick > 0))).toEqual([]);
});

test('finding 13: no page has more than one filled button, in light and in dark', async ({ page, context }, testInfo) => {
  test.setTimeout(SURVEY_TIMEOUT);
  const filled = {};
  const visited = await surveyEveryPage(page, context, s, async (name) => {
    for (const scheme of ['light', 'dark']) {
      await theme(page, scheme);
      filled[`${name} ${scheme}`] = (await page.evaluate(controlEdges))
        .filter((edge) => edge.kind === 'filled button')
        .map((edge) => edge.name);
    }
    await theme(page, 'light');
  });
  const crowded = Object.entries(filled).filter(([, names]) => names.length > 1);
  await keep(testInfo, 'finding-13', { crowded: Object.fromEntries(crowded), filled });
  expect(Object.keys(filled)).toHaveLength(visited.length * 2);
  // The screens whose main action is filled: sign-in, Search, a title the admin does not list,
  // every setup screen that takes setup forward, the three confirmations, the one that deletes in the
  // problem colour, and the search for a copy's right title, the season and episode of a show
  // chosen for a copy's file, a copy's two confirming screens, the form that marks a copy as bad,
  // the screens that keep a copy's file and stop keeping one, and the screen that confirms a
  // member's change of a title on her own list.
  for (const [where, names] of [
    ['signin light', ['Sign in']],
    ['search dark', ['Search']],
    ['title-search-only light', ['Add to my list']],
    ['setup-admin dark', ['Next: connections']],
    ['user-remove light', [`Remove ${s.users.member.name}`]],
    ['settings-move dark', ['Move the library']],
    ['settings-points light', ['Save']],
    ['settings-points dark', ['Save']],
    ['copy-change-search light', ['Search']],
    ['copy-change-episode dark', ['Next']],
    ['copy-change-confirm light', ['Change it']],
    ['copy-change-confirm dark', ['Change it']],
    ['copy-undo-confirm light', ['Remove the correction']],
    ['copy-undo-confirm dark', ['Remove the correction']],
    ['copy-bad-form light', ['Mark as bad']],
    ['copy-bad-form dark', ['Mark as bad']],
    ['copy-keep light', ['Keep it']],
    ['copy-keep dark', ['Keep it']],
    ['copy-unkeep light', ['Stop keeping it']],
    ['copy-unkeep dark', ['Stop keeping it']],
    ['title-change-confirm-member light', ['Change it']],
    ['title-change-confirm-member dark', ['Change it']],
  ]) {
    expect(filled[where], where).toEqual(names);
  }
  expect(Object.fromEntries(crowded)).toEqual({});
});
