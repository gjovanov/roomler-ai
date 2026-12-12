// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a tunnel forward's live flows end when the forward gate would
//! not admit them, on every pod (`docs/fr/FR-163-access-ends-with-membership.md`).
//! The rule is the gate's: a flow lives while the gate admits it.
//!
//! * **The table** ([`Flows`]): every flow this pod's forward gate admitted
//!   and relayed to its exit, by session, flow id and protocol, with what the
//!   gate decided it on: the origin, the exit, the org whose policies decide it
//!   and the destination. A flow leaves it when its exit refuses it, when
//!   either side closes it, and when its session ends on this pod; this pod's
//!   re-check also drops the flows of a session it holds no part of. At most
//!   [`MAX_FLOWS_PER_SESSION`] flows of one session and [`MAX_FLOWS_PER_POD`]
//!   in all: past either bound a flow is admitted as the gate decided and not
//!   recorded, with a WARN, and no pass ends it. The gate refuses a host longer
//!   than [`MAX_HOST_BYTES`], so a flow it admits fits the table's host bound.
//! * **The decision** ([`decide`]): each flow again through the forward gate,
//!   on durable state read from the database: the origin's row and the
//!   exit's, the org's live policies, the owner's membership and roles, the
//!   subject the gate's own builder makes of them
//!   ([`crate::tunnel::forward_subject`]), and the subject match
//!   ([`check_forward_request`]). Never on the server's end
//!   of a connection, a socket's presence, a kept session's hold or resume
//!   window, or a rate limit. Every read goes to the primary, each is made once
//!   per pass, and a read that fails decides nothing for the flows that need
//!   it: they go on until the next pass. A failed read is one WARN in a pass,
//!   naming the read and the number of flows it left undecided, at most
//!   [`MAX_UNREAD_LINES`] a pass, then one WARN that counts the rest.
//! * **The end** ([`end_flow`]): a flow the gate refuses is named in
//!   `rc:tunnel.tcp.end` / `rc:tunnel.udp.end` to its exit, and to its device
//!   origin, each advertising `tunnel-flow-end`, once per connection
//!   ([`Hub::tell_flow_end`]), on whichever pod holds its socket: this one, or
//!   the one its presence record names, asked after the pass ([`other_pods`]).
//!   The record stays until a close or the session's end takes it out. The
//!   first time a flow is told, this pod writes one INFO line, `rc access ended`.
//! * **A resumed session** ([`take_report`]): a kept session resumed on this
//!   pod may have flows this pod never admitted. After `rc:tunnel.resumed`,
//!   its exit's `rc:tunnel.flows` names them, and they are recorded for the
//!   passes to decide. The report only ever leads to an end: it admits
//!   nothing, it is taken only from the session's exit for a session kept on
//!   this pod, and at most [`MAX_FLOWS_PER_SESSION`] of it is read.
//! * **When**: in network's SSH passes ([`crate::access`]), with the same
//!   scope: a removal from the org, a change of roles or rights, another pod's
//!   ask, and every `rc.access_recheck_secs`. `rc.device_access_ends` is the
//!   kill switch: off, nothing is recorded and nothing ends. Who a new forward
//!   admits does not depend on it.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bson::oid::ObjectId;
use dashmap::DashMap;
use roomler_ai_mod_fleet::access::{Cause, Ended, ended};
use roomler_ai_mod_fleet::hub::{FlowKey, FlowTold, Hub};
use roomler_ai_remote_control::error::{Error as RcError, Result as RcResult};
use roomler_ai_remote_control::models::{Agent, TunnelClient};
use roomler_ai_remote_control::signaling::TunnelFlowReport;
use roomler_ai_services::dao::base::{DaoError, DaoResult};
use tracing::{debug, warn};
use tunnel_core::policy::{
    GateResult, Principal, ProtocolKind, ResolvedSubject, TunnelPolicy, check_forward_request,
};

use crate::NetworkState;
use crate::access::{Scope, SshAccessPasses};
use crate::tunnel::SubjectReader;
use crate::tunnel_admission::{self, NotAdmitted};

/// The most flows of one session this pod records, and the most of one
/// session's report it reads: the bound an exit's report has
/// (`tunnel_core::live_flows`).
pub use tunnel_core::live_flows::MAX_FLOWS_PER_SESSION;

/// The most flows this pod records in all. A record holds its destination's
/// host, at most [`MAX_HOST_BYTES`], and is less than 1 KiB in all with its
/// share of its session's entry, so a full table holds less than 256 MiB.
pub const MAX_FLOWS_PER_POD: usize = 262_144;

/// The longest destination host this pod records, in bytes: the forward
/// gate's own bound, past which it refuses a forward. A report's row that
/// names a longer host is dropped. A host is never shortened: a pass decides
/// a flow on the host it carries, or not at all.
pub use tunnel_core::policy::MAX_HOST_BYTES;

/// What the forward gate decided a session's flows on: who asked, the exit,
/// and the org whose policies decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowSession {
    /// The tunnel client, or the device, that asked for the flows.
    pub principal: Principal,
    /// The origin's own org.
    pub origin_tenant: ObjectId,
    /// The origin's owner: whose membership and roles the gate reads.
    pub owner: ObjectId,
    /// The token generation a tunnel client's socket was admitted at; 0 for
    /// a device.
    pub admitted_gen: u32,
    /// The device that dials the flows.
    pub exit: ObjectId,
    /// The org whose policies decide the flows: the exit's.
    pub policy_tenant: ObjectId,
}

/// One recorded flow's destination, and whether this pod wrote its line.
#[derive(Debug, Clone)]
struct Dst {
    host: String,
    port: u16,
    logged: bool,
}

/// One session's flows on this pod.
#[derive(Debug, Clone)]
struct SessionFlows {
    session: FlowSession,
    /// By flow id and protocol (`true` for UDP).
    flows: HashMap<(u32, bool), Dst>,
    /// The session's bound was reached and said.
    warned: bool,
}

#[derive(Default)]
struct Table {
    sessions: HashMap<ObjectId, SessionFlows>,
    total: usize,
}

/// What [`Flows::record`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The flow is in the table.
    Recorded,
    /// The session holds [`MAX_FLOWS_PER_SESSION`] flows: not recorded.
    SessionFull,
    /// The pod holds [`MAX_FLOWS_PER_POD`] flows: not recorded.
    PodFull,
    /// The host is longer than [`MAX_HOST_BYTES`]: not recorded.
    HostTooLong,
}

/// One flow as a pass decides it.
#[derive(Debug, Clone)]
pub(crate) struct FlowRow {
    pub session_id: ObjectId,
    pub session: FlowSession,
    pub flow_id: u32,
    pub udp: bool,
    pub dst_host: String,
    pub dst_port: u16,
}

impl FlowRow {
    fn key(&self) -> FlowKey {
        FlowKey {
            session_id: self.session_id,
            flow_id: self.flow_id,
            udp: self.udp,
        }
    }

    fn proto(&self) -> ProtocolKind {
        if self.udp {
            ProtocolKind::Udp
        } else {
            ProtocolKind::Tcp
        }
    }
}

/// FR-163 P2 — the flows this pod's forward gate admitted, and those a
/// resumed session's exit reported ([`take_report`]).
pub struct Flows {
    table: Mutex<Table>,
    per_session: usize,
    per_pod: usize,
    /// When a host past [`MAX_HOST_BYTES`] was last said (ms), so it is said
    /// at most once a minute.
    long_host_said_ms: AtomicI64,
}

impl Default for Flows {
    fn default() -> Self {
        Self::bounded(MAX_FLOWS_PER_SESSION, MAX_FLOWS_PER_POD)
    }
}

/// When the pod's bound was last said (ms), so it is said at most once a
/// minute.
static POD_FULL_SAID_MS: AtomicI64 = AtomicI64::new(0);

impl Flows {
    fn bounded(per_session: usize, per_pod: usize) -> Self {
        Self {
            table: Mutex::default(),
            per_session,
            per_pod,
            long_host_said_ms: AtomicI64::new(0),
        }
    }

    /// Never held across an await.
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record one flow the gate admitted. A flow already recorded stays as
    /// it is; the session's origin, exit and org are the latest given. A host
    /// longer than [`MAX_HOST_BYTES`] is not recorded, and nothing of it is
    /// kept.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        session_id: ObjectId,
        session: FlowSession,
        flow_id: u32,
        udp: bool,
        dst_host: &str,
        dst_port: u16,
    ) -> Recorded {
        if dst_host.len() > MAX_HOST_BYTES {
            self.host_too_long(session_id, 1);
            return Recorded::HostTooLong;
        }
        let mut table = self.table();
        let Table { sessions, total } = &mut *table;
        let full = *total >= self.per_pod;
        let flows = match sessions.entry(session_id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(_) if full => return self.pod_full(session_id),
            Entry::Vacant(e) => e.insert(SessionFlows {
                session,
                flows: HashMap::new(),
                warned: false,
            }),
        };
        flows.session = session;
        if flows.flows.contains_key(&(flow_id, udp)) {
            return Recorded::Recorded;
        }
        if flows.flows.len() >= self.per_session {
            if !flows.warned {
                flows.warned = true;
                warn!(session = %session_id, bound = self.per_session,
                    "rc access: a tunnel session reached its bound of recorded flows; its further flows are not ended by an access change");
            }
            return Recorded::SessionFull;
        }
        if full {
            return self.pod_full(session_id);
        }
        flows.flows.insert(
            (flow_id, udp),
            Dst {
                host: dst_host.to_string(),
                port: dst_port,
                logged: false,
            },
        );
        *total += 1;
        Recorded::Recorded
    }

    /// The pod's bound, said at most once a minute. Takes no lock.
    fn pod_full(&self, session_id: ObjectId) -> Recorded {
        let now = bson::DateTime::now().timestamp_millis();
        let last = POD_FULL_SAID_MS.load(Ordering::Relaxed);
        if now - last >= 60_000
            && POD_FULL_SAID_MS
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            warn!(session = %session_id, bound = self.per_pod,
                "rc access: this pod reached its bound of recorded tunnel flows; flows past it are not ended by an access change");
        }
        Recorded::PodFull
    }

    /// `flows` flows of a session named a host longer than
    /// [`MAX_HOST_BYTES`], said at most once a minute. Takes no lock.
    fn host_too_long(&self, session_id: ObjectId, flows: usize) {
        let now = bson::DateTime::now().timestamp_millis();
        let last = self.long_host_said_ms.load(Ordering::Relaxed);
        if now - last >= 60_000
            && self
                .long_host_said_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            warn!(session = %session_id, flows, bound = MAX_HOST_BYTES,
                "rc access: a tunnel flow names a host longer than its bound; it is not recorded and an access change does not end it");
        }
    }

    /// One flow closed, or refused by its exit: out of the table. `true`
    /// when it was there.
    pub fn remove(&self, session_id: ObjectId, flow_id: u32, udp: bool) -> bool {
        let mut table = self.table();
        let Table { sessions, total } = &mut *table;
        let Some(flows) = sessions.get_mut(&session_id) else {
            return false;
        };
        let removed = flows.flows.remove(&(flow_id, udp)).is_some();
        if removed {
            *total -= 1;
        }
        if flows.flows.is_empty() {
            sessions.remove(&session_id);
        }
        removed
    }

    /// A session ended on this pod: its flows out of the table. Returns how
    /// many there were.
    pub fn end_session(&self, session_id: ObjectId) -> usize {
        let mut table = self.table();
        let Some(flows) = table.sessions.remove(&session_id) else {
            return 0;
        };
        table.total -= flows.flows.len();
        flows.flows.len()
    }

    /// The flows in `scope`, collected under the lock and returned owned.
    pub(crate) fn rows(&self, scope: Scope) -> Vec<FlowRow> {
        self.rows_where(|_, s| match scope {
            Scope::Person(tenant, user) => s.policy_tenant == tenant && s.owner == user,
            Scope::Org(tenant) => s.policy_tenant == tenant,
            Scope::Held => true,
        })
    }

    fn rows_where(&self, keep: impl Fn(ObjectId, &FlowSession) -> bool) -> Vec<FlowRow> {
        let table = self.table();
        let mut rows = Vec::new();
        for (session_id, s) in &table.sessions {
            if !keep(*session_id, &s.session) {
                continue;
            }
            for ((flow_id, udp), dst) in &s.flows {
                rows.push(FlowRow {
                    session_id: *session_id,
                    session: s.session,
                    flow_id: *flow_id,
                    udp: *udp,
                    dst_host: dst.host.clone(),
                    dst_port: dst.port,
                });
            }
        }
        rows
    }

    /// Whether this is the first time this pod tells `flow` while it is
    /// recorded: `true` once, then `false`.
    fn first_told(&self, flow: FlowKey) -> bool {
        let mut table = self.table();
        let Some(dst) = table
            .sessions
            .get_mut(&flow.session_id)
            .and_then(|s| s.flows.get_mut(&(flow.flow_id, flow.udp)))
        else {
            return false;
        };
        !std::mem::replace(&mut dst.logged, true)
    }

    /// Drop the flows of every session `holds` says this pod holds no part
    /// of. Returns how many flows went.
    fn sweep(&self, holds: impl Fn(ObjectId, &FlowSession) -> bool) -> usize {
        let mut table = self.table();
        let Table { sessions, total } = &mut *table;
        let mut gone = 0;
        sessions.retain(|session_id, s| {
            let keep = holds(*session_id, &s.session);
            if !keep {
                gone += s.flows.len();
            }
            keep
        });
        *total -= gone;
        gone
    }

    /// How many flows the table holds.
    pub fn len(&self) -> usize {
        self.table().total
    }

    /// Whether the table holds no flow.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `flow` is recorded.
    pub fn holds(&self, session_id: ObjectId, flow_id: u32, udp: bool) -> bool {
        self.table()
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.flows.contains_key(&(flow_id, udp)))
    }
}

/// What the forward gate answers for a flow, read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowDecision {
    /// Admitted: the flow goes on.
    Keep,
    /// Refused: the line's `why`.
    End(String),
    /// A read the decision needs failed: nothing is decided, and the flow
    /// goes on until the next pass.
    Unknown(Unread),
}

/// A read a pass makes, by kind and by what it reads: what a failed read's
/// WARN names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadOf {
    /// The devices the pass's flows name, exits and device origins, in one
    /// read.
    Devices,
    /// A tunnel client's row.
    TunnelClient(ObjectId),
    /// An org's live policies.
    Policies(ObjectId),
    /// The live roles a person holds in an org: the org, then the person.
    Roles(ObjectId, ObjectId),
    /// Whether a person is a member of an org: the org, then the person.
    Membership(ObjectId, ObjectId),
}

impl ReadOf {
    /// The read's kind, as its WARN names it.
    pub fn kind(self) -> &'static str {
        match self {
            Self::Devices => "devices",
            Self::TunnelClient(_) => "tunnel_client",
            Self::Policies(_) => "policies",
            Self::Roles(..) => "roles",
            Self::Membership(..) => "membership",
        }
    }
}

impl std::fmt::Display for ReadOf {
    /// What the read is of: the tunnel client, the org, or the org and the
    /// person.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Devices => f.write_str("the flows' devices"),
            Self::TunnelClient(id) | Self::Policies(id) => write!(f, "{id}"),
            Self::Roles(tenant, user) | Self::Membership(tenant, user) => {
                write!(f, "{tenant}/{user}")
            }
        }
    }
}

/// A read a pass needed that failed: what it reads, and why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub of: ReadOf,
    pub why: String,
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// The most failed reads one pass names, each in a WARN of its own, as an
/// SSH pass decides at most [`crate::access::MAX_PAIRS_PER_PASS`] people and
/// devices, each with one line at most. Past it, one WARN counts the rest.
pub const MAX_UNREAD_LINES: usize = crate::access::MAX_PAIRS_PER_PASS as usize;

/// The reads a pass needed that failed, each with the number of flows it
/// left undecided, in the order the pass met them.
#[derive(Default)]
struct Unreads {
    reads: Vec<(Unread, usize)>,
    at: HashMap<ReadOf, usize>,
}

impl Unreads {
    /// A flow `unread` left undecided.
    fn count(&mut self, unread: Unread) {
        match self.at.entry(unread.of) {
            Entry::Occupied(at) => self.reads[*at.get()].1 += 1,
            Entry::Vacant(at) => {
                at.insert(self.reads.len());
                self.reads.push((unread, 1));
            }
        }
    }

    /// One WARN for each failed read, with the number of flows it left
    /// undecided, for the first `bound` of them; past it, one WARN that
    /// counts the rest and their flows.
    fn say(&self, cause: Cause, bound: usize) {
        for (unread, flows) in self.reads.iter().take(bound) {
            warn!(
                read = unread.of.kind(), of = %unread.of, flows = *flows,
                cause = cause.as_str(), why = %unread.why,
                "rc access: a read the flows' decisions need failed; the flows it left undecided go on until the next re-check"
            );
        }
        if let Some(rest) = self.reads.get(bound..).filter(|rest| !rest.is_empty()) {
            warn!(
                bound,
                reads = rest.len(),
                flows = rest.iter().map(|(_, n)| n).sum::<usize>(),
                cause = cause.as_str(),
                "rc access: more reads the flows' decisions need failed than a pass names; the flows they left undecided go on until the next re-check"
            );
        }
    }
}

/// What a pass reads. In production every read goes to the primary
/// ([`Primary`]); the unit cells hand the pass any answer and count its
/// reads.
pub(crate) trait FlowReader: Sync {
    /// Devices by id, a tombstone included, as the gate reads a forward's
    /// exit and device origin.
    fn devices(&self, ids: &[ObjectId]) -> impl Future<Output = DaoResult<Vec<Agent>>> + Send;
    /// A tunnel client's row in its org, a tombstone included.
    fn tunnel_client(
        &self,
        tenant: ObjectId,
        id: ObjectId,
    ) -> impl Future<Output = DaoResult<TunnelClient>> + Send;
    /// An org's live tunnel policies.
    fn policies(
        &self,
        tenant: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<TunnelPolicy>>> + Send;
    /// The live roles a person holds in an org.
    fn roles(
        &self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<ObjectId>>> + Send;
    /// Whether a person is a member of an org.
    fn is_member(
        &self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<bool>> + Send;
}

/// The reads of a pass, each on the primary whatever the connection string
/// prefers.
pub(crate) struct Primary<'a>(pub &'a NetworkState);

impl FlowReader for Primary<'_> {
    fn devices(&self, ids: &[ObjectId]) -> impl Future<Output = DaoResult<Vec<Agent>>> + Send {
        self.0.fleet.agents.find_by_ids_on_the_primary(ids)
    }

    fn tunnel_client(
        &self,
        tenant: ObjectId,
        id: ObjectId,
    ) -> impl Future<Output = DaoResult<TunnelClient>> + Send {
        self.0
            .tunnel_clients
            .find_any_in_tenant_on_the_primary(tenant, id)
    }

    fn policies(
        &self,
        tenant: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<TunnelPolicy>>> + Send {
        self.0
            .tunnel_policies
            .list_active_for_tenant_on_the_primary(tenant)
    }

    fn roles(
        &self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<Vec<ObjectId>>> + Send {
        self.0
            .tenants
            .member_live_role_ids_on_the_primary(tenant, user)
    }

    fn is_member(
        &self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = DaoResult<bool>> + Send {
        self.0.tenants.is_member_on_the_primary(tenant, user)
    }
}

/// What one pass read, so each is read once in it: the devices (one read for
/// all of them), each tunnel client, each org's policies, each person's roles
/// and membership in an org. A failed read is kept with its reason.
#[derive(Default)]
struct Reads {
    /// Each device read: `None` when the read returned no row for it.
    devices: HashMap<ObjectId, Option<Arc<Agent>>>,
    /// Why the devices' read failed.
    devices_failed: Option<Unread>,
    clients: HashMap<ObjectId, Result<Option<Arc<TunnelClient>>, Unread>>,
    policies: HashMap<ObjectId, Result<Arc<Vec<TunnelPolicy>>, Unread>>,
    roles: HashMap<(ObjectId, ObjectId), Result<Vec<ObjectId>, Unread>>,
    members: HashMap<(ObjectId, ObjectId), Result<bool, Unread>>,
}

/// `of` failed with `e`, in the words `what` gives it.
fn unread(of: ReadOf, what: &str, e: impl std::fmt::Display) -> Unread {
    Unread {
        of,
        why: format!("{what} could not be read: {e}"),
    }
}

impl Reads {
    /// Read every device the rows name, exits and device origins, in one
    /// read.
    async fn read_devices<R: FlowReader>(&mut self, reader: &R, rows: &[FlowRow]) {
        let mut ids: Vec<ObjectId> = rows
            .iter()
            .flat_map(|r| {
                let origin = match r.session.principal {
                    Principal::Agent(id) => Some(id),
                    Principal::TunnelClient(_) => None,
                };
                std::iter::once(r.session.exit).chain(origin)
            })
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return;
        }
        match reader.devices(&ids).await {
            Ok(rows) => {
                let mut by_id: HashMap<ObjectId, Arc<Agent>> = rows
                    .into_iter()
                    .filter_map(|a| a.id.map(|id| (id, Arc::new(a))))
                    .collect();
                for id in ids {
                    self.devices.insert(id, by_id.remove(&id));
                }
            }
            Err(e) => self.devices_failed = Some(unread(ReadOf::Devices, "the devices", e)),
        }
    }

    /// A device as the pass read it: `Ok(None)` when it is gone.
    fn device(&self, id: ObjectId) -> Result<Option<Arc<Agent>>, Unread> {
        if let Some(failed) = &self.devices_failed {
            return Err(failed.clone());
        }
        Ok(self.devices.get(&id).cloned().flatten())
    }

    async fn client<R: FlowReader>(
        &mut self,
        reader: &R,
        tenant: ObjectId,
        id: ObjectId,
    ) -> Result<Option<Arc<TunnelClient>>, Unread> {
        if let Some(read) = self.clients.get(&id) {
            return read.clone();
        }
        let read = match reader.tunnel_client(tenant, id).await {
            Ok(row) => Ok(Some(Arc::new(row))),
            Err(DaoError::NotFound) => Ok(None),
            Err(e) => Err(unread(ReadOf::TunnelClient(id), "the tunnel client", e)),
        };
        self.clients.insert(id, read.clone());
        read
    }

    async fn policies<R: FlowReader>(
        &mut self,
        reader: &R,
        tenant: ObjectId,
    ) -> Result<Arc<Vec<TunnelPolicy>>, Unread> {
        if let Some(read) = self.policies.get(&tenant) {
            return read.clone();
        }
        let read = reader
            .policies(tenant)
            .await
            .map(Arc::new)
            .map_err(|e| unread(ReadOf::Policies(tenant), "the org's policies", e));
        self.policies.insert(tenant, read.clone());
        read
    }

    async fn roles<R: FlowReader>(
        &mut self,
        reader: &R,
        tenant: ObjectId,
        user: ObjectId,
    ) -> Result<Vec<ObjectId>, Unread> {
        if let Some(read) = self.roles.get(&(tenant, user)) {
            return read.clone();
        }
        let read = reader
            .roles(tenant, user)
            .await
            .map_err(|e| unread(ReadOf::Roles(tenant, user), "the owner's roles", e));
        self.roles.insert((tenant, user), read.clone());
        read
    }

    async fn member<R: FlowReader>(
        &mut self,
        reader: &R,
        tenant: ObjectId,
        user: ObjectId,
    ) -> Result<bool, Unread> {
        if let Some(read) = self.members.get(&(tenant, user)) {
            return read.clone();
        }
        let read = reader.is_member(tenant, user).await.map_err(|e| {
            unread(
                ReadOf::Membership(tenant, user),
                "the owner's membership",
                e,
            )
        });
        self.members.insert((tenant, user), read.clone());
        read
    }
}

/// The words an end says when a device row the read was asked for is not
/// there.
const ORIGIN_GONE: &str = "origin refused: its row is gone";
/// The gate's words for an exit whose row is not there.
const EXIT_GONE: &str = "device row vanished";

/// The pass's reads of a flow's subject, the owner's roles and membership,
/// each made once a pass on the primary ([`Reads`]). Roles that could not be
/// read are answered as none, as the gate answers them, and kept, so a flow
/// that the subject without them does not admit is not decided.
struct PassReads<'a, R> {
    reads: &'a mut Reads,
    reader: &'a R,
    /// The owner's roles' read, when it failed.
    roles_failed: Option<Unread>,
}

impl<R: FlowReader> SubjectReader for PassReads<'_, R> {
    type Error = Unread;

    async fn roles(&mut self, tenant: ObjectId, user: ObjectId) -> Result<Vec<ObjectId>, Unread> {
        match self.reads.roles(self.reader, tenant, user).await {
            Ok(roles) => Ok(roles),
            Err(why) => {
                self.roles_failed = Some(why);
                Ok(Vec::new())
            }
        }
    }

    fn is_member(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl Future<Output = Result<bool, Unread>> + Send {
        self.reads.member(self.reader, tenant, user)
    }
}

/// The subject `s`'s flows are matched against under `policies`: the one the
/// gate builds ([`crate::tunnel::forward_subject`]), from the pass's reads.
/// With it, the owner's roles' read when it failed. `Err` when the owner's
/// membership, which a `UserId` subject naming the owner needs, could not be
/// read.
async fn subject<R: FlowReader>(
    reads: &mut Reads,
    reader: &R,
    policies: &[TunnelPolicy],
    s: &FlowSession,
) -> Result<(ResolvedSubject, Option<Unread>), Unread> {
    let mut pass_reads = PassReads {
        reads,
        reader,
        roles_failed: None,
    };
    let subject = crate::tunnel::forward_subject(
        &mut pass_reads,
        policies,
        s.policy_tenant,
        s.owner,
        s.principal,
    )
    .await?;
    Ok((subject, pass_reads.roles_failed))
}

/// The forward gate's answer for `row`, read again on durable state: the
/// origin's row by the rule its own socket applies (a tunnel client's with
/// its owner's membership), the exit's row, the org's live policies, the
/// subject the gate builds ([`subject`]) and [`check_forward_request`]. The
/// server's end of the origin's connection is not durable and is not read. A
/// read that fails is [`FlowDecision::Unknown`]; the owner's roles, which the
/// gate reads as none when they fail, decide nothing then unless the flow is
/// admitted without them.
async fn decide<R: FlowReader>(
    row: &FlowRow,
    reads: &mut Reads,
    reader: &R,
    enforced: bool,
) -> FlowDecision {
    let s = row.session;
    match s.principal {
        Principal::Agent(origin) => match reads.device(origin) {
            Err(why) => return FlowDecision::Unknown(why),
            Ok(None) => return FlowDecision::End(ORIGIN_GONE.to_string()),
            Ok(Some(device)) => {
                if let Some(why) = roomler_ai_mod_fleet::auth_agent::refusal_reason(&device) {
                    return FlowDecision::End(format!(
                        "{}: {why}",
                        crate::tunnel::REJECT_REASON_ORIGIN_REFUSED
                    ));
                }
            }
        },
        Principal::TunnelClient(client) => {
            let client_row = match reads.client(reader, s.origin_tenant, client).await {
                Err(why) => return FlowDecision::Unknown(why),
                Ok(None) => return FlowDecision::End(ORIGIN_GONE.to_string()),
                Ok(Some(client_row)) => client_row,
            };
            if let Some(refusal) = tunnel_admission::refusal(&client_row, s.admitted_gen, enforced)
            {
                return FlowDecision::End(format!(
                    "{}: {}",
                    crate::tunnel::REJECT_REASON_ORIGIN_REFUSED,
                    refusal.reason()
                ));
            }
            match reads
                .member(reader, client_row.tenant_id, client_row.owner_user_id)
                .await
            {
                Err(why) => return FlowDecision::Unknown(why),
                Ok(false) => {
                    return FlowDecision::End(format!(
                        "{}: {}",
                        crate::tunnel::REJECT_REASON_ORIGIN_REFUSED,
                        NotAdmitted::OwnerNotMember.reason()
                    ));
                }
                Ok(true) => {}
            }
        }
    }
    let exit = match reads.device(s.exit) {
        Err(why) => return FlowDecision::Unknown(why),
        Ok(None) => return FlowDecision::End(EXIT_GONE.to_string()),
        Ok(Some(exit)) => exit,
    };
    let policies = match reads.policies(reader, s.policy_tenant).await {
        Err(why) => return FlowDecision::Unknown(why),
        Ok(policies) => policies,
    };
    let (subject, roles_failed) = match subject(reads, reader, &policies, &s).await {
        Err(why) => return FlowDecision::Unknown(why),
        Ok(built) => built,
    };
    match check_forward_request(
        s.origin_tenant,
        &exit,
        &policies,
        &subject,
        &row.dst_host,
        row.dst_port,
        row.proto(),
    ) {
        GateResult::Allow { .. } => FlowDecision::Keep,
        GateResult::Reject { reason, .. } => match roles_failed {
            Some(why) => FlowDecision::Unknown(why),
            None => FlowDecision::End(reason),
        },
    }
}

/// How a pass tells a device to end a flow: this pod's hub
/// ([`Hub::tell_flow_end`], once per connection) in production; the unit
/// cells count what a pass asks.
pub(crate) trait FlowTeller {
    fn tell_flow_end(&self, agent: ObjectId, tenant: ObjectId, flow: FlowKey)
    -> RcResult<FlowTold>;
}

impl FlowTeller for Hub {
    fn tell_flow_end(
        &self,
        agent: ObjectId,
        tenant: ObjectId,
        flow: FlowKey,
    ) -> RcResult<FlowTold> {
        Hub::tell_flow_end(self, agent, tenant, flow)
    }
}

/// What a pass works with: who tells the devices, here and through the other
/// pods ([`other_pods`]), this pod's flow table, the counters, what it reads
/// with, and the generation test's switch (`rc.token_generation_check`).
pub(crate) struct Pass<'a, T, R> {
    pub teller: &'a T,
    pub flows: &'a Flows,
    pub counters: &'a SshAccessPasses,
    pub reader: &'a R,
    pub enforced: bool,
}

impl<T: FlowTeller + other_pods::OtherPods, R: FlowReader> Pass<'_, T, R> {
    /// One pass over `rows`: each flow decided again ([`decide`]), each refused
    /// one ended here ([`end_flow`]) and then on the pods that hold its devices
    /// not connected here ([`Pass::ask_away`]). A failed read is one WARN with
    /// the number of flows it left undecided ([`Unreads`], at most
    /// [`MAX_UNREAD_LINES`] a pass). Returns how many connections were sent an end.
    pub(crate) async fn run(&self, rows: Vec<FlowRow>, cause: Cause) -> usize {
        if rows.is_empty() {
            return 0;
        }
        let mut reads = Reads::default();
        reads.read_devices(self.reader, &rows).await;
        let (mut sent, mut away) = (0, other_pods::Away::default());
        let mut unreads = Unreads::default();
        for row in &rows {
            match decide(row, &mut reads, self.reader, self.enforced).await {
                FlowDecision::Keep => {}
                FlowDecision::Unknown(unread) => unreads.count(unread),
                FlowDecision::End(why) => {
                    sent += end_flow(self, row, cause, &why, &mut away);
                }
            }
        }
        unreads.say(cause, MAX_UNREAD_LINES);
        sent + self.ask_away(away, cause).await
    }
}

/// End one refused flow: `rc:tunnel.tcp.end` / `rc:tunnel.udp.end` to its exit
/// and to its device origin, each when its connection to this hub advertises
/// `tunnel-flow-end`, once per connection; a device not connected here goes in
/// `away`, for the pod that holds it. Returns how many connections were sent it.
fn end_flow<'r, T: FlowTeller, R>(
    pass: &Pass<'_, T, R>,
    row: &'r FlowRow,
    cause: Cause,
    why: &str,
    away: &mut other_pods::Away<'r>,
) -> usize {
    let (s, counters) = (row.session, pass.counters);
    let flow = row.key();
    let mut devices = vec![s.exit];
    if let Principal::Agent(origin) = s.principal
        && origin != s.exit
    {
        devices.push(origin);
    }
    let mut sent = 0;
    for device in devices {
        match pass.teller.tell_flow_end(device, s.policy_tenant, flow) {
            Ok(FlowTold::Sent) => sent += 1,
            Ok(FlowTold::AlreadyTold) => {}
            Ok(FlowTold::NoVerb) => {
                counters.flows_unsent.fetch_add(1, Ordering::SeqCst);
                debug!(
                    agent = %device, session = %row.session_id, flow = row.flow_id, udp = row.udp,
                    "rc access: the device does not advertise tunnel-flow-end; it was sent nothing for the flow"
                );
            }
            Err(RcError::AgentOffline(_)) => away.add(device, s.policy_tenant, row, why),
            Err(e) => {
                debug!(
                    agent = %device, session = %row.session_id, flow = row.flow_id, %e,
                    "rc access: the device could not be told to end the flow here; the next pass tells it"
                );
            }
        }
    }
    if sent > 0 {
        counters.flows_told.fetch_add(sent as u64, Ordering::SeqCst);
        first_end(pass.flows, row, cause, why);
    }
    sent
}

/// The `rc access ended` line, the first time this pod tells `row`'s flow:
/// through its own hub ([`end_flow`]) or through another pod's ([`other_pods`]).
fn first_end(flows: &Flows, row: &FlowRow, cause: Cause, why: &str) {
    if flows.first_told(row.key()) {
        let dst = format!("{}:{}", row.dst_host, row.dst_port);
        ended(
            row.session.owner,
            row.session.exit,
            Ended::Flow {
                session: row.session_id,
                flow: row.flow_id,
                proto: if row.udp { "udp" } else { "tcp" },
                dst: &dst,
            },
            cause,
            why,
        );
    }
}

/// One flows pass on this pod over `scope`, after network's SSH pass in the
/// same queued run ([`crate::access`]). Returns how many connections were
/// sent a flow end, here or through another pod.
pub(crate) async fn pass_here(state: &NetworkState, scope: Scope, cause: Cause) -> usize {
    let rows = state.tunnel_flows.rows(scope);
    Pass {
        teller: &other_pods::Cluster(state),
        flows: &state.tunnel_flows,
        counters: &state.ssh_access.passes,
        reader: &Primary(state),
        enforced: state.fleet.settings.rc.token_generation_check,
    }
    .run(rows, cause)
    .await
}

/// This pod's re-check: the flows of every session it holds no part of go
/// ([`holds_a_part`]), then every flow left is decided again.
pub(crate) async fn recheck_here(state: &NetworkState) -> usize {
    let gone = state.tunnel_flows.sweep(|session_id, s| {
        holds_a_part(
            &state.tunnel_clients_by_session,
            &state.tunnel_kept,
            &state.tunnel_sessions_by_target_agent,
            session_id,
            s.exit,
        )
    });
    if gone > 0 {
        debug!(
            gone,
            "rc access: the flows of sessions this pod holds no part of left its table"
        );
    }
    pass_here(state, Scope::Held, Cause::Recheck).await
}

/// Whether this pod holds a part of `session`, whose exit is `exit`: the
/// session's reply path (`replies`), its kept entry (`kept`), or its place
/// in its exit's set (`by_exit`). A kept session's exit may be away, its set
/// gone with its socket, while the session waits to resume.
fn holds_a_part<R, K>(
    replies: &DashMap<ObjectId, R>,
    kept: &DashMap<ObjectId, K>,
    by_exit: &DashMap<ObjectId, HashSet<ObjectId>>,
    session: ObjectId,
    exit: ObjectId,
) -> bool {
    replies.contains_key(&session)
        || kept.contains_key(&session)
        || by_exit.get(&exit).is_some_and(|set| set.contains(&session))
}

/// The flows a report names that the session's record takes: TCP and UDP
/// flows whose host is at most [`MAX_HOST_BYTES`], at most
/// [`MAX_FLOWS_PER_SESSION`] of them; and how many rows named a longer host,
/// which are dropped.
fn report_rows(flows: &[TunnelFlowReport]) -> (Vec<&TunnelFlowReport>, usize) {
    let overlong = flows
        .iter()
        .filter(|f| f.dst_host.len() > MAX_HOST_BYTES)
        .count();
    let rows = flows
        .iter()
        .filter(|f| {
            matches!(f.proto, ProtocolKind::Tcp | ProtocolKind::Udp)
                && f.dst_host.len() <= MAX_HOST_BYTES
        })
        .take(MAX_FLOWS_PER_SESSION)
        .collect();
    (rows, overlong)
}

/// What [`take_report`] did with a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// The switch is off: nothing is read.
    Off,
    /// Not a session kept on this pod whose exit is the reporting device of
    /// its org: dropped.
    Foreign,
    /// Read: `recorded` of its flows were recorded, and `overlong` rows named
    /// a host longer than [`MAX_HOST_BYTES`] and were dropped before anything
    /// was recorded.
    Recorded { recorded: usize, overlong: usize },
}

/// FR-163 P2 (D6) — the flows a resumed session's exit reports after
/// `rc:tunnel.resumed` (`rc:tunnel.flows`). END-ONLY: a flow it names is
/// recorded for the passes to decide, and nothing is admitted or sent on its
/// word. Taken only from the session's exit, the device `device` of org
/// `tenant`, for a session kept on this pod; a flow of another protocol, a
/// row whose host is longer than [`MAX_HOST_BYTES`] (counted), and whatever
/// comes past [`MAX_FLOWS_PER_SESSION`], is dropped. The session's origin,
/// exit and org are the kept session's, never the report's.
pub(crate) fn take_report(
    state: &NetworkState,
    device: ObjectId,
    tenant: ObjectId,
    session_id: ObjectId,
    flows: &[TunnelFlowReport],
) -> Report {
    if !state.settings.rc.device_access_ends {
        return Report::Off;
    }
    let kept = state.tunnel_kept.get(&session_id).map(|k| KeptView {
        live: k.live,
        tenant: k.tenant_id,
        owner: k.owner_user_id,
        client: k.client.agent_id,
        exit: k.exit.agent_id,
    });
    let Some(session) = report_session(kept, device, tenant) else {
        debug!(session = %session_id, %device, reported = flows.len(),
            "rc access: a flow report for a session this device does not serve as a kept exit here; dropped");
        return Report::Foreign;
    };
    record_report(&state.tunnel_flows, session_id, session, flows)
}

/// What a report reads of the kept session it names
/// ([`crate::tunnel_resume::Kept`]), read out of its entry.
#[derive(Debug, Clone, Copy)]
struct KeptView {
    live: bool,
    tenant: ObjectId,
    owner: ObjectId,
    /// The opening device.
    client: ObjectId,
    exit: ObjectId,
}

/// The session a report's flows are recorded under: the kept session's own
/// origin, exit and org, when the reporting `device`, of org `tenant`, is its
/// exit. `None` drops the report: no kept session here, one not live yet, or
/// one this device does not serve as its exit.
fn report_session(
    kept: Option<KeptView>,
    device: ObjectId,
    tenant: ObjectId,
) -> Option<FlowSession> {
    let k = kept?;
    (k.live && k.exit == device && k.tenant == tenant).then_some(FlowSession {
        principal: Principal::Agent(k.client),
        origin_tenant: k.tenant,
        owner: k.owner,
        admitted_gen: 0,
        exit: k.exit,
        policy_tenant: k.tenant,
    })
}

/// The record half of [`take_report`], over the table alone. The rows that
/// name a host longer than [`MAX_HOST_BYTES`] are dropped and counted before
/// anything is recorded.
fn record_report(
    table: &Flows,
    session_id: ObjectId,
    session: FlowSession,
    flows: &[TunnelFlowReport],
) -> Report {
    let (rows, overlong) = report_rows(flows);
    if overlong > 0 {
        table.host_too_long(session_id, overlong);
    }
    let recorded = rows
        .into_iter()
        .filter(|f| {
            table.record(
                session_id,
                session,
                f.flow_id,
                f.proto == ProtocolKind::Udp,
                &f.dst_host,
                f.dst_port,
            ) == Recorded::Recorded
        })
        .count();
    Report::Recorded { recorded, overlong }
}

pub(crate) mod other_pods;

#[cfg(test)]
mod tests;
