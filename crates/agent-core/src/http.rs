// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4865 — the one place this crate builds an HTTP client, and the bound
//! every request it sends has.
//!
//! Every request `roomler-node-core` sends a server is sent on a client from
//! [`builder`], which takes a [`Bound`] that the caller states beside its
//! request: an enrollment ([`crate::enrollment::ENROLL`]), the removal of an
//! ephemeral row, a pairing's start and poll, a batch of log lines. Before it
//! the enrollment's client had no bound at all (`reqwest::Client::new()`), and
//! a network that accepts the connection and never answers (a TLS-inspecting
//! middlebox, a proxy that keeps the connection, a path whose far end is gone)
//! left `roomlerd enroll`, a re-enroll, an org join and the companion's enroll
//! waiting forever.
//!
//! This is #4815's fix for the setup wizard (`wizard_shared::http`), in the
//! same shape. The two crates do not depend on each other, so each has its
//! own. `request_gate` (this crate's test) parses this crate's source and
//! fails on a client built anywhere but [`builder`], and on a bound set
//! anywhere but there.

use std::time::Duration;

/// #4865 — how long one request may take: the whole of it, and its connect
/// phase on its own.
///
/// [`builder`] takes one, so this crate cannot build a client whose requests
/// may wait forever, and each caller states its own, beside its request: how
/// long that request may keep its caller waiting.
///
/// The connect phase is everything before the request is sent: the name, the
/// TCP connect, a proxy's tunnel and the TLS handshake (an inspecting
/// middlebox that never finishes one). A request that ran out in it sent
/// nothing, and reqwest says so (`reqwest::Error::is_connect()`, read by
/// [`RanOut::of`]): an enrollment's words tell that apart, because only a
/// request that was sent can have spent its token.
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
    /// at a terminal or a form, nor for a daemon's request in the background;
    /// the longest this crate gives one is the enrollment's minute.
    pub const LONGEST: Duration = Duration::from_secs(60 * 60);

    /// `total` for the whole request (the connect phase, the send, the answer
    /// and its body), and `connect` for the connect phase, which is part of it.
    ///
    /// # Panics
    ///
    /// Unless `0 < connect <= total <= LONGEST`. A bound is a `const` beside
    /// its request, so it panics as the crate compiles.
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
            "longer than Bound::LONGEST is no bound"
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

/// A client builder whose every request has `bound`. A caller adds what else
/// its request needs (a pool's idle timeout, a User-Agent), never a bound of
/// its own. The one place this crate builds a client (`request_gate` is the
/// test).
pub fn builder(bound: Bound) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(bound.total)
        .connect_timeout(bound.connect)
}

/// #4865 — how a request that ran out of its [`Bound`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RanOut {
    /// In its connect phase (the name, the TCP connect, a proxy's tunnel, the
    /// TLS handshake): nothing was sent.
    Connecting,
    /// After its connect phase: the request was sent, and the server may have
    /// acted on it and lost its answer.
    Sent,
}

impl RanOut {
    /// How the request in `err` ran out of time, read from reqwest's own error
    /// among its causes; `None` when no request in it ran out (a refusal, a
    /// connection refused, a name that does not resolve).
    pub fn of(err: &anyhow::Error) -> Option<RanOut> {
        err.chain()
            .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
            .find(|e| e.is_timeout())
            .map(|e| {
                if e.is_connect() {
                    RanOut::Connecting
                } else {
                    RanOut::Sent
                }
            })
    }
}

/// A server that takes every connection and never says a word, as a network
/// that accepts the connection and never answers does (#4815, #4865), for this
/// crate's tests. Its port; the connections are held until the runtime ends.
#[cfg(test)]
pub(crate) async fn silent_server() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            held.push(tcp);
        }
    });
    port
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bound short enough for a test, shaped like the enrollment's own: the
    /// connect phase is half of the whole.
    const QUICK: Bound = Bound::new(Duration::from_millis(1600), Duration::from_millis(800));

    /// How late past its bound a request may end on a loaded runner.
    const SLACK: Duration = Duration::from_secs(5);

    /// The request's error and how long it took, or the test fails when the
    /// request is still waiting at a time no bound of the test reaches.
    async fn sent_to(url: &str) -> (anyhow::Error, Duration) {
        let client = builder(QUICK).build().unwrap();
        let started = std::time::Instant::now();
        let sent = tokio::time::timeout(QUICK.total() + SLACK * 2, client.get(url).send());
        match sent.await {
            Ok(Err(e)) => (anyhow::Error::new(e).context("GET"), started.elapsed()),
            Ok(Ok(resp)) => panic!("{url} answered {}", resp.status()),
            Err(_) => panic!("{url}: still waiting past every bound"),
        }
    }

    /// #4865 — a request that was sent and gets no answer ends at its bound,
    /// as a timeout outside the connect phase: it may have arrived.
    #[tokio::test]
    async fn a_request_that_gets_no_answer_ends_at_its_bound() {
        let port = silent_server().await;
        let (err, took) = sent_to(&format!("http://127.0.0.1:{port}/")).await;
        assert_eq!(RanOut::of(&err), Some(RanOut::Sent), "{err:#}");
        assert!(
            took >= QUICK.total() && took < QUICK.total() + SLACK,
            "ended after {took:?}, its bound is {:?}",
            QUICK.total()
        );
    }

    /// #4865 — a TLS handshake that never finishes (the server, or a
    /// middlebox, never answers its hello) ends at the connect phase's bound:
    /// the request was never sent.
    #[tokio::test]
    async fn a_handshake_that_never_finishes_ends_at_the_connect_bound() {
        let port = silent_server().await;
        let (err, took) = sent_to(&format!("https://127.0.0.1:{port}/")).await;
        assert_eq!(RanOut::of(&err), Some(RanOut::Connecting), "{err:#}");
        assert!(
            took >= QUICK.connect() && took < QUICK.total(),
            "ended after {took:?}, its connect phase's bound is {:?}",
            QUICK.connect()
        );
    }

    /// A failure that is no timeout is not read as one: a refused
    /// connection, and an error with no request in it.
    #[tokio::test]
    async fn only_a_request_that_ran_out_is_read_as_one() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        // Windows takes about two seconds to give up on a refused loopback
        // connect (it tries the SYN again), so the bound here leaves it time:
        // a refusal, not this bound, must end the request.
        let patient = Bound::new(Duration::from_secs(30), Duration::from_secs(30));
        let client = builder(patient).build().unwrap();
        let refused = client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .expect_err("nothing listens there");
        assert_eq!(RanOut::of(&anyhow::Error::new(refused)), None);
        assert_eq!(RanOut::of(&anyhow::anyhow!("no request")), None);
    }

    /// #4865 — a bound is a bound: its connect phase has time and fits in the
    /// whole, and the whole is not longer than [`Bound::LONGEST`].
    #[test]
    fn a_bound_that_is_no_bound_is_refused() {
        let s = Duration::from_secs;
        let made = |total, connect| std::panic::catch_unwind(|| Bound::new(total, connect));
        assert!(made(s(60), s(30)).is_ok());
        assert!(made(s(3), s(3)).is_ok());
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
}
