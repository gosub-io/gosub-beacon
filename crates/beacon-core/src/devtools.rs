//! What a developer panel shows: the log, and the engine's timings.
//!
//! This lives in the core rather than in a frontend because there is nothing
//! toolkit-specific about it. A GTK pane, an AppKit table and a C shell all want the same
//! two lists, and the alternative — each frontend keeping its own ring buffer and its own
//! idea of what a timing row is — is exactly the duplication this crate exists to prevent.
//!
//! The log side is process-global because `log` allows one logger for the whole process,
//! and the engine's crates log from whatever thread they happen to be on. Frontends read
//! snapshots; nothing here hands out a reference into the live buffer.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// One captured record.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub level: log::Level,
    /// The emitting crate or module — what a busy log is usefully filtered by.
    pub target: String,
    pub message: String,
    /// Milliseconds since the Unix epoch. Stored rather than formatted: what a timestamp
    /// should look like is the frontend's business, and its locale's.
    pub timestamp_ms: u64,
}

/// Enough to cover a page load and its network chatter; older lines fall off the front.
const CAPACITY: usize = 4000;

static BUFFER: Mutex<Vec<LogLine>> = Mutex::new(Vec::new());

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Add a line to the buffer without going through `log`.
///
/// For a frontend's own running commentary — "Visiting …", "Zoom: 150%" — which belongs in
/// the same pane as the engine's records rather than in a second one beside it.
pub fn record(level: log::Level, target: &str, message: &str) {
    push(LogLine {
        level,
        target: target.to_string(),
        message: message.to_string(),
        timestamp_ms: now_ms(),
    });
}

fn push(line: LogLine) {
    let Ok(mut buffer) = BUFFER.lock() else { return };
    if buffer.len() >= CAPACITY {
        // Drop the oldest quarter rather than one line at a time, so a busy load does not
        // memmove the whole buffer on every single record.
        buffer.drain(..CAPACITY / 4);
    }
    buffer.push(line);
}

/// The newest `max` records, oldest first.
pub fn log_snapshot(max: usize) -> Vec<LogLine> {
    let Ok(buffer) = BUFFER.lock() else {
        return Vec::new();
    };
    let start = buffer.len().saturating_sub(max);
    buffer[start..].to_vec()
}

/// How many records are held.
pub fn log_len() -> usize {
    BUFFER.lock().map(|b| b.len()).unwrap_or(0)
}

pub fn clear_logs() {
    if let Ok(mut buffer) = BUFFER.lock() {
        buffer.clear();
    }
}

/// A `log::Log` that copies everything into the panel buffer on its way to `inner`.
///
/// Composed rather than substituted because a frontend has already chosen how it wants
/// records printed — `env_logger` under GTK, a plain stderr line under the C ABI — and the panel
/// should not be the thing that takes that away.
struct Tee {
    inner: Box<dyn log::Log>,
}

impl log::Log for Tee {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        // The inner logger's filter decides for both of us. Buffering records it rejects
        // would fill the panel with trace noise that never reaches the terminal, and the
        // two views of the log would disagree about what happened.
        if !self.inner.enabled(record.metadata()) {
            return;
        }
        push(LogLine {
            level: record.level(),
            target: record.target().to_string(),
            message: record.args().to_string(),
            timestamp_ms: now_ms(),
        });
        self.inner.log(record);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Install `inner` as the process logger, teeing every record it accepts into the panel.
///
/// `max_level` must be at least as permissive as `inner`'s own filtering, because `log`
/// drops anything above it before a logger is ever consulted. For an `env_logger`, that is
/// exactly what its `filter()` returns.
///
/// Does nothing if a logger is already installed — an embedder that set one up first keeps
/// it, and the panel simply stays empty rather than the process failing to start.
pub fn install_logger(inner: Box<dyn log::Log>, max_level: log::LevelFilter) {
    if log::set_boxed_logger(Box::new(Tee { inner })).is_ok() {
        log::set_max_level(max_level);
    }
}

/// The level asked for by `BEACON_LOG` or `RUST_LOG`, if either is set and parses.
///
/// `None` rather than a default, so a frontend that already has a considered set of
/// per-target levels can leave them alone unless the user actually asked for more.
pub fn env_level() -> Option<log::LevelFilter> {
    std::env::var("BEACON_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|value| value.parse().ok())
}

/// The level a frontend with no opinion of its own should use.
///
/// Warnings only unless asked otherwise: a browser that prints a paragraph per page load is
/// one nobody reads the output of.
pub fn level_from_env() -> log::LevelFilter {
    env_level().unwrap_or(log::LevelFilter::Warn)
}

// ── network ──────────────────────────────────────────────────────────────────

/// Where a request got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestState {
    Queued,
    Running,
    Finished,
    Failed,
    Cancelled,
}

impl RequestState {
    pub fn label(&self) -> &'static str {
        match self {
            RequestState::Queued => "queued",
            RequestState::Running => "loading",
            RequestState::Finished => "done",
            RequestState::Failed => "failed",
            RequestState::Cancelled => "cancelled",
        }
    }
}

/// How far an unfinished request got, so a slow load can be told from a stuck one.
///
/// "Loading" for thirty seconds says nothing. *Where* it has been loading for thirty
/// seconds says everything: a request stuck before the connection is a host problem, one
/// stuck after the request went out is a server that took it and answered nothing, and one
/// stuck part way through the body is a transfer that died mid-stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Not dispatched yet -- waiting behind other requests, or on the scheduler.
    Queued,
    /// Dispatched, and nothing has come back. Name resolution and connection setup both
    /// live here, and so does a request reusing a pooled connection, which reports no
    /// setup at all. Hence the vague name: this means "no news yet", not "connecting".
    Opening,
    /// Resolution finished and the connection has not. Stuck here means a host that
    /// resolves but will not accept a connection.
    Connecting,
    /// On the wire, with no response headers yet. Stuck here means a server that took the
    /// request and said nothing -- the case that looks most like a hung browser.
    Waiting,
    /// Headers arrived, body still coming. Stuck here means a stalled transfer, and the
    /// received byte count says whether anything is moving at all.
    Receiving,
    /// Nothing in flight: the request finished, failed or was cancelled.
    Done,
}

impl Phase {
    pub fn label(&self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Opening => "opening",
            Phase::Connecting => "connecting",
            Phase::Waiting => "waiting",
            Phase::Receiving => "receiving",
            Phase::Done => "done",
        }
    }

    /// What a developer looking at a stuck request should suspect.
    pub fn hint(&self) -> &'static str {
        match self {
            Phase::Queued => "not sent yet: waiting behind other requests",
            Phase::Opening => "no response from the connection attempt: DNS, or a host that never answers",
            Phase::Connecting => "the host resolves but is not accepting the connection",
            Phase::Waiting => "the server took the request and has not started replying",
            Phase::Receiving => "the response started but the body has not finished arriving",
            Phase::Done => "not in flight",
        }
    }
}

/// What a request did for a connection, judged for the request as a whole rather than per
/// hop: the DNS and connect timings it is read from are per request.
///
/// No DNS or connect timing only means a pooled connection when something went out over
/// http(s). A cache hit or a `file:` load made no connection at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionUse {
    /// A hop resolved a name or dialled a connection.
    Opened,
    /// A hop was sent and answered, and nothing was resolved or dialled: a pooled connection.
    Reused,
    /// Nothing was sent: the HTTP cache answered.
    Cached,
    /// A scheme served without the network: `file:`, `data:`, `blob:`, `about:`, `gosub:`.
    Local,
    /// Nothing says what it did: it failed or was stopped before a response, it shared
    /// another request's fetch, or its scheme (`gemini:`, `gopher:`) connects without
    /// reporting it.
    Unreported,
}

impl ConnectionUse {
    /// What to tell a developer about the missing setup timing. `None` for
    /// [`ConnectionUse::Opened`], whose timing shows the setup itself.
    pub fn note(&self) -> Option<&'static str> {
        match self {
            ConnectionUse::Opened => None,
            ConnectionUse::Reused => Some("Connection reused: nothing was resolved or dialled for this request."),
            ConnectionUse::Cached => Some("Served from the cache, no connection made."),
            ConnectionUse::Local => Some("Not a network request, no connection made."),
            ConnectionUse::Unreported => Some("No connection reported for this request."),
        }
    }
}

/// One request the engine made, folded together from the events it emitted about it.
///
/// The engine reports a request's life as half a dozen separate events -- queued, started,
/// headers, progress, finished. A panel wants one row that changes, so they are folded into
/// this on the way past and the panel reads rows.
#[derive(Clone, Debug)]
pub struct NetRequest {
    /// The engine's request id, and what later events are matched on.
    pub id: uuid::Uuid,
    /// Which tab asked. `None` before anything says.
    pub tab: Option<crate::tab::TabId>,
    pub url: String,
    /// `document`, `stylesheet`, `script`, `image`, `font`, ...
    pub kind: String,
    /// What caused it: `navigation`, `parser`, `script`, `css`.
    pub initiator: String,
    pub state: RequestState,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    /// What the server said it would send, which is not always what arrived.
    pub content_length: Option<u64>,
    pub received_bytes: u64,
    /// Microseconds, not milliseconds: a local file or a cache hit finishes well inside a
    /// millisecond, and rounding those to `0ms` makes the column useless exactly where a
    /// developer is looking hardest.
    pub elapsed_us: Option<u64>,
    pub error: Option<String>,
    /// What kind of failure it was, when the engine could tell. A message alone leaves a
    /// panel guessing; this is what lets it say "certificate" rather than "error".
    pub failure: Option<gosub_engine::events::LoadError>,
    /// The method actually sent. `None` until the request line is reported.
    pub method: Option<String>,
    /// The headers the net stack set on the way out.
    pub request_headers: Vec<(String, String)>,
    /// Every response header, for the detail view.
    pub headers: Vec<(String, String)>,
    /// The first bytes of the response body, when body capture was on. Raw: not decoded,
    /// and not necessarily valid UTF-8.
    pub body: Option<Vec<u8>>,
    /// Whether the body continued past the captured preview.
    pub body_truncated: bool,
    /// Whether a body was captured and then dropped to stay inside the total budget.
    /// Distinct from never having captured one, which is what a shell should say instead.
    pub body_evicted: bool,
    /// Redirect chain, as `status -> location` steps.
    pub redirects: Vec<(u16, String)>,
    /// When it was first seen, in milliseconds since the epoch. Rows are kept in this
    /// order, which is the order a page actually fetched things.
    pub started_ms: u64,
    /// How long name resolution took, when this request opened a connection. `None` for one
    /// served by a pooled connection, which resolved nothing.
    pub dns_us: Option<u64>,
    /// How long the connection took to establish. Encloses `dns_us` rather than following
    /// it: resolution happens inside the connector this times.
    pub connect_us: Option<u64>,
    /// When the response headers arrived, same clock. The split between waiting for the
    /// server and reading the body, which is the whole point of a waterfall: a row that is
    /// mostly wait is a slow server, one that is mostly body is a big file.
    pub headers_ms: Option<u64>,
    /// What the HTTP cache did, one entry per outcome reported, with the hop's URL. A hop can
    /// have more than one: a revalidated response is also written back.
    pub cache: Vec<(String, gosub_engine::events::CacheOutcome)>,
    /// Every `401`/`407` a hop was answered with.
    pub auth: Vec<AuthSeen>,
    /// Hops rewritten from `http` to `https` before they were sent.
    pub upgrades: Vec<Upgrade>,
    /// What a policy changed instead of refusing, with the hop's URL. Most of these leave no
    /// trace in the response, which is why they are worth listing.
    pub changes: Vec<(String, gosub_engine::events::RequestChange)>,
    /// Attempts that failed and were made again, oldest first.
    pub retries: Vec<Retry>,
    /// CORS preflights sent for this request, one per hop that needed one.
    pub preflights: Vec<Preflight>,
}

/// One `401` or `407`, and whether the stack answered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSeen {
    /// The challenged hop.
    pub url: String,
    pub target: gosub_engine::events::AuthTarget,
    /// Scheme and realm of each challenge offered. Empty when the header was missing or did
    /// not parse, which is itself worth showing.
    pub challenges: Vec<gosub_engine::events::AuthChallenge>,
    /// Whether the hop was sent again with credentials. `false` means the `401`/`407` is the
    /// response the page got.
    pub retried: bool,
}

impl AuthSeen {
    /// The challenges as one line, `Basic realm="staff", Bearer`, or a note that there was
    /// none the stack could read.
    pub fn challenges_label(&self) -> String {
        if self.challenges.is_empty() {
            return "no challenge it could read".to_string();
        }
        self.challenges
            .iter()
            .map(|c| match &c.realm {
                Some(realm) => format!("{} realm=\"{realm}\"", c.scheme),
                None => c.scheme.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One hop rewritten from `http` to `https`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upgrade {
    pub from: String,
    pub to: String,
    pub reason: gosub_engine::events::UpgradeReason,
}

/// One failed attempt that the stack made again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retry {
    /// Which retry this is, from 1.
    pub attempt: u32,
    /// How long the stack waited before sending it again.
    pub delay_us: u64,
    /// Why the attempt before it failed, in the stack's words.
    pub reason: String,
}

/// One CORS preflight `OPTIONS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preflight {
    /// The hop it asked permission for.
    pub url: String,
    /// How long it took, once its response arrived. `None` while it is out, and for one that
    /// failed outright: the engine reports nothing more for those, and the request's own
    /// failure says why.
    pub elapsed_us: Option<u64>,
}

/// How many entries each of the per-request detail lists keeps. Generous for one request:
/// a redirect chain is capped well below this, and a request retried this often has
/// stopped being interesting entry by entry.
const DETAIL_CAP: usize = 32;

/// Append to a detail list, dropping the oldest entry once it is full.
fn push_capped<T>(list: &mut Vec<T>, item: T) {
    if list.len() >= DETAIL_CAP {
        list.remove(0);
    }
    list.push(item);
}

impl NetRequest {
    /// A request seen for the first time: just its id, tab and URL, nothing reported yet.
    pub(crate) fn new(id: uuid::Uuid, tab: Option<crate::tab::TabId>, url: &str, started_ms: u64) -> Self {
        NetRequest {
            id,
            tab,
            url: url.to_string(),
            kind: "other".into(),
            initiator: "other".into(),
            state: RequestState::Queued,
            status: None,
            content_type: None,
            content_length: None,
            received_bytes: 0,
            elapsed_us: None,
            error: None,
            failure: None,
            method: None,
            request_headers: Vec::new(),
            headers: Vec::new(),
            body: None,
            body_truncated: false,
            body_evicted: false,
            redirects: Vec::new(),
            dns_us: None,
            connect_us: None,
            headers_ms: None,
            started_ms,
            cache: Vec::new(),
            auth: Vec::new(),
            upgrades: Vec::new(),
            changes: Vec::new(),
            retries: Vec::new(),
            preflights: Vec::new(),
        }
    }

    /// Where this request has got to, derived only from what was reported.
    ///
    /// Note what is *not* claimed: with no connection timing there is no way to tell a
    /// name that will not resolve from a pooled connection being reused, so both are
    /// [`Phase::Opening`] rather than a guess dressed up as a fact.
    pub fn phase(&self) -> Phase {
        match self.state {
            RequestState::Queued => Phase::Queued,
            RequestState::Finished | RequestState::Failed | RequestState::Cancelled => Phase::Done,
            RequestState::Running => {
                if self.headers_ms.is_some() {
                    Phase::Receiving
                } else if self.connect_us.is_some() {
                    Phase::Waiting
                } else if self.dns_us.is_some() {
                    Phase::Connecting
                } else {
                    Phase::Opening
                }
            }
        }
    }

    /// How the cache answered the hop this row ends on, when it answered at all: a
    /// [`CacheOutcome::Hit`] sent nothing, a [`CacheOutcome::Validated`] sent a conditional
    /// request and got `304`. `None` when the bytes came from the network, including a
    /// response the cache merely stored on the way past.
    ///
    /// [`CacheOutcome::Hit`]: gosub_engine::events::CacheOutcome::Hit
    /// [`CacheOutcome::Validated`]: gosub_engine::events::CacheOutcome::Validated
    pub fn cache_answer(&self) -> Option<gosub_engine::events::CacheOutcome> {
        use gosub_engine::events::CacheOutcome;
        self.cache
            .iter()
            .rev()
            .filter(|(url, _)| *url == self.url)
            .map(|(_, outcome)| *outcome)
            .find(|outcome| matches!(outcome, CacheOutcome::Hit | CacheOutcome::Validated))
    }

    /// What this request did for a connection, from what was reported.
    ///
    /// A request line is reported only for a hop handed to the HTTP client, never for a cache
    /// hit or a local scheme, so `method` is what says something went out. A request that
    /// was sent and then failed before any response is not called reused: a name that did
    /// not resolve reports no timing either.
    pub fn connection_use(&self) -> ConnectionUse {
        use gosub_engine::events::CacheOutcome;
        if self.dns_us.is_some() || self.connect_us.is_some() {
            return ConnectionUse::Opened;
        }
        if self.method.is_some() {
            let answered = self.headers_ms.is_some() || self.state == RequestState::Finished;
            return if answered {
                ConnectionUse::Reused
            } else {
                ConnectionUse::Unreported
            };
        }
        if self
            .cache
            .iter()
            .any(|(_, outcome)| matches!(outcome, CacheOutcome::Hit | CacheOutcome::Stale))
        {
            return ConnectionUse::Cached;
        }
        // An allow-list: gemini, gopher and finger dial a connection of their own and
        // report no timing for it.
        match url::Url::parse(&self.url) {
            Ok(url) if matches!(url.scheme(), "file" | "data" | "blob" | "about" | "gosub") => ConnectionUse::Local,
            _ => ConnectionUse::Unreported,
        }
    }

    /// Why the TLS handshake failed, when it did.
    pub fn tls_kind(&self) -> Option<gosub_engine::events::TlsFailureKind> {
        match self.failure.as_ref()? {
            gosub_engine::events::LoadError::Tls { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// The host a failed TLS handshake was with.
    pub fn tls_host(&self) -> Option<&str> {
        match self.failure.as_ref()? {
            gosub_engine::events::LoadError::Tls { host, .. } => Some(host),
            _ => None,
        }
    }

    /// The SHA-256 fingerprint of the certificate a failed handshake was shown, written the way
    /// browsers show it, so it can be compared against one.
    pub fn tls_fingerprint(&self) -> Option<String> {
        match self.failure.as_ref()? {
            gosub_engine::events::LoadError::Tls {
                fingerprint: Some(fingerprint),
                ..
            } => Some(format_fingerprint(fingerprint)),
            _ => None,
        }
    }

    /// A short name for why it failed, for a status column.
    pub fn failure_label(&self) -> Option<&'static str> {
        use gosub_engine::events::{BlockReason, LoadError};
        Some(match self.failure.as_ref()? {
            LoadError::Blocked {
                reason: BlockReason::Cors(_),
            } => "CORS",
            LoadError::Blocked { .. } => "blocked",
            LoadError::InvalidUrl { .. } => "bad URL",
            LoadError::Tls { .. } => "TLS",
            LoadError::Timeout { .. } => "timeout",
            LoadError::Connect { .. } => "no connection",
            LoadError::Transfer { .. } => "transfer broke",
            LoadError::Redirect { .. } => "bad redirect",
            LoadError::Io { .. } => "I/O",
            LoadError::Cancelled { .. } => "cancelled",
            LoadError::Content { .. } => "bad content",
            LoadError::Other { .. } => "failed",
            // The engine adds kinds as its network stack learns to tell them apart.
            _ => "failed",
        })
    }

    /// What that failure means, in the words someone debugging a dead page needs.
    pub fn failure_hint(&self) -> Option<&'static str> {
        use gosub_engine::events::LoadError;
        if let Some(explained) = self.explanation() {
            return Some(explained.what);
        }
        Some(match self.failure.as_ref()? {
            LoadError::Blocked { .. } => "refused by policy before it was sent -- mixed content, CORS, or a URL the embedder disallows",
            LoadError::InvalidUrl { .. } => "the URL did not parse",
            LoadError::Tls { .. } => "the TLS handshake failed, for a reason the network stack did not classify",
            LoadError::Timeout { .. } => "no answer within the time limit",
            LoadError::Connect { .. } => "no connection was established: the name did not resolve, or nothing accepted it",
            LoadError::Transfer { .. } => "the connection worked and then broke part way through",
            LoadError::Redirect { .. } => "a redirect could not be followed: too many hops, or an invalid target",
            LoadError::Io { .. } => "a local read or write failed",
            LoadError::Cancelled { .. } => "something gave up on the request",
            LoadError::Content { .. } => "the bytes arrived but could not be made into a document",
            LoadError::Other { .. } => "the network stack did not say what went wrong",
            _ => "the engine reported a kind of failure this build does not know",
        })
    }

    /// What would make this request succeed, when the failure names a rule precise enough to
    /// say. Addressed to whoever runs the server more often than to the page's author: most
    /// of these are fixed by sending one more header.
    pub fn failure_fix(&self) -> Option<&'static str> {
        self.explanation().map(|e| e.fix)
    }

    /// Where the rule that refused this request is written down.
    pub fn failure_spec(&self) -> Option<&'static str> {
        self.explanation().map(|e| e.spec)
    }

    /// The evidence a CORS refusal was decided on: the `Origin` the request sent and every
    /// `Access-Control-*` header the server answered with. Empty for anything that was not
    /// refused by CORS, where these headers are noise in a list already long enough.
    pub fn cors_evidence(&self) -> Vec<(String, String)> {
        use gosub_engine::events::{BlockReason, LoadError};
        if !matches!(
            self.failure,
            Some(LoadError::Blocked {
                reason: BlockReason::Cors(_)
            })
        ) {
            return Vec::new();
        }
        let sent = self.request_headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("origin"));
        let answered = self
            .headers
            .iter()
            .filter(|(name, _)| name.to_ascii_lowercase().starts_with("access-control-"));
        sent.chain(answered).cloned().collect()
    }

    fn explanation(&self) -> Option<Explanation> {
        use gosub_engine::events::{BlockReason, LoadError};
        match self.failure.as_ref()? {
            LoadError::Blocked {
                reason: BlockReason::Cors(failure),
            } => explain_cors(*failure),
            LoadError::Tls { kind, .. } => explain_tls(*kind),
            _ => None,
        }
    }
}

/// A certificate fingerprint as colon-separated uppercase hex pairs, `AB:CD:...`, which is how
/// browsers and `openssl x509 -fingerprint` print one.
pub fn format_fingerprint(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// One way a TLS handshake fails, explained. `None` for a kind this build has no words for,
/// [`TlsFailureKind::Other`] included: the panel then falls back to the stack's own message.
///
/// [`TlsFailureKind::Other`]: gosub_engine::events::TlsFailureKind::Other
pub fn explain_tls(kind: gosub_engine::events::TlsFailureKind) -> Option<Explanation> {
    use gosub_engine::events::TlsFailureKind::*;
    // A section of an RFC, by its anchor.
    macro_rules! rfc {
        ($number:literal, $section:literal) => {
            concat!("https://www.rfc-editor.org/rfc/rfc", $number, "#section-", $section)
        };
    }
    let (what, fix, spec) = match kind {
        Expired => (
            "the server's certificate has expired, or this machine's clock is set later than it should be",
            "renew the certificate on the server; if it is still in date, check this machine's clock",
            rfc!("5280", "4.1.2.5"),
        ),
        NotYetValid => (
            "the server's certificate is not valid yet, or this machine's clock is set earlier than it should be",
            "check this machine's clock first; otherwise the server is using a certificate issued for a later date",
            rfc!("5280", "4.1.2.5"),
        ),
        UnknownIssuer => (
            "the certificate does not chain to an authority this browser trusts: it is self-signed, from a private CA, or the server left out an intermediate",
            "have the server send the full chain including intermediates, or use a certificate from a public CA; for a private CA, add its root to the trust store",
            rfc!("5280", "6.1"),
        ),
        HostnameMismatch => (
            "the certificate is valid, but not for this host name",
            "serve a certificate whose subject alternative names include this host, or use the host name the certificate was issued for",
            rfc!("9525", "6"),
        ),
        Revoked => (
            "the authority that issued the certificate has revoked it",
            "the server needs a new certificate; a revoked one cannot be trusted again",
            rfc!("5280", "6.3"),
        ),
        InvalidCertificate => (
            "the certificate could not be used: it is malformed, signed with a rejected algorithm, or not issued for serving websites",
            "reissue the certificate with a current signature algorithm and the serverAuth extended key usage",
            rfc!("5280", "4"),
        ),
        Handshake => (
            "the connection was refused before any certificate was checked: no TLS version or cipher suite both sides support, or the server sent an alert",
            "enable TLS 1.2 or 1.3 and a current cipher suite on the server, and check its logs for why it sent the alert",
            rfc!("8446", "6"),
        ),
        _ => return None,
    };
    Some(Explanation { what, fix, spec })
}

/// A refusal taken apart: what happened, what would fix it, and the rule behind it.
///
/// Browsers print a CORS failure as one line in the console. The engine knows which rule
/// failed, so the panel can say all three -- and each kind of refusal (cookies, TLS, mixed
/// content) is meant to add rows to a table like [`explain_cors`], not code to the panels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Explanation {
    pub what: &'static str,
    pub fix: &'static str,
    pub spec: &'static str,
}

/// One CORS rule, explained. `None` for a rule this build of Beacon has no words for: the
/// engine's list can grow, and the panel then falls back to the engine's own one-line reason.
pub fn explain_cors(failure: gosub_engine::events::CorsFailure) -> Option<Explanation> {
    use gosub_engine::events::CorsFailure::*;
    // A section of the Fetch standard, by its anchor.
    macro_rules! fetch {
        ($anchor:literal) => {
            concat!("https://fetch.spec.whatwg.org/#", $anchor)
        };
    }
    let (what, fix, spec) = match failure {
        MissingAllowOrigin => (
            "the server's response did not say this page may read it: there was no Access-Control-Allow-Origin header",
            "have the server send Access-Control-Allow-Origin with this page's origin, or * for a public resource fetched without credentials",
            fetch!("http-access-control-allow-origin"),
        ),
        OriginMismatch => (
            "Access-Control-Allow-Origin named a different origin from this page's, or was sent more than once",
            "send exactly one Access-Control-Allow-Origin whose value is this page's origin, scheme and port included",
            fetch!("cors-check"),
        ),
        WildcardWithCredentials => (
            "the request carried credentials, and Access-Control-Allow-Origin: * never covers a credentialed request",
            "echo this page's origin in Access-Control-Allow-Origin instead of *, and send Vary: Origin with it",
            fetch!("cors-protocol-and-credentials"),
        ),
        CredentialsNotAllowed => (
            "the request carried credentials, but the response did not send Access-Control-Allow-Credentials: true",
            "send Access-Control-Allow-Credentials: true, or make the request without credentials",
            fetch!("http-access-control-allow-credentials"),
        ),
        SameOriginMode => (
            "the request was only allowed to stay on this page's origin, and it went or was redirected somewhere else",
            "serve the resource from this page's own origin, or request it in cors mode so the server can allow it",
            fetch!("concept-request-mode"),
        ),
        UnsafeMethodForNoCors => (
            "a cross-origin request without CORS may only use GET, HEAD or POST",
            "use one of those three methods, or make it a CORS request the server allows",
            fetch!("cors-safelisted-method"),
        ),
        UnsafeHeaderForNoCors => (
            "a cross-origin request without CORS carried a header outside the CORS safelist",
            "drop the header, or make it a CORS request the server allows",
            fetch!("cors-safelisted-request-header"),
        ),
        PreflightStatus => (
            "the request needed permission first, and the server answered the OPTIONS preflight with a status outside 2xx",
            "make the server answer OPTIONS for this URL with 200 or 204 and the Access-Control-Allow-* headers",
            fetch!("cors-preflight-fetch"),
        ),
        PreflightInvalidResponse => (
            "the preflight's Access-Control-Allow-Methods or Access-Control-Allow-Headers could not be parsed",
            "send them as comma-separated lists of names, for example Access-Control-Allow-Methods: GET, PUT",
            fetch!("http-access-control-allow-methods"),
        ),
        PreflightMethodRejected => (
            "the preflight did not list this request's method in Access-Control-Allow-Methods",
            "add the method to Access-Control-Allow-Methods in the OPTIONS response",
            fetch!("http-access-control-allow-methods"),
        ),
        PreflightHeaderRejected => (
            "the preflight did not list one of this request's headers in Access-Control-Allow-Headers",
            "add the header to Access-Control-Allow-Headers in the OPTIONS response",
            fetch!("http-access-control-allow-headers"),
        ),
        CredentialedRedirect => (
            "a redirect pointed at a URL with a user name or password in it, which CORS refuses",
            "redirect to a URL without user:password@ in it, and authenticate another way",
            fetch!("http-redirect-fetch"),
        ),
        _ => return None,
    };
    Some(Explanation { what, fix, spec })
}

/// Plenty for a page load; oldest requests fall off the front.
const REQUEST_CAPACITY: usize = 1000;

/// How many bytes of captured bodies are kept in total.
///
/// The engine caps each response on its own, which stops one download eating memory, but
/// says nothing about a hundred of them. This is the ceiling across all of them: past it,
/// the oldest bodies are dropped while their rows stay, so the list keeps its history and
/// only loses the payloads nobody has looked at in a while.
const BODY_BUDGET: usize = 16 * 1024 * 1024;

static REQUESTS: Mutex<Vec<NetRequest>> = Mutex::new(Vec::new());

/// Fold one engine resource event into the request log.
///
/// Called from [`crate::beacon::Beacon::on_engine_event`], so every frontend gets the
/// network panel without doing anything: the events were already flowing past.
pub fn record_resource(tab: Option<crate::tab::TabId>, event: &gosub_engine::events::ResourceEvent) {
    use gosub_engine::events::ResourceEvent;

    let Ok(mut requests) = REQUESTS.lock() else { return };

    /// Find the row for a request id, or make one. Events do not always arrive in the
    /// order the engine emitted them, so any of them may be a row's first sight.
    fn row<'a>(requests: &'a mut Vec<NetRequest>, id: uuid::Uuid, url: &str, tab: Option<crate::tab::TabId>) -> &'a mut NetRequest {
        if let Some(index) = requests.iter().position(|r| r.id == id) {
            return &mut requests[index];
        }
        if requests.len() >= REQUEST_CAPACITY {
            requests.drain(..REQUEST_CAPACITY / 4);
        }
        requests.push(NetRequest::new(id, tab, url, now_ms()));
        requests.last_mut().expect("just pushed")
    }

    match event {
        ResourceEvent::Started {
            request_id,
            url,
            kind,
            initiator,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            entry.url = url.clone();
            entry.kind = kind_label(kind);
            entry.initiator = initiator_label(initiator);
            entry.state = RequestState::Running;
        }
        ResourceEvent::RequestSent {
            request_id,
            url,
            method,
            headers,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            entry.method = Some(method.clone());
            // A redirect sends a second request line for the same row; the last one is the
            // one whose response the row ends up describing.
            entry.request_headers = headers.clone();
        }
        ResourceEvent::BodyPreview {
            request_id,
            url,
            body,
            truncated,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            entry.body = Some(body.clone());
            entry.body_truncated = *truncated;
            evict_bodies_over_budget(&mut requests);
        }
        ResourceEvent::DnsResolved {
            request_id, elapsed_us, ..
        } => {
            let entry = row(&mut requests, request_id.0, "", tab);
            entry.dns_us = Some(*elapsed_us);
        }
        ResourceEvent::Connected {
            request_id, elapsed_us, ..
        } => {
            let entry = row(&mut requests, request_id.0, "", tab);
            entry.connect_us = Some(*elapsed_us);
        }
        ResourceEvent::Redirected {
            request_id, to, status, ..
        } => {
            let entry = row(&mut requests, request_id.0, to, tab);
            entry.redirects.push((*status, to.clone()));
            // The row follows the redirect, because what the user cares about is where the
            // bytes finally came from; the chain is kept for the detail view.
            entry.url = to.clone();
        }
        ResourceEvent::Headers {
            request_id,
            url,
            status,
            content_length,
            content_type,
            headers,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            entry.headers_ms.get_or_insert_with(now_ms);
            entry.status = Some(*status);
            entry.content_length = *content_length;
            entry.content_type = content_type.clone();
            entry.headers = headers.clone();
            entry.state = RequestState::Running;
        }
        ResourceEvent::Progress {
            request_id,
            received_bytes,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, "", tab);
            entry.received_bytes = *received_bytes;
        }
        ResourceEvent::Finished {
            request_id,
            url,
            received_bytes,
            elapsed,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url.as_str(), tab);
            entry.received_bytes = *received_bytes;
            entry.elapsed_us = elapsed.map(|d| d.as_micros() as u64);
            entry.state = RequestState::Finished;
        }
        ResourceEvent::Failed {
            request_id, url, error, ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            entry.error = Some(error.to_string());
            entry.failure = Some(error.clone());
            entry.state = RequestState::Failed;
        }
        ResourceEvent::Cancelled {
            request_id, url, reason, ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            entry.error = Some(format!("{reason:?}"));
            entry.state = RequestState::Cancelled;
        }
        ResourceEvent::Cache {
            request_id, url, outcome, ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            push_capped(&mut entry.cache, (url.clone(), *outcome));
        }
        ResourceEvent::AuthRequired {
            request_id,
            url,
            target,
            challenges,
            retried,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            push_capped(
                &mut entry.auth,
                AuthSeen {
                    url: url.clone(),
                    target: *target,
                    challenges: challenges.clone(),
                    retried: *retried,
                },
            );
        }
        ResourceEvent::SecurityUpgraded {
            request_id,
            from,
            to,
            reason,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, to, tab);
            // The upgraded URL is the one that goes out, as after a redirect: what the
            // cache or the server answers from here is for `to`.
            entry.url = to.clone();
            push_capped(
                &mut entry.upgrades,
                Upgrade {
                    from: from.clone(),
                    to: to.clone(),
                    reason: *reason,
                },
            );
        }
        ResourceEvent::RequestModified {
            request_id, url, change, ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            push_capped(&mut entry.changes, (url.clone(), change.clone()));
        }
        ResourceEvent::Retrying {
            request_id,
            url,
            attempt,
            delay,
            reason,
            ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            push_capped(
                &mut entry.retries,
                Retry {
                    attempt: *attempt,
                    delay_us: delay.as_micros() as u64,
                    reason: reason.clone(),
                },
            );
            // The attempt that failed has already reported its own `Failed`, and a new
            // `Started` follows. The row describes the attempt in flight, so everything the
            // failed attempt reported about the wire is dropped here: its failure (the reason
            // is kept in the retry entry, and a row left marked failed would show red while
            // the next attempt runs), its request line, its timings and its response. What
            // the request as a whole went through is kept: the redirects, cache outcomes,
            // auth challenges, upgrades, policy changes and preflights, and `started_ms`,
            // so the row keeps its place and the waterfall shows the whole wait including
            // the back-off.
            entry.state = RequestState::Queued;
            entry.error = None;
            entry.failure = None;
            entry.status = None;
            entry.method = None;
            entry.request_headers.clear();
            entry.headers.clear();
            entry.content_type = None;
            entry.content_length = None;
            entry.received_bytes = 0;
            entry.elapsed_us = None;
            entry.dns_us = None;
            entry.connect_us = None;
            entry.headers_ms = None;
            entry.body = None;
            entry.body_truncated = false;
            entry.body_evicted = false;
        }
        ResourceEvent::CorsPreflight { request_id, url, .. } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            push_capped(
                &mut entry.preflights,
                Preflight {
                    url: url.clone(),
                    elapsed_us: None,
                },
            );
        }
        ResourceEvent::CorsPreflightDone {
            request_id, url, elapsed, ..
        } => {
            let entry = row(&mut requests, request_id.0, url, tab);
            let elapsed_us = Some(elapsed.as_micros() as u64);
            // Matched to the preflight still out for the same hop. One that arrives without
            // its start (events can arrive out of order) gets an entry of its own.
            match entry.preflights.iter_mut().rev().find(|p| p.url == *url && p.elapsed_us.is_none()) {
                Some(preflight) => preflight.elapsed_us = elapsed_us,
                None => push_capped(
                    &mut entry.preflights,
                    Preflight {
                        url: url.clone(),
                        elapsed_us,
                    },
                ),
            }
        }
        // The engine adds events as its network stack learns to report more; the panel
        // shows what it knows about.
        _ => {}
    }
}

fn kind_label(kind: &gosub_engine::net::types::ResourceKind) -> String {
    use gosub_engine::net::types::ResourceKind;
    match kind {
        ResourceKind::Document => "document",
        ResourceKind::Stylesheet => "stylesheet",
        ResourceKind::Script { blocking: true } => "script (blocking)",
        ResourceKind::Script { .. } => "script",
        ResourceKind::Image { imageset: true } => "image (srcset)",
        ResourceKind::Image { .. } => "image",
        ResourceKind::Font => "font",
        ResourceKind::Media => "media",
        ResourceKind::Xhr => "xhr",
        ResourceKind::Fetch => "fetch",
        ResourceKind::WebSocket => "websocket",
        ResourceKind::Other => "other",
    }
    .to_string()
}

fn initiator_label(initiator: &gosub_engine::net::types::Initiator) -> String {
    use gosub_engine::net::types::Initiator;
    match initiator {
        Initiator::Navigation => "navigation",
        Initiator::Parser => "parser",
        Initiator::Script => "script",
        Initiator::CSS => "css",
        Initiator::Other => "other",
    }
    .to_string()
}

/// Every request seen, oldest first — which is the order the page fetched them.
///
/// `tab` narrows it to one tab's requests; `None` returns all of them, including those the
/// engine never attributed to a tab.
pub fn requests(tab: Option<crate::tab::TabId>) -> Vec<NetRequest> {
    let Ok(requests) = REQUESTS.lock() else {
        return Vec::new();
    };
    match tab {
        Some(tab) => requests.iter().filter(|r| r.tab == Some(tab)).cloned().collect(),
        None => requests.clone(),
    }
}

/// Turn response-body capture on or off.
///
/// Off by default: a preview costs a copy of the net stack's peek window per request, which
/// is wasted on every page nobody is inspecting. A frontend switches it on when it opens a
/// developer panel and off when it closes one, and the net stack skips the copy in between.
pub fn set_capture_bodies(enabled: bool) {
    gosub_engine::set_capture_body_previews(enabled);
}

/// Show request `Cookie` and `Authorization` values, or leave them redacted.
///
/// The engine redacts them by default, because the event carrying them is an API and goes
/// wherever an embedder sends it. A browser's own developer tools are the case where showing
/// them is the point -- "is my session cookie going out with this request?" is most of why
/// anyone opens the request view -- so this is switched on while the panel is open, and off
/// with it, the way body capture is.
pub fn set_show_sensitive_headers(enabled: bool) {
    gosub_engine::set_send_sensitive_headers(enabled);
}

/// Render a captured body for display: text as text, anything else described rather than
/// spilled as mojibake.
pub fn format_body(bytes: &[u8], truncated: bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            let mut out = text.to_string();
            if truncated {
                out.push_str("\n\n… truncated: only the start of the body is captured.\n");
            }
            out
        }
        // Binary, or text cut mid-codepoint by the preview window. Either way, printing it
        // would be noise; the size and a hex head say more.
        Err(_) => {
            let head: String = bytes.iter().take(64).map(|b| format!("{b:02x} ")).collect();
            format!(
                "Not valid UTF-8 -- binary, or text cut mid-character by the preview window.\n\n                 {} captured{}\n\nFirst bytes:\n{}\n",
                format_bytes(bytes.len() as u64),
                if truncated { ", and the body continues" } else { "" },
                head.trim_end()
            )
        }
    }
}

/// Drop the oldest captured bodies until the total is back under [`BODY_BUDGET`].
///
/// Rows are kept: a request whose body was evicted is still part of the page's history, and
/// losing the row would be a worse answer than losing the payload. The body becomes `None`,
/// which the panel reports as evicted rather than as never captured -- those are different
/// things and a developer needs to tell them apart.
fn evict_bodies_over_budget(requests: &mut [NetRequest]) {
    let mut total: usize = requests.iter().filter_map(|r| r.body.as_ref().map(Vec::len)).sum();
    if total <= BODY_BUDGET {
        return;
    }
    // Oldest first, which is the order the list is already in.
    for request in requests.iter_mut() {
        if total <= BODY_BUDGET {
            break;
        }
        if let Some(body) = request.body.take() {
            total -= body.len();
            request.body_evicted = true;
        }
    }
}

/// Bytes of captured bodies currently held.
pub fn captured_body_bytes() -> usize {
    REQUESTS
        .lock()
        .map(|r| r.iter().filter_map(|q| q.body.as_ref().map(Vec::len)).sum())
        .unwrap_or(0)
}

pub fn clear_requests() {
    if let Ok(mut requests) = REQUESTS.lock() {
        requests.clear();
    }
}

/// Bytes in whatever unit keeps the number short.
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} kB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

// ── timings ──────────────────────────────────────────────────────────────────

pub use gosub_shared::timing::NamespaceStats;

/// The engine's timing table, slowest namespace first — a developer panel is opened to find
/// where the time went.
///
/// Empty when the engine was built without its `timing` feature: the whole subsystem
/// compiles out, so this is nothing to show rather than an error.
pub fn timings() -> Vec<NamespaceStats> {
    let mut stats = gosub_shared::timing::snapshot_stats();
    stats.sort_by_key(|row| std::cmp::Reverse(row.total_us));
    stats
}

/// Start measuring again from nothing, so the next navigation is timed on its own rather
/// than averaged in with every navigation since launch.
pub fn reset_timings() {
    gosub_shared::timing::reset_stats();
}

/// Microseconds in whatever unit keeps the number readable. A table of `4466000µs` is
/// technically right and useless.
pub fn format_duration(microseconds: u64) -> String {
    if microseconds >= 1_000_000 {
        format!("{:.2}s", microseconds as f64 / 1_000_000.0)
    } else if microseconds >= 1_000 {
        format!("{:.1}ms", microseconds as f64 / 1_000.0)
    } else {
        format!("{microseconds}µs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_pick_a_readable_unit() {
        assert_eq!(format_duration(0), "0µs");
        assert_eq!(format_duration(999), "999µs");
        assert_eq!(format_duration(1_000), "1.0ms");
        assert_eq!(format_duration(4_466_000), "4.47s");
    }

    #[test]
    fn the_buffer_keeps_the_newest_lines() {
        clear_logs();
        for i in 0..10 {
            record(log::Level::Info, "test", &format!("line {i}"));
        }
        let snapshot = log_snapshot(3);
        assert_eq!(snapshot.len(), 3);
        // Oldest first within the window, so a pane can append rather than prepend.
        assert_eq!(snapshot[0].message, "line 7");
        assert_eq!(snapshot[2].message, "line 9");
        clear_logs();
    }

    /// Build `count` rows each carrying `size` bytes of body, as the fold would.
    fn rows_with_bodies(count: usize, size: usize) -> Vec<NetRequest> {
        (0..count)
            .map(|i| NetRequest {
                id: uuid::Uuid::new_v4(),
                tab: None,
                url: format!("https://example.test/{i}"),
                kind: "image".into(),
                initiator: "parser".into(),
                state: RequestState::Finished,
                status: Some(200),
                content_type: None,
                content_length: None,
                received_bytes: size as u64,
                elapsed_us: None,
                dns_us: None,
                connect_us: None,
                headers_ms: None,
                error: None,
                failure: None,
                method: None,
                request_headers: Vec::new(),
                headers: Vec::new(),
                body: Some(vec![0u8; size]),
                body_truncated: false,
                body_evicted: false,
                redirects: Vec::new(),
                started_ms: i as u64,
                cache: Vec::new(),
                auth: Vec::new(),
                upgrades: Vec::new(),
                changes: Vec::new(),
                retries: Vec::new(),
                preflights: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn bodies_inside_the_budget_are_left_alone() {
        let mut rows = rows_with_bodies(4, 1024);
        evict_bodies_over_budget(&mut rows);
        assert!(rows.iter().all(|r| r.body.is_some()));
        assert!(rows.iter().all(|r| !r.body_evicted));
    }

    #[test]
    fn going_over_the_budget_drops_the_oldest_bodies_first() {
        // Three over: the budget divides evenly, so the arithmetic is not the thing on trial.
        let size = BODY_BUDGET / 4;
        let mut rows = rows_with_bodies(7, size);
        evict_bodies_over_budget(&mut rows);

        let held: usize = rows.iter().filter_map(|r| r.body.as_ref().map(Vec::len)).sum();
        assert!(held <= BODY_BUDGET, "back under the budget ({held} bytes)");

        // The survivors are the newest, and the evicted ones say so rather than looking
        // like requests whose body was never captured.
        let evicted: Vec<usize> = rows.iter().enumerate().filter(|(_, r)| r.body.is_none()).map(|(i, _)| i).collect();
        assert_eq!(evicted, vec![0, 1, 2], "oldest first");
        assert!(rows[..3].iter().all(|r| r.body_evicted));
        assert!(rows[3..].iter().all(|r| !r.body_evicted));
    }

    #[test]
    fn eviction_keeps_the_rows_it_empties() {
        let mut rows = rows_with_bodies(6, BODY_BUDGET / 2);
        let before = rows.len();
        evict_bodies_over_budget(&mut rows);
        assert_eq!(rows.len(), before, "a request stays in the list without its body");
    }

    #[test]
    fn asking_for_more_than_there_is_yields_what_there_is() {
        clear_logs();
        record(log::Level::Warn, "test", "only one");
        assert_eq!(log_snapshot(1000).len(), 1);
        assert_eq!(log_len(), 1);
        clear_logs();
        assert!(log_snapshot(10).is_empty());
    }

    /// A row in flight, with whatever the network has reported about it so far.
    fn in_flight(dns_us: Option<u64>, connect_us: Option<u64>, headers_ms: Option<u64>) -> NetRequest {
        let mut row = rows_with_bodies(1, 0).remove(0);
        row.state = RequestState::Running;
        row.dns_us = dns_us;
        row.connect_us = connect_us;
        row.headers_ms = headers_ms;
        row
    }

    #[test]
    fn a_request_is_placed_by_the_last_thing_that_reported() {
        assert_eq!(in_flight(None, None, None).phase(), Phase::Opening);
        assert_eq!(in_flight(Some(900), None, None).phase(), Phase::Connecting);
        assert_eq!(in_flight(Some(900), Some(4_000), None).phase(), Phase::Waiting);
        assert_eq!(in_flight(Some(900), Some(4_000), Some(12)).phase(), Phase::Receiving);
    }

    /// The distinction the whole thing exists for: both have been running for ages, and
    /// they are different problems. One is a server that never replied, the other a body
    /// that stopped arriving part way through.
    #[test]
    fn a_silent_server_and_a_stalled_transfer_do_not_look_alike() {
        assert_ne!(
            in_flight(Some(900), Some(4_000), None).phase(),
            in_flight(Some(900), Some(4_000), Some(12)).phase()
        );
    }

    /// A pooled connection reports no setup at all, which looks exactly like a name that
    /// has not resolved yet. Neither is claimed: both are "opening".
    #[test]
    fn a_reused_connection_is_not_mistaken_for_a_stalled_lookup() {
        assert_eq!(in_flight(None, None, None).phase(), Phase::Opening);
    }

    #[test]
    fn a_finished_request_is_in_no_phase() {
        let mut row = in_flight(Some(900), Some(4_000), Some(12));
        row.state = RequestState::Finished;
        assert_eq!(row.phase(), Phase::Done);
    }

    /// The panel explains what a row measures, which only works while the engine still
    /// hands back the namespace it was recorded under.
    #[test]
    fn a_recorded_timing_comes_back_able_to_explain_itself() {
        use gosub_shared::timing::Timing;

        reset_timings();
        gosub_shared::timing::record(Timing::DecodeCss, 1_234, None);

        let row = timings()
            .into_iter()
            .find(|row| row.namespace == Timing::DecodeCss.name())
            .expect("the namespace just recorded is in the table");
        assert_eq!(row.timing, Some(Timing::DecodeCss));
        assert!(!row.timing.unwrap().describes().is_empty());
    }

    #[test]
    fn a_failure_the_engine_did_not_classify_gets_no_label() {
        let mut row = in_flight(None, None, None);
        row.state = RequestState::Failed;
        assert_eq!(row.failure_label(), None);

        row.failure = Some(gosub_engine::events::LoadError::Tls {
            kind: gosub_engine::events::TlsFailureKind::Other,
            host: "example.test".into(),
            fingerprint: None,
            message: "something went wrong".into(),
        });
        assert_eq!(row.failure_label(), Some("TLS"));
        assert!(row.failure_hint().is_some());
        // A TLS failure the stack could not classify has no rule precise enough to name a
        // fix, and no CORS evidence.
        assert_eq!(row.failure_fix(), None);
        assert!(row.cors_evidence().is_empty());
    }

    /// A CORS refusal names the rule, the header to send, and where the rule is written, and
    /// shows only the headers it was decided on.
    #[test]
    fn a_cors_refusal_explains_itself() {
        use gosub_engine::events::{BlockReason, CorsFailure, LoadError};

        let mut row = in_flight(None, None, None);
        row.state = RequestState::Failed;
        row.failure = Some(LoadError::Blocked {
            reason: BlockReason::Cors(CorsFailure::MissingAllowOrigin),
        });
        row.request_headers = vec![("accept".into(), "*/*".into()), ("Origin".into(), "https://app.test".into())];
        row.headers = vec![
            ("content-type".into(), "font/woff2".into()),
            ("Access-Control-Allow-Methods".into(), "GET".into()),
        ];

        assert_eq!(row.failure_label(), Some("CORS"));
        assert!(row.failure_hint().unwrap().contains("no Access-Control-Allow-Origin"));
        assert!(row.failure_fix().unwrap().contains("Access-Control-Allow-Origin"));
        assert_eq!(
            row.failure_spec(),
            Some("https://fetch.spec.whatwg.org/#http-access-control-allow-origin")
        );
        assert_eq!(
            row.cors_evidence(),
            [
                ("Origin".to_string(), "https://app.test".to_string()),
                ("Access-Control-Allow-Methods".to_string(), "GET".to_string()),
            ]
        );
    }

    /// Every rule the engine can report has its own words: a rule falling through to the
    /// generic hint is a hole in the table, not a feature.
    #[test]
    fn every_cors_rule_is_explained() {
        use gosub_engine::events::CorsFailure::*;
        let all = [
            MissingAllowOrigin,
            OriginMismatch,
            WildcardWithCredentials,
            CredentialsNotAllowed,
            SameOriginMode,
            UnsafeMethodForNoCors,
            UnsafeHeaderForNoCors,
            PreflightStatus,
            PreflightInvalidResponse,
            PreflightMethodRejected,
            PreflightHeaderRejected,
            CredentialedRedirect,
        ];
        for failure in all {
            let explained = explain_cors(failure).unwrap_or_else(|| panic!("{failure:?} has no explanation"));
            assert!(explained.spec.starts_with("https://fetch.spec.whatwg.org/#"));
        }
    }

    /// A TLS failure the stack classified names what went wrong, what fixes it and where the
    /// rule is written, and the panel can show the host and the certificate it was shown.
    #[test]
    fn a_classified_tls_failure_explains_itself() {
        use gosub_engine::events::{LoadError, TlsFailureKind};

        let mut row = in_flight(None, None, None);
        row.state = RequestState::Failed;
        let mut fingerprint = [0u8; 32];
        fingerprint[0] = 0xab;
        fingerprint[1] = 0x0c;
        fingerprint[31] = 0xff;
        row.failure = Some(LoadError::Tls {
            kind: TlsFailureKind::Expired,
            host: "expired.badssl.test".into(),
            fingerprint: Some(fingerprint),
            message: "certificate expired".into(),
        });

        assert_eq!(row.failure_label(), Some("TLS"));
        assert_eq!(row.tls_kind(), Some(TlsFailureKind::Expired));
        assert!(row.failure_hint().unwrap().contains("expired"));
        assert!(row.failure_fix().unwrap().contains("renew"));
        assert_eq!(row.failure_spec(), Some("https://www.rfc-editor.org/rfc/rfc5280#section-4.1.2.5"));
        assert_eq!(row.tls_host(), Some("expired.badssl.test"));
        let shown = row.tls_fingerprint().unwrap();
        assert!(shown.starts_with("AB:0C:00:"), "{shown}");
        assert!(shown.ends_with(":FF"), "{shown}");
        // 32 pairs of hex digits and the 31 colons between them.
        assert_eq!(shown.len(), 32 * 2 + 31);
    }

    /// No fingerprint when the server never got as far as presenting a certificate.
    #[test]
    fn a_handshake_failure_has_no_fingerprint() {
        use gosub_engine::events::{LoadError, TlsFailureKind};

        let mut row = in_flight(None, None, None);
        row.failure = Some(LoadError::Tls {
            kind: TlsFailureKind::Handshake,
            host: "old.test".into(),
            fingerprint: None,
            message: "no common protocol version".into(),
        });
        assert_eq!(row.tls_fingerprint(), None);
        assert!(row.failure_hint().unwrap().contains("cipher suite"));
    }

    /// Every TLS kind the engine can classify has its own words; only `Other` falls through.
    #[test]
    fn every_tls_kind_is_explained() {
        use gosub_engine::events::TlsFailureKind::*;
        for kind in [
            Expired,
            NotYetValid,
            UnknownIssuer,
            HostnameMismatch,
            Revoked,
            InvalidCertificate,
            Handshake,
        ] {
            let explained = explain_tls(kind).unwrap_or_else(|| panic!("{kind:?} has no explanation"));
            assert!(explained.spec.starts_with("https://www.rfc-editor.org/rfc/rfc"));
        }
        assert_eq!(explain_tls(Other), None);
    }

    use gosub_engine::events::ResourceEvent;
    use gosub_engine::net::req_ref_tracker::RequestReference;

    /// Feed a `Started` for a fresh request and hand back the event it was folded from, so the
    /// following events can carry the same id. The log is process-global and tests run in
    /// parallel, so every test reads only its own row.
    fn started(url: &str) -> ResourceEvent {
        let event = ResourceEvent::Started {
            request_id: Default::default(),
            reference: RequestReference::Document(1),
            url: url.into(),
            kind: gosub_engine::net::types::ResourceKind::Fetch,
            initiator: gosub_engine::net::types::Initiator::Script,
        };
        record_resource(None, &event);
        event
    }

    /// The row a test's events were folded into.
    fn row_for(event: &ResourceEvent) -> NetRequest {
        let ResourceEvent::Started { request_id, .. } = event else {
            unreachable!("built by started()")
        };
        requests(None)
            .into_iter()
            .find(|r| r.id == request_id.0)
            .expect("the row was recorded")
    }

    /// Build a follow-up event for the same request.
    macro_rules! follow {
        ($start:expr, $variant:ident { $($field:tt)* }) => {{
            let ResourceEvent::Started { request_id, reference, .. } = &$start else { unreachable!() };
            ResourceEvent::$variant { request_id: *request_id, reference: *reference, $($field)* }
        }};
    }

    #[test]
    fn a_cache_hit_is_recorded_and_answers_for_the_row() {
        use gosub_engine::events::CacheOutcome;
        let url = "https://cache.test/app.js";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                Cache {
                    url: url.into(),
                    outcome: CacheOutcome::Hit
                }
            ),
        );
        let row = row_for(&start);
        assert_eq!(row.cache, [(url.to_string(), CacheOutcome::Hit)]);
        assert_eq!(row.cache_answer(), Some(CacheOutcome::Hit));
    }

    /// Storing a response on the way past is not answering from cache: the bytes still came
    /// from the network.
    #[test]
    fn a_stored_response_is_not_a_cache_answer() {
        use gosub_engine::events::CacheOutcome;
        let url = "https://cache.test/fresh.css";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                Cache {
                    url: url.into(),
                    outcome: CacheOutcome::Stored
                }
            ),
        );
        let row = row_for(&start);
        assert_eq!(row.cache.len(), 1);
        assert_eq!(row.cache_answer(), None);
    }

    #[test]
    fn an_auth_challenge_is_recorded() {
        use gosub_engine::events::{AuthChallenge, AuthTarget};
        let url = "https://auth.test/private";
        let start = started(url);
        let challenge = AuthChallenge {
            scheme: "Basic".into(),
            realm: Some("staff".into()),
        };
        record_resource(
            None,
            &follow!(
                start,
                AuthRequired {
                    url: url.into(),
                    target: AuthTarget::Server,
                    challenges: vec![challenge.clone()],
                    retried: true
                }
            ),
        );
        let row = row_for(&start);
        assert_eq!(
            row.auth,
            [AuthSeen {
                url: url.into(),
                target: AuthTarget::Server,
                challenges: vec![challenge],
                retried: true,
            }]
        );
        assert_eq!(row.auth[0].challenges_label(), "Basic realm=\"staff\"");
    }

    #[test]
    fn an_upgrade_and_a_request_change_are_recorded() {
        use gosub_engine::events::{RequestChange, UpgradeReason};
        let start = started("http://hsts.test/");
        record_resource(
            None,
            &follow!(
                start,
                SecurityUpgraded {
                    from: "http://hsts.test/".into(),
                    to: "https://hsts.test/".into(),
                    reason: UpgradeReason::Hsts
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                RequestModified {
                    url: "https://hsts.test/".into(),
                    change: RequestChange::CredentialsWithheld
                }
            ),
        );
        let row = row_for(&start);
        assert_eq!(
            row.upgrades,
            [Upgrade {
                from: "http://hsts.test/".into(),
                to: "https://hsts.test/".into(),
                reason: UpgradeReason::Hsts,
            }]
        );
        assert_eq!(
            row.changes,
            [("https://hsts.test/".to_string(), RequestChange::CredentialsWithheld)]
        );
        assert_eq!(row.url, "https://hsts.test/", "the row follows the upgrade");
    }

    /// A cache hit on an upgraded hop answers for the row: the hop that was looked up is the
    /// `https` one.
    #[test]
    fn a_cache_hit_after_an_upgrade_answers_for_the_row() {
        use gosub_engine::events::{CacheOutcome, UpgradeReason};
        let start = started("http://hsts-cache.test/");
        record_resource(
            None,
            &follow!(
                start,
                SecurityUpgraded {
                    from: "http://hsts-cache.test/".into(),
                    to: "https://hsts-cache.test/".into(),
                    reason: UpgradeReason::Hsts
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Cache {
                    url: "https://hsts-cache.test/".into(),
                    outcome: CacheOutcome::Hit
                }
            ),
        );
        assert_eq!(row_for(&start).cache_answer(), Some(CacheOutcome::Hit));
    }

    /// A retry starts the row over for the next attempt, but keeps what the request as a whole
    /// went through, and the row stops looking failed.
    #[test]
    fn a_retry_resets_the_attempt_and_keeps_the_history() {
        use gosub_engine::events::{CacheOutcome, LoadError};
        use std::time::Duration;
        let url = "https://flaky.test/";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                DnsResolved {
                    host: "flaky.test".into(),
                    elapsed_us: 900
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Cache {
                    url: url.into(),
                    outcome: CacheOutcome::Invalidated
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Failed {
                    url: url.into(),
                    error: LoadError::Connect {
                        message: "connection reset".into()
                    }
                }
            ),
        );
        let started_ms = row_for(&start).started_ms;
        record_resource(
            None,
            &follow!(
                start,
                Retrying {
                    url: url.into(),
                    attempt: 1,
                    delay: Duration::from_millis(250),
                    reason: "connection reset".into()
                }
            ),
        );

        let row = row_for(&start);
        assert_eq!(
            row.retries,
            [Retry {
                attempt: 1,
                delay_us: 250_000,
                reason: "connection reset".into(),
            }]
        );
        assert_eq!(row.state, RequestState::Queued);
        assert!(row.error.is_none() && row.failure.is_none());
        assert_eq!(row.dns_us, None);
        assert_eq!(row.started_ms, started_ms, "the row keeps its place");
        assert_eq!(row.cache.len(), 1, "history is kept across attempts");

        // The next attempt's `Started` picks the row up again.
        record_resource(None, &start);
        assert_eq!(row_for(&start).state, RequestState::Running);
    }

    #[test]
    fn a_preflight_is_matched_with_its_response() {
        use std::time::Duration;
        let url = "https://api.test/items";
        let start = started(url);
        record_resource(None, &follow!(start, CorsPreflight { url: url.into() }));
        assert_eq!(
            row_for(&start).preflights,
            [Preflight {
                url: url.into(),
                elapsed_us: None
            }]
        );
        record_resource(
            None,
            &follow!(
                start,
                CorsPreflightDone {
                    url: url.into(),
                    elapsed: Duration::from_millis(12)
                }
            ),
        );
        assert_eq!(
            row_for(&start).preflights,
            [Preflight {
                url: url.into(),
                elapsed_us: Some(12_000)
            }]
        );
    }

    #[test]
    fn the_detail_lists_stay_bounded() {
        let url = "https://loop.test/";
        let start = started(url);
        for _ in 0..DETAIL_CAP + 8 {
            record_resource(None, &follow!(start, CorsPreflight { url: url.into() }));
        }
        assert_eq!(row_for(&start).preflights.len(), DETAIL_CAP);
    }

    /// The events a hop sends when it goes out over the network and is answered: the request
    /// line and the response headers. No DNS or connect timing, as on a pooled connection.
    fn sent_and_answered(start: &ResourceEvent, url: &str) {
        record_resource(
            None,
            &follow!(
                start,
                RequestSent {
                    url: url.into(),
                    method: "GET".into(),
                    headers: Vec::new()
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Headers {
                    url: url.into(),
                    status: 200,
                    content_length: None,
                    content_type: None,
                    headers: Vec::new()
                }
            ),
        );
    }

    fn cache(start: &ResourceEvent, url: &str, outcome: gosub_engine::events::CacheOutcome) {
        record_resource(None, &follow!(start, Cache { url: url.into(), outcome }));
    }

    fn redirected(start: &ResourceEvent, from: &str, to: &str) {
        record_resource(
            None,
            &follow!(
                start,
                Redirected {
                    from: from.into(),
                    to: to.into(),
                    status: 301
                }
            ),
        );
    }

    /// The row once the request finished, with a nonzero total as a real one has.
    fn finished(start: &ResourceEvent, url: &str) -> NetRequest {
        record_resource(
            None,
            &follow!(
                start,
                Finished {
                    url: url::Url::parse(url).unwrap(),
                    received_bytes: 10,
                    elapsed: Some(std::time::Duration::from_micros(800))
                }
            ),
        );
        row_for(start)
    }

    #[test]
    fn a_request_sent_without_setup_timing_reused_a_connection() {
        let url = "https://pool.test/second.css";
        let start = started(url);
        sent_and_answered(&start, url);
        let row = finished(&start, url);
        assert_eq!(row.connection_use(), ConnectionUse::Reused);
        assert!(row.connection_use().note().unwrap().starts_with("Connection reused"));
    }

    #[test]
    fn a_request_that_dialled_opened_a_connection() {
        let url = "https://fresh.test/";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                DnsResolved {
                    host: "fresh.test".into(),
                    elapsed_us: 900
                }
            ),
        );
        record_resource(None, &follow!(start, Connected { elapsed_us: 4_000 }));
        sent_and_answered(&start, url);
        let row = finished(&start, url);
        assert_eq!(row.connection_use(), ConnectionUse::Opened);
        assert_eq!(row.connection_use().note(), None);
    }

    #[test]
    fn a_cache_hit_made_no_connection() {
        use gosub_engine::events::CacheOutcome;
        let url = "https://cache.test/hit.js";
        let start = started(url);
        cache(&start, url, CacheOutcome::Hit);
        let row = finished(&start, url);
        assert_eq!(row.connection_use(), ConnectionUse::Cached);
        assert_eq!(row.connection_use().note(), Some("Served from the cache, no connection made."));
    }

    /// Served stale while the revalidation runs in the background: this request sent nothing.
    #[test]
    fn a_stale_cache_hit_made_no_connection() {
        use gosub_engine::events::CacheOutcome;
        let url = "https://cache.test/stale.js";
        let start = started(url);
        cache(&start, url, CacheOutcome::Stale);
        assert_eq!(finished(&start, url).connection_use(), ConnectionUse::Cached);
    }

    /// A `304` is a conditional request that went out, so the connection it used is real.
    #[test]
    fn a_revalidated_response_went_out_over_the_connection() {
        use gosub_engine::events::CacheOutcome;
        let url = "https://cache.test/checked.js";
        let start = started(url);
        sent_and_answered(&start, url);
        cache(&start, url, CacheOutcome::Validated);
        assert_eq!(finished(&start, url).connection_use(), ConnectionUse::Reused);
    }

    #[test]
    fn a_file_load_made_no_connection() {
        let url = "file:///tmp/page.html";
        let start = started(url);
        let row = finished(&start, url);
        assert_eq!(row.connection_use(), ConnectionUse::Local);
        assert_eq!(row.connection_use().note(), Some("Not a network request, no connection made."));
    }

    #[test]
    fn a_data_url_made_no_connection() {
        let url = "data:text/plain,hello";
        let start = started(url);
        assert_eq!(finished(&start, url).connection_use(), ConnectionUse::Local);
    }

    /// These dial a connection and report no timing for it, so nothing is claimed.
    #[test]
    fn a_gemini_load_is_not_called_local() {
        let url = "gemini://capsule.test/";
        let start = started(url);
        let row = finished(&start, url);
        assert_eq!(row.connection_use(), ConnectionUse::Unreported);
        assert_eq!(row.connection_use().note(), Some("No connection reported for this request."));
    }

    #[test]
    fn an_internal_page_made_no_connection() {
        let url = "gosub://config";
        let start = started(url);
        assert_eq!(finished(&start, url).connection_use(), ConnectionUse::Local);
    }

    /// A request that joined another's fetch gets only its start and its end. It did not
    /// fail, so the note must not say it did.
    #[test]
    fn a_finished_request_with_nothing_reported_claims_nothing() {
        let url = "https://shared.test/app.js";
        let start = started(url);
        let row = finished(&start, url);
        assert_eq!(row.connection_use(), ConnectionUse::Unreported);
        assert_eq!(row.connection_use().note(), Some("No connection reported for this request."));
    }

    /// A name that does not resolve reports no DNS timing either, so a request that failed
    /// before any response cannot be called reused.
    #[test]
    fn a_request_that_failed_before_a_response_is_not_called_reused() {
        use gosub_engine::events::LoadError;
        let url = "https://nowhere.test/";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                RequestSent {
                    url: url.into(),
                    method: "GET".into(),
                    headers: Vec::new()
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Failed {
                    url: url.into(),
                    error: LoadError::Connect {
                        message: "dns error: no such host".into()
                    }
                }
            ),
        );
        let row = row_for(&start);
        assert_eq!(row.connection_use(), ConnectionUse::Unreported);
        assert!(row.connection_use().note().unwrap().starts_with("No connection reported"));
    }

    /// `CancelReason` is not re-exported from `gosub_engine::events`, so the cancel is applied to the row the events built.
    #[test]
    fn a_request_cancelled_before_a_response_is_not_called_reused() {
        let url = "https://slow.test/";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                RequestSent {
                    url: url.into(),
                    method: "GET".into(),
                    headers: Vec::new()
                }
            ),
        );
        let mut row = row_for(&start);
        row.state = RequestState::Cancelled;
        assert_eq!(row.connection_use(), ConnectionUse::Unreported);
    }

    /// The response started arriving over the pooled connection before it broke.
    #[test]
    fn a_request_that_failed_after_its_headers_still_reused_a_connection() {
        use gosub_engine::events::LoadError;
        let url = "https://pool.test/broken.js";
        let start = started(url);
        sent_and_answered(&start, url);
        record_resource(
            None,
            &follow!(
                start,
                Failed {
                    url: url.into(),
                    error: LoadError::Connect {
                        message: "connection reset".into()
                    }
                }
            ),
        );
        assert_eq!(row_for(&start).connection_use(), ConnectionUse::Reused);
    }

    /// Stopped by policy before it was sent: an http(s) URL, and still no connection.
    #[test]
    fn a_blocked_request_is_not_called_reused() {
        use gosub_engine::events::LoadError;
        let url = "http://mixed.test/img.png";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                Failed {
                    url: url.into(),
                    error: LoadError::Blocked {
                        reason: gosub_engine::events::BlockReason::MixedContent
                    }
                }
            ),
        );
        assert_eq!(row_for(&start).connection_use(), ConnectionUse::Unreported);
    }

    /// Judged per request: one hop went out over a pooled connection, so the request reused
    /// one, even though the hop it ends on came from the cache.
    #[test]
    fn a_redirect_from_the_network_to_a_cache_hit_reused_a_connection() {
        use gosub_engine::events::CacheOutcome;
        let (first, second) = ("https://redir.test/old", "https://redir.test/new");
        let start = started(first);
        sent_and_answered(&start, first);
        redirected(&start, first, second);
        cache(&start, second, CacheOutcome::Hit);
        assert_eq!(finished(&start, second).connection_use(), ConnectionUse::Reused);
    }

    #[test]
    fn a_redirect_from_a_cache_hit_to_the_network_reused_a_connection() {
        use gosub_engine::events::CacheOutcome;
        let (first, second) = ("https://redir.test/cached-301", "https://redir.test/live");
        let start = started(first);
        cache(&start, first, CacheOutcome::Hit);
        redirected(&start, first, second);
        sent_and_answered(&start, second);
        assert_eq!(finished(&start, second).connection_use(), ConnectionUse::Reused);
    }

    #[test]
    fn a_redirect_answered_from_the_cache_on_every_hop_made_no_connection() {
        use gosub_engine::events::CacheOutcome;
        let (first, second) = ("https://redir.test/a", "https://redir.test/b");
        let start = started(first);
        cache(&start, first, CacheOutcome::Hit);
        redirected(&start, first, second);
        cache(&start, second, CacheOutcome::Hit);
        assert_eq!(finished(&start, second).connection_use(), ConnectionUse::Cached);
    }

    /// The failed attempt's request line is dropped with the rest of its wire state, so a
    /// retry the cache answers does not inherit it.
    #[test]
    fn a_retry_answered_from_the_cache_made_no_connection() {
        use gosub_engine::events::{CacheOutcome, LoadError};
        let url = "https://flaky.test/app.js";
        let start = started(url);
        record_resource(
            None,
            &follow!(
                start,
                RequestSent {
                    url: url.into(),
                    method: "GET".into(),
                    headers: Vec::new()
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Failed {
                    url: url.into(),
                    error: LoadError::Connect {
                        message: "connection reset".into()
                    }
                }
            ),
        );
        record_resource(
            None,
            &follow!(
                start,
                Retrying {
                    url: url.into(),
                    attempt: 1,
                    delay: std::time::Duration::from_millis(10),
                    reason: "connection reset".into()
                }
            ),
        );
        record_resource(None, &start);
        cache(&start, url, CacheOutcome::Hit);
        assert_eq!(finished(&start, url).connection_use(), ConnectionUse::Cached);
    }
}
