// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! C-6 — cluster observability: the counters every rehome/fallback path
//! increments.
//!
//! Counters are process-local statics (per-pod by construction — exactly
//! the attribution we want; the operator queries each pod through the
//! LB's `?tid` pinning or the pod IPs directly).
//!
//! FR-69 P1b — the counters moved here with the cluster bus that bumps
//! them; the per-pod **snapshot** the `/api/cluster/status` route serves
//! stayed in the api crate, because it also reads module-owned counters and
//! registries (media rooms, the RC hub, the DERP registry). The api crate
//! re-exports everything here under its old `crate::cluster::metrics` path.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::ws::sub_probe::ProbeCounters;

/// rc `SessionRequest` misses answered with `agent_on_other_pod` (C-2).
pub static RC_REHOME_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Tunnel opens rejected with `agent_on_other_pod` (C-3).
pub static TUNNEL_REHOME_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Tunnel opens answered `agent_offline` (#4821): neither this pod's hub nor
/// another pod's presence record held the exit.
pub static TUNNEL_EXIT_OFFLINE_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Idle-agent nudges EXECUTED (WS cycled so both ends re-hash) (C-2).
pub static AGENT_NUDGE_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Bus RPCs that hit their deadline (owner presumed dead) (C-1).
pub static BUS_DEADLINE_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Media islands folded (claim lost / belt-era split resolution) (C-4).
pub static MEDIA_FOLD_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Joins served through the belt while the directory was unavailable —
/// each one accepted the split-brain risk for the outage window (C-4).
/// Bumped by the `conference` module; read by the cluster status snapshot.
pub static MEDIA_BELT_FALLBACK_TOTAL: AtomicU64 = AtomicU64::new(0);
/// `media:*` frames refused because their socket was over its limit
/// (`[meetings] media_frame_burst` / `media_frame_rate`). Bumped by the
/// `conference` module; read by the cluster status snapshot. Growth with no
/// flood behind it means the limit is cutting into real meetings.
pub static MEDIA_FRAMES_RATE_LIMITED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// DERP sockets closed for cluster convergence (C-5).
pub static DERP_REHOME_CLOSE_TOTAL: AtomicU64 = AtomicU64::new(0);
/// FR-19 — total bytes this pod has relayed over `/derp` (peer-to-peer WG
/// carrier that crossed the control plane). This is the quantity a peer relay
/// takes OFF the pod: when a tenant moves a pair onto `relay:org/udp`, that
/// pair's carrier no longer traverses `/derp`, so this counter's growth rate
/// falls for the moved traffic. ⚠️ `derp_registrations` must NOT fall with it —
/// the DERP floor is never torn down (§7); a falling registration count is a
/// regression, a falling BYTE rate is the win.
pub static DERP_BYTES_RELAYED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Split-evidence observations (rc hub-miss with fresh foreign record,
/// tunnel relay drop with foreign session record) (A2b).
pub static SPLIT_EVIDENCE_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Relay grants issued on a NON-default region (multi-region PoPs).
pub static RELAY_REGION_PICK_TOTAL: AtomicU64 = AtomicU64::new(0);
/// PR-1 rehome — cross-pod rc/tunnel misses resolved by MOVING THE
/// CONTROLLER (mis-keyed / stale / ambiguous dial): rehome reply sent,
/// agent nudge deliberately suppressed. The 2026-08-04 incident class.
pub static RC_REHOME_CONTROLLER_TOTAL: AtomicU64 = AtomicU64::new(0);
/// PR-1 rehome — owner-side nudge refusals (rc/tunnel/origin busy). A
/// persistently growing value = a parked-busy population that only
/// converges on idle; the deferred-fire follow-up feeds on this signal.
pub static AGENT_NUDGE_REFUSED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// PR-1 rehome — nudges suppressed by the cooldown cap (split evidence:
/// repeated convergence attempts are not converging).
pub static AGENT_NUDGE_STUCK_TOTAL: AtomicU64 = AtomicU64::new(0);
/// PR-2 — rc frames successfully relayed to the owner pod (cross-pod
/// sessions WORKING rather than converging; sustained growth means a
/// stable co-location gap worth investigating).
pub static RC_RELAY_TOTAL: AtomicU64 = AtomicU64::new(0);
/// C-5 — DERP rehomes suppressed by the attempts cap: a stable split a
/// rehome can't fix (the client keeps re-landing on the losing pod).
/// SPLIT EVIDENCE. Core's since P7b so the status snapshot reads every
/// counter from one place while the relay itself is the network module's.
pub static DERP_REHOME_STUCK_TOTAL: AtomicU64 = AtomicU64::new(0);
/// FR-115 P3b — session-slot claims Redis could not answer: the request fell
/// back to P3's count on the device's hub (or, external, ran uncounted).
pub static RC_SLOT_CLAIM_FAILED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// FR-115 P3b — session requests refused because every slot of the payer
/// (an org, or an account in no org) was held.
pub static RC_SLOT_FULL_TOTAL: AtomicU64 = AtomicU64::new(0);
/// FR-155 P1d — token rotations after whose commit a module's
/// `agent_credentials_rotated` hook answered an error. The new token was
/// answered, and the decision's audit row says `hook_failed`.
pub static CREDENTIAL_ROTATION_HOOK_FAILED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// FR-155 P1e — answers asked again that were given at their bound
/// (`REPLAY_WAIT_SECS` in the fleet module's `rotation_work`), before the
/// work of their commit marked its end.
pub static CREDENTIAL_ROTATION_REPLAY_UNSETTLED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// #3952 — each Redis subscriber's probe of its own connection
/// (`crate::ws::sub_probe`): probes sent, heard, missed and unknown, and the
/// deaf verdicts, each one a new subscription. On a Redis that answers,
/// `heard` keeps up with `sent` and `missed` and `deaf` stay 0.
pub static SUB_PROBE_FANOUT: ProbeCounters = ProbeCounters::new();
pub static SUB_PROBE_BUS: ProbeCounters = ProbeCounters::new();
pub static SUB_PROBE_TURN: ProbeCounters = ProbeCounters::new();

pub fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}
