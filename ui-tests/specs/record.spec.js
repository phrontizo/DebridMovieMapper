// Fix round 1 of task 7: the record of every control pressed (lib/record.js) reads the same from
// one day of the month to the next, cuts a long text at the end of a word, and writes the words of
// each element of a control apart.
import { test, expect } from '@playwright/test';
import { cell, control } from '../lib/record.js';
import { controlsOf } from '../lib/walk.js';

/** A link beside a text that holds a date of the run's clock, on day `day` of the month. */
const besideDay = (day) => ({
  kind: 'link',
  words: `Deep Field, added ${day} Dec, kept forever on the list of Sam until he has watched it`,
  near: `Deep Field added ${day} Dec, kept forever on the lists of Sam and of Jo and of Kim`,
});

// X-I1: the record writes a date as `{date}` before it cuts the text, so the cut falls in the same
// place whether the day has one digit or two.
test('a control beside a date reads the same on the 8th of a month as on the 18th', () => {
  const eighth = cell(control(besideDay(8)));
  expect(eighth).toBe(cell(control(besideDay(18))));
  expect(eighth).toContain('{date}');
  expect(eighth, 'the text is long enough to be cut').toContain('…');
});

// X-M9: a long text is cut at the end of a word, and says where it was cut.
test('the record cuts a long text at the end of a word', () => {
  const p = { kind: 'submit', words: 'Remove', near: 'Deep Field added {date}, kept forever on the lists of Sam and of Jo and Kim' };
  expect(cell(control(p))).toBe('Button "Remove" (Deep Field added {date}, kept forever on the lists of Sam…)');
  const short = { kind: 'link', words: 'Deep Field', near: 'Library' };
  expect(cell(control(short))).toBe('Link "Deep Field" (Library)');
});

// X-M9: the words of a poster's link are its title's and its ribbon's, a space apart, rather than
// run together; and the walk keeps them whole, longer than the record's cuts of 80 and 60
// characters, since the record cuts them only once it has written its dates.
test("a poster link's words are its title and its ribbon, a space apart and whole", async ({ page }) => {
  const name = 'The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Evening';
  expect(name.length).toBeGreaterThan(80);
  await page.setContent(
    `<div class="card"><a href="http://127.0.0.1/ui/title/m/1"><img alt=""><span class="name">${name}</span><span class="ribbon">Fetching</span></a></div>`,
  );
  const [link] = await page.evaluate(controlsOf, 'a[href]');
  expect(link.words).toBe(`${name} Fetching`);
  expect(link.near).toBe(name);
});
