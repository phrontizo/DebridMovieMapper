# `scraper.rs`

`Scraper` trait + `TorrentioScraper` — calls a Stremio-compatible addon (default: Torrentio, auto-templated from the provider token) and parses stream objects into `RawCandidate` values.
`TorrentioScraper::new` builds the base address with `build_base_url` (the `SCRAPER_ADDON_URL` override when it is not blank, with a trailing `/manifest.json` dropped, else Torrentio as `<provider>=<token>`), and `from_base_url` takes a finished one.
`search_base_url(override, provider)` gives the address the settings describe, or none with neither an override nor a provider; `connections::Connections` builds the release search from it and compares it to tell when the search must be rebuilt, since without an override it holds the token (`connections.md`).
Every request is paced by the scraper's own `AdaptiveRateLimiter` (`SCRAPER_MIN_INTERVAL_MS`, default 1 s — `with_min_interval`; the scraper is shared, so this bounds all callers together); a `429` backs it off (doubling, honouring a numeric `Retry-After`) and is retried, up to `MAX_SCRAPE_ATTEMPTS` (3) requests per scrape, before surfacing as the retriable error.
`build_http_client(proxy_url)` builds the scraper's reqwest client with an optional `SCRAPER_PROXY_URL` HTTP(S) proxy applied to scraper traffic ONLY (the CDN/probe/TMDB/provider clients stay direct), and refuses a proxy that is not http(s), naming no part of it.
That refusal stops only the start that seeds the settings record (`settings::Settings::seed`); a stored proxy it refuses leaves the release search off with a warning (`Connections::new`), and a save of one is refused (`Connections::build`, `connections.md`).
`check_search_address(url)` checks a release search address for form in the same way: it must be an http(s) address with a host, and its error says "the release search address", the Settings page's name for it, and never the address, which can hold the token.
The seed does not check the address, and the Settings page shows a sentence of its own for one it refuses, so the error's text is seen in the start-up warning about a stored address (`connections.md`).
`connections::Connections` checks the address it builds the release search from, and the Settings page the address a save would store (rule 13).
Only a 40-hex explicit `infoHash` is accepted (a base32 hash is treated as missing, since every other path keys torrents by 40-hex), and `find` returns no candidates, without a request, for an IMDB id that isn't `tt<digits>`

`NumberedScraper` is the search the rest of DMM uses (`AppState::scraper`, and the engine's).
It is given an episode by TMDB's number and asks the scraper inside it for the number the search has for that episode (`Numbering::asked_as`, `numbering.md`).
At each search it reads the translation in force from `Store::numberings`, by the IMDb id searched, so a new translation applies to the next search.
A film, an episode of a show numbered alike and one the search has no counterpart of are asked for as given (`numbered_scraper_asks_for_the_searchs_episode`).
`AppState::build` makes it once, around the connections' scraper, so no caller translates (`every_search_of_the_app_is_translated`).
