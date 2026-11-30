// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-158 P3a — the exit's kept table: the quic-v1 tunnel sessions an org's
//! loop serves as their exit, kept while its control socket redials, each
//! until its deadline, and claimed back in the next hello.
//!
//! A session is kept when the connection that carried it ends on a transient
//! or net-change exit, and only when all three hold: the device's switch
//! (`tunnel_sessions_survive_reattach`) is on, that connection's server
//! announced a window (`rc:agent.tunnel_resume_window`), and the session is
//! live on quic-v1, over TURN included. A quic-derp-v1 session, and one whose
//! connection already ended, ends as before. A terminal exit (a shutdown, a
//! goodbye, a key rotation, a sleep, a resume from suspend) ends everything
//! the table holds, as FR-138's table does (`crate::session_table`).
//!
//! The deadline is set once, at the first detach, to the window. A connection
//! that ends before its window arrives keeps nothing new, and what the table
//! already held keeps its own deadline (FR-138's M3). At the deadline a
//! session ends, whether or not a control socket is up, and only then does
//! the org loop hear of it (`ReapSignal::KeptDeadline`), so a map that still
//! holds the session drops it and the server is told.
//!
//! The next hello names every kept session once (`kept_tunnels`, role
//! `exit`), oldest first, at most [`MAX_CLAIMS`]: the device ends the rest.
//! What it claimed is back in the connection's map before the connection
//! reads its first frame, so a forward request the server releases for a
//! claimed session finds its peer whether it comes before or after
//! `rc:tunnel.resumed`. That answer is taken while the switch is on, whether
//! or not the window has arrived: the window decides only what the next
//! detach keeps.
//!
//! Every way out of the table ends the peer ([`KeptPeer::end`]): its deadline,
//! a terminal exit, a refused claim, a peer whose connection ended, the claim
//! past [`MAX_CLAIMS`], the switch read off, and the org loop's end.
//!
//! With the switch off, and with the switch on while no window is announced,
//! the table takes nothing: R3's park (`signaling::park_survived_quic_peers`)
//! runs exactly as before.

// The loop takes the table up in the next commit.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bson::oid::ObjectId;
use tokio::time::Instant;

use crate::session_table::ConnExit;
use crate::tunnel::reap::ReapSender;

/// The most sessions one hello claims, the server's read included (fleet's
/// `resume_scope::MAX_TUNNEL_CLAIMS`): past it, the device ends a session
/// itself rather than claim it.
pub(crate) const MAX_CLAIMS: usize = 256;

/// What the table needs of a kept peer. Generic so its cells run without a
/// QUIC endpoint; production's is [`crate::tunnel::quic_peer::AgentQuicPeer`].
pub(crate) trait KeptPeer: Send + Sync + 'static {
    /// The one connection the peer serves has ended (#1754): a session that
    /// cannot come back.
    fn ended(&self) -> bool;
    /// The session runs quic-v1, directly or over TURN, not quic-derp-v1.
    fn is_quic_v1(&self) -> bool;
    /// End the session ([`crate::tunnel::quic_peer::AgentQuicPeer::end`] in
    /// production). Idempotent.
    fn end(&self);
}

impl KeptPeer for crate::tunnel::quic_peer::AgentQuicPeer {
    fn ended(&self) -> bool {
        self.accept_ended()
    }

    fn is_quic_v1(&self) -> bool {
        self.derp_pubkey_hex().is_none()
    }

    fn end(&self) {
        crate::tunnel::quic_peer::AgentQuicPeer::end(self);
    }
}

/// `tunnel-resume` in the hello's `AgentCaps.rpc`, and in every heartbeat that
/// re-announces the caps, exactly while the switch is on. Matched by equality
/// on both sides, as `rc-resume` is.
pub(crate) fn apply_tunnel_resume_word(_rpc: &mut Vec<String>, _on: bool) {}

/// What `rc:tunnel.resumed` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resumed {
    /// The switch is off: the frame is not this connection's to take.
    Ignored,
    /// The claim is settled: the session goes on serving, with no deadline.
    Settled,
    /// A live session the table does not hold as a claim: a repeated answer.
    Duplicate,
    /// A session this device no longer holds: the server is to hear
    /// `rc:tunnel.terminate`.
    NotHeld,
}

/// The exit's kept table, one per org loop (`signaling::run` owns it and
/// lends it to each connection).
pub(crate) struct KeptTunnels<P: KeptPeer> {
    survive: bool,
    reap: ReapSender,
    _peer: std::marker::PhantomData<P>,
}

impl<P: KeptPeer> KeptTunnels<P> {
    /// An empty table whose deadlines report on `reap`, the org loop's reap
    /// channel.
    pub(crate) fn new(reap: ReapSender) -> Self {
        Self {
            survive: false,
            reap,
            _peer: std::marker::PhantomData,
        }
    }

    /// A connection is up, with its switch read once. Returns the hello's
    /// claim.
    pub(crate) fn begin_connection(&mut self, survive: bool) -> Vec<ObjectId> {
        self.survive = survive;
        Vec::new()
    }

    /// `rc:agent.tunnel_resume_window`: this connection's window.
    pub(crate) fn set_window(&mut self, _secs: u32) -> Option<Duration> {
        None
    }

    /// This connection keeps what its next detach finds.
    pub(crate) fn keeps(&self) -> bool {
        false
    }

    /// What the hello claimed, for the connection's map.
    pub(crate) fn adopt(&mut self) -> Vec<(ObjectId, Arc<P>)> {
        Vec::new()
    }

    /// `rc:tunnel.resumed` for `session_id`.
    pub(crate) fn resumed(
        &mut self,
        _session_id: ObjectId,
        _live: &mut HashMap<ObjectId, Arc<P>>,
    ) -> Resumed {
        Resumed::Ignored
    }

    /// A terminate for `session_id`: whether the table held its claim.
    pub(crate) fn settle(
        &mut self,
        _session_id: ObjectId,
        _live: &HashMap<ObjectId, Arc<P>>,
    ) -> bool {
        false
    }

    /// The reap arm's look at `session_id`: whether to act on the report.
    pub(crate) fn reaped(
        &mut self,
        _session_id: ObjectId,
        _deadline: bool,
        _live: &HashMap<ObjectId, Arc<P>>,
    ) -> bool {
        true
    }

    /// The connection ended by `exit` (`None`: it skipped its arm). Whether
    /// the table took `live`; `false` leaves it to R3's park.
    pub(crate) fn detach(
        &mut self,
        _live: &mut HashMap<ObjectId, Arc<P>>,
        _exit: Option<ConnExit>,
    ) -> bool {
        false
    }

    /// A terminal arm ends every peer the table holds.
    pub(crate) fn end_all(&mut self, _live: &mut HashMap<ObjectId, Arc<P>>, _exit: ConnExit) {}

    /// `session_id` is kept, with no connection's claim on it yet.
    pub(crate) fn is_kept(&self, _session_id: ObjectId) -> bool {
        false
    }

    /// `session_id` is claimed on this connection and not yet answered.
    pub(crate) fn is_claimed(&self, _session_id: ObjectId) -> bool {
        false
    }

    /// The deadline of a session the table holds.
    pub(crate) fn deadline(&self, _session_id: ObjectId) -> Option<Instant> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_table::{ExitKind, WINDOW_CAP};
    use crate::tunnel::reap::{ReapSignal, TUNNEL_REAP_CAP, TunnelReap};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    /// A peer the table can keep, which counts its ends.
    #[derive(Default)]
    struct Fake {
        derp: bool,
        gone: AtomicBool,
        ends: AtomicUsize,
    }

    impl KeptPeer for Fake {
        fn ended(&self) -> bool {
            self.gone.load(Ordering::SeqCst)
        }

        fn is_quic_v1(&self) -> bool {
            !self.derp
        }

        fn end(&self) {
            self.ends.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn quic() -> Arc<Fake> {
        Arc::new(Fake::default())
    }

    fn derp() -> Arc<Fake> {
        Arc::new(Fake {
            derp: true,
            ..Fake::default()
        })
    }

    fn corpse() -> Arc<Fake> {
        let peer = quic();
        peer.gone.store(true, Ordering::SeqCst);
        peer
    }

    fn ends(peer: &Fake) -> usize {
        peer.ends.load(Ordering::SeqCst)
    }

    type Live = HashMap<ObjectId, Arc<Fake>>;

    const WINDOW: Duration = Duration::from_secs(60);

    fn table() -> (KeptTunnels<Fake>, mpsc::Receiver<TunnelReap>) {
        let (tx, rx) = mpsc::channel(TUNNEL_REAP_CAP);
        (KeptTunnels::new(tx), rx)
    }

    /// A connection with the switch on and the server's 60 s window.
    fn keeping(t: &mut KeptTunnels<Fake>) {
        t.begin_connection(true);
        t.set_window(60);
    }

    /// `peer` kept for `sid` by a connection that keeps and ends on a read
    /// error.
    fn kept(t: &mut KeptTunnels<Fake>, sid: ObjectId, peer: &Arc<Fake>) {
        keeping(t);
        let mut live = Live::from([(sid, Arc::clone(peer))]);
        t.detach(&mut live, Some(ConnExit::ReadError));
    }

    /// The next connection, its switch on: the hello's claim, and the map its
    /// claim fills before the first frame. With `window`, the server then
    /// announces one.
    fn reconnect(t: &mut KeptTunnels<Fake>, window: bool) -> (Vec<ObjectId>, Live) {
        let claim = t.begin_connection(true);
        let live: Live = t.adopt().into_iter().collect();
        if window {
            t.set_window(60);
        }
        (claim, live)
    }

    /// The timers' turn: the clock is paused, so time moves only when told.
    async fn timers() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    /// Nothing of `sid` is left in the table.
    fn gone(t: &KeptTunnels<Fake>, sid: ObjectId) -> bool {
        !t.is_kept(sid) && !t.is_claimed(sid) && t.deadline(sid).is_none()
    }

    /// FR-158 P3a — every way the exit's control socket ends
    /// (`ConnExit::ALL`), read as a table, for the switch and the window, with
    /// a session this connection opened and one an earlier connection kept
    /// and this one claimed. With the switch on and a window, a transient or
    /// net-change exit keeps the live quic-v1 peer until now plus the window,
    /// and a terminal one ends it. With either missing, the table takes
    /// nothing, for R3's park as before. A claim not yet answered keeps its
    /// own deadline, window or not, unless the exit is terminal.
    #[tokio::test(start_paused = true)]
    async fn every_exit_keeps_or_ends_the_exits_peers_as_its_kind_says() {
        for (survive, window) in [(true, true), (true, false), (false, true), (false, false)] {
            for exit in ConnExit::ALL {
                let row = format!("{exit:?}, switch {survive}, window {window}");
                let (mut t, _rx) = table();
                let (old, old_peer) = (ObjectId::new(), quic());
                kept(&mut t, old, &old_peer);
                let first_deadline = t.deadline(old);
                assert!(
                    first_deadline.is_some(),
                    "{row}: kept by the earlier connection"
                );
                t.begin_connection(survive);
                let mut live: Live = t.adopt().into_iter().collect();
                if window {
                    t.set_window(60);
                }
                let (new, new_peer) = (ObjectId::new(), quic());
                live.insert(new, Arc::clone(&new_peer));

                let took = t.detach(&mut live, Some(exit));

                let terminal = exit.kind() == ExitKind::Terminal;
                assert!(!live.contains_key(&old), "{row}: a claim leaves the map");
                if !survive || terminal {
                    assert_eq!(ends(&old_peer), 1, "{row}: what was kept ends");
                    assert!(gone(&t, old), "{row}");
                } else {
                    assert_eq!(ends(&old_peer), 0, "{row}");
                    assert!(t.is_kept(old), "{row}: the claim waits again");
                    assert_eq!(
                        t.deadline(old),
                        first_deadline,
                        "{row}: with its own deadline"
                    );
                }
                if !(survive && window) {
                    assert!(!took, "{row}: R3 parks what the table does not take");
                    assert!(live.contains_key(&new), "{row}");
                    assert_eq!(ends(&new_peer), 0, "{row}");
                    assert!(gone(&t, new), "{row}");
                    continue;
                }
                assert!(took, "{row}: the table takes the connection's peers");
                assert!(live.is_empty(), "{row}");
                if terminal {
                    assert_eq!(ends(&new_peer), 1, "{row}: a terminal exit ends it");
                    assert!(gone(&t, new), "{row}");
                } else {
                    assert_eq!(ends(&new_peer), 0, "{row}");
                    assert_eq!(
                        t.deadline(new),
                        Some(Instant::now() + WINDOW),
                        "{row}: kept until now plus the window"
                    );
                }
            }
        }
    }

    /// FR-158 P3a — a connection that ended without its exit arm (a `?`):
    /// with a window, every peer it attached ends; with none, the table takes
    /// nothing, for R3's park as before. A claim it had not seen answered keeps
    /// its own deadline either way, as FR-138's kept sessions do there.
    #[tokio::test(start_paused = true)]
    async fn a_stranded_exit_ends_the_peers_it_left() {
        for window in [true, false] {
            let (mut t, _rx) = table();
            let (old, old_peer) = (ObjectId::new(), quic());
            kept(&mut t, old, &old_peer);
            let deadline = t.deadline(old);
            assert!(deadline.is_some(), "window {window}: kept before");
            let (_, mut live) = reconnect(&mut t, window);
            let (new, new_peer) = (ObjectId::new(), quic());
            live.insert(new, Arc::clone(&new_peer));

            let took = t.detach(&mut live, None);

            assert_eq!(t.deadline(old), deadline, "window {window}");
            assert_eq!(ends(&old_peer), 0, "window {window}");
            assert!(!live.contains_key(&old), "window {window}");
            if window {
                assert!(took, "the table takes what the connection left");
                assert_eq!(ends(&new_peer), 1, "what it attached ends");
                assert!(gone(&t, new));
                assert!(live.is_empty());
            } else {
                assert!(!took);
                assert!(live.contains_key(&new), "R3 parks it, as before");
                assert_eq!(ends(&new_peer), 0);
            }
        }
    }

    /// FR-158 P3a — only a live quic-v1 session is kept: a quic-derp-v1 peer
    /// and a peer whose connection already ended end at the detach, and a kept
    /// peer whose connection ends while it waits ends at the next hello,
    /// unclaimed.
    #[tokio::test(start_paused = true)]
    async fn a_derp_peer_and_a_corpse_are_never_kept() {
        let (mut t, _rx) = table();
        keeping(&mut t);
        let (q, d, c) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let (qp, dp, cp) = (quic(), derp(), corpse());
        let mut live = Live::from([
            (q, Arc::clone(&qp)),
            (d, Arc::clone(&dp)),
            (c, Arc::clone(&cp)),
        ]);
        assert!(t.detach(&mut live, Some(ConnExit::ServerClosed)));
        assert!(t.is_kept(q), "a live quic-v1 peer is kept");
        for (sid, peer, what) in [
            (d, &dp, "a quic-derp-v1 peer"),
            (c, &cp, "a peer whose connection ended"),
        ] {
            assert!(gone(&t, sid), "{what} is not kept");
            assert_eq!(ends(peer), 1, "{what} ends");
        }
        qp.gone.store(true, Ordering::SeqCst);
        let (claim, live) = reconnect(&mut t, true);
        assert!(
            claim.is_empty(),
            "a peer whose connection ended is not claimed"
        );
        assert!(live.is_empty());
        assert_eq!(ends(&qp), 1, "it ends at the next hello");
        assert!(gone(&t, q));
    }

    /// FR-158 P3a — a kept peer ends at its deadline with no control socket
    /// up, and only then does the org loop hear of it. The next connection
    /// neither claims it nor ends it again.
    #[tokio::test(start_paused = true)]
    async fn a_kept_peer_ends_at_its_deadline_with_no_control_socket() {
        let (mut t, mut rx) = table();
        let (sid, peer) = (ObjectId::new(), quic());
        kept(&mut t, sid, &peer);
        assert!(t.is_kept(sid), "kept for the window");
        tokio::time::advance(WINDOW - Duration::from_secs(1)).await;
        timers().await;
        assert_eq!(ends(&peer), 0, "not before its deadline");
        assert!(rx.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(2)).await;
        timers().await;
        assert_eq!(ends(&peer), 1, "ended at its deadline, with no socket up");
        assert_eq!(
            rx.try_recv().ok(),
            Some(TunnelReap {
                session_id: sid,
                signal: ReapSignal::KeptDeadline,
            }),
            "then the loop hears of it"
        );
        let (claim, live) = reconnect(&mut t, true);
        assert!(claim.is_empty());
        assert!(live.is_empty());
        assert_eq!(ends(&peer), 1, "ended once");
        assert!(gone(&t, sid));
    }

    /// FR-158 P3a — FR-138's M3: a kept session's deadline is set once, at its
    /// first detach. A connection that claims it and ends with no window puts
    /// it back with that deadline, and so does one with a window that ends
    /// before the answer.
    #[tokio::test(start_paused = true)]
    async fn a_kept_deadline_is_set_once_and_survives_a_reconnect_without_a_window() {
        let (mut t, _rx) = table();
        let (sid, peer) = (ObjectId::new(), quic());
        kept(&mut t, sid, &peer);
        let deadline = t.deadline(sid).expect("kept, with a deadline");
        assert_eq!(deadline, Instant::now() + WINDOW);

        tokio::time::advance(Duration::from_secs(10)).await;
        let (claim, mut live) = reconnect(&mut t, false);
        assert_eq!(claim, vec![sid]);
        assert!(
            !t.detach(&mut live, Some(ConnExit::ReadError)),
            "no window: the table takes nothing new"
        );
        assert!(live.is_empty(), "the claim left the map");
        assert_eq!(t.deadline(sid), Some(deadline), "its deadline did not move");

        tokio::time::advance(Duration::from_secs(10)).await;
        let (claim, mut live) = reconnect(&mut t, true);
        assert_eq!(claim, vec![sid]);
        assert!(t.detach(&mut live, Some(ConnExit::RxDeadline)));
        assert_eq!(
            t.deadline(sid),
            Some(deadline),
            "set once, at the first detach"
        );

        tokio::time::advance(deadline - Instant::now() + Duration::from_millis(1)).await;
        timers().await;
        assert_eq!(ends(&peer), 1, "and it ends at that deadline");
    }

    /// FR-158 P3a — the hello claims each kept session once, oldest session
    /// id first, at most 256 (the server reads no more); the device ends the
    /// rest itself.
    #[tokio::test(start_paused = true)]
    async fn the_hello_claims_every_kept_exit_session_once_at_most_256_and_ends_the_rest() {
        let (mut t, _rx) = table();
        keeping(&mut t);
        let peers: Vec<(ObjectId, Arc<Fake>)> = (0..MAX_CLAIMS + 44)
            .map(|_| (ObjectId::new(), quic()))
            .collect();
        let mut live: Live = peers.iter().map(|(s, p)| (*s, Arc::clone(p))).collect();
        assert!(t.detach(&mut live, Some(ConnExit::KeepaliveUnanswered)));

        let claim = t.begin_connection(true);

        let mut oldest: Vec<ObjectId> = peers.iter().map(|(s, _)| *s).collect();
        oldest.sort();
        assert_eq!(
            claim,
            oldest[..MAX_CLAIMS].to_vec(),
            "each once, oldest first, at most 256"
        );
        for (sid, peer) in &peers {
            let claimed = claim.contains(sid);
            assert_eq!(ends(peer), usize::from(!claimed), "{sid}");
            assert_eq!(t.is_kept(*sid), claimed, "{sid}");
        }
    }

    /// FR-158 P3a — what the hello claimed is in the connection's map before
    /// the loop reads its first frame, so a forward the server releases for
    /// the session finds its peer before `rc:tunnel.resumed` arrives.
    #[tokio::test(start_paused = true)]
    async fn an_adopted_peer_serves_a_forward_before_its_resumed_answer() {
        let (mut t, _rx) = table();
        let (sid, peer) = (ObjectId::new(), quic());
        kept(&mut t, sid, &peer);
        assert_eq!(t.begin_connection(true), vec![sid]);
        let mut map = Live::new();
        for (sid, adopted) in t.adopt() {
            map.insert(sid, adopted);
        }
        let found = map
            .get(&sid)
            .expect("a forward's lookup finds the session's peer");
        assert!(Arc::ptr_eq(found, &peer), "the peer the session kept");
        assert!(t.is_claimed(sid), "while its claim is unanswered");
        assert_eq!(ends(&peer), 0);
    }

    /// FR-158 P3a — `rc:tunnel.resumed` settles the claim whether it comes
    /// before the window or after it: the session goes on serving, with no
    /// deadline.
    #[tokio::test(start_paused = true)]
    async fn resumed_before_the_window_and_after_it_both_settle_the_claim() {
        for window_first in [false, true] {
            let (mut t, mut rx) = table();
            let (sid, peer) = (ObjectId::new(), quic());
            kept(&mut t, sid, &peer);
            t.begin_connection(true);
            let mut live: Live = t.adopt().into_iter().collect();
            if window_first {
                t.set_window(60);
            }
            assert_eq!(
                t.resumed(sid, &mut live),
                Resumed::Settled,
                "window first: {window_first}"
            );
            if !window_first {
                t.set_window(60);
            }
            assert!(gone(&t, sid), "window first: {window_first}");
            assert!(live.contains_key(&sid), "it goes on serving");
            assert_eq!(
                t.resumed(sid, &mut live),
                Resumed::Duplicate,
                "a second answer finds it live"
            );
            tokio::time::advance(WINDOW * 2).await;
            timers().await;
            assert_eq!(ends(&peer), 0, "a settled claim has no deadline");
            assert!(rx.try_recv().is_err());
        }
    }

    /// FR-158 P3a — every way out of the table ends the peer, once: never a
    /// drop, never a close alone.
    #[tokio::test(start_paused = true)]
    async fn every_way_out_of_the_kept_table_ends_the_peer() {
        let once = |peer: &Fake, t: &KeptTunnels<Fake>, sid: ObjectId, way: &str| {
            assert_eq!(ends(peer), 1, "{way}: the peer ends, once");
            assert!(gone(t, sid), "{way}: and leaves the table");
        };

        {
            // Its deadline, with no socket up.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            assert!(t.is_kept(sid), "kept");
            tokio::time::advance(WINDOW + Duration::from_secs(1)).await;
            timers().await;
            t.begin_connection(true);
            once(&p, &t, sid, "its deadline");
        }
        {
            // Its deadline while its claim waits for an answer that comes late.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            let (_, mut live) = reconnect(&mut t, true);
            tokio::time::advance(WINDOW + Duration::from_secs(1)).await;
            timers().await;
            assert_eq!(t.resumed(sid, &mut live), Resumed::NotHeld, "too late");
            assert!(!live.contains_key(&sid));
            once(&p, &t, sid, "a claim past its deadline");
        }
        {
            // A terminal exit, the claim waiting.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            let (_, mut live) = reconnect(&mut t, true);
            t.detach(&mut live, Some(ConnExit::Sleep));
            once(&p, &t, sid, "a sleep");
        }
        {
            // A terminal arm (a goodbye): the claim leaves the map first, so
            // the arm's own end of the map does not end it again.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            let (_, mut live) = reconnect(&mut t, true);
            t.end_all(&mut live, ConnExit::Goodbye);
            for peer in live.values() {
                peer.end();
            }
            once(&p, &t, sid, "a goodbye");
        }
        {
            // A refused claim whose peer the map no longer holds.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            let (_, mut live) = reconnect(&mut t, true);
            live.remove(&sid);
            assert!(t.settle(sid, &live), "the table held its claim");
            once(&p, &t, sid, "a refused claim");
        }
        {
            // A peer whose connection ended while it was kept.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            p.gone.store(true, Ordering::SeqCst);
            reconnect(&mut t, true);
            once(&p, &t, sid, "a peer whose connection ended");
        }
        {
            // The switch read off at the next connection.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            t.begin_connection(false);
            once(&p, &t, sid, "the switch off");
        }
        {
            // The claim past 256.
            let (mut t, _rx) = table();
            keeping(&mut t);
            let peers: Vec<(ObjectId, Arc<Fake>)> = (0..=MAX_CLAIMS)
                .map(|_| (ObjectId::new(), quic()))
                .collect();
            let mut live: Live = peers.iter().map(|(s, p)| (*s, Arc::clone(p))).collect();
            t.detach(&mut live, Some(ConnExit::ReadError));
            t.begin_connection(true);
            let (newest, p) = peers.iter().max_by_key(|(s, _)| *s).unwrap();
            once(p, &t, *newest, "the claim past 256");
        }
        {
            // The org loop's end, a session waiting with no socket up.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            assert!(t.is_kept(sid), "kept");
            drop(t);
            assert_eq!(ends(&p), 1, "the loop's end, the session waiting");
        }
        {
            // The org loop's end with a connection cut short, the claim
            // unanswered.
            let (mut t, _rx) = table();
            let (sid, p) = (ObjectId::new(), quic());
            kept(&mut t, sid, &p);
            let (_, live) = reconnect(&mut t, true);
            assert!(t.is_claimed(sid), "claimed");
            drop(t);
            drop(live);
            assert_eq!(ends(&p), 1, "the loop's end, the claim unanswered");
        }
    }

    /// FR-158 P3a — a window is ignored while the switch is off, and the table
    /// takes nothing. On a connection whose switch is on the same frame opens
    /// the window, capped at 120 s; 0 withdraws it, and each connection starts
    /// with none.
    #[tokio::test(start_paused = true)]
    async fn a_window_is_ignored_with_the_switch_off() {
        let (mut t, _rx) = table();
        assert!(t.begin_connection(false).is_empty());
        assert_eq!(t.set_window(60), None, "ignored with the switch off");
        assert!(!t.keeps());
        let (sid, peer) = (ObjectId::new(), quic());
        let mut live = Live::from([(sid, Arc::clone(&peer))]);
        assert!(
            !t.detach(&mut live, Some(ConnExit::ReadError)),
            "R3's park, as before"
        );
        assert!(live.contains_key(&sid));
        assert_eq!(ends(&peer), 0);
        assert!(gone(&t, sid));

        t.begin_connection(true);
        assert_eq!(t.set_window(60), Some(WINDOW), "the switch on: taken");
        assert!(t.keeps());
        assert_eq!(t.set_window(600), Some(WINDOW_CAP), "capped");
        assert_eq!(t.set_window(0), None, "withdrawn");
        assert!(!t.keeps());
        t.set_window(60);
        t.begin_connection(true);
        assert!(!t.keeps(), "each connection starts with no window");
    }

    /// FR-158 P3a — `tunnel-resume` is said once while the switch is on and
    /// not at all while it is off, by equality: a word that only starts like
    /// it is another word.
    #[test]
    fn the_tunnel_resume_word_follows_the_switch_by_equality() {
        let mut rpc = vec!["rc-resume".to_string(), "tunnel-resume-v2".to_string()];
        apply_tunnel_resume_word(&mut rpc, true);
        apply_tunnel_resume_word(&mut rpc, true);
        assert_eq!(
            rpc.iter().filter(|w| *w == "tunnel-resume").count(),
            1,
            "said once: {rpc:?}"
        );
        apply_tunnel_resume_word(&mut rpc, false);
        assert_eq!(rpc, vec!["rc-resume", "tunnel-resume-v2"]);
    }
}
