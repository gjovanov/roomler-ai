// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a forward's flows: the table, the forward gate read again, the
//! end, and a resumed session's report.

use std::collections::HashSet;

use bson::{DateTime, doc};
use roomler_ai_remote_control::error::Error as RcError;
use tracing::Level;
use tunnel_core::policy::{DestinationRule, HostPattern, PolicySubject, PolicyTarget, PortRange};

use super::*;

const HOST: &str = "db.internal";
const PORT: u16 = 5432;

/// One org's forwards: the owner, the owner's device and tunnel client, and
/// the exit they open sessions to.
#[derive(Debug, Clone, Copy)]
struct Org {
    tenant: ObjectId,
    owner: ObjectId,
    device: ObjectId,
    client: ObjectId,
    exit: ObjectId,
}

impl Org {
    fn new() -> Self {
        Self {
            tenant: ObjectId::new(),
            owner: ObjectId::new(),
            device: ObjectId::new(),
            client: ObjectId::new(),
            exit: ObjectId::new(),
        }
    }

    /// A session the org's device opened to its exit.
    fn device_session(self) -> FlowSession {
        FlowSession {
            principal: Principal::Agent(self.device),
            origin_tenant: self.tenant,
            owner: self.owner,
            admitted_gen: 0,
            exit: self.exit,
            policy_tenant: self.tenant,
        }
    }

    /// A session the org's tunnel client, admitted at generation 1, opened
    /// to its exit.
    fn client_session(self) -> FlowSession {
        FlowSession {
            principal: Principal::TunnelClient(self.client),
            admitted_gen: 1,
            ..self.device_session()
        }
    }

    /// What the org's database answers: its device and exit online, its
    /// tunnel client online at generation 1, the owner a member, and
    /// `policies` live.
    fn reader(self, policies: Vec<TunnelPolicy>) -> Reader {
        Reader {
            devices: vec![
                device(self.device, self.tenant, "online"),
                device(self.exit, self.tenant, "online"),
            ],
            clients: vec![tunnel_client(self, "online", 1)],
            policies,
            members: HashSet::from([(self.tenant, self.owner)]),
            ..Reader::default()
        }
    }

    /// The kept session the org's device opened to its exit, as a report
    /// reads it.
    fn kept(self, live: bool) -> KeptView {
        KeptView {
            live,
            tenant: self.tenant,
            owner: self.owner,
            client: self.device,
            exit: self.exit,
        }
    }
}

/// A flow of `session` to `HOST:PORT`.
fn row(session: FlowSession, flow_id: u32, udp: bool) -> FlowRow {
    FlowRow {
        session_id: ObjectId::new(),
        session,
        flow_id,
        udp,
        dst_host: HOST.into(),
        dst_port: PORT,
    }
}

fn device(id: ObjectId, tenant: ObjectId, status: &str) -> Agent {
    let now = DateTime::now();
    bson::from_document(doc! {
        "_id": id,
        "tenant_id": tenant,
        "owner_user_id": ObjectId::new(),
        "name": "device",
        "machine_id": id.to_hex(),
        "os": "linux",
        "agent_token_hash": "hash",
        "status": status,
        "last_seen_at": now,
        "created_at": now,
        "updated_at": now,
    })
    .expect("a device row")
}

fn deleted(mut agent: Agent) -> Agent {
    agent.deleted_at = Some(DateTime::now());
    agent
}

/// The org's tunnel client, of the owner, at generation `token_gen`.
fn tunnel_client(org: Org, status: &str, token_gen: u32) -> TunnelClient {
    let now = DateTime::now();
    let mut client: TunnelClient = bson::from_document(doc! {
        "_id": org.client,
        "tenant_id": org.tenant,
        "owner_user_id": org.owner,
        "name": "client",
        "machine_id": org.client.to_hex(),
        "os": "linux",
        "client_version": "0.4.0",
        "status": status,
        "last_seen_at": now,
        "created_at": now,
        "updated_at": now,
    })
    .expect("a tunnel client row");
    client.token_gen = token_gen;
    client
}

/// A live policy of `org` admitting `subjects` to `HOST:PORT`, any
/// protocol, on every device.
fn policy(org: Org, subjects: Vec<PolicySubject>) -> TunnelPolicy {
    let now = DateTime::now();
    TunnelPolicy {
        id: Some(ObjectId::new()),
        tenant_id: org.tenant,
        name: "grant".into(),
        subjects,
        targets: vec![PolicyTarget::AllAgents],
        allowlist: vec![DestinationRule {
            host_pattern: HostPattern::Exact(HOST.into()),
            port_range: PortRange {
                low: PORT,
                high: PORT,
            },
            proto: ProtocolKind::Any,
        }],
        max_concurrent_flows: None,
        max_bytes_per_session: None,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    }
}

fn names_owner(org: Org) -> TunnelPolicy {
    policy(org, vec![PolicySubject::UserId { user_id: org.owner }])
}

fn names_device(org: Org) -> TunnelPolicy {
    policy(
        org,
        vec![PolicySubject::AgentId {
            agent_id: org.device,
        }],
    )
}

fn names_role(org: Org, role_id: ObjectId) -> TunnelPolicy {
    policy(org, vec![PolicySubject::RoleId { role_id }])
}

fn all_users(org: Org) -> TunnelPolicy {
    policy(org, vec![PolicySubject::AllUsers])
}

/// A pass's reads, answered from memory and each counted by name; a read
/// named in `failing` fails.
#[derive(Default)]
struct Reader {
    devices: Vec<Agent>,
    clients: Vec<TunnelClient>,
    policies: Vec<TunnelPolicy>,
    roles: Vec<ObjectId>,
    /// `(org, person)`: the memberships that hold.
    members: HashSet<(ObjectId, ObjectId)>,
    failing: HashSet<&'static str>,
    asked: Mutex<Vec<&'static str>>,
}

impl Reader {
    fn failing(mut self, read: &'static str) -> Self {
        self.failing.insert(read);
        self
    }

    fn answer<T>(
        &self,
        read: &'static str,
        answer: DaoResult<T>,
    ) -> std::future::Ready<DaoResult<T>> {
        self.asked.lock().unwrap().push(read);
        std::future::ready(if self.failing.contains(read) {
            Err(DaoError::Validation(format!("the {read} read failed")))
        } else {
            answer
        })
    }

    /// How many times a pass asked for `read`.
    fn asked(&self, read: &str) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|r| **r == read)
            .count()
    }
}

impl FlowReader for Reader {
    fn devices(&self, ids: &[ObjectId]) -> impl Future<Output = DaoResult<Vec<Agent>>> + Send {
        let rows = self
            .devices
            .iter()
            .filter(|a| a.id.is_some_and(|id| ids.contains(&id)))
            .cloned()
            .collect();
        self.answer("devices", Ok(rows))
    }

    fn tunnel_client(
        &self,
        tenant: ObjectId,
        id: ObjectId,
    ) -> impl Future<Output = DaoResult<TunnelClient>> + Send {
        let row = self
            .clients
            .iter()
            .find(|c| c.id == Some(id) && c.tenant_id == tenant)
            .cloned()
            .ok_or(DaoError::NotFound);
        self.answer("client", row)
    }

    fn policies(
        &self,
        tenant: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<TunnelPolicy>>> + Send {
        let live = self
            .policies
            .iter()
            .filter(|p| p.tenant_id == tenant)
            .cloned()
            .collect();
        self.answer("policies", Ok(live))
    }

    fn roles(
        &self,
        _tenant: ObjectId,
        _user: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<ObjectId>>> + Send {
        self.answer("roles", Ok(self.roles.clone()))
    }

    fn is_member(
        &self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<bool>> + Send {
        self.answer("member", Ok(self.members.contains(&(tenant, user))))
    }
}

/// The devices connected to this pod's hub, answered as
/// [`Hub::tell_flow_end`] answers for them: each connection's word and the
/// flows it was told. Every ask is kept.
#[derive(Default)]
struct Teller {
    conns: Mutex<HashMap<ObjectId, (bool, HashSet<FlowKey>)>>,
    asked: Mutex<Vec<(ObjectId, ObjectId, FlowKey)>>,
}

impl Teller {
    /// `device` connects, again or for the first time, with or without the
    /// word: a new connection was told nothing.
    fn connect(&self, device: ObjectId, ends: bool) {
        self.conns
            .lock()
            .unwrap()
            .insert(device, (ends, HashSet::new()));
    }

    /// Every ask: the device, the org it was asked for, the flow.
    fn asked(&self) -> Vec<(ObjectId, ObjectId, FlowKey)> {
        self.asked.lock().unwrap().clone()
    }
}

impl FlowTeller for Teller {
    fn tell_flow_end(
        &self,
        agent: ObjectId,
        tenant: ObjectId,
        flow: FlowKey,
    ) -> RcResult<FlowTold> {
        self.asked.lock().unwrap().push((agent, tenant, flow));
        match self.conns.lock().unwrap().get_mut(&agent) {
            None => Err(RcError::AgentOffline(agent.to_hex())),
            Some((false, _)) => Ok(FlowTold::NoVerb),
            Some((true, told)) => Ok(if told.insert(flow) {
                FlowTold::Sent
            } else {
                FlowTold::AlreadyTold
            }),
        }
    }
}

fn pass<'a>(
    teller: &'a Teller,
    flows: &'a Flows,
    counters: &'a SshAccessPasses,
    reader: &'a Reader,
) -> Pass<'a, Teller, Reader> {
    Pass {
        teller,
        flows,
        counters,
        reader,
        enforced: true,
    }
}

/// The gate's answer for `row`, read with `reader` in a pass of its own.
async fn decide_one(row: &FlowRow, reader: &Reader, enforced: bool) -> FlowDecision {
    let mut reads = Reads::default();
    reads.read_devices(reader, std::slice::from_ref(row)).await;
    decide(row, &mut reads, reader, enforced).await
}

/// Run `f` with every event at `level` or above captured, through the one
/// capture helper; return its value and the text.
fn capture<T>(level: Level, f: impl FnOnce() -> T) -> (T, String) {
    let buf = roomler_log_capture::Captured::default();
    let subscriber = roomler_log_capture::fmt(buf.clone())
        .with_max_level(level)
        .finish();
    let out = roomler_log_capture::with_default(subscriber, f);
    (out, buf.text())
}

/// [`capture`], for a future.
async fn captured<F: Future>(level: Level, f: F) -> (F::Output, String) {
    let buf = roomler_log_capture::Captured::default();
    let subscriber = roomler_log_capture::fmt(buf.clone())
        .with_max_level(level)
        .finish();
    let out = roomler_log_capture::with_default_async(subscriber, f).await;
    (out, buf.text())
}

/// The lines of `text` that say `rc access ended`.
fn ended_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| l.contains("rc access ended"))
        .collect()
}

/// A flow leaves the table when it closes or its exit refuses it, and a
/// session's flows leave it when the session ends. A TCP and a UDP flow of
/// one id are two flows, and a flow recorded again stays as it was.
#[test]
fn a_flow_leaves_the_table_when_it_closes_and_when_its_session_ends() {
    let s = Org::new().device_session();
    let flows = Flows::default();
    let (a, b) = (ObjectId::new(), ObjectId::new());
    for (sid, flow_id, udp) in [(a, 1, false), (a, 1, true), (a, 2, false), (b, 1, false)] {
        assert_eq!(
            flows.record(sid, s, flow_id, udp, HOST, PORT),
            Recorded::Recorded
        );
    }
    assert_eq!(flows.record(a, s, 1, false, HOST, PORT), Recorded::Recorded);
    assert_eq!(flows.len(), 4);

    assert!(flows.remove(a, 1, false));
    assert!(!flows.remove(a, 1, false), "a flow closes once");
    assert!(flows.holds(a, 1, true), "the UDP flow of the same id stays");
    assert_eq!(flows.len(), 3);

    assert_eq!(flows.end_session(a), 2);
    assert_eq!(flows.end_session(a), 0);
    assert_eq!(flows.len(), 1);

    assert!(flows.remove(b, 1, false));
    assert!(flows.is_empty());
    assert!(
        flows.rows(Scope::Held).is_empty(),
        "a session without flows leaves the table"
    );
}

/// Past a session's bound, or the pod's, a flow is not recorded; a flow
/// already recorded stays, and a close makes room. A session's bound is said
/// once.
#[test]
fn a_session_and_the_pod_have_a_bound() {
    let s = Org::new().device_session();
    let flows = Flows::bounded(2, 3);
    let (a, b, c) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
    let (recorded, lines) = capture(Level::WARN, || {
        [
            flows.record(a, s, 1, false, HOST, PORT),
            flows.record(a, s, 2, false, HOST, PORT),
            flows.record(a, s, 3, false, HOST, PORT),
            flows.record(a, s, 4, true, HOST, PORT),
            flows.record(a, s, 2, false, HOST, PORT),
            flows.record(b, s, 1, false, HOST, PORT),
            flows.record(b, s, 2, false, HOST, PORT),
            flows.record(c, s, 1, false, HOST, PORT),
        ]
    });
    assert_eq!(
        recorded,
        [
            Recorded::Recorded,
            Recorded::Recorded,
            Recorded::SessionFull,
            Recorded::SessionFull,
            Recorded::Recorded,
            Recorded::Recorded,
            Recorded::PodFull,
            Recorded::PodFull,
        ]
    );
    assert_eq!(
        lines.matches("a tunnel session reached its bound").count(),
        1,
        "{lines}"
    );
    assert_eq!(flows.len(), 3);
    assert!(
        flows.rows(Scope::Held).iter().all(|r| r.session_id != c),
        "a session past the pod's bound is not taken in"
    );

    assert!(flows.remove(a, 1, false));
    assert_eq!(flows.record(b, s, 2, false, HOST, PORT), Recorded::Recorded);
}

/// A host of `len` bytes.
fn host(len: usize) -> String {
    "h".repeat(len)
}

/// The table looks at the gate's host bound as well: a flow whose host is
/// longer than [`MAX_HOST_BYTES`] is not recorded, and nothing of it is kept,
/// while a host of exactly the bound is recorded. The bound is said once a minute.
#[test]
fn a_flow_with_an_overlong_host_is_not_recorded() {
    let s = Org::new().device_session();
    let flows = Flows::default();
    let sid = ObjectId::new();
    let (recorded, lines) = capture(Level::WARN, || {
        [
            flows.record(sid, s, 1, false, &host(64 * 1024), PORT),
            flows.record(sid, s, 2, true, &host(MAX_HOST_BYTES + 1), PORT),
        ]
    });
    assert_eq!(recorded, [Recorded::HostTooLong, Recorded::HostTooLong]);
    assert!(flows.is_empty(), "nothing of an overlong flow is kept");
    assert!(
        flows.rows(Scope::Held).is_empty(),
        "an overlong flow opens no session entry"
    );
    assert_eq!(
        lines.matches("names a host longer than its bound").count(),
        1,
        "{lines}"
    );

    assert_eq!(
        flows.record(sid, s, 3, false, &host(MAX_HOST_BYTES), PORT),
        Recorded::Recorded,
        "the control: a host of the bound is recorded"
    );
    assert!(flows.holds(sid, 3, false));
    assert!(!flows.holds(sid, 1, false) && !flows.holds(sid, 2, true));
}

/// A report's rows whose host is longer than [`MAX_HOST_BYTES`] are dropped
/// and counted before anything is recorded: a report of a session's bound of
/// them records none, while one of hosts of exactly the bound records all.
#[test]
fn a_report_of_overlong_hosts_records_none() {
    let s = Org::new().device_session();
    let flows = Flows::default();
    let report = |len: usize| -> Vec<TunnelFlowReport> {
        (1..=MAX_FLOWS_PER_SESSION as u32)
            .map(|flow_id| TunnelFlowReport {
                flow_id,
                proto: ProtocolKind::Tcp,
                dst_host: host(len),
                dst_port: PORT,
            })
            .collect()
    };

    let overlong = ObjectId::new();
    assert_eq!(
        record_report(&flows, overlong, s, &report(MAX_HOST_BYTES + 1)),
        Report::Recorded {
            recorded: 0,
            overlong: MAX_FLOWS_PER_SESSION
        }
    );
    assert!(flows.is_empty(), "no overlong row is recorded");

    let at_the_bound = ObjectId::new();
    assert_eq!(
        record_report(&flows, at_the_bound, s, &report(MAX_HOST_BYTES)),
        Report::Recorded {
            recorded: MAX_FLOWS_PER_SESSION,
            overlong: 0
        },
        "the control"
    );
    assert_eq!(flows.len(), MAX_FLOWS_PER_SESSION);

    let mixed = ObjectId::new();
    let mut rows = report(MAX_HOST_BYTES + 1);
    rows.push(TunnelFlowReport {
        flow_id: 0,
        proto: ProtocolKind::Udp,
        dst_host: HOST.into(),
        dst_port: PORT,
    });
    assert_eq!(
        record_report(&flows, mixed, s, &rows),
        Report::Recorded {
            recorded: 1,
            overlong: MAX_FLOWS_PER_SESSION
        },
        "a flow after the overlong rows is recorded"
    );
    assert!(flows.holds(mixed, 0, true));
}

/// A pass takes the flows of its scope: a person's in an org, an org's, or
/// every flow this pod holds. The org is the one whose policies decide.
#[test]
fn a_pass_takes_the_flows_of_its_scope() {
    let (one, other) = (Org::new(), Org::new());
    let colleague = Org {
        owner: ObjectId::new(),
        ..one
    };
    let flows = Flows::default();
    let (mine, theirs, elsewhere) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
    for (sid, org) in [(mine, one), (theirs, colleague), (elsewhere, other)] {
        flows.record(sid, org.device_session(), 1, false, HOST, PORT);
    }
    let sessions = |scope| {
        let mut ids: Vec<ObjectId> = flows.rows(scope).iter().map(|r| r.session_id).collect();
        ids.sort();
        ids
    };
    let sorted = |mut ids: Vec<ObjectId>| {
        ids.sort();
        ids
    };

    assert_eq!(sessions(Scope::Person(one.tenant, one.owner)), [mine]);
    assert!(
        sessions(Scope::Person(other.tenant, one.owner)).is_empty(),
        "the person's flows in another org"
    );
    assert_eq!(sessions(Scope::Org(one.tenant)), sorted(vec![mine, theirs]));
    assert_eq!(sessions(Scope::Held), sorted(vec![mine, theirs, elsewhere]));
}

/// The re-check drops the flows of every session this pod holds no part of.
#[test]
fn the_sweep_drops_the_flows_of_a_session_this_pod_holds_no_part_of() {
    let s = Org::new().device_session();
    let flows = Flows::default();
    let (held, gone) = (ObjectId::new(), ObjectId::new());
    for flow_id in 1..=2 {
        flows.record(held, s, flow_id, false, HOST, PORT);
        flows.record(gone, s, flow_id, true, HOST, PORT);
    }
    assert_eq!(flows.sweep(|sid, _| sid == held), 2);
    assert_eq!(flows.len(), 2);
    assert!(flows.holds(held, 1, false));
    assert!(!flows.holds(gone, 1, true));
    assert_eq!(flows.sweep(|sid, _| sid == held), 0);
}

/// FR-163 — the re-check's sweep, over the predicate `recheck_here` runs
/// ([`holds_a_part`]), keeps the flows of a kept session while its exit is
/// away: the session has no reply path and its exit no set, and its kept
/// entry holds it. The control: a session this pod holds no part of is
/// swept, while another session in its exit's set and one with a reply path
/// stay.
#[test]
fn a_kept_sessions_flows_survive_the_sweep_while_its_exit_is_away() {
    let (away, here) = (Org::new(), Org::new());
    let flows = Flows::default();
    let [kept_sid, gone_sid, in_set, replying] = [(); 4].map(|()| ObjectId::new());
    flows.record(kept_sid, away.device_session(), 1, true, HOST, PORT);
    flows.record(gone_sid, away.device_session(), 1, false, HOST, PORT);
    flows.record(in_set, here.device_session(), 1, false, HOST, PORT);
    flows.record(replying, here.device_session(), 1, false, HOST, PORT);
    let replies: DashMap<ObjectId, ()> = DashMap::from_iter([(replying, ())]);
    let kept: DashMap<ObjectId, ()> = DashMap::from_iter([(kept_sid, ())]);
    let by_exit: DashMap<ObjectId, HashSet<ObjectId>> =
        DashMap::from_iter([(here.exit, HashSet::from([in_set]))]);

    let gone = flows.sweep(|sid, s| holds_a_part(&replies, &kept, &by_exit, sid, s.exit));

    assert!(
        flows.holds(kept_sid, 1, true),
        "the kept session's flow stays while its exit is away"
    );
    assert_eq!(gone, 1, "the control: only the session held nowhere goes");
    assert!(!flows.holds(gone_sid, 1, false));
    assert!(flows.holds(in_set, 1, false) && flows.holds(replying, 1, false));
}

/// A flow lives while the forward gate admits it: the owner a policy names,
/// while a member; the device a policy names, whoever owns it; a role the
/// owner holds. Anything else ends it, another destination included.
#[tokio::test]
async fn a_flow_lives_while_the_gate_admits_it() {
    let org = Org::new();
    let role = ObjectId::new();
    let tcp = row(org.device_session(), 1, false);
    let udp = row(org.device_session(), 1, true);
    let ends = |d: FlowDecision| matches!(d, FlowDecision::End(_));

    let named = org.reader(vec![names_owner(org)]);
    assert_eq!(decide_one(&tcp, &named, true).await, FlowDecision::Keep);
    assert_eq!(decide_one(&udp, &named, true).await, FlowDecision::Keep);
    let elsewhere = FlowRow {
        dst_port: PORT + 1,
        ..row(org.device_session(), 2, false)
    };
    assert!(ends(decide_one(&elsewhere, &named, true).await));

    let removed = Reader {
        members: HashSet::new(),
        ..org.reader(vec![names_owner(org)])
    };
    assert!(ends(decide_one(&tcp, &removed, true).await));

    let device_named = Reader {
        members: HashSet::new(),
        ..org.reader(vec![names_device(org)])
    };
    assert_eq!(
        decide_one(&tcp, &device_named, true).await,
        FlowDecision::Keep
    );
    assert_eq!(
        device_named.asked("member"),
        0,
        "no policy names the owner: the membership is not read"
    );

    let holds_role = Reader {
        roles: vec![role],
        ..org.reader(vec![names_role(org, role)])
    };
    assert_eq!(
        decide_one(&tcp, &holds_role, true).await,
        FlowDecision::Keep
    );
    let role_taken = org.reader(vec![names_role(org, role)]);
    assert!(ends(decide_one(&tcp, &role_taken, true).await));

    let none = org.reader(vec![]);
    assert!(ends(decide_one(&tcp, &none, true).await));
    assert_eq!(none.asked("roles") + none.asked("member"), 0);
}

/// A row that is gone or refused ends the flows it is part of: the exit's by
/// the forward gate's rule, a device origin's by fleet's rule for a device,
/// a tunnel client's by its admission (its owner a member of its org, its
/// generation the one its socket was admitted at).
#[tokio::test]
async fn a_gone_or_refused_row_ends_its_flows() {
    let org = Org::new();
    let device_flow = row(org.device_session(), 1, false);
    let client_flow = row(org.client_session(), 1, false);
    let reader = |devices: Vec<Agent>, clients: Vec<TunnelClient>| Reader {
        devices,
        clients,
        ..org.reader(vec![all_users(org)])
    };
    let online = |id| device(id, org.tenant, "online");
    let ends_with = |d: FlowDecision, why: &str| assert_eq!(d, FlowDecision::End(why.to_string()));
    let origin_refused = |d: &FlowDecision| matches!(d, FlowDecision::End(why) if why.starts_with(crate::tunnel::REJECT_REASON_ORIGIN_REFUSED));

    let admits = org.reader(vec![all_users(org)]);
    assert_eq!(
        decide_one(&device_flow, &admits, true).await,
        FlowDecision::Keep
    );
    assert_eq!(
        decide_one(&client_flow, &admits, true).await,
        FlowDecision::Keep
    );

    let no_exit = reader(
        vec![online(org.device)],
        vec![tunnel_client(org, "online", 1)],
    );
    ends_with(decide_one(&device_flow, &no_exit, true).await, EXIT_GONE);
    ends_with(decide_one(&client_flow, &no_exit, true).await, EXIT_GONE);
    for exit in [
        deleted(online(org.exit)),
        device(org.exit, org.tenant, "quarantined"),
    ] {
        let refused = reader(vec![online(org.device), exit], vec![]);
        let d = decide_one(&device_flow, &refused, true).await;
        assert!(
            matches!(d, FlowDecision::End(_)) && !origin_refused(&d),
            "{d:?}"
        );
    }

    let no_device = reader(vec![online(org.exit)], vec![]);
    ends_with(
        decide_one(&device_flow, &no_device, true).await,
        ORIGIN_GONE,
    );
    for origin in [
        deleted(online(org.device)),
        device(org.device, org.tenant, "quarantined"),
    ] {
        let refused = reader(vec![origin, online(org.exit)], vec![]);
        let d = decide_one(&device_flow, &refused, true).await;
        assert!(origin_refused(&d), "{d:?}");
    }

    let no_client = reader(org.reader(vec![]).devices, vec![]);
    ends_with(
        decide_one(&client_flow, &no_client, true).await,
        ORIGIN_GONE,
    );
    let quarantined = reader(
        org.reader(vec![]).devices,
        vec![tunnel_client(org, "quarantined", 1)],
    );
    let d = decide_one(&client_flow, &quarantined, true).await;
    assert!(origin_refused(&d), "{d:?}");

    let owner_left = Reader {
        members: HashSet::new(),
        ..org.reader(vec![all_users(org)])
    };
    ends_with(
        decide_one(&client_flow, &owner_left, true).await,
        &format!(
            "{}: {}",
            crate::tunnel::REJECT_REASON_ORIGIN_REFUSED,
            NotAdmitted::OwnerNotMember.reason()
        ),
    );
    assert_eq!(
        decide_one(&device_flow, &owner_left, true).await,
        FlowDecision::Keep,
        "a device's own rule does not read its owner's membership"
    );

    let other_generation = reader(
        org.reader(vec![]).devices,
        vec![tunnel_client(org, "online", 2)],
    );
    let d = decide_one(&client_flow, &other_generation, true).await;
    assert!(origin_refused(&d), "{d:?}");
    assert_eq!(
        decide_one(&client_flow, &other_generation, false).await,
        FlowDecision::Keep,
        "the generation test's switch is off"
    );
}

/// A read the decision needs that fails decides nothing: the flow goes on
/// until the next pass. The owner's roles decide nothing when they fail,
/// unless the flow is admitted without them.
#[tokio::test]
async fn a_read_that_fails_decides_nothing() {
    let org = Org::new();
    let role = ObjectId::new();
    let device_flow = row(org.device_session(), 1, false);
    let client_flow = row(org.client_session(), 1, false);
    let reader = |policies: Vec<TunnelPolicy>| Reader {
        roles: vec![role],
        ..org.reader(policies)
    };

    for (read, flow, policies) in [
        ("devices", &device_flow, vec![names_owner(org)]),
        ("devices", &client_flow, vec![names_owner(org)]),
        ("client", &client_flow, vec![all_users(org)]),
        ("member", &client_flow, vec![all_users(org)]),
        ("policies", &device_flow, vec![all_users(org)]),
        ("member", &device_flow, vec![names_owner(org)]),
        ("roles", &device_flow, vec![names_role(org, role)]),
    ] {
        assert_eq!(
            decide_one(flow, &reader(policies.clone()), true).await,
            FlowDecision::Keep,
            "{read}: the control"
        );
        let d = decide_one(flow, &reader(policies).failing(read), true).await;
        assert!(matches!(d, FlowDecision::Unknown(_)), "{read}: {d:?}");
    }

    let admitted_without = reader(vec![names_role(org, role), names_device(org)]).failing("roles");
    assert_eq!(
        decide_one(&device_flow, &admitted_without, true).await,
        FlowDecision::Keep
    );
}

/// A pass reads each thing once, whatever the number of flows that need it:
/// the devices in one read, each tunnel client, each org's policies, the
/// owner's roles and membership.
#[tokio::test]
async fn a_pass_reads_each_thing_once() {
    let org = Org::new();
    let role = ObjectId::new();
    let flows = Flows::default();
    for session in [org.device_session(), org.client_session()] {
        let sid = ObjectId::new();
        for flow_id in 1..=3 {
            flows.record(sid, session, flow_id, false, HOST, PORT);
            flows.record(sid, session, flow_id, true, HOST, PORT);
        }
    }
    let reader = Reader {
        roles: vec![role],
        ..org.reader(vec![names_owner(org), names_role(org, role)])
    };
    let (teller, counters) = (Teller::default(), SshAccessPasses::default());

    let sent = pass(&teller, &flows, &counters, &reader)
        .run(flows.rows(Scope::Held), Cause::Recheck)
        .await;

    assert_eq!(sent, 0);
    assert!(teller.asked().is_empty(), "every flow is admitted");
    for read in ["devices", "client", "policies", "roles", "member"] {
        assert_eq!(reader.asked(read), 1, "{read}");
    }
}

/// A flow the gate refuses is sent to its exit and to its device origin,
/// each asked for the org whose policies decide it, once per connection: the
/// next pass tells nothing, and a new connection is told again. The record
/// stays until a close takes it out, and the line is written once.
#[tokio::test]
async fn a_refused_flow_is_told_to_its_exit_and_its_device_origin_once_per_connection() {
    let org = Org::new();
    let flows = Flows::default();
    let sid = ObjectId::new();
    flows.record(sid, org.device_session(), 7, false, HOST, PORT);
    let key = FlowKey {
        session_id: sid,
        flow_id: 7,
        udp: false,
    };
    let reader = org.reader(vec![]);
    let (teller, counters) = (Teller::default(), SshAccessPasses::default());
    teller.connect(org.exit, true);
    teller.connect(org.device, true);
    let pass = pass(&teller, &flows, &counters, &reader);

    let (sent, lines) = captured(Level::INFO, async {
        let first = pass
            .run(flows.rows(Scope::Held), Cause::MemberRemoved)
            .await;
        let again = pass.run(flows.rows(Scope::Held), Cause::Recheck).await;
        teller.connect(org.exit, true);
        let reconnected = pass.run(flows.rows(Scope::Held), Cause::Recheck).await;
        [first, again, reconnected]
    })
    .await;

    assert_eq!(sent, [2, 0, 1]);
    assert_eq!(
        teller.asked()[..2],
        [(org.exit, org.tenant, key), (org.device, org.tenant, key)]
    );
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 3);
    assert_eq!(counters.flows_unsent.load(Ordering::SeqCst), 0);
    assert!(flows.holds(sid, 7, false), "the record stays until a close");
    let ended = ended_lines(&lines);
    assert_eq!(ended.len(), 1, "{lines}");
    assert!(
        ended[0].contains(&sid.to_hex()) && ended[0].contains("member_removed"),
        "{lines}"
    );
}

/// An exit that does not advertise `tunnel-flow-end` is sent nothing for a
/// refused flow, and the pass counts it; an exit with the word, in the same
/// pass, is sent its flow end.
#[tokio::test]
async fn an_exit_without_the_word_is_sent_nothing() {
    let (without, with) = (Org::new(), Org::new());
    let flows = Flows::default();
    let (quiet, told) = (ObjectId::new(), ObjectId::new());
    flows.record(quiet, without.client_session(), 1, false, HOST, PORT);
    flows.record(told, with.client_session(), 1, true, HOST, PORT);
    let mut reader = without.reader(vec![]);
    let theirs = with.reader(vec![]);
    reader.devices.extend(theirs.devices);
    reader.clients.extend(theirs.clients);
    reader.members.extend(theirs.members);
    let (teller, counters) = (Teller::default(), SshAccessPasses::default());
    teller.connect(without.exit, false);
    teller.connect(with.exit, true);

    let (sent, lines) = captured(
        Level::DEBUG,
        pass(&teller, &flows, &counters, &reader).run(flows.rows(Scope::Held), Cause::Recheck),
    )
    .await;

    assert_eq!(sent, 1);
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 1);
    assert_eq!(counters.flows_unsent.load(Ordering::SeqCst), 1);
    let ended = ended_lines(&lines);
    assert_eq!(ended.len(), 1, "{lines}");
    assert!(ended[0].contains(&told.to_hex()), "the control: {lines}");
    assert!(
        lines.contains("does not advertise tunnel-flow-end") && lines.contains(&quiet.to_hex()),
        "{lines}"
    );
}

/// A flow the gate admits is kept whoever is connected: an origin or an exit
/// that is away, held or resuming, is no reason to end it, and nobody is
/// asked. A refused flow whose exit is not connected here keeps its record
/// and is told at the next pass after the exit connects.
#[tokio::test]
async fn a_device_away_is_told_at_the_next_pass() {
    let org = Org::new();
    let flows = Flows::default();
    let sid = ObjectId::new();
    flows.record(sid, org.client_session(), 3, false, HOST, PORT);
    let (teller, counters) = (Teller::default(), SshAccessPasses::default());

    let admits = org.reader(vec![names_owner(org)]);
    let sent = pass(&teller, &flows, &counters, &admits)
        .run(flows.rows(Scope::Held), Cause::Recheck)
        .await;
    assert_eq!(sent, 0);
    assert!(teller.asked().is_empty());

    let refuses = org.reader(vec![]);
    let pass = pass(&teller, &flows, &counters, &refuses);
    assert_eq!(pass.run(flows.rows(Scope::Held), Cause::Recheck).await, 0);
    assert_eq!(
        teller.asked().len(),
        1,
        "the exit is asked, and is not here"
    );
    assert!(flows.holds(sid, 3, false));
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 0);
    assert_eq!(counters.flows_unsent.load(Ordering::SeqCst), 0);

    teller.connect(org.exit, true);
    assert_eq!(pass.run(flows.rows(Scope::Held), Cause::Recheck).await, 1);
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 1);
}

// FR-163 — a refused flow's end for a device connected to another pod
// ([`other_pods`]).

use std::sync::atomic::AtomicBool;

use roomler_ai_mod_fleet::access::ALERT_UNREACHED;
use serde_json::json;

use super::other_pods::{FlowEndAsk, MAX_FLOWS_PER_ASK, OtherPods, Told, answer_ask};

/// This pod's id in the cells.
const THIS_POD: &str = "pod-1";

/// One pod: [`Teller`] is its hub, and no device has a presence record, so a
/// pass asks for none elsewhere.
impl OtherPods for Teller {
    fn this_pod(&self) -> &str {
        THIS_POD
    }

    fn presence(
        &self,
        devices: &[ObjectId],
    ) -> impl Future<Output = Result<Vec<Option<String>>, String>> + Send {
        std::future::ready(Ok(vec![None; devices.len()]))
    }

    fn ask(
        &self,
        pod: &str,
        _ask: &FlowEndAsk,
    ) -> impl Future<Output = Result<Vec<Told>, String>> + Send {
        std::future::ready(Err(format!("there is no pod {pod}")))
    }
}

/// This pod and the others, answered from memory: this pod's hub (`here`),
/// each device's presence record, and each other pod's hub, asked with the
/// bus's own body and answer ([`answer_ask`]). A pod in `silent` does not
/// answer, and with `presence_fails` the records cannot be read. Every read
/// and every ask is kept.
#[derive(Default)]
struct Pods {
    here: Teller,
    records: HashMap<ObjectId, String>,
    hubs: HashMap<String, Teller>,
    silent: Mutex<HashSet<String>>,
    presence_fails: AtomicBool,
    reads: Mutex<Vec<Vec<ObjectId>>>,
    asked: Mutex<Vec<(String, FlowEndAsk)>>,
}

impl Pods {
    /// Another pod, `pod`, with a hub of its own.
    fn with_hub(mut self, pod: &str) -> Self {
        self.hubs.insert(pod.to_string(), Teller::default());
        self
    }

    /// `device`'s presence record names `pod`.
    fn on(mut self, device: ObjectId, pod: &str) -> Self {
        self.records
            .insert(device, format!("{pod}/epoch-1/conn-1/1700000000000"));
        self
    }

    fn hub(&self, pod: &str) -> &Teller {
        &self.hubs[pod]
    }

    /// `pod` stops answering, or answers again.
    fn silent(&self, pod: &str, silent: bool) {
        let mut pods = self.silent.lock().unwrap();
        if silent {
            pods.insert(pod.to_string());
        } else {
            pods.remove(pod);
        }
    }

    /// Every ask: the pod, and what it was asked.
    fn asked(&self) -> Vec<(String, FlowEndAsk)> {
        self.asked.lock().unwrap().clone()
    }

    /// Every read of the records: the devices it read.
    fn reads(&self) -> Vec<Vec<ObjectId>> {
        self.reads.lock().unwrap().clone()
    }
}

impl FlowTeller for Pods {
    fn tell_flow_end(
        &self,
        agent: ObjectId,
        tenant: ObjectId,
        flow: FlowKey,
    ) -> RcResult<FlowTold> {
        self.here.tell_flow_end(agent, tenant, flow)
    }
}

impl OtherPods for Pods {
    fn this_pod(&self) -> &str {
        THIS_POD
    }

    fn presence(
        &self,
        devices: &[ObjectId],
    ) -> impl Future<Output = Result<Vec<Option<String>>, String>> + Send {
        self.reads.lock().unwrap().push(devices.to_vec());
        std::future::ready(if self.presence_fails.load(Ordering::SeqCst) {
            Err("the presence records could not be read".to_string())
        } else {
            Ok(devices
                .iter()
                .map(|device| self.records.get(device).cloned())
                .collect())
        })
    }

    fn ask(
        &self,
        pod: &str,
        ask: &FlowEndAsk,
    ) -> impl Future<Output = Result<Vec<Told>, String>> + Send {
        self.asked
            .lock()
            .unwrap()
            .push((pod.to_string(), ask.clone()));
        let answer = if self.silent.lock().unwrap().contains(pod) {
            Err(format!("{pod} did not answer within the deadline"))
        } else {
            match self.hubs.get(pod) {
                Some(hub) => answer_ask(hub, true, &ask.body())
                    .and_then(|answer| Told::read_answer(&answer, ask.flows.len())),
                None => Err(format!("{pod} has no handler")),
            }
        };
        std::future::ready(answer)
    }
}

/// A pass whose teller is `pods`: this pod's hub, and the other pods.
fn pass_over<'a>(
    pods: &'a Pods,
    flows: &'a Flows,
    counters: &'a SshAccessPasses,
    reader: &'a Reader,
) -> Pass<'a, Pods, Reader> {
    Pass {
        teller: pods,
        flows,
        counters,
        reader,
        enforced: true,
    }
}

/// What the database of every org in `orgs` answers, with no live policy:
/// each of their flows is refused.
fn refusing(orgs: &[Org]) -> Reader {
    let mut reader = Reader::default();
    for org in orgs {
        let theirs = org.reader(vec![]);
        reader.devices.extend(theirs.devices);
        reader.clients.extend(theirs.clients);
        reader.members.extend(theirs.members);
    }
    reader
}

/// The lines of `text` that carry `alert = rc_access_unreached`.
fn unreached_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| l.contains(ALERT_UNREACHED))
        .collect()
}

/// FR-163 — a refused flow's device that is not connected to this pod is
/// asked for on the pod its presence record names, after the pass's own
/// tells: one read of the records a pass, and one ask a device and a pass,
/// naming each refused flow the device is to be told, for the org whose
/// policies refused it. That pod's hub tells the device once per connection,
/// and this pod counts each end sent there and writes each flow's line once.
/// An exit and a device origin, each on a pod of its own, are asked for
/// alike, and a device connected here is told here.
#[tokio::test]
async fn a_device_on_another_pod_is_asked_for_there_once_a_pass_with_all_its_flows() {
    let (away, here) = (Org::new(), Org::new());
    let flows = Flows::default();
    let (sa, sh) = (ObjectId::new(), ObjectId::new());
    let refused = [(1, false), (2, false), (1, true)];
    for (flow_id, udp) in refused {
        flows.record(sa, away.device_session(), flow_id, udp, HOST, PORT);
    }
    flows.record(sh, here.client_session(), 1, false, HOST, PORT);
    let reader = refusing(&[away, here]);
    let counters = SshAccessPasses::default();
    let pods = Pods::default()
        .with_hub("pod-2")
        .with_hub("pod-3")
        .on(away.exit, "pod-2")
        .on(away.device, "pod-3");
    pods.here.connect(here.exit, true);
    pods.hub("pod-2").connect(away.exit, true);
    pods.hub("pod-3").connect(away.device, true);
    let pass = pass_over(&pods, &flows, &counters, &reader);

    let (sent, lines) = captured(Level::INFO, async {
        let first = pass
            .run(flows.rows(Scope::Held), Cause::MemberRemoved)
            .await;
        let again = pass.run(flows.rows(Scope::Held), Cause::Recheck).await;
        [first, again]
    })
    .await;

    assert_eq!(
        sent,
        [1 + 3 + 3, 0],
        "the exit here, and the exit and the origin there, each once a connection"
    );
    let theirs: HashSet<FlowKey> = refused
        .into_iter()
        .map(|(flow_id, udp)| FlowKey {
            session_id: sa,
            flow_id,
            udp,
        })
        .collect();
    let asked = pods.asked();
    assert_eq!(asked.len(), 4, "one ask a device and a pass: {asked:?}");
    for (pod, device) in [("pod-2", away.exit), ("pod-3", away.device)] {
        let asks: Vec<&FlowEndAsk> = asked
            .iter()
            .filter(|(p, _)| p == pod)
            .map(|(_, ask)| ask)
            .collect();
        assert_eq!(asks.len(), 2, "{pod} is asked once a pass: {asked:?}");
        for ask in asks {
            assert_eq!((ask.tenant, ask.device), (away.tenant, device));
            assert_eq!(ask.flows.len(), theirs.len(), "{ask:?}");
            assert_eq!(
                ask.flows.iter().copied().collect::<HashSet<_>>(),
                theirs,
                "each refused flow, in the one ask"
            );
        }
    }
    let read = vec![away.device.min(away.exit), away.device.max(away.exit)];
    assert_eq!(
        pods.reads(),
        [read.clone(), read],
        "one read a pass, of the devices not connected here"
    );
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 7);
    assert_eq!(counters.flows_unsent.load(Ordering::SeqCst), 0);
    assert_eq!(ended_lines(&lines).len(), 4, "a line a flow: {lines}");
    assert!(
        flows.holds(sa, 1, false) && flows.holds(sa, 1, true) && flows.holds(sh, 1, false),
        "the records stay until a close"
    );
}

/// FR-163 — a refused flow's device that is not connected to this pod, whose
/// presence record is missing, is not a record, or names this pod, is asked
/// for nowhere: its flow keeps its record, and the next pass after it
/// connects here tells it.
#[tokio::test]
async fn a_device_with_no_record_or_one_naming_this_pod_is_asked_for_nowhere() {
    let orgs = [Org::new(), Org::new(), Org::new()];
    let [none, garbled, here] = orgs;
    let flows = Flows::default();
    let sessions: Vec<ObjectId> = orgs
        .iter()
        .map(|org| {
            let sid = ObjectId::new();
            flows.record(sid, org.client_session(), 1, false, HOST, PORT);
            sid
        })
        .collect();
    let reader = refusing(&orgs);
    let mut pods = Pods::default().with_hub("pod-2").on(here.exit, THIS_POD);
    pods.records.insert(garbled.exit, "pod-2".to_string());
    pods.hub("pod-2").connect(none.exit, true);
    pods.hub("pod-2").connect(garbled.exit, true);
    let counters = SshAccessPasses::default();
    let pass = pass_over(&pods, &flows, &counters, &reader);

    let (sent, text) = captured(
        Level::DEBUG,
        pass.run(flows.rows(Scope::Held), Cause::Recheck),
    )
    .await;

    assert_eq!(sent, 0);
    assert!(pods.asked().is_empty(), "asked nowhere: {:?}", pods.asked());
    assert_eq!(pods.reads().len(), 1, "the records are read once");
    assert!(unreached_lines(&text).is_empty(), "{text}");
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 0);
    assert!(
        sessions.iter().all(|sid| flows.holds(*sid, 1, false)),
        "each flow keeps its record"
    );

    for org in orgs {
        pods.here.connect(org.exit, true);
    }
    assert_eq!(pass.run(flows.rows(Scope::Held), Cause::Recheck).await, 3);
    assert!(pods.asked().is_empty());
}

/// FR-163 — an ask that fails or times out is one WARN a pass for its pod,
/// with `alert = rc_access_unreached`, the asks it left and their flows, and
/// the pass asks that pod no more. Records that cannot be read are one WARN a
/// pass as well. The flows keep their records, and the next pass asks again:
/// once the pod answers, each device is told.
#[tokio::test]
async fn an_ask_that_fails_is_one_warn_a_pass_and_is_asked_again_at_the_next() {
    let (a, b) = (Org::new(), Org::new());
    let flows = Flows::default();
    let (sa, sb) = (ObjectId::new(), ObjectId::new());
    flows.record(sa, a.client_session(), 1, false, HOST, PORT);
    flows.record(sa, a.client_session(), 2, false, HOST, PORT);
    flows.record(sb, b.client_session(), 1, true, HOST, PORT);
    let reader = refusing(&[a, b]);
    let pods = Pods::default()
        .with_hub("pod-2")
        .on(a.exit, "pod-2")
        .on(b.exit, "pod-2");
    pods.hub("pod-2").connect(a.exit, true);
    pods.hub("pod-2").connect(b.exit, true);
    let counters = SshAccessPasses::default();
    let pass = pass_over(&pods, &flows, &counters, &reader);

    pods.silent("pod-2", true);
    let (sent, text) = captured(
        Level::WARN,
        pass.run(flows.rows(Scope::Held), Cause::Recheck),
    )
    .await;
    assert_eq!(sent, 0);
    let lines = unreached_lines(&text);
    assert_eq!(lines.len(), 1, "one WARN for the pod: {text}");
    assert!(
        lines[0].contains("pod-2") && lines[0].contains("asks=2") && lines[0].contains("flows=3"),
        "it names the pod, the asks it left and their flows: {text}"
    );
    assert_eq!(pods.asked().len(), 1, "the pass asks the pod no more");

    pods.silent("pod-2", false);
    pods.presence_fails.store(true, Ordering::SeqCst);
    let (sent, text) = captured(
        Level::WARN,
        pass.run(flows.rows(Scope::Held), Cause::Recheck),
    )
    .await;
    assert_eq!(sent, 0);
    let lines = unreached_lines(&text);
    assert_eq!(lines.len(), 1, "one WARN for the read: {text}");
    assert!(
        lines[0].contains("devices=2") && lines[0].contains("flows=3"),
        "{text}"
    );
    assert_eq!(
        pods.asked().len(),
        1,
        "nothing is asked without the records"
    );
    assert!(
        flows.holds(sa, 1, false) && flows.holds(sa, 2, false) && flows.holds(sb, 1, true),
        "the flows keep their records"
    );

    pods.presence_fails.store(false, Ordering::SeqCst);
    let (sent, text) = captured(
        Level::WARN,
        pass.run(flows.rows(Scope::Held), Cause::Recheck),
    )
    .await;
    assert_eq!(sent, 3, "the next pass asks again, and each device is told");
    assert!(unreached_lines(&text).is_empty(), "{text}");
    assert_eq!(pods.asked().len(), 3);
    assert_eq!(counters.flows_told.load(Ordering::SeqCst), 3);
}

/// FR-163 — the asked pod decides nothing: its answer tells the device each
/// flow the ask names, through its hub and for the org the ask names, once
/// per connection, and says what each tell did, in order. It reads nothing.
/// The hub sends nothing to a connection without the word, and a device not
/// connected there is answered as away. With `rc.device_access_ends` off
/// there nothing is told, and a body that is not an ask, or names more than
/// [`MAX_FLOWS_PER_ASK`] flows, is refused.
#[test]
fn the_asked_pod_tells_through_its_hub_and_decides_nothing() {
    let (tenant, sid) = (ObjectId::new(), ObjectId::new());
    let (device, quiet, gone) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
    let key = |flow_id, udp| FlowKey {
        session_id: sid,
        flow_id,
        udp,
    };
    let flows = vec![key(1, false), key(1, true)];
    let ask = |device| FlowEndAsk {
        tenant,
        device,
        flows: flows.clone(),
    };
    let hub = Teller::default();
    hub.connect(device, true);
    hub.connect(quiet, false);
    let told = |ends: bool, device| {
        let answer = answer_ask(&hub, ends, &ask(device).body()).expect("an ask is answered");
        Told::read_answer(&answer, flows.len()).expect("an answer names each flow")
    };

    assert_eq!(told(true, device), [Told::Sent; 2]);
    assert_eq!(told(true, device), [Told::Already; 2], "once a connection");
    assert_eq!(told(true, quiet), [Told::NoVerb; 2]);
    assert_eq!(told(true, gone), [Told::Away; 2]);
    let each = |device| flows.iter().map(move |flow| (device, tenant, *flow));
    let asked: Vec<_> = each(device)
        .chain(each(device))
        .chain(each(quiet))
        .chain(each(gone))
        .collect();
    assert_eq!(hub.asked(), asked, "each flow, for the org the ask names");

    assert_eq!(told(false, device), [Told::Off; 2]);
    let too_many = FlowEndAsk {
        flows: (0..=MAX_FLOWS_PER_ASK as u32)
            .map(|flow_id| key(flow_id, false))
            .collect(),
        ..ask(device)
    };
    for body in [
        json!({}),
        json!({ "tenant_id": "not an id", "agent_id": device.to_hex(), "flows": [] }),
        json!({
            "tenant_id": tenant.to_hex(),
            "agent_id": device.to_hex(),
            "flows": [{ "flow_id": 1 }],
        }),
        too_many.body(),
    ] {
        assert!(answer_ask(&hub, true, &body).is_err(), "refused: {body}");
    }
    assert_eq!(hub.asked(), asked, "nothing more is told");

    assert_eq!(FlowEndAsk::parse(&ask(device).body()), Ok(ask(device)));
    for answer in [
        json!({}),
        json!({ "told": ["sent"] }),
        json!({ "told": ["sent", "maybe"] }),
    ] {
        assert!(
            Told::read_answer(&answer, flows.len()).is_err(),
            "no answer: {answer}"
        );
    }
}

/// A resumed session's report is taken only from its exit, of its org, for
/// a session kept live on this pod, and is recorded under the kept session's
/// own origin, owner and org.
#[test]
fn a_report_is_taken_only_from_a_kept_sessions_exit() {
    let org = Org::new();
    assert_eq!(
        report_session(Some(org.kept(true)), org.exit, org.tenant),
        Some(org.device_session())
    );
    for (kept, device, tenant, what) in [
        (None, org.exit, org.tenant, "no session kept here"),
        (Some(org.kept(false)), org.exit, org.tenant, "not live yet"),
        (Some(org.kept(true)), org.device, org.tenant, "its opener"),
        (
            Some(org.kept(true)),
            ObjectId::new(),
            org.tenant,
            "another device",
        ),
        (
            Some(org.kept(true)),
            org.exit,
            ObjectId::new(),
            "another org",
        ),
    ] {
        assert_eq!(report_session(kept, device, tenant), None, "{what}");
    }
}

/// A report's TCP and UDP flows are recorded, at most a session's bound of
/// them; a flow of another protocol is not.
#[test]
fn a_report_records_at_most_a_sessions_bound_of_tcp_and_udp_flows() {
    let s = Org::new().device_session();
    let flows = Flows::default();
    let flow = |flow_id, proto| TunnelFlowReport {
        flow_id,
        proto,
        dst_host: HOST.into(),
        dst_port: PORT,
    };

    let sid = ObjectId::new();
    let report = [
        flow(1, ProtocolKind::Tcp),
        flow(1, ProtocolKind::Udp),
        flow(2, ProtocolKind::Any),
    ];
    assert_eq!(
        record_report(&flows, sid, s, &report),
        Report::Recorded {
            recorded: 2,
            overlong: 0
        }
    );
    assert!(flows.holds(sid, 1, false) && flows.holds(sid, 1, true));
    assert!(!flows.holds(sid, 2, false) && !flows.holds(sid, 2, true));

    let big = ObjectId::new();
    let past = MAX_FLOWS_PER_SESSION as u32 + 10;
    let report: Vec<_> = (1..=past).map(|id| flow(id, ProtocolKind::Tcp)).collect();
    assert_eq!(
        record_report(&flows, big, s, &report),
        Report::Recorded {
            recorded: MAX_FLOWS_PER_SESSION,
            overlong: 0
        }
    );
    assert!(!flows.holds(big, past, false));
}

/// A reported flow is decided at the passes as a flow the gate admitted is:
/// the report admits nothing, and one the gate refuses is sent to its exit
/// and its opener.
#[tokio::test]
async fn a_reported_flow_is_decided_by_the_gate() {
    let org = Org::new();
    let flows = Flows::default();
    let sid = ObjectId::new();
    let session =
        report_session(Some(org.kept(true)), org.exit, org.tenant).expect("the kept exit's report");
    let report = [TunnelFlowReport {
        flow_id: 4,
        proto: ProtocolKind::Tcp,
        dst_host: HOST.into(),
        dst_port: PORT,
    }];
    assert_eq!(
        record_report(&flows, sid, session, &report),
        Report::Recorded {
            recorded: 1,
            overlong: 0
        }
    );
    let (teller, counters) = (Teller::default(), SshAccessPasses::default());
    teller.connect(org.exit, true);
    teller.connect(org.device, true);

    let admits = org.reader(vec![names_owner(org)]);
    let sent = pass(&teller, &flows, &counters, &admits)
        .run(flows.rows(Scope::Org(org.tenant)), Cause::Recheck)
        .await;
    assert_eq!(sent, 0);
    assert!(teller.asked().is_empty());

    let refuses = org.reader(vec![]);
    let sent = pass(&teller, &flows, &counters, &refuses)
        .run(flows.rows(Scope::Org(org.tenant)), Cause::Recheck)
        .await;
    assert_eq!(sent, 2);
}

/// The forward gate's reads of a subject, answered by a [`Reader`]: the gate
/// reads through the shared handle what a pass reads on the primary, and a
/// read that fails fails with the DAO's error.
struct GateLike<'a>(&'a Reader);

impl crate::tunnel::SubjectReader for GateLike<'_> {
    type Error = DaoError;

    fn roles(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<ObjectId>>> + Send {
        FlowReader::roles(self.0, tenant, user)
    }

    fn is_member(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<bool>> + Send {
        FlowReader::is_member(self.0, tenant, user)
    }
}

/// A subject as the gate matches it: the person, the roles, the principal.
type Built = (Option<ObjectId>, Vec<ObjectId>, Principal);

/// What one side built for a flow, `Err` when it built nothing, and the reads
/// it made, in order.
type Side = (Result<Built, ()>, Vec<&'static str>);

/// A policy of `org` naming a subject of `kind`'s variant, and a session of
/// `org` that the subject can match. Every variant has an arm and a cell of
/// its own below.
fn naming(org: Org, kind: &PolicySubject) -> (FlowSession, TunnelPolicy) {
    match kind {
        PolicySubject::UserId { .. } => (org.device_session(), names_owner(org)),
        PolicySubject::RoleId { role_id } => (org.device_session(), names_role(org, *role_id)),
        PolicySubject::TunnelClientId { .. } => (
            org.client_session(),
            policy(
                org,
                vec![PolicySubject::TunnelClientId {
                    tunnel_client_id: org.client,
                }],
            ),
        ),
        PolicySubject::AgentId { .. } => (org.device_session(), names_device(org)),
        PolicySubject::AllUsers => (org.device_session(), all_users(org)),
    }
}

/// What the forward gate ([`crate::tunnel::forward_subject`]) and a pass
/// ([`subject`]) build for `org`'s flow under a policy naming `kind`, each
/// from its own reader, in each case: the owner a member holding the role, not
/// a member, holding no role, and each of the two reads failing. The two
/// sides are asserted equal; the gate's side is returned, one a case.
async fn built_alike(org: Org, kind: PolicySubject) -> Vec<Side> {
    let role = match kind {
        PolicySubject::RoleId { role_id } => role_id,
        _ => ObjectId::new(),
    };
    let (session, policy) = naming(org, &kind);
    let policies = std::slice::from_ref(&policy);
    let mut gates = Vec::new();
    for (case, member, roles, failing) in [
        ("a member holding the role", true, vec![role], None),
        ("not a member", false, vec![role], None),
        ("holding no role", true, vec![], None),
        ("the roles unread", true, vec![role], Some("roles")),
        ("the membership unread", true, vec![role], Some("member")),
    ] {
        let answers = || {
            let reader = Reader {
                roles: roles.clone(),
                members: if member {
                    HashSet::from([(org.tenant, org.owner)])
                } else {
                    HashSet::new()
                },
                ..Reader::default()
            };
            match failing {
                Some(read) => reader.failing(read),
                None => reader,
            }
        };
        let built = |s: &ResolvedSubject| (s.user_id, s.role_ids.clone(), s.principal);
        let asked = |r: &Reader| r.asked.lock().unwrap().clone();

        let gate_reader = answers();
        let gate = crate::tunnel::forward_subject(
            &mut GateLike(&gate_reader),
            policies,
            session.policy_tenant,
            session.owner,
            session.principal,
        )
        .await;
        let gate: Side = (gate.as_ref().map(built).map_err(drop), asked(&gate_reader));

        let pass_reader = answers();
        let pass = subject(&mut Reads::default(), &pass_reader, policies, &session).await;
        let pass: Side = (
            pass.as_ref().map(|(s, _)| built(s)).map_err(drop),
            asked(&pass_reader),
        );

        assert_eq!(
            gate, pass,
            "{kind:?}, {case}: the gate's side, then the pass's"
        );
        gates.push(gate);
    }
    gates
}

/// FR-163 — a `UserId` subject: the gate and a pass build the same subject
/// from the same reads, the membership read when a policy names the owner.
#[tokio::test]
async fn the_gate_and_a_pass_build_a_user_subject_alike() {
    let org = Org::new();
    let p = Principal::Agent(org.device);
    let member = (Ok((Some(org.owner), vec![], p)), vec!["member"]);
    assert_eq!(
        built_alike(org, PolicySubject::UserId { user_id: org.owner }).await,
        vec![
            member.clone(),
            (Ok((None, vec![], p)), vec!["member"]),
            member.clone(),
            member,
            (Err(()), vec!["member"]),
        ]
    );
}

/// FR-163 — a `RoleId` subject: the gate and a pass build the same subject
/// from the same reads, the roles read when a policy names a role.
#[tokio::test]
async fn the_gate_and_a_pass_build_a_role_subject_alike() {
    let org = Org::new();
    let role = ObjectId::new();
    let p = Principal::Agent(org.device);
    let holds = (Ok((Some(org.owner), vec![role], p)), vec!["roles"]);
    let none = (Ok((Some(org.owner), vec![], p)), vec!["roles"]);
    assert_eq!(
        built_alike(org, PolicySubject::RoleId { role_id: role }).await,
        vec![holds.clone(), holds.clone(), none.clone(), none, holds]
    );
}

/// FR-163 — a `TunnelClientId` subject: the gate and a pass build the same
/// subject from the same reads, and read neither the roles nor the
/// membership.
#[tokio::test]
async fn the_gate_and_a_pass_build_a_tunnel_client_subject_alike() {
    let org = Org::new();
    let p = Principal::TunnelClient(org.client);
    let alike = (Ok((Some(org.owner), vec![], p)), vec![]);
    assert_eq!(
        built_alike(
            org,
            PolicySubject::TunnelClientId {
                tunnel_client_id: org.client
            }
        )
        .await,
        vec![alike; 5]
    );
}

/// FR-163 — an `AgentId` subject: the gate and a pass build the same subject
/// from the same reads, and read neither the roles nor the membership.
#[tokio::test]
async fn the_gate_and_a_pass_build_a_device_subject_alike() {
    let org = Org::new();
    let p = Principal::Agent(org.device);
    let alike = (Ok((Some(org.owner), vec![], p)), vec![]);
    assert_eq!(
        built_alike(
            org,
            PolicySubject::AgentId {
                agent_id: org.device
            }
        )
        .await,
        vec![alike; 5]
    );
}

/// FR-163 — an `AllUsers` subject: the gate and a pass build the same subject
/// from the same reads, and read neither the roles nor the membership.
#[tokio::test]
async fn the_gate_and_a_pass_build_an_all_users_subject_alike() {
    let org = Org::new();
    let p = Principal::Agent(org.device);
    let alike = (Ok((Some(org.owner), vec![], p)), vec![]);
    assert_eq!(
        built_alike(org, PolicySubject::AllUsers).await,
        vec![alike; 5]
    );
}

/// FR-163 — a read that fails is one WARN in a pass, whatever the number of
/// flows it leaves undecided, and the WARN names the read and that number:
/// two orgs whose policies cannot be read, one with five flows and one with
/// three, are two lines.
#[tokio::test]
async fn a_failed_read_is_one_warn_a_pass_with_the_flows_it_left_undecided() {
    let (a, b) = (Org::new(), Org::new());
    let flows = Flows::default();
    for (org, n) in [(a, 5u32), (b, 3)] {
        let sid = ObjectId::new();
        for flow_id in 1..=n {
            flows.record(sid, org.device_session(), flow_id, false, HOST, PORT);
        }
    }
    let reader = Reader {
        devices: vec![
            device(a.device, a.tenant, "online"),
            device(a.exit, a.tenant, "online"),
            device(b.device, b.tenant, "online"),
            device(b.exit, b.tenant, "online"),
        ],
        ..Reader::default()
    }
    .failing("policies");
    let (teller, counters) = (Teller::default(), SshAccessPasses::default());
    let pass = pass(&teller, &flows, &counters, &reader);
    let run = pass.run(flows.rows(Scope::Held), Cause::Recheck);
    let (sent, text) = captured(Level::WARN, run).await;
    assert_eq!(sent, 0);
    assert!(teller.asked().is_empty(), "nothing is ended");
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("rc access")).collect();
    assert_eq!(lines.len(), 2, "one line a failed read: {text}");
    for (org, n) in [(a, 5), (b, 3)] {
        let of = org.tenant.to_hex();
        let flows = format!("flows={n}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("policies") && l.contains(&of) && l.contains(&flows)),
            "the read of {of}'s policies, with its {n} flows: {text}"
        );
    }
}

/// FR-163 — a pass names at most its bound of failed reads, a line each, as
/// an SSH pass bounds its lines, and past it one line counts the rest and the
/// flows they left undecided.
#[test]
fn a_passs_lines_of_failed_reads_are_bounded() {
    assert_eq!(MAX_UNREAD_LINES, crate::access::MAX_PAIRS_PER_PASS as usize);
    let mut unreads = Unreads::default();
    for flows in 1..=5 {
        let of = ReadOf::Policies(ObjectId::new());
        for _ in 0..flows {
            unreads.count(Unread {
                of,
                why: "the org's policies could not be read: down".into(),
            });
        }
    }
    let ((), text) = capture(Level::WARN, || unreads.say(Cause::Recheck, 2));
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("rc access")).collect();
    assert_eq!(
        lines.len(),
        3,
        "two named and one that counts the rest: {text}"
    );
    assert!(
        lines[0].contains("flows=1") && lines[1].contains("flows=2"),
        "{text}"
    );
    assert!(
        lines[2].contains("reads=3") && lines[2].contains("flows=12"),
        "{text}"
    );
}

/// FR-163 — the gate and a pass decide a destination host alike, by one rule
/// ([`check_forward_request`]): a host longer than [`MAX_HOST_BYTES`] is
/// refused by the gate and ends in a pass, for TCP and for UDP, with the same
/// reason, even under a policy that names that very host; a host of exactly
/// the bound is admitted by both, as before.
#[tokio::test]
async fn the_gate_and_a_pass_refuse_a_host_longer_than_the_bound_alike() {
    let org = Org::new();
    let session = org.device_session();
    let exit = device(org.exit, org.tenant, "online");
    for udp in [false, true] {
        let proto = if udp {
            ProtocolKind::Udp
        } else {
            ProtocolKind::Tcp
        };
        for len in [MAX_HOST_BYTES, MAX_HOST_BYTES + 1] {
            let dst = host(len);
            let mut grant = all_users(org);
            grant.allowlist[0].host_pattern = HostPattern::Exact(dst.clone());
            let policies = std::slice::from_ref(&grant);
            let reader = org.reader(policies.to_vec());

            // The gate: the subject its own builder makes, then its decision,
            // each as `handle_forward_request` asks it.
            let subject = crate::tunnel::forward_subject(
                &mut GateLike(&reader),
                policies,
                session.policy_tenant,
                session.owner,
                session.principal,
            )
            .await
            .expect("the gate's subject");
            let gate = check_forward_request(
                session.origin_tenant,
                &exit,
                policies,
                &subject,
                &dst,
                PORT,
                proto,
            );

            // A pass, on the flow as the table would hold it.
            let flow = FlowRow {
                dst_host: dst.clone(),
                ..row(session, 1, udp)
            };
            let pass = decide_one(&flow, &reader, true).await;

            if len <= MAX_HOST_BYTES {
                assert!(
                    gate.is_allow(),
                    "{proto:?}, {len} bytes: the gate admits a host of the bound, as before: {gate:?}"
                );
                assert_eq!(
                    pass,
                    FlowDecision::Keep,
                    "{proto:?}, {len} bytes: a pass keeps it, as before"
                );
            } else {
                let why = format!("destination host longer than {MAX_HOST_BYTES} bytes");
                assert_eq!(
                    gate,
                    GateResult::Reject {
                        kind: tunnel_core::policy::RejectKind::AclDenied,
                        reason: why.clone(),
                    },
                    "{proto:?}, {len} bytes: the gate"
                );
                assert_eq!(
                    pass,
                    FlowDecision::End(why),
                    "{proto:?}, {len} bytes: a pass"
                );
            }
        }
    }
}
