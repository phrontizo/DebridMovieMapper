# `cinemeta.rs`

The client of Cinemeta, Stremio's free public catalogue.
Cinemeta lists a show's episodes in IMDb's numbering, which the release search uses, and gives each the TMDB id of the episode it is (rule 1 of `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`).
Its catalogue can be searched by name, which gives IMDb ids (rule 14).

`AppState::build` makes one `CinemetaClient` for the life of the process (`AppState::cinemeta`).
It is not one of the connections in `connections.rs`: Cinemeta needs no key and its two addresses are constants, so a save of the settings has nothing to replace.
The reconcile job calls `show` for each show whose numbering is due (`renumber.md`).
`titles::find_imdb_id` calls `search` and `tmdb_id` for a title TMDB gives no IMDb id, when a fetch builds its request (`tasks::execute_acquire`) and in the daily `backfill_missing_imdb_ids` (`titles.md`).

## The requests

| Function | Request | Gives |
|---|---|---|
| `show(imdb_id)` | `https://cinemeta-live.strem.io/meta/series/<imdb id>.json` | `CinemetaShow`: the show's TMDB id and its episodes |
| `tmdb_id(kind, imdb_id)` | the same, or `meta/movie/` for a film | the title's TMDB id (`moviedb_id`) |
| `search(kind, name)` | `https://v3-cinemeta.strem.io/catalog/<movie\|series>/top/search=<name>.json` | the IMDb ids found, in the answer's order |

A search result names no TMDB id, so a caller that has to know which title a result is reads its record with `tmdb_id`.
The name is percent-encoded as one segment of the path, whatever it holds (`search_encodes_the_name`).
Cinemeta answers a search with a redirect, which the client follows.
An IMDb id that is not `tt` and digits (`tmdb_client::is_well_formed_imdb_id`) gives `None` without a request.

Each attempt has 10 seconds.
Requests go through the code that paces and retries TMDB's (`tmdb_client::PacedRequests`, in `tmdb_client.md`), 100 ms apart, with a smaller budget (`CINEMETA_RETRIES`).
A 429, a 5xx or a request that fails is tried three times in all (`a_5xx_is_retried_and_then_unavailable`).
A 429, 502, 503 or 504 waits as its `Retry-After` says, up to 30 seconds; one that asks for longer is `Unavailable` at once (`a_retry_after_over_30_seconds_is_unavailable_at_once`).
A Cinemeta that does not answer therefore holds a caller for about 35 seconds a call, and one that keeps asking for 30 seconds holds it for a minute and a half at most.

## Reading an answer

A 404 is an answer: `show` and `tmdb_id` give `None`, and `search` gives no ids.

Fields are read leniently.
A number may be written as a string, and a video that cannot be read costs no other (`an_odd_video_costs_no_other`).
A video's episode number is its `episode`, else its `number`; one with neither, with episode 0 or with no season is left out.
Specials are season 0 and are kept.
A `moviedb_id` that is missing, null or 0 is `None`.
Cinemeta can name an episode TMDB does not list, so an id is no proof that the episode exists there.

`CinemetaError` has two cases, which a caller treats differently:

- `Unavailable`: no answer came, or the service answered with an error status other than a 404. This says something of Cinemeta and nothing of the title. The reason it holds carries no address.
- `Undecodable`: this one answer holds nothing to use. It is not JSON, has no `meta` object (or no `metas` list, for a search), or is larger than 8 MiB.

A show's record is also `Undecodable` when it has no list of videos, or a list in which no video can be read.
If Cinemeta renamed its fields, a show would otherwise seem to have lost every episode.
An empty list is a show with no episode yet.

## Tests

`with_base_urls` points both addresses at loopback servers.
`offline()` is a client whose server answers every request with a 404, as Cinemeta does for a title it does not have; most of the tests' own `AppState`s hold it.
In a unit test, `AppState::build` points the client at a port nothing listens on, so every call ends as `Unavailable` after its retries and no test reaches Cinemeta (`a_state_built_in_a_test_sends_cinemeta_to_loopback`).
A live test binary is built against the library as it ships, so its `AppState::build` holds the real client.
