// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a refused flow's end, for a device connected to another pod.
//!
//! A pass tells a flow's devices through this pod's hub ([`super::end_flow`]).
//! A device that is not connected here may be connected to another pod: an
//! exit that came back there within R3's grace (`rc.tunnel_grace_secs`), whose
//! sessions and flows this pod keeps, or a device origin connected there.
//! After its own tells, the pass asks for each such device on the pod its
//! presence record names ([`Pass::ask_away`]):
//!
//! * One read of the records a pass (one `MGET`), then one ask a device and a
//!   pass on the `PodBus` class [`FLOW_END`], naming each flow the device is
//!   to be told (at most [`MAX_FLOWS_PER_ASK`] an ask), with at most
//!   [`MAX_ASKS_IN_FLIGHT`] asks at once, each within the bus's deadline.
//! * The asked pod decides nothing ([`answer_ask`]): it tells the device each
//!   flow through its own hub ([`Hub::tell_flow_end`]: once per connection,
//!   and only a device of the org the ask names), and answers what each tell
//!   did.
//! * This pod counts each end sent there as one sent here, and the first time
//!   a flow is told it writes the flow's `rc access ended` line.
//! * A device with no record, or a record naming this pod, is asked for
//!   nowhere: the next pass tells it where it is connected then.
//! * Records that cannot be read, and each pod that does not answer, are one
//!   WARN a pass (`alert = rc_access_unreached`). A pod that did not answer is
//!   asked no more in that pass, and the next pass asks again.
//!
//! The flow's record stays on this pod until a close or the session's end
//! takes it out, so a later pass asks again, and the asked pod answers that
//! the connection was told already. `rc.device_access_ends` is the kill switch
//! here as everywhere: off, this pod records no flow, and an asked pod tells
//! nothing.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError};

use bson::oid::ObjectId;
use futures::{StreamExt, stream};
use roomler_ai_mod_fleet::access::{ALERT_UNREACHED, Cause};
use roomler_ai_mod_fleet::hub::{FlowKey, FlowTold, Hub};
use roomler_ai_remote_control::error::{Error as RcError, Result as RcResult};
use roomler_core::cluster::directory::OwnerRecord;
use serde_json::{Value, json};
use tracing::{debug, warn};

use super::{FlowReader, FlowRow, FlowTeller, Pass, first_end};
use crate::NetworkState;

/// The `PodBus` class on which a pass asks the pod that holds a device's
/// socket to tell it the end of refused flows ([`FlowEndAsk`]); each pod
/// answers it with [`answer_ask`].
pub const FLOW_END: &str = "net.flow_end";

/// The most flows one ask names. A device with more is asked for in more asks.
pub const MAX_FLOWS_PER_ASK: usize = 1024;

/// The most asks of one pass in flight at once.
pub const MAX_ASKS_IN_FLIGHT: usize = 16;

/// The refused flows of a pass whose devices are not connected to this pod:
/// by device and by the org whose policies refused them, each flow's row and
/// why it was refused.
#[derive(Default)]
pub(crate) struct Away<'r>(BTreeMap<(ObjectId, ObjectId), Vec<(&'r FlowRow, String)>>);

impl<'r> Away<'r> {
    /// `row`'s flow, refused for `why`, is to be told to `device`, for `tenant`.
    pub(crate) fn add(&mut self, device: ObjectId, tenant: ObjectId, row: &'r FlowRow, why: &str) {
        self.0
            .entry((device, tenant))
            .or_default()
            .push((row, why.to_string()));
    }
}

/// What a pod is asked on [`FLOW_END`]: tell `device`, a device of `tenant`,
/// the end of each of `flows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlowEndAsk {
    pub tenant: ObjectId,
    pub device: ObjectId,
    pub flows: Vec<FlowKey>,
}

impl FlowEndAsk {
    /// The ask, as the bus carries it.
    pub(crate) fn body(&self) -> Value {
        let flows: Vec<Value> = self
            .flows
            .iter()
            .map(|flow| {
                json!({
                    "session_id": flow.session_id.to_hex(),
                    "flow_id": flow.flow_id,
                    "udp": flow.udp,
                })
            })
            .collect();
        json!({
            "tenant_id": self.tenant.to_hex(),
            "agent_id": self.device.to_hex(),
            "flows": flows,
        })
    }

    /// An ask read from the bus: `Err` for a body that is not one, or that
    /// names more than [`MAX_FLOWS_PER_ASK`] flows.
    pub(crate) fn parse(body: &Value) -> Result<Self, String> {
        fn oid(value: &Value, key: &str) -> Result<ObjectId, String> {
            value
                .get(key)
                .and_then(Value::as_str)
                .and_then(|hex| ObjectId::parse_str(hex).ok())
                .ok_or_else(|| format!("bad {key}"))
        }
        let raw = body
            .get("flows")
            .and_then(Value::as_array)
            .ok_or("bad flows")?;
        if raw.len() > MAX_FLOWS_PER_ASK {
            return Err(format!("more than {MAX_FLOWS_PER_ASK} flows"));
        }
        let flows = raw
            .iter()
            .map(|flow| -> Result<FlowKey, String> {
                Ok(FlowKey {
                    session_id: oid(flow, "session_id")?,
                    flow_id: flow
                        .get("flow_id")
                        .and_then(Value::as_u64)
                        .and_then(|id| u32::try_from(id).ok())
                        .ok_or("bad flow_id")?,
                    udp: flow.get("udp").and_then(Value::as_bool).ok_or("bad udp")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            tenant: oid(body, "tenant_id")?,
            device: oid(body, "agent_id")?,
            flows,
        })
    }
}

/// What the asked pod's hub did with the end of one flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Told {
    /// Queued on the device's connection there.
    Sent,
    /// That connection was told the flow before: nothing was sent.
    Already,
    /// That connection does not advertise `tunnel-flow-end`, or is a device of
    /// another org: nothing was sent.
    NoVerb,
    /// The device is not connected there either.
    Away,
    /// The device's queue there is full: nothing was sent.
    Failed,
    /// `rc.device_access_ends` is off there: nothing was told.
    Off,
}

impl Told {
    const ALL: [Told; 6] = [
        Told::Sent,
        Told::Already,
        Told::NoVerb,
        Told::Away,
        Told::Failed,
        Told::Off,
    ];

    /// What [`Hub::tell_flow_end`] did.
    fn of(told: RcResult<FlowTold>) -> Self {
        match told {
            Ok(FlowTold::Sent) => Told::Sent,
            Ok(FlowTold::AlreadyTold) => Told::Already,
            Ok(FlowTold::NoVerb) => Told::NoVerb,
            Err(RcError::AgentOffline(_)) => Told::Away,
            Err(_) => Told::Failed,
        }
    }

    /// The word an answer carries.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Told::Sent => "sent",
            Told::Already => "already_told",
            Told::NoVerb => "no_verb",
            Told::Away => "away",
            Told::Failed => "failed",
            Told::Off => "off",
        }
    }

    /// A pod's answer to an ask that named `flows` flows: what each tell did,
    /// in order. `Err` for an answer that does not name each flow.
    pub(crate) fn read_answer(answer: &Value, flows: usize) -> Result<Vec<Self>, String> {
        let told = answer
            .get("told")
            .and_then(Value::as_array)
            .ok_or("an answer without told")?;
        if told.len() != flows {
            return Err(format!("{} answers for {flows} flows", told.len()));
        }
        told.iter()
            .map(|word| {
                let word = word.as_str().unwrap_or_default();
                Told::ALL
                    .into_iter()
                    .find(|told| told.as_str() == word)
                    .ok_or_else(|| format!("an answer of {word:?}"))
            })
            .collect()
    }
}

/// The asked pod's answer on [`FLOW_END`]: each flow the ask names, told to
/// its device through `teller` (this pod's hub) for the org the ask names,
/// once per connection, and with `rc.device_access_ends` off (`ends`)
/// nothing. It decides nothing and reads nothing. `Err` (the bus's refusal)
/// for a body that is not an ask.
pub(crate) fn answer_ask(
    teller: &impl FlowTeller,
    ends: bool,
    body: &Value,
) -> Result<Value, String> {
    let ask = FlowEndAsk::parse(body)?;
    let told: Vec<&str> = ask
        .flows
        .iter()
        .map(|flow| {
            let told = if ends {
                Told::of(teller.tell_flow_end(ask.device, ask.tenant, *flow))
            } else {
                Told::Off
            };
            told.as_str()
        })
        .collect();
    Ok(json!({ "told": told }))
}

/// Answer [`FLOW_END`] on this pod's bus ([`answer_ask`], through this pod's
/// hub). Called once, at the module's init, beside the answer to another
/// pod's ask for a pass ([`crate::access::wire_recheck`]). Nothing with one
/// pod (no bus).
pub(crate) fn wire(state: &NetworkState) {
    let Some(bus) = state.cluster_bus.clone() else {
        return;
    };
    let state = state.clone();
    bus.register(FLOW_END, move |body| {
        let state = state.clone();
        Box::pin(async move {
            answer_ask(
                state.fleet.rc_hub.as_ref(),
                state.settings.rc.device_access_ends,
                &body,
            )
        })
    });
}

/// How a pass reaches the other pods: which pod this is, the presence records
/// of the devices not connected here, and an ask to the pod that holds one. In
/// production [`Cluster`]; the unit cells answer from memory and keep each
/// read and each ask.
pub(crate) trait OtherPods: Sync {
    /// This pod's id, as a presence record names it.
    fn this_pod(&self) -> &str;
    /// The presence record of each of `devices`, in order: `None` for a device
    /// connected to no pod, and for every device with one pod (no bus).
    fn presence(
        &self,
        devices: &[ObjectId],
    ) -> impl Future<Output = Result<Vec<Option<String>>, String>> + Send;
    /// Ask `pod` to tell `ask`'s device the end of each of its flows: what each
    /// tell did there, in order. `Err` when the pod does not answer within the
    /// bus's deadline, or refuses the ask.
    fn ask(
        &self,
        pod: &str,
        ask: &FlowEndAsk,
    ) -> impl Future<Output = Result<Vec<Told>, String>> + Send;
}

/// This pod and the others, in production: this pod's hub, the devices'
/// presence records in Redis, and the other pods' hubs over the `PodBus`.
pub(crate) struct Cluster<'a>(pub &'a NetworkState);

impl FlowTeller for Cluster<'_> {
    fn tell_flow_end(
        &self,
        agent: ObjectId,
        tenant: ObjectId,
        flow: FlowKey,
    ) -> RcResult<FlowTold> {
        Hub::tell_flow_end(&self.0.fleet.rc_hub, agent, tenant, flow)
    }
}

impl OtherPods for Cluster<'_> {
    fn this_pod(&self) -> &str {
        &self.0.pod.pod_id
    }

    fn presence(
        &self,
        devices: &[ObjectId],
    ) -> impl Future<Output = Result<Vec<Option<String>>, String>> + Send {
        let hexes: Vec<String> = devices.iter().map(|device| device.to_hex()).collect();
        async move {
            match (&self.0.cluster_bus, &self.0.redis_pubsub) {
                (Some(_), Some(redis)) => redis
                    .agent_presence_get_many(&hexes)
                    .await
                    .map_err(|e| e.to_string()),
                _ => Ok(vec![None; hexes.len()]),
            }
        }
    }

    fn ask(
        &self,
        pod: &str,
        ask: &FlowEndAsk,
    ) -> impl Future<Output = Result<Vec<Told>, String>> + Send {
        let (pod, body, flows) = (pod.to_string(), ask.body(), ask.flows.len());
        async move {
            let Some(bus) = &self.0.cluster_bus else {
                return Err("no pod bus".to_string());
            };
            let answer = bus
                .request(&pod, FLOW_END, body)
                .await
                .map_err(|e| e.to_string())?;
            Told::read_answer(&answer, flows)
        }
    }
}

/// What a pod that did not answer left in a pass: its first error, and the
/// asks and the flows it was not told.
struct Left {
    error: String,
    asks: usize,
    flows: usize,
}

/// The pods a pass's asks did not reach.
#[derive(Default)]
struct Unreached<'p>(Mutex<BTreeMap<&'p str, Left>>);

impl<'p> Unreached<'p> {
    fn pods(&self) -> MutexGuard<'_, BTreeMap<&'p str, Left>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `pod` did not answer earlier in the pass; if so, the ask of
    /// `flows` flows it is not sent counts as left.
    fn skips(&self, pod: &str, flows: usize) -> bool {
        let mut pods = self.pods();
        let Some(left) = pods.get_mut(pod) else {
            return false;
        };
        left.asks += 1;
        left.flows += flows;
        true
    }

    /// `pod` did not answer an ask of `flows` flows, with `error`.
    fn add(&self, pod: &'p str, flows: usize, error: String) {
        let mut pods = self.pods();
        let left = pods.entry(pod).or_insert(Left {
            error,
            asks: 0,
            flows: 0,
        });
        left.asks += 1;
        left.flows += flows;
    }
}

impl<T: FlowTeller + OtherPods, R: FlowReader> Pass<'_, T, R> {
    /// Ask for each device in `away` on the pod its presence record names: one
    /// read of the records, then one ask a device (more past
    /// [`MAX_FLOWS_PER_ASK`] flows), at most [`MAX_ASKS_IN_FLIGHT`] at once.
    /// An end sent there is counted as one sent here, and the first of a flow
    /// writes its line ([`first_end`]). A device with no record, or one naming
    /// this pod, is asked for nowhere. Records that cannot be read, and each
    /// pod that does not answer, are one WARN; a pod that did not answer is
    /// asked no more in the pass. Returns how many connections were sent an
    /// end there.
    pub(super) async fn ask_away(&self, away: Away<'_>, cause: Cause) -> usize {
        if away.0.is_empty() {
            return 0;
        }
        let mut devices: Vec<ObjectId> = away.0.keys().map(|(device, _)| *device).collect();
        devices.dedup();
        let flows: usize = away.0.values().map(Vec::len).sum();
        let records = match self.teller.presence(&devices).await {
            Ok(records) => records,
            Err(e) => {
                warn!(
                    cause = cause.as_str(), devices = devices.len(), flows, error = %e,
                    alert = ALERT_UNREACHED,
                    "rc access: the presence of devices of refused flows, not connected here, could not be read; the next pass asks again"
                );
                return 0;
            }
        };
        let me = self.teller.this_pod();
        let pod_of: HashMap<ObjectId, String> = devices
            .iter()
            .zip(records)
            .filter_map(|(device, record)| {
                let pod = OwnerRecord::parse(&record?)?.pod_id;
                (!pod.is_empty() && pod != me).then_some((*device, pod))
            })
            .collect();
        let mut asks = Vec::new();
        for ((device, tenant), rows) in &away.0 {
            let Some(pod) = pod_of.get(device) else {
                debug!(
                    agent = %device, flows = rows.len(),
                    "rc access: the device of refused flows is not connected here or to another pod; the next pass tells it"
                );
                continue;
            };
            for chunk in rows.chunks(MAX_FLOWS_PER_ASK) {
                let flows = chunk.iter().map(|(row, _)| row.key()).collect();
                let ask = FlowEndAsk {
                    tenant: *tenant,
                    device: *device,
                    flows,
                };
                asks.push((pod.as_str(), ask, chunk));
            }
        }
        let unreached = Unreached::default();
        let answers: Vec<_> = stream::iter(asks)
            .map(|(pod, ask, chunk)| {
                let unreached = &unreached;
                async move {
                    if unreached.skips(pod, chunk.len()) {
                        return None;
                    }
                    match self.teller.ask(pod, &ask).await {
                        Ok(told) => Some((ask.device, chunk, told)),
                        Err(e) => {
                            unreached.add(pod, chunk.len(), e);
                            None
                        }
                    }
                }
            })
            .buffer_unordered(MAX_ASKS_IN_FLIGHT)
            // Boxed as one `Send` stream: a spawned pass's future is not proven
            // `Send` through a closure that takes borrowed arguments.
            .boxed()
            .collect()
            .await;
        let mut sent = 0;
        for (device, chunk, answer) in answers.into_iter().flatten() {
            for ((row, why), told) in chunk.iter().zip(answer) {
                match told {
                    Told::Sent => {
                        sent += 1;
                        self.counters.flows_told.fetch_add(1, Ordering::SeqCst);
                        first_end(self.flows, row, cause, why);
                    }
                    Told::Already => {}
                    Told::NoVerb => {
                        self.counters.flows_unsent.fetch_add(1, Ordering::SeqCst);
                        debug!(
                            agent = %device, session = %row.session_id, flow = row.flow_id, udp = row.udp,
                            "rc access: the device does not advertise tunnel-flow-end on the pod that holds it; it was sent nothing for the flow"
                        );
                    }
                    Told::Away | Told::Failed | Told::Off => {
                        debug!(
                            agent = %device, session = %row.session_id, flow = row.flow_id,
                            told = told.as_str(),
                            "rc access: the pod that holds the device did not tell it to end the flow; the next pass asks again"
                        );
                    }
                }
            }
        }
        let pods = unreached
            .0
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (pod, left) in pods {
            warn!(
                %pod, class = FLOW_END, cause = cause.as_str(), asks = left.asks,
                flows = left.flows, error = %left.error, alert = ALERT_UNREACHED,
                "rc access: a pod that holds a device of refused flows did not answer; the next pass asks again"
            );
        }
        sent
    }
}
