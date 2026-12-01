// Measurements taken inside a page. Each function is handed to `page.evaluate`, which runs its
// source in the page, so each holds every helper it uses.

/**
 * The edge of every visible text box, select and button against what is behind it, with the
 * ratio worked out from the computed colours by the WCAG formula. A button whose own fill stands
 * out by 3 to 1 is a filled button, its fill being its edge; any other is a plain button, whose
 * edge is its border.
 */
export function controlEdges() {
  const parse = (text) => {
    const m = /rgba?\(([^)]+)\)/.exec(text ?? '');
    if (!m) return null;
    const v = m[1].split(/[\s,/]+/).filter(Boolean).map(Number);
    return [v[0], v[1], v[2], v.length > 3 ? v[3] : 1];
  };
  const over = (top, under) => [0, 1, 2].map((i) => top[i] * top[3] + under[i] * (1 - top[3])).concat(1);
  const linear = (c) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  const luminance = (c) => 0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2]);
  const ratio = (a, b) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const hex = (c) => `#${c.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, '0')).join('')}`;
  const behind = (el) => {
    const chain = [];
    for (let a = el.parentElement; a; a = a.parentElement) chain.unshift(a);
    let colour = [255, 255, 255, 1];
    for (const a of chain) {
      const bg = parse(getComputedStyle(a).backgroundColor);
      if (bg && bg[3] > 0) colour = over(bg, colour);
    }
    return colour;
  };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  const nameOf = (el) =>
    (el.getAttribute('aria-label') || el.labels?.[0]?.textContent || el.textContent || el.name || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 60);
  const controls = document.querySelectorAll(
    'input[type="text"], input[type="password"], input[type="search"], select, button',
  );
  return [...controls].filter(visible).map((el) => {
    const cs = getComputedStyle(el);
    const back = behind(el);
    const fill = over(parse(cs.backgroundColor) ?? [0, 0, 0, 0], back);
    const bordered = cs.borderTopStyle !== 'none' && parseFloat(cs.borderTopWidth) > 0;
    const border = bordered ? over(parse(cs.borderTopColor) ?? [0, 0, 0, 0], fill) : fill;
    const fillRatio = ratio(fill, back);
    const kind =
      el.tagName === 'BUTTON' ? (fillRatio >= 3 ? 'filled button' : 'plain button') : el.tagName === 'SELECT' ? 'select' : 'text box';
    return {
      kind,
      name: nameOf(el),
      border: hex(border),
      fill: hex(fill),
      behind: hex(back),
      ratio: Math.round(Math.max(ratio(border, back), fillRatio) * 100) / 100,
    };
  });
}

/**
 * The size of every control finding 3 of the audit is about: buttons (the view switch's apart),
 * the main navigation's links, the filter pills, selects, text boxes, and the label of each
 * checkbox, or the checkbox itself when it has none. Links inside a sentence are not measured.
 * Also the gap between each two buttons next to each other on one card.
 */
export function targetSizes() {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === 'visible';
  };
  const nameOf = (el) =>
    (el.getAttribute('aria-label') || el.labels?.[0]?.textContent || el.textContent || el.getAttribute('name') || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 60);
  const found = [];
  const add = (kind, el) => {
    if (!visible(el)) return;
    const r = el.getBoundingClientRect();
    found.push({ kind, name: nameOf(el), height: Math.round(r.height * 10) / 10, width: Math.round(r.width * 10) / 10 });
  };
  document.querySelectorAll('button').forEach((el) => add(el.closest('.view-switch') ? 'view switch' : 'button', el));
  document.querySelectorAll('header nav a').forEach((el) => add('navigation link', el));
  document.querySelectorAll('a.pill').forEach((el) => add('filter pill', el));
  document.querySelectorAll('select').forEach((el) => add('select', el));
  document
    .querySelectorAll('input[type="text"], input[type="password"], input[type="search"], textarea')
    .forEach((el) => add('text box', el));
  document.querySelectorAll('input[type="checkbox"]').forEach((box) => {
    const label = box.closest('label') ?? (box.id ? document.querySelector(`label[for="${CSS.escape(box.id)}"]`) : null);
    if (label) add('checkbox label', label);
    else add('checkbox with no label', box);
  });
  const gaps = [];
  document.querySelectorAll('.titles .card').forEach((card) => {
    const boxes = [...card.querySelectorAll('button')].filter(visible).map((b) => b.getBoundingClientRect());
    for (let i = 1; i < boxes.length; i++) {
      const [a, b] = [boxes[i - 1], boxes[i]];
      const dx = Math.max(0, b.left - a.right, a.left - b.right);
      const dy = Math.max(0, b.top - a.bottom, a.top - b.bottom);
      gaps.push({ card: nameOf(card.querySelector('.name') ?? card), gap: Math.round(Math.hypot(dx, dy) * 10) / 10 });
    }
  });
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
