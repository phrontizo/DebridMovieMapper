//! HTTP plumbing for the web UI: the browser guards, the response builders, form and cookie
//! parsing, and the rule for where a user may be sent back to.

use crate::vfs::MediaType;
use dav_server::body::Body;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Response, StatusCode};

/// The largest form body a page accepts.
pub(crate) const MAX_FORM_BYTES: usize = 64 * 1024;
/// The largest form body of setup's library step, which sends a choice for every title in the
/// library, and of the finished titles forms, which send one for every title they offer.
pub(crate) const MAX_SETUP_FORM_BYTES: usize = 2 * 1024 * 1024;

/// The pages load only their own stylesheet, script and images, fetch only from the service (a
/// title's page loads what is available for it), send forms only to the service, and refuse to be
/// framed. `frame-ancestors` does not fall back to `default-src`, and `X-Frame-Options: DENY`
/// covers browsers without CSP 2: a page on another site could otherwise overlay a framed button
/// with its own, and the click would send a same-origin POST that the cross-origin check lets
/// through.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'self'; script-src 'self'; \
     connect-src 'self'; img-src 'self'; form-action 'self'; frame-ancestors 'none'";

/// Add the headers every UI response carries: the content security policy, the refusal to be
/// framed or sniffed, a same-origin referrer, and `Cache-Control: no-store` unless the response
/// already set its own caching (the static files do).
pub(crate) fn harden(headers: &mut HeaderMap) {
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
}

/// A response built without a fallible builder, so no request path carries a panic site.
fn respond(status: StatusCode, content_type: &'static str, body: Body) -> Response<Body> {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    harden(resp.headers_mut());
    resp
}

/// An HTML page.
pub(crate) fn page(status: StatusCode, body: maud::Markup) -> Response<Body> {
    respond(
        status,
        "text/html; charset=utf-8",
        Body::from(body.into_string()),
    )
}

/// A static file the browser may keep for an hour.
pub(crate) fn asset(content_type: &'static str, text: &'static str) -> Response<Body> {
    cached_asset(content_type, text, "public, max-age=3600")
}

/// A static file that the pages link with the fingerprint of its content as `v` ([`fingerprint`]).
/// A request whose `v` is `current` may be kept for good, since a new build's content has another
/// fingerprint and its pages link another address. Any other request, with an older `v` or none,
/// gets the same content with `no-cache`, so the browser checks it again each time and an old
/// address never pins an old file.
pub(crate) fn fingerprinted_asset(
    content_type: &'static str,
    text: &'static str,
    current: &str,
    query: Option<&str>,
) -> Response<Body> {
    let asked_for_current = query
        .and_then(|q| Form::parse(q.as_bytes()).ok())
        .is_some_and(|q| q.get("v") == Some(current));
    let cache = if asked_for_current {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    cached_asset(content_type, text, cache)
}

fn cached_asset(
    content_type: &'static str,
    text: &'static str,
    cache_control: &'static str,
) -> Response<Body> {
    let mut resp = Response::new(Body::from(text));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    harden(resp.headers_mut());
    resp
}

/// A fingerprint of `text` for a static file's address: the standard library's default hash of
/// it, as 16 hex digits. The same text gives the same fingerprint in a build, and a changed text
/// another one.
pub(crate) fn fingerprint(text: &str) -> String {
    use std::hash::Hasher;
    let mut hasher = std::hash::DefaultHasher::new();
    hasher.write(text.as_bytes());
    format!("{:016x}", hasher.finish())
}

/// A 303 to `location`, so a form POST is followed by a GET. Every caller passes a constant or a
/// path that passed [`safe_back`]; anything that is no valid header value goes to the library.
pub(crate) fn redirect(location: &str) -> Response<Body> {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::SEE_OTHER;
    let location =
        HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/ui/library"));
    resp.headers_mut().insert(header::LOCATION, location);
    harden(resp.headers_mut());
    resp
}

/// Why a form body was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FormError {
    /// The body is longer than the limit.
    TooLarge,
    /// The body could not be read, is not UTF-8, or has a field that is not UTF-8 once decoded.
    Malformed,
}

/// A decoded `application/x-www-form-urlencoded` body or query string, fields in the order sent.
#[derive(Debug)]
pub(crate) struct Form(Vec<(String, String)>);

impl Form {
    /// Decode `bytes`. They must be UTF-8, and so must every name and value once its percent
    /// escapes are decoded: `form_urlencoded` turns an escape that is not UTF-8 into U+FFFD, so a
    /// field holding U+FFFD is refused.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Form, FormError> {
        std::str::from_utf8(bytes).map_err(|_| FormError::Malformed)?;
        let mut fields = Vec::new();
        for (name, value) in form_urlencoded::parse(bytes) {
            if name.contains('\u{FFFD}') || value.contains('\u{FFFD}') {
                return Err(FormError::Malformed);
            }
            fields.push((name.into_owned(), value.into_owned()));
        }
        Ok(Form(fields))
    }

    /// The first value of the field `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Every value of the field `name`, in the order sent.
    pub fn all(&self, name: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// The `media_type` ("m" or "s") and `tmdb_id` fields as a title. None when either is missing or wrong.
    pub fn title(&self) -> Option<(MediaType, u64)> {
        let media_type = match self.get("media_type")? {
            "m" => MediaType::Movie,
            "s" => MediaType::Show,
            _ => return None,
        };
        let id = self.get("tmdb_id")?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((media_type, id.parse().ok()?))
    }
}

/// The `media_type` value a form sends for `media_type`, as [`Form::title`] reads it back.
pub(crate) fn media_code(media_type: &MediaType) -> &'static str {
    match media_type {
        MediaType::Movie => "m",
        MediaType::Show => "s",
    }
}

/// A title as one form field names it: `m.<id>` for a movie, `s.<id>` for a show. Setup's library
/// table and the finished titles tables send it.
pub(crate) fn title_value(media_type: &MediaType, tmdb_id: u64) -> String {
    format!("{}.{tmdb_id}", media_code(media_type))
}

/// The title [`title_value`] names: `m.<id>` or `s.<id>`, with an id of digits. `None` for anything
/// else.
pub(crate) fn title_of_value(value: &str) -> Option<(MediaType, u64)> {
    let (code, id) = value.split_once('.')?;
    let media_type = match code {
        "m" => MediaType::Movie,
        "s" => MediaType::Show,
        _ => return None,
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((media_type, id.parse().ok()?))
}

/// The id of a title's card, and the fragment of the way back of a change made from it (finding
/// 42 of the follow-up): `card-`, the title's [`media_code`], `-` and its TMDB id, as
/// `card-m-27205`. It is made of lowercase letters, digits and hyphens and starts with a letter,
/// so it needs no escaping in an address, an attribute or a selector. This is the one place that
/// knows the shape: [`is_card_id`] takes only what it writes.
pub(crate) fn card_id(title: &(MediaType, u64)) -> String {
    format!("card-{}-{}", media_code(&title.0), title.1)
}

/// Whether `fragment` is a card's id exactly as [`card_id`] writes it: the TMDB id it ends with,
/// written back for either kind of title, gives `fragment` again. A leading zero, a sign, a third
/// kind or anything around the id does not.
pub(crate) fn is_card_id(fragment: &str) -> bool {
    let digits = fragment.len()
        - fragment
            .bytes()
            .rev()
            .take_while(u8::is_ascii_digit)
            .count();
    let Ok(id) = fragment[digits..].parse::<u64>() else {
        return false;
    };
    [MediaType::Movie, MediaType::Show]
        .into_iter()
        .any(|kind| card_id(&(kind, id)) == fragment)
}

/// `back`, a way back [`safe_back`] gave, with `fields` added to its query in place of any field
/// of theirs or of `names` it holds already: a notice that the page `back` leads to draws from its
/// address travels beside it this way. Each name and value is form-encoded, so the address is as
/// safe as `back` was.
pub(crate) fn with_fields(back: &str, names: &[&str], fields: &[(&str, &str)]) -> String {
    let (rest, fragment) = match back.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (back, None),
    };
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut kept = form_urlencoded::Serializer::new(String::new());
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        let replaced = names.contains(&name.as_ref()) || fields.iter().any(|(n, _)| *n == name);
        if !replaced {
            kept.append_pair(&name, &value);
        }
    }
    for (name, value) in fields {
        kept.append_pair(name, value);
    }
    let query = kept.finish();
    let mut to = path.to_string();
    if !query.is_empty() {
        to.push('?');
        to.push_str(&query);
    }
    if let Some(fragment) = fragment {
        to.push('#');
        to.push_str(fragment);
    }
    to
}

/// Read a request body of at most `max_bytes`. A body that declares a longer length is refused
/// before any of it is read, and one that runs past the limit is refused at the chunk that crosses
/// it, so a large body is never read to its end.
pub(crate) async fn read_body<B>(body: B, max_bytes: usize) -> Result<bytes::Bytes, FormError>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if body.size_hint().lower() > limit {
        return Err(FormError::TooLarge);
    }
    match Limited::new(body, max_bytes).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(e) if e.is::<LengthLimitError>() => Err(FormError::TooLarge),
        Err(_) => Err(FormError::Malformed),
    }
}

/// Read a form body of at most `max_bytes`, as [`read_body`] reads it.
pub(crate) async fn read_form<B>(body: B, max_bytes: usize) -> Result<Form, FormError>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    Form::parse(&read_body(body, max_bytes).await?)
}

/// The value of the cookie `name`, from the first `Cookie` header pair that names it.
pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (n, value) = pair.trim().split_once('=')?;
            (n.trim() == name).then(|| value.trim())
        })
}

/// Whether a TLS proxy in front says the browser used https (`X-Forwarded-Proto`, first hop).
pub(crate) fn behind_tls(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}

/// The scheme and host the browser used for a request, as `http://host:port`: https when a TLS
/// proxy in front says so ([`behind_tls`]), and the `Host` header as it was sent. `None` without a
/// `Host` header that is text.
pub(crate) fn request_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let scheme = if behind_tls(headers) { "https" } else { "http" };
    Some(format!("{scheme}://{host}"))
}

/// A path the user may be sent back to: it must start with "/ui/". Anything else yields `fallback`.
///
/// The path must also hold no `//`, no backslash and no colon, and only visible ASCII. A browser
/// reads `//host` and `/\host` as another site, the "/ui/" prefix rules out a scheme, and the
/// colon and character rules are a second fence around both, and keep the value a valid
/// `Location` header. A dot segment in the path, before any query (`.` or `..`, plain or with its
/// dots written `%2e`), is refused too: a browser follows it, and `/ui/../x` would lead out of the
/// UI to any path on this host.
///
/// Those rules hold for what comes before a `#`. A fragment after it is kept only when it is a
/// card's id ([`is_card_id`]), so that a change made from a card lands on it (finding 42 of the
/// follow-up); any other fragment is dropped and the rest kept.
pub(crate) fn safe_back<'a>(candidate: Option<&'a str>, fallback: &'a str) -> &'a str {
    let Some(target) = candidate else {
        return fallback;
    };
    let (path, card) = match target.split_once('#') {
        Some((path, fragment)) => (path, is_card_id(fragment)),
        None => (target, false),
    };
    if !(path.starts_with("/ui/")
        && !path.contains("//")
        && !path.contains('\\')
        && !path.contains(':')
        && path.bytes().all(|b| b.is_ascii_graphic())
        && !has_dot_segment(path))
    {
        return fallback;
    }
    if card {
        target
    } else {
        path
    }
}

/// Whether the path of `target`, up to its query or fragment, has a segment a browser takes for
/// `.` or `..`: one made only of dots and `%2e`s (in either case), one or two of them.
fn has_dot_segment(target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or_default();
    path.split('/').any(|segment| {
        let dots = segment.to_ascii_lowercase().replace("%2e", ".");
        dots == "." || dots == ".."
    })
}

// --- Browser guards --------------------------------------------------------------------------

/// Best-effort same-origin guard for the state-changing POST routes. Modern browsers attach
/// `Sec-Fetch-Site` and `Origin` to form submissions, so a cross-origin drive-by POST is
/// detectable: reject when `Sec-Fetch-Site` is `cross-site`, or when `Origin`'s host:port does not
/// match the request `Host`. A request with neither header (curl, tests, very old browsers) is
/// treated as same-origin.
pub(crate) fn is_cross_origin<B>(req: &hyper::Request<B>) -> bool {
    let headers = req.headers();
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        // Per the Fetch spec, Sec-Fetch-Site is only ever `same-origin`/`same-site`/`cross-site`/
        // `none`; `cross-site` is the drive-by case. (A `same-site` sibling-subdomain POST is still
        // caught below by the Origin↔Host mismatch, which browsers always attach to a POST.)
        if site.eq_ignore_ascii_case("cross-site") {
            return true;
        }
    }
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        // A PRESENT Origin must parse to a host[:port] that matches the Host header. An
        // unparseable/`null` Origin (sandboxed iframe, some redirect/privacy contexts — no
        // `scheme://host`) is NOT same-origin, so treat it as cross-origin rather than letting it
        // fall through as allowed. (A request with NO Origin header at all — curl/tests/old browsers
        // — is still treated as same-origin under the documented trusted-LAN model.)
        let host = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let same_origin = origin
            .split_once("://")
            .is_some_and(|(scheme, origin_host)| {
                !origin_host.is_empty()
                    && !host.is_empty()
                    // Normalise the default port for the scheme so a same-origin POST that carries the
                    // default port on one side but omits it on the other (e.g. a reverse proxy that
                    // forwards the browser's Host with an explicit `:443`) isn't falsely rejected as
                    // CSRF. Only the default port is evened out: a proxy that forwards another name,
                    // or drops a non-default port, fails the check, so it has to pass the browser's
                    // Host through.
                    && strip_default_port(scheme, origin_host)
                        .eq_ignore_ascii_case(strip_default_port(scheme, host))
            });
        if !same_origin {
            return true;
        }
    }
    false
}

/// Whether the UI answers a request whose `Host` header is `host`: an IP literal, `localhost` or a
/// `*.localhost` name, a single-label name (`mediabox`, a docker service name), a name under a
/// suffix that public DNS never delegates (`.local`, `.lan`, `.internal`, `.home.arpa`), or one of
/// `extra` (lowercase, no port). A DNS-rebinding attack needs a name the attacker controls in
/// public DNS, which none of these are. Anything malformed (bad port, unclosed bracket, characters
/// a hostname can't contain) is refused.
pub(crate) fn host_is_allowed(host: &str, extra: &[String]) -> bool {
    let Some((name, is_ip_literal)) = hostname_of(host) else {
        return false;
    };
    if is_ip_literal || name.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !name.split('.').all(label_ok) {
        return false;
    }
    if extra.contains(&name) || !name.contains('.') {
        return true;
    }
    const LOCAL_SUFFIXES: [&str; 5] = ["localhost", "local", "lan", "internal", "home.arpa"];
    LOCAL_SUFFIXES.iter().any(|suffix| {
        name.strip_suffix(suffix)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// Split a `Host` header value into its lowercase hostname (port, IPv6 brackets, an IPv6 zone id
/// and a trailing root dot removed) and whether it was a bracketed IPv6 literal. `None` when it is
/// malformed: empty, an unclosed bracket, or a port that isn't all digits.
fn hostname_of(host: &str) -> Option<(String, bool)> {
    let host = host.trim();
    let port_ok = |port: &str| port.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = host.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if !(after.is_empty() || after.strip_prefix(':').is_some_and(port_ok)) {
            return None;
        }
        // `[fe80::1%25eth0]`: the zone id is not part of the address.
        let addr = addr.split('%').next().unwrap_or(addr);
        return addr
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
            .then(|| (addr.to_string(), true));
    }
    let name = match host.split_once(':') {
        Some((name, port)) if port_ok(port) => name,
        Some(_) => return None,
        None => host,
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    (!name.is_empty()).then(|| (name.to_ascii_lowercase(), false))
}

/// Strip the DEFAULT port for `scheme` (`:80` for http, `:443` for https) from a `host[:port]`, so a
/// host with the explicit default port compares equal to the same host without it. A non-default port
/// (or a non-http(s) scheme) is left intact.
fn strip_default_port<'a>(scheme: &str, host_port: &'a str) -> &'a str {
    let default = if scheme.eq_ignore_ascii_case("http") {
        ":80"
    } else if scheme.eq_ignore_ascii_case("https") {
        ":443"
    } else {
        return host_port;
    };
    host_port.strip_suffix(default).unwrap_or(host_port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Method;

    /// A notice's fields go beside a way back, in place of any of theirs it held, and the address
    /// stays one `safe_back` takes.
    #[test]
    fn a_notices_fields_go_beside_the_way_back() {
        let names = ["did", "title", "user"];
        for (back, fields, want) in [
            (
                "/ui/watchlist",
                vec![("did", "added"), ("title", "m.1")],
                "/ui/watchlist?did=added&title=m.1",
            ),
            (
                "/ui/library?show=leaving",
                vec![("did", "added"), ("title", "m.1")],
                "/ui/library?show=leaving&did=added&title=m.1",
            ),
            (
                "/ui/search?q=star%20wars&did=removed&user=abc",
                vec![("did", "added"), ("title", "s.2")],
                "/ui/search?q=star+wars&did=added&title=s.2",
            ),
            ("/ui/users", vec![("did", "a b:c")], "/ui/users?did=a+b%3Ac"),
            // Fix round 1, N-M7: a fragment stays at the end, a field held twice goes, and so
            // does a field of `names` the new fields leave out. The fragment is a card's id,
            // the one shape of fragment `safe_back` keeps (finding 42 of the follow-up).
            (
                "/ui/library#card-m-1",
                vec![("did", "added"), ("title", "m.1")],
                "/ui/library?did=added&title=m.1#card-m-1",
            ),
            (
                "/ui/watchlist?did=added&did=removed&title=m.2&user=abc&show=x",
                vec![("did", "back"), ("title", "m.1")],
                "/ui/watchlist?show=x&did=back&title=m.1",
            ),
            ("/ui/library?did=added&title=m.1", vec![], "/ui/library"),
        ] {
            let to = with_fields(back, &names, &fields);
            assert_eq!(to, want, "{back}");
            assert_eq!(safe_back(Some(&to), "/ui/no"), to);
        }
    }

    /// A title's value reads back as the title, and nothing else does.
    #[test]
    fn a_title_value_reads_back_as_its_title() {
        assert_eq!(
            title_of_value(&title_value(&MediaType::Movie, 1)),
            Some((MediaType::Movie, 1))
        );
        assert_eq!(title_of_value("s.22"), Some((MediaType::Show, 22)));
        for value in [
            "x.1",
            "m.",
            "m.1a",
            "m-1",
            "m.+1",
            "",
            "m.99999999999999999999999",
        ] {
            assert_eq!(title_of_value(value), None, "{value}");
        }
    }

    /// The same content gives the same fingerprint, and another content another one: 16 hex
    /// digits, which go into an address as they are.
    #[test]
    fn a_fingerprint_follows_the_content() {
        let css = "body { margin: 0; }";
        // The same content built another way.
        assert_eq!(
            fingerprint(css),
            fingerprint(&["body { ", "margin: 0; }"].concat())
        );
        for other in ["body { margin: 1px; }", "body { margin: 0; } ", ""] {
            assert_ne!(fingerprint(css), fingerprint(other), "{other:?}");
        }
        assert_ne!(fingerprint(""), fingerprint(" "));
        let f = fingerprint(css);
        assert!(
            f.len() == 16 && f.bytes().all(|b| b.is_ascii_hexdigit()),
            "{f}"
        );
    }

    // ── security: CSRF same-origin guard ──────────────────────────────────────

    fn post_req(headers: &[(&str, &str)]) -> hyper::Request<()> {
        let mut b = hyper::Request::builder()
            .method(Method::POST)
            .uri("http://host.local/ui/signin");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap()
    }

    #[test]
    fn cross_origin_post_is_rejected() {
        // Sec-Fetch-Site: cross-site → cross-origin.
        let req = post_req(&[("host", "host.local"), ("sec-fetch-site", "cross-site")]);
        assert!(is_cross_origin(&req));
        // Mismatched Origin host → cross-origin.
        let req = post_req(&[("host", "host.local"), ("origin", "https://evil.example")]);
        assert!(is_cross_origin(&req));
        // A present-but-unparseable `Origin: null` (sandboxed iframe / privacy context) is NOT
        // same-origin → must be treated as cross-origin, not allowed to fall through.
        let req = post_req(&[("host", "host.local"), ("origin", "null")]);
        assert!(is_cross_origin(&req));
    }

    #[test]
    fn same_origin_and_headerless_post_allowed() {
        // Same Origin host:port as Host → same-origin.
        let req = post_req(&[("host", "host.local"), ("origin", "http://host.local")]);
        assert!(!is_cross_origin(&req));
        // Sec-Fetch-Site: same-origin → allowed.
        let req = post_req(&[("host", "host.local"), ("sec-fetch-site", "same-origin")]);
        assert!(!is_cross_origin(&req));
        // No CSRF-relevant headers (curl/tests) → allowed under the trusted-LAN model.
        let req = post_req(&[("host", "host.local")]);
        assert!(!is_cross_origin(&req));
    }

    #[test]
    fn same_origin_default_port_normalisation() {
        // A same-origin POST where one side carries the scheme's DEFAULT port and the other omits it
        // (e.g. a reverse proxy rewriting Host but not Origin) must NOT be rejected as cross-origin.
        let req = post_req(&[("host", "host.local"), ("origin", "http://host.local:80")]);
        assert!(!is_cross_origin(&req));
        let req = post_req(&[("host", "host.local:80"), ("origin", "http://host.local")]);
        assert!(!is_cross_origin(&req));
        let req = post_req(&[("host", "host.local"), ("origin", "https://host.local:443")]);
        assert!(!is_cross_origin(&req));
        // A NON-default port that genuinely differs is still cross-origin.
        let req = post_req(&[("host", "host.local"), ("origin", "http://host.local:8443")]);
        assert!(is_cross_origin(&req));
        // The http default (:80) must not be stripped from an https origin (scheme mismatch case).
        let req = post_req(&[("host", "host.local"), ("origin", "https://host.local:80")]);
        assert!(is_cross_origin(&req));
    }

    #[test]
    fn reverse_proxy_must_forward_the_browsers_host() {
        // The guard compares the browser's Origin with the Host the service receives, so a reverse
        // proxy has to pass the browser's Host through unchanged, port included (README: nginx
        // `proxy_set_header Host $http_host;`).
        let origin = "https://media.example.com";
        // nginx's default (`$proxy_host`) sends the upstream's own name: every POST is refused.
        let req = post_req(&[("host", "debridmoviemapper:8080"), ("origin", origin)]);
        assert!(is_cross_origin(&req));
        // `$host` drops a non-default port that the Origin carries: refused too.
        let req = post_req(&[
            ("host", "media.example.com"),
            ("origin", "https://media.example.com:8443"),
        ]);
        assert!(is_cross_origin(&req));
        // The browser's Host forwarded unchanged passes, with or without the default port.
        for host in ["media.example.com", "media.example.com:443"] {
            let req = post_req(&[("host", host), ("origin", origin)]);
            assert!(!is_cross_origin(&req), "Host {host} must pass");
        }
    }

    // ── security: Host allowlist (DNS-rebinding guard) ────────────────────────

    #[test]
    fn local_network_hosts_are_accepted() {
        for host in [
            "192.168.1.10:8080",
            "127.0.0.1",
            "[::1]:8080",
            "[fe80::1%25eth0]:8080",
            "localhost:8080",
            "LOCALHOST",
            "app.localhost",
            "mediabox:8080",
            "debridmoviemapper:8080",
            "host.local",
            "nas.lan",
            "box.home.arpa",
            "svc.internal:8080",
            "host.local.",
        ] {
            assert!(host_is_allowed(host, &[]), "Host {host} must be accepted");
        }
    }

    #[test]
    fn configured_extra_host_is_accepted_case_insensitively() {
        let extra = ["media.example.com".to_string()];
        for host in ["media.example.com", "Media.Example.COM:443"] {
            assert!(host_is_allowed(host, &extra), "allowlisted Host {host}");
        }
        // Another public name is still refused.
        assert!(!host_is_allowed("other.example.com", &extra));
    }

    #[test]
    fn a_rebinding_host_is_refused() {
        // DNS rebinding: an attacker page on rebind.attacker.example:8080, its name rebound to this
        // server's IP, sends Host and Origin that match, so the CSRF guard passes it. Only the Host
        // allowlist tells it apart.
        let host = "rebind.attacker.example:8080";
        let req = post_req(&[
            ("host", host),
            ("origin", "http://rebind.attacker.example:8080"),
        ]);
        assert!(!is_cross_origin(&req));
        assert!(!host_is_allowed(host, &[]));
    }

    #[test]
    fn host_allowlist_rejects_lookalikes_and_malformed_hosts() {
        for host in [
            "rebind.attacker.example",
            "localhost.attacker.example",
            "host.local.attacker.example",
            "127.0.0.1.nip.io",
            "evil.example:8080",
            "host.local:abc",
            "[::1",
            "[::1]x",
            "a b",
            "",
        ] {
            assert!(!host_is_allowed(host, &[]), "{host:?} must be refused");
        }
    }

    // ── forms, cookies and the way back ───────────────────────────────────────

    #[test]
    fn a_form_decodes_its_fields_in_order() {
        let form = Form::parse(b"name=J%C3%B6rg+K&x=1&x=2&empty=").unwrap();
        assert_eq!(form.get("name"), Some("Jörg K"));
        assert_eq!(form.get("x"), Some("1"));
        assert_eq!(form.all("x"), vec!["1", "2"]);
        assert_eq!(form.get("empty"), Some(""));
        assert_eq!(form.get("missing"), None);
        assert!(form.all("missing").is_empty());
    }

    #[test]
    fn a_form_that_is_not_utf8_is_malformed() {
        assert_eq!(
            Form::parse(&[0xff, 0xfe, b'=', 0xff]).unwrap_err(),
            FormError::Malformed
        );
        // An escape that decodes to a byte that is not UTF-8.
        assert_eq!(Form::parse(b"name=%FF").unwrap_err(), FormError::Malformed);
        assert_eq!(Form::parse(b"%FE=x").unwrap_err(), FormError::Malformed);
    }

    #[test]
    fn a_title_id_is_digits_only() {
        let title = |id: &str| {
            Form::parse(format!("media_type=m&tmdb_id={id}").as_bytes())
                .unwrap()
                .title()
        };
        assert_eq!(title("603"), Some((MediaType::Movie, 603)));
        assert_eq!(title("%2B603"), None);
        assert_eq!(title("-1"), None);
        assert_eq!(title(""), None);
        assert_eq!(title("99999999999999999999999"), None);
    }

    #[tokio::test]
    async fn a_form_body_is_read_up_to_the_limit() {
        use bytes::Bytes;
        use http_body_util::Full;
        let form = read_form(Full::new(Bytes::from_static(b"a=1")), 3)
            .await
            .unwrap();
        assert_eq!(form.get("a"), Some("1"));
        assert_eq!(
            read_form(Full::new(Bytes::from_static(b"a=12")), 3)
                .await
                .unwrap_err(),
            FormError::TooLarge
        );
    }

    #[tokio::test]
    async fn an_endless_form_body_is_refused_without_being_read_to_the_end() {
        use bytes::Bytes;
        use futures_util::StreamExt;
        use http_body_util::StreamBody;
        use hyper::body::Frame;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        // A body with no declared length that would go on for 100 MiB.
        let chunks = Arc::new(AtomicUsize::new(0));
        let counted = chunks.clone();
        let stream = futures_util::stream::iter(0..100 * 1024).map(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok::<_, std::io::Error>(Frame::data(Bytes::from_static(&[b'a'; 1024])))
        });
        let body = StreamBody::new(stream);
        assert_eq!(
            read_form(body, MAX_FORM_BYTES).await.unwrap_err(),
            FormError::TooLarge
        );
        assert_eq!(
            chunks.load(Ordering::SeqCst),
            MAX_FORM_BYTES / 1024 + 1,
            "reading stops at the chunk that crosses the limit"
        );
    }

    #[test]
    fn a_cookie_is_found_among_the_others() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; dmm_session=abc ; b=2"),
        );
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("dmm_session=later"),
        );
        assert_eq!(cookie(&headers, "dmm_session"), Some("abc"));
        assert_eq!(cookie(&headers, "b"), Some("2"));
        assert_eq!(cookie(&headers, "dmm"), None);
        assert_eq!(cookie(&HeaderMap::new(), "dmm_session"), None);
    }

    #[test]
    fn only_a_ui_path_is_a_way_back() {
        for path in [
            "/ui/library",
            "/ui/title/m/27205",
            "/ui/search?q=dune",
            // A dot in a segment that is more than a dot segment, or in the query, stays.
            "/ui/search?q=..",
            "/ui/search?q=%2F..%2Fx",
            "/ui/...x/a.b",
        ] {
            assert_eq!(safe_back(Some(path), "/ui/library"), path);
        }
        for path in [
            // Finding L-M4 of round 1: a dot segment, plain or percent-encoded, which a browser
            // follows and which could lead anywhere on this host.
            "/ui/../x",
            "/ui/./x",
            "/ui/x/..",
            "/ui/x/.",
            "/ui/%2e%2e/x",
            "/ui/%2E%2E/x",
            "/ui/.%2e/x",
            "/ui/%2e./x",
            "/ui/%2e/x",
            "/ui/../x?q=1",
            "https://evil.example",
            "//evil.example",
            "/\\evil.example",
            "/ui//evil.example",
            "/ui/\\evil.example",
            "/ui/x//y",
            "/ui",
            "/uix/",
            "/Movies/x.mkv",
            "javascript:alert(1)",
            "/ui/javascript:alert(1)",
            "/ui/a b",
            "/ui/a\r\nSet-Cookie: x=1",
            "/ui/é",
            "",
        ] {
            assert_eq!(
                safe_back(Some(path), "/ui/library"),
                "/ui/library",
                "{path:?}"
            );
        }
        assert_eq!(safe_back(None, "/ui/library"), "/ui/library");
    }

    /// Finding 42 of the follow-up: a card's id is `card-`, the title's media code and its TMDB
    /// id, of letters, digits and hyphens only, so it needs no escaping in an address, an attribute
    /// or a selector, and starts with a letter. `is_card_id` takes exactly what `card_id` writes.
    #[test]
    fn a_cards_id_has_one_shape_that_needs_no_escaping() {
        assert_eq!(card_id(&(MediaType::Movie, 27205)), "card-m-27205");
        assert_eq!(card_id(&(MediaType::Show, 1)), "card-s-1");
        for title in [
            (MediaType::Movie, 0),
            (MediaType::Movie, 1),
            (MediaType::Show, 1_396),
            (MediaType::Show, u64::MAX),
        ] {
            let id = card_id(&title);
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{id}"
            );
            assert!(id.starts_with(|c: char| c.is_ascii_lowercase()), "{id}");
            assert!(is_card_id(&id), "{id}");
        }
        for not in [
            "",
            "top",
            "card",
            "card-",
            "card-m",
            "card-m-",
            "card-x-1",
            "card-M-1",
            "Card-m-1",
            "card-m-01",
            "card-m-+1",
            "card-m--1",
            "card-m-1a",
            "card-m-1 ",
            "card-m-1#card-m-1",
            "card-m-18446744073709551616",
            "m.1",
            "card-m-1/x",
        ] {
            assert!(!is_card_id(not), "{not:?}");
        }
    }

    /// Finding 42 of the follow-up: a way back keeps a fragment only in the shape of a card's id,
    /// and drops any other, keeping the rest. The path before it is held to the same rules as
    /// before, so a fragment never lets a way out of the pages through.
    #[test]
    fn a_way_back_keeps_a_fragment_only_when_it_is_a_cards_id() {
        for back in [
            "/ui/library#card-m-27205",
            "/ui/library?show=mine#card-s-1",
            "/ui/search?q=star+wars#card-m-11",
            "/ui/watchlist#card-s-1396",
        ] {
            assert_eq!(safe_back(Some(back), "/ui/no"), back);
        }
        for (back, kept) in [
            ("/ui/library#top", "/ui/library"),
            ("/ui/library#", "/ui/library"),
            ("/ui/library?show=mine#card-m-01", "/ui/library?show=mine"),
            ("/ui/watchlist#card-m-1#card-m-1", "/ui/watchlist"),
            ("/ui/watchlist#card-x-1", "/ui/watchlist"),
            ("/ui/title/m/1#a:b", "/ui/title/m/1"),
            ("/ui/title/m/1#//evil.example", "/ui/title/m/1"),
            ("/ui/title/m/1#\\evil", "/ui/title/m/1"),
        ] {
            assert_eq!(safe_back(Some(back), "/ui/no"), kept, "{back:?}");
        }
        for back in [
            "https://evil.example#card-m-1",
            "//evil.example#card-m-1",
            "/ui/../x#card-m-1",
            "/ui/%2e%2e/x#card-m-1",
            "/ui//evil.example#card-m-1",
            "/ui/a b#card-m-1",
            "/ui/javascript:alert(1)#card-m-1",
            "#card-m-1",
            "/uix#card-m-1",
        ] {
            assert_eq!(safe_back(Some(back), "/ui/no"), "/ui/no", "{back:?}");
        }
    }

    #[test]
    fn a_redirect_carries_the_security_headers() {
        let resp = redirect("/ui/library");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()["location"], "/ui/library");
        assert_eq!(resp.headers()["cache-control"], "no-store");
        assert_eq!(resp.headers()["x-frame-options"], "DENY");
        // A location that is no header value goes to the library instead of failing.
        assert_eq!(redirect("/ui/\n").headers()["location"], "/ui/library");
    }
}
