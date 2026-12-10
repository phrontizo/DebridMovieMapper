//! A scripted loopback HTTP/1.1 server for the HTTP clients' tests, shared by every module's tests
//! (as [`crate::test_log`] is). [`serve`] runs one [`Step`] per accepted connection: answer the
//! request, close the connection before or after reading it, or hold it open without answering.
//! [`serve_fn`] answers every request with a reply built from its text, and [`serve_fn_or_hold`]
//! answers each in a task of its own or holds it unanswered. All three count the connections
//! they accept, record each request they read, and wake a test waiting for it
//! ([`Loopback::requests_reach`]). Every reply carries `Connection: close`, so each
//! request the client sends arrives on a connection of its own and takes the next step.
//! [`closed_port`] stands for a server nothing listens for.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One HTTP reply. Its status line carries the status's canonical reason phrase.
#[derive(Debug, Clone)]
pub(crate) struct Reply {
    pub status: u16,
    /// Written before the `Content-Length` and `Connection: close` every reply carries.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Reply {
    /// `status` with a JSON `body` (`Content-Type: application/json`).
    pub(crate) fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into(),
        }
    }

    pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// What [`serve`] does with one accepted connection.
#[derive(Debug, Clone)]
pub(crate) enum Step {
    /// Read the request, then answer it.
    Reply(Reply),
    /// Read the request, then close the connection without answering it.
    DropAfterRead,
    /// Read the request, then never answer: hold the connection until the client closes it (its
    /// request timeout). The server waits on a read, not a sleep, so a paused test clock can't end
    /// the hang early; it serves the next connection only once this one is closed.
    HangUntilClosed,
}

impl Step {
    /// A bare `status`: an empty body and no `Content-Type`.
    pub(crate) fn status(status: u16) -> Self {
        Step::Reply(Reply {
            status,
            headers: Vec::new(),
            body: String::new(),
        })
    }

    /// `status` with a JSON `body` ([`Reply::json`]).
    pub(crate) fn json(status: u16, body: impl Into<String>) -> Self {
        Step::Reply(Reply::json(status, body))
    }
}

/// A server started by [`serve`] or [`serve_fn`], or the one [`closed_port`] stands for.
pub(crate) struct Loopback {
    /// `http://<addr>`, with no trailing slash.
    pub base: String,
    /// Connections accepted so far.
    pub connections: Arc<AtomicUsize>,
    /// Each request read so far (head and body), in arrival order.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// Notified each time a request is added to `requests` ([`Loopback::requests_reach`]).
    pub arrived: Arc<tokio::sync::Notify>,
}

impl Loopback {
    /// Wait until `n` requests have been read, woken by each one that arrives rather than by a
    /// clock, so a test on a paused clock can bound the wait with `tokio::time::timeout`.
    pub(crate) async fn requests_reach(&self, n: usize) {
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            // Registered before the count is read, so a request that lands in between wakes it.
            arrived.as_mut().enable();
            if self.requests.lock().unwrap().len() >= n {
                return;
            }
            arrived.await;
        }
    }

    /// The head (request line and headers) of each request read so far.
    pub(crate) fn heads(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|req| req.split("\r\n\r\n").next().unwrap_or_default().to_string())
            .collect()
    }
}

async fn bind() -> (TcpListener, Loopback) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Loopback {
        base: format!("http://{addr}"),
        connections: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(Mutex::new(Vec::new())),
        arrived: Arc::new(tokio::sync::Notify::new()),
    };
    (listener, server)
}

/// Serve `steps` to successive connections, one step per connection, in order. Once they are used
/// up, every later connection gets `then`; with `None` the server stops accepting and frees its
/// port, so a later connect is refused until a bind of port 0 elsewhere is given that port.
/// [`closed_port`] is an address no server can be given.
pub(crate) async fn serve(steps: Vec<Step>, then: Option<Step>) -> Loopback {
    let (listener, server) = bind().await;
    let (count, log) = (server.connections.clone(), server.requests.clone());
    let arrived = server.arrived.clone();
    tokio::spawn(async move {
        for step in steps.into_iter().chain(then.into_iter().cycle()) {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let req = read_request(&mut sock).await;
            log.lock().unwrap().push(req);
            arrived.notify_waiters();
            match step {
                Step::Reply(reply) => write_reply(&mut sock, &reply).await,
                Step::HangUntilClosed => {
                    let mut sink = [0u8; 1024];
                    while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
                }
                Step::DropAfterRead => {}
            }
        }
    });
    server
}

/// Answer every connection with the reply `respond` builds from its request (head and body).
pub(crate) async fn serve_fn(respond: impl Fn(&str) -> Reply + Send + 'static) -> Loopback {
    let (listener, server) = bind().await;
    let (count, log) = (server.connections.clone(), server.requests.clone());
    let arrived = server.arrived.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let req = read_request(&mut sock).await;
            let reply = respond(&req);
            log.lock().unwrap().push(req);
            arrived.notify_waiters();
            write_reply(&mut sock, &reply).await;
        }
    });
    server
}

/// Answer every connection in a task of its own with the reply `respond` builds from its request,
/// or, where it builds none, never: that connection is held until the client closes it, as
/// [`Step::HangUntilClosed`] holds one, while the connections after it are answered.
pub(crate) async fn serve_fn_or_hold(
    respond: impl Fn(&str) -> Option<Reply> + Send + Sync + 'static,
) -> Loopback {
    let (listener, server) = bind().await;
    let (count, log) = (server.connections.clone(), server.requests.clone());
    let arrived = server.arrived.clone();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let (log, arrived, respond) = (log.clone(), arrived.clone(), respond.clone());
            tokio::spawn(async move {
                let req = read_request(&mut sock).await;
                let reply = respond(&req);
                log.lock().unwrap().push(req);
                arrived.notify_waiters();
                match reply {
                    Some(reply) => write_reply(&mut sock, &reply).await,
                    None => {
                        let mut sink = [0u8; 1024];
                        while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
                    }
                }
            });
        }
    });
    server
}

/// A server nothing listens for: loopback's port 9, where every connection is refused. A bind of
/// port 0 is only ever given a port from the ephemeral range, so no server a test starts can be
/// given this one and answer there, as one can be given the port of a server that has stopped. It
/// counts and records nothing, since no connection reaches it.
pub(crate) fn closed_port() -> Loopback {
    Loopback {
        base: "http://127.0.0.1:9".to_string(),
        connections: Arc::default(),
        requests: Arc::default(),
        arrived: Arc::default(),
    }
}

/// Read one request from `sock`: its head and as much body as its `Content-Length` declares (an
/// unread body would make the close reset the connection under the client). Returns what arrived
/// before an EOF or a read error, if one comes first.
pub(crate) async fn read_request(sock: &mut TcpStream) -> String {
    let mut req = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sock.read(&mut buf).await.unwrap_or(0);
        req.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&req);
        let complete = text.split_once("\r\n\r\n").is_some_and(|(head, rest)| {
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            rest.len() >= len
        });
        if n == 0 || complete {
            return text.into_owned();
        }
    }
}

/// Write `reply` with `Connection: close`, then flush.
pub(crate) async fn write_reply(sock: &mut TcpStream, reply: &Reply) {
    let reason = reqwest::StatusCode::from_u16(reply.status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("STATUS");
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        reply.body.len()
    ));
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(reply.body.as_bytes()).await;
    let _ = sock.flush().await;
}

/// A path-routing loopback HTTP/1.1 server for the tests that point a `TmdbClient` at it. Each
/// route matches a request path plus its query parameters (order-insensitive) and may be hit any
/// number of times; an unmatched request gets a `404` so a test that issues an unexpected request
/// fails loudly. Every request target is logged in arrival order.
pub(crate) mod routes {
    use super as test_loopback;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone)]
    pub(crate) struct Reply {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Reply {
        /// A `200` JSON body.
        pub(crate) fn json(body: &str) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: body.to_string(),
            }
        }

        /// A bare status (empty body), e.g. a `503`.
        pub(crate) fn status(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: String::new(),
            }
        }

        pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }
    }

    struct Route {
        path: String,
        query: Vec<(String, String)>,
        reply: Reply,
    }

    /// Split a request target into its path and its (sorted) query pairs.
    fn split_target(target: &str) -> (String, Vec<(String, String)>) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut pairs: Vec<(String, String)> = query
            .split('&')
            .filter(|kv| !kv.is_empty())
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (k.to_string(), v.to_string())
            })
            .collect();
        pairs.sort();
        (path.to_string(), pairs)
    }

    pub(crate) struct Server {
        pub base_url: String,
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        /// Every request target received so far, in arrival order.
        pub(crate) fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }

        /// How many requests hit `path` (any query).
        pub(crate) fn hits(&self, path: &str) -> usize {
            self.requests()
                .iter()
                .filter(|t| t.split('?').next() == Some(path))
                .count()
        }
    }

    /// Spawn the router. `routes` = `(request target incl. query, reply)`.
    pub(crate) async fn spawn(routes: Vec<(&str, Reply)>) -> Server {
        let routes: Arc<Vec<Route>> = Arc::new(
            routes
                .into_iter()
                .map(|(target, reply)| {
                    let (path, query) = split_target(target);
                    Route { path, query, reply }
                })
                .collect(),
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let routes = routes.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let req = test_loopback::read_request(&mut sock).await;
                    if !req.contains("\r\n\r\n") {
                        return; // closed before a whole request head arrived
                    }
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    log.lock().unwrap().push(target.clone());
                    let (path, query) = split_target(&target);
                    let reply = routes
                        .iter()
                        .find(|r| r.path == path && r.query == query)
                        .map(|r| r.reply.clone())
                        .unwrap_or_else(|| Reply::status(404));
                    let mut out = test_loopback::Reply::json(reply.status, reply.body);
                    for (k, v) in &reply.headers {
                        out = out.header(k, v);
                    }
                    test_loopback::write_reply(&mut sock, &out).await;
                });
            }
        });
        Server {
            base_url: format!("http://{addr}"),
            requests,
        }
    }
}
