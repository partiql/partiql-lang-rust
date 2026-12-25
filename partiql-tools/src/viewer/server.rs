//! The HTTP server of the graph page: a small HTTP/1.1 subset over `std::net`.
//!
//! It serves this computer only, and it only reads:
//!
//! - It listens on 127.0.0.1, on a port the system picks. Nothing sets another address.
//! - The `Host` header must be exactly that address and port, so a web page that points its own
//!   name at 127.0.0.1 (DNS rebinding) gets nothing.
//! - Every path starts with a random token, new for each run, so other users of the computer and
//!   other web pages cannot read the data. A wrong token and a wrong path get the same answer. No
//!   answer has a CORS header.
//! - `GET` is the only method, and no path takes a query or changes anything.
//! - The page may run only its own script (a nonce in `Content-Security-Policy`).
//! - A request's size, headers and time are bounded, and so is the number of connections. Each
//!   connection has its own thread, so a client that stops reading holds up only itself.
//!   When all are taken, the oldest one that has not shown the token yet makes room for the next.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use rustls::crypto::aws_lc_rs;

/// The page: one file with its style and script.
const PAGE: &str = include_str!("page.html");
/// What [`PAGE`] has where the nonce goes.
const NONCE_MARK: &str = "{{nonce}}";

const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
/// How long a client may take to send its whole request.
const REQUEST_TIME: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 2000 });
/// How long one write to a client may take.
const WRITE_TIME: Duration = Duration::from_secs(5);
/// The most connections at once. A page holds one, and opens another when a node is clicked.
const MAX_CONNECTIONS: usize = 16;
/// How often an event stream sends a comment, so that one whose page is gone ends.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// How long to wait after `accept` fails, as when the process has no free file descriptor.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);
/// How long [`Server::stop`] waits for its own connection.
const STOP_TIME: Duration = Duration::from_secs(1);
/// 128 bits.
const SECRET_BYTES: usize = 16;

const HTML: &str = "text/html; charset=utf-8";
const JSON: &str = "application/json";
const EVENTS: &str = "text/event-stream";
const TEXT: &str = "text/plain; charset=utf-8";
/// The policy of every answer but the page: nothing in it runs or loads.
const NOTHING: &str = "default-src 'none'; frame-ancestors 'none'";

/// What answers the page's question about one element.
pub(super) trait Elements: Send + Sync {
    /// The JSON for the query string `query`, or `None` for one that asks for nothing.
    fn answer(&self, query: &str) -> Option<String>;
}

struct Shown {
    /// Counts what was published, so that a stream knows what it has sent.
    number: u64,
    event: Arc<str>,
    elements: Option<Arc<dyn Elements>>,
}

struct Shared {
    host: String,
    token: String,
    stop: AtomicBool,
    connections: Mutex<Connections>,
    /// The pages that are open.
    pages: AtomicUsize,
    shown: Mutex<Shown>,
    changed: Condvar,
}

impl Shared {
    fn shown(&self) -> MutexGuard<'_, Shown> {
        // A panic while it was locked leaves whole values behind
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn connections(&self) -> MutexGuard<'_, Connections> {
        let connections = self.connections.lock();
        connections.unwrap_or_else(PoisonError::into_inner)
    }
}

/// A running server. It stops when it is dropped.
pub(super) struct Server {
    address: SocketAddr,
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
}

/// A handle that gives the server something new to show.
#[derive(Clone)]
pub(super) struct Publisher(Arc<Shared>);

/// A random secret, in hexadecimal.
pub(super) fn secret() -> Result<String, String> {
    let mut bytes = [0u8; SECRET_BYTES];
    aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| "the system gave no random bytes".to_string())?;
    Ok(bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    }))
}

impl Server {
    /// Starts the server, which shows `event` (one line of JSON) until something is published.
    pub(super) fn start(event: String) -> Result<Server, String> {
        let failed = |e: std::io::Error| format!("the page could not start: {e}");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(failed)?;
        let address = listener.local_addr().map_err(failed)?;
        let shared = Arc::new(Shared {
            host: address.to_string(),
            token: secret()?,
            stop: AtomicBool::new(false),
            connections: Mutex::default(),
            pages: AtomicUsize::new(0),
            shown: Mutex::new(Shown {
                number: 1,
                event: event.into(),
                elements: None,
            }),
            changed: Condvar::new(),
        });
        let accepting = Arc::clone(&shared);
        let thread = Builder::new()
            .name("graph-page".to_string())
            .spawn(move || accept(&listener, &accepting))
            .map_err(failed)?;
        Ok(Server {
            address,
            shared,
            listener: Some(thread),
        })
    }

    pub(super) fn url(&self) -> String {
        format!("http://{}/{}/", self.shared.host, self.shared.token)
    }

    pub(super) fn publisher(&self) -> Publisher {
        Publisher(Arc::clone(&self.shared))
    }

    /// Whether a page is open.
    pub(super) fn is_open(&self) -> bool {
        self.shared.pages.load(Ordering::Relaxed) > 0
    }
}

impl Publisher {
    /// Shows `event`, one line of JSON, in every page. `elements` answers for its nodes and edges.
    pub(super) fn publish(&self, event: String, elements: Option<Arc<dyn Elements>>) {
        let mut shown = self.0.shown();
        shown.number += 1;
        shown.event = event.into();
        shown.elements = elements;
        drop(shown);
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
impl Publisher {
    pub(super) fn shown(&self) -> String {
        self.0.shown().event.to_string()
    }
}

impl Drop for Server {
    /// Closes the port and every connection. A thread that is writing ends within [`WRITE_TIME`].
    fn drop(&mut self) {
        {
            // Under the lock, so that no stream misses it between its check and its wait
            let _shown = self.shared.shown();
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        self.shared.changed.notify_all();
        // `accept` has no time limit, so a connection wakes it
        let woken = TcpStream::connect_timeout(&self.address, STOP_TIME);
        if let (Ok(_), Some(listener)) = (woken, self.listener.take()) {
            let _ = listener.join();
        }
    }
}

/// Counts in `Shared::pages` while it lives.
struct OpenPage<'s>(&'s Shared);

impl<'s> OpenPage<'s> {
    fn new(shared: &'s Shared) -> Self {
        shared.pages.fetch_add(1, Ordering::Relaxed);
        OpenPage(shared)
    }
}

impl Drop for OpenPage<'_> {
    fn drop(&mut self) {
        self.0.pages.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The open connections by number, at most [`MAX_CONNECTIONS`]. One whose request has not shown the
/// token yet has its stream here, so that it can be closed for a new one.
#[derive(Default)]
struct Connections {
    last: u64,
    open: BTreeMap<u64, Option<TcpStream>>,
}

/// One of the open connections, taken off them when it is dropped.
struct Slot {
    shared: Arc<Shared>,
    number: u64,
}

impl Slot {
    /// A place for `stream`. When there is none left, the oldest connection without the token makes
    /// room, so idle clients that do not know it cannot keep the page from the user.
    fn take(shared: &Arc<Shared>, stream: &TcpStream) -> Option<Slot> {
        let stream = stream.try_clone().ok()?;
        let mut connections = shared.connections();
        if connections.open.len() >= MAX_CONNECTIONS {
            let mut open = connections.open.iter();
            let oldest = open.find_map(|(number, waiting)| waiting.is_some().then_some(*number))?;
            if let Some(Some(waiting)) = connections.open.remove(&oldest) {
                let _ = waiting.shutdown(Shutdown::Both);
            }
        }
        connections.last += 1;
        let number = connections.last;
        connections.open.insert(number, Some(stream));
        drop(connections);
        let shared = Arc::clone(shared);
        Some(Slot { shared, number })
    }

    /// Keeps the connection, which has shown the token. False when it was closed for another.
    fn keep(&self) -> bool {
        let mut connections = self.shared.connections();
        let waiting = connections.open.get_mut(&self.number);
        waiting.map(|waiting| *waiting = None).is_some()
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.shared.connections().open.remove(&self.number);
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(stream) = stream else {
            std::thread::sleep(ACCEPT_RETRY);
            continue;
        };
        // Past the limit the connection closes with no answer, which costs no thread
        if let Some(slot) = Slot::take(shared, &stream) {
            let _ = Builder::new()
                .name("graph-page-client".to_string())
                .spawn(move || serve(stream, &slot));
        }
    }
}

/// A status line's code and reason.
type Status = (u16, &'static str);

const OK: Status = (200, "OK");
const BAD_REQUEST: Status = (400, "Bad Request");
const FORBIDDEN: Status = (403, "Forbidden");
const NOT_FOUND: Status = (404, "Not Found");
const NOT_ALLOWED: Status = (405, "Method Not Allowed");
const TIMED_OUT: Status = (408, "Request Timeout");
const TOO_LARGE: Status = (431, "Request Header Fields Too Large");
const UNAVAILABLE: Status = (503, "Service Unavailable");

/// Answers one request, then closes the connection.
fn serve(mut stream: TcpStream, slot: &Slot) {
    let shared = &*slot.shared;
    if stream.set_write_timeout(Some(WRITE_TIME)).is_err() {
        return;
    }
    let refuse = |stream: &mut TcpStream, status: Status| {
        let _ = answer(stream, status, TEXT, NOTHING, status.1.as_bytes());
    };
    let request = match read_request(&mut stream) {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(status) => return refuse(&mut stream, status),
    };
    let target = match target(&request, &shared.host) {
        Ok(target) => target,
        Err(status) => return refuse(&mut stream, status),
    };
    let Some(path) = after_token(target, &shared.token) else {
        return refuse(&mut stream, NOT_FOUND);
    };
    if !slot.keep() {
        return;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let _ = match path {
        "" => match secret() {
            Ok(nonce) => {
                let policy = format!(
                    "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
                     img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; \
                     frame-ancestors 'none'"
                );
                let page = PAGE.replace(NONCE_MARK, &nonce);
                answer(&mut stream, OK, HTML, &policy, page.as_bytes())
            }
            Err(_) => answer(&mut stream, UNAVAILABLE, TEXT, NOTHING, b"No random bytes"),
        },
        "events" => events(&mut stream, shared),
        "element" => {
            let elements = shared.shown().elements.clone();
            match elements.and_then(|elements| elements.answer(query)) {
                Some(json) => answer(&mut stream, OK, JSON, NOTHING, json.as_bytes()),
                None => return refuse(&mut stream, NOT_FOUND),
            }
        }
        _ => return refuse(&mut stream, NOT_FOUND),
    };
}

/// The bytes of a request up to its blank line, or `None` when the client goes away.
fn read_request(stream: &mut TcpStream) -> Result<Option<String>, Status> {
    let deadline = Instant::now() + REQUEST_TIME;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return Err(TIMED_OUT);
        }
        let read = match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(read) => read,
            Err(e) => match e.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock | ErrorKind::TimedOut => return Err(TIMED_OUT),
                _ => return Ok(None),
            },
        };
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            if end > MAX_REQUEST_BYTES {
                return Err(TOO_LARGE);
            }
            bytes.truncate(end);
            return String::from_utf8(bytes).map(Some).map_err(|_| BAD_REQUEST);
        }
        if bytes.len() > MAX_REQUEST_BYTES {
            return Err(TOO_LARGE);
        }
    }
}

/// The target of `request`, if it is a `GET` with no body to exactly `host`.
fn target<'r>(request: &'r str, host: &str) -> Result<&'r str, Status> {
    let mut lines = request.split("\r\n");
    let mut words = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some("HTTP/1.1"), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(BAD_REQUEST);
    };
    let mut hosts = 0;
    for (i, line) in lines.enumerate() {
        if i == MAX_HEADERS {
            return Err(TOO_LARGE);
        }
        let (name, value) = line.split_once(':').ok_or(BAD_REQUEST)?;
        let value = value.trim_matches([' ', '\t']);
        if name.is_empty() || name.contains([' ', '\t']) {
            return Err(BAD_REQUEST);
        }
        if name.eq_ignore_ascii_case("host") {
            hosts += 1;
            if value != host {
                return Err(FORBIDDEN);
            }
        }
        let has_body = name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("content-length") && value != "0";
        if has_body {
            return Err(BAD_REQUEST);
        }
    }
    match (hosts, method) {
        (1, "GET") => Ok(target),
        (1, _) => Err(NOT_ALLOWED),
        _ => Err(BAD_REQUEST),
    }
}

/// What follows `/TOKEN/` in `target`. The time it takes does not depend on how much of the token
/// is right.
fn after_token<'t>(target: &'t str, token: &str) -> Option<&'t str> {
    let (given, rest) = target.strip_prefix('/')?.split_once('/')?;
    let differs = given
        .bytes()
        .zip(token.bytes())
        .fold(0, |differs, (a, b)| differs | (a ^ b));
    (given.len() == token.len() && differs == 0).then_some(rest)
}

fn head(status: Status, kind: &str, policy: &str) -> String {
    let (code, reason) = status;
    format!(
        "HTTP/1.1 {code} {reason}\r\n\
         Content-Type: {kind}\r\n\
         Content-Security-Policy: {policy}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n"
    )
}

fn answer(
    stream: &mut TcpStream,
    status: Status,
    kind: &str,
    policy: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = head(status, kind, policy);
    let length = body.len();
    stream.write_all(format!("{head}Content-Length: {length}\r\n\r\n").as_bytes())?;
    stream.write_all(body)
}

/// Sends what is shown, and again each time it changes, until the client goes or the server stops.
fn events(stream: &mut TcpStream, shared: &Shared) -> std::io::Result<()> {
    stream.write_all(format!("{}\r\nretry: 1000\n\n", head(OK, EVENTS, NOTHING)).as_bytes())?;
    let _page = OpenPage::new(shared);
    let mut sent = 0;
    loop {
        let event = {
            let waiting =
                |shown: &mut Shown| shown.number == sent && !shared.stop.load(Ordering::Relaxed);
            let shown = shared
                .changed
                .wait_timeout_while(shared.shown(), HEARTBEAT, waiting)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if shared.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            (shown.number != sent).then(|| {
                sent = shown.number;
                Arc::clone(&shown.event)
            })
        };
        match event {
            Some(event) => {
                stream.write_all(b"data: ")?;
                stream.write_all(event.as_bytes())?;
                stream.write_all(b"\n\n")?;
            }
            None => stream.write_all(b": still here\n\n")?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    /// Longer than any step of a test takes, so that a hang fails.
    const PATIENCE: Duration = Duration::from_secs(20);

    struct Echo;

    impl Elements for Echo {
        fn answer(&self, query: &str) -> Option<String> {
            (query == "n=1").then(|| "{\"id\":\"one\"}".to_string())
        }
    }

    fn start() -> Server {
        let server = Server::start("{\"first\":1}".to_string()).unwrap();
        let shown = "{\"second\":2}".to_string();
        server.publisher().publish(shown, Some(Arc::new(Echo)));
        server
    }

    fn connect(server: &Server) -> TcpStream {
        let stream = TcpStream::connect(server.address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream
    }

    /// Sends `request` and gives all of the answer.
    fn send(server: &Server, request: &str) -> String {
        let mut stream = connect(server);
        // A server that refuses a request before its end may reset the connection
        let _ = stream.write_all(request.as_bytes());
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        String::from_utf8(answer).unwrap()
    }

    fn get(server: &Server, path: &str) -> String {
        let host = &server.shared.host;
        send(
            server,
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        )
    }

    fn page(server: &Server, path: &str) -> String {
        get(server, &format!("/{}/{path}", server.shared.token))
    }

    fn status(answer: &str) -> &str {
        answer.split(' ').nth(1).unwrap_or("none")
    }

    fn header<'a>(answer: &'a str, name: &str) -> &'a str {
        let line = answer
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(": "));
        line.unwrap_or_else(|| panic!("no {name}: {answer}"))
    }

    #[test]
    fn listens_on_this_computer_only() {
        let server = start();
        assert_eq!(server.address.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(server.address.port(), 0);
        let other = start();
        assert_ne!(server.shared.token, other.shared.token);
        assert_eq!(server.shared.token.len(), 2 * SECRET_BYTES);
        let url = format!("http://127.0.0.1:{}/", server.address.port());
        assert!(server.url().starts_with(&url), "{}", server.url());
    }

    /// Each answer, whatever its status, has the headers that keep the data in the page.
    #[test]
    fn every_answer_has_the_protecting_headers() {
        let server = start();
        for answer in [
            page(&server, ""),
            page(&server, "element?n=1"),
            page(&server, "nothing"),
            get(&server, "/"),
            send(&server, "nonsense\r\n\r\n"),
        ] {
            for (name, value) in [
                ("X-Content-Type-Options", "nosniff"),
                ("X-Frame-Options", "DENY"),
                ("Referrer-Policy", "no-referrer"),
                ("Cross-Origin-Resource-Policy", "same-origin"),
                ("Cache-Control", "no-store"),
                ("Connection", "close"),
            ] {
                assert_eq!(header(&answer, name), value, "{answer}");
            }
            let policy = header(&answer, "Content-Security-Policy");
            assert!(policy.starts_with("default-src 'none'"), "{policy}");
            assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
            assert!(!policy.contains("unsafe"), "{policy}");
            assert!(!answer.contains("Access-Control"), "{answer}");
        }
    }

    /// The page's own script runs by a nonce that no two answers share.
    #[test]
    fn the_page_has_a_new_nonce_each_time() {
        let server = start();
        let nonce = |answer: &str| {
            let policy = header(answer, "Content-Security-Policy");
            let nonce = policy.split("script-src 'nonce-").nth(1).unwrap();
            let nonce = nonce.split('\'').next().unwrap().to_string();
            assert_eq!(answer.matches(&format!("nonce=\"{nonce}\"")).count(), 2);
            assert!(!answer.contains(NONCE_MARK));
            nonce
        };
        let (first, second) = (page(&server, ""), page(&server, ""));
        assert_eq!((status(&first), status(&second)), ("200", "200"));
        assert_eq!(header(&first, "Content-Type"), HTML);
        assert_ne!(nonce(&first), nonce(&second));
    }

    /// The page puts no text into markup, loads nothing, and has no code outside its script.
    #[test]
    fn the_page_is_self_contained() {
        for word in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "Function(",
            "DOMParser",
            "createContextualFragment",
            "@import",
            "url(http",
            "src=",
            " style=",
            " onclick=",
            " onerror=",
            "https://",
            "localStorage",
            "document.cookie",
        ] {
            assert!(!PAGE.contains(word), "{word}");
        }
        // The one address is the name of the SVG namespace
        assert_eq!(PAGE.matches("http://").count(), 1);
        assert!(PAGE.contains("'http://www.w3.org/2000/svg'"));
        assert_eq!(PAGE.matches("<script").count(), 1);
        assert_eq!(PAGE.matches("<style").count(), 1);
        assert_eq!(PAGE.matches(NONCE_MARK).count(), 2);
    }

    /// Only the exact address is a good `Host`, so a name that a web page points at this
    /// computer is not one.
    #[test]
    fn another_host_is_refused() {
        let server = start();
        let port = server.address.port();
        let path = format!("/{}/", server.shared.token);
        for (hosts, expected) in [
            (format!("Host: 127.0.0.1:{port}\r\n"), "200"),
            (format!("hOsT:127.0.0.1:{port} \r\n"), "200"),
            (format!("Host: localhost:{port}\r\n"), "403"),
            (format!("Host: evil.example:{port}\r\n"), "403"),
            (format!("Host: 127.0.0.1.evil.example:{port}\r\n"), "403"),
            ("Host: 127.0.0.1\r\n".to_string(), "403"),
            ("Host: 127.0.0.1:1\r\n".to_string(), "403"),
            (format!("Host: [::1]:{port}\r\n"), "403"),
            ("Host:\r\n".to_string(), "403"),
            (String::new(), "400"),
            (format!("X-Forwarded-Host: 127.0.0.1:{port}\r\n"), "400"),
            (
                format!("Host: 127.0.0.1:{port}\r\nHost: evil.example\r\n"),
                "403",
            ),
            (
                format!("Host: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\n"),
                "400",
            ),
        ] {
            let answer = send(&server, &format!("GET {path} HTTP/1.1\r\n{hosts}\r\n"));
            assert_eq!(status(&answer), expected, "{hosts}");
        }
    }

    /// Without the token there is nothing, and the answer does not say what was wrong.
    #[test]
    fn every_path_needs_the_token() {
        let server = start();
        let token = &server.shared.token;
        let unknown = page(&server, "nothing");
        assert_eq!(status(&unknown), "404");
        let (upper, short) = (token.to_uppercase(), &token[1..]);
        for path in [
            "/".to_string(),
            "/events".to_string(),
            "/element?n=1".to_string(),
            "//".to_string(),
            "//events".to_string(),
            format!("/{token}"),
            format!("/?{token}/"),
            format!("/{short}/"),
            format!("/{token}0/"),
            format!("/{upper}/x"),
            format!("/{}/", "0".repeat(token.len())),
            format!("/x/{token}/"),
            format!("http://{}/{token}/", server.shared.host),
        ] {
            assert_eq!(get(&server, &path), unknown, "{path}");
        }
        assert_eq!(status(&page(&server, "element?n=1")), "200");
        assert_eq!(get(&server, &format!("/{token}/element?n=2")), unknown);
    }

    #[test]
    fn only_get_is_answered() {
        let server = start();
        let (host, token) = (&server.shared.host, &server.shared.token);
        for method in ["POST", "PUT", "DELETE", "OPTIONS", "HEAD", "PATCH", "get"] {
            let request = format!("{method} /{token}/ HTTP/1.1\r\nHost: {host}\r\n\r\n");
            assert_eq!(status(&send(&server, &request)), "405", "{method}");
        }
        for (request, expected) in [
            (
                format!("GET /{token}/ HTTP/1.1\r\nHost: {host}\r\nContent-Length: 3\r\n\r\nabc"),
                "400",
            ),
            (
                format!(
                    "GET /{token}/ HTTP/1.1\r\nHost: {host}\r\nTransfer-Encoding: chunked\r\n\r\n"
                ),
                "400",
            ),
            (
                format!("GET /{token}/ HTTP/1.0\r\nHost: {host}\r\n\r\n"),
                "400",
            ),
            (format!("GET /{token}/\r\nHost: {host}\r\n\r\n"), "400"),
            (
                format!("GET /{token}/ HTTP/1.1\r\nHost : {host}\r\n\r\n"),
                "400",
            ),
            (
                format!("GET /{token}/ HTTP/1.1\r\nHost: {host}\r\nno colon\r\n\r\n"),
                "400",
            ),
        ] {
            assert_eq!(status(&send(&server, &request)), expected, "{request}");
        }
    }

    #[test]
    fn a_large_request_is_refused() {
        let server = start();
        let (host, token) = (&server.shared.host, &server.shared.token);
        let start = format!("GET /{token}/ HTTP/1.1\r\nHost: {host}\r\n");
        let with = |headers: &str| send(&server, &format!("{start}{headers}\r\n"));
        assert_eq!(status(&with(&"A: b\r\n".repeat(MAX_HEADERS - 1))), "200");
        assert_eq!(status(&with(&"A: b\r\n".repeat(MAX_HEADERS))), "431");
        let long = |bytes: usize| format!("A: {}\r\n", "b".repeat(bytes));
        assert_eq!(status(&with(&long(MAX_REQUEST_BYTES - 200))), "200");
        assert_ne!(status(&with(&long(MAX_REQUEST_BYTES))), "200");
        // One that never ends
        assert_ne!(status(&with(&long(50 * MAX_REQUEST_BYTES))), "200");
    }

    /// A client that sends nothing, or a byte at a time, is cut off, and the others are served.
    #[test]
    fn a_slow_client_is_cut_off() {
        let server = start();
        let begin = Instant::now();
        let mut silent = connect(&server);
        let mut slow = connect(&server);
        assert_eq!(status(&page(&server, "")), "200");
        for _ in 0..200 {
            if slow.write_all(b"G").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut answer = String::new();
        let _ = silent.read_to_string(&mut answer);
        assert_eq!(status(&answer), "408");
        assert!(begin.elapsed() < PATIENCE);
    }

    /// Past the limit a connection closes with no answer. The limit counts open ones only.
    #[test]
    fn connections_are_bounded() {
        let server = start();
        let mut pages: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| stream_events(&server))
            .collect();
        assert!(server.is_open());
        assert_eq!(page(&server, ""), "");
        pages.pop();
        // The server finds out that a page is gone when it writes to it
        let begin = Instant::now();
        while status(&page(&server, "")) != "200" {
            server.publisher().publish("{}".to_string(), None);
            assert!(begin.elapsed() < PATIENCE);
        }
    }

    /// Clients without the token that take every connection do not keep the page from the user.
    #[test]
    fn idle_connections_make_room() {
        let server = start();
        let mut events = stream_events(&server);
        let idle: Vec<_> = (0..3 * MAX_CONNECTIONS).map(|_| connect(&server)).collect();
        let begin = Instant::now();
        assert_eq!(status(&page(&server, "")), "200");
        assert!(begin.elapsed() < REQUEST_TIME, "it did not wait for them");
        assert!(server.shared.connections().open.len() <= MAX_CONNECTIONS);
        let mut oldest = idle.into_iter().next().unwrap();
        assert_eq!(
            oldest.read(&mut [0]).unwrap_or(0),
            0,
            "closed with no answer"
        );
        server
            .publisher()
            .publish("{\"third\":3}".to_string(), None);
        assert_eq!(next(&mut events).as_deref(), Some("{\"third\":3}"));
    }

    /// An open event stream, past its headers.
    fn stream_events(server: &Server) -> BufReader<TcpStream> {
        let mut stream = connect(server);
        let (host, token) = (&server.shared.host, &server.shared.token);
        write!(
            stream,
            "GET /{token}/events HTTP/1.1\r\nHost: {host}\r\n\r\n"
        )
        .unwrap();
        let mut events = BufReader::new(stream);
        assert!(next(&mut events).is_some());
        events
    }

    /// The data of the next event, or `None` when the stream ends.
    fn next(events: &mut BufReader<TcpStream>) -> Option<String> {
        loop {
            let mut line = String::new();
            if events.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if let Some(data) = line.strip_prefix("data: ") {
                return Some(data.trim_end().to_string());
            }
        }
    }

    #[test]
    fn events_follow_what_is_published_until_the_server_stops() {
        let server = start();
        let address = server.address;
        let mut events = stream_events(&server);
        let publisher = server.publisher();
        publisher.publish("{\"third\":3}".to_string(), None);
        assert_eq!(next(&mut events).as_deref(), Some("{\"third\":3}"));
        assert_eq!(status(&page(&server, "element?n=1")), "404");
        let begin = Instant::now();
        drop(server);
        assert_eq!(next(&mut events), None);
        assert!(TcpStream::connect(address).is_err());
        assert!(begin.elapsed() < PATIENCE);
        publisher.publish("{}".to_string(), None);
    }

    /// Publishing waits for no client, even one that reads nothing of a large event.
    #[test]
    fn a_stuck_page_does_not_hold_up_publishing() {
        let server = start();
        let _stuck = stream_events(&server);
        let large = "x".repeat(4 << 20);
        let begin = Instant::now();
        for _ in 0..20 {
            server.publisher().publish(large.clone(), None);
        }
        assert!(begin.elapsed() < WRITE_TIME);
        assert_eq!(status(&page(&server, "")), "200");
    }
}
