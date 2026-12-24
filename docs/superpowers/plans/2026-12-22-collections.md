# Collections: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A person can open the TMDB collection a film is in, from the film's page or from a search, and put the rest of its films on their list with one press.

**Architecture:** `tmdb_client.rs` gains two reads, a collection and a search for collections, and the title record keeps which collection a film is in.
A new page module, `ui/pages/collection.rs`, draws `/ui/collection/{id}` from TMDB's answer on every load and takes the press of its button.
A new module, `ui/collection_search.rs`, finds the collections a search shows, beside the search the page already makes.

**Tech stack:** Rust, tokio, maud, redb through `Store`, Playwright in Docker. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-22-collections-design.md`. Read it before any task; its rules are cited below as "rule N".

## Global constraints

- Branch `collections`, worktree `.worktrees/collections`, its own `target/`, started from `v2` once the points build is merged. No push, no merge and no deploy without the owner's word.
- Test first: see each test fail before the code that passes it.
- The gate before every commit is `bash /home/ralph/dev/DebridMovieMapper/.superpowers/sdd/lane-tools/gate.sh` with no argument, from the worktree's root. Only the controller runs the whole browser suite and the live binaries.
- No test asks TMDB, Jellyfin, the debrid service, Cinemeta or Torrentio. Unit tests use the loopback TMDB of `src/test_loopback.rs`, browser tests the stub in `src/ui/browser.rs`.
- The schema stays at version 10. `TitleRecord` gains a field only with `#[serde(default)]`.
- No `#[allow(...)]`, no new dependency, no weakened assertion.
- A page says "film", "DMM", "the library", and never "torrent", "cached" or "download". "Collection" means TMDB's grouping of films and nothing else.
- Each sentence added to `DESIGN.md` ends "(added with the build of <the day it is built>; the owner has not read it on the pages)".
- Documents go in the same commit as the code. British English, one sentence per line under `docs/`.
- UI work follows `DESIGN.md` with antislop in DURING mode.

## Decisions this plan makes

- The button's form carries the ids of the films it counted, so a press needs no answer from TMDB (rule 7). Any signed-in user can already add any title through `/ui/list/add`, so the ids give nobody new power.
- The page writes a stub title record for each film that has none, as a search does. The daily maintenance deletes stubs nothing names, so a press on a page left open for a day reads the missing details from TMDB again, and adds nothing when it cannot.
- When the person's watch state cannot be read, the page cannot tell which films they have watched, so it draws no button and says "Your progress could not be read just now." Each card keeps its own button.
- A search takes the first three collections whose names match, then leaves out those of one film. It does not look for a fourth in their place.
- A collection in a search is a row with a small poster, its name and its line, in a list of its own. The Grid and Rows switch does not change it.
- While TMDB is slow the search page waits for the collections at most 2 seconds after the films came, and never past its 15 seconds (rule 15, changed on 24 December 2026; this plan first gave them the whole 15).

## Review focus

1. Two presses of the button, or a press after another tab added the films: nothing is added twice, and the page says nothing changed. Task 3.
2. A page left open until the maintenance deleted its films' records: the press still adds them, or adds none and says why. Task 3.
3. A film with no name, a repeated film, or a part TMDB marks as a show: left out of the list and of the count. Task 1.
4. A collection whose name holds `&`, `<` or an accent, or "Collection" itself: escaped, matched and allowed by the wording test. Tasks 2 and 4.
5. TMDB answers the search for films and never the one for collections: the films are drawn when the limit is reached. Task 4.

---

### Task 1: Reading collections from TMDB

**Files:**
- Modify: `src/tmdb_client.rs`, `src/titles.rs`
- Docs: `docs/modules/tmdb_client.md`, `docs/modules/titles.md`

**Interfaces:**
- Produces, in `tmdb_client.rs`:

```rust
/// The collection a film is in, stored in its title record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CollectionRef { pub id: u64, pub name: String }

/// A collection as TMDB lists it now.
#[derive(Debug, Clone)]
pub struct Collection {
    pub id: u64,
    pub name: String,
    pub overview: String,
    pub poster_path: Option<String>,
    /// In order of release, those with no date last.
    pub films: Vec<TmdbSearchResult>,
}

/// A collection a search found. TMDB's search does not say how many films it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionFound { pub id: u64, pub name: String, pub poster_path: Option<String> }

impl TmdbClient {
    pub async fn collection(&self, id: u64) -> Result<Collection, reqwest::Error>; // GET /collection/{id}
    pub async fn search_collections(&self, words: &str) -> Result<Vec<CollectionFound>, reqwest::Error>; // GET /search/collection?query=
}
```

- Produces: `TitleCard::collection: Option<CollectionRef>` and `TitleRecord::collection: Option<CollectionRef>`; `TITLE_DETAILS_VERSION` becomes 5.

- [ ] **Step 1: Write the failing tests**

In `tmdb_client.rs`:

| Test | What it asserts |
|---|---|
| `parse_title_card_reads_the_collection_of_a_film` | `{"title":"Eagles of the Republic","belongs_to_collection":{"id":1729197,"name":"The Cairo Trilogy"}}` gives `Some(CollectionRef { id: 1729197, name: "The Cairo Trilogy".into() })`; `null`, an absent key, a blank name and a missing id give `None`; the same key on a show gives `None` |
| `a_collections_films_come_in_order_of_release` | parts dated 2025-08-15, "", 2017-08-25 and 2022-05-20 come as 2017, 2022, 2025, then the undated one; two undated parts keep TMDB's order |
| `a_part_with_no_name_a_repeat_or_a_show_is_left_out` | of parts 1 "A", 1 "A" again, 2 with a null title, 3 with `"media_type":"tv"` and 4 "D", the films are 1 and 4 |
| `a_collection_tmdb_does_not_know_is_a_permanent_error` | a 404 gives an error for which `error_is_permanent` holds, after one request |
| `a_search_for_collections_reads_its_first_page` | one request, to `/search/collection` with `query=cairo trilogy`, and the results in TMDB's order, one with a blank name left out |

In `titles.rs`:

| Test | What it asserts |
|---|---|
| `a_films_record_keeps_its_collection` | `ensure_title` against a loopback TMDB stores the `CollectionRef`, read back from `Store::get_title` |
| `a_record_from_before_collections_is_fetched_when_its_page_opens` | a young record with `details_version: 4` is fetched by `ensure_title_for_page` and left alone by `ensure_title` |
| `a_row_written_before_the_field_reads_with_no_collection` | the JSON of a version 4 row decodes with `collection: None` |

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test --lib collection`
Expected: FAIL to compile, "no field `collection`".

- [ ] **Step 3: Write the reads and the field**

`films` decodes each part as a `TmdbSearchResult` on its own and drops one that does not decode, as `deserialize_lenient_results` does. The sort is stable, by `release_date` with an empty or missing date last.

- [ ] **Step 4: Run the tests and see them pass**

Run: `cargo test --lib -- tmdb_client titles`
Expected: PASS.

- [ ] **Step 5: Write the documents, run the gate, commit**

`git commit -m "feat(tmdb): read collections and keep a film's in its title record"`

---

### Task 2: The collection's page

**Files:**
- Create: `src/ui/pages/collection.rs`
- Modify: `src/ui/pages/mod.rs` (route), `src/ui/pages/search.rs` (`card_for` becomes `pub(super)`), `src/ui/html.rs` (the wording test), `src/ui/static/app.css`, `src/ui/browser.rs` (the TMDB stub and the household), `ui-tests/lib/pages.js`
- Create: `ui-tests/specs/collection.spec.js`
- Docs: `docs/modules/ui.md`, `DESIGN.md`, `README.md`, `docs/clickthrough.md` (through `gate.sh --take-record`)

**Interfaces:**
- Consumes: `TmdbClient::collection`, `Collection`; `title_search::{Hit, store_stubs}`; `search::card_for(&Hit, &Library) -> Card`; `watchlist::list_notice`; `html::{title_list, place_notice, view_switch}`.
- Produces, in `collection.rs`:

```rust
pub(crate) fn is_collection_path(path: &str) -> bool;            // starts with "/ui/collection/"
pub(crate) fn collection_path(id: u64) -> String;                // "/ui/collection/{id}"
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body>;
/// "3 films, 2017 to 2025"; "2 films, 2019" for one year; "3 films" with no date; "1 film, 2019".
pub(crate) fn films_line(films: &[TmdbSearchResult]) -> String;
```

- Produces, in `html::wording`: `pub(crate) const COLLECTION_WORDS: &[&str] = &["Collection ·", "this collection", "1 collection", "2 collections", "3 collections"];`, passed as the `names` of `assert_wording_naming` by the tests of the pages these rules name, with the collection's own name beside it. The rule in `breaks_naming` stays for every other page; its comment says what the word now means. A line that says only "Collection", because its count did not come, is checked with that line taken out.

- [ ] **Step 1: Write the failing unit tests**

| Test | What it asserts |
|---|---|
| `films_line_counts_the_films_and_gives_their_years` | the four forms above, and "4 films, 2017 to 2025" when one of the four has no date |
| `a_collections_page_shows_its_films_in_order_of_release` | 200; the `h1` is "The Cairo Trilogy"; the page holds "3 films, 2017 to 2025" and TMDB's overview; the cards' ids are m428495, m788977, m1220566 in that order; each unlisted film has "Add to my list" with `back` `/ui/collection/1729197#card-m-428495` |
| `a_film_with_no_record_gets_one_and_a_stored_record_stays` | after a load, `Store::get_title` holds a stub with `fetched_at` 0 for a film that had none, and the record another film had is unchanged |
| `an_add_from_a_card_is_said_in_that_card` | `?did=added&title=m.428495` draws "The Nile Hilton Incident is on your list." in that film's card |
| `a_collection_tmdb_does_not_know_is_not_found` | a 404 from TMDB, `/ui/collection/`, `/ui/collection/abc`, `/ui/collection/1/2` and a number over `u64` each answer 404 with the "Not found" page, the last four with no request |
| `a_collection_tmdb_gives_no_answer_for_says_so` | with TMDB answering 500, and with TMDB holding the request past a `tmdb_wait` of 200 ms: 503, "TMDB gave no answer, so this collection could not be read.", and a link "Try again." to the same address |
| `a_collection_with_no_film_left_says_so` | a collection whose parts all lack a name: 200, "TMDB lists no films in this collection.", no list |
| `a_name_with_markup_in_it_is_escaped` | the name "Love & <b>War</b> Collection" is drawn as text |
| `the_page_needs_a_session` | with no cookie the request is sent to sign in, as the Search page's is |

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test --lib ui::pages::collection`
Expected: FAIL to compile.

- [ ] **Step 3: Write the page**

The library is read first, as the Search page reads it, then TMDB within `Ctx::tmdb_wait`.
A permanent error (`error_is_permanent`) is "not found"; any other error or a timeout is the 503.
The page uses `Nav::None`, a `div.toolbar` with `view_switch()`, and `title_list`.

- [ ] **Step 4: Give the browser suite a collection**

The stub answers `/collection/9001` with "Harbour Collection": *Harbour of Glass* (303, 1998), *Harbour Bells* (304, 2011), *Harbour Master* (301, 2018) and *The Quiet Harbour* (101, 2019), the last of which the household's admin lists.
The scenario's JSON gains `"collection": {"path": "/ui/collection/9001", "name": "Harbour Collection"}`, and `pages.js` gains `page('collection', (s) => s.collection.path)`, so the surveys, the screenshots and the click-through visit it.
`collection.spec.js`: the four films stand in order; adding *Harbour Bells* from its card comes back to that card with its notice; the Grid and Rows switch works.

- [ ] **Step 5: Run the gate, take the record, write the documents, commit**

`DESIGN.md` line 49 keeps "a set" for a torrent of several titles, and a new line says that a collection is TMDB's grouping of films.
`git commit -m "feat(ui): a page for a TMDB collection"`

---

### Task 3: One button for the rest

**Files:**
- Modify: `src/ui/pages/collection.rs`, `src/ui/pages/watchlist.rs`, `ui-tests/specs/collection.spec.js`, `ui-tests/specs/no-script.spec.js`
- Docs: `docs/modules/ui.md`, `docs/design/watchlists.md`, `DESIGN.md`, `README.md`, `docs/clickthrough.md`

**Interfaces:**
- Produces, in `watchlist.rs`, with `Refused` and `refused` made `pub(super)`:

```rust
/// Put `films` on the signed-in user's own list in one write, leaving out those already on it.
/// Returns the films it added, in the order given.
pub(super) async fn add_films(ctx: &Ctx, films: &[u64]) -> Result<Vec<u64>, Refused>;
```

- Produces: the route `POST /ui/collection/{id}/add` with the field `films`, TMDB ids joined by commas.

- [ ] **Step 1: Write the failing tests of the button's words**

`the_button_counts_the_films_it_adds`, one case a row, over a collection of three films:

| On the list | Watched and not listed | Button |
|---|---|---|
| none | none | "Add the 3 films not on your list" |
| one | none | "Add the 2 films not on your list" |
| two | none | "Add the film not on your list" |
| three | none | none |
| none | one | "Add the 2 films you have not watched or listed" |
| one | one | "Add the film you have not watched or listed" |
| two | one | none |

A film watched partway counts as not watched, and so does one watched by another user.
`with_the_watch_state_unread_there_is_no_button`: after `Store::fail_watch_reads`, the page says "Your progress could not be read just now." and draws no form to `/add`.

- [ ] **Step 2: Write the failing tests of the press**

| Test | What it asserts |
|---|---|
| `a_press_adds_the_films_it_counted_in_one_write` | `films=428495,788977` answers 303 to `/ui/collection/1729197?added=428495%2C788977`; both entries have origin `Ui` and the same `added_at`; the reconcile job is woken; both films' fetch misses are gone; TMDB received no request |
| `a_second_press_adds_nothing_and_says_so` | the same form again answers 303 to `…?added=`, whose page says "Those films were already on your list, so nothing changed." |
| `a_film_listed_meanwhile_keeps_its_entry` | an entry kept forever made after the page was drawn is unchanged, and the notice counts the other film only |
| `the_notice_counts_only_films_that_are_on_the_list` | `?added=428495,788977` says "Added 2 films to your list." while both are listed, `?added=428495` "Added 1 film to your list.", and nothing when one of the ids is not on the list or is not a number |
| `a_film_whose_record_is_gone_is_read_again` | with the stub deleted, the press asks TMDB for that film's details and adds both |
| `a_press_that_cannot_read_a_film_adds_none` | the same with TMDB answering 500: 404, "That title could not be found, or its details could not be read. Try again.", and no entry |
| `a_press_that_cannot_read_the_watch_state_adds_none` | 503 and no entry |
| `a_film_watched_since_the_page_was_drawn_starts_a_rewatch` | its entry has `counts_from` now, as after `add` |
| `a_form_with_no_films_or_a_wrong_one_is_refused` | `films` missing, empty, `1,x` or of more than 500 ids answers 400 and writes nothing |

- [ ] **Step 3: Run them and see them fail**

Run: `cargo test --lib ui::pages::collection`
Expected: FAIL, no form to `/add` and 404 for the route.

- [ ] **Step 4: Write the button and `add_films`**

A film is watched when `Library::viewer_progress` gives `Stage::Watched`.
The button is the page's one filled button and carries `data-busy` `ADDING`.
`add_films` reads the records it lacks first, all within one `Ctx::tmdb_wait`, then takes `user_changes_guard`, reads the lists and the watch states (`Store::try_watch_of_titles`), makes each entry as `add` does and writes them with one `Store::apply_list_changes`.
It clears the fetch misses of each film added and wakes the reconcile job once.
`add` and `add_films` share the code that decides an entry, so the two cannot differ.

- [ ] **Step 5: Browser tests**

`collection.spec.js`: the button on "Harbour Collection" reads "Add the 3 films not on your list"; a press says "Added 3 films to your list." and takes the button away.
`no-script.spec.js`: the same press posts and redirects without the script.

- [ ] **Step 6: Run the gate, take the record, write the documents, commit**

`git commit -m "feat(ui): add the rest of a collection with one press"`

---

### Task 4: The way in from a film's page and from Search

**Files:**
- Create: `src/ui/collection_search.rs`
- Modify: `src/ui/mod.rs`, `src/ui/pages/title.rs`, `src/ui/pages/search.rs`, `src/ui/title_search.rs` (`results_said` stays as it is for the change screens), `src/ui/static/app.css`, `src/ui/browser.rs`, `ui-tests/lib/pages.js`, `ui-tests/specs/collection.spec.js`
- Docs: `docs/modules/ui.md`, `docs/architecture.md` (the UI's row), `DESIGN.md`, `README.md`, `docs/clickthrough.md`

**Interfaces:**
- Consumes: `TitleRecord::collection`, `TmdbClient::{collection, search_collections}`, `collection::{collection_path, films_line}`, `title_search::year_search`, `identification::normalize_title`.
- Produces, in `collection_search.rs`:

```rust
/// A collection a search shows. `films` is "3 films, 2017 to 2025", or `None` when its count did
/// not come in time.
pub(crate) struct CollectionHit { pub id: u64, pub name: String, pub poster: Option<String>, pub films: Option<String> }
/// Whether `name` holds every word of `typed`.
pub(crate) fn names_every_word(name: &str, typed: &str) -> bool;
/// The collections to show for `query`, at most three, within `wait`. A failure gives none.
pub(crate) async fn find_collections(tmdb: &TmdbClient, query: &str, now: u64, wait: Duration) -> Vec<CollectionHit>;
/// The list above the films and shows; nothing for no hits.
pub(crate) fn collection_list(hits: &[CollectionHit]) -> Markup;
```

- [ ] **Step 1: Write the failing tests of the words**

`names_every_word` splits both texts at spaces. A typed word matches when the whole of it, normalised with `normalize_title`, is one of the name's words, or when each of its parts between punctuation is. The name's words are its words and their parts. "&" and "and" are the same word.

| Name | Typed | Shown |
|---|---|---|
| The Cairo Trilogy | cairo trilogy | yes |
| The Cairo Trilogy | CAIRO | yes |
| The Cairo Trilogy | cairo dune | no |
| The Princess Diaries Collection | dune | no |
| Amélie Collection | amelie | yes |
| Spider-Man Collection | spider man | yes |
| Spider-Man Collection | spiderman | yes |
| Spider Man Collection | spider-man | yes |
| Ocean's Collection | oceans | yes |
| Angels & Demons Collection | angels and demons | yes |
| Lovely Collection | love | no |
| Love Collection | ... | no |

- [ ] **Step 2: Write the failing tests of the search**

In `collection_search.rs` and `search.rs`, against the loopback TMDB:

| Test | What it asserts |
|---|---|
| `a_search_shows_the_collections_its_words_name` | "cairo trilogy" draws, above the first film's card, a link to `/ui/collection/1729197` named "The Cairo Trilogy" with "Collection · 3 films, 2017 to 2025", and the second trilogy with "Collection · 3 films, 1964 to 1973" |
| `at_most_three_collections_are_shown` | of five that match, the first three in TMDB's order, and four requests in all for collections |
| `a_year_at_the_end_is_left_out_of_the_search_for_collections` | "Dune 2021" asks `/search/collection` for "Dune" |
| `a_collection_of_one_film_is_not_shown` | and neither is one with no film that has a name |
| `a_collection_whose_count_does_not_come_is_shown_without_it` | with `/collection/{id}` held past the wait or refused: the line is "Collection" |
| `a_search_for_collections_that_fails_costs_no_films` | `/search/collection` refused, and held past the wait: the films' cards are drawn as without it, no problem line, and the page answers within the wait |
| `films_that_fail_say_so_whatever_collections_came` | the films' search refused: `UNAVAILABLE` and no collection |
| `an_imdb_number_asks_for_no_collections` | no request to `/search/collection` |
| `collections_alone_are_shown_when_no_title_matches` | the list and no "Nothing matches that." |
| `a_screen_reader_hears_the_collections_too` | `data-said` is "1 collection, 5 results.", "2 collections." with no title, and "5 results." with no collection |

The helper `searches_asked` in `search.rs` lists the requests for films and shows only, so the tests that pin those stay as they are.

- [ ] **Step 3: Write the failing tests of a film's page**

In `title.rs`: `a_films_page_names_its_collection` draws `Part of <a href="/ui/collection/1729197">The Cairo Trilogy</a>` for a record that has one; a film with none and a show draw no such line.

- [ ] **Step 4: Run them and see them fail**

Run: `cargo test --lib collection`
Expected: FAIL to compile.

- [ ] **Step 5: Write the search, the list and the line**

The film searches and `find_collections` run at once, the films' requests taking their places in the client's pacing first.
The counts are asked for together.
The line on a film's page stands under the line that says "Film".

- [ ] **Step 6: Browser tests**

The stub's search for "harbour collection" finds the collection and *Harbour Master*, and *Harbour Master*'s details name the collection.
`pages.js` gains `page('search-collection', …)`.
`collection.spec.js`: typing "harbour collection" shows the collection above the film; its link opens its page; from *Harbour Master*'s page the line leads there too.

- [ ] **Step 7: Run the gate, take the record, write the documents, commit**

`git commit -m "feat(ui): reach a collection from a film and from a search"`

---

### Task 5: The checks before a merge (the controller)

- [ ] The whole-branch review, then one round of fixes, as superpowers:subagent-driven-development says.
- [ ] `gate.sh --whole` on the branch's last commit.
- [ ] The four live binaries, with hydra stopped and started around them.
- [ ] Three read-only requests to the real TMDB, to check the shapes this build reads: `/collection/1729197`, `/search/collection?query=cairo trilogy` and `/movie/1220566`.
- [ ] A report to the owner with screenshots of the three pages, and the question whether to merge.
