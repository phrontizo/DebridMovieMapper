// The record of every control pressed, kept where people can read it. The walk
// (specs/clickthrough.spec.js) keeps what each page's presses did as a part, one file a page in
// each project; once the run is over, Playwright calls this module's default export, which joins
// each project's parts into target/ui-tests/measure/clickthrough-<project>.json and writes the
// page for people, target/ui-tests/clickthrough.md, which docs/clickthrough.md is a copy of. The
// page is the same from run to run: it names no run, and writes each date a page shows as
// `{date}`. The four projects' records must agree, so the page stands for all of them; where one
// differs, the teardown writes target/ui-tests/clickthrough-differences.txt and fails the run.
//
// Run on its own, `node lib/record.js <measure directory> <page>` writes the page again from the
// joined files a run kept, so the page is never edited by hand.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const out = process.env.DMM_OUT ?? '/out';

/** The project whose record the page shows, and the others are compared with. */
const FIRST = 'chromium';

/** The projects in the order the page names them. */
const PROJECTS = ['chromium', 'firefox', 'iphone', 'android'];

/** Keep `record`, what the presses of the survey's stop number `index` did in the current project. */
export async function keepPart(testInfo, index, record) {
  const dir = path.join(out, 'measure', 'clickthrough', testInfo.project.name);
  fs.mkdirSync(dir, { recursive: true });
  const body = JSON.stringify(record, null, 2);
  fs.writeFileSync(path.join(dir, `${String(index).padStart(2, '0')}-${record.page}.json`), `${body}\n`);
  await testInfo.attach(`clickthrough-${record.page}`, { body, contentType: 'application/json' });
}

/**
 * Join the parts under `measure`/clickthrough into one file a project,
 * `measure`/clickthrough-<project>.json, remove the parts, and return the joined records.
 */
export function joinParts(measure) {
  const parts = path.join(measure, 'clickthrough');
  if (!fs.existsSync(parts)) return [];
  const records = [];
  for (const project of fs.readdirSync(parts).sort(byProject)) {
    const dir = path.join(parts, project);
    const pages = fs
      .readdirSync(dir)
      .filter((f) => f.endsWith('.json'))
      .sort()
      .map((f) => JSON.parse(fs.readFileSync(path.join(dir, f), 'utf8')));
    const record = { project, pages };
    fs.writeFileSync(path.join(measure, `clickthrough-${project}.json`), `${JSON.stringify(record, null, 2)}\n`);
    records.push(record);
  }
  fs.rmSync(parts, { recursive: true, force: true });
  return records;
}

/** The joined records a run kept in `measure`, one a project. */
export function readRecords(measure) {
  return fs
    .readdirSync(measure)
    .filter((f) => /^clickthrough-[a-z]+\.json$/.test(f))
    .map((f) => JSON.parse(fs.readFileSync(path.join(measure, f), 'utf8')))
    .sort((a, b) => byProject(a.project, b.project));
}

function byProject(a, b) {
  const rank = (p) => (PROJECTS.includes(p) ? PROJECTS.indexOf(p) : PROJECTS.length);
  return rank(a) - rank(b) || a.localeCompare(b);
}

/** `text` with each date a page shows ("8 Dec", reckoned from the day of the run) as `{date}`. */
const steady = (text) => String(text ?? '').replace(/\b\d{1,2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\b/g, '{date}');

/** A cell of a Markdown table: one line, with no bar that would end it, and no date of the run. */
export const cell = (text) => steady(text).replace(/\s+/g, ' ').replaceAll('|', '\\|').trim();

/**
 * `text` cut to at most `most` characters at the end of a word, with "…" where it was cut, or one
 * long word cut where it reaches `most`. The walk keeps each text whole, and the record cuts it
 * only after `steady` has written its dates, so the cut falls in the same place on any day.
 */
function clip(text, most) {
  if (text.length <= most) return text;
  const end = text.lastIndexOf(' ', most);
  return `${(end > 0 ? text.slice(0, end) : text.slice(0, most)).replace(/[\s,;:]+$/, '')}…`;
}

/** The most characters of a control's words, and of what it stands beside, the page shows. */
const WORDS = 80;
const NEAR = 60;

/** A control as the page names it: its kind, its words, and what it stands beside. */
export function control(p) {
  const kind = { link: 'Link', submit: 'Button', button: 'Button' }[p.kind] ?? p.kind;
  const words = p.words ? `"${clip(steady(p.words), WORDS)}"` : '(no words)';
  const near = p.near ? clip(steady(p.near), NEAR) : '';
  const beside = [near, p.ariaHidden ? 'hidden from a screen reader' : ''].filter(Boolean).join(', ');
  return `${kind} ${words}${beside ? ` (${beside})` : ''}`;
}

/** What a press sent: the method, the address, and the names of the fields, never their values. */
function sent(p) {
  if (p.outcome === 'left the pages') return `nothing: it leads to ${p.ended}`;
  if (!p.sent) return 'nothing';
  const fields = p.sent.fields?.length ? ` (${p.sent.fields.join(', ')})` : '';
  const typed = p.typed?.length ? `; typed: ${p.typed.join(', ')}` : '';
  const chose = p.chose?.length ? `; chose: ${p.chose.join(', ')}` : '';
  return `${p.sent.method} ${p.sent.path}${fields}${typed}${chose}`;
}

/** What the page a press led to shows first: its heading, and its notice or its refusal. */
function says(p) {
  if (p.outcome === 'left the pages') return '';
  const parts = [p.heading ? `"${p.heading}"` : '(no heading)'];
  if (p.step) parts.push(`step "${p.step}"`);
  if (p.notice) parts.push(`notice: "${p.notice}"`);
  if (p.refusal) parts.push(`refusal: "${p.refusal}"`);
  return steady(parts.join('; '));
}

/** How a press ended: as its words promised, refused for a reason the page gives, or failed. */
function result(p) {
  if (p.failures?.length) return steady(`Failed: ${p.failures.join('; ')}`);
  if (p.outcome === 'refused') return `Refused (${p.leadsTo ?? 'no check'})`;
  if (p.outcome === 'left the pages') return 'Not followed';
  return p.leadsTo ? `Done: ${p.leadsTo}` : 'Done (no check: what it should lead to is not known)';
}

/** The columns of a row, each as the page writes it. */
const COLUMNS = [
  ['Control', control],
  ['Sent', sent],
  ['Answer', (p) => (p.chain ?? []).join(', ')],
  ['Ended on', (p) => p.ended ?? ''],
  ['The page there', says],
  ['Result', result],
];

/** A page's frame, as the page says where it was pressed. */
function frameLine(page) {
  if (!page.frame.length) return null;
  if (page.frameAsOn) {
    return `Its frame, the navigation with "Sign out" and the footer, is the same ${page.frame.length} controls as on \`${page.frameAsOn}\`, where they were pressed.`;
  }
  return `Its frame, the navigation with "Sign out" and the footer, is pressed here for every page of this scenario and person, which draw the same ${page.frame.length} controls.`;
}

/**
 * Where the projects' records differ from the first one's, one line each: a page one walked and
 * another did not, a frame or a count that differs, or a press whose row would read otherwise.
 */
export function differences(records) {
  const first = records.find((r) => r.project === FIRST) ?? records[0];
  const lines = [];
  for (const r of records) {
    if (r === first) continue;
    const pages = new Set([...first.pages, ...r.pages].map((p) => p.page));
    for (const name of pages) {
      const ours = first.pages.find((p) => p.page === name);
      const theirs = r.pages.find((p) => p.page === name);
      if (!ours || !theirs) {
        lines.push(`${name}: walked in ${ours ? first.project : r.project} only`);
        continue;
      }
      if (JSON.stringify(ours.frame) !== JSON.stringify(theirs.frame)) lines.push(`${name}: ${r.project} draws another frame`);
      if (ours.presses.length !== theirs.presses.length) {
        lines.push(`${name}: ${r.project} pressed ${theirs.presses.length} controls, ${first.project} ${ours.presses.length}`);
      }
      for (const p of ours.presses) {
        const q = theirs.presses.find((x) => x.index === p.index);
        const how = COLUMNS.filter(([, show]) => !q || cell(show(q)) !== cell(show(p))).map(([column, show]) => `${column}: ${q ? cell(show(q)) : 'not pressed'}`);
        if (how.length) lines.push(`${name}, ${cell(control(p))}: in ${r.project}, ${how.join('; ')}`);
      }
    }
  }
  return lines;
}

/**
 * The page for people, from `records`, one a project, which agree: one table a page of the survey,
 * a row a control, with what it did.
 */
export function render(records) {
  const first = records.find((r) => r.project === FIRST) ?? records[0];
  const lines = [];
  const projects = records.map((r) => r.project);
  lines.push('# Every control pressed');
  lines.push('');
  lines.push('This page is generated: do not edit it by hand.');
  lines.push('`ui-tests/lib/record.js` makes it from the walk of the browser suite (`ui-tests/specs/clickthrough.spec.js`), which opens every page the survey visits and presses every control on it once, each from a scenario nothing else has touched.');
  lines.push(`It walked in light in ${projects.join(', ')}, and their records agree on every row, so one table stands for all of them; a run whose projects differ fails and says where.`);
  lines.push('A page\'s frame, its navigation with "Sign out" and its footer, is pressed on the first page of each scenario and person, and every other page of theirs is held to draw the same frame.');
  lines.push('No control is pressed while it cannot be seen: on a window up to 48 rem wide the walk opens the bar\'s "Menu" before it presses a control "Menu" holds, and a desktop presses "Menu" itself on a window of a phone\'s width, since above 48 rem it is not drawn.');
  lines.push('A date a page shows is written `{date}`, since it is reckoned from the day of the run, so the page is the same from run to run.');
  lines.push('The browser suite fails when a whole run\'s record differs from this page; to make it again, copy the page the run writes over this one, as `docs/development.md` says under "Browser suite".');
  lines.push('');
  lines.push('Each table is a page and each row a control.');
  lines.push('"Sent" is the method, the address and the names of the fields sent, never their values, with the fields the walk typed in or chose.');
  lines.push('"Answer" gives the status of each answer, the first to what was sent and the last to where the browser ended up.');
  lines.push('"The page there" gives its heading, setup\'s step, and its notice or its refusal when it shows one.');
  lines.push('"Result" says whether the press did what its words promise, by the check the walk makes for it, whether it was refused for a reason the page gives, or whether it failed.');
  lines.push('A link that leaves the pages is listed with where it leads, and not followed.');
  lines.push('');
  const pressed = first.pages.reduce((sum, p) => sum + p.presses.length, 0);
  const found = first.pages.reduce((sum, p) => sum + p.found, 0);
  lines.push(`${first.pages.length} pages, ${found} controls on them, ${pressed} presses.`);
  lines.push('');
  const n = (count) => `${count} control${count === 1 ? '' : 's'}`;
  for (const page of first.pages) {
    lines.push(`## ${page.page}`);
    lines.push('');
    const who = page.who ? `signed in as the ${page.who}` : 'with nobody signed in';
    lines.push(`In the \`${page.scenario}\` scenario, ${who}: ${n(page.found)}, ${n(page.presses.length)} pressed here.`);
    const frame = frameLine(page);
    if (frame) lines.push(frame);
    lines.push('');
    lines.push(`| ${COLUMNS.map(([name]) => name).join(' | ')} |`);
    lines.push(`|${COLUMNS.map(() => '---|').join('')}`);
    for (const p of page.presses) lines.push(`| ${COLUMNS.map(([, show]) => cell(show(p))).join(' | ')} |`);
    lines.push('');
  }
  return `${lines.join('\n').trimEnd()}\n`;
}

/**
 * Join the parts this run kept and write the page for people, once every test of the run is over.
 * Where the projects' records differ, write what differs and fail the run.
 */
export default async function writeRecord() {
  const records = joinParts(path.join(out, 'measure'));
  if (!records.length) return;
  fs.writeFileSync(path.join(out, 'clickthrough.md'), render(records));
  const differ = differences(records);
  if (differ.length) {
    fs.writeFileSync(path.join(out, 'clickthrough-differences.txt'), `${differ.join('\n')}\n`);
    throw new Error(`The projects' records of every control pressed differ:\n${differ.slice(0, 20).join('\n')}`);
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  const [measure, page] = process.argv.slice(2);
  if (!measure || !page) {
    console.error('Usage: node lib/record.js <measure directory> <page to write>');
    process.exit(2);
  }
  const records = readRecords(measure);
  if (!records.length) {
    console.error(`${measure} holds no clickthrough-<project>.json: run the walk first.`);
    process.exit(1);
  }
  fs.writeFileSync(page, render(records));
}
