// What the walk that presses every control reads inside a page. Each function is handed to
// `page.evaluate` or `locator.evaluate`, which runs its source in the page, so each holds every
// helper it uses, or is put into every page as `window.dmmWalk` ([`walkFromInside`]) and called
// from there.

/**
 * What can be pressed on a page: every link, every button, a form's submit, image, button and
 * reset input, a details' summary, and any element given the role of a button.
 */
export const CONTROLS =
  'a[href], button, input[type="submit"], input[type="image"], input[type="button"], input[type="reset"], summary, [role="button"]';

/**
 * Each control `selector` finds on the page, in the order of the document: its place in that
 * order, its kind (`link`, `submit` for a button that sends its form, or `button`), the words a
 * person reads on it, what it stands beside (the navigation, the footer, a card's title, a table
 * row's first cell, a line of a box, a section's heading, or its form's one label), whether
 * assistive technology is told to skip it (`ariaHidden`, as a card's poster link is), and what it
 * does: a link's address and whether it leaves the pages; a submit button's form, by its method,
 * its address, and the name and value of each of its hidden fields and of the button; a button's
 * view, for the view switch. Words are whole, each element's words apart from the next by a space:
 * the record cuts them once it has written what moves from day to day (`lib/record.js`).
 */
export function controlsOf(selector) {
  const said = (el) => {
    const copy = el.cloneNode(true);
    copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
    const words = [];
    const walker = document.createTreeWalker(copy, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const text = node.textContent.trim();
      if (text) words.push(text);
    }
    return words.join(' ').replace(/\s+/g, ' ');
  };
  const named = (el) =>
    el.getAttribute('aria-label') || said(el) || [...el.querySelectorAll('img')].map((i) => i.alt).find(Boolean) || el.value || '';
  const near = (el) => {
    if (el.closest('header')) return 'navigation';
    if (el.closest('footer')) return 'footer';
    const card = el.closest('.card');
    if (card) return said(card.querySelector('.name') ?? card);
    const row = el.closest('tr');
    if (row) return said(row.querySelector('td, th') ?? row);
    const line = el.closest('li');
    if (line) return said(line.querySelector('.line') ?? line);
    const section = el.closest('section');
    const heading = section?.querySelector('h2, h3');
    if (heading) return said(heading);
    // A form's label names what its button changes only when the form has one.
    const labels = el.form?.querySelectorAll('label') ?? [];
    if (labels.length === 1) return said(labels[0]);
    return '';
  };
  return [...document.querySelectorAll(selector)].map((el, index) => {
    const base = { index, words: named(el), near: near(el), ariaHidden: el.closest('[aria-hidden="true"]') !== null };
    if (el.tagName === 'A') {
      const url = new URL(el.getAttribute('href'), location.href);
      return { ...base, kind: 'link', href: url.href, path: url.pathname + url.search, external: url.origin !== location.origin };
    }
    const form = el.form;
    if (form && (el.type === 'submit' || el.type === 'image')) {
      // A form's address is read from its attribute: a button named "action", as setup's library
      // step has, takes the place of the form's own property.
      const action = new URL(form.getAttribute('action') ?? '', location.href);
      const hidden = Object.fromEntries([...form.querySelectorAll('input[type="hidden"]')].map((i) => [i.name, i.value]));
      return {
        ...base,
        kind: 'submit',
        method: (form.getAttribute('method') ?? 'get').toUpperCase(),
        action: action.pathname,
        external: action.origin !== location.origin,
        hidden,
        button: el.name ? { name: el.name, value: el.value } : null,
      };
    }
    return { ...base, kind: 'button', view: el.dataset.view ?? null };
  });
}

/**
 * Fill the form of `button` as a person sending it would: each empty text box that `plan` names
 * gets the words the plan gives it, and each select, and each group of radio buttons, that must
 * have a choice and has none gets its first. Returns the names of the fields typed in and chosen,
 * the names of the empty fields the form requires that the plan does not name, and whether the
 * form would be sent.
 */
export function fillForm(button, plan) {
  const form = button.form;
  const typed = [];
  const chose = [];
  const unknown = [];
  const notText = ['hidden', 'checkbox', 'radio', 'submit', 'image', 'button', 'reset', 'file'];
  for (const field of form.elements) {
    if (field.disabled || !field.name) continue;
    if (field.type === 'radio') {
      const group = [...form.elements].filter((f) => f.type === 'radio' && f.name === field.name && !f.disabled);
      if (field.required && group[0] === field && !group.some((f) => f.checked)) {
        field.checked = true;
        chose.push(field.name);
      }
      continue;
    }
    if (field.tagName === 'SELECT') {
      if (!field.value && field.required) {
        const option = [...field.options].find((o) => o.value);
        if (option) {
          field.value = option.value;
          chose.push(field.name);
        }
      }
      continue;
    }
    if (!['INPUT', 'TEXTAREA'].includes(field.tagName) || notText.includes(field.type) || field.value) continue;
    if (Object.hasOwn(plan, field.name)) {
      field.value = plan[field.name];
      field.dispatchEvent(new Event('input', { bubbles: true }));
      typed.push(field.name);
    } else if (field.required) {
      unknown.push(field.name);
    }
  }
  return { typed, chose, unknown, valid: form.checkValidity() };
}

/**
 * What the page shows a person once a press has led to it: its heading, its first notice and
 * whether it is in the good colour, the words of every notice, its refusal, setup's current step,
 * whether someone is signed in, and what the walk's checks read:
 * each form's address, hidden fields and buttons' words, the first cell of each table row, the
 * titles setup's library step leaves on no list, the view of each title list and the view switch's
 * pressed button, the lines of the availability box, how many cards there are and their ids, how
 * many titles a search for a copy's right title found, the
 * card the address's fragment lands on and the card after it, a dim line, whether the bar's
 * "Menu" is open and how many of the controls it holds cannot be seen, and what the box of a
 * title's releases says of its search.
 */
export function pageSays() {
  const text = (el) => (el ? el.textContent.replace(/\s+/g, ' ').trim() : null);
  const notice = document.querySelector('[role="status"], .notice');
  const menu = document.querySelector('header details');
  const held = [...document.querySelectorAll('header .rest a[href], header .rest button')];
  return {
    menu: {
      open: menu?.open ?? false,
      unseen: held.filter((el) => {
        const r = el.getBoundingClientRect();
        return !(r.width > 0 && r.height > 0);
      }).length,
    },
    heading: text(document.querySelector('h1')),
    notice: text(notice),
    notices: [...document.querySelectorAll('[role="status"], .notice')].map(text),
    noticeGood: notice?.classList.contains('good') ?? false,
    refusal: text(document.querySelector('[role="alert"], .problem')),
    step: text(document.querySelector('[aria-current="step"]')),
    signedIn: document.querySelector('form[action="/ui/signout"]') !== null,
    forms: [...document.forms].map((f) => ({
      action: f.getAttribute('action'),
      hidden: Object.fromEntries([...f.querySelectorAll('input[type="hidden"]')].map((i) => [i.name, i.value])),
      buttons: [...f.querySelectorAll('button')].map(text),
    })),
    rows: [...document.querySelectorAll('table tr')].map((tr) => text(tr.querySelector('td'))).filter(Boolean),
    leaves: document.querySelectorAll('.leaves').length,
    views: [...document.querySelectorAll('.titles')].map((l) => (l.classList.contains('rows') ? 'rows' : l.classList.contains('grid') ? 'grid' : 'none')),
    pressedView: [...document.querySelectorAll('.view-switch button[aria-pressed="true"]')].map((b) => b.dataset.view),
    availability: [...document.querySelectorAll('.availability')].map(text),
    cards: document.querySelectorAll('.titles .card').length,
    // The titles a search for a copy's right title found.
    picks: document.querySelectorAll('ul.picks li').length,
    // Each card's id, which the card carries, or the notice in it when it has one.
    cardIds: [...document.querySelectorAll('.titles .card')].map((card) => card.id || card.querySelector('.notice[id]')?.id || null),
    // The card the address's fragment names, where its top stands and whether that is in the
    // window, and the id of the card after it in the page.
    landed: (() => {
      const id = decodeURIComponent(location.hash.slice(1));
      const el = id ? document.getElementById(id) : null;
      const card = el?.closest('.titles .card');
      if (!card) return null;
      const cards = [...document.querySelectorAll('.titles .card')];
      const after = cards[cards.indexOf(card) + 1];
      const top = el.getBoundingClientRect().top;
      return {
        id,
        top: Math.round(top),
        inWindow: top >= 0 && top < innerHeight,
        next: after ? after.id || after.querySelector('.notice[id]')?.id || null : null,
      };
    })(),
    dim: text(document.querySelector('main p.dim')),
    // What the box of a title's releases says of its search: how many it found, or why it could
    // not search.
    releases: text(document.querySelector('section.releases p.dim, section.releases p.problem')),
  };
}

/**
 * Wait until the page has settled: a title's page asks what is available once it loads, and the
 * box has its answer, or its link back, before anything on the page is pressed.
 */
export function settled() {
  const busy = () => document.querySelector('.availability[aria-busy="true"]') !== null;
  if (!busy()) return Promise.resolve();
  return new Promise((done) => {
    const watch = new MutationObserver(() => {
      if (busy()) return;
      watch.disconnect();
      done();
    });
    watch.observe(document.body, { subtree: true, attributes: true, attributeFilter: ['aria-busy'] });
  });
}

/**
 * Make the walk's helpers callable from inside every page `page` loads from now on, as
 * `window.dmmWalk`. An init script runs outside the page's content security policy, and the pages'
 * own script never sees it.
 */
export async function walkFromInside(page) {
  await page.addInitScript({
    content: `window.dmmWalk = { controlsOf: ${controlsOf}, fillForm: ${fillForm}, pageSays: ${pageSays}, settled: ${settled} };`,
  });
}

/**
 * Get control `el` ready to be pressed, in one call: once the page has settled, its place among
 * the page's controls and what it is, what the page shows before the press, and, for a submit
 * button, its form filled with `plan` ([`fillForm`]) and the name and value of each field it would
 * send. Needs [`walkFromInside`].
 */
export async function prepare(el, [selector, plan]) {
  const walk = window.dmmWalk;
  await walk.settled();
  const at = [...document.querySelectorAll(selector)].indexOf(el);
  const control = walk.controlsOf(selector)[at];
  const before = walk.pageSays();
  let filled = null;
  let sent = {};
  if (control?.kind === 'submit' && !control.external) {
    filled = walk.fillForm(el, plan);
    if (filled.valid && !filled.unknown.length) sent = Object.fromEntries(new FormData(el.form, el));
  }
  return { at, control, before, filled, sent };
}

/**
 * How many controls the HTML `html` holds, counted from its tags as [`CONTROLS`] finds them in the
 * page: each link with an address, each button, each submit, image, button and reset input, each
 * summary, and each other element given the role of a button. The walk holds what it finds in the
 * page as drawn to this count, less each link of a title's availability box, which the page's
 * script replaces with the box's answer.
 */
export function controlsInHtml(html) {
  const count = (pattern) => (html.match(pattern) ?? []).length;
  return (
    count(/<a\s[^>]*\bhref=/g) +
    count(/<button\b/g) +
    count(/<input\s[^>]*\btype="(submit|image|button|reset)"/g) +
    count(/<summary\b/g) +
    // An element counted above for its tag, in either order of its attributes, is not counted
    // again for its role.
    count(/<(?!a\s[^>]*\bhref=|button\b|summary\b|input\s[^>]*\btype="(submit|image|button|reset)")[a-z][a-z0-9-]*\s[^>]*\brole="button"/g)
  );
}

/**
 * How many links of the page's availability boxes its script has replaced with their answers: the
 * boxes that ask what is available (`data-availability`) and no longer hold a link.
 */
export function replacedLinks() {
  return [...document.querySelectorAll('[data-availability]')].filter((box) => !box.querySelector('.availability a[href]')).length;
}
