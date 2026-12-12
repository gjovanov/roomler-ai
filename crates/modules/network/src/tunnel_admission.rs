// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4574 — the one rule that admits a tunnel client.
//!
//! Every path that asks whether a tunnel client may act asks [`admission`]
//! about the client's row, with the generation of the token it holds:
//! - the `/ws?role=tunnel-client` upgrade, which decides whether the socket
//!   starts ([`crate::tunnel::ws_upgrade_tunnel_client`]), with the token it
//!   is handed;
//! - the 60 s check, on every tick while the socket is open
//!   (`tunnel::spawn_revocation_check`), each `rc:tunnel.open` on the socket
//!   (`tunnel::open_refusal`) and each forward request on it
//!   (`tunnel::forward_rows`), with the token the upgrade admitted the socket
//!   with;
//! - the client's HTTP routes, the renewal and the agent roster
//!   (`routes::tunnel::accepted_tunnel_client`), with the request's token.
//!
//! The rule is the row's ([`refusal`]) and its owner's membership: a tunnel
//! client acts for its owner, so it is admitted only while its owner is a
//! member of its org (FR-163).
//!
//! It lives in `network`, beside the socket and the routes it admits: every
//! caller is this module's, and the generation test it reuses as it is,
//! [`generation_refusal`], is fleet's, which the `network → fleet` edge of the
//! module DAG reaches.

use roomler_ai_mod_fleet::auth_agent::generation_refusal;
use roomler_ai_remote_control::models::{AgentStatus, TunnelClient};
use roomler_ai_services::dao::{base::DaoResult, tenant::TenantDao};

/// Why a tunnel client's row refuses a token. [`Refusal::reason`] is what the
/// client is told: in the `rc:tunnel.revoked` of the upgrade and the 60 s check,
/// in the `origin_revoked` error that refuses an open and in the HTTP routes' 401.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The row is deleted. Checked first, so a deleted client is told so
    /// whatever its status and its generation say.
    Deleted,
    /// The row is live and quarantined.
    Quarantined,
    /// The row is live and unenrolled.
    Unenrolled,
    /// The row is live, `Online` or `Offline`, and the token is not of
    /// the row's generation: [`generation_refusal`]'s reason, as it is.
    Generation(&'static str),
}

impl Refusal {
    /// What the client is told: in `rc:tunnel.revoked`, in an open's
    /// `origin_revoked` and in a 401.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Deleted => "tunnel client has been deleted",
            Self::Quarantined => "tunnel client is quarantined",
            Self::Unenrolled => "tunnel client is unenrolled",
            Self::Generation(reason) => reason,
        }
    }
}

/// Why [`admission`] refuses a token: the row's [`Refusal`], or its owner's
/// membership. [`NotAdmitted::reason`] is what the client is told, where
/// [`Refusal::reason`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAdmitted {
    /// The row refuses the token ([`refusal`]).
    Row(Refusal),
    /// FR-163 — the row admits the token, and the client's owner
    /// (`owner_user_id`) is not a member of the client's org.
    OwnerNotMember,
}

impl NotAdmitted {
    /// What the client is told: the row's reason, or the owner's.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Row(refusal) => refusal.reason(),
            Self::OwnerNotMember => "tunnel client's owner is not a member of its organization",
        }
    }
}

/// FR-163 — the rule every path asks. A token is admitted while the client's
/// row admits it ([`refusal`]) and the client's owner is a member of the
/// client's org, read at each call: a tunnel client acts for its owner. A row
/// that refuses the token is answered [`NotAdmitted::Row`], whatever the
/// membership; a row that admits it, with an owner who is not a member,
/// [`NotAdmitted::OwnerNotMember`], with one INFO line naming the owner.
/// `Err` when the membership could not be read: each path answers that as it
/// answers a row it could not read.
pub async fn admission(
    tenants: &TenantDao,
    client: &TunnelClient,
    admitted_gen: u32,
    enforced: bool,
) -> DaoResult<Option<NotAdmitted>> {
    if let Some(refusal) = refusal(client, admitted_gen, enforced) {
        return Ok(Some(NotAdmitted::Row(refusal)));
    }
    let member = tenants
        .is_member(client.tenant_id, client.owner_user_id)
        .await?;
    let refused = owner_refusal(member);
    if refused.is_some() {
        tracing::info!(
            tunnel_client_id = %client.id.unwrap_or_default(), owner = %client.owner_user_id,
            tenant = %client.tenant_id, cause = "member_removed",
            "tunnel client refused: its owner is not a member of its organization"
        );
    }
    Ok(refused)
}

/// The owner's half of [`admission`], over the membership's answer.
fn owner_refusal(owner_is_member: bool) -> Option<NotAdmitted> {
    (!owner_is_member).then_some(NotAdmitted::OwnerNotMember)
}

/// The rule: whether `client`'s row admits a token of generation
/// `admitted_gen`, a socket's or an HTTP request's. `None` admits it.
/// `enforced` is `rc.token_generation_check`, the generation test's kill
/// switch.
///
/// A row admits a token while it is live, its status is `Online` or
/// `Offline`, and the token's generation is the row's.
pub fn refusal(client: &TunnelClient, admitted_gen: u32, enforced: bool) -> Option<Refusal> {
    refusal_parts(
        client.deleted_at.is_some(),
        client.status,
        client.token_gen,
        admitted_gen,
        enforced,
    )
}

/// The rule over just the fields it reads, split out so the table below can
/// drive it, as `auth_agent::refusal_reason_parts` is: `TunnelClient` has no
/// constructor, and a struct literal in a test breaks whenever the model gains
/// a field.
fn refusal_parts(
    deleted: bool,
    status: AgentStatus,
    row_gen: u32,
    admitted_gen: u32,
    enforced: bool,
) -> Option<Refusal> {
    if deleted {
        return Some(Refusal::Deleted);
    }
    // Every status by name, so a status added to `AgentStatus` does not
    // compile here until it has an answer.
    match status {
        AgentStatus::Online | AgentStatus::Offline => {}
        AgentStatus::Quarantined => return Some(Refusal::Quarantined),
        AgentStatus::Unenrolled => return Some(Refusal::Unenrolled),
    }
    // A tunnel client does not rotate (FR-155).
    generation_refusal(admitted_gen, row_gen, false, enforced).map(Refusal::Generation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentStatus::{Offline, Online, Quarantined, Unenrolled};

    const EVERY_STATUS: [AgentStatus; 4] = [Online, Offline, Quarantined, Unenrolled];

    /// `(row_gen, admitted_gen)` pairs whose two generations are equal: both at
    /// 0, and both at a later generation.
    const EQUAL: [(u32, u32); 2] = [(0, 0), (3, 3)];

    /// Pairs whose two generations differ: the row's above the socket's, and
    /// the socket's above the row's.
    const UNEQUAL: [(u32, u32); 2] = [(1, 0), (0, 1)];

    fn every_generation_pair() -> impl Iterator<Item = (u32, u32)> {
        EQUAL.into_iter().chain(UNEQUAL)
    }

    /// One row of the table: every input to one answer.
    fn answer(
        deleted: bool,
        status: AgentStatus,
        (row_gen, admitted_gen): (u32, u32),
        enforced: bool,
    ) -> Option<Refusal> {
        refusal_parts(deleted, status, row_gen, admitted_gen, enforced)
    }

    /// The generation refusal, in fleet's words.
    fn generation() -> Refusal {
        Refusal::Generation(
            generation_refusal(0, 1, false, true)
                .expect("fleet refuses a generation not the row's"),
        )
    }

    #[test]
    fn a_deleted_row_refuses_whatever_its_status_generation_and_switch_say() {
        for status in EVERY_STATUS {
            for gens in every_generation_pair() {
                for enforced in [true, false] {
                    assert_eq!(
                        answer(true, status, gens, enforced),
                        Some(Refusal::Deleted),
                        "deleted, {status:?}, (row, socket) generations {gens:?}, switch {enforced}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_live_row_refuses_every_status_but_online_and_offline() {
        for (status, want) in [
            (Quarantined, Refusal::Quarantined),
            (Unenrolled, Refusal::Unenrolled),
        ] {
            for gens in every_generation_pair() {
                for enforced in [true, false] {
                    assert_eq!(
                        answer(false, status, gens, enforced),
                        Some(want),
                        "live, {status:?}, (row, socket) generations {gens:?}, switch {enforced}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_online_or_offline_row_admits_a_socket_of_its_own_generation_only() {
        for status in [Online, Offline] {
            for gens in EQUAL {
                for enforced in [true, false] {
                    assert_eq!(
                        answer(false, status, gens, enforced),
                        None,
                        "live, {status:?}, (row, socket) generations {gens:?}, switch {enforced}"
                    );
                }
            }
            for gens in UNEQUAL {
                assert_eq!(
                    answer(false, status, gens, true),
                    Some(generation()),
                    "live, {status:?}, (row, socket) generations {gens:?}, switch on"
                );
            }
        }
    }

    #[test]
    fn the_switch_off_admits_a_socket_of_any_generation() {
        for status in [Online, Offline] {
            for gens in UNEQUAL {
                assert_eq!(
                    answer(false, status, gens, false),
                    None,
                    "live, {status:?}, (row, socket) generations {gens:?}, switch off"
                );
            }
        }
    }

    /// FR-163 — a row the rule admits is refused while its owner is not a
    /// member of its org, and admitted while they are.
    #[test]
    fn an_admitted_row_is_refused_while_its_owner_is_not_a_member() {
        assert_eq!(owner_refusal(true), None);
        assert_eq!(owner_refusal(false), Some(NotAdmitted::OwnerNotMember));
        let generation = generation_refusal(0, 1, false, true).expect("a generation not the row's");
        let rows = [
            Refusal::Deleted,
            Refusal::Quarantined,
            Refusal::Unenrolled,
            Refusal::Generation(generation),
        ];
        let owner = NotAdmitted::OwnerNotMember.reason();
        for row in rows {
            assert_eq!(NotAdmitted::Row(row).reason(), row.reason(), "{row:?}");
            assert_ne!(row.reason(), owner, "{row:?}");
        }
    }

    #[test]
    fn each_refusal_says_its_own_reason_and_the_generation_says_fleets() {
        let own =
            [Refusal::Deleted, Refusal::Quarantined, Refusal::Unenrolled].map(Refusal::reason);
        for (i, reason) in own.iter().enumerate() {
            assert!(!reason.is_empty(), "{reason:?}");
            assert!(!own[i + 1..].contains(reason), "{reason:?} is said once");
        }
        let fleet = generation_refusal(0, 1, false, true).expect("a generation not the row's");
        assert_eq!(Refusal::Generation(fleet).reason(), fleet);
        assert!(!own.contains(&fleet), "{fleet:?}");
    }
}
