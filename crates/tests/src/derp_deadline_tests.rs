// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4600 — the DERP socket's receive deadline, on real servers.
//!
//! The server pings each `/derp` socket and ends one that has delivered no
//! frame for three of its Ping periods, as a lost link: its registration goes,
//! and its place in every index with it (`crates/modules/network/src/derp.rs`).
//! The cells run the period at 1 s (`rc.derp_ping_every`), so the deadline is
//! 3 s. A node that goes silent without closing is ended within it. A node that
//! answers the server's Pings, as every daemon that dials `/derp` does, or that
//! pings on its own, stays and relays past three deadlines. A socket that never
//! sends its registration frame is dropped with nothing written. And the end of
//! a socket whose key a newer registration took leaves that registration whole,
//! on the socket's own pod or another.

use std::time::Duration;

use bson::oid::ObjectId;
use futures::{SinkExt, StreamExt};
use roomler_ai_mod_network::derp_cluster::pk_hex;
use roomler_core::cluster::directory::{OwnerRecord, OwnershipDirectory, derp_key, derpnet_key};
use roomler_core::ws::budget::Role;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::enroll;
use crate::fixtures::test_app::TestApp;
use crate::retired_key_tests::Ws;
use crate::socket_budget_tests::{BudgetSettings, at_act, at_default, the_budget_ended_nothing};
use crate::token_rotation_tests::{
    derp_registered, derp_relays, open_derp, seed_node, send_registration, wait_derp,
};

/// The period the cells run the server's keepalive at, in place of its 30 s
/// (`rc.derp_ping_every`).
const PING_EVERY: Duration = Duration::from_secs(1);
/// Three periods with no frame from the node end its socket.
const DEADLINE: Duration = Duration::from_secs(3 * PING_EVERY.as_secs());
/// What a loaded runner may add to the deadline before a cell reads the end:
/// the timer's wake, the teardown, and the look that finds it.
const SLACK: Duration = Duration::from_secs(2);

/// The server's keepalive at [`PING_EVERY`].
fn short_keepalive(s: &mut roomler_ai_config::Settings) {
    s.rc.derp_ping_every = Some(PING_EVERY);
}

fn oid(hex: &str) -> ObjectId {
    ObjectId::parse_str(hex).unwrap()
}

/// What a node's reading came to.
struct Reading {
    ws: Ws,
    /// The server's Pings it read. tungstenite answers each one on the read
    /// after.
    pings: usize,
    /// The socket ended while the node read it.
    ended: bool,
}

/// Read `ws` as every daemon that dials `/derp` reads its socket, so that each
/// server Ping is answered, until `stop` fires or the socket ends; then hand it
/// back, read no more. The node sends nothing of its own, as a daemon older
/// than agent-v0.3.0-rc.293 on an idle link.
async fn read_until(mut ws: Ws, mut stop: oneshot::Receiver<()>) -> Reading {
    let mut pings = 0;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => return Reading { ws, pings, ended: false },
            frame = ws.next() => match frame {
                Some(Ok(Message::Ping(_))) => pings += 1,
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                    return Reading { ws, pings, ended: true };
                }
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Send a Ping every [`PING_EVERY`] and read nothing, until `stop` fires; then
/// hand the socket back. `false` once a Ping could not be written.
async fn ping_until(mut ws: Ws, mut stop: oneshot::Receiver<()>) -> (Ws, bool) {
    let mut tick = tokio::time::interval(PING_EVERY);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => return (ws, true),
            _ = tick.tick() => {
                if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return (ws, false);
                }
            }
        }
    }
}

/// A node's registered `/derp` socket, read by a task that answers the
/// server's Pings.
struct Node {
    stop: oneshot::Sender<()>,
    reader: tokio::task::JoinHandle<Reading>,
}

impl Node {
    /// Upgrade a `/derp` socket of `token`, send its registration frame for
    /// `key`, and read it from then on.
    async fn register(app: &TestApp, token: &str, key: [u8; 32]) -> Self {
        let mut ws = open_derp(app, token).await;
        send_registration(&mut ws, key).await;
        let (stop, stopped) = oneshot::channel();
        let reader = tokio::spawn(read_until(ws, stopped));
        Self { stop, reader }
    }

    /// The node stops reading, so it answers nothing, and sends nothing,
    /// without closing: as a laptop that slept or a NAT that dropped its
    /// mapping leaves its socket. Returns the socket, which it read until now.
    async fn silence(self, what: &str) -> Ws {
        let read = self.stop_reading().await;
        assert!(
            !read.ended,
            "{what}: the socket ended while the node still read it"
        );
        read.ws
    }

    async fn stop_reading(self) -> Reading {
        let _ = self.stop.send(());
        self.reader.await.unwrap()
    }
}

/// Whether `holds` is true by `by`, looked at every 50 ms. The clock is read
/// before each look, so a look that finds it false was made at the time read
/// or later.
async fn holds_by(by: Instant, mut holds: impl FnMut() -> bool) -> bool {
    loop {
        let now = Instant::now();
        if holds() {
            return true;
        }
        if now >= by {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How many of `agent`'s DERP connections `app`'s pod keeps (FR-155 P1d's
/// record, which a socket's teardown releases).
fn connections(app: &TestApp, agent: ObjectId, tenant: ObjectId) -> usize {
    app.state
        .network()
        .derp_generations
        .generations()
        .into_iter()
        .filter(|(a, t, _)| (*a, *t) == (agent, tenant))
        .count()
}

/// The directory token `app`'s pod keeps for its registration of `key` (C-5).
fn token_of(app: &TestApp, network: ObjectId, key: [u8; 32]) -> Option<String> {
    app.state
        .network()
        .derp_presence_tokens
        .get(&(network, key))
        .map(|token| token.value().clone())
}

/// The directory's record for `key`, and whether the network's index names it.
async fn directory(
    dir: &OwnershipDirectory,
    network: ObjectId,
    key: [u8; 32],
) -> (Option<String>, bool) {
    let net = network.to_hex();
    let record = dir.get(&derp_key(&net, &pk_hex(&key))).await.unwrap();
    let indexed = dir
        .set_members(&derpnet_key(&net))
        .await
        .unwrap()
        .contains(&pk_hex(&key));
    (record, indexed)
}

/// Wait until `app`'s pod holds a registration of `key` whose directory token
/// is not `before`, and the directory's record is that token; return it.
async fn registered_anew(
    app: &TestApp,
    dir: &OwnershipDirectory,
    network: ObjectId,
    key: [u8; 32],
    before: Option<&str>,
) -> String {
    let by = Instant::now() + Duration::from_secs(5);
    loop {
        if derp_registered(app, network, key)
            && let Some(token) = token_of(app, network, key)
            && Some(token.as_str()) != before
            && directory(dir, network, key).await.0.as_deref() == Some(token.as_str())
        {
            return token;
        }
        assert!(
            Instant::now() < by,
            "the registration never landed on {}",
            app.state.pod.pod_id
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `app`'s pod holds the registration of `key` whose directory token is
/// `token`, whole: in the registry and the cancels, with its token kept, and
/// the directory's record and the network's index name it.
async fn assert_holds(
    app: &TestApp,
    dir: &OwnershipDirectory,
    network: ObjectId,
    key: [u8; 32],
    token: &str,
    what: &str,
) {
    assert!(
        derp_registered(app, network, key),
        "{what}: the registration left the registry"
    );
    assert!(
        app.state
            .network()
            .derp_cancels
            .contains_key(&(network, key)),
        "{what}: its cancel left the cancels"
    );
    assert_eq!(
        token_of(app, network, key).as_deref(),
        Some(token),
        "{what}: the token its pod keeps"
    );
    let (record, indexed) = directory(dir, network, key).await;
    assert_eq!(
        record.as_deref(),
        Some(token),
        "{what}: the directory's record"
    );
    assert!(
        indexed,
        "{what}: the network's index no longer names the key"
    );
}

/// Whether what `ws` can still read runs out within [`SLACK`]: the Pings the
/// server sent before it ended the socket, then the end. The server's teardown
/// is done by then, as it drops the socket only after it.
async fn drained(ws: &mut Ws) -> bool {
    tokio::time::timeout(SLACK, async { while let Some(Ok(_)) = ws.next().await {} })
        .await
        .is_ok()
}

/// Whether `app`'s pod counts no relay socket by [`SLACK`] from now: a socket's
/// place in the socket budget goes at the end of its task.
async fn relay_sockets_gone(app: &TestApp) -> bool {
    let budget = &app.state.socket_budget;
    holds_by(Instant::now() + SLACK, || {
        budget.gauges(Role::Relay).sockets == 0
    })
    .await
}

/// A node that stops reading and sends nothing, without closing. While it
/// read, it answered the server's Pings and stayed past a deadline; once
/// silent, the server ends its socket within the deadline, as a lost link. Its
/// registration leaves the registry, the cancels, the record of its
/// connections, the socket budget and the directory, and its socket is closed.
#[tokio::test]
async fn a_node_gone_silent_is_ended_within_the_deadline_and_its_registration_let_go() {
    let app = TestApp::spawn_with_settings(short_keepalive).await;
    let seeded = app.seed_tenant("derpquiet").await;
    let (agent_id, token) = enroll(&app, &seeded, "derpquiet-machine").await;
    let key = [0x46; 32];
    let network = seed_node(
        &app,
        &seeded,
        &agent_id,
        "derpquiet-machine",
        key,
        "100.64.46.1",
    )
    .await;
    let (agent, tenant) = (oid(&agent_id), oid(&seeded.tenant_id));
    let dir = app.state.cluster_directory.clone();

    let node = Node::register(&app, &token, key).await;
    wait_derp(&app, network, key, true).await;
    if let Some(dir) = &dir {
        registered_anew(&app, dir, network, key, None).await;
    }
    // While it reads, it answers the server's Pings: past a deadline from its
    // registration, it is registered still.
    tokio::time::sleep(DEADLINE + PING_EVERY).await;
    assert!(
        derp_registered(&app, network, key),
        "the server ended a node that answered its Pings"
    );
    assert_eq!(connections(&app, agent, tenant), 1);

    let mut ws = node.silence("the node").await;
    let silent_at = Instant::now();
    let ended = holds_by(silent_at + DEADLINE + SLACK, || {
        !derp_registered(&app, network, key)
    })
    .await;
    assert!(
        ended,
        "the node was registered still {:?} after it went silent",
        DEADLINE + SLACK
    );
    assert!(
        drained(&mut ws).await,
        "the server let the registration go and left the socket open"
    );
    assert!(
        !app.state
            .network()
            .derp_cancels
            .contains_key(&(network, key)),
        "its cancel stayed"
    );
    assert_eq!(
        connections(&app, agent, tenant),
        0,
        "the record of its connections"
    );
    assert_eq!(token_of(&app, network, key), None, "its directory token");
    assert!(
        relay_sockets_gone(&app).await,
        "its place in the socket budget: {:?}",
        app.state.socket_budget.gauges(Role::Relay)
    );
    if let Some(dir) = &dir {
        assert_eq!(
            directory(dir, network, key).await,
            (None, false),
            "the directory's record and the network's index"
        );
    }
}

/// A healthy node is never ended by the deadline, though it sends no data:
/// one that reads, so it answers the server's Pings as every daemon that dials
/// `/derp` does, and one that reads nothing and sends a Ping of its own each
/// period. Both stay registered past three deadlines, the one that reads was
/// pinged all along, and each relays to the other after.
#[tokio::test]
async fn a_node_that_answers_or_pings_stays_registered_and_relays_past_three_deadlines() {
    let app = TestApp::spawn_with_settings(short_keepalive).await;
    let seeded = app.seed_tenant("derpidle").await;
    let (answers_id, answers_token) = enroll(&app, &seeded, "derpidle-answers").await;
    let (pings_id, pings_token) = enroll(&app, &seeded, "derpidle-pings").await;
    let (answers_key, pings_key) = ([0x61; 32], [0x62; 32]);
    let network = seed_node(
        &app,
        &seeded,
        &answers_id,
        "derpidle-answers",
        answers_key,
        "100.64.61.1",
    )
    .await;
    seed_node(
        &app,
        &seeded,
        &pings_id,
        "derpidle-pings",
        pings_key,
        "100.64.62.1",
    )
    .await;

    let answers = Node::register(&app, &answers_token, answers_key).await;
    let mut ws = open_derp(&app, &pings_token).await;
    send_registration(&mut ws, pings_key).await;
    let (stop_pinging, stopped) = oneshot::channel();
    let pinger = tokio::spawn(ping_until(ws, stopped));
    wait_derp(&app, network, answers_key, true).await;
    wait_derp(&app, network, pings_key, true).await;

    let nodes = [
        (answers_key, "the node that answers"),
        (pings_key, "the node that pings"),
    ];
    let start = Instant::now();
    while start.elapsed() < 3 * DEADLINE + PING_EVERY {
        for (key, what) in nodes {
            assert!(
                derp_registered(&app, network, key),
                "{what} lost its registration {:?} in",
                start.elapsed()
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let read = answers.stop_reading().await;
    let _ = stop_pinging.send(());
    let (mut pinging, wrote) = pinger.await.unwrap();
    assert!(
        !read.ended,
        "the server ended a node that answered its Pings"
    );
    assert!(wrote, "the server ended a node that sent its own Pings");
    assert!(
        read.pings >= 3,
        "the server sent {} Pings in {:?}",
        read.pings,
        start.elapsed()
    );
    let mut answering = read.ws;
    assert!(
        derp_relays(&mut answering, answers_key, &mut pinging, pings_key).await,
        "a frame from the node that answers did not reach the node that pings"
    );
    assert!(
        derp_relays(&mut pinging, pings_key, &mut answering, answers_key).await,
        "a frame from the node that pings did not reach the node that answers"
    );
}

/// A socket that is upgraded and never sends its registration frame is
/// dropped within the deadline, with nothing written, and leaves the socket
/// budget. No daemon does this: each sends the frame the moment its upgrade is
/// done.
#[tokio::test]
async fn a_socket_that_never_sends_its_registration_is_dropped_within_the_deadline() {
    let app = TestApp::spawn_with_settings(short_keepalive).await;
    let seeded = app.seed_tenant("derpmute").await;
    let (agent_id, token) = enroll(&app, &seeded, "derpmute-machine").await;
    seed_node(
        &app,
        &seeded,
        &agent_id,
        "derpmute-machine",
        [0x47; 32],
        "100.64.47.1",
    )
    .await;
    let budget = &app.state.socket_budget;

    let mut ws = open_derp(&app, &token).await;
    let opened = Instant::now();
    assert!(
        holds_by(opened + SLACK, || budget.gauges(Role::Relay).waiting == 1).await,
        "the socket never waited for its registration: {:?}",
        budget.gauges(Role::Relay)
    );
    let end = tokio::time::timeout(DEADLINE + SLACK, ws.next()).await;
    let took = opened.elapsed();
    let Ok(end) = end else {
        panic!(
            "the socket was open still {:?} after its upgrade",
            DEADLINE + SLACK
        );
    };
    assert!(
        matches!(end, Some(Err(_))),
        "the server wrote to the socket: {end:?}"
    );
    // The end was read at `took` or earlier: a second short of the deadline
    // is a deadline that did not hold.
    assert!(
        took >= DEADLINE - Duration::from_secs(1),
        "the socket was dropped {took:?} after its upgrade, before its deadline"
    );
    assert!(
        relay_sockets_gone(&app).await,
        "its place in the socket budget: {:?}",
        budget.gauges(Role::Relay)
    );
}

/// The end of a socket whose key a newer registration took leaves that
/// registration whole. On its own pod, the newer socket took the registry's
/// entry and the cancel (last writer wins) while the older one stayed open; on
/// another pod, the newer socket took the directory's record. Each time, the
/// older socket goes silent and is ended within the deadline, and the newer
/// registration keeps the registry's entry, the cancel, its token, the
/// directory's record and the network's index. The key is the only one in its
/// network, so no convergence sweep closes a socket (C-5 rehomes a network of
/// two members or more): the deadline is the only end in play.
#[tokio::test]
async fn the_end_of_a_silent_socket_leaves_a_newer_registration_of_its_key_on_its_pod_or_another() {
    a_silent_sockets_end_leaves_the_newer_registration_with(at_default).await;
}

/// FR-162 AC7: the same move to another pod with the socket budget at `act`
/// on both pods. The deadline ends each silent socket, and the budget ends
/// none.
#[tokio::test]
async fn the_end_of_a_silent_socket_leaves_a_newer_registration_of_its_key_on_its_pod_or_another_at_act()
 {
    the_budget_ended_nothing(
        &a_silent_sockets_end_leaves_the_newer_registration_with(at_act).await,
    );
}

/// The cell above on two pods whose socket budget `budget` sets; it hands its
/// pods back.
async fn a_silent_sockets_end_leaves_the_newer_registration_with(
    budget: BudgetSettings,
) -> Vec<TestApp> {
    let (app1, app2) = TestApp::spawn_pair(move |s| {
        short_keepalive(s);
        budget(s);
    })
    .await;
    let Some(dir) = app1.state.cluster_directory.clone() else {
        eprintln!("skipping: no Redis available");
        return vec![app1, app2];
    };
    let seeded = app1.seed_tenant("derpnewer").await;
    let (agent_id, token) = enroll(&app1, &seeded, "derpnewer-machine").await;
    let key = [0x48; 32];
    let network = seed_node(
        &app1,
        &seeded,
        &agent_id,
        "derpnewer-machine",
        key,
        "100.64.48.1",
    )
    .await;
    let (agent, tenant) = (oid(&agent_id), oid(&seeded.tenant_id));

    // On its own pod: the newer socket takes the registration, and the older
    // one stays open, read and pinged.
    let older = Node::register(&app1, &token, key).await;
    let older_token = registered_anew(&app1, &dir, network, key, None).await;
    let newer = Node::register(&app1, &token, key).await;
    let newer_token = registered_anew(&app1, &dir, network, key, Some(&older_token)).await;
    assert_eq!(
        connections(&app1, agent, tenant),
        2,
        "the older socket is open beside the newer"
    );

    let mut ws = older.silence("the older socket").await;
    let silent_at = Instant::now();
    let ended = holds_by(silent_at + DEADLINE + SLACK, || {
        connections(&app1, agent, tenant) == 1
    })
    .await;
    assert!(
        ended,
        "the older socket was open still {:?} after it went silent",
        DEADLINE + SLACK
    );
    assert!(
        drained(&mut ws).await,
        "the older socket's connection is gone and its socket open"
    );
    assert_holds(
        &app1,
        &dir,
        network,
        key,
        &newer_token,
        "the newer registration, on the same pod",
    )
    .await;

    // On another pod: a newer socket there takes the directory's record, and
    // the first pod keeps its own registration of the key, with nothing to
    // move it.
    let newest = Node::register(&app2, &token, key).await;
    let newest_token = registered_anew(&app2, &dir, network, key, None).await;
    assert_eq!(
        OwnerRecord::parse(&newest_token).map(|record| record.pod_id),
        Some(app2.state.pod.pod_id.clone())
    );
    assert!(
        derp_registered(&app1, network, key),
        "the first pod holds its registration of the key still"
    );

    let mut ws = newer.silence("the newer socket").await;
    let silent_at = Instant::now();
    let ended = holds_by(silent_at + DEADLINE + SLACK, || {
        !derp_registered(&app1, network, key)
    })
    .await;
    assert!(
        ended,
        "the first pod held the key still {:?} after its socket went silent",
        DEADLINE + SLACK
    );
    assert!(
        drained(&mut ws).await,
        "the first pod let the key go and left its socket open"
    );
    assert_eq!(connections(&app1, agent, tenant), 0);
    assert_eq!(
        token_of(&app1, network, key),
        None,
        "the first pod keeps a token for the key"
    );
    assert_holds(
        &app2,
        &dir,
        network,
        key,
        &newest_token,
        "the registration on the other pod",
    )
    .await;
    assert_eq!(connections(&app2, agent, tenant), 1);
    let read = newest.stop_reading().await;
    assert!(
        !read.ended,
        "the server ended the newest socket, which read all along"
    );
    vec![app1, app2]
}
