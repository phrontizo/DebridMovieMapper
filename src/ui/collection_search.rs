//! The TMDB collections the Search page shows above the films and shows it finds: those whose name
//! holds every word typed, three at most, each with how many films it has and their years.
//!
//! TMDB's search for collections gives no count of films, so each collection shown is read as well
//! (rules 11 to 16 of the collections design).

use super::model::poster_file;
use super::pages::collection::{collection_path, films_line};
use super::title_search::year_search;
use crate::identification::normalize_title;
use crate::tmdb_client::{CollectionFound, TmdbClient};
use futures_util::future::{join_all, FutureExt};
use maud::{html, Markup};
use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;
use tokio::time::{sleep, timeout_at, Instant};
use tracing::{debug, warn};

/// The most collections a search shows.
const MAX_SHOWN: usize = 3;

/// A collection a search shows. `films` is "3 films, 2017 to 2025", or `None` when its count did
/// not come in time.
pub(crate) struct CollectionHit {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) poster: Option<String>,
    pub(crate) films: Option<String>,
}

/// The words of `text`, between its spaces, with "&" read as "and".
fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .map(|word| if word == "&" { "and" } else { word })
}

/// The parts of `word` between its punctuation, compared as titles are ([`normalize_title`]):
/// "spider" and "man" of "Spider-Man".
fn parts_of(word: &str) -> impl Iterator<Item = String> + '_ {
    word.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(normalize_title)
}

/// Whether `name` holds every word of `typed`, whatever their case, accents and punctuation. A
/// typed word is in the name when it is one of the name's words or a part of one, or when each of
/// its own parts is, so "spiderman", "spider man" and "spider-man" all find "Spider-Man". What is
/// only punctuation is no word, and a text with no word in it matches no name.
pub(crate) fn names_every_word(name: &str, typed: &str) -> bool {
    let held: HashSet<String> = words_of(name)
        .flat_map(|word| parts_of(word).chain([normalize_title(word)]))
        .collect();
    let mut typed = words_of(typed)
        .map(|word| (word, normalize_title(word)))
        .filter(|(_, whole)| !whole.is_empty())
        .peekable();
    typed.peek().is_some()
        && typed.all(|(word, whole)| {
            held.contains(&whole) || parts_of(word).all(|part| held.contains(&part))
        })
}

/// How long a search waits for the collections once its films and shows are there. The client
/// tries a request again for longer than the page waits, so with TMDB failing for collections
/// alone every search would otherwise take the page's whole bound (rule 15).
const AFTER_THE_TITLES: Duration = Duration::from_secs(2);

/// Ends when the collections of a search have had their time: [`AFTER_THE_TITLES`] after
/// `titles_ended`, and at `deadline`, the page's bound, at the latest.
pub(crate) async fn out_of_time(deadline: Instant, titles_ended: impl Future<Output = ()>) {
    let after_the_titles = async {
        titles_ended.await;
        sleep(AFTER_THE_TITLES).await;
    };
    let _ = timeout_at(deadline, after_the_titles).await;
}

/// What `answer` gives, or `None` when `out_of_time` ends first.
async fn in_time<T>(
    out_of_time: impl Future<Output = ()>,
    answer: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        answer = answer => Some(answer),
        () = out_of_time => None,
    }
}

/// The collections to show for `query`, at most three, that TMDB gave before `out_of_time` ended.
/// A failure gives none.
///
/// A year the query ends in is left out, since a collection's name holds none (rule 14).
pub(crate) async fn find_collections(
    tmdb: &TmdbClient,
    query: &str,
    now: u64,
    out_of_time: impl Future<Output = ()>,
) -> Vec<CollectionHit> {
    let out_of_time = out_of_time.shared();
    let before_a_year = year_search(query, now).map(|(words, _)| words);
    let words = before_a_year.as_deref().unwrap_or(query);
    let found = match in_time(out_of_time.clone(), tmdb.search_collections(words)).await {
        Some(Ok(found)) => found,
        Some(Err(e)) => {
            warn!("The search for collections got no answer from TMDB: {e}");
            return Vec::new();
        }
        None => {
            warn!("The search for collections got no answer from TMDB in time");
            return Vec::new();
        }
    };
    let shown = found
        .into_iter()
        .filter(|collection| names_every_word(&collection.name, words))
        .take(MAX_SHOWN)
        .map(|collection| counted(tmdb, collection, out_of_time.clone()));
    join_all(shown).await.into_iter().flatten().collect()
}

/// `found` with how many films it has, or without when TMDB does not say before `out_of_time`
/// ends. `None` for a collection of one film or none, which a search does not show (rule 16).
async fn counted(
    tmdb: &TmdbClient,
    found: CollectionFound,
    out_of_time: impl Future<Output = ()>,
) -> Option<CollectionHit> {
    let films = match in_time(out_of_time, tmdb.collection(found.id)).await {
        Some(Ok(collection)) if collection.films.len() < 2 => return None,
        Some(Ok(collection)) => Some(films_line(&collection.films)),
        Some(Err(_)) | None => {
            debug!("TMDB did not say how many films a collection a search found has");
            None
        }
    };
    Some(CollectionHit {
        id: found.id,
        name: found.name,
        poster: poster_file(found.poster_path.as_deref()),
        films,
    })
}

/// The list above the films and shows; nothing for no hits. Each row is a small poster and a name
/// that lead to the collection's page, with a line that says it is a collection. As on a card, the
/// name is the link a keyboard and a screen reader get.
pub(crate) fn collection_list(hits: &[CollectionHit]) -> Markup {
    html! {
        @if !hits.is_empty() {
            ul.collections {
                @for hit in hits {
                    @let page = collection_path(hit.id);
                    li {
                        div.poster.noposter[hit.poster.is_none()] {
                            a href=(page) tabindex="-1" aria-hidden="true" {
                                @if let Some(file) = &hit.poster {
                                    img src=(format!("/ui/posters/w185/{file}")) alt=(hit.name) width="185" height="278";
                                }
                            }
                        }
                        div {
                            h3 { a href=(page) { (hit.name) } }
                            p {
                                "Collection"
                                @if let Some(films) = &hit.films { " · " (films) }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_collections_have_two_seconds_after_the_titles_within_the_pages_bound() {
        for (titles, bound, ends) in [(1_000, 15_000, 3_000), (14_000, 15_000, 15_000)] {
            let [titles, bound, ends] = [titles, bound, ends].map(Duration::from_millis);
            let start = Instant::now();
            out_of_time(start + bound, sleep(titles)).await;
            assert_eq!(start.elapsed(), ends, "titles after {titles:?}");
        }
    }

    #[test]
    fn a_name_holds_every_word_typed_whatever_its_case_accents_and_punctuation() {
        for (name, typed, shown) in [
            ("The Cairo Trilogy", "cairo trilogy", true),
            ("The Cairo Trilogy", "CAIRO", true),
            ("The Cairo Trilogy", "cairo dune", false),
            ("The Princess Diaries Collection", "dune", false),
            ("Amélie Collection", "amelie", true),
            ("Spider-Man Collection", "spider man", true),
            ("Spider-Man Collection", "spiderman", true),
            ("Spider Man Collection", "spider-man", true),
            ("Ocean's Collection", "oceans", true),
            ("Angels & Demons Collection", "angels and demons", true),
            ("Angels and Demons Collection", "angels & demons", true),
            ("Lovely Collection", "love", false),
            ("Love Collection", "...", false),
            // Punctuation typed on its own is no word, so it neither matches nor rules out.
            (
                "Mission: Impossible Collection",
                "mission - impossible",
                true,
            ),
        ] {
            assert_eq!(
                names_every_word(name, typed),
                shown,
                "{typed:?} in {name:?}"
            );
        }
    }

    /// Each row's name leads to the collection's page, and so does its poster, which is kept from
    /// a keyboard and a screen reader, as a card's is. TMDB's name is escaped, and a poster that
    /// is no image file is never put in an address.
    #[test]
    fn a_row_links_its_name_and_its_poster_to_the_collections_page() {
        let hit = |name: &str, poster: Option<&str>, films: Option<&str>| CollectionHit {
            id: 7,
            name: name.to_string(),
            poster: poster.map(str::to_string),
            films: films.map(str::to_string),
        };
        let drawn = collection_list(&[
            hit("Love & <b>War</b>", Some("love.jpg"), Some("2 films, 2019")),
            hit("Hate", None, None),
        ])
        .into_string();
        assert_eq!(
            drawn,
            concat!(
                r#"<ul class="collections"><li><div class="poster">"#,
                r#"<a href="/ui/collection/7" tabindex="-1" aria-hidden="true">"#,
                r#"<img src="/ui/posters/w185/love.jpg" alt="Love &amp; &lt;b&gt;War&lt;/b&gt;" "#,
                r#"width="185" height="278"></a></div>"#,
                r#"<div><h3><a href="/ui/collection/7">Love &amp; &lt;b&gt;War&lt;/b&gt;</a></h3>"#,
                r#"<p>Collection · 2 films, 2019</p></div></li>"#,
                r#"<li><div class="poster noposter">"#,
                r#"<a href="/ui/collection/7" tabindex="-1" aria-hidden="true"></a></div>"#,
                r#"<div><h3><a href="/ui/collection/7">Hate</a></h3><p>Collection</p></div></li></ul>"#,
            )
        );
        assert_eq!(collection_list(&[]).into_string(), "");
    }
}
