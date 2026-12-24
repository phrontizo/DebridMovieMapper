//! The search for a title on TMDB that the Search page makes, and that a copy's page makes for the
//! title a file or a title of the copy really is: what was typed, read as words, as words that end
//! in a year or as an IMDB number, and TMDB's results for films and shows in turn.

use crate::store::Store;
use crate::titles::TitleRecord;
use crate::tmdb_client::{is_well_formed_imdb_id, SearchPage, TmdbClient, TmdbSearchResult};
use crate::vfs::MediaType;
use futures_util::future::join_all;
use futures_util::stream::{FuturesUnordered, StreamExt};
use futures_util::FutureExt;
use maud::{html, Markup};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{debug, warn};

/// The most characters of a query that are used.
const MAX_QUERY_CHARS: usize = 100;

/// The most of TMDB's pages a search reads for one view. Five pages of the four searches a query
/// with a year makes are 20 requests, which the client paces 100 ms apart.
pub(crate) const MAX_PAGES: u32 = 5;

/// The first year a query can end in, and how many years past the request's own a year can be.
const FIRST_YEAR: i32 = 1900;
const YEARS_AHEAD: i32 = 5;

/// What a page says when a search failed: TMDB answered with an error, or not at all within the
/// page's bound (`Ctx::tmdb_wait`).
pub(crate) const UNAVAILABLE: &str = "Search got no answer from TMDB. Try again in a minute.";

/// What a page says when every search of a query with no year answered with nothing: a word
/// spelt another way, or the title's own name, is what finds what TMDB has (finding 46 of the
/// follow-up).
pub(crate) const NO_MATCH: &str =
    "Nothing matches that. Check the spelling, or try the title in its original language.";

/// What a page says when every search of a query that ends in a year answered with nothing: the
/// year search already narrowed the words to that year, so the year may be what is wrong.
pub(crate) const NO_MATCH_WITH_YEAR: &str =
    "Nothing matches that. Try it without the year, or in its original language.";

/// What a page says when TMDB knows no title for an IMDB number.
pub(crate) const NO_NUMBER_MATCH: &str = "Nothing matches that number. Try the title's name.";

/// The hint under the search box, with a title a household knows.
pub(crate) const HINT: &str = "A year after the title narrows the search: Dune 2021.";

/// What a search form's button says while TMDB is asked, and what "More results" says while the
/// page it leads to is read, since it is the same act (finding 45 of the follow-up).
pub(crate) const SEARCHING: &str = "Searching…";

/// The id of the region that holds a search's results. A form that searches as the person types
/// names it in its `data-live`, and `app.js` puts the same region of the page it asks for in its
/// place; the line that announces is `results-said`.
pub(crate) const RESULTS: &str = "results";

/// What a screen reader hears once a search made as the person types is drawn with `n` results.
pub(crate) fn results_said(n: usize) -> String {
    if n == 1 {
        "1 result.".to_string()
    } else {
        format!("{n} results.")
    }
}

/// A search's results, in the region every load of a page that searches draws, and the line that
/// announces, which the page draws empty. `said` is the sentence `app.js` moves into that line
/// when it draws the region in place of the page's own: the number of results, or the sentence
/// drawn in place of a list. With nothing searched for the region is empty and says nothing.
pub(crate) fn results_region(said: Option<&str>, results: Markup) -> Markup {
    html! {
        div id=(RESULTS) data-said=[said] { (results) }
        p class="said" id=(format!("{RESULTS}-said")) aria-live="polite" {}
    }
}

/// The kinds each search asks for, in the order their results are taken in turn.
const KINDS: [MediaType; 2] = [MediaType::Movie, MediaType::Show];

/// The query a request carries: trimmed, and cut to [`MAX_QUERY_CHARS`] characters.
pub(crate) fn query_of(raw: Option<&str>) -> String {
    let query: String = raw
        .unwrap_or_default()
        .trim()
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect();
    query.trim_end().to_string()
}

/// How many of TMDB's pages each search reads: the address's `pages`, from 1 to [`MAX_PAGES`],
/// and 1 when it is absent, out of range or no number.
pub(crate) fn pages_of(raw: Option<&str>) -> u32 {
    raw.and_then(|p| p.parse().ok())
        .filter(|p| (1..=MAX_PAGES).contains(p))
        .unwrap_or(1)
}

/// The IMDB title number a query is, or the first one an address holds, as TMDB's find takes it
/// (`tt` and digits). A query with a space in it is words, and a number of another shape is none.
pub(crate) fn imdb_number(query: &str) -> Option<&str> {
    if query.contains(char::is_whitespace) {
        return None;
    }
    if is_well_formed_imdb_id(query) {
        return Some(query);
    }
    if !query.contains('/') {
        return None;
    }
    query
        .split(['/', '?', '#', '&', '='])
        .find(|part| is_well_formed_imdb_id(part))
}

/// The words before a year a query ends in, and the year: four digits, alone or in round
/// brackets, after at least one other word, from [`FIRST_YEAR`] to [`YEARS_AHEAD`] years past
/// the year of `now`. "Family 2024" and "Aval (2026)" end in one; "Blade Runner 2049" does not,
/// until 2044.
pub(crate) fn year_search(query: &str, now: u64) -> Option<(String, String)> {
    let (words, last) = query.rsplit_once(char::is_whitespace)?;
    let words = words.trim_end();
    if !words.chars().any(char::is_alphanumeric) {
        return None;
    }
    let year = last
        .strip_prefix('(')
        .and_then(|y| y.strip_suffix(')'))
        .unwrap_or(last);
    if year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: i32 = year.parse().ok()?;
    let this_year: i32 = crate::titles::utc_date(now).get(..4)?.parse().ok()?;
    (FIRST_YEAR..=this_year + YEARS_AHEAD)
        .contains(&number)
        .then(|| (words.to_string(), year.to_string()))
}

/// The year in a TMDB date such as `2011-05-01`.
pub(crate) fn year_of(date: Option<&str>) -> Option<String> {
    let year = date?.get(..4)?;
    year.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| year.to_string())
}

/// A result and the kind it was searched as.
pub(crate) struct Hit {
    pub(crate) key: (MediaType, u64),
    pub(crate) result: TmdbSearchResult,
}

/// A search a page makes: for `words`, in `year` when one is given.
pub(crate) struct Search {
    words: String,
    year: Option<String>,
}

/// The searches a query makes: for the words before a year it ends in, in that year, first, then
/// for the words as typed.
pub(crate) fn searches_of(query: &str, now: u64) -> Vec<Search> {
    let mut searches = Vec::new();
    if let Some((words, year)) = year_search(query, now) {
        searches.push(Search {
            words,
            year: Some(year),
        });
    }
    searches.push(Search {
        words: query.to_string(),
        year: None,
    });
    searches
}

/// The titles of one search, films and shows taken in turn by their place: the first film, the
/// first show, the second film, and so on, and the rest of the longer list after the shorter one
/// runs out.
fn in_turn(films: Vec<TmdbSearchResult>, shows: Vec<TmdbSearchResult>) -> Vec<Hit> {
    let hit = |media_type: MediaType| {
        move |result: TmdbSearchResult| Hit {
            key: (media_type.clone(), result.id),
            result,
        }
    };
    let mut films = films.into_iter().map(hit(MediaType::Movie));
    let mut shows = shows.into_iter().map(hit(MediaType::Show));
    let mut hits = Vec::new();
    loop {
        let (film, show) = (films.next(), shows.next());
        if film.is_none() && show.is_none() {
            return hits;
        }
        hits.extend(film);
        hits.extend(show);
    }
}

/// What the searches of one view found.
pub(crate) struct Found {
    /// The titles to show, in order: each search's in turn, the year search's first, each title
    /// once, at its first place, and none without a name.
    pub(crate) hits: Vec<Hit>,
    /// The sum of TMDB's totals of the searches made, films and shows: a title two searches
    /// return counts twice.
    pub(crate) total: u64,
    /// Whether TMDB has a page past those read of any search.
    pub(crate) further: bool,
    /// The card "More results" lands on: the last the view draws from the first search that has
    /// a page past those drawn, or from a search before it. With one page more, that search's new
    /// titles follow it, since a search's part of the list only grows at its end while every page
    /// but the last holds 20. `None` when no search has a further page, or the view draws no card
    /// up to the end of that search's part.
    pub(crate) landing: Option<(MediaType, u64)>,
    /// How many of TMDB's pages of each search the view draws: the pages the address asked for,
    /// or fewer when a later page was not answered by the bound, and the view shows the most
    /// pages every search answered whole (finding 47 of the follow-up).
    pub(crate) drawn: u32,
}

/// TMDB's find of the IMDB number `number`: the title it names, or the show an episode's or a
/// season's number names, as a hit, and none when TMDB knows no title for it or a nameless one.
/// The find shares the page's bound, `wait` (finding 47 of the follow-up). `Err` when TMDB gave no
/// answer within it, logged at warn as `asker`'s, such as "The search page's find".
pub(crate) async fn find_by_imdb(
    tmdb: &TmdbClient,
    number: &str,
    wait: Duration,
    asker: &str,
) -> Result<Vec<Hit>, ()> {
    match tokio::time::timeout(wait, tmdb.find_title_by_imdb(number)).await {
        Ok(Ok(found)) => Ok(found
            .filter(|(_, result)| !result.title.trim().is_empty())
            .map(|(kind, result)| Hit {
                key: (kind, result.id),
                result,
            })
            .into_iter()
            .collect()),
        Ok(Err(e)) => {
            warn!("{asker} got no answer from TMDB: {e}");
            Err(())
        }
        Err(_) => {
            warn!("{asker} got no answer from TMDB within {wait:?}");
            Err(())
        }
    }
}

/// Write a record for each hit that has none, and say whether any was written. A record that
/// exists is left as it is, checked in the write's own transaction (`Store::put_titles_if_absent`),
/// so a stub never replaces a record a refresh wrote meanwhile. A failed write is logged, and the
/// page still shows the result.
pub(crate) async fn store_stubs(store: &Store, hits: &[Hit]) -> bool {
    let stubs = hits
        .iter()
        .map(|hit| {
            let r = &hit.result;
            let stub = TitleRecord {
                title: r.title.trim().to_string(),
                year: year_of(r.release_date.as_deref()),
                status: None,
                overview: r.overview.clone().unwrap_or_default(),
                poster_path: r.poster_path.clone(),
                imdb_id: None,
                episode_count: None,
                fetched_at: 0,
                ..Default::default()
            };
            (hit.key.clone(), stub)
        })
        .collect();
    match store.put_titles_if_absent(stubs).await {
        Ok(written) => written > 0,
        Err(e) => {
            warn!("The title records of what TMDB found could not be stored: {e}");
            false
        }
    }
}

/// Read `pages` of TMDB's pages of each search, films and shows, through the client's own
/// pacing: first the first page of each, at once, which gives TMDB's totals, then at once every
/// further page each has. It asks for no page past those, so a first page is two requests, or
/// four with a year search. Every request of the view shares one deadline, `wait` from the start
/// (finding 47 of the follow-up), and a request it drops keeps the place it reserved in the
/// client's pacing. `None` when a first page was not answered by then. When a later page was not,
/// or failed, the view is drawn as the view of the most pages every search answered whole, which
/// a search answers for any number of pages once it has answered every page it has.
pub(crate) async fn read_searches(
    tmdb: &TmdbClient,
    searches: &[Search],
    pages: u32,
    wait: Duration,
) -> Option<Found> {
    let deadline = tokio::time::Instant::now() + wait;
    // In the order of [`KINDS`]: `streams[2 * s]` is search `s` for films, and the one after it
    // the same search for shows.
    let streams: Vec<(&Search, MediaType)> = searches
        .iter()
        .flat_map(|search| KINDS.map(|kind| (search, kind)))
        .collect();
    let ask = |at: usize, page: u32| {
        let (search, kind) = &streams[at];
        tmdb.search_page(kind.clone(), &search.words, search.year.as_deref(), page)
    };
    let firsts = join_all((0..streams.len()).map(|at| ask(at, 1)));
    let firsts: Vec<SearchPage> = tokio::time::timeout_at(deadline, firsts)
        .await
        .ok()?
        .into_iter()
        .collect::<Option<_>>()?;
    // The pages each search has past its first, up to those asked for.
    let has = |at: usize| pages.min(firsts[at].total_pages);
    let mut asked: FuturesUnordered<_> = (0..streams.len())
        .flat_map(|at| (2..=has(at)).map(move |page| (at, page)))
        .map(|(at, page)| ask(at, page).map(move |answer| (at, page, answer)))
        .collect();
    let mut came: HashMap<(usize, u32), SearchPage> = HashMap::new();
    while let Ok(Some((at, page, answer))) = tokio::time::timeout_at(deadline, asked.next()).await {
        if let Some(answer) = answer {
            came.insert((at, page), answer);
        }
    }
    drop(asked);
    // For each search, the pages up to the first that did not come.
    let drawn = (0..streams.len())
        .filter_map(|at| (2..=has(at)).find(|page| !came.contains_key(&(at, *page))))
        .map(|missing| missing - 1)
        .min()
        .unwrap_or(pages);
    if drawn < pages {
        debug!("The search page shows {drawn} of the {pages} pages asked for: TMDB did not answer the next");
    }
    // The first search, the year search before the text search, with a page past those drawn.
    let further = (0..searches.len()).find(|s| {
        [2 * s, 2 * s + 1]
            .iter()
            .any(|at| firsts[*at].total_pages > drawn)
    });
    let mut results: Vec<Vec<TmdbSearchResult>> = Vec::with_capacity(streams.len());
    let mut total = 0;
    for (at, first) in firsts.into_iter().enumerate() {
        total += first.total_results;
        let mut found = first.results;
        for page in 2..=drawn.min(first.total_pages) {
            found.extend(
                came.remove(&(at, page))
                    .map(|p| p.results)
                    .unwrap_or_default(),
            );
        }
        results.push(found);
    }
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    let mut landing = None;
    let mut results = results.into_iter();
    let mut search = 0;
    while let (Some(films), Some(shows)) = (results.next(), results.next()) {
        hits.extend(
            in_turn(films, shows)
                .into_iter()
                .filter(|hit| !hit.result.title.trim().is_empty() && seen.insert(hit.key.clone())),
        );
        if further == Some(search) && drawn < MAX_PAGES {
            landing = hits.last().map(|hit| hit.key.clone());
        }
        search += 1;
    }
    Some(Found {
        hits,
        total,
        further: further.is_some(),
        landing,
        drawn,
    })
}
