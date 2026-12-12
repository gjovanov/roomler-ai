// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Agent-side answerer for the `roomler` WebRTC handshake.
//!
//! Mirror of `roomler-cli`'s offerer-side [`TunnelPeer`] usage —
//! same crate type, just the answerer half of the handshake. One
//! `AgentTunnelPeer` per active tunnel session (server-issued
//! `tunnel_session_id`).
//!
//! Lifecycle:
//!
//! 1. Server emits `ServerMsg::TunnelSdpOffer { session_id, sdp }`.
//!    Agent's signaling loop calls
//!    [`AgentTunnelPeer::accept_offer`] which constructs the peer,
//!    installs the ICE-candidate forwarder, sets remote-describe,
//!    generates the answer, and returns it for the caller to ship
//!    as `ClientMsg::TunnelSdpAnswer`.
//! 2. Server trickles ICE via `ServerMsg::TunnelIce`. Agent calls
//!    [`AgentTunnelPeer::add_remote_ice`] for each.
//! 3. The DC pool opens (both ends pre-negotiated identical stream
//!    ids). A background task `await`s
//!    [`tunnel_core::transport::webrtc_dc::TunnelPeer::wait_pool_open`],
//!    then installs a [`FlowDemux`] on each DC and parks them in the
//!    `flow_demuxes` field so the acceptor can register per-flow
//!    mailboxes.
//! 4. Server emits `ServerMsg::TcpForwardForward` for each new flow.
//!    `crate::tunnel::acceptor::handle_forward_request` consults the
//!    ACL, dials dst, calls [`AgentTunnelPeer::register_flow`] to
//!    bind the flow to a DC, and spawns
//!    `tunnel_core::forward::run_flow` to drive the bytes.
//! 5. Either side tears down the tunnel via `TunnelTerminate` →
//!    [`AgentTunnelPeer::close`] drops every flow + DC.
//! 6. Or the client is simply gone (#1754): the peer reports it on the
//!    org loop's [`super::reap`] channel — a pool DC's `on_close` within
//!    milliseconds of a clean remote close, the peer connection's
//!    `Failed` ~30 s into silence — and the loop's reap arm removes and
//!    closes it exactly as a terminate would have.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::{ClientMsg, IceServer};
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, info, warn};
use tunnel_core::forward::{FlowCancel, FlowCanceller, FlowDemux};
use tunnel_core::transport::webrtc_dc::{Gather, PeerError, TunnelPeer};
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;

use super::reap::{self, ReapSender, ReapSignal, TunnelReap};

/// Per-session answerer state. Cheap to construct (it just wraps the
/// peer) — heavy work happens inside [`accept_offer`] and the
/// background `wait_pool_open` task.
pub struct AgentTunnelPeer {
    session_id: ObjectId,
    peer: Arc<TunnelPeer>,
    /// `FlowDemux` per DC index. Populated by the `wait_pool_open`
    /// task once every DC reaches `open`. Empty until then.
    flow_demuxes: Arc<Mutex<Vec<FlowDemux>>>,
    /// Resolves once the pool is fully open and `flow_demuxes` is
    /// populated. Cloned out via [`pool_ready`] so the acceptor can
    /// wait for it before serving the first flow.
    pool_ready: Arc<tokio::sync::Notify>,
    /// #2129 — ends this peer's live flows when the peer is closed. Every
    /// flow `run_flow`-driven by the acceptor holds a handle onto it; a flow
    /// whose app/target is idle cannot end on its own when the session goes
    /// away (its DC pins the mailbox sender), so [`close`](Self::close) fires
    /// this so the flow stops and frees its dst socket + DC reference.
    flow_canceller: FlowCanceller,
}

impl AgentTunnelPeer {
    /// Build the peer + accept the SDP offer + generate an SDP answer
    /// in one step. `ice_servers` is forwarded verbatim from the
    /// server's `TunnelOpened` (the server collects them centrally).
    /// `outbound_tx` is the agent's WS outbound channel — the peer
    /// uses it to trickle local ICE candidates back to the server.
    /// `reap_tx` is the org loop's [`super::reap`] channel — where the
    /// peer reports that its client is gone (#1754). `gather` is where the
    /// peer gathers its host candidates: the loop passes its `OrgCtx`'s
    /// `rc_gather`, every interface in production, and a test in another
    /// crate `Gather::LoopbackOnly` (#4631).
    pub async fn accept_offer(
        session_id: ObjectId,
        offer_sdp: &str,
        ice_servers: Vec<IceServer>,
        outbound_tx: mpsc::Sender<ClientMsg>,
        reap_tx: ReapSender,
        gather: Gather,
    ) -> Result<(Self, String), PeerError> {
        let rtc_ice_servers: Vec<RTCIceServer> = ice_servers
            .into_iter()
            .map(|s| RTCIceServer {
                urls: s.urls,
                username: s.username.unwrap_or_default(),
                credential: s.credential.unwrap_or_default(),
            })
            .collect();
        // #4500, #4631 — where the loop says, and loopback in this crate's
        // tests whatever it says.
        let peer =
            Arc::new(TunnelPeer::new_with(rtc_ice_servers, crate::test_net::gather(gather)).await?);

        // Trickle local candidates → outbound channel as
        // `rc:tunnel.ice`. Drop is fine on a closed channel — means
        // the WS is gone, and the next state transition will tear
        // the peer down.
        {
            let outbound = outbound_tx.clone();
            peer.on_local_ice_candidate(move |c| {
                let outbound = outbound.clone();
                Box::pin(async move {
                    let Some(c) = c else {
                        return;
                    };
                    let init = match c.to_json() {
                        Ok(i) => i,
                        Err(e) => {
                            warn!(%e, "local candidate to_json failed");
                            return;
                        }
                    };
                    let candidate = match serde_json::to_value(&init) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!(%e, "local candidate serialise failed");
                            return;
                        }
                    };
                    if let Err(e) = outbound
                        .send(ClientMsg::TunnelIce {
                            session_id,
                            candidate,
                        })
                        .await
                    {
                        debug!(%session_id, %e, "tunnel ICE trickle dropped (channel closed)");
                    }
                })
            });
        }

        // #1754 — the agent's OWN observation that the client is gone,
        // independent of any terminate the client or the server sends.
        // Nothing else removes a peer from the loop's session map, so a
        // client that never sent its terminate (an older CLI, a crash, a
        // network that vanished) used to leave the peer — every ICE
        // socket, the whole DC pool — in the map for the life of the WS.
        //
        // Two signals, one fast and one certain:
        //  * a pool DC's `on_close`: the remote closed its peer cleanly and
        //    every channel's read loop hit EOF, within milliseconds;
        //  * the peer connection's `Failed`: ICE has not heard the remote
        //    for its disconnected + failed timeouts (5 s + 25 s in the
        //    vendored webrtc-ice) while both ends ping every 2 s. It is
        //    terminal — tunnel-core has no ICE restart — and it frees
        //    nothing by itself: only `close()` releases the sockets.
        // `Closed` is also reported; it only follows a LOCAL close, so it
        // is the net under any close that skipped the map. NOT
        // `Disconnected`: that is five seconds of silence, which a relay
        // hiccup or a laptop's Wi-Fi roam produces and recovers from on
        // its own, and a healthy tunnel must never be torn down for it.
        //
        // Idle is not gone. An open tunnel with no flow traffic for hours
        // still exchanges ICE binding requests every 2 s and DC keepalives
        // every 20 s, so neither signal can fire while the client lives.
        //
        // The handlers capture the sender, the id and a latch — never the
        // peer — so no handler keeps its own connection alive (the cycle
        // #1740 found in the RC control channel), and the latch makes a
        // peer report ONCE however many of its nine handlers fire. The
        // channels get their handler here, before the handshake: a
        // channel's read loop (the only thing that fires `on_close`) only
        // starts when it opens, so nothing can fire early, and there is no
        // window between a channel opening and its handler being armed.
        let reported = Arc::new(AtomicBool::new(false));
        {
            let reap = reap_tx.clone();
            let reported = Arc::clone(&reported);
            peer.peer_connection()
                .on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                    let signal = match s {
                        RTCPeerConnectionState::Failed => Some(ReapSignal::PcFailed),
                        RTCPeerConnectionState::Closed => Some(ReapSignal::PcClosed),
                        _ => None,
                    };
                    if let Some(signal) = signal
                        && !reported.swap(true, Ordering::SeqCst)
                    {
                        reap::notify(&reap, TunnelReap { session_id, signal });
                    }
                    Box::pin(async {})
                }));
        }
        for idx in 0..peer.pool_size() {
            let Some(dc) = peer.dc(idx) else {
                continue;
            };
            let reap = reap_tx.clone();
            let reported = Arc::clone(&reported);
            dc.on_close(Box::new(move || {
                if !reported.swap(true, Ordering::SeqCst) {
                    reap::notify(
                        &reap,
                        TunnelReap {
                            session_id,
                            signal: ReapSignal::DcClosed,
                        },
                    );
                }
                Box::pin(async {})
            }));
        }

        // Generate the answer. set_local_description happens inside.
        let answer = peer.accept_offer(offer_sdp).await?;

        let flow_demuxes = Arc::new(Mutex::new(Vec::new()));
        let pool_ready = Arc::new(tokio::sync::Notify::new());

        // Background task: wait for the DC pool to open, then build
        // the FlowDemuxes. Spawned here so the SDP/ICE path doesn't
        // block on the long async wait_pool_open call.
        let demuxes_for_task = Arc::clone(&flow_demuxes);
        let pool_ready_for_task = Arc::clone(&pool_ready);
        let peer_for_task = Arc::clone(&peer);
        tokio::spawn(async move {
            match peer_for_task.wait_pool_open().await {
                Ok(()) => {
                    let pool_size = peer_for_task.pool_size();
                    let mut demuxes = Vec::with_capacity(pool_size as usize);
                    for idx in 0..pool_size {
                        let Some(dc) = peer_for_task.dc(idx) else {
                            warn!(%session_id, idx, "pool_open succeeded but dc({idx}) None — pool corrupt");
                            return;
                        };
                        // Agent target side has no session throughput aggregate
                        // (the `flows` verb reports the daemon's CLIENT flows).
                        demuxes.push(FlowDemux::install(dc, None).await);
                    }
                    // Idle keepalive: mirror the client — webrtc-dc has no
                    // built-in keepalive, so send a tiny frame over dc(0)
                    // periodically to keep the TURN-relay permission / NAT
                    // mapping warm. Detached; self-exits when the pool drops.
                    if let Some(first) = demuxes.first() {
                        tunnel_core::forward::spawn_dc_keepalive(first.dc());
                    }
                    *demuxes_for_task.lock().await = demuxes;
                    info!(%session_id, pool_size, "agent tunnel DC pool open + demuxes installed");
                    pool_ready_for_task.notify_waiters();
                }
                Err(e) => {
                    warn!(%session_id, %e, "agent tunnel pool failed to open");
                }
            }
        });

        Ok((
            Self {
                session_id,
                peer,
                flow_demuxes,
                pool_ready,
                flow_canceller: FlowCanceller::new(),
            },
            answer.sdp,
        ))
    }

    /// Forward a remote ICE candidate from the server into the peer.
    pub async fn add_remote_ice(&self, candidate: serde_json::Value) -> Result<(), PeerError> {
        let init: RTCIceCandidateInit = serde_json::from_value(candidate).map_err(|e| {
            PeerError::InvalidIceCandidate(format!("candidate JSON shape mismatch: {e}"))
        })?;
        self.peer.add_remote_ice_candidate(init).await
    }

    /// Wait until the DC pool is fully open + every demux is
    /// installed. Idempotent; resolves immediately if already ready.
    ///
    /// Otherwise ONE wait for the opener's wake-up, at most `timeout`,
    /// then one more check of the pool: `false` when the wait runs out,
    /// else that check's answer. On `false` the acceptor refuses the flow.
    ///
    /// The order is `wait_ready`'s (#4891): it registers for the wake-up
    /// BEFORE the first check, so a pool that opens between that check
    /// and the wait still wakes this waiter at once. Registered after the
    /// check, that wake-up was lost and the flow refused at the timeout.
    pub async fn wait_pool_ready(&self, timeout: std::time::Duration) -> bool {
        wait_ready(&self.pool_ready, timeout, || async move {
            !self.flow_demuxes.lock().await.is_empty()
        })
        .await
    }

    /// Number of DCs in the pool. Stable at [`tunnel_core::transport::
    /// webrtc_dc::POOL_SIZE`] once the pool opens; 0 before that.
    pub async fn pool_size(&self) -> u8 {
        self.flow_demuxes.lock().await.len() as u8
    }

    /// Borrow the [`FlowDemux`] for `dc_index`. None if the pool
    /// hasn't fully opened yet OR the index is out of range. Caller
    /// should use [`wait_pool_ready`] before invoking.
    pub async fn demux(&self, dc_index: u8) -> Option<FlowDemux> {
        let guard = self.flow_demuxes.lock().await;
        guard.get(dc_index as usize).cloned()
    }

    /// #2129 — a handle the acceptor hands to each `run_flow`, so that
    /// [`close`](Self::close) ends the flow even if its app/target is idle.
    pub fn flow_cancel(&self) -> FlowCancel {
        self.flow_canceller.handle()
    }

    /// Build a `HalfCloseSink` that emits `ClientMsg::TcpHalfClose
    /// { direction: DstToSrc }` over the agent's WS outbound channel.
    /// The agent's "local" side of a flow is the dialed destination,
    /// so when its TCP read half hits EOF the half-close direction is
    /// always `DstToSrc` (destination → source = agent → client).
    pub fn half_close_sink(
        &self,
        outbound_tx: mpsc::Sender<ClientMsg>,
    ) -> tunnel_core::forward::HalfCloseSink {
        let session_id = self.session_id;
        Arc::new(move |flow_id: u32| {
            let outbound = outbound_tx.clone();
            tokio::spawn(async move {
                let _ = outbound
                    .send(ClientMsg::TcpHalfClose {
                        session_id,
                        flow_id,
                        direction: roomler_ai_remote_control::signaling::Direction::DstToSrc,
                    })
                    .await;
            });
        })
    }

    /// Close the peer + drop every flow. Idempotent. Caller is
    /// responsible for removing the peer from any agent-side session
    /// map before calling; this is just the resource teardown.
    pub async fn close(&self) {
        // #2129 — end every live flow FIRST, so an idle flow's pump returns
        // (closing its dst socket and releasing its DC reference) instead of
        // hanging on a session that is going away. Every real teardown path
        // reaches this one method — the terminate arm, the #1754 reap and the
        // WS-disconnect sweep (`close_all_tunnel_peers`) — so the trigger
        // lives in one place. A peer that is KEPT (never closed) keeps its
        // flows: the cancel is tied to `close`, not to any loop exit.
        self.flow_canceller.cancel();
        // #3716 — on a task of its own, as `AgentPeer::close`.
        if let Err(e) = crate::peer_close::close(self.peer.peer_connection(), self.session_id).await
        {
            debug!(session_id = %self.session_id, %e, "TunnelPeer close errored");
        }
        self.flow_demuxes.lock().await.clear();
    }
}

/// #4891 — the wait behind [`AgentTunnelPeer::wait_pool_ready`], generic over
/// the check of the pool (`is_open`) so a test can open the pool exactly
/// between the check and the wait. `true` at once when `is_open` says so;
/// else ONE wait for `ready`, at most `timeout` (`false` when it runs out),
/// then `is_open` once more.
async fn wait_ready<F, Fut>(
    ready: &tokio::sync::Notify,
    timeout: std::time::Duration,
    mut is_open: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    // Created BEFORE the check, and that order is the fix. tokio delivers a
    // `notify_waiters()` to every `Notified` created before it, polled or not,
    // and to none created after it. The opener installs the demuxes, THEN
    // notifies (the task `accept_offer` spawns), so either the check below
    // sees them, or their notify comes after this line and wakes the wait.
    // Created after the check, a pool that opened in between was never
    // delivered: the wait ran its whole `timeout` and the flow was refused.
    let notified = ready.notified();
    tokio::pin!(notified);
    if is_open().await {
        return true;
    }
    let waited = tokio::time::timeout(timeout, notified.as_mut()).await;
    if waited.is_err() {
        return false;
    }
    // Woken, so the opener installed the demuxes before it notified. This
    // check finds them gone only if the peer was closed since the wake-up:
    // `close` clears them, and a closed pool is not ready.
    is_open().await
}

/// #4891 — `wait_ready`'s order, in virtual time, where a wake-up the wait
/// misses shows as its whole timeout passing at once. `Pool` stands in for the
/// peer, and its first check can open it exactly as that check returns: the
/// gap the opener task can land in on a live peer.
#[cfg(test)]
mod wait_ready_tests {
    use super::wait_ready;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::time::Instant;

    /// The acceptor's budget (`POOL_READY_WAIT`).
    const WAIT: Duration = Duration::from_secs(10);

    /// The pool as the wait sees it: whether the demuxes are installed, the
    /// opener's `Notify`, and how many times it was checked.
    struct Pool {
        installed: AtomicBool,
        ready: Notify,
        checks: AtomicUsize,
        /// The opener runs as the FIRST check returns: it installs the pool,
        /// THEN notifies, as the task `accept_offer` spawns does.
        opens_in_the_gap: bool,
    }

    impl Pool {
        fn with(installed: bool, opens_in_the_gap: bool) -> Self {
            Self {
                installed: AtomicBool::new(installed),
                ready: Notify::new(),
                checks: AtomicUsize::new(0),
                opens_in_the_gap,
            }
        }

        /// Not open, and nothing opens it unless the test does.
        fn not_open() -> Self {
            Self::with(false, false)
        }

        fn already_open() -> Self {
            Self::with(true, false)
        }

        /// Not open at the first check, and opened as that check returns.
        fn opening_in_the_gap() -> Self {
            Self::with(false, true)
        }

        /// One check, as `wait_pool_ready`'s read of `flow_demuxes`.
        async fn is_open(&self) -> bool {
            let installed = self.installed.load(Ordering::SeqCst);
            if self.checks.fetch_add(1, Ordering::SeqCst) == 0 && self.opens_in_the_gap {
                self.installed.store(true, Ordering::SeqCst);
                self.ready.notify_waiters();
            }
            installed
        }

        async fn wait(&self) -> bool {
            wait_ready(&self.ready, WAIT, || self.is_open()).await
        }

        fn checks(&self) -> usize {
            self.checks.load(Ordering::SeqCst)
        }
    }

    /// #4891 — the pool opens between the check and the wait. Its wake-up
    /// reaches the waiter at once. With the check before the `Notified` (the
    /// order up to #4891) the wake-up was lost, and the wait gave up after
    /// all of `WAIT`.
    #[tokio::test(start_paused = true)]
    async fn a_pool_that_opens_between_the_check_and_the_wait_wakes_the_waiter() {
        let pool = Pool::opening_in_the_gap();
        let started = Instant::now();
        let ready = pool.wait().await;
        let took = started.elapsed();
        assert!(
            ready,
            "the pool opened between the check and the wait, and the waiter missed its \
             wake-up: it gave up after {took:?}"
        );
        assert_eq!(took, Duration::ZERO, "woken at once, not at the timeout");
        assert_eq!(
            pool.checks(),
            2,
            "the check, then the one after the wake-up"
        );
    }

    /// Pinned: an open pool is ready at once, on one check and no wait.
    #[tokio::test(start_paused = true)]
    async fn an_open_pool_is_ready_at_once() {
        let pool = Pool::already_open();
        let started = Instant::now();
        assert!(pool.wait().await, "an open pool is ready");
        assert_eq!(started.elapsed(), Duration::ZERO, "no wait");
        assert_eq!(pool.checks(), 1, "one check");
    }

    /// Pinned: a pool that never opens is given up after exactly the timeout,
    /// with no check after it.
    #[tokio::test(start_paused = true)]
    async fn a_pool_that_never_opens_is_given_up_after_exactly_the_timeout() {
        let pool = Pool::not_open();
        let started = Instant::now();
        assert!(!pool.wait().await, "a pool that never opens is not ready");
        assert_eq!(started.elapsed(), WAIT, "the whole timeout, and no more");
        assert_eq!(pool.checks(), 1, "no check after a timeout");
    }

    /// Pinned: after a wake-up the second check decides. The opener installs
    /// the pool and notifies, then `close` clears it before the woken waiter
    /// checks again: not ready, at the wake-up and not at the timeout.
    #[tokio::test(start_paused = true)]
    async fn a_pool_closed_after_its_wake_up_is_not_ready() {
        const OPENS_AT: Duration = Duration::from_secs(1);
        let pool = Pool::not_open();
        let started = Instant::now();
        let (ready, ()) = tokio::join!(pool.wait(), async {
            tokio::time::sleep(OPENS_AT).await;
            pool.installed.store(true, Ordering::SeqCst);
            pool.ready.notify_waiters();
            pool.installed.store(false, Ordering::SeqCst);
        });
        assert!(
            !ready,
            "woken, but the pool was closed before the second check"
        );
        assert_eq!(
            started.elapsed(),
            OPENS_AT,
            "at the wake-up, not at the timeout"
        );
        assert_eq!(
            pool.checks(),
            2,
            "the check, then the one after the wake-up"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_ai_remote_control::signaling::CloseReason;
    use std::time::{Duration, Instant};
    use tokio::io::AsyncReadExt;
    use tokio::sync::mpsc::error::TryRecvError;
    use tunnel_core::transport::webrtc_dc::TunnelPeer as CoreTunnelPeer;

    /// A local offerer (= the CLI's role) + answerer (= this module's
    /// role) pair with no signaling server: ICE is bridged by draining the
    /// answerer's outbound channel into the offerer and by a closure on
    /// the offerer, and the answerer reports on `reap_rx`.
    struct Pair {
        session_id: ObjectId,
        offerer: CoreTunnelPeer,
        answerer: AgentTunnelPeer,
        reap_rx: mpsc::Receiver<TunnelReap>,
        drain: tokio::task::JoinHandle<()>,
    }

    /// Headroom for ICE on a loaded runner (the handshake takes <1 s
    /// locally) — the same figure `webrtc_dc`'s pool tests use.
    const POOL_READY: Duration = Duration::from_secs(30);

    async fn open_pair() -> Pair {
        let session_id = ObjectId::new();

        // Build the offerer locally — same code path as the CLI.
        let offerer = CoreTunnelPeer::new_with(vec![], Gather::LoopbackOnly)
            .await
            .unwrap();
        let offer = offerer.create_offer().await.unwrap();

        // Outbound channel the answerer uses to trickle its local ICE
        // candidates; the drain task below bridges them into the offerer.
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<ClientMsg>(64);
        let (reap_tx, reap_rx) = mpsc::channel::<TunnelReap>(reap::TUNNEL_REAP_CAP);

        let (answerer, answer_sdp) = AgentTunnelPeer::accept_offer(
            session_id,
            &offer.sdp,
            vec![],
            outbound_tx.clone(),
            reap_tx,
            Gather::LoopbackOnly,
        )
        .await
        .unwrap();
        assert!(!answer_sdp.is_empty(), "answer SDP must be non-empty");

        offerer.accept_answer(&answer_sdp).await.unwrap();

        // Bridge offerer → answerer ICE candidates.
        let answerer_pc = answerer.peer.peer_connection();
        offerer.on_local_ice_candidate(move |c| {
            let pc = Arc::clone(&answerer_pc);
            Box::pin(async move {
                if let Some(c) = c
                    && let Ok(init) = c.to_json()
                {
                    let _ = pc.add_ice_candidate(init).await;
                }
            })
        });

        // Drain answerer → offerer ICE candidates (the answerer's
        // accept_offer installed a closure that pushes them into
        // outbound_tx as ClientMsg::TunnelIce).
        let offerer_pc = offerer.peer_connection();
        let drain = tokio::spawn(async move {
            while let Some(msg) = outbound_rx.recv().await {
                if let ClientMsg::TunnelIce { candidate, .. } = msg
                    && let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate)
                {
                    let _ = offerer_pc.add_ice_candidate(init).await;
                }
            }
        });

        Pair {
            session_id,
            offerer,
            answerer,
            reap_rx,
            drain,
        }
    }

    /// Verifies the answerer reaches `pool_ready` and exposes a non-empty
    /// pool.
    #[tokio::test(flavor = "multi_thread")]
    async fn answerer_reaches_pool_ready() {
        let p = open_pair().await;
        let ready = p.answerer.wait_pool_ready(POOL_READY).await;
        p.drain.abort();

        assert!(
            ready,
            "answerer pool did not reach ready within {POOL_READY:?}"
        );
        assert!(p.answerer.pool_size().await > 0);
        assert!(p.answerer.demux(0).await.is_some());
        p.answerer.close().await;
        p.offerer.close().await;
    }

    /// #1754 — the fast path: a client that closes its peer cleanly (the
    /// CLI's Ctrl-C, `roomler kill` on a daemon-run forward) is reported
    /// within milliseconds through a pool DC's `on_close`, whether or not
    /// its `rc:tunnel.terminate` ever reaches us. Also locks the latch:
    /// nine handlers fire, ONE report arrives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_closes_cleanly_is_reaped_at_once() {
        let mut p = open_pair().await;
        assert!(p.answerer.wait_pool_ready(POOL_READY).await, "pool ready");
        assert!(
            matches!(p.reap_rx.try_recv(), Err(TryRecvError::Empty)),
            "nothing is reaped while the pair is up"
        );

        p.offerer.close().await;

        let reap = tokio::time::timeout(Duration::from_secs(2), p.reap_rx.recv())
            .await
            .expect("the client's clean close is reported within 2 s")
            .expect("reap channel open");
        assert_eq!(reap.session_id, p.session_id);
        assert_eq!(
            reap.signal,
            ReapSignal::DcClosed,
            "a clean remote close arrives as a channel EOF, not as ICE Failed"
        );

        // The other seven channels closed too; the latch swallowed them.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            matches!(p.reap_rx.try_recv(), Err(TryRecvError::Empty)),
            "one peer reports once"
        );

        p.drain.abort();
        p.answerer.close().await;
    }

    /// #1754 positive control — idle is not gone. Two open peers exchange
    /// no flow traffic for longer than ICE's whole disconnected + failed
    /// horizon (5 s + 25 s); the binding requests both ends send every 2 s
    /// keep the pair `Connected`, so nothing is reaped. Then the client
    /// closes, and the same channel reports it at once — so the silence
    /// above was the design, not a harness that cannot hear.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_but_live_client_is_never_reaped() {
        /// Past the 30 s at which a SILENT remote is `Failed`.
        const IDLE: Duration = Duration::from_secs(35);

        let mut p = open_pair().await;
        assert!(p.answerer.wait_pool_ready(POOL_READY).await, "pool ready");

        tokio::time::sleep(IDLE).await;

        assert!(
            matches!(p.reap_rx.try_recv(), Err(TryRecvError::Empty)),
            "an idle but live client must never be reaped"
        );
        assert!(
            p.answerer.peer.is_connected(),
            "the idle pair is still Connected after {IDLE:?}"
        );

        p.offerer.close().await;
        let reap = tokio::time::timeout(Duration::from_secs(2), p.reap_rx.recv())
            .await
            .expect("after the idle stretch a real close is still reported at once")
            .expect("reap channel open");
        assert_eq!(reap.signal, ReapSignal::DcClosed);

        p.drain.abort();
        p.answerer.close().await;
    }

    /// #1754 — the certain path: a client that VANISHES without closing
    /// (a crash, a pulled cable, a laptop shut) is reported when ICE gives
    /// it up as `Failed`, ~30 s in, and not at the 5 s `Disconnected`
    /// horizon that a live client crosses during an ordinary blip.
    ///
    /// The client runs on a current-thread runtime of its own; parking
    /// that thread freezes every task on it — no keepalive answers, no
    /// clean close, sockets still bound — which is exactly a dead client
    /// as the agent sees it. Two runtimes so that freezing one cannot
    /// touch the agent side.
    #[test]
    fn a_client_that_vanishes_is_reaped_when_ice_fails() {
        let session_id = ObjectId::new();
        let (offer_tx, offer_rx) = tokio::sync::oneshot::channel::<String>();
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel::<String>();
        let (to_agent, mut from_client) = mpsc::unbounded_channel::<RTCIceCandidateInit>();
        let (to_client, mut from_agent) = mpsc::unbounded_channel::<RTCIceCandidateInit>();
        let (freeze_tx, freeze_rx) = tokio::sync::oneshot::channel::<()>();
        let thaw = Arc::new(AtomicBool::new(false));
        let thaw_for_client = Arc::clone(&thaw);

        let client = std::thread::Builder::new()
            .name("vanishing-client".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("client runtime");
                rt.block_on(async move {
                    let offerer = CoreTunnelPeer::new_with(vec![], Gather::LoopbackOnly)
                        .await
                        .expect("offerer");
                    offerer.on_local_ice_candidate(move |c| {
                        let tx = to_agent.clone();
                        Box::pin(async move {
                            if let Some(c) = c
                                && let Ok(init) = c.to_json()
                            {
                                let _ = tx.send(init);
                            }
                        })
                    });
                    let offer = offerer.create_offer().await.expect("offer");
                    offer_tx.send(offer.sdp).expect("offer to the agent side");
                    let answer = answer_rx.await.expect("answer from the agent side");
                    offerer.accept_answer(&answer).await.expect("accept_answer");
                    let pc = offerer.peer_connection();
                    tokio::spawn(async move {
                        while let Some(init) = from_agent.recv().await {
                            let _ = pc.add_ice_candidate(init).await;
                        }
                    });
                    let _ = tokio::time::timeout(POOL_READY, offerer.wait_pool_open()).await;

                    let _ = freeze_rx.await;
                    // This is the runtime's only thread: parked, nothing on
                    // it runs again until the agent side is done.
                    while !thaw_for_client.load(Ordering::SeqCst) {
                        std::thread::park();
                    }
                    // Thawed: let the offerer close on its own runtime so
                    // the test leaves no sockets behind.
                    offerer.close().await;
                });
            })
            .expect("client thread");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("agent runtime");
        rt.block_on(async move {
            let offer_sdp = offer_rx.await.expect("offer");
            let (outbound_tx, mut outbound_rx) = mpsc::channel::<ClientMsg>(64);
            let (reap_tx, mut reap_rx) = mpsc::channel::<TunnelReap>(reap::TUNNEL_REAP_CAP);
            let (answerer, answer_sdp) = AgentTunnelPeer::accept_offer(
                session_id,
                &offer_sdp,
                vec![],
                outbound_tx,
                reap_tx,
                Gather::LoopbackOnly,
            )
            .await
            .expect("accept_offer");
            answer_tx.send(answer_sdp).expect("answer to the client");

            // client → agent candidates, on the agent's runtime.
            let answerer_pc = answerer.peer.peer_connection();
            tokio::spawn(async move {
                while let Some(init) = from_client.recv().await {
                    let _ = answerer_pc.add_ice_candidate(init).await;
                }
            });
            // agent → client candidates (the answerer trickles them as
            // ClientMsg::TunnelIce), handed to the client's runtime.
            tokio::spawn(async move {
                while let Some(msg) = outbound_rx.recv().await {
                    if let ClientMsg::TunnelIce { candidate, .. } = msg
                        && let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate)
                    {
                        let _ = to_client.send(init);
                    }
                }
            });

            assert!(answerer.wait_pool_ready(POOL_READY).await, "pool ready");
            assert!(
                matches!(reap_rx.try_recv(), Err(TryRecvError::Empty)),
                "nothing is reaped while the pair is up"
            );

            freeze_tx.send(()).expect("freeze the client");
            let frozen_at = Instant::now();

            let reap = tokio::time::timeout(Duration::from_secs(45), reap_rx.recv())
                .await
                .expect("a vanished client is reaped within 45 s")
                .expect("reap channel open");
            let took = frozen_at.elapsed();
            assert_eq!(reap.session_id, session_id);
            assert_eq!(
                reap.signal,
                ReapSignal::PcFailed,
                "a silent client is given up by ICE, not seen as a clean close"
            );
            // ICE reports `Disconnected` after 5 s of silence and `Failed`
            // only after 30 s. A reap well before that is a reap on
            // `Disconnected` — the blip a live client survives.
            assert!(
                took >= Duration::from_secs(20),
                "reaped {took:?} after the client froze — that is the Disconnected horizon, not Failed"
            );

            answerer.close().await;
        });

        thaw.store(true, Ordering::SeqCst);
        client.thread().unpark();
        client.join().expect("client thread");
    }

    /// A connected loopback TCP pair: `(accepted, the_other_end)`. `run_flow`
    /// drives the accepted side; the test holds the other end so it can watch
    /// for EOF/RST when `run_flow` drops its half.
    async fn loopback_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let far = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (near, _) = l.accept().await.unwrap();
        (near, far)
    }

    /// Spawn a live, idle exit-side flow on the peer's demux(0), dialed at a
    /// loopback "dst". Returns the flow task and the far ("dst") end the test
    /// watches. The peer's own cancel handle drives it, so closing the peer
    /// must end it (#2129).
    async fn spawn_idle_exit_flow(
        peer: &AgentTunnelPeer,
    ) -> (tokio::task::JoinHandle<CloseReason>, tokio::net::TcpStream) {
        let (dst_tcp, far) = loopback_pair().await;
        let demux = peer.demux(0).await.expect("demux(0) present");
        let (from_dc, stats) = demux.register(1).await;
        let dc = demux.dc();
        let noop: tunnel_core::forward::HalfCloseSink = Arc::new(|_fid: u32| {});
        let flow = tokio::spawn(tunnel_core::forward::run_flow(
            dst_tcp,
            dc,
            1,
            from_dc,
            noop,
            stats,
            peer.flow_cancel(),
        ));
        (flow, far)
    }

    /// #2129 — a real teardown (`AgentTunnelPeer::close`, which every exit
    /// path reaches: the terminate arm, the #1754 reap, the WS-disconnect
    /// sweep) ends the peer's LIVE flows. An idle flow's `run_flow` cannot end
    /// on its own — its DC pins the mailbox sender and its dst is idle — so
    /// `close()` must cancel it: the dst socket closes (no CLOSE-WAIT) and the
    /// pump returns. Run under a timeout so a regression fails red.
    #[tokio::test(flavor = "multi_thread")]
    async fn closing_the_peer_ends_its_live_flows() {
        let p = open_pair().await;
        assert!(p.answerer.wait_pool_ready(POOL_READY).await, "pool ready");

        let (mut flow, mut far) = spawn_idle_exit_flow(&p.answerer).await;

        // Idle: the flow must not end while its session is up.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !flow.is_finished(),
            "a live flow does not end while its session is up"
        );

        // A real teardown.
        p.answerer.close().await;

        let (reason, dst_eof) = tokio::time::timeout(Duration::from_secs(2), async {
            let reason = (&mut flow).await.unwrap();
            let mut b = [0u8; 1];
            let eof = matches!(far.read(&mut b).await, Ok(0) | Err(_));
            (reason, eof)
        })
        .await
        .expect("close() must end the live flow within 2 s");
        assert!(
            matches!(reason, CloseReason::ServerTerminated),
            "the flow reports the teardown, got {reason:?}"
        );
        assert!(
            dst_eof,
            "the dst socket must be closed, not left in CLOSE-WAIT"
        );

        p.drain.abort();
        p.offerer.close().await;
    }

    /// #2129 — the exclusion. A peer that is KEPT (never `close()`d — e.g. one
    /// preserved across a control-WS reattach) keeps its live flows: the
    /// cancel is tied to `close()`, not to any particular loop exit. So the
    /// flow runs and its dst stays open for as long as the peer is kept. This
    /// is the exit-side analogue of the #1754 suite's "nothing is reaped while
    /// the pair is up".
    #[tokio::test(flavor = "multi_thread")]
    async fn a_kept_peer_keeps_its_live_flows() {
        let p = open_pair().await;
        assert!(p.answerer.wait_pool_ready(POOL_READY).await, "pool ready");

        let (mut flow, mut far) = spawn_idle_exit_flow(&p.answerer).await;

        // The peer is never closed — well past the point a teardown would have
        // ended the flow, it is still running and the dst is still open.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!flow.is_finished(), "a kept peer's flow must not end");
        let mut b = [0u8; 1];
        assert!(
            tokio::time::timeout(Duration::from_millis(200), far.read(&mut b))
                .await
                .is_err(),
            "the dst socket stays open while the peer is kept"
        );

        // Now close for real so the test leaks nothing.
        p.answerer.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut flow).await;
        p.drain.abort();
        p.offerer.close().await;
    }

    /// FR-163 P2 — the exit's two webrtc-dc-v1 handlers end a flow at its own
    /// end (what `rc:tunnel.tcp.end` / `rc:tunnel.udp.end` fire through
    /// `tunnel_core::live_flows`): the TCP flow's target socket closes, each
    /// flow's in-band end marker closes its mailbox at the client's end, each
    /// close reads `server_terminated` and each flow leaves the registry, while
    /// a TCP flow of the same session goes on carrying bytes both ways.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_dc_handlers_end_a_flow_at_its_own_end_and_the_session_goes_on() {
        use crate::tunnel::acceptor::{handle_forward_request, handle_udp_forward_request};
        use crate::tunnel::acl::AgentForwardAcl;
        use tokio::io::AsyncWriteExt;
        use tunnel_core::forward::{FlowDemux, deframe_udp_datagram, send_udp_datagram_dc};
        use tunnel_core::live_flows::{FlowSide, live_flows};
        use tunnel_core::policy::ProtocolKind;

        let Pair {
            session_id,
            offerer,
            answerer,
            reap_rx: _reap_rx,
            drain,
        } = open_pair().await;
        assert!(answerer.wait_pool_ready(POOL_READY).await, "pool ready");
        tokio::time::timeout(POOL_READY, offerer.wait_pool_open())
            .await
            .expect("the client's pool opens")
            .unwrap();
        let exit = Arc::new(answerer);
        let mut client_demuxes = Vec::new();
        for idx in 0..offerer.pool_size() {
            client_demuxes.push(FlowDemux::install(offerer.dc(idx).unwrap(), None).await);
        }
        let wait = Duration::from_secs(5);
        let tcp_dst = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = tcp_dst.local_addr().unwrap().port();
        let udp_dst = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp_dst.local_addr().unwrap().port();

        // TCP flows 1 (to be ended) and 2 (the session's other flow), as the
        // arm registers and spawns them.
        let mut tcp = Vec::new();
        for flow_id in [1u32, 2] {
            let (tx, mut rx) = mpsc::channel::<ClientMsg>(16);
            let live = live_flows().register(
                session_id,
                flow_id,
                FlowSide::Exit,
                ProtocolKind::Tcp,
                "127.0.0.1",
                tcp_port,
            );
            let handler = tokio::spawn({
                let exit = Arc::clone(&exit);
                async move {
                    let acl = AgentForwardAcl {
                        enabled: true,
                        allowlist: vec![],
                    };
                    let timeout = Duration::from_secs(2);
                    handle_forward_request(
                        session_id,
                        flow_id,
                        "127.0.0.1",
                        tcp_port,
                        &acl,
                        timeout,
                        &exit,
                        tx,
                        live,
                    )
                    .await;
                }
            });
            let (mut target, _) = tcp_dst.accept().await.unwrap();
            let Some(ClientMsg::TcpForwardAccept { dc_index, .. }) = rx.recv().await else {
                panic!("the exit accepts flow {flow_id}");
            };
            let (mut at_client, _) = client_demuxes[usize::from(dc_index)]
                .register(flow_id)
                .await;
            // The control: the flow carries the target's bytes to the client.
            target.write_all(b"x").await.unwrap();
            let got = tokio::time::timeout(wait, at_client.recv())
                .await
                .expect("the target's byte reaches the client")
                .expect("the client's mailbox is open");
            assert_eq!(&got[..], b"x");
            tcp.push((handler, rx, target, at_client, dc_index));
        }

        // UDP flow 3: a datagram each way.
        let (tx, mut udp_rx) = mpsc::channel::<ClientMsg>(16);
        let live = live_flows().register(
            session_id,
            3,
            FlowSide::Exit,
            ProtocolKind::Udp,
            "127.0.0.1",
            udp_port,
        );
        let udp_handler = tokio::spawn({
            let exit = Arc::clone(&exit);
            async move {
                let acl = AgentForwardAcl {
                    enabled: true,
                    allowlist: vec![],
                };
                let timeout = Duration::from_secs(2);
                handle_udp_forward_request(
                    session_id,
                    3,
                    "127.0.0.1",
                    udp_port,
                    &acl,
                    timeout,
                    &exit,
                    tx,
                    live,
                )
                .await;
            }
        });
        let Some(ClientMsg::UdpForwardAccept {
            dc_index: udp_channel,
            ..
        }) = udp_rx.recv().await
        else {
            panic!("the exit accepts the UDP flow");
        };
        let (mut udp_at_client, _) = client_demuxes[usize::from(udp_channel)].register(3).await;
        send_udp_datagram_dc(&offerer.dc(udp_channel).unwrap(), 3, b"q")
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = tokio::time::timeout(wait, udp_dst.recv_from(&mut buf))
            .await
            .expect("the client's datagram reaches the target")
            .unwrap();
        assert_eq!(&buf[..n], b"q");
        udp_dst.send_to(b"r", from).await.unwrap();
        let framed = tokio::time::timeout(wait, udp_at_client.recv())
            .await
            .expect("the target's datagram reaches the client")
            .expect("the client's mailbox is open");
        assert_eq!(deframe_udp_datagram(&framed), Some(&b"r"[..]));

        // The ends: TCP flow 1's and UDP flow 3's.
        assert_eq!(live_flows().end(session_id, 1, ProtocolKind::Tcp), 1);
        assert_eq!(live_flows().end(session_id, 3, ProtocolKind::Udp), 1);

        let (ended, mut ended_rx, mut ended_target, mut ended_at_client, _) = tcp.remove(0);
        let closed = tokio::time::timeout(wait, ended_rx.recv()).await.unwrap();
        assert!(
            matches!(
                closed,
                Some(ClientMsg::TcpClosed {
                    flow_id: 1,
                    reason: CloseReason::ServerTerminated,
                    ..
                })
            ),
            "{closed:?}"
        );
        let mut b = [0u8; 1];
        let at_target = tokio::time::timeout(wait, ended_target.read(&mut b))
            .await
            .expect("the target hears the end");
        assert!(matches!(at_target, Ok(0) | Err(_)), "{at_target:?}");
        let at_client = tokio::time::timeout(wait, ended_at_client.recv())
            .await
            .expect("the end marker reaches the client");
        assert!(
            at_client.is_none(),
            "the client's mailbox closes: {at_client:?}"
        );
        tokio::time::timeout(wait, ended).await.unwrap().unwrap();

        let closed = tokio::time::timeout(wait, udp_rx.recv()).await.unwrap();
        assert!(
            matches!(
                closed,
                Some(ClientMsg::UdpClosed {
                    flow_id: 3,
                    reason: CloseReason::ServerTerminated,
                    ..
                })
            ),
            "{closed:?}"
        );
        let at_client = tokio::time::timeout(wait, udp_at_client.recv())
            .await
            .expect("the UDP flow's end marker reaches the client");
        assert!(at_client.is_none(), "{at_client:?}");
        tokio::time::timeout(wait, udp_handler)
            .await
            .unwrap()
            .unwrap();

        assert!(!live_flows().holds(session_id, 1), "flow 1 left");
        assert!(!live_flows().holds(session_id, 3), "flow 3 left");
        assert!(live_flows().holds(session_id, 2), "flow 2 is held");

        // The session's other flow goes on, both ways.
        let (other, _other_rx, mut target, mut at_client, channel) = tcp.remove(0);
        assert!(!other.is_finished());
        target.write_all(b"y").await.unwrap();
        let got = tokio::time::timeout(wait, at_client.recv())
            .await
            .expect("the other flow carries the target's bytes")
            .expect("its mailbox is open");
        assert_eq!(&got[..], b"y");
        offerer
            .dc(channel)
            .unwrap()
            .send(&bytes::Bytes::from(tunnel_core::mux::encode(2, b"w")))
            .await
            .unwrap();
        let mut got = [0u8; 1];
        tokio::time::timeout(wait, target.read_exact(&mut got))
            .await
            .expect("the other flow carries the client's bytes")
            .unwrap();
        assert_eq!(&got, b"w");

        exit.close().await;
        let _ = tokio::time::timeout(wait, other).await;
        drain.abort();
        offerer.close().await;
    }

    /// A DC pair whose pools are open on both ends: the client (offerer), the
    /// exit, the session and the ICE drain.
    async fn open_pools() -> (
        CoreTunnelPeer,
        Arc<AgentTunnelPeer>,
        ObjectId,
        tokio::task::JoinHandle<()>,
    ) {
        let Pair {
            session_id,
            offerer,
            answerer,
            reap_rx: _reap_rx,
            drain,
        } = open_pair().await;
        assert!(answerer.wait_pool_ready(POOL_READY).await, "pool ready");
        tokio::time::timeout(POOL_READY, offerer.wait_pool_open())
            .await
            .expect("the client's pool opens")
            .unwrap();
        (offerer, Arc::new(answerer), session_id, drain)
    }

    /// FR-163 P2 — the exit's webrtc-dc-v1 TCP handler: a flow whose end came
    /// before its request is refused at once and never dialed, while a flow of
    /// the same session that is not ended is dialed once and carries bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dc_tcp_flow_ended_before_its_accept_is_refused_and_never_dialed() {
        use crate::tunnel::acceptor::handle_forward_request;
        use crate::tunnel::acceptor::tests::{counting_target, is_ended_reject, open_acl};
        use tunnel_core::live_flows::{FlowSide, live_flows};
        use tunnel_core::policy::ProtocolKind;

        let wait = Duration::from_secs(5);
        let (offerer, exit, session_id, drain) = open_pools().await;
        let (port, mut connects) = counting_target().await;
        let register = |flow_id| {
            live_flows().register(
                session_id,
                flow_id,
                FlowSide::Exit,
                ProtocolKind::Tcp,
                "127.0.0.1",
                port,
            )
        };

        let live = register(1);
        assert_eq!(live_flows().end(session_id, 1, ProtocolKind::Tcp), 1);
        let (tx, mut rx) = mpsc::channel::<ClientMsg>(16);
        let (acl, timeout) = (open_acl(), Duration::from_secs(2));
        let answered = handle_forward_request(
            session_id,
            1,
            "127.0.0.1",
            port,
            &acl,
            timeout,
            &exit,
            tx,
            live,
        );
        tokio::time::timeout(wait, answered)
            .await
            .expect("the handler answers at once");
        let answer = rx.recv().await;
        assert!(is_ended_reject(&answer, 1), "{answer:?}");
        assert!(rx.recv().await.is_none(), "and nothing else: no accept");

        // The control: flow 2 is dialed and carries a byte to the target.
        let (tx, mut rx) = mpsc::channel::<ClientMsg>(16);
        let live = register(2);
        let handler = tokio::spawn({
            let exit = Arc::clone(&exit);
            async move {
                let (acl, timeout) = (open_acl(), Duration::from_secs(2));
                handle_forward_request(
                    session_id,
                    2,
                    "127.0.0.1",
                    port,
                    &acl,
                    timeout,
                    &exit,
                    tx,
                    live,
                )
                .await;
            }
        });
        let Some(ClientMsg::TcpForwardAccept { dc_index, .. }) =
            tokio::time::timeout(wait, rx.recv()).await.unwrap()
        else {
            panic!("the exit accepts the control");
        };
        offerer
            .dc(dc_index)
            .unwrap()
            .send(&bytes::Bytes::from(tunnel_core::mux::encode(2, b"c")))
            .await
            .unwrap();
        let first = tokio::time::timeout(wait, connects.recv())
            .await
            .expect("the control's byte reaches the target");
        assert_eq!(
            first,
            Some((1, b'c')),
            "the control is the target's first connect: the ended flow was never dialed"
        );

        exit.close().await;
        let _ = tokio::time::timeout(wait, handler).await;
        drain.abort();
        offerer.close().await;
    }

    /// FR-163 P2 — the exit's webrtc-dc-v1 UDP handler: a flow whose end came
    /// before its request is refused at once and never accepted, while a flow
    /// of the same session that is not ended is accepted and carries a
    /// datagram. A UDP dial sends nothing a target can count, so the refusal
    /// and the control's datagram are what the cell reads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dc_udp_flow_ended_before_its_accept_is_refused_and_never_accepted() {
        use crate::tunnel::acceptor::handle_udp_forward_request;
        use crate::tunnel::acceptor::tests::{is_ended_reject, open_acl};
        use tunnel_core::forward::send_udp_datagram_dc;
        use tunnel_core::live_flows::{FlowSide, live_flows};
        use tunnel_core::policy::ProtocolKind;

        let wait = Duration::from_secs(5);
        let (offerer, exit, session_id, drain) = open_pools().await;
        let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let register = |flow_id| {
            live_flows().register(
                session_id,
                flow_id,
                FlowSide::Exit,
                ProtocolKind::Udp,
                "127.0.0.1",
                port,
            )
        };

        let live = register(1);
        assert_eq!(live_flows().end(session_id, 1, ProtocolKind::Udp), 1);
        let (tx, mut rx) = mpsc::channel::<ClientMsg>(16);
        let (acl, timeout) = (open_acl(), Duration::from_secs(2));
        let answered = handle_udp_forward_request(
            session_id,
            1,
            "127.0.0.1",
            port,
            &acl,
            timeout,
            &exit,
            tx,
            live,
        );
        tokio::time::timeout(wait, answered)
            .await
            .expect("the handler answers at once");
        let answer = rx.recv().await;
        assert!(is_ended_reject(&answer, 1), "{answer:?}");
        assert!(rx.recv().await.is_none(), "and nothing else: no accept");

        // The control: flow 2 is accepted and its datagram reaches the target.
        let (tx, mut rx) = mpsc::channel::<ClientMsg>(16);
        let live = register(2);
        let handler = tokio::spawn({
            let exit = Arc::clone(&exit);
            async move {
                let (acl, timeout) = (open_acl(), Duration::from_secs(2));
                handle_udp_forward_request(
                    session_id,
                    2,
                    "127.0.0.1",
                    port,
                    &acl,
                    timeout,
                    &exit,
                    tx,
                    live,
                )
                .await;
            }
        });
        let Some(ClientMsg::UdpForwardAccept { dc_index, .. }) =
            tokio::time::timeout(wait, rx.recv()).await.unwrap()
        else {
            panic!("the exit accepts the control");
        };
        send_udp_datagram_dc(&offerer.dc(dc_index).unwrap(), 2, b"q")
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let (n, _) = tokio::time::timeout(wait, target.recv_from(&mut buf))
            .await
            .expect("the control's datagram reaches the target")
            .unwrap();
        assert_eq!(&buf[..n], b"q");

        exit.close().await;
        let _ = tokio::time::timeout(wait, handler).await;
        drain.abort();
        offerer.close().await;
    }

    /// [`open_pair`] with the client's answer held: the exit has answered the
    /// client's offer, so its pool task waits for its pool, and the pool
    /// cannot open before [`open_held`] gives the client the answer and
    /// bridges ICE both ways.
    struct Held {
        session_id: ObjectId,
        offerer: CoreTunnelPeer,
        exit: Arc<AgentTunnelPeer>,
        answer_sdp: String,
        outbound_rx: mpsc::Receiver<ClientMsg>,
        _reap_rx: mpsc::Receiver<TunnelReap>,
    }

    async fn held_pair() -> Held {
        let session_id = ObjectId::new();
        let offerer = CoreTunnelPeer::new_with(vec![], Gather::LoopbackOnly)
            .await
            .unwrap();
        let offer = offerer.create_offer().await.unwrap();
        let (outbound_tx, outbound_rx) = mpsc::channel::<ClientMsg>(64);
        let (reap_tx, reap_rx) = mpsc::channel::<TunnelReap>(reap::TUNNEL_REAP_CAP);
        let (exit, answer_sdp) = AgentTunnelPeer::accept_offer(
            session_id,
            &offer.sdp,
            vec![],
            outbound_tx,
            reap_tx,
            Gather::LoopbackOnly,
        )
        .await
        .unwrap();
        Held {
            session_id,
            offerer,
            exit: Arc::new(exit),
            answer_sdp,
            outbound_rx,
            _reap_rx: reap_rx,
        }
    }

    /// The client takes the held answer and ICE is bridged both ways, as in
    /// [`open_pair`], so the pool opens. Returns the ICE drain.
    async fn open_held(
        offerer: &CoreTunnelPeer,
        exit: &AgentTunnelPeer,
        answer_sdp: &str,
        mut outbound_rx: mpsc::Receiver<ClientMsg>,
    ) -> tokio::task::JoinHandle<()> {
        offerer.accept_answer(answer_sdp).await.unwrap();
        let exit_pc = exit.peer.peer_connection();
        offerer.on_local_ice_candidate(move |c| {
            let pc = Arc::clone(&exit_pc);
            Box::pin(async move {
                if let Some(c) = c
                    && let Ok(init) = c.to_json()
                {
                    let _ = pc.add_ice_candidate(init).await;
                }
            })
        });
        let offerer_pc = offerer.peer_connection();
        tokio::spawn(async move {
            while let Some(msg) = outbound_rx.recv().await {
                if let ClientMsg::TunnelIce { candidate, .. } = msg
                    && let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate)
                {
                    let _ = offerer_pc.add_ice_candidate(init).await;
                }
            }
        })
    }

    /// The dial timeout the two cells below give each handler. A dial that
    /// fails or times out is answered within it.
    const DIAL: Duration = Duration::from_secs(2);

    /// What those cells wait past [`DIAL`] before they take a handler that has
    /// not answered for one that has dialed: room for a slow runner to poll
    /// the handler, not a bound of its own.
    const DIAL_MARGIN: Duration = Duration::from_secs(1);

    /// A handler a cell started: its flow, its task, and the channel it
    /// answers on.
    struct Started {
        flow_id: u32,
        task: tokio::task::JoinHandle<()>,
        answers: mpsc::Receiver<ClientMsg>,
    }

    impl Started {
        /// Fails the cell, with the answer when there is one, if the handler
        /// has answered or returned; `when` names the step.
        fn has_not_answered(&mut self, when: &str) {
            match self.answers.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(answer) => panic!("flow {} was answered {when}: {answer:?}", self.flow_id),
                Err(TryRecvError::Disconnected) => panic!(
                    "flow {}'s handler returned without an answer {when}",
                    self.flow_id
                ),
            }
            assert!(
                !self.task.is_finished(),
                "flow {}'s handler returned {when}",
                self.flow_id
            );
        }
    }

    /// The exit's pool lock, taken by the test before it starts a handler.
    /// While the pool is shut only `wait_pool_ready` takes this lock, so a
    /// handler that has dialed queues on it, and cannot look at the pool
    /// before the test lets go ([`waiting_for_the_pool`]).
    async fn hold_the_pool(exit: &AgentTunnelPeer) -> tokio::sync::OwnedMutexGuard<Vec<FlowDemux>> {
        Arc::clone(&exit.flow_demuxes).lock_owned().await
    }

    /// Returns once each of `flows`, started while the test held the exit's
    /// pool lock (`held`), has dialed, looked at the pool, found it shut and
    /// gone to wait for it to open. Returns the instant the test let go of
    /// the lock: no handler's wait for the pool starts before it.
    ///
    /// First the test waits until [`DIAL`] and [`DIAL_MARGIN`] have passed
    /// since the last handler started (`last_start`). A dial that fails or
    /// times out is answered within [`DIAL`], so a handler that has neither
    /// answered nor returned by then has dialed, and waits on the lock the
    /// test holds. Then the test lets go and takes the lock again: tokio hands
    /// it out in the order it was asked for, so the test has it back once each
    /// handler queued on it has had it. The one time this leans on is
    /// [`DIAL`], which the handler enforces, with [`DIAL_MARGIN`] of room; the
    /// timeout on taking the lock back only bounds a hang.
    async fn waiting_for_the_pool(
        exit: &AgentTunnelPeer,
        held: tokio::sync::OwnedMutexGuard<Vec<FlowDemux>>,
        last_start: Instant,
        mut flows: [&mut Started; 2],
    ) -> Instant {
        tokio::time::sleep_until(tokio::time::Instant::from_std(
            last_start + DIAL + DIAL_MARGIN,
        ))
        .await;
        for flow in flows.iter_mut() {
            flow.has_not_answered("while the test held the pool's lock");
        }
        let let_go = Instant::now();
        drop(held);
        let again = tokio::time::timeout(
            Duration::from_secs(5),
            Arc::clone(&exit.flow_demuxes).lock_owned(),
        )
        .await
        .expect("the test has the pool's lock back once each handler queued on it has had it");
        assert!(again.is_empty(), "the pool is still shut");
        drop(again);
        for flow in flows.iter_mut() {
            flow.has_not_answered("once it found the pool shut");
        }
        let_go
    }

    /// The target's next connection: the one `flow`'s dial makes. A dial that
    /// does not reach the target fails the cell with what its handler
    /// answered.
    async fn dialed_by(
        target: &tokio::net::TcpListener,
        flow: &mut Started,
    ) -> tokio::net::TcpStream {
        match tokio::time::timeout(DIAL + DIAL_MARGIN, target.accept()).await {
            Ok(Ok((conn, _))) => conn,
            not => panic!(
                "flow {}'s dial reaches the target: {not:?}; its handler's answer: {:?}",
                flow.flow_id,
                flow.answers.try_recv()
            ),
        }
    }

    /// FR-163 P2 — the exit's webrtc-dc-v1 TCP handler looks at the flow's end
    /// again once its dial is done and its pool is open: a flow whose end
    /// comes while the handler waits for the pool is refused when the pool
    /// opens and never accepted, and the connection it dialed closes, while a
    /// flow of the same session that is not ended is accepted when the pool
    /// opens and carries a byte.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dc_tcp_flow_ended_after_its_dial_is_refused_and_its_connection_closed() {
        use crate::tunnel::acceptor::handle_forward_request;
        use crate::tunnel::acceptor::tests::{is_ended_reject, open_acl};
        use tunnel_core::live_flows::{FlowSide, live_flows};
        use tunnel_core::policy::ProtocolKind;

        let wait = Duration::from_secs(5);
        let Held {
            session_id,
            offerer,
            exit,
            answer_sdp,
            outbound_rx,
            _reap_rx,
        } = held_pair().await;
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let start = |flow_id: u32| {
            let live = live_flows().register(
                session_id,
                flow_id,
                FlowSide::Exit,
                ProtocolKind::Tcp,
                "127.0.0.1",
                port,
            );
            let (tx, answers) = mpsc::channel::<ClientMsg>(16);
            let exit = Arc::clone(&exit);
            let task = tokio::spawn(async move {
                let acl = open_acl();
                handle_forward_request(
                    session_id,
                    flow_id,
                    "127.0.0.1",
                    port,
                    &acl,
                    DIAL,
                    &exit,
                    tx,
                    live,
                )
                .await;
            });
            Started {
                flow_id,
                task,
                answers,
            }
        };

        // The test holds the pool's lock from before either flow starts: each
        // dials, then waits on that lock. Flow 1's connection is the target's
        // first.
        let held = hold_the_pool(&exit).await;
        let mut ended = start(1);
        let mut dialed = dialed_by(&target, &mut ended).await;
        let mut control = start(2);
        let last_start = Instant::now();
        let mut control_conn = dialed_by(&target, &mut control).await;
        let let_go =
            waiting_for_the_pool(&exit, held, last_start, [&mut ended, &mut control]).await;

        // Flow 1's end comes while both wait for the pool; then the pool opens.
        assert_eq!(live_flows().end(session_id, 1, ProtocolKind::Tcp), 1);
        ended.has_not_answered("before the pool opens");
        let drain = open_held(&offerer, &exit, &answer_sdp, outbound_rx).await;

        let answer = tokio::time::timeout(POOL_READY, ended.answers.recv())
            .await
            .expect("flow 1 is answered");
        let spent = let_go.elapsed();
        eprintln!(
            "tcp cell: flow 1 was answered {} ms after the test let go of the pool's lock",
            spent.as_millis()
        );
        assert!(
            is_ended_reject(&answer, 1),
            "refused as ended once the pool is open, not as a pool that never opened: {answer:?}, {spent:?} after the test let go of the pool's lock"
        );
        let after = ended.answers.recv().await;
        assert!(after.is_none(), "and nothing else, no accept: {after:?}");
        let mut byte = [0u8; 1];
        let closed = tokio::time::timeout(wait, dialed.read(&mut byte))
            .await
            .expect("the target reads the end of flow 1's connection");
        assert!(
            matches!(closed, Ok(0) | Err(_)),
            "flow 1's connection is closed: {closed:?}"
        );
        tokio::time::timeout(wait, ended.task)
            .await
            .expect("flow 1's handler returns")
            .unwrap();

        // The control: flow 2 is accepted once the pool opens and carries a
        // byte to the target.
        let dc_index = match tokio::time::timeout(POOL_READY, control.answers.recv())
            .await
            .expect("flow 2 is answered")
        {
            Some(ClientMsg::TcpForwardAccept { dc_index, .. }) => dc_index,
            other => panic!("the exit accepts the control once the pool opens: {other:?}"),
        };
        tokio::time::timeout(POOL_READY, offerer.wait_pool_open())
            .await
            .expect("the client's pool opens")
            .unwrap();
        offerer
            .dc(dc_index)
            .unwrap()
            .send(&bytes::Bytes::from(tunnel_core::mux::encode(2, b"c")))
            .await
            .unwrap();
        tokio::time::timeout(wait, control_conn.read_exact(&mut byte))
            .await
            .expect("the control carries the client's byte")
            .unwrap();
        assert_eq!(&byte, b"c");

        exit.close().await;
        let _ = tokio::time::timeout(wait, control.task).await;
        drain.abort();
        offerer.close().await;
    }

    /// FR-163 P2 — the exit's webrtc-dc-v1 UDP handler, as the TCP one: a flow
    /// whose end comes while the handler waits for its pool is refused when
    /// the pool opens and never accepted, while a flow of the same session
    /// that is not ended is accepted when the pool opens and carries a
    /// datagram. A UDP target reads no close, so the refusal and the absence
    /// of an accept are what the cell reads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dc_udp_flow_ended_after_its_dial_is_refused_and_never_accepted() {
        use crate::tunnel::acceptor::handle_udp_forward_request;
        use crate::tunnel::acceptor::tests::{is_ended_reject, open_acl};
        use tunnel_core::forward::send_udp_datagram_dc;
        use tunnel_core::live_flows::{FlowSide, live_flows};
        use tunnel_core::policy::ProtocolKind;

        let wait = Duration::from_secs(5);
        let Held {
            session_id,
            offerer,
            exit,
            answer_sdp,
            outbound_rx,
            _reap_rx,
        } = held_pair().await;
        let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let start = |flow_id: u32| {
            let live = live_flows().register(
                session_id,
                flow_id,
                FlowSide::Exit,
                ProtocolKind::Udp,
                "127.0.0.1",
                port,
            );
            let (tx, answers) = mpsc::channel::<ClientMsg>(16);
            let exit = Arc::clone(&exit);
            let task = tokio::spawn(async move {
                let acl = open_acl();
                handle_udp_forward_request(
                    session_id,
                    flow_id,
                    "127.0.0.1",
                    port,
                    &acl,
                    DIAL,
                    &exit,
                    tx,
                    live,
                )
                .await;
            });
            Started {
                flow_id,
                task,
                answers,
            }
        };

        // The test holds the pool's lock from before either flow starts: each
        // dials, then waits on that lock.
        let held = hold_the_pool(&exit).await;
        let mut ended = start(1);
        let mut control = start(2);
        let last_start = Instant::now();
        let let_go =
            waiting_for_the_pool(&exit, held, last_start, [&mut ended, &mut control]).await;

        // Flow 1's end comes while both wait for the pool; then the pool opens.
        assert_eq!(live_flows().end(session_id, 1, ProtocolKind::Udp), 1);
        ended.has_not_answered("before the pool opens");
        let drain = open_held(&offerer, &exit, &answer_sdp, outbound_rx).await;

        let answer = tokio::time::timeout(POOL_READY, ended.answers.recv())
            .await
            .expect("flow 1 is answered");
        let spent = let_go.elapsed();
        eprintln!(
            "udp cell: flow 1 was answered {} ms after the test let go of the pool's lock",
            spent.as_millis()
        );
        assert!(
            is_ended_reject(&answer, 1),
            "refused as ended once the pool is open, not as a pool that never opened: {answer:?}, {spent:?} after the test let go of the pool's lock"
        );
        let after = ended.answers.recv().await;
        assert!(after.is_none(), "and nothing else, no accept: {after:?}");
        tokio::time::timeout(wait, ended.task)
            .await
            .expect("flow 1's handler returns")
            .unwrap();

        // The control: flow 2 is accepted once the pool opens and its datagram
        // reaches the target.
        let dc_index = match tokio::time::timeout(POOL_READY, control.answers.recv())
            .await
            .expect("flow 2 is answered")
        {
            Some(ClientMsg::UdpForwardAccept { dc_index, .. }) => dc_index,
            other => panic!("the exit accepts the control once the pool opens: {other:?}"),
        };
        tokio::time::timeout(POOL_READY, offerer.wait_pool_open())
            .await
            .expect("the client's pool opens")
            .unwrap();
        send_udp_datagram_dc(&offerer.dc(dc_index).unwrap(), 2, b"q")
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let (n, _) = tokio::time::timeout(wait, target.recv_from(&mut buf))
            .await
            .expect("the control's datagram reaches the target")
            .unwrap();
        assert_eq!(&buf[..n], b"q");

        exit.close().await;
        let _ = tokio::time::timeout(wait, control.task).await;
        drain.abort();
        offerer.close().await;
    }
}
