// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — the tunnel flows this process carries, each with its own end,
//! so the server can end one flow of a session while the session goes on
//! (`rc:tunnel.tcp.end` / `rc:tunnel.udp.end`,
//! `docs/fr/FR-163-access-ends-with-membership.md`).
//!
//! * **Who registers**: an exit, for each flow the server asks it to dial, in
//!   the arm that reads the request and before the flow's handler runs, so an
//!   end that follows the request on the same connection finds the flow; a
//!   tunnel client's driver, for each flow it originates, before it asks the
//!   server for it. A flow is held from its registration until its
//!   [`LiveFlow`] drops, when its handler returns, so the registry holds as
//!   many flows as the process carries.
//! * **The end** ([`LiveFlows::end`]): every flow registered under the
//!   session, the flow id and the protocol is ended, at either side, so a
//!   device that is both ends of a session ends both. The end latches
//!   ([`FlowEnd`]): a flow that is still dialing ends once it runs. An end for
//!   a flow the process does not carry changes nothing.
//! * **The report** ([`LiveFlows::report`]): an exit's flows of one session
//!   that are not ended, what it tells a server after the session resumes,
//!   at most [`MAX_FLOWS_PER_SESSION`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::ProtocolKind;
use roomler_ai_remote_control::signaling::TunnelFlowReport;

use crate::forward::FlowEnd;

/// The most flows of one session a report names, and the most the server
/// records for one session: what one session's flows can cost a pod.
pub const MAX_FLOWS_PER_SESSION: usize = 4096;

/// Which end of a flow this process is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowSide {
    /// It dialed the flow's destination.
    Exit,
    /// It asked for the flow: a tunnel client.
    Origin,
}

/// One registered flow.
struct Live {
    id: u64,
    side: FlowSide,
    udp: bool,
    dst_host: String,
    dst_port: u16,
    end: FlowEnd,
}

/// The process's live flows, by session and flow id ([`live_flows`]).
#[derive(Default)]
pub struct LiveFlows {
    flows: Mutex<HashMap<(ObjectId, u32), Vec<Live>>>,
    next: AtomicU64,
}

/// The process's registry.
pub fn live_flows() -> &'static LiveFlows {
    static LIVE: OnceLock<LiveFlows> = OnceLock::new();
    LIVE.get_or_init(LiveFlows::default)
}

impl LiveFlows {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(ObjectId, u32), Vec<Live>>> {
        self.flows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hold `flow_id` of `session_id` until the returned [`LiveFlow`] drops.
    /// `proto` is the flow's, TCP or UDP; `dst_host:dst_port` is what it
    /// dials, or asked for.
    pub fn register(
        &'static self,
        session_id: ObjectId,
        flow_id: u32,
        side: FlowSide,
        proto: ProtocolKind,
        dst_host: &str,
        dst_port: u16,
    ) -> LiveFlow {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let end = FlowEnd::new();
        self.lock()
            .entry((session_id, flow_id))
            .or_default()
            .push(Live {
                id,
                side,
                udp: proto == ProtocolKind::Udp,
                dst_host: dst_host.to_string(),
                dst_port,
                end: end.clone(),
            });
        LiveFlow {
            registry: self,
            session_id,
            flow_id,
            id,
            end,
        }
    }

    /// End every flow registered under `session_id`, `flow_id` and `proto`,
    /// at either side. Returns how many it ended now: 0 for a flow this
    /// process does not carry, or one already ended.
    pub fn end(&self, session_id: ObjectId, flow_id: u32, proto: ProtocolKind) -> usize {
        let udp = proto == ProtocolKind::Udp;
        let flows = self.lock();
        let Some(live) = flows.get(&(session_id, flow_id)) else {
            return 0;
        };
        let mut ended = 0;
        for l in live.iter().filter(|l| l.udp == udp && !l.end.is_ended()) {
            l.end.end();
            ended += 1;
        }
        ended
    }

    /// The flows of `session_id` this process carries at `side` and that are
    /// not ended, by flow id, at most [`MAX_FLOWS_PER_SESSION`].
    pub fn report(&self, session_id: ObjectId, side: FlowSide) -> Vec<TunnelFlowReport> {
        let flows = self.lock();
        let mut out: Vec<TunnelFlowReport> = flows
            .iter()
            .filter(|((sid, _), _)| *sid == session_id)
            .flat_map(|((_, flow_id), live)| {
                live.iter()
                    .filter(|l| l.side == side && !l.end.is_ended())
                    .map(|l| TunnelFlowReport {
                        flow_id: *flow_id,
                        proto: if l.udp {
                            ProtocolKind::Udp
                        } else {
                            ProtocolKind::Tcp
                        },
                        dst_host: l.dst_host.clone(),
                        dst_port: l.dst_port,
                    })
            })
            .collect();
        out.sort_by_key(|f| f.flow_id);
        out.truncate(MAX_FLOWS_PER_SESSION);
        out
    }

    fn remove(&self, session_id: ObjectId, flow_id: u32, id: u64) {
        let mut flows = self.lock();
        if let Some(live) = flows.get_mut(&(session_id, flow_id)) {
            live.retain(|l| l.id != id);
            if live.is_empty() {
                flows.remove(&(session_id, flow_id));
            }
        }
    }

    /// Whether `flow_id` of `session_id` is registered at all.
    pub fn holds(&self, session_id: ObjectId, flow_id: u32) -> bool {
        self.lock().contains_key(&(session_id, flow_id))
    }
}

/// One registered flow: its own end, and its place in the registry until it
/// drops.
pub struct LiveFlow {
    registry: &'static LiveFlows,
    session_id: ObjectId,
    flow_id: u32,
    id: u64,
    end: FlowEnd,
}

impl LiveFlow {
    /// The flow's own end, which [`LiveFlows::end`] fires.
    pub fn end(&self) -> &FlowEnd {
        &self.end
    }
}

impl Drop for LiveFlow {
    fn drop(&mut self) {
        self.registry.remove(self.session_id, self.flow_id, self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> &'static LiveFlows {
        Box::leak(Box::default())
    }

    /// An end fires the flows registered under its session, flow id and
    /// protocol, at both sides, and no other: another flow, another session
    /// and the other protocol go on. It is told once: a second end ends
    /// nothing new.
    #[test]
    fn an_end_ends_its_flow_at_both_sides_and_no_other() {
        let live = registry();
        let (session, other_session) = (ObjectId::new(), ObjectId::new());
        let exit = live.register(session, 1, FlowSide::Exit, ProtocolKind::Tcp, "db", 5432);
        let origin = live.register(session, 1, FlowSide::Origin, ProtocolKind::Tcp, "db", 5432);
        let udp_same_id = live.register(session, 1, FlowSide::Exit, ProtocolKind::Udp, "dns", 53);
        let other_flow = live.register(session, 2, FlowSide::Exit, ProtocolKind::Tcp, "db", 5432);
        let other_sess = live.register(
            other_session,
            1,
            FlowSide::Exit,
            ProtocolKind::Tcp,
            "db",
            5432,
        );

        assert_eq!(live.end(session, 1, ProtocolKind::Tcp), 2, "both sides");
        assert!(exit.end().is_ended() && origin.end().is_ended());
        for (flow, what) in [
            (&udp_same_id, "the other protocol"),
            (&other_flow, "another flow"),
            (&other_sess, "another session"),
        ] {
            assert!(!flow.end().is_ended(), "{what} goes on");
        }
        assert_eq!(live.end(session, 1, ProtocolKind::Tcp), 0, "told once");
        assert_eq!(
            live.end(session, 9, ProtocolKind::Tcp),
            0,
            "a flow not carried"
        );
        assert_eq!(live.end(session, 1, ProtocolKind::Udp), 1);
        assert!(udp_same_id.end().is_ended());
    }

    /// A flow is held until its guard drops, and only its own guard removes
    /// it: two registrations under one key are two flows.
    #[test]
    fn a_flow_is_held_until_its_guard_drops() {
        let live = registry();
        let session = ObjectId::new();
        let first = live.register(session, 7, FlowSide::Exit, ProtocolKind::Tcp, "a", 1);
        let second = live.register(session, 7, FlowSide::Origin, ProtocolKind::Tcp, "a", 1);
        assert!(live.holds(session, 7));
        drop(first);
        assert!(live.holds(session, 7), "the other registration stays");
        assert_eq!(live.end(session, 7, ProtocolKind::Tcp), 1);
        assert!(second.end().is_ended());
        drop(second);
        assert!(!live.holds(session, 7), "gone with its last guard");
        assert_eq!(live.end(session, 7, ProtocolKind::Tcp), 0);
    }

    /// A report names the session's flows at one side that are not ended, by
    /// flow id, with what each dials, at most [`MAX_FLOWS_PER_SESSION`].
    #[test]
    fn a_report_names_the_live_flows_of_one_side_and_is_bounded() {
        let live = registry();
        let (session, other_session) = (ObjectId::new(), ObjectId::new());
        let _b = live.register(session, 3, FlowSide::Exit, ProtocolKind::Udp, "dns", 53);
        let _a = live.register(session, 2, FlowSide::Exit, ProtocolKind::Tcp, "db", 5432);
        let ended = live.register(session, 4, FlowSide::Exit, ProtocolKind::Tcp, "x", 1);
        let _origin = live.register(session, 5, FlowSide::Origin, ProtocolKind::Tcp, "y", 2);
        let _foreign = live.register(other_session, 6, FlowSide::Exit, ProtocolKind::Tcp, "z", 3);
        live.end(session, 4, ProtocolKind::Tcp);
        assert!(ended.end().is_ended());

        let report = live.report(session, FlowSide::Exit);
        assert_eq!(
            report,
            vec![
                TunnelFlowReport {
                    flow_id: 2,
                    proto: ProtocolKind::Tcp,
                    dst_host: "db".into(),
                    dst_port: 5432,
                },
                TunnelFlowReport {
                    flow_id: 3,
                    proto: ProtocolKind::Udp,
                    dst_host: "dns".into(),
                    dst_port: 53,
                },
            ]
        );

        let many = ObjectId::new();
        let guards: Vec<LiveFlow> = (0..=MAX_FLOWS_PER_SESSION as u32)
            .map(|f| live.register(many, f, FlowSide::Exit, ProtocolKind::Tcp, "h", 1))
            .collect();
        let report = live.report(many, FlowSide::Exit);
        assert_eq!(report.len(), MAX_FLOWS_PER_SESSION);
        assert_eq!(
            report.last().map(|f| f.flow_id),
            Some(MAX_FLOWS_PER_SESSION as u32 - 1)
        );
        drop(guards);
        assert!(live.report(many, FlowSide::Exit).is_empty());
    }
}
