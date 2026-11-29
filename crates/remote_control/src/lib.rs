// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomler-ai-remote-control` — TeamViewer-style remote desktop subsystem for Roomler AI.
//!
//! This crate is signaling and state-management only. It never touches video
//! frames or input events; those flow over a direct WebRTC PeerConnection
//! between the controller browser and the native agent.
//!
//! Module map:
//!
//! - [`clock`]       — #4637: an `Instant` before now, as a timer seed or an age cutoff
//! - [`connect_code`] — FR-52: the dictatable handle an outsider names a device by
//! - [`session`]     — session state machine (Pending → AwaitingConsent → Active → Closed)
//! - [`signaling`]   — `rc:*` WebSocket message types and dispatch
//! - [`consent`]     — controller-requested-control consent flow
//! - [`permissions`] — per-session capability bitfield (input, clipboard, files, audio)
//! - [`turn_creds`]  — short-lived TURN credentials (HMAC over coturn shared secret)
//! - [`turn_url`]    — port-correct TURN URL parsing + transport-variant expansion
//! - [`audit`]       — write-side of the remote_audit collection
//! - [`models`]      — Mongo-backed entities (Agent, RemoteSession, RemoteAuditEvent)
//! - [`error`]       — unified error type
//!
//! This crate intentionally does NOT depend on the mediasoup crate:
//! `roomler-ai-mod-conference` is the only one that does. The agent Hub that
//! drives these sessions left this crate for `roomler-ai-mod-fleet` in FR-69
//! P5a.

// P3e Phase 3: `audit` (the Mongo-backed DAO) is SERVER-only — no agent-side
// crate names it — and, with `error`'s `Mongo` variant behind the same gate,
// it is the only production code in this crate that touches the mongodb
// driver. Gating it keeps the driver (and ~40 transitive crates) out of every
// agent/CLI/tray/derp-relay binary; `server` is a default feature, so
// api/services/tests are unchanged, and agent-side consumers opt out with
// `default-features = false`. (`hub`, the server-side session hub, sat beside
// it until FR-69 P5a moved it to the fleet module.)
#[cfg(feature = "server")]
pub mod audit;
/// #4637 — an `Instant` some time before now without the panic: the seed and
/// the cutoff forms that the agent, tunnel-core and the server share. Outside
/// `server` on purpose: the agent side is who needs it.
pub mod clock;
pub mod connect_code;
pub mod consent;
pub mod derp_frame;
pub mod derp_ticket;
pub mod error;
/// FR-22 Part 5 — how far a control socket's hand-over may go: the word the
/// device's key, the server's setting and `rc:agent.handover` all hold.
pub mod handover;
pub mod models;
pub mod permissions;
pub mod serde_helpers;
/// FR-101 P1b — how an agent or the CLI reaches its server: over TLS.
pub mod server_url;
pub mod session;
/// FR-102 P3b — the setup wizard's opt-in diagnostics: the one record of
/// `POST /api/setup/diagnostics` and the vocabularies both ends check.
pub mod setup_diagnostics;
pub mod signaling;
pub mod turn_creds;
/// FR-115 P4b — coturn's per-allocation totals, read by the cluster's
/// collector and by a PoP's `derp-relay` alike.
pub mod turn_stats;
pub mod turn_url;
/// #3656 — where a native client's credential travels on an upgrade, read by
/// the server, the regional relay and both clients alike.
pub mod upgrade_auth;
pub mod worker_pick;
/// FR-22 P5a — what a control socket's close frame says when the socket was
/// a hand-over probe that was not used. The agent writes it, the server reads it.
pub mod ws_close;

pub use error::{Error, Result};
pub use models::{Agent, AgentStatus, RemoteSession, SessionPhase};
pub use permissions::Permissions;
pub use signaling::{ClientMsg, ServerMsg};
