# Search as you type: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Search page and the change screens' search box search once the person stops typing, with no press of Search.

**Architecture:** The pages draw a results region and a sentence for a screen reader, and mark the forms that search as you type. `app.js` asks for the address the form would load, takes the results region out of the answer, and puts it in place of the page's own. No route changes and the server draws every word.

**Tech Stack:** Rust, maud, the browser script `src/ui/static/app.js` (plain ES5-style JavaScript, no build step), Playwright specs under `ui-tests/specs/` run in Docker by `cargo test --lib ui::browser -- --ignored`.

**Spec:** `docs/superpowers/specs/2026-12-15-search-as-you-type-design.md`

## Global Constraints

- Every page works without the script, as today; `ui-tests/specs/no-script.spec.js` stays green and unweakened.
- `app.js` holds no sentence of its own. Every word the script shows comes from markup the service drew.
- The content security policy is unchanged: no inline script, no `style` attribute in markup, requests only to the service itself. The script may set style properties from code, as it already does.
- Two forms search as you type and no other: the Search page's (`src/ui/pages/search.rs`, `form()`) and the change screens' (`src/ui/pages/steps.rs`, `Steps::search`), which serve `/ui/copy/{id}/change` and `/ui/title/{m|s}/{id}/change`.
- The wait before a search is 400 milliseconds after the last change to the box. The least query is two characters once leading and trailing spaces are trimmed.
- The sentence for a screen reader is "1 result." or "{n} results.", where n is the number of results drawn (cards on the Search page, links on a change screen); where the results are a sentence in place of a list, it is that sentence. Nothing else is spoken.
- Page wording follows `DESIGN.md`: never "download" or "torrent" on a page, British English.
- `DESIGN.md` gains the rule, each new line marked "(added with the search as you type of 15 December 2026; the owner has not read it on the pages)". `docs/modules/ui.md` (its "Search" section and the part on `app.js`) says what the code does. `README.md` changes only if it already describes how a search is made.
- The project's rules: test first, no `#[allow(...)]`, no weakened assertion, no new Cargo dependency, no new npm dependency in `ui-tests/`, documents in the same commit as the code.
- The commit gate is `bash /home/ralph/dev/DebridMovieMapper/.superpowers/sdd/lane-tools/gate.sh` with no argument, run from the worktree's root. This change touches files every page shares, so it runs every browser test in Chromium and compares the walk's record with `docs/clickthrough.md`. `--fast` while working. Never `--whole` (the controller runs it before the merge).

## Review Focus

1. The walk (`ui-tests/specs/clickthrough.spec.js`) and `lists.spec.js` fill the search box and then press Search. A search that starts from the fill can race the press: the press must win, the page must be the one the press loads, and the record in `docs/clickthrough.md` must not change. A live search on its way when the form is sent is stopped.
2. Typing through an input method (`compositionstart` to `compositionend`, as for Japanese or Chinese) must not search half-composed words; the search waits for the composition to end.
3. Back and forward. The address is replaced, never pushed. A page the browser brings back from its cache has its button at rest. Reloading an address a live search set shows the same results.
4. An answer that comes after the person has changed the box again, or cleared it, is not drawn. An answer for a query that is no longer in the box never replaces the list, and the button is not left waiting.
5. A results region whose cards hold forms of their own (the add buttons, the view switch) keeps them working after a swap: each add still posts and comes back to the address of the search now shown.

---

### Task 1: Search as you type on the Search page and the change screens

**Files:**
- Modify: `src/ui/pages/search.rs` (the form's mark, the results region, the sentence for a screen reader)
- Modify: `src/ui/pages/steps.rs` (the same for `Steps::search`)
- Modify: `src/ui/html.rs` only if the region that announces belongs to the layout of every page; otherwise keep it in the two pages
- Modify: `src/ui/static/app.js` (the search as you type)
- Modify: `src/ui/static/app.css` (a rule that hides the announcing region from sight and keeps it for a screen reader, if none exists; there is none today)
- Create: `ui-tests/specs/live-search.spec.js`
- Modify: `DESIGN.md`, `docs/modules/ui.md`, and `docs/clickthrough.md` only by `gate.sh --take-record` if the walk's record changes on purpose (it should not)

**Interfaces:**
- Consumes: `title_search::{SEARCHING, NO_MATCH, NO_MATCH_WITH_YEAR, NO_NUMBER_MATCH, UNAVAILABLE}` and the two pages' existing result markup, unchanged.
- Produces: a mark on a form that searches as you type (an attribute of the builder's naming, such as `data-live`), a results region with a stable id present on every load of the two pages, empty when nothing was searched, and the region's sentence for a screen reader (an attribute such as `data-said`, or an element inside it). Later work relies only on the behaviour, not on these names.

- [ ] **Step 1: Write the failing Rust tests** in the two pages' test modules:
  - The Search page's form carries the mark, and no other form on the page does. The same for the change screen's search form, at both the admin's and the member's address.
  - The results region is present, and empty, on `/ui/search` with no query and on a change screen with no `q`.
  - With results, the region's sentence is "1 result." for one and "12 results." for twelve (use the counts the existing fixtures give; assert the exact sentence).
  - With nothing found the sentence is the page's own "nothing matches" sentence, and with TMDB failing it is `UNAVAILABLE`.
  - The sentences pass the wording check the pages' tests already use (`assert_wording`).

- [ ] **Step 2: Run them and see them fail.** `bash …/gate.sh --fast`, expected: the new tests fail on the missing mark, region and sentence.

- [ ] **Step 3: Draw the mark, the region and the sentence** in `search.rs` and `steps.rs`. A list-change notice drawn under the Search page's heading is outside the region today; make sure the script can remove it when it draws new results (it may carry a hook the script finds, or move into the region, at the builder's choice, so long as a page loaded without the script looks as it does now).

- [ ] **Step 4: Run the Rust tests and see them pass.** `gate.sh --fast`.

- [ ] **Step 5: Write the failing browser spec** `ui-tests/specs/live-search.spec.js`, in the four projects, using the scenarios' existing searches (`s.searches.several`, `s.searches.none`) and the existing change-screen addresses (`ui-tests/lib/pages.js`, `copy-change-search`; `s.own_changes` for a member). Use `page.route` on the service's own `/ui/search` and `…/change` requests to hold, delay or fail an answer where a test needs it; change no fixture unless a test cannot be written without it. Each test names what it shows:
  - typing the several-results search on `/ui/search`, without a press, draws its cards; the address becomes `/ui/search?q=…`; `history.length` is unchanged; the box keeps its value and its focus and the caret is at the end;
  - one character makes no request; a query equal to the last one makes no second request;
  - a request held while the person types more: the held answer, released after the newer one has been drawn, does not replace the newer list;
  - while a request is on its way the Search button says "Searching…" and is marked busy; it is at rest after the answer, and after a failed request (`route.abort`), which leaves the list as it was;
  - emptying the box empties the results and the address has no `q`;
  - reloading the address a live search set shows the same results, and a page brought back from the browser's cache has its button at rest;
  - pressing Search, or Enter, while a live search is on its way loads the page the press asks for;
  - a composition (dispatch `compositionstart`, type, then `compositionend`) searches once, after it ends;
  - after a live search, a card's add button still adds the title and comes back to the search now shown;
  - the announcing region holds "{n} results." after a search with results, and the nothing-matches sentence after `s.searches.none`;
  - the same typing on an admin's change screen and on a member's draws the result links, and the hidden fields of the form go with the request;
  - with JavaScript off, typing makes no request (or extend `no-script.spec.js` to show it, without weakening it).

- [ ] **Step 6: Run it and see it fail.** `UI_TESTS_ARGS='--project=chromium live-search.spec.js' cargo test --lib ui::browser -- --ignored --show-output` with `RD_API_TOKEN=` and `TORBOX_API_KEY=` blank, expected: the tests fail, since nothing searches yet.

- [ ] **Step 7: Write the search as you type in `app.js`.** A new block beside the existing ones. One `AbortController` per form; a timer of 400 ms reset on each `input` event; no search during a composition; a `fetch` of the form's `action` with `new URLSearchParams(new FormData(form))`, same origin, `redirect: "error"`; `DOMParser` to read the answer; the answer's results region replaces the page's, the page's notice goes, the announcing region takes the sentence, and `history.replaceState` takes the address. The button's waiting look reuses the functions the press already uses (`showWaiting`, `atRest`, or the parts of them that fit), so there is one waiting look. A `submit` of the form stops a live search on its way.

- [ ] **Step 8: Run the spec and see it pass** in Chromium, then in the four projects with `UI_TESTS_ARGS=live-search.spec.js`.

- [ ] **Step 9: Write the documents.** `DESIGN.md`: the rule, as the design note's "The design" section says it, in the voice of the file, each line marked as the Global Constraints say. `docs/modules/ui.md`: the region, the mark, the sentence, and the script's part.

- [ ] **Step 10: Run the commit gate.** `bash /home/ralph/dev/DebridMovieMapper/.superpowers/sdd/lane-tools/gate.sh`, expected: `gate: PASSED`, with the walk's record in step with `docs/clickthrough.md`. If the record changed, find out why before anything else: Review Focus 1 says it should not.

- [ ] **Step 11: Commit** (when the controller asks; the task's process is in the dispatch).
