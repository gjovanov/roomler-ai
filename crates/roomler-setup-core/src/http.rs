// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3432 — the wizard's HTTP client, and the two failures it raises as
//! types of its own, so that the wizard can tell a person which one it was.
//!
//! Every request the wizard sends a server is built from [`builder`]: reqwest's
//! default client with two changes. Every request it sends has a [`Bound`]
//! (#4815), which the caller states beside its request. And names are resolved
//! by [`Resolver`], which does what reqwest's default resolver does (the
//! system's `getaddrinfo`, on a blocking thread) and fails with
//! [`NameNotResolved`]. reqwest hands its own
//! resolver's error over inside hyper-util's `ConnectError("dns error")`, a type
//! no other crate can name, so without this a name that does not resolve could
//! be told from a refused connection only by reading the message. An IP literal
//! is never resolved, and behind a proxy only the proxy's own name is resolved
//! here, as before.
//!
//! [`HttpStatus`] is a server's answer that is not a success, so that the
//! answer is a type too: its status, the request and what the server said.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// #4815 — how long one request may take: the whole of it, and its connect
/// phase on its own.
///
/// [`builder`] takes one, so the wizard cannot build a client whose requests
/// may wait forever, and each caller states its own, beside its request: how
/// long that request may keep the person at the screen. A network that accepts
/// the connection and never answers is what it is for. Before it, nothing ended
/// that wait: the enroll's step stayed on its hourglass with no words and no
/// Retry.
///
/// The connect phase is everything before the request is sent: the name, the
/// TCP connect, a proxy's tunnel and the TLS handshake (an inspecting
/// middlebox that never finishes one). A request that ran out in it sent
/// nothing, and reqwest says so (`reqwest::Error::is_connect()`): the enroll's
/// words tell that apart, because only a request that was sent can have spent
/// its token.
///
/// There is no unbounded `Bound`. A request that truly must not time out
/// would have to add one here, by name and with its reason; none does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    total: Duration,
    connect: Duration,
}

impl Bound {
    /// The longest any request may be given. Longer is no bound for a person
    /// waiting at the screen; the longest the wizard gives one is the
    /// installer's download, 15 minutes.
    pub const LONGEST: Duration = Duration::from_secs(60 * 60);

    /// `total` for the whole request (the connect phase, the send, the answer
    /// and its body), and `connect` for the connect phase, which is part of it.
    ///
    /// # Panics
    ///
    /// Unless `0 < connect <= total <= LONGEST`. A bound is a `const` beside
    /// its request, so it panics as the wizard compiles.
    pub const fn new(total: Duration, connect: Duration) -> Bound {
        assert!(
            !connect.is_zero(),
            "a bound gives the connect phase some time"
        );
        assert!(
            connect.as_nanos() <= total.as_nanos(),
            "the connect phase is part of the request, so its bound is the shorter"
        );
        assert!(
            total.as_nanos() <= Bound::LONGEST.as_nanos(),
            "longer than Bound::LONGEST is no bound for a person at the screen"
        );
        Bound { total, connect }
    }

    /// The whole request.
    pub const fn total(self) -> Duration {
        self.total
    }

    /// Its connect phase.
    pub const fn connect(self) -> Duration {
        self.connect
    }
}

/// A client builder whose every request has `bound`, and that resolves names
/// with [`Resolver`]. Each caller adds its own User-Agent. The one place the
/// wizard builds a client (`request_gate` in the wizard's crate is the test).
pub fn builder(bound: Bound) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(Resolver))
        .timeout(bound.total)
        .connect_timeout(bound.connect)
}

/// A name the system's resolver did not turn into an address.
#[derive(Debug)]
pub struct NameNotResolved {
    /// The name, as the request carried it.
    pub name: String,
    /// What the resolver said.
    pub source: std::io::Error,
}

impl fmt::Display for NameNotResolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the name {} did not resolve", self.name)
    }
}

impl std::error::Error for NameNotResolved {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The wizard's name resolution: `getaddrinfo` through
/// `tokio::net::lookup_host`, which is what hyper-util's `GaiResolver` (the
/// one reqwest uses by default) runs, with a failure of our own type.
#[derive(Debug, Default, Clone, Copy)]
pub struct Resolver;

/// What reqwest's resolver hands back on a failure.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let name = name.as_str().to_string();
        Box::pin(async move {
            // Bound first: the lookup borrows `name`, which the failure keeps.
            let looked = tokio::net::lookup_host((name.as_str(), 0))
                .await
                .map(|found| found.collect::<Vec<SocketAddr>>());
            match looked {
                Ok(found) if !found.is_empty() => Ok(Box::new(found.into_iter()) as Addrs),
                Ok(_) => {
                    let source = std::io::Error::new(std::io::ErrorKind::NotFound, "no address");
                    Err(Box::new(NameNotResolved { name, source }) as BoxError)
                }
                Err(source) => Err(Box::new(NameNotResolved { name, source }) as BoxError),
            }
        })
    }
}

/// A server answered a request with a status that is not a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpStatus {
    /// `GET` or `POST`.
    pub method: &'static str,
    pub url: String,
    pub status: u16,
    /// What the server said in its body, trimmed and cut short; empty when it
    /// said nothing.
    pub said: String,
}

/// How much of a refusal's body is kept: enough for the server's own
/// sentence, never a whole HTML page.
const SAID_MAX: usize = 300;

impl HttpStatus {
    /// Read the rest of `resp` into the error. Call only for a status that is
    /// not a success.
    pub async fn of(method: &'static str, resp: reqwest::Response) -> HttpStatus {
        let url = resp.url().to_string();
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        HttpStatus {
            method,
            url,
            status,
            said: said_of(&body),
        }
    }

    /// The status's reason phrase, when it has one.
    pub fn reason(&self) -> Option<&'static str> {
        reqwest::StatusCode::from_u16(self.status)
            .ok()
            .and_then(|s| s.canonical_reason())
    }
}

/// The first `SAID_MAX` characters of `body`, whitespace folded: what of a
/// server's refusal is kept, wherever it is read.
pub fn said_of(body: &str) -> String {
    let folded = body.split_whitespace().collect::<Vec<_>>().join(" ");
    match folded.char_indices().nth(SAID_MAX) {
        Some((cut, _)) => format!("{}…", &folded[..cut]),
        None => folded,
    }
}

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} answered {}", self.method, self.url, self.status)?;
        if let Some(reason) = self.reason() {
            write!(f, " {reason}")?;
        }
        if !self.said.is_empty() {
            write!(f, ": {}", self.said)?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpStatus {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_reads_its_request_and_what_the_server_said() {
        let s = HttpStatus {
            method: "GET",
            url: "https://roomler.ai/api/x".into(),
            status: 503,
            said: String::new(),
        };
        assert_eq!(
            s.to_string(),
            "GET https://roomler.ai/api/x answered 503 Service Unavailable"
        );
        let s = HttpStatus {
            said: "Token expired".into(),
            status: 401,
            ..s
        };
        assert_eq!(
            s.to_string(),
            "GET https://roomler.ai/api/x answered 401 Unauthorized: Token expired"
        );
    }

    #[test]
    fn what_a_server_said_is_folded_and_cut_short() {
        assert_eq!(said_of("  a\n\n b\tc  "), "a b c");
        let long = "x".repeat(SAID_MAX + 50);
        let said = said_of(&long);
        assert_eq!(said.chars().count(), SAID_MAX + 1);
        assert!(said.ends_with('…'));
    }

    /// A bound short enough for a test, shaped like the wizard's own: the
    /// connect phase is half of the whole.
    const QUICK: Bound = Bound::new(Duration::from_millis(1600), Duration::from_millis(800));

    /// How late past its bound a request may end on a loaded runner.
    const SLACK: Duration = Duration::from_secs(5);

    /// A server that takes every connection and never says a word, as a
    /// network that accepts the connection and never answers does (#4815).
    /// Its port, which is held until the test ends.
    async fn silent_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                held.push(conn);
            }
        });
        port
    }

    /// The request's error and how long it took, or the test fails when the
    /// request is still waiting at a time no bound of the test reaches.
    async fn sent_to(url: &str) -> (reqwest::Error, Duration) {
        let client = builder(QUICK).build().unwrap();
        let started = std::time::Instant::now();
        let sent = tokio::time::timeout(QUICK.total() + SLACK * 2, client.get(url).send());
        match sent.await {
            Ok(Err(e)) => (e, started.elapsed()),
            Ok(Ok(resp)) => panic!("{url} answered {}", resp.status()),
            Err(_) => panic!("{url}: still waiting past every bound"),
        }
    }

    /// #4815 — a request that was sent and gets no answer ends at its bound,
    /// as a timeout outside the connect phase: it may have arrived.
    #[tokio::test]
    async fn a_request_that_gets_no_answer_ends_at_its_bound() {
        let port = silent_server().await;
        let (err, took) = sent_to(&format!("http://127.0.0.1:{port}/")).await;
        assert!(err.is_timeout(), "{err:?}");
        assert!(!err.is_connect(), "the request was sent: {err:?}");
        assert!(
            took >= QUICK.total() && took < QUICK.total() + SLACK,
            "ended after {took:?}, its bound is {:?}",
            QUICK.total()
        );
    }

    /// #4815 — a TLS handshake that never finishes (the server, or a
    /// middlebox, never answers its hello) ends at the connect phase's bound,
    /// as a connect timeout: the request was never sent.
    #[tokio::test]
    async fn a_handshake_that_never_finishes_ends_at_the_connect_bound() {
        let port = silent_server().await;
        let (err, took) = sent_to(&format!("https://127.0.0.1:{port}/")).await;
        assert!(err.is_timeout(), "{err:?}");
        assert!(err.is_connect(), "nothing was sent: {err:?}");
        assert!(
            took >= QUICK.connect() && took < QUICK.total(),
            "ended after {took:?}, its connect phase's bound is {:?}",
            QUICK.connect()
        );
    }

    /// #4815 — a bound is a bound: its connect phase has time and fits in the
    /// whole, and the whole is not longer than [`Bound::LONGEST`].
    #[test]
    fn a_bound_that_is_no_bound_is_refused() {
        let s = Duration::from_secs;
        let made = |total, connect| std::panic::catch_unwind(|| Bound::new(total, connect));
        assert!(made(s(60), s(30)).is_ok());
        assert!(made(s(5), s(5)).is_ok());
        assert!(made(Bound::LONGEST, s(30)).is_ok());
        assert!(made(s(60), Duration::ZERO).is_err(), "no time to connect");
        assert!(
            made(s(30), s(60)).is_err(),
            "a connect phase longer than the whole"
        );
        assert!(
            made(Bound::LONGEST + s(1), s(30)).is_err(),
            "longer than LONGEST"
        );
        assert!(made(Duration::MAX, s(30)).is_err(), "forever");
    }

    /// A name that cannot resolve (RFC 6761 keeps `.invalid` out of every
    /// zone) fails as our type, through a real request on the wizard's client.
    #[tokio::test]
    async fn a_name_that_does_not_resolve_fails_as_our_type() {
        // A resolver may take its time to say no: the name is looked up in
        // the connect phase, and a bound that ran out first would be a
        // timeout, not the type this is about.
        let patient = Bound::new(Duration::from_secs(60), Duration::from_secs(60));
        let client = builder(patient).build().unwrap();
        let err = client
            .get("http://roomler-setup-test.invalid/")
            .send()
            .await
            .expect_err("a .invalid name never resolves");
        let found = std::iter::successors(Some(&err as &(dyn std::error::Error + 'static)), |e| {
            e.source()
        })
        .find_map(|e| e.downcast_ref::<NameNotResolved>());
        let found = found.expect("NameNotResolved in the chain");
        assert_eq!(found.name, "roomler-setup-test.invalid");
    }
}
