# `test_loopback.rs`

`#[cfg(test)]` scripted loopback HTTP/1.1 server shared by the HTTP clients' tests (Jellyfin, TorBox, Real-Debrid), like `test_log`.
`serve(steps, then)` runs one `Step` per accepted connection (`Reply`, `DropAfterRead`, `HangUntilClosed`; the last waits on a read rather than a sleep, so a paused test clock can't end it), then gives every later connection `then`, or stops accepting when it is `None`.
A server that stopped accepting has freed its port, and a bind of port 0 in another test, or in another process, can be given that port and answer there.
`closed_port()` is an address nothing answers on: port 9 of loopback, which a bind of port 0 is never given.
It is a `Loopback`, so it can stand where a fixture takes a server, and it counts and records nothing.
Like the browser suite's proxy (`docs/development.md`), it assumes nothing on the machine listens on port 9.
`serve_fn(respond)` answers each request with a reply built from its text.
`serve_fn_or_hold(respond)` serves each connection in a task of its own and answers it with the reply `respond` builds, or, where it builds none, holds it unanswered until the client closes it, while the connections after it are answered; the search page's tests use it for a TMDB that answers some pages and not others.
All three count connections and record each request, head and body (`Loopback::heads` returns the heads only).
Each recorded request notifies `Loopback::arrived`, and `Loopback::requests_reach(n)` waits on it until `n` requests have arrived, so a test on a paused clock can wait for a request under `tokio::time::timeout` rather than poll a real clock.
`read_request` and `write_reply` are shared too.
`routes::spawn(routes)` is a path-routing server for the tests that point a `TmdbClient` at it (`identification`, `tasks`, `titles` and `tmdb_client`): each route matches a request path and its query parameters in any order, an unmatched request gets a 404, and `Server::requests` and `Server::hits` report what arrived.
