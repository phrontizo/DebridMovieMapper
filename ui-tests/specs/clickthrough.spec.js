// Finding 12 of the audit: every page the survey visits, as the admin and as a member, in the
// household, in the household with Jellyfin, in the household after a move and through setup's
// screens, opened in a browser, with every control on it pressed once, and what each press did
// kept.
//
// The controls are found on each page as it is drawn: every link, every button, every submit,
// image, button and reset input, every summary and anything given the role of a button
// ([`CONTROLS`]), so a control a page gains is pressed without anyone adding it here. The
// page's frame, its navigation with "Sign out" and its footer, is pressed on the first page of each
// scenario and person, and every other page of them is held to draw the same frame. No control is
// pressed while it cannot be seen: up to 48 rem the walk opens the bar's "Menu" before it presses a
// control "Menu" holds, and it presses "Menu" itself in every project, a desktop's on a window of a
// phone's width, since above 48 rem "Menu" is not drawn (finding 36 of the follow-up). Each press
// starts from a scenario nothing else has touched, the page shown in it as the survey shows it,
// signed in as the survey is there, and is made once every image of the page has loaded or failed,
// so that it stops no poster part-way; the scenario is ended once the press is kept. A form is
// sent as the page draws it, but for the text boxes `typed` names, and a select or a group of
// radio buttons that must have a choice and has none gets its first. The walk is in light: a theme
// changes nothing a press does, and the surveys look at every page in both. What each press sent,
// its answers, where the browser ended up and what the page there shows are kept in
// target/ui-tests/measure/clickthrough-<project>.json, and lib/record.js writes the page for people,
// docs/clickthrough.md, from them.
//
// A press fails the spec when it could not be pressed, when the images of its page had not all
// loaded or failed five seconds after the walk asked for them, when anything answers 500 or more,
// when the page it leads to has no heading, when a link leads to an address that does not exist,
// when the console shows an error, a request is refused or fails, a poster's among them, also one
// the browser stopped or cancelled, or the content security policy refuses anything while it is
// pressed, when a request goes to any address but loopback, which the route below and the
// browsers' proxy refuse before it leaves, and when the page it leads to says nothing of what its
// words promise ([`LEADS_TO`]). One poster is let through: the household's `missing.jpg`
// ([`BROKEN_POSTER`]), which answers 404 on purpose, so that a page shows a poster whose address
// fails. Since the walk presses a page whose images have all loaded or failed, any other poster
// request that fails is the page's, in every engine. A press that is refused for a reason the page
// gives is kept and does not fail; nor does a link that leaves the pages, which is kept with where
// it leads and never followed.
import { test, expect } from '@playwright/test';
import { BROKEN_POSTER } from '../lib/pages.js';
import { keepPart } from '../lib/record.js';
import { end, start } from '../lib/scenario.js';
import { SETUP_ADMIN } from '../lib/setup.js';
import { STOPS, SURVEY_TIMEOUT, askForEveryImage, signedIn } from '../lib/survey.js';
import { CONTROLS, controlsInHtml, prepare, replacedLinks, walkFromInside } from '../lib/walk.js';
import { watchPage } from '../lib/watch.js';

/** How long a press may take to be made, and then to lead to a page that has loaded. */
const PRESS = 5_000;
const LOAD = 15_000;

/**
 * The words of the bar's `summary`, which up to 48 rem opens what else the bar holds, and the width
 * of a phone's window, on which a desktop's walk presses it (finding 36 of the follow-up).
 */
const MENU = 'Menu';
const NARROW = 390;

/**
 * What the walk types into a text box the page draws empty, by the form's address. Every other
 * field is sent as the page draws it.
 * - Sign-in: the household's admin's name and password, so that the press signs in.
 * - Search, and the search for a copy's right title: the household's search that finds several
 *   titles, since an empty search draws the search page again and finds nothing.
 * - The season and episode of a show chosen for a copy's file, whose name gives neither: season 1,
 *   episode 2, an episode the household's TMDB lists.
 * - "Add user", on the users page and on setup's users step: a name no user of the scenario has,
 *   and a password, which a user with no Jellyfin account needs.
 * - "Set password": a password long enough to be taken.
 * - Setup's admin step: the walk's admin's name and password, without which it does not go on.
 */
function typed(c, s) {
  if (c.action === '/ui/signin') return { name: s.users.admin.name, password: s.users.admin.password };
  if (c.action === '/ui/search') return { q: s.searches.several };
  if (c.method === 'GET' && /^\/ui\/copy\/[0-9a-f]{16}\/change$/.test(c.action)) {
    return c.words === 'Next' ? { season: '1', episode: '2' } : { q: s.searches.several };
  }
  if (c.action === '/ui/users/add') return { name: 'Robin', password: 'password3' };
  if (/^\/ui\/users\/[0-9a-f]{16}\/password$/.test(c.action)) return { password: 'password9' };
  if (c.action === '/ui/setup/admin') return { name: SETUP_ADMIN.name, password: SETUP_ADMIN.password };
  if (c.action === '/ui/setup/users/add') return { name: 'Kim', password: 'password3' };
  return {};
}

const post = (path) => (c) => c.kind === 'submit' && c.method === 'POST' && (typeof path === 'string' ? c.action === path : path.test(c.action));
/**
 * Whether the page `a` a press led to shows a notice, one that was not on the page before the
 * press (`w.before`), so that a notice the page already showed does not pass for the press's.
 */
const fresh = (a, w) => !!a.notice && a.notice !== w.before.notice;
const notice = (a, c, w) => fresh(a, w) || 'no notice says what happened';

/** Whether the page `a` is the users page, with a notice of the press, as a users press leads to. */
const usersNotice = (a, c, w) => (a.heading === 'Users' && fresh(a, w)) || `on "${a.heading}" with ${a.notice ? 'no new notice' : 'no notice'}`;

/** The number of setup's step a marker such as "3 Users" names, and its name. */
const stepName = (text) => (text ?? '').replace(/^\d+ /, '');

/**
 * The step setup's "Back" leads to from each screen, as `SetupStep::previous` (src/setup.rs)
 * gives it: the connections screen and the users step go back to the admin step, the library
 * step, also while it is first read, to the users step, and the finished titles, settings and
 * confirmation screens, which are all of the last step, to the library step.
 */
const BACK_TO = {
  Connections: 'Admin',
  Users: 'Admin',
  'Existing library': 'Users',
  'Finished titles': 'Existing library',
  Settings: 'Existing library',
  Confirm: 'Existing library',
};

/**
 * Whether the page `a` a list change led to says, in the good colour, that it was done, in the
 * words `done` matches after the title's name (finding 33), with a notice that was not on the page
 * before. The name is the one the scenario gives the title, when it gives one (`w.title`).
 */
const listNotice = (done) => (a, c, w) => {
  const said = a.notice ?? '';
  const named = w.title ? said.startsWith(`${w.title} `) : true;
  return (a.noticeGood && fresh(a, w) && named && done.test(said)) || `no notice says it: ${said || 'none'}`;
};

/** What the search page says above "More results" when TMDB gave no answer for more. */
const MORE_REFUSED = 'Search got no answer from TMDB for more results. Try again in a minute.';

/**
 * What each press should lead to, from what its handler does, by what the control sends: the
 * first rule whose `when(c, w)` holds for a control and the page it is pressed on is its own.
 * `holds(a, c, w)` reads the page the press led to (`a`, from `pageSays`), the control (`c`), and
 * the press (`w`: the page before it, what was sent, and who was viewing), and gives true, or what
 * the page lacks. A rule's `refused(a)`, where it has one, says that a press it holds for was
 * refused for a reason the page gives, and the press is kept so. A control no rule covers is kept
 * with no check, and the record says so.
 */
const LEADS_TO = [
  {
    says: 'shows what is available',
    when: (c) => c.kind === 'link' && /[?&]check=1(&|$)/.test(c.path),
    holds: (a) => a.availability.some((t) => t && t !== 'Check what can be fetched') || 'the box still offers its link',
  },
  {
    // Task 13 of the follow-up fixes: a view whose later page TMDB did not answer shows the pages
    // every search answered whole and says so above "More results", which asks TMDB again for one
    // page more than the view drew and lands on the last title the page before showed. Once TMDB
    // answers, the page it leads to shows more, as below; while TMDB still refuses, as the
    // household's stub refuses the second page of its search for "harbours", it is the same view
    // saying so again, at that title, and the press is kept as refused.
    says: 'asks TMDB again for more of what was found',
    when: (c, w) => c.kind === 'link' && c.words === 'More results' && w.before.refusal === MORE_REFUSED,
    holds: (a, c, w) => {
      const landed = a.landed;
      const drawn = (id) => w.before.cardIds.includes(id);
      const there = !!landed && drawn(landed.id) && landed.inWindow;
      const more = a.cards > w.before.cards && there && !!landed.next && !drawn(landed.next);
      const again = a.refusal === MORE_REFUSED && a.cards === w.before.cards && there;
      return more || again || `${w.before.cards} cards before and ${a.cards} after, ${a.refusal ? `"${a.refusal}"` : 'no refusal'}, landed on ${landed ? `${landed.id} at ${landed.top}` : 'no card'}`;
    },
    refused: (a) => a.refusal === MORE_REFUSED,
  },
  {
    // Task 12 of the follow-up fixes: "More results" reads one more of TMDB's pages and lands on
    // the last title the page before showed ahead of where the new ones stand: a card the page
    // before drew, with its top in the window, and after it in the page a card the page before
    // did not draw.
    says: 'shows more of what was found, after the last title already shown',
    when: (c) => c.kind === 'link' && c.words === 'More results',
    holds: (a, c, w) => {
      const landed = a.landed;
      const drawn = (id) => w.before.cardIds.includes(id);
      return (
        (a.cards > w.before.cards && !!landed && drawn(landed.id) && landed.inWindow && !!landed.next && !drawn(landed.next)) ||
        `${w.before.cards} cards before and ${a.cards} after, landed on ${
          landed
            ? `${landed.id} (${drawn(landed.id) ? 'drawn' : 'not drawn'} before) at ${landed.top}, followed by ${landed.next ?? 'no card'}${
                landed.next && drawn(landed.next) ? ', drawn before' : ''
              }`
            : 'no card'
        }`
      );
    },
  },
  { says: 'shows the page it names', when: (c) => c.kind === 'link', holds: () => true },
  {
    // Finding 36 of the follow-up: up to 48 rem "Menu" opens what else the bar holds.
    says: 'opens what else the bar holds',
    when: (c) => c.kind === 'button' && c.near === 'navigation' && c.words === MENU,
    holds: (a) => (a.menu.open && a.menu.unseen === 0) || `the menu is ${a.menu.open ? 'open' : 'closed'}, ${a.menu.unseen} of its controls unseen`,
  },
  {
    says: 'shows the titles in its view',
    when: (c) => c.kind === 'button' && !!c.view,
    holds: (a, c) =>
      (a.views.length > 0 && a.views.every((v) => v === c.view) && a.pressedView.join() === c.view) ||
      `the lists show ${a.views.join(', ')} and the switch presses ${a.pressedView.join(', ') || 'nothing'}`,
  },
  {
    // A search TMDB does not answer shows its refusal, and is kept as refused.
    says: 'shows what was found',
    when: (c) => c.kind === 'submit' && c.method === 'GET' && c.action === '/ui/search',
    holds: (a) => a.cards > 0 || !!a.dim || 'no title and no sentence',
  },
  {
    // The season and episode of a show chosen for a copy's file lead to the screen that confirms
    // the change, with its button. One TMDB does not answer shows its refusal.
    says: 'says what the change does',
    when: (c) => c.kind === 'submit' && c.method === 'GET' && c.words === 'Next' && /^\/ui\/copy\/[0-9a-f]{16}\/change$/.test(c.action),
    holds: (a) => a.forms.some((f) => f.buttons.includes('Change it')) || !!a.refusal || 'no button to confirm and no sentence',
  },
  {
    // The search for a copy's right title. One TMDB does not answer shows its refusal.
    says: 'shows the titles found to choose from',
    when: (c) => c.kind === 'submit' && c.method === 'GET' && /^\/ui\/copy\/[0-9a-f]{16}\/change$/.test(c.action),
    holds: (a) => a.picks > 0 || !!a.dim || 'no title and no sentence',
  },
  {
    // A confirmed change leads back to the copy's page, which says in the good colour what it did.
    says: 'says what the file or the title now is',
    when: post(/^\/ui\/copy\/[0-9a-f]{16}\/change$/),
    holds: (a, c, w) => (a.noticeGood && fresh(a, w) && /^Changed: .+ is now .+\.$/.test(a.notice)) || `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    says: 'says what the file is again',
    when: post(/^\/ui\/copy\/[0-9a-f]{16}\/undo$/),
    holds: (a, c, w) => (a.noticeGood && fresh(a, w) && /^Correction removed: .+ again\.$/.test(a.notice)) || `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    // A mark as bad leads back to the copy's page, which says in the good colour what was marked
    // and what DMM does next.
    says: 'says the copy is marked as bad and what DMM does next',
    when: post(/^\/ui\/copy\/[0-9a-f]{16}\/bad$/),
    holds: (a, c, w) =>
      (a.noticeGood && fresh(a, w) && /^(S\d{2}E\d{2}(?: to S\d{2}E\d{2})? marked|Marked) as bad\. (DMM fetches a replacement|Nothing is fetched)/.test(a.notice)) ||
      `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    // A keep, or its end, leads back to the copy's page, which says in the good colour what it did.
    says: 'says the file is kept',
    when: post(/^\/ui\/copy\/[0-9a-f]{16}\/keep$/),
    holds: (a, c, w) => (a.noticeGood && fresh(a, w) && a.notice === 'Kept.') || `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    says: 'says the file is no longer kept',
    when: post(/^\/ui\/copy\/[0-9a-f]{16}\/unkeep$/),
    holds: (a, c, w) => (a.noticeGood && fresh(a, w) && a.notice === 'No longer kept.') || `no notice says it: ${a.notice ?? 'none'}`,
  },
  { says: 'signs in', when: post('/ui/signin'), holds: (a) => a.signedIn || 'nobody is signed in' },
  { says: 'signs out', when: post('/ui/signout'), holds: (a) => (!a.signedIn && a.path.startsWith('/ui/signin')) || 'someone is still signed in' },
  { says: 'says the title is on the list', when: post('/ui/list/add'), holds: listNotice(/ is (back )?on (your|.+'s) list\.$/) },
  {
    // The rest of a collection's films leads back to the collection, which counts what it added.
    says: 'says how many films it added',
    when: post(/^\/ui\/collection\/\d+\/add$/),
    holds: (a, c, w) =>
      (a.noticeGood && fresh(a, w) && /^Added (1 film|\d+ films) to your list\.$/.test(a.notice)) || `no notice says it: ${a.notice ?? 'none'}`,
  },
  { says: 'says the title is off the list', when: post('/ui/list/remove'), holds: listNotice(/ is off (your|.+'s) list\.$/) },
  {
    says: 'says the title is kept forever',
    when: (c) => post('/ui/list/keep')(c) && c.hidden.keep === '1',
    holds: listNotice(/ is kept forever( on .+'s list)?\.$/),
  },
  {
    says: 'says the title is no longer kept forever',
    when: (c) => post('/ui/list/keep')(c) && c.hidden.keep === '0',
    holds: listNotice(/ is no longer kept forever( on .+'s list)?\.$/),
  },
  { says: 'says whether the settings were saved', when: post(/^\/ui\/settings\/(debrid|tmdb|jellyfin|quality|points|library|upgrades|advanced)$/), holds: notice },
  { says: 'says what the move did', when: post('/ui/settings/confirm'), holds: notice },
  {
    // "Dismiss" takes the line of a finished move away: no notice of the page is that line.
    says: 'takes the line of the finished move away',
    when: post('/ui/settings/move-seen'),
    holds: (a) => {
      const line = a.notices.find((n) => n?.startsWith('The library has moved'));
      return (a.heading === 'Settings' && !line) || `on "${a.heading}", with ${line ?? 'no line'}`;
    },
  },
  { says: 'says what came off the lists', when: post('/ui/finished'), holds: notice },
  {
    says: 'shows the new user',
    when: post('/ui/users/add'),
    holds: (a, c, w) => (a.rows.includes(w.sent.name) && usersNotice(a, c, w) === true) || `no row and notice for ${w.sent.name}`,
  },
  { says: 'says who receives titles added directly', when: post('/ui/users/direct-add'), holds: usersNotice },
  { says: 'says what became of the role', when: post(/^\/ui\/users\/[0-9a-f]{16}\/role$/), holds: usersNotice },
  {
    says: 'shows the password cleared',
    when: (c) => post(/^\/ui\/users\/[0-9a-f]{16}\/password$/)(c) && c.words === 'Clear password',
    holds: (a, c, w) =>
      (usersNotice(a, c, w) === true && !a.forms.some((f) => f.action === c.action && f.buttons.includes('Clear password'))) ||
      'no notice, or the user still has Clear password',
  },
  { says: 'says the password is set', when: post(/^\/ui\/users\/[0-9a-f]{16}\/password$/), holds: usersNotice },
  { says: 'says what became of the Jellyfin link', when: post(/^\/ui\/users\/[0-9a-f]{16}\/link$/), holds: usersNotice },
  {
    says: 'shows the user gone',
    when: post(/^\/ui\/users\/[0-9a-f]{16}\/remove$/),
    holds: (a, c, w) => {
      const name = c.words.replace(/^Remove /, '');
      return (usersNotice(a, c, w) === true && !a.rows.includes(name)) || `no notice, or ${name} is still in the table`;
    },
  },
  {
    says: 'goes back to the step before',
    when: post('/ui/setup/back'),
    holds: (a, c, w) => {
      const want = BACK_TO[stepName(w.before.step)];
      return (!!want && stepName(a.step) === want) || `from ${w.before.step} to ${a.step}, not ${want ?? 'a step the walk knows'}`;
    },
  },
  {
    says: "puts every title with no list on the admin's",
    when: (c) => post('/ui/setup/library')(c) && c.button?.value === 'mine',
    holds: (a) => (a.leaves === 0 && /Existing library$/.test(a.step ?? '')) || `${a.leaves} titles still on no list, on ${a.step}`,
  },
  {
    says: 'shows the new user',
    when: post('/ui/setup/users/add'),
    holds: (a, c, w) => (stepName(a.step) === 'Users' && a.rows.includes(w.sent.name)) || `no row for ${w.sent.name} on ${a.step}`,
  },
  {
    says: 'shows the user gone',
    when: post('/ui/setup/users/remove'),
    holds: (a, c) => (stepName(a.step) === 'Users' && !a.rows.includes(c.near)) || `${c.near} is still in the table, on ${a.step}`,
  },
  { says: 'finishes setup', when: post('/ui/setup/confirm'), holds: (a) => !a.step || `still on setup's ${a.step}` },
  {
    says: 'goes on to the step it names',
    when: (c) => c.kind === 'submit' && c.action.startsWith('/ui/setup/') && /^Next: /.test(c.words),
    holds: (a, c) => (a.step ?? '').toLowerCase().endsWith(c.words.slice('Next: '.length).toLowerCase()) || `on ${a.step ?? 'no step'}`,
  },
  {
    // A member's confirmed change of a title on her own list leads back to the title's page, which
    // says in the good colour what DMM showed and what it is now.
    says: 'says what the title now is',
    when: post(/^\/ui\/title\/[ms]\/\d+\/change$/),
    holds: (a, c, w) =>
      (a.noticeGood && fresh(a, w) && /^Changed: what DMM showed as .+ is now .+\.$/.test(a.notice)) || `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    // An admin's "Show the releases" lists what the search found, best first. Where it could not
    // search, as for the household's titles TMDB gives no details, the box says why, and the press
    // is kept as refused.
    says: 'shows the releases found',
    when: (c) => c.kind === 'submit' && c.method === 'GET' && /^\/ui\/title\/[ms]\/\d+$/.test(c.action),
    holds: (a) => /^(\d+ releases found, best first|1 release found|The search found no release)\.$/.test(a.releases ?? '') || `the box says ${a.releases ?? 'nothing'}`,
  },
  {
    // A pick leads back to the title, which says in the good colour that DMM fetches it. One the
    // page refuses says why, and is kept as refused.
    says: 'says DMM fetches the release picked',
    when: post(/^\/ui\/title\/[ms]\/\d+\/pick$/),
    holds: (a, c, w) =>
      (a.noticeGood && fresh(a, w) && a.notice === 'DMM fetches the release you picked. This page says how far it has got.') ||
      `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    // A set says "that set", and a release the library holds goes on to say what DMM does next, in
    // the copy page's words.
    says: 'says DMM never fetches the release again',
    when: post(/^\/ui\/title\/[ms]\/\d+\/never$/),
    holds: (a, c, w) =>
      (a.noticeGood && fresh(a, w) &&
        /^DMM never fetches that (release again\.|set again, for any of its titles\.)( DMM fetches a replacement and keeps this copy until one passes its checks\.| Nothing is fetched, since nobody lists it\.| Nothing is fetched until setup is finished\.)?$/.test(a.notice ?? '')) ||
      `no notice says it: ${a.notice ?? 'none'}`,
  },
  {
    says: 'says DMM may fetch the release again',
    when: post(/^\/ui\/title\/[ms]\/\d+\/allow$/),
    holds: (a, c, w) => (a.noticeGood && fresh(a, w) && a.notice === 'DMM may fetch that release again.') || `no notice says it: ${a.notice ?? 'none'}`,
  },
];

/** Whether `address` is on loopback, or is no address a request goes to. */
const onLoopback = (address) => {
  const url = new URL(address);
  return !url.protocol.startsWith('http') || url.hostname === '127.0.0.1';
};

/**
 * An address as the record keeps it: its path, query and fragment, such as the card a list change
 * lands on, each user's id as the user's name and any other user's id as `{id}`, and the value of
 * each query field the walk typed as `…`.
 */
function kept(address, s, typedValues = []) {
  const url = new URL(address);
  let at = url.pathname;
  const query = [...url.searchParams].map(([k, v]) => (typedValues.includes(v) ? `${k}=…` : `${k}=${v}`));
  if (query.length) at += `?${query.join('&')}`;
  at += url.hash;
  for (const user of Object.values(s.users ?? {})) at = at.replaceAll(user.id, user.name);
  return at.replace(/[0-9a-f]{16}/g, '{id}');
}

/** The names of the fields of a form body, in the order sent, each once. */
function fieldNames(body) {
  return [...new Set([...new URLSearchParams(body ?? '')].map(([name]) => name))];
}

/**
 * Show `stop` in `page`, in scenario `s`, which nothing has touched, signed in as the survey is
 * there, and return the HTML of the page as it was sent.
 */
async function reach(page, context, stop, s) {
  await signedIn(context, s, stop.who);
  let html = null;
  const onResponse = (resp) => {
    if (resp.request().isNavigationRequest() && resp.frame() === page.mainFrame()) html = resp;
  };
  page.on('response', onResponse);
  try {
    await stop.show(page, s, null);
  } finally {
    page.off('response', onResponse);
  }
  return html ? html.text() : '';
}

/**
 * Watch `page` for the console errors a browser shows for a page's own answer, such as Chromium's
 * "Failed to load resource" for a page that answers 404 or a form that is refused with 400. The
 * walk judges each such answer by its status, as the watch of the page does a page's answer, so
 * these are taken out of what the watch keeps. Returns the list they go into.
 */
function ownAnswers(page) {
  const pages = new Set();
  const said = [];
  page.on('request', (r) => {
    if (r.isNavigationRequest() && r.frame() === page.mainFrame()) pages.add(r.url());
  });
  page.on('console', (msg) => {
    if (msg.type() === 'error' && msg.text().startsWith('Failed to load resource') && pages.has(msg.location()?.url)) {
      said.push(`console error: ${msg.text()}`);
    }
  });
  return said;
}

/** `problems` without one of each of `own`. */
function without(problems, own) {
  const left = [...problems];
  for (const x of own) {
    const i = left.indexOf(x);
    if (i >= 0) left.splice(i, 1);
  }
  return left;
}

/**
 * Bring `page` to rest before a press: ask for every image of it and wait until each has loaded or
 * failed (`askForEveryImage` in lib/survey.js), for no longer than a press may take to be made.
 * Pressed at once, a press starts a navigation while posters still load, among them the lazy ones
 * that scrolling the control into view has just asked for; the browser stops them, and Firefox
 * reports each one that had part of its data as "Image corrupt or truncated" for the page left
 * (task 11b of the follow-up). Every image is asked for, since only so does the wait hold in every
 * engine: WebKit gives a lazy image it has not asked for yet a source, as it does one that is
 * loading. Returns true, or why the page did not come to rest, with the images still loading.
 */
async function pageAtRest(page) {
  const LATE = Symbol('late');
  let limit;
  const late = new Promise((done) => (limit = setTimeout(done, PRESS, LATE)));
  const waited = page.evaluate(askForEveryImage).then(
    () => true,
    (e) => `the images of its page could not be waited for: ${e.message.split('\n')[0]}`,
  );
  let answer;
  try {
    answer = await Promise.race([waited, late]);
  } finally {
    clearTimeout(limit);
  }
  if (answer !== LATE) return answer;
  const loading = await page
    .evaluate(() => [...document.images].filter((image) => !image.complete).map((image) => new URL(image.currentSrc || image.src, location.href).pathname))
    .catch(() => []);
  return `the images of its page had not all loaded ${PRESS / 1000} seconds after they were asked for: ${loading.join(', ') || 'none was named'}`;
}

/**
 * Press control `c` of `stop` in scenario `s`, which nothing has touched, and return what it did.
 * The scenario `previous` press used is ended once this one's page has replaced its page.
 * `watch` holds the watch of the page (`problems`), the console errors of pages' own answers
 * (`own`) and the origins of the requests to an address off loopback (`off`); `touch` presses with
 * a tap rather than a click.
 */
async function press(page, context, stop, c, s, previous, watch, touch) {
  const started = Date.now();
  await reach(page, context, stop, s);
  // The control is found by its place once the page has settled, as it was counted.
  await page.evaluate(() => window.dmmWalk.settled());
  if (previous) await end(previous);
  const p = { index: c.index, kind: c.kind, words: c.words, near: c.near, ariaHidden: c.ariaHidden, failures: [] };
  const typedValues = [];
  // The window's size before the walk narrowed it to press "Menu", to be put back.
  let narrowed = null;
  try {
    const locator = page.locator(CONTROLS).nth(c.index);
    const plan = c.kind === 'submit' ? typed(c, s) : {};
    // A search that searches as the person types asks for what the walk types once the walk stops
    // typing, so its answer is waited for from before the typing.
    const live = c.kind === 'submit' && (await locator.evaluate((el) => Boolean(el.form?.dataset.live)));
    const searched = live
      ? page.waitForResponse((r) => r.request().resourceType() === 'fetch', { timeout: LOAD }).then(() => true, () => false)
      : null;
    const ready = await locator.evaluate(prepare, [CONTROLS, plan]);
    const same = (x) => x && `${x.kind} ${x.words} ${(x.path ?? x.action ?? '').replace(/[0-9a-f]{16}/g, '{id}')}`;
    if (ready.at !== c.index || same(ready.control) !== same(c)) {
      p.failures.push(`drawn differently in a fresh scenario: ${same(ready.control)}`);
      return p;
    }
    if (c.external) {
      p.outcome = 'left the pages';
      p.ended = c.href;
      return p;
    }
    const w = { before: ready.before, viewer: s.users?.[stop.who]?.id ?? null, sent: ready.sent };
    // The name the scenario gives the title a list form sends, when it gives one.
    const path = `/ui/title/${w.sent.media_type}/${w.sent.tmdb_id}`;
    w.title = Object.values(s.titles ?? {}).find((t) => t.path === path)?.name ?? null;
    if (ready.filled) {
      p.typed = ready.filled.typed;
      p.chose = ready.filled.chose;
      for (const name of ready.filled.typed) typedValues.push(plan[name]);
      if (ready.filled.unknown.length) p.failures.push(`the walk does not know what to type in ${ready.filled.unknown.join(', ')}`);
      if (!ready.filled.valid) p.failures.push('the form would not be sent');
      if (p.failures.length) return p;
    }
    // The watch of what this press does starts here, before the tap that may open "Menu", so that a
    // console error or a refused request that tap causes is the press's (fix round 1, F-M7).
    const from = watch.problems.length;
    const fromOwn = watch.own.length;
    // The walk lets the search its typing started be drawn before it presses, as a person who
    // waits for the results does, so that the press does not stop that search on its way, which
    // the browser reports as a request that failed. What the search does is the press's, under the
    // watch.
    if (live && ready.filled?.typed.length) {
      if (!(await searched)) {
        p.failures.push('the search made as the walk typed got no answer');
        return p;
      }
      await locator.evaluate(
        (el) =>
          new Promise((done) => {
            const form = el.form;
            if (!form.hasAttribute('aria-busy')) return done();
            new MutationObserver((_, watching) => {
              if (form.hasAttribute('aria-busy')) return;
              watching.disconnect();
              done();
            }).observe(form, { attributes: true, attributeFilter: ['aria-busy'] });
          }),
      );
    }
    // No control is pressed while it cannot be seen (finding 36 of the follow-up). Up to 48 rem the
    // bar holds its last controls behind "Menu", which the walk presses first, as a person would.
    // Above 48 rem "Menu" is not drawn, and the walk presses it on a window of a phone's width,
    // where it is, and puts the window back once the press is kept, so that every project presses
    // it.
    if (!(await locator.isVisible())) {
      const menu = page.locator('header summary');
      if (c.kind === 'button' && c.near === 'navigation' && c.words === MENU) {
        narrowed = page.viewportSize();
        await page.setViewportSize({ width: NARROW, height: narrowed.height });
      } else if (await menu.isVisible()) {
        if (touch) await menu.tap({ timeout: PRESS });
        else await menu.click({ timeout: PRESS });
        await locator.waitFor({ state: 'visible', timeout: PRESS }).catch(() => {});
      }
    }
    // The press is made on the page at rest, every image of it loaded or failed (`pageAtRest` says
    // why). What asking for them brings is the press's, under the watch, and when the wait gives up,
    // what the watch saw meanwhile goes with the reason.
    const rest = await pageAtRest(page);
    if (rest !== true) {
      p.failures.push(rest, ...without(watch.problems.slice(from), watch.own.slice(fromOwn)));
      return p;
    }
    const navigations = [];
    const onRequest = (r) => {
      if (r.isNavigationRequest() && r.frame() === page.mainFrame()) navigations.push(r);
    };
    page.on('request', onRequest);
    const navigates = c.kind !== 'button';
    const loaded = navigates ? page.waitForEvent('load', { timeout: LOAD }).then(() => true, () => false) : null;
    try {
      if (touch) await locator.tap({ timeout: PRESS });
      else await locator.click({ timeout: PRESS });
    } catch (e) {
      p.failures.push(`could not be pressed: ${e.message.split('\n')[0]}`);
    }
    if (loaded && !p.failures.length && !(await loaded)) p.failures.push('the press led to no page that loaded');
    page.off('request', onRequest);
    if (p.failures.length) return p;

    // What was sent and what answered.
    const first = navigations[0];
    if (first) {
      const method = first.method();
      const fields = method === 'GET' && c.kind === 'submit' ? fieldNames(new URL(first.url()).search) : fieldNames(first.postData());
      const address = c.kind === 'submit' ? kept(new URL(new URL(first.url()).pathname, first.url()).href, s) : kept(first.url(), s);
      p.sent = { method, path: address, fields };
    } else {
      p.sent = null;
    }
    p.chain = [];
    for (const r of navigations) p.chain.push((await r.response())?.status() ?? null);
    p.answer = p.chain[0] ?? null;
    p.ended = kept(page.url(), s, typedValues);
    // A browser can scroll to an address's fragment after the page's `load`. WebKit read once in
    // eighty presses of "More results" at the top of the page, because the search box's
    // `autofocus` won over the scroll to the card; a search the address points into now draws its
    // box without it (landing.spec.js), and the wait stays for a scroll that comes late. The walk
    // waits, for no longer than a press may take to be made, until the element the fragment
    // names, when the page has one, has its top in the window, and then reads the page; what it
    // reads is judged as ever, so a fragment the browser never brings into view still fails its
    // press.
    await page
      .waitForFunction(
        () => {
          const id = decodeURIComponent(location.hash.slice(1));
          const el = id ? document.getElementById(id) : null;
          if (!el) return true;
          const top = el.getBoundingClientRect().top;
          return top >= 0 && top < innerHeight;
        },
        null,
        { timeout: PRESS },
      )
      .catch(() => {});
    const a = { ...(await page.evaluate(() => window.dmmWalk.pageSays())), path: new URL(page.url()).pathname };
    p.heading = a.heading;
    p.step = a.step;
    p.notice = a.notice;
    p.refusal = a.refusal;
    p.problems = without(watch.problems.slice(from), watch.own.slice(fromOwn));

    // What fails the press.
    if (p.chain.some((status) => status >= 500)) p.failures.push(`answered ${p.chain.join(', ')}`);
    for (const x of p.problems) p.failures.push(x);
    if (!a.heading) p.failures.push('the page it led to has no heading');
    const last = p.chain.at(-1);
    if (c.kind === 'link' && last === 404) p.failures.push('the link leads to an address that does not exist');
    else if (c.kind === 'link' && last >= 400) p.failures.push(`the link leads to a page that answered ${last}`);
    if (navigates && !first) p.failures.push('the press sent nothing');
    const rule = LEADS_TO.find((r) => r.when(c, w));
    p.leadsTo = rule?.says ?? null;
    const held = rule ? rule.holds(a, c, w) : true;
    if (held !== true) {
      if (a.refusal && c.kind === 'submit') p.outcome = 'refused';
      else p.failures.push(`says nothing of what it did: ${held}`);
    } else if (rule?.refused?.(a)) {
      p.outcome = 'refused';
    }
    p.outcome ??= 'done';
    for (const address of watch.off.splice(0)) p.failures.push(`a request was made to an address off loopback, ${address}`);
    return p;
  } finally {
    // The record keeps no password, token or session: neither the scenario's nor one typed.
    const secrets = [
      ...Object.values(s.users ?? {}).flatMap((u) => [u.password, u.session]),
      s.another_account_token,
      ...typedValues.filter((v, i) => p.typed?.[i]?.includes('password')),
    ].filter(Boolean);
    const body = JSON.stringify(p);
    if (secrets.some((secret) => body.includes(secret))) p.failures.push('the record would hold a password, a token or a session');
    if (narrowed) await page.setViewportSize(narrowed);
    p.ms = Date.now() - started;
  }
}

/** Whether control `c` is part of the page's frame: the navigation, with "Sign out", or the footer. */
const inFrame = (c) => c.near === 'navigation' || c.near === 'footer';

/** The frame of a page as the walk holds pages to it: each control's kind, words and address. */
const frameOf = (found) => found.filter(inFrame).map((c) => `${c.kind} "${c.words}" ${c.path ?? c.action ?? ''}`);

/**
 * The stop whose frame the walk presses for `stop`: the first of the survey's stops in the same
 * scenario with the same person signed in. Every other such stop is held to draw the same frame.
 */
const frameStop = (stop) => STOPS.find((s) => s.scenario === stop.scenario && s.who === stop.who);

/** Show `stop` in `page` from a fresh scenario, and return its controls as drawn and its HTML. */
async function drawn(page, context, stop) {
  const s = await start(stop.scenario);
  const html = await reach(page, context, stop, s);
  await page.evaluate(() => window.dmmWalk.settled());
  const found = await page.evaluate((selector) => window.dmmWalk.controlsOf(selector), CONTROLS);
  const inHtml = controlsInHtml(html) - (await page.evaluate(replacedLinks));
  return { s, found, inHtml };
}

STOPS.forEach((stop, index) => {
  test(`finding 12: every control of ${stop.name} pressed once, from a fresh scenario`, async ({ page, context }, testInfo) => {
    test.setTimeout(SURVEY_TIMEOUT);
    await walkFromInside(page);
    const watch = { problems: await watchPage(page, { allow: [BROKEN_POSTER] }), own: ownAnswers(page), off: [] };
    // Nothing the walk does may reach past loopback. A request whose address is off loopback is
    // refused here before it leaves, as the browsers' proxy (playwright.config.js) refuses it in
    // every spec. The watcher keeps every request to an address off loopback, a redirect's later
    // hop among them, which a route is not asked about, and it fails the press that made it, or
    // the test when no press did.
    await page.route(
      (url) => !onLoopback(url.href),
      (route) => route.abort('blockedbyclient'),
    );
    page.on('request', (r) => {
      if (!onLoopback(r.url())) watch.off.push(new URL(r.url()).origin);
    });
    const touch = !!testInfo.project.use.hasTouch;
    // The controls of the page as it is drawn in a fresh scenario, held to the HTML it was sent,
    // less the links the page's script replaces.
    const shown = { problems: watch.problems.length, own: watch.own.length };
    const { s: first, found, inHtml } = await drawn(page, context, stop);
    const reaching = without(watch.problems.slice(shown.problems), watch.own.slice(shown.own));
    // The frame is pressed on the first page of this scenario and person, and every other page is
    // held to draw the same frame as that one.
    const at = frameStop(stop);
    let frameThere = frameOf(found);
    if (at !== stop) {
      await page.goto('about:blank');
      await end(first);
      const there = await drawn(page, context, at);
      frameThere = frameOf(there.found);
      await page.goto('about:blank');
      await end(there.s);
    }
    const toPress = at === stop ? found : found.filter((c) => !inFrame(c));
    const started = Date.now();
    // Each press has a scenario of its own, the next one started while the press before it runs.
    const presses = [];
    let previous = at === stop ? first : null;
    let next = start(stop.scenario);
    for (const c of toPress) {
      const s = await next;
      next = start(stop.scenario);
      presses.push(await press(page, context, stop, c, s, previous, watch, touch));
      previous = s;
    }
    await page.goto('about:blank');
    if (previous) await end(previous);
    await end(await next);
    const record = {
      page: stop.name,
      scenario: stop.scenario,
      who: stop.who,
      found: found.length,
      inHtml,
      reaching,
      frame: frameOf(found),
      frameAsOn: at === stop ? null : at.name,
      ms: Date.now() - started,
      presses,
    };
    await keepPart(testInfo, index, record);
    expect(record.found, "controls drawn as many as the page's HTML holds").toBe(record.inHtml);
    expect(record.found).toBeGreaterThan(0);
    expect(record.reaching, 'showing the page').toEqual([]);
    expect(record.frame, `the frame as on ${at.name}`).toEqual(frameThere);
    expect(watch.off, 'requests to an address off loopback').toEqual([]);
    expect(presses.filter((p) => !p.outcome), 'every control pressed').toEqual([]);
    const failed = presses.filter((p) => p.failures.length).map((p) => ({ control: `${p.kind} "${p.words}" (${p.near})`, failures: p.failures }));
    expect(failed).toEqual([]);
  });
});
