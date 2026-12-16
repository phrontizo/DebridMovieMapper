// Measurements taken inside a page. Each function is handed to `page.evaluate`, which runs its
// source in the page, so each holds every helper it uses.

/**
 * The edge of every visible text box, select, button and the bar's "Menu" against what is behind
 * it, with the ratio worked out from the computed colours by the WCAG formula. A button whose own
 * fill stands out by 3 to 1 is a filled button, its fill being its edge; any other is a plain
 * button, whose edge is its border. `ratio` is unrounded, for the comparison with 3; `shown` is
 * rounded.
 *
 * WebKit paints a select with a fill of its own, which its computed background does not give, so
 * on the `iphone` project a select's `fill` here is not what is on screen. The border, which is
 * the select's edge against the page in every engine, is computed the same way in all four.
 */
export function controlEdges() {
  const parse = (text) => {
    const m = /^rgba?\(([^)]+)\)$/.exec((text ?? '').trim());
    if (!m) throw new Error(`a colour this measurement does not read: ${text}`);
    const v = m[1].split(/[\s,/]+/).filter(Boolean).map(Number);
    if (v.length < 3 || v.some(Number.isNaN)) throw new Error(`a colour this measurement does not read: ${text}`);
    return [v[0], v[1], v[2], v.length > 3 ? v[3] : 1];
  };
  const over = (top, under) => [0, 1, 2].map((i) => top[i] * top[3] + under[i] * (1 - top[3])).concat(1);
  const linear = (c) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  const luminance = (c) => 0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2]);
  const contrast = (a, b) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const hex = (c) => `#${c.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, '0')).join('')}`;
  // A colour is read from `background-color` only, so a gradient or an image under a control, which
  // that does not give, would be measured against the colour beneath it: it fails the measurement
  // instead, as a colour this cannot read does.
  const plain = (el) => {
    const image = getComputedStyle(el).backgroundImage;
    if (image && image !== 'none') throw new Error(`a background image this measurement does not read: ${image}`);
  };
  const behind = (el) => {
    const chain = [];
    for (let a = el.parentElement; a; a = a.parentElement) chain.unshift(a);
    let colour = [255, 255, 255, 1];
    for (const a of chain) {
      plain(a);
      const bg = parse(getComputedStyle(a).backgroundColor);
      if (bg[3] > 0) colour = over(bg, colour);
    }
    return colour;
  };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  // The words a control shows: a button that waits holds the words it does not show, hidden.
  const shown = (el) => {
    const copy = el.cloneNode(true);
    copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
    return copy.textContent;
  };
  const nameOf = (el) =>
    (el.getAttribute('aria-label') || el.labels?.[0]?.textContent || shown(el) || el.name || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 60);
  const notText = ['hidden', 'checkbox', 'radio', 'submit', 'button', 'reset', 'image', 'file', 'range', 'color'];
  const textBox = `input${notText.map((t) => `:not([type="${t}"])`).join('')}, textarea`;
  // The bar's "Menu" is a `summary` with a control's edge (finding 36 of the follow-up).
  const controls = document.querySelectorAll(`${textBox}, select, button, summary`);
  return [...controls].filter(visible).map((el) => {
    plain(el);
    const cs = getComputedStyle(el);
    const back = behind(el);
    const fill = over(parse(cs.backgroundColor), back);
    const bordered = cs.borderTopStyle !== 'none' && parseFloat(cs.borderTopWidth) > 0;
    const border = bordered ? over(parse(cs.borderTopColor), fill) : fill;
    const fillRatio = contrast(fill, back);
    const ratio = Math.max(contrast(border, back), fillRatio);
    const kind =
      el.tagName === 'BUTTON'
        ? fillRatio >= 3
          ? 'filled button'
          : 'plain button'
        : el.tagName === 'SELECT'
          ? 'select'
          : el.tagName === 'SUMMARY'
            ? 'menu'
            : 'text box';
    return {
      kind,
      name: nameOf(el),
      border: hex(border),
      fill: hex(fill),
      behind: hex(back),
      ratio,
      shown: Math.round(ratio * 100) / 100,
    };
  });
}

/**
 * How the page's frame stands (findings 36 and 43 of the follow-up): the bar's height and the rows
 * its controls and the person's name stand in, a row being those whose boxes overlap from top to
 * bottom, with each row's words, and whether DMM's name, which the bar centres on its height and so
 * could bridge two rows, stands beside the first; whether "Menu" is drawn and open; each control
 * drawn in the bar, with its words, its
 * box and whether it marks the current page, its colour and weight, and on how many lines its words
 * run; the gap between each two
 * controls of the bar that follow each other; every element drawn whose words are "DMM", where it
 * stands and whether it is a link; the page's title; and the box of the page's heading.
 */
export function frameLook() {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  const words = (el) => el.textContent.replace(/\s+/g, ' ').trim();
  const tenth = (n) => Math.round(n * 10) / 10;
  const box = (el) => {
    const r = el.getBoundingClientRect();
    return { left: tenth(r.left), top: tenth(r.top), right: tenth(r.right), bottom: tenth(r.bottom), width: tenth(r.width), height: tenth(r.height) };
  };
  // On how many lines an element's words run: the tops of its texts' boxes that have a size.
  const lines = (el) => {
    const tops = new Set();
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (!node.textContent.trim()) continue;
      const range = document.createRange();
      range.selectNodeContents(node);
      for (const r of range.getClientRects()) if (r.width > 0 && r.height > 0) tops.add(Math.round(r.top));
    }
    return tops.size;
  };
  const bar = document.querySelector('header.bar');
  const parts = bar ? [...bar.querySelectorAll('a[href], summary, button, .who > span')].filter(visible) : [];
  const rows = [];
  for (const el of parts) {
    const r = el.getBoundingClientRect();
    const row = rows.find((x) => r.top < x.bottom && r.bottom > x.top);
    if (row) {
      row.top = Math.min(row.top, r.top);
      row.bottom = Math.max(row.bottom, r.bottom);
      row.words.push(words(el));
    } else {
      rows.push({ top: r.top, bottom: r.bottom, words: [words(el)] });
    }
  }
  const controls = bar ? [...bar.querySelectorAll('a[href], summary, button')].filter(visible) : [];
  const gaps = [];
  for (let i = 1; i < controls.length; i++) {
    const [a, b] = [controls[i - 1].getBoundingClientRect(), controls[i].getBoundingClientRect()];
    const dx = Math.max(0, b.left - a.right, a.left - b.right);
    const dy = Math.max(0, b.top - a.bottom, a.top - b.bottom);
    gaps.push({ between: [words(controls[i - 1]), words(controls[i])], gap: tenth(Math.hypot(dx, dy)) });
  }
  const details = bar?.querySelector('details');
  const named = [...document.body.querySelectorAll('*')].filter(
    (el) => visible(el) && [...el.childNodes].some((n) => n.nodeType === Node.TEXT_NODE && n.textContent.trim() === 'DMM'),
  );
  const heading = document.querySelector('h1');
  // The accent token as a computed colour reads, `rgb(r, g, b)`.
  const accent = getComputedStyle(document.documentElement).getPropertyValue('--accent').trim();
  const channels = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(accent)?.slice(1).map((h) => parseInt(h, 16));
  return {
    title: document.title,
    width: document.documentElement.clientWidth,
    accent: channels ? `rgb(${channels.join(', ')})` : accent,
    bar: bar
      ? {
          height: tenth(bar.getBoundingClientRect().height),
          rows: rows.map((r) => r.words),
          // Whether DMM's name, where the bar shows it, stands beside the first row.
          nameBeside: (() => {
            const name = bar.querySelector('.dmm');
            if (!name || !visible(name) || !rows.length) return null;
            const r = name.getBoundingClientRect();
            return r.top < rows[0].bottom && r.bottom > rows[0].top;
          })(),
          // The space from DMM's name, where the bar shows it, to the first link, and the space
          // between the first two links, so that the name is seen to stand apart from them.
          nameGap: (() => {
            const name = bar.querySelector('.dmm');
            const first = bar.querySelector('nav a[href]');
            if (!name || !visible(name) || !first) return null;
            return tenth(first.getBoundingClientRect().left - name.getBoundingClientRect().right);
          })(),
          linksGap: (() => {
            const [a, b] = [...bar.querySelectorAll('nav a[href]')].filter(visible);
            return a && b ? tenth(b.getBoundingClientRect().left - a.getBoundingClientRect().right) : null;
          })(),
        }
      : null,
    menu: details ? { drawn: visible(details.querySelector('summary')), open: details.open } : null,
    controls: controls.map((el) => ({
      words: words(el),
      kind: el.tagName.toLowerCase(),
      ...box(el),
      current: el.getAttribute('aria-current'),
      colour: getComputedStyle(el).color,
      weight: getComputedStyle(el).fontWeight,
      lines: lines(el),
    })),
    gaps,
    hidden: bar ? [...bar.querySelectorAll('a[href], button')].filter((el) => !visible(el)).map(words) : [],
    dmm: named.map((el) => ({
      where: el.closest('header.bar') ? 'bar' : el.closest('footer') ? 'footer' : el.closest('header') ? 'header' : 'elsewhere',
      link: !!el.closest('a'),
      ...box(el),
    })),
    heading: heading && visible(heading) ? { words: words(heading), ...box(heading) } : null,
  };
}

/**
 * Every checkbox of the page, or with `type` "radio" every radio button, in the order
 * `input[type="…"]` finds them: its place in that order, whether it is drawn, its name, the colour
 * behind it, worked out as `controlEdges` works it out, and the look the stylesheet gives it
 * (`appearance`). Its edge is not read here: a box in the browser's own look
 * is drawn by the engine and its edge is in no property, so finding 2's spec reads it from a
 * screenshot (finding 35 of the follow-up).
 */
export function tickBoxes(type = 'checkbox') {
  const parse = (text) => {
    const m = /^rgba?\(([^)]+)\)$/.exec((text ?? '').trim());
    if (!m) throw new Error(`a colour this measurement does not read: ${text}`);
    const v = m[1].split(/[\s,/]+/).filter(Boolean).map(Number);
    if (v.length < 3 || v.some(Number.isNaN)) throw new Error(`a colour this measurement does not read: ${text}`);
    return [v[0], v[1], v[2], v.length > 3 ? v[3] : 1];
  };
  const over = (top, under) => [0, 1, 2].map((i) => top[i] * top[3] + under[i] * (1 - top[3])).concat(1);
  const behind = (el) => {
    const chain = [];
    for (let a = el.parentElement; a; a = a.parentElement) chain.unshift(a);
    let colour = [255, 255, 255, 1];
    for (const a of chain) {
      const image = getComputedStyle(a).backgroundImage;
      if (image && image !== 'none') throw new Error(`a background image this measurement does not read: ${image}`);
      const bg = parse(getComputedStyle(a).backgroundColor);
      if (bg[3] > 0) colour = over(bg, colour);
    }
    return colour.slice(0, 3).map(Math.round);
  };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  return [...document.querySelectorAll(`input[type="${type}"]`)].map((el, index) => {
    const label = el.closest('label') ?? (el.id ? document.querySelector(`label[for="${CSS.escape(el.id)}"]`) : null);
    const r = el.getBoundingClientRect();
    return {
      index,
      drawn: visible(el),
      name: (el.getAttribute('aria-label') || label?.textContent || el.name || '').replace(/\s+/g, ' ').trim().slice(0, 60),
      behind: behind(el),
      appearance: getComputedStyle(el).appearance,
      width: Math.round(r.width * 10) / 10,
      height: Math.round(r.height * 10) / 10,
    };
  });
}

/**
 * How one button looks, for a state the survey does not see, such as a button that waits or one
 * held down: the words it shows, its box, the contrast of its words against its fill and of its
 * edge against what is behind it, worked out as `controlEdges` works them out, whether it is moved,
 * whether it is marked as one that cannot be pressed, and whether its form is marked busy. Handed
 * to `locator.evaluate`, which passes the button, or to `page.evaluate` with a selector for it,
 * which works while the page waits for a navigation that a locator would wait for.
 */
export function buttonLook(target) {
  const el = typeof target === 'string' ? document.querySelector(target) : target;
  if (!el) throw new Error(`no button for ${target}`);
  const parse = (text) => {
    const m = /^rgba?\(([^)]+)\)$/.exec((text ?? '').trim());
    if (!m) throw new Error(`a colour this measurement does not read: ${text}`);
    const v = m[1].split(/[\s,/]+/).filter(Boolean).map(Number);
    if (v.length < 3 || v.some(Number.isNaN)) throw new Error(`a colour this measurement does not read: ${text}`);
    return [v[0], v[1], v[2], v.length > 3 ? v[3] : 1];
  };
  const over = (top, under) => [0, 1, 2].map((i) => top[i] * top[3] + under[i] * (1 - top[3])).concat(1);
  const linear = (c) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  const luminance = (c) => 0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2]);
  const contrast = (a, b) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const hex = (c) => `#${c.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, '0')).join('')}`;
  const plain = (a) => {
    const image = getComputedStyle(a).backgroundImage;
    if (image && image !== 'none') throw new Error(`a background image this measurement does not read: ${image}`);
  };
  const chain = [];
  for (let a = el.parentElement; a; a = a.parentElement) chain.unshift(a);
  let back = [255, 255, 255, 1];
  for (const a of chain) {
    plain(a);
    const bg = parse(getComputedStyle(a).backgroundColor);
    if (bg[3] > 0) back = over(bg, back);
  }
  plain(el);
  const cs = getComputedStyle(el);
  const fill = over(parse(cs.backgroundColor), back);
  const bordered = cs.borderTopStyle !== 'none' && parseFloat(cs.borderTopWidth) > 0;
  const border = bordered ? over(parse(cs.borderTopColor), fill) : fill;
  // The words are in the colour of the element that holds them, which a button's spans inherit.
  const shownWords = [...el.querySelectorAll('*')].find(
    (n) => n.children.length === 0 && n.textContent.trim() && getComputedStyle(n).visibility === 'visible',
  );
  const words = over(parse(getComputedStyle(shownWords ?? el).color), fill);
  const copy = el.cloneNode(true);
  copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
  const r = el.getBoundingClientRect();
  return {
    words: copy.textContent.replace(/\s+/g, ' ').trim(),
    width: r.width,
    height: r.height,
    left: r.left,
    top: r.top,
    fill: hex(fill),
    ink: hex(words),
    behind: hex(back),
    wordsRatio: contrast(words, fill),
    edgeRatio: Math.max(contrast(border, back), contrast(fill, back)),
    transform: cs.transform,
    disabled: el.getAttribute('aria-disabled'),
    formBusy: el.form?.getAttribute('aria-busy') ?? null,
    // The least width set on the button itself, by app.js while its form waits.
    ownMinWidth: el.style.minWidth,
  };
}

/**
 * How each submit button of a form that waits (`data-busy`) changes while it waits. Each is
 * pressed with `requestSubmit` while the page cancels the sending, so that app.js shows the
 * waiting state with no navigation, and then the page is sent the event a restore from the
 * back-forward cache sends (`pageshow` with `persisted`). For each visible button: its form (method,
 * address, whether it offers a Jellyfin account, and its buttons' words), its own words, the words
 * it shows while it waits, its box at rest, while it waits and after the restore, whether a text box
 * or a select at its left on its line can give way to it, the least width, the width and the row's
 * wrapping left on the page after the restore, and the controls and words of its row whose line
 * changed while it waited: the table's row it stands in, or else the form's parent block. A button
 * in a cell laid out as a table's cell also has its form's box at rest and while it waits, and the
 * cells of its table that start elsewhere while it waits. A field the form requires is filled for
 * the press and emptied again, and a group of radio buttons it requires has its first chosen for
 * the press and none after; a form that still would not be sent is reported, not pressed.
 */
export function waitingGrowth() {
  const boxOf = (el) => {
    const r = el.getBoundingClientRect();
    return { left: r.left, top: r.top, width: r.width, height: r.height };
  };
  const wordsOf = (el) => el.textContent.replace(/\s+/g, ' ').trim();
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  const describe = (el) =>
    el.tagName.toLowerCase() + [...el.classList].map((c) => `.${c}`).join('') + (el.textContent ? ` "${wordsOf(el).slice(0, 30)}"` : '');
  // Where each cell of `table` starts.
  const starts = (table) => [...table.querySelectorAll('td, th')].map((cell) => cell.getBoundingClientRect().left);
  const cancel = (event) => event.preventDefault();
  window.addEventListener('submit', cancel);
  const found = [];
  try {
    for (const form of document.querySelectorAll('form[data-busy]')) {
      const buttons = [...form.elements].filter((el) => el.tagName === 'BUTTON' && el.type === 'submit' && visible(el));
      for (const button of buttons) {
        const action = form.getAttribute('action');
        // The form as the spec's lists of forms know it.
        const kind = {
          method: (form.getAttribute('method') ?? 'get').toUpperCase(),
          path: new URL(action ?? '', location.href).pathname,
          jellyfin: !!form.querySelector('select[name="jellyfin"]'),
          labels: [...form.querySelectorAll('button')].map((b) => wordsOf(b)),
        };
        const filled = [];
        const chosen = [];
        for (const field of form.querySelectorAll('input[required], select[required]')) {
          if (field.type === 'radio') {
            // A group of radio buttons gets its first chosen, as a person sending it chooses one.
            if (!form.querySelector(`input[type="radio"][name="${CSS.escape(field.name)}"]:checked`)) {
              field.checked = true;
              chosen.push(field);
            }
          } else if (!field.value) {
            field.value = field.type === 'password' ? 'password1' : 'x';
            filled.push(field);
          }
        }
        const empty = () => {
          for (const field of filled) field.value = '';
          for (const field of chosen) field.checked = false;
        };
        if (!form.checkValidity()) {
          found.push({ action, kind, own: wordsOf(button), skipped: 'the form would not be sent' });
          empty();
          continue;
        }
        // The lines of what lies around the button: each control and each element that holds words
        // directly, in its row, but the button's own words. The row is the table's row the button
        // stands in, as a table's or as a block, or else the block that holds the form.
        const holder = button.closest('tr') ?? form.parentElement;
        const around = [...holder.querySelectorAll('*')].filter(
          (el) =>
            !button.contains(el) &&
            visible(el) &&
            (['BUTTON', 'SELECT', 'INPUT', 'A', 'LABEL'].includes(el.tagName) ||
              [...el.childNodes].some((n) => n.nodeType === Node.TEXT_NODE && n.textContent.trim())),
        );
        const before = around.map((el) => Math.round(el.getBoundingClientRect().top));
        const own = wordsOf(button);
        const rest = boxOf(button);
        // Whether something at the button's left can give way to it: a text box or a select of its
        // form, on its line.
        const givesWay = [...form.querySelectorAll('select, input:not([type="hidden"]):not([type="checkbox"])')].some((control) => {
          const r = control.getBoundingClientRect();
          return r.width > 0 && r.right <= rest.left + 1 && r.top < rest.top + rest.height && r.bottom > rest.top;
        });
        // A cell counts only while it is laid out as a table's cell, not where the table is drawn
        // as blocks.
        const cell = button.closest('td, th');
        const table = cell && getComputedStyle(cell).display === 'table-cell' ? cell.closest('table') : null;
        const formRest = boxOf(form);
        const cellsRest = table ? starts(table) : [];
        form.requestSubmit(button);
        const waiting = boxOf(button);
        const shown = wordsOf(button);
        const formWaiting = boxOf(form);
        const cellsWaiting = table ? starts(table) : [];
        const moved = around
          .map((el, i) => ({ el, was: before[i], now: Math.round(el.getBoundingClientRect().top) }))
          .filter(({ el, was, now }) => el.isConnected && Math.abs(now - was) > 1)
          .map(({ el, was, now }) => ({ element: describe(el), by: now - was }));
        const cellsMoved = cellsRest
          .map((was, i) => ({ cell: i, by: Math.round((cellsWaiting[i] - was) * 10) / 10 }))
          .filter(({ by }) => Math.abs(by) > 0.5);
        window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
        const restored = boxOf(button);
        found.push({
          action,
          kind,
          own,
          busy: form.dataset.busy,
          shown,
          restoredWords: wordsOf(button),
          rest,
          waiting,
          restored,
          growth: Math.round((waiting.width - rest.width) * 10) / 10,
          givesWay,
          inTable: !!table,
          form: table ? { rest: formRest, waiting: formWaiting } : null,
          cellsMoved,
          leftOwnMinWidth: button.style.minWidth,
          leftFormWrap: form.style.flexWrap,
          leftFormWidth: form.style.width + form.style.maxWidth,
          formBusyAfter: form.getAttribute('aria-busy'),
          disabledAfter: button.getAttribute('aria-disabled'),
          moved,
        });
        empty();
      }
    }
  } finally {
    window.removeEventListener('submit', cancel);
  }
  return found;
}

/**
 * The size of every control finding 3 of the audit is about: buttons (the view switch's apart),
 * the main navigation's links, the bar's "Menu", the filter pills, selects, text boxes, the label of
 * each checkbox and radio button (or the control itself when it has none), and every other link
 * that stands alone, outside a sentence. Also the gap between each two buttons next to each other
 * on one card, and in one line of a title page's box, and between each two controls of the bar
 * drawn one after the other.
 */
export function targetSizes() {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  // The words a control shows: a button that waits holds the words it does not show, hidden.
  const shown = (el) => {
    const copy = el.cloneNode(true);
    copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
    return copy.textContent;
  };
  const nameOf = (el) =>
    (el.getAttribute('aria-label') || el.labels?.[0]?.textContent || shown(el) || el.getAttribute('name') || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 60);
  const found = [];
  const add = (kind, el) => {
    if (!visible(el)) return;
    const r = el.getBoundingClientRect();
    found.push({ kind, name: nameOf(el), height: Math.round(r.height * 10) / 10, width: Math.round(r.width * 10) / 10 });
  };
  const notText = ['hidden', 'checkbox', 'radio', 'submit', 'button', 'reset', 'image', 'file', 'range', 'color'];
  const textBox = `input${notText.map((t) => `:not([type="${t}"])`).join('')}, textarea`;
  document.querySelectorAll('button').forEach((el) => add(el.closest('.view-switch') ? 'view switch' : 'button', el));
  document.querySelectorAll('header nav a').forEach((el) => add('navigation link', el));
  // "Menu", which up to 48 rem opens what else the bar holds (finding 36 of the follow-up).
  document.querySelectorAll('header summary').forEach((el) => add('menu', el));
  document.querySelectorAll('a.pill').forEach((el) => add('filter pill', el));
  document.querySelectorAll('select').forEach((el) => add('select', el));
  document.querySelectorAll(textBox).forEach((el) => add('text box', el));
  document.querySelectorAll('input[type="checkbox"]').forEach((box) => {
    const label = box.closest('label') ?? (box.id ? document.querySelector(`label[for="${CSS.escape(box.id)}"]`) : null);
    if (label) add('checkbox label', label);
    else add('checkbox with no label', box);
  });
  document.querySelectorAll('input[type="radio"]').forEach((radio) => {
    const label = radio.closest('label') ?? (radio.id ? document.querySelector(`label[for="${CSS.escape(radio.id)}"]`) : null);
    if (label) add('radio button label', label);
    else add('radio button with no label', radio);
  });
  // A link stands alone when nothing else in its block is a word: the footer's About, a table's
  // Remove, "Check what can be fetched". A link in a sentence is not measured. A card's name is
  // measured on its own (`card name`), with the largest other link to the same address in its
  // card, its poster: the poster is the target that opens the title (round 1 of task 10, C-M1).
  const block = 'p, li, td, th, h1, h2, h3, h4, h5, h6, dd, dt, label, footer, nav, section, article, div';
  document.querySelectorAll('a[href]').forEach((a) => {
    if (a.closest('header nav') || a.classList.contains('pill')) return;
    if (a.getAttribute('aria-hidden') === 'true') return;
    const card = a.closest('.titles .card');
    if (card && a.closest('.name')) {
      if (!visible(a)) return;
      const r = a.getBoundingClientRect();
      const twins = [...card.querySelectorAll('a[href]')]
        .filter((other) => other !== a && other.getAttribute('href') === a.getAttribute('href'))
        .map((other) => other.getBoundingClientRect())
        .sort((x, y) => y.width * y.height - x.width * x.height);
      found.push({
        kind: 'card name',
        name: nameOf(a),
        height: Math.round(r.height * 10) / 10,
        width: Math.round(r.width * 10) / 10,
        twin: twins.length ? { width: Math.round(twins[0].width * 10) / 10, height: Math.round(twins[0].height * 10) / 10 } : null,
      });
      return;
    }
    const around = a.parentElement?.closest(block);
    const rest = (around?.textContent ?? '').replace(a.textContent, '');
    if (!/\p{L}/u.test(rest)) add('standalone link', a);
  });
  const gaps = [];
  const between = (where, holder, name) => {
    const boxes = [...holder.querySelectorAll('button')].filter(visible).map((b) => b.getBoundingClientRect());
    for (let i = 1; i < boxes.length; i++) {
      const [a, b] = [boxes[i - 1], boxes[i]];
      const dx = Math.max(0, b.left - a.right, a.left - b.right);
      const dy = Math.max(0, b.top - a.bottom, a.top - b.bottom);
      gaps.push({ where, name, gap: Math.round(Math.hypot(dx, dy) * 10) / 10 });
    }
  };
  document.querySelectorAll('.titles .card').forEach((card) => between('card', card, nameOf(card.querySelector('.name') ?? card)));
  document.querySelectorAll('.box li').forEach((line) => between('box', line, nameOf(line).slice(0, 40)));
  // Each two controls of the bar that follow each other, as it is drawn (finding 36 of the
  // follow-up).
  document.querySelectorAll('header.bar').forEach((bar) => {
    const boxes = [...bar.querySelectorAll('a[href], summary, button')].filter(visible);
    for (let i = 1; i < boxes.length; i++) {
      const [a, b] = [boxes[i - 1].getBoundingClientRect(), boxes[i].getBoundingClientRect()];
      const dx = Math.max(0, b.left - a.right, a.left - b.right);
      const dy = Math.max(0, b.top - a.bottom, a.top - b.bottom);
      gaps.push({ where: 'bar', name: `${nameOf(boxes[i - 1])} and ${nameOf(boxes[i])}`, gap: Math.round(Math.hypot(dx, dy) * 10) / 10 });
    }
  });
  return { found, gaps };
}

/**
 * How the names of the cards stand (finding 41 of the follow-up). For each row of each grid of
 * titles, the cards whose boxes start at one height: each card's name, whether it is a link, where
 * the first line of its words starts, on how many lines its words run, the space from the bottom of
 * its last line to the top of the line or the buttons under it and what that is (its class), its
 * link's height and width, and the size of the largest other link to the same address in its card,
 * its poster. For each year a card shows, whether it is inside the name's link and inside that
 * link's box, or, on an unmatched item, inside the name's box. Also the least height of a target on
 * this screen: 44 pixels under a finger or on a screen under 40 rem, else 32.
 */
export function cardNames() {
  const target = matchMedia('(pointer: coarse), (max-width: 40rem)').matches ? 44 : 32;
  const words = (el) => el.textContent.replace(/\s+/g, ' ').trim();
  const tenth = (n) => Math.round(n * 10) / 10;
  // The boxes of the lines of an element's words: each of its texts' boxes that has a size.
  const wordBoxes = (el) => {
    const boxes = [];
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (!node.textContent.trim()) continue;
      const range = document.createRange();
      range.selectNodeContents(node);
      boxes.push(...[...range.getClientRects()].filter((r) => r.width > 0 && r.height > 0));
    }
    return boxes;
  };
  // Where the first line of an element's words starts.
  const wordsTop = (el) => wordBoxes(el)[0]?.top ?? null;
  // The next element after `el` that is drawn.
  const nextShown = (el) => {
    for (let next = el.nextElementSibling; next; next = next.nextElementSibling) {
      const r = next.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) return next;
    }
    return null;
  };
  const inside = (inner, outer) =>
    inner.left >= outer.left - 0.5 && inner.right <= outer.right + 0.5 && inner.top >= outer.top - 0.5 && inner.bottom <= outer.bottom + 0.5;
  const rows = [];
  const years = [];
  for (const list of document.querySelectorAll('.titles.grid')) {
    const byTop = new Map();
    for (const card of list.querySelectorAll('.card')) {
      const box = card.getBoundingClientRect();
      if (box.width === 0 || box.height === 0) continue;
      const name = card.querySelector('.name');
      const link = name.querySelector('a');
      const key = Math.round(box.top);
      const row = byTop.get(key) ?? [];
      const lines = wordBoxes(name);
      const next = nextShown(name);
      const linkBox = link?.getBoundingClientRect();
      const twin = link
        ? [...card.querySelectorAll('a[href]')]
            .filter((other) => other !== link && other.getAttribute('href') === link.getAttribute('href'))
            .map((other) => other.getBoundingClientRect())
            .sort((x, y) => y.width * y.height - x.width * x.height)[0]
        : null;
      row.push({
        name: words(name),
        link: !!link,
        wordsTop: tenth(wordsTop(name)),
        lines: new Set(lines.map((r) => Math.round(r.top))).size,
        under: next ? tenth(next.getBoundingClientRect().top - Math.max(...lines.map((r) => r.bottom))) : null,
        next: next ? next.className : null,
        nameHeight: tenth(name.getBoundingClientRect().height),
        wordsWidth: tenth(Math.max(...lines.map((r) => r.right)) - Math.min(...lines.map((r) => r.left))),
        linkHeight: linkBox ? tenth(linkBox.height) : null,
        linkWidth: linkBox ? tenth(linkBox.width) : null,
        twin: twin ? { width: tenth(twin.width), height: tenth(twin.height) } : null,
      });
      byTop.set(key, row);
      const year = name.querySelector('.year');
      if (year) {
        const holder = link ?? name;
        years.push({
          name: words(name),
          inLink: link ? year.closest('a') === link : null,
          inBox: inside(year.getBoundingClientRect(), holder.getBoundingClientRect()),
        });
      }
    }
    for (const cards of byTop.values()) rows.push(cards);
  }
  return { target, rows, years };
}

/**
 * How far the page scrolls sideways, in CSS pixels, and the elements that reach past its right
 * edge outside a container that scrolls on its own, widest first. Also each container that scrolls
 * on its own and is too narrow for what it holds, with how far it scrolls: that does not move the
 * page, but it is what the narrow page hides.
 */
export function sidewaysScroll() {
  const root = document.documentElement;
  const width = root.clientWidth;
  const inScroller = (el) => {
    for (let a = el.parentElement; a && a !== document.body; a = a.parentElement) {
      if (['auto', 'scroll'].includes(getComputedStyle(a).overflowX)) return true;
    }
    return false;
  };
  const describe = (el) =>
    el.tagName.toLowerCase() + (el.id ? `#${el.id}` : '') + [...el.classList].map((c) => `.${c}`).join('');
  const past = [...document.body.querySelectorAll('*')]
    .map((el) => [el, el.getBoundingClientRect()])
    .filter(([el, r]) => r.width > 0 && r.right > width + 0.5 && !inScroller(el))
    .map(([el, r]) => ({ element: describe(el), right: Math.round(r.right), width: Math.round(r.width) }))
    .sort((a, b) => b.right - a.right)
    .slice(0, 5);
  const scrollers = [...document.body.querySelectorAll('*')]
    .filter((el) => ['auto', 'scroll'].includes(getComputedStyle(el).overflowX) && el.scrollWidth > el.clientWidth)
    .map((el) => ({ element: describe(el), by: el.scrollWidth - el.clientWidth, shows: el.clientWidth }));
  return { overflow: root.scrollWidth - width, width, past, scrollers };
}

/**
 * Every control that a container hides, in part or whole, at the scroll it shows when the page
 * loads: a button, a link, a select, a text box or a checkbox that reaches past the left or right
 * edge of a box that scrolls on its own (`overflow-x` of `auto` or `scroll`) or clips what it
 * holds (`hidden` or `clip`). Only a control that reaches past that edge counts, so a poster or a
 * card that clips nothing hides nothing. Also how many such boxes the page has and how many
 * controls inside them were checked, whether or not they hide anything.
 */
export function hiddenControls() {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  const describe = (el) =>
    el.tagName.toLowerCase() + (el.id ? `#${el.id}` : '') + [...el.classList].map((c) => `.${c}`).join('');
  // The words a control shows: a button that waits holds the words it does not show, hidden.
  const shown = (el) => {
    const copy = el.cloneNode(true);
    copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
    return copy.textContent;
  };
  const nameOf = (el) =>
    (el.getAttribute('aria-label') || el.labels?.[0]?.textContent || shown(el) || el.getAttribute('name') || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 60);
  const boxes = [...document.body.querySelectorAll('*')].filter(
    (el) => ['auto', 'scroll', 'hidden', 'clip'].includes(getComputedStyle(el).overflowX) && visible(el),
  );
  const hidden = [];
  let checked = 0;
  for (const box of boxes) {
    const edge = box.getBoundingClientRect();
    const left = edge.left + box.clientLeft;
    const right = left + box.clientWidth;
    for (const control of box.querySelectorAll('button, a[href], select, input:not([type="hidden"]), textarea')) {
      if (!visible(control)) continue;
      checked += 1;
      const r = control.getBoundingClientRect();
      const by = Math.max(0, r.right - right, left - r.left);
      if (by > 0.5) {
        hidden.push({
          box: describe(box),
          control: control.tagName.toLowerCase() + (control.type ? `[${control.type}]` : ''),
          name: nameOf(control),
          by: Math.round(by),
          size: Math.round(r.width),
        });
      }
    }
  }
  return { boxes: boxes.length, checked, hidden };
}

/**
 * Whether every control in `main` can be reached at this width without scrolling sideways: each
 * visible button, link, select, text box and checkbox that assistive technology is not told to
 * skip, with whether it reaches past the window's left or right edge, or past the edge of a box
 * around it that scrolls or clips sideways.
 */
export function reachableControls() {
  const width = document.documentElement.clientWidth;
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  // The words a control shows: a button that waits holds the words it does not show, hidden.
  const shown = (el) => {
    const copy = el.cloneNode(true);
    copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove());
    return copy.textContent;
  };
  const nameOf = (el) =>
    (el.getAttribute('aria-label') || el.labels?.[0]?.textContent || shown(el) || el.getAttribute('name') || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 60);
  const clippedBy = (el, r) => {
    for (let a = el.parentElement; a && a !== document.body; a = a.parentElement) {
      if (getComputedStyle(a).overflowX === 'visible') continue;
      const edge = a.getBoundingClientRect();
      const left = edge.left + a.clientLeft;
      if (r.left < left - 0.5 || r.right > left + a.clientWidth + 0.5) return a;
    }
    return null;
  };
  const controls = document.querySelectorAll(
    'main button, main a[href], main select, main input:not([type="hidden"]), main textarea',
  );
  return [...controls]
    .filter((el) => visible(el) && !el.closest('[aria-hidden="true"]'))
    .map((el) => {
      const r = el.getBoundingClientRect();
      const box = clippedBy(el, r);
      return {
        control: el.tagName.toLowerCase() + (el.type ? `[${el.type}]` : ''),
        name: nameOf(el),
        left: Math.round(r.left),
        right: Math.round(r.right),
        reached: r.left >= -0.5 && r.right <= width + 0.5 && !box,
      };
    });
}
