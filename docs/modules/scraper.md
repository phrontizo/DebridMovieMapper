# `scraper.rs`

`Scraper` trait + `TorrentioScraper` — calls a Stremio-compatible addon (default: Torrentio, auto-templated from the provider token) and parses stream objects into `RawCandidate` values.
`TorrentioScraper::new` builds the base address with `build_base_url` (the `SCRAPER_ADDON_URL` override when it is not blank, with a trailing `/manifest.json` dropped, else Torrentio as `<provider>=<token>`), and `from_base_url` takes a finished one.
`search_base_url(override, provider)` gives the address the settings describe, or none with neither an override nor a provider; `connections::Connections` builds the release search from it and compares it to tell when the search must be rebuilt, since without an override it holds the token (`connections.md`).
Every request is paced by the scraper's own `AdaptiveRateLimiter` (`SCRAPER_MIN_INTERVAL_MS`, default 1 s — `with_min_interval`; the scraper is shared, so this bounds all callers together); a `429` backs it off (doubling, honouring a numeric `Retry-After`) and is retried, up to `MAX_SCRAPE_ATTEMPTS` (3) requests per scrape, before surfacing as the retriable error.
`build_http_client(proxy_url)` builds the scraper's reqwest client with an optional `SCRAPER_PROXY_URL` HTTP(S) proxy applied to scraper traffic ONLY (the CDN/probe/TMDB/provider clients stay direct); a non-http(s) proxy scheme is a hard startup error.
`check_search_address(url)` checks a release search address for form in the same way: it must be an http(s) address with a host, and its error names `SCRAPER_ADDON_URL` and never the address, which can hold the token.
`connections::Connections` checks the address it builds the release search from, and the Settings page the address a save would store (rule 13).
Only a 40-hex explicit `infoHash` is accepted (a base32 hash is treated as missing, since every other path keys torrents by 40-hex), and `find` returns no candidates, without a request, for an IMDB id that isn't `tt<digits>`
