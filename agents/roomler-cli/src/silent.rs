// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4869 — a server that takes every connection and never says a word, as a
//! network that accepts the connection and never answers does (a
//! TLS-inspecting middlebox, a proxy that keeps the connection, a path whose
//! far end is gone), for this crate's tests. Over `http://` a request to it is
//! sent and gets no answer; over `https://` its TLS handshake never finishes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use roomler_node_core::http::Bound;

/// A bound short enough for a test, shaped like the enrollment's own: the
/// connect phase is half of the whole.
pub(crate) const SHORT: Bound = Bound::new(Duration::from_secs(2), Duration::from_secs(1));

/// How late past its bound a request may end on a loaded runner.
pub(crate) const SLACK: Duration = Duration::from_secs(5);

/// The server: its port, and how many connections it has taken.
pub(crate) struct Silent {
    pub(crate) port: u16,
    taken: Arc<AtomicUsize>,
}

impl Silent {
    /// `scheme://127.0.0.1:<port>`, the base URL a test points a request at.
    pub(crate) fn base(&self, scheme: &str) -> String {
        format!("{scheme}://127.0.0.1:{}", self.port)
    }

    /// How many connections it has taken so far.
    pub(crate) fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }
}

/// Start one on a free loopback port. Its connections are held until the
/// test's runtime ends.
pub(crate) async fn server() -> Silent {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback listener");
    let port = listener.local_addr().expect("its address").port();
    let taken = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&taken);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            held.push(tcp);
        }
    });
    Silent { port, taken }
}
