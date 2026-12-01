// Measurements taken inside a page. Each function is handed to `page.evaluate`, which runs its
// source in the page, so each holds every helper it uses.

/**
 * The edge of every visible text box, select and button against what is behind it, with the
 * ratio worked out from the computed colours by the WCAG formula. A button whose own fill stands
 * out by 3 to 1 is a filled button, its fill being its edge; any other is a plain button, whose
 * edge is its border. `ratio` is unrounded, for the comparison with 3; `shown` is rounded.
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
  const controls = document.querySelectorAll(`${textBox}, select, button`);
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
      el.tagName === 'BUTTON' ? (fillRatio >= 3 ? 'filled button' : 'plain button') : el.tagName === 'SELECT' ? 'select' : 'text box';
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
  };
}

/**
 * The size of every control finding 3 of the audit is about: buttons (the view switch's apart),
 * the main navigation's links, the filter pills, selects, text boxes, the label of each checkbox
 * (or the checkbox itself when it has none), and every other link that stands alone, outside a
 * sentence. Also the gap between each two buttons next to each other on one card, and in one line
 * of a title page's box.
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
  document.querySelectorAll('a.pill').forEach((el) => add('filter pill', el));
  document.querySelectorAll('select').forEach((el) => add('select', el));
  document.querySelectorAll(textBox).forEach((el) => add('text box', el));
  document.querySelectorAll('input[type="checkbox"]').forEach((box) => {
    const label = box.closest('label') ?? (box.id ? document.querySelector(`label[for="${CSS.escape(box.id)}"]`) : null);
    if (label) add('checkbox label', label);
    else add('checkbox with no label', box);
  });
  // A link stands alone when nothing else in its block is a word: the footer's About, a table's
  // Remove, "Check what is available", a card's name beside its year. A link in a sentence is not
  // measured.
  const block = 'p, li, td, th, h1, h2, h3, h4, h5, h6, dd, dt, label, footer, nav, section, article, div';
  document.querySelectorAll('a[href]').forEach((a) => {
    if (a.closest('header nav') || a.classList.contains('pill')) return;
    if (a.getAttribute('aria-hidden') === 'true') return;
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
  return { found, gaps };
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
