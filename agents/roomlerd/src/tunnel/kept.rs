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

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::RpcCap;
use tokio::time::Instant;
use tracing::{debug, info};

use crate::session_table::{ConnExit, ExitKind, WINDOW_CAP};
use crate::tunnel::reap::{ReapSender, ReapSignal, TunnelReap};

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
pub(crate) fn apply_tunnel_resume_word(rpc: &mut Vec<String>, on: bool) {
    let word = RpcCap::TunnelResume.wire();
    if !on {
        rpc.retain(|w| w != word);
    } else if !rpc.iter().any(|w| w == word) {
        rpc.push(word.to_string());
    }
}

/// What `rc:tunnel.resumed` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resumed {
    /// The switch is off: the frame is not this connection's to take.
    Ignored,
    /// The claim is settled: the session goes on, with no deadline.
    Settled,
    /// A live session the table does not hold as a claim: a repeated answer.
    Duplicate,
    /// A session this device no longer holds: the server is to hear
    /// `rc:tunnel.terminate`.
    NotHeld,
}

/// One session's peer, kept or claimed, with its deadline and the timer that
/// ends it there.
struct Kept<P: KeptPeer> {
    peer: Arc<P>,
    deadline: Instant,
    /// Ends the peer at the deadline, then reports `KeptDeadline` on the org
    /// loop's reap channel. Aborted when the entry goes.
    timer: tokio::task::JoinHandle<()>,
    /// Set by the timer once it has ended the peer.
    fired: Arc<AtomicBool>,
}

impl<P: KeptPeer> Kept<P> {
    fn new(session_id: ObjectId, peer: Arc<P>, deadline: Instant, reap: &ReapSender) -> Self {
        let fired = Arc::new(AtomicBool::new(false));
        let timer = tokio::spawn({
            let (peer, fired, reap) = (Arc::clone(&peer), Arc::clone(&fired), reap.clone());
            async move {
                tokio::time::sleep_until(deadline).await;
                // No answer to its claim by its deadline: the session ends
                // here, whether or not a control socket is up, and only then
                // does the org loop hear of it.
                peer.end();
                fired.store(true, Ordering::Release);
                info!(%session_id, "tunnel session kept to its deadline with no answer to its claim: ended (FR-158)");
                let _ = reap
                    .send(TunnelReap {
                        session_id,
                        signal: ReapSignal::KeptDeadline,
                    })
                    .await;
            }
        });
        Self {
            peer,
            deadline,
            timer,
            fired,
        }
    }

    /// Past its deadline, or its connection gone: it cannot be claimed.
    fn lapsed(&self, now: Instant) -> Option<&'static str> {
        if self.deadline <= now || self.fired.load(Ordering::Acquire) {
            Some("deadline")
        } else if self.peer.ended() {
            Some("connection_ended")
        } else {
            None
        }
    }

    /// The entry leaves the table: its peer ends, unless its timer already
    /// ended it. The timer stops first, so the two never both end it.
    fn end(self) {
        self.timer.abort();
        if !self.fired.load(Ordering::Acquire) {
            self.peer.end();
        }
    }
}

impl<P: KeptPeer> Drop for Kept<P> {
    fn drop(&mut self) {
        self.timer.abort();
    }
}

/// `live`'s entry for `session_id`, taken out when it is `peer` itself.
fn take_held<P: KeptPeer>(
    live: &mut HashMap<ObjectId, Arc<P>>,
    session_id: ObjectId,
    peer: &Arc<P>,
) {
    if held(live, session_id, peer) {
        live.remove(&session_id);
    }
}

/// `live` holds `peer` itself for `session_id`.
fn held<P: KeptPeer>(
    live: &HashMap<ObjectId, Arc<P>>,
    session_id: ObjectId,
    peer: &Arc<P>,
) -> bool {
    live.get(&session_id).is_some_and(|h| Arc::ptr_eq(h, peer))
}

/// The exit's kept table, one per org loop (`signaling::run` owns it and
/// lends it to each connection).
///
/// Between connections every session it holds waits in `away`. A connection
/// claims them in its hello and moves them into its map before its first
/// frame, each into `claimed` with its deadline, until `rc:tunnel.resumed`
/// settles it. No lock: the org loop owns the table, and each timer holds
/// only its own peer.
pub(crate) struct KeptTunnels<P: KeptPeer> {
    /// The switch as this connection read it.
    survive: bool,
    /// This connection's window: `None` until the server announces one.
    window: Option<Duration>,
    /// Kept, and not claimed by a connection that is up. Oldest session id
    /// first, the claim's order.
    away: BTreeMap<ObjectId, Kept<P>>,
    /// Claimed on this connection, in its map, waiting for the answer.
    claimed: HashMap<ObjectId, Kept<P>>,
    /// Where a deadline reports: the org loop's reap channel.
    reap: ReapSender,
}

impl<P: KeptPeer> KeptTunnels<P> {
    /// An empty table whose deadlines report on `reap`, the org loop's reap
    /// channel.
    pub(crate) fn new(reap: ReapSender) -> Self {
        Self {
            survive: false,
            window: None,
            away: BTreeMap::new(),
            claimed: HashMap::new(),
            reap,
        }
    }

    /// A connection is up, with its switch read once. Its window starts
    /// unannounced. What can no longer be claimed ends here: everything with
    /// the switch off, and else each session past its deadline or whose
    /// connection ended, and each past the first [`MAX_CLAIMS`]. Returns the
    /// hello's claim: every session left, each once, oldest first.
    pub(crate) fn begin_connection(&mut self, survive: bool) -> Vec<ObjectId> {
        self.survive = survive;
        self.window = None;
        // A claim the last connection left (none: each exit puts its claims
        // back or ends them) waits again.
        for (sid, kept) in self.claimed.drain() {
            self.away.insert(sid, kept);
        }
        let now = Instant::now();
        let ending: Vec<(ObjectId, &'static str)> = self
            .away
            .iter()
            .filter_map(|(sid, kept)| {
                let why = if survive {
                    kept.lapsed(now)
                } else {
                    Some("switch_off")
                };
                why.map(|why| (*sid, why))
            })
            .collect();
        for (sid, why) in ending {
            if let Some(kept) = self.away.remove(&sid) {
                info!(session_id = %sid, why, "kept tunnel session ended before its claim (FR-158)");
                kept.end();
            }
        }
        while self.away.len() > MAX_CLAIMS {
            let Some((sid, kept)) = self.away.pop_last() else {
                break;
            };
            info!(session_id = %sid, cap = MAX_CLAIMS, "kept tunnel session past the claim's cap: ended (FR-158)");
            kept.end();
        }
        self.away.keys().copied().collect()
    }

    /// `rc:agent.tunnel_resume_window`: this connection's window, capped at
    /// two minutes, or `None` when withdrawn (0). Ignored with the switch off.
    /// It decides only what the next detach keeps.
    pub(crate) fn set_window(&mut self, secs: u32) -> Option<Duration> {
        if !self.survive {
            debug!(
                secs,
                "tunnel: a resume window for a device whose switch is off; ignored (FR-158)"
            );
            return None;
        }
        self.window = (secs > 0).then(|| Duration::from_secs(u64::from(secs)).min(WINDOW_CAP));
        info!(
            secs,
            kept_s = self.window.map(|w| w.as_secs()),
            "tunnel: the server announced a resume window (FR-158)"
        );
        self.window
    }

    /// What the hello claimed, for the connection's map: each session moves
    /// to `claimed` with its own deadline. One that lapsed since the hello
    /// ends instead.
    pub(crate) fn adopt(&mut self) -> Vec<(ObjectId, Arc<P>)> {
        let now = Instant::now();
        let mut adopted = Vec::with_capacity(self.away.len());
        while let Some((sid, kept)) = self.away.pop_first() {
            if let Some(why) = kept.lapsed(now) {
                info!(session_id = %sid, why, "kept tunnel session ended before its claim (FR-158)");
                kept.end();
                continue;
            }
            adopted.push((sid, Arc::clone(&kept.peer)));
            self.claimed.insert(sid, kept);
        }
        if !adopted.is_empty() {
            info!(
                count = adopted.len(),
                "tunnel: claimed sessions back in the connection's map, waiting for their answer (FR-158)"
            );
        }
        adopted
    }

    /// `rc:tunnel.resumed` for `session_id`, taken while the switch is on
    /// whether or not the window has arrived. A claim in time is settled: its
    /// timer stops and the session goes on. A claim whose deadline came
    /// first leaves `live` and ends, and is no longer held.
    pub(crate) fn resumed(
        &mut self,
        session_id: ObjectId,
        live: &mut HashMap<ObjectId, Arc<P>>,
    ) -> Resumed {
        if !self.survive {
            debug!(%session_id, "rc:tunnel.resumed with the switch off; ignored (FR-158)");
            return Resumed::Ignored;
        }
        match self.claimed.remove(&session_id) {
            Some(kept) if kept.lapsed(Instant::now()).is_none() => {
                info!(%session_id, "tunnel session resumed (FR-158)");
                Resumed::Settled
            }
            Some(kept) => {
                info!(%session_id, "rc:tunnel.resumed after the session's deadline: ended (FR-158)");
                take_held(live, session_id, &kept.peer);
                kept.end();
                Resumed::NotHeld
            }
            None if live.contains_key(&session_id) => {
                debug!(%session_id, "rc:tunnel.resumed for a live session again (FR-158)");
                Resumed::Duplicate
            }
            None => {
                info!(%session_id, "rc:tunnel.resumed for a session this device no longer holds (FR-158)");
                Resumed::NotHeld
            }
        }
    }

    /// A terminate for `session_id`: its claim, if the table holds one,
    /// leaves the table, and the caller's terminate ends the session. Returns
    /// whether it held one. A claim whose peer `live` no longer holds ends
    /// here.
    pub(crate) fn settle(
        &mut self,
        session_id: ObjectId,
        live: &HashMap<ObjectId, Arc<P>>,
    ) -> bool {
        let Some(kept) = self.claimed.remove(&session_id) else {
            return false;
        };
        if !held(live, session_id, &kept.peer) {
            kept.end();
        }
        true
    }

    /// The reap arm's look at `session_id`, before it takes the session from
    /// `live`: its claim, if any, leaves the table, the arm reaping its peer.
    /// Returns whether the arm acts on the report: every report but a
    /// deadline's whose claim was settled, ended or replaced meanwhile.
    pub(crate) fn reaped(
        &mut self,
        session_id: ObjectId,
        deadline: bool,
        live: &HashMap<ObjectId, Arc<P>>,
    ) -> bool {
        let Some(kept) = self.claimed.remove(&session_id) else {
            return !deadline;
        };
        if held(live, session_id, &kept.peer) {
            return true;
        }
        kept.end();
        !deadline
    }

    /// The connection ended by `exit` (`None`: one that skipped its arm).
    ///
    /// What it claimed leaves `live` and waits again with its own deadline,
    /// window or not (FR-138's M3), unless the exit is terminal or the
    /// session's connection ended: then it ends, and a terminal exit ends
    /// whatever else the table holds too. While this connection keeps (the
    /// switch on and a window), the table then takes the rest of `live`: a
    /// transient or net-change exit keeps each live quic-v1 peer until now
    /// plus the window and ends every other, and a terminal exit, or one that
    /// skipped its arm, ends them all. Returns whether it took `live`;
    /// `false` leaves the rest to R3's park, as before.
    pub(crate) fn detach(
        &mut self,
        live: &mut HashMap<ObjectId, Arc<P>>,
        exit: Option<ConnExit>,
    ) -> bool {
        let terminal = exit.is_some_and(|e| e.kind() == ExitKind::Terminal);
        let label = exit.map_or("connection_ended", ConnExit::label);
        for (sid, kept) in self.claimed.drain() {
            take_held(live, sid, &kept.peer);
            if terminal || kept.peer.ended() {
                info!(session_id = %sid, exit = label, "claimed tunnel session ended at the control socket's loss (FR-158)");
                kept.end();
            } else {
                self.away.insert(sid, kept);
            }
        }
        if terminal {
            for (sid, kept) in std::mem::take(&mut self.away) {
                info!(session_id = %sid, exit = label, "kept tunnel session ended at a terminal exit (FR-158)");
                kept.end();
            }
        }
        let Some(window) = self.window.filter(|_| self.survive) else {
            return false;
        };
        let keep = exit.is_some() && !terminal;
        let deadline = Instant::now() + window;
        for (sid, peer) in live.drain() {
            if keep && peer.is_quic_v1() && !peer.ended() {
                info!(
                    session_id = %sid,
                    exit = label,
                    window_s = window.as_secs(),
                    "tunnel session detached: kept until the server answers its claim, for the window at most (FR-158)"
                );
                let kept = Kept::new(sid, peer, deadline, &self.reap);
                self.away.insert(sid, kept);
            } else {
                let why = if exit.is_none() {
                    "no_exit_arm"
                } else if terminal {
                    "terminal"
                } else if !peer.is_quic_v1() {
                    "not_quic_v1"
                } else {
                    "connection_ended"
                };
                info!(session_id = %sid, exit = label, why, "tunnel session ended at the control socket's loss: not kept (FR-158)");
                peer.end();
            }
        }
        true
    }

    /// A terminal arm (a shutdown, a goodbye, a key rotation): every peer the
    /// table holds ends. Each claimed one leaves `live` first, so the arm's own
    /// end of `live` ends each other peer once.
    pub(crate) fn end_all(&mut self, live: &mut HashMap<ObjectId, Arc<P>>, exit: ConnExit) {
        let count = self.claimed.len() + self.away.len();
        for (sid, kept) in self.claimed.drain() {
            take_held(live, sid, &kept.peer);
            kept.end();
        }
        for (_, kept) in std::mem::take(&mut self.away) {
            kept.end();
        }
        if count > 0 {
            info!(
                count,
                exit = exit.label(),
                "kept tunnel sessions ended at a terminal exit (FR-158)"
            );
        }
    }

    /// `session_id` is kept, with no connection's claim on it yet. The cells'.
    #[cfg(test)]
    pub(crate) fn is_kept(&self, session_id: ObjectId) -> bool {
        self.away.contains_key(&session_id)
    }

    /// `session_id` is claimed on this connection and not yet answered. The
    /// cells'.
    #[cfg(test)]
    pub(crate) fn is_claimed(&self, session_id: ObjectId) -> bool {
        self.claimed.contains_key(&session_id)
    }

    /// The deadline of a session the table holds. The cells'.
    #[cfg(test)]
    pub(crate) fn deadline(&self, session_id: ObjectId) -> Option<Instant> {
        self.away
            .get(&session_id)
            .or_else(|| self.claimed.get(&session_id))
            .map(|kept| kept.deadline)
    }
}

/// What the table holds ends with the org loop, however the loop ends: a
/// return, a `?`, or its task dropped. No connection comes back to claim it.
impl<P: KeptPeer> Drop for KeptTunnels<P> {
    fn drop(&mut self) {
        let count = self.claimed.len() + self.away.len();
        for (_, kept) in self.claimed.drain() {
            kept.end();
        }
        for (_, kept) in std::mem::take(&mut self.away) {
            kept.end();
        }
        if count > 0 {
            info!(
                count,
                "kept tunnel sessions ended with their org loop (FR-158)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::reap::TUNNEL_REAP_CAP;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::mpsc;

    impl<P: KeptPeer> KeptTunnels<P> {
        /// This connection keeps what its next detach finds: the switch is on
        /// and a window is announced.
        fn keeps(&self) -> bool {
            self.survive && self.window.is_some()
        }
    }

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

    /// FR-158 P3a — a hand-over (FR-22 P5b) is a net-change exit: with a
    /// window, every session the old socket held is kept, a claim it had not
    /// seen answered included, and the new socket's hello claims each of them,
    /// so the server's registration read ends none.
    #[tokio::test(start_paused = true)]
    async fn a_hand_over_claims_what_the_old_socket_held() {
        let (mut t, _rx) = table();
        let (old, old_peer) = (ObjectId::new(), quic());
        kept(&mut t, old, &old_peer);
        let (claim, mut live) = reconnect(&mut t, true);
        assert_eq!(claim, vec![old], "claimed once already");
        let (new, new_peer) = (ObjectId::new(), quic());
        live.insert(new, Arc::clone(&new_peer));

        assert!(t.detach(&mut live, Some(ConnExit::Handover)));

        assert!(live.is_empty(), "the old socket's map is left empty");
        let mut held = vec![old, new];
        held.sort();
        assert_eq!(
            t.begin_connection(true),
            held,
            "the new socket's hello claims every session the old one held"
        );
        let live: Live = t.adopt().into_iter().collect();
        assert!(live.contains_key(&old) && live.contains_key(&new));
        assert_eq!(ends(&old_peer) + ends(&new_peer), 0, "none ended");
    }

    /// FR-158 P3a — each org loop owns its table: one org's window keeps that
    /// org's sessions only, and another org's hello claims none of them.
    #[tokio::test(start_paused = true)]
    async fn each_org_loops_table_keeps_and_claims_only_its_own_sessions() {
        let ((mut a, _ra), (mut b, _rb)) = (table(), table());
        keeping(&mut a);
        // Org B's switch is on, and its server announced no window.
        b.begin_connection(true);
        let (sa, pa) = (ObjectId::new(), quic());
        let (sb, pb) = (ObjectId::new(), quic());
        let mut live_a = Live::from([(sa, Arc::clone(&pa))]);
        let mut live_b = Live::from([(sb, Arc::clone(&pb))]);

        assert!(a.detach(&mut live_a, Some(ConnExit::ReadError)), "A keeps");
        assert!(
            !b.detach(&mut live_b, Some(ConnExit::ReadError)),
            "B takes nothing, for R3's park"
        );
        assert!(live_b.contains_key(&sb));

        assert!(b.begin_connection(true).is_empty(), "B claims none of A's");
        assert_eq!(a.begin_connection(true), vec![sa], "A claims its own");
        assert_eq!(ends(&pa) + ends(&pb), 0, "none ended");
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
