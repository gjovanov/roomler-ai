// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use bson::{DateTime, doc, oid::ObjectId};
use mongodb::Database;
use roomler_ai_remote_control::models::{AgentStatus, OsKind, TunnelClient};

use super::base::{BaseDao, DaoError, DaoResult, PaginatedResult, PaginationParams};

pub struct TunnelClientDao {
    pub base: BaseDao<TunnelClient>,
    /// The same rows, read on the primary: an overlay join's check of its
    /// owner after its write ([`Self::find_any_in_tenant_on_the_primary`]).
    on_the_primary: BaseDao<TunnelClient>,
}

/// Which tunnel-client row a re-enrollment may write (#3328). The enroll
/// route decides it, before the enrollment token is spent; the write holds it
/// again, so a removal that lands between the two is not undone by an
/// enrollment that was never allowed to undo one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviveScope {
    /// The owner re-enrolling their own client: the row, only while it is live
    /// and theirs.
    LiveOwnedBy(ObjectId),
    /// A holder of `MANAGE_AGENTS`, the reviver: the row, live or removed. A
    /// REMOVED row comes back as the reviver's (`owner_user_id`): its new token
    /// acts for them, and a client whose owner left the org must not come back
    /// owned by someone who is not a member. A LIVE row keeps its owner.
    LiveOrRemoved(ObjectId),
}

/// What [`TunnelClientDao::claim`] did (FR-159). The update matches only
/// while the row holds no `instance_id`, so when it matches nothing the row is
/// read again to tell why.
#[derive(Debug)]
pub enum Claim {
    /// The row held no install and was in scope: revived, and it now holds
    /// the install's id.
    Claimed(TunnelClient),
    /// The same install claimed it first (one config enrolling twice at once,
    /// with two tokens): revived within the scope, as a row found by that id
    /// is. Not a new row: the unique index on `instance_id` would refuse it.
    Revived(TunnelClient),
    /// Another install claimed it first. Nothing was written: this install
    /// gets a row of its own.
    TakenByAnother,
    /// The row left the scope the route decided (removed since, say), and no
    /// install holds it. Nothing was written: the route refuses it, as a
    /// revival that lost its scope is refused.
    OutOfScope,
}

impl TunnelClientDao {
    pub fn new(db: &Database) -> Self {
        Self {
            base: BaseDao::new(db, TunnelClient::COLLECTION),
            on_the_primary: BaseDao::on_the_primary(db, TunnelClient::COLLECTION),
        }
    }

    /// A new row. An FR-159 client passes its `instance_id` as `machine_id`
    /// too: unique under the `machine_id` index, a value no older client
    /// sends, and so a row no legacy hash ever finds.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        tenant_id: ObjectId,
        owner_user_id: ObjectId,
        name: String,
        machine_id: String,
        instance_id: Option<String>,
        os: OsKind,
        client_version: String,
    ) -> DaoResult<TunnelClient> {
        let now = DateTime::now();
        let client = TunnelClient {
            id: None,
            tenant_id,
            owner_user_id,
            name,
            display_name: None,
            tags: Vec::new(),
            name_admin_set: false,
            machine_id,
            instance_id,
            os,
            client_version,
            status: AgentStatus::Offline,
            last_seen_at: now,
            created_at: now,
            updated_at: now,
            deleted_at: None,
            // FR-103 — only a removal advances it.
            token_gen: 0,
        };
        let id = self.base.insert_one(&client).await?;
        self.base.find_by_id(id).await
    }

    /// Locate a tunnel client by `(tenant_id, machine_id)` regardless
    /// of soft-delete state. Mirrors `AgentDao::find_by_tenant_and_machine`
    /// — the unique index covers soft-deleted rows, so the enroll path
    /// calls this first and rehydrates instead of failing with E11000.
    pub async fn find_by_tenant_and_machine(
        &self,
        tenant_id: ObjectId,
        machine_id: &str,
    ) -> DaoResult<Option<TunnelClient>> {
        self.base
            .find_one(doc! {
                "tenant_id": tenant_id,
                "machine_id": machine_id,
            })
            .await
    }

    /// FR-159 — the row an install's own id holds, live or removed, as
    /// [`Self::find_by_tenant_and_machine`] reads the legacy hash: the unique
    /// `(tenant_id, instance_id)` index covers removed rows too, so a removed
    /// client is revived in place, never inserted again.
    pub async fn find_by_tenant_and_instance(
        &self,
        tenant_id: ObjectId,
        instance_id: &str,
    ) -> DaoResult<Option<TunnelClient>> {
        self.base
            .find_one(doc! {
                "tenant_id": tenant_id,
                "instance_id": instance_id,
            })
            .await
    }

    /// Refresh at re-enrollment, within `scope`: clear `deleted_at`, refresh
    /// os / client_version, bump `updated_at`. Returns the updated row so the
    /// caller can mint a fresh tunnel-client token, or `None` when the row is
    /// no longer in `scope` — removed since the route decided, say — and then
    /// nothing is written (#3328).
    ///
    /// `name` refreshes ONLY while `name_admin_set` is unset — same
    /// rehydrate-clobber protection as `AgentDao::rehydrate`. `token_gen`,
    /// `status` and an admin's name and labels are left alone (a re-enrollment
    /// lifts no quarantine, #4671), and so is the owner, except that a REMOVED
    /// row a device manager revives becomes theirs ([`ReviveScope::LiveOrRemoved`]).
    ///
    /// One update, a pipeline, so the write itself reads whether the row is
    /// removed: a removal or a revival that lands after the route's read can
    /// neither hand a live client to the reviver nor leave a revived one with
    /// its old owner. The strings the request sent are `$literal`s, never
    /// read as field paths.
    pub async fn rehydrate(
        &self,
        client_id: ObjectId,
        name: &str,
        os: OsKind,
        client_version: &str,
        scope: ReviveScope,
    ) -> DaoResult<Option<TunnelClient>> {
        self.revive(client_id, name, os, client_version, scope, None)
            .await
    }

    /// FR-159 — claim a row no install holds yet for the install
    /// `instance_id`: [`Self::rehydrate`] within `scope`, and the row takes the
    /// id in the same update, which matches only while the row holds none. It
    /// never writes `machine_id`, because the row's overlay node is keyed by
    /// it, and it moves no `token_gen` (D3): the token comes at the row's
    /// generation, as every re-enrollment's does.
    ///
    /// An update that matched nothing is told apart by reading the row again
    /// ([`Claim`]).
    pub async fn claim(
        &self,
        client_id: ObjectId,
        instance_id: &str,
        name: &str,
        os: OsKind,
        client_version: &str,
        scope: ReviveScope,
    ) -> DaoResult<Claim> {
        if let Some(row) = self
            .revive(
                client_id,
                name,
                os,
                client_version,
                scope,
                Some(instance_id),
            )
            .await?
        {
            return Ok(Claim::Claimed(row));
        }
        let held = match self.base.find_by_id(client_id).await {
            Ok(row) => row.instance_id,
            Err(DaoError::NotFound) => return Ok(Claim::OutOfScope),
            Err(e) => return Err(e),
        };
        Ok(match held.as_deref() {
            // The same install claimed it first: the row is this install's,
            // revived within the scope as a row found by its id is.
            Some(held) if held == instance_id => self
                .rehydrate(client_id, name, os, client_version, scope)
                .await?
                .map_or(Claim::OutOfScope, Claim::Revived),
            Some(_) => Claim::TakenByAnother,
            // No install holds it, so the scope is what no longer held.
            None => Claim::OutOfScope,
        })
    }

    /// The update [`Self::rehydrate`] documents. With `claim`, the row also
    /// takes that install's id in the same update, which then matches only
    /// while the row holds none.
    async fn revive(
        &self,
        client_id: ObjectId,
        name: &str,
        os: OsKind,
        client_version: &str,
        scope: ReviveScope,
        claim: Option<&str>,
    ) -> DaoResult<Option<TunnelClient>> {
        let os_bson = bson::to_bson(&os).unwrap_or(bson::Bson::Null);
        let mut set = doc! {
            "os": { "$literal": os_bson },
            "client_version": { "$literal": client_version },
            "updated_at": DateTime::now(),
            "deleted_at": bson::Bson::Null,
        };
        let mut filter = match scope {
            // `deleted_at: null` (null OR absent), as every live read here.
            ReviveScope::LiveOwnedBy(owner) => doc! {
                "_id": client_id,
                "deleted_at": null,
                "owner_user_id": owner,
            },
            ReviveScope::LiveOrRemoved(reviver) => {
                // Read before this stage writes `deleted_at`: a stage's
                // expressions all see the row as it was.
                let live = doc! { "$eq": [{ "$ifNull": ["$deleted_at", bson::Bson::Null] }, bson::Bson::Null] };
                set.insert(
                    "owner_user_id",
                    doc! { "$cond": [live, "$owner_user_id", reviver] },
                );
                doc! { "_id": client_id }
            }
        };
        if let Some(instance_id) = claim {
            // `null` is null OR absent: an unclaimed row has no field at all
            // (`skip_serializing_if`), and nothing ever writes it null.
            filter.insert("instance_id", bson::Bson::Null);
            set.insert("instance_id", doc! { "$literal": instance_id });
        }
        let matched = self
            .base
            .collection()
            .update_one(filter, vec![doc! { "$set": set }])
            .await?
            .matched_count;
        if matched == 0 {
            return Ok(None);
        }
        self.base
            .update_one(
                doc! { "_id": client_id, "name_admin_set": { "$ne": true } },
                doc! { "$set": { "name": name } },
            )
            .await?;
        self.base.find_by_id(client_id).await.map(Some)
    }

    pub async fn list_for_tenant(
        &self,
        tenant_id: ObjectId,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<TunnelClient>> {
        self.base
            .find_paginated(
                doc! { "tenant_id": tenant_id, "deleted_at": null },
                Some(doc! { "created_at": -1, "_id": -1 }),
                params,
            )
            .await
    }

    /// Every non-tombstoned tunnel client in the tenant, unpaginated —
    /// mirrors `AgentDao::list_all_active_for_tenant` for the unified device
    /// list's in-memory compose.
    pub async fn list_all_active_for_tenant(
        &self,
        tenant_id: ObjectId,
    ) -> DaoResult<Vec<TunnelClient>> {
        self.base
            .find_many(doc! { "tenant_id": tenant_id, "deleted_at": null }, None)
            .await
    }

    /// Every tunnel client `owner_user_id` owns in the tenant, LIVE AND
    /// REMOVED, for the reader whose job includes the tombstones: the end of
    /// that person's org membership (`roomler-ai-mod-network`'s
    /// `membership`), which removes the live ones and releases an overlay
    /// lease a removed one still holds. Never for an admin route or a write.
    pub async fn list_owned_in_tenant(
        &self,
        tenant_id: ObjectId,
        owner_user_id: ObjectId,
    ) -> DaoResult<Vec<TunnelClient>> {
        self.base
            .find_many(
                doc! { "tenant_id": tenant_id, "owner_user_id": owner_user_id },
                Some(doc! { "_id": 1 }),
            )
            .await
    }

    /// S5 — active (non-tombstoned) tunnel clients in the tenant, for
    /// the plan cap check at enrollment.
    pub async fn count_active_for_tenant(&self, tenant_id: ObjectId) -> DaoResult<u64> {
        self.base
            .count(doc! { "tenant_id": tenant_id, "deleted_at": null })
            .await
    }

    /// The per-client lookup every admin route wants: this id, this tenant,
    /// and LIVE. A removed client is `NotFound` here exactly as it is absent
    /// from [`Self::list_for_tenant`] — the two disagreeing was #1829 (the
    /// #1821 hole, on this DAO): `PUT …/tunnel-client/{id}` renamed and
    /// re-tagged a tombstone, and a repeat `DELETE` re-ran the whole removal
    /// on it and re-stamped the removal time.
    ///
    /// There is deliberately no un-suffixed `find_in_tenant` any more: a
    /// caller chooses LIVE or [`Self::find_any_in_tenant`] by name, and the
    /// compiler asks the question of every future call site too.
    ///
    /// The predicate is `deleted_at: null` (null OR absent) — the one every
    /// live listing on this collection uses, so the two views agree by
    /// construction. The `tunnel_clients` unique index is unconditional (same
    /// re-enroll-rehydrates contract as `agents`), so no `$type: "null"`
    /// partial-index rule binds here; see `BaseDao::find_by_id_in_tenant`.
    pub async fn find_live_in_tenant(
        &self,
        tenant_id: ObjectId,
        client_id: ObjectId,
    ) -> DaoResult<TunnelClient> {
        self.base.find_by_id_in_tenant(tenant_id, client_id).await
    }

    /// The per-client lookup that also returns a TOMBSTONE — for the readers
    /// whose job is the tombstone, and nothing else: the callers of the
    /// tunnel-client admission rule (the socket's upgrade, its 60 s poll and
    /// each `rc:tunnel.open` in `network::tunnel`, and `accepted_tunnel_client`
    /// behind the client's own HTTP requests, FR-103). They read `deleted_at`
    /// to refuse a removed client with its reason: the socket sends the typed
    /// `rc:tunnel.revoked` the CLI logs and stops reconnecting on. With a LIVE
    /// lookup a removal would reach them as `Err(NotFound)` — the poll keeps
    /// the socket OPEN on an error (a Mongo blip must not revoke a healthy
    /// fleet), so a deleted client would never be kicked, and the connect
    /// path would drop the socket with no frame, leaving the CLI reconnecting
    /// forever against what reads as a network fault.
    ///
    /// Never for a write, never for an admin route — those are
    /// [`Self::find_live_in_tenant`].
    #[expect(
        clippy::disallowed_methods,
        reason = "the tunnel socket and a tunnel client's own requests must tell a removed client it was revoked"
    )]
    pub async fn find_any_in_tenant(
        &self,
        tenant_id: ObjectId,
        client_id: ObjectId,
    ) -> DaoResult<TunnelClient> {
        self.base
            .find_any_by_id_in_tenant(tenant_id, client_id)
            .await
    }

    /// [`Self::find_any_in_tenant`], read on the primary whatever the
    /// connection string prefers. For an overlay join's check of its owner
    /// after its write (#4674): it reads the row as the primary holds it, so a
    /// removal that tombstoned the row before the read is seen, and it must see
    /// a tombstone to release the node the join wrote. The agent's reader is
    /// `AgentDao::find_any_in_tenant_on_the_primary`.
    #[expect(
        clippy::disallowed_methods,
        reason = "an overlay join's check after its write releases its node when its tunnel client was removed"
    )]
    pub async fn find_any_in_tenant_on_the_primary(
        &self,
        tenant_id: ObjectId,
        client_id: ObjectId,
    ) -> DaoResult<TunnelClient> {
        self.on_the_primary
            .find_any_by_id_in_tenant(tenant_id, client_id)
            .await
    }

    /// The filter every ADMIN-driven setter below writes through: this row,
    /// in this tenant, and LIVE (#1829). The routes look the client up live
    /// first; this closes the window between that read and the write, and
    /// holds for a caller that never did the read ("a gate applies at every
    /// entry point, or it is a courtesy"). A tombstone matches nothing, so the
    /// setter reports `false` and the removal time it carries stays as it was.
    ///
    /// The DEVICE-written field (`touch_heartbeat`) keeps the plain by-id
    /// filter: its writer is the tunnel WS handler, which only runs after the
    /// connect-time check admitted a live row and whose poll re-reads the row
    /// before every heartbeat. `rehydrate` is the one write whose JOB is the
    /// tombstone (re-enrolment revives it) and keeps its own filter too.
    ///
    /// No socket writes `status` (#4553), and no route does once `create` wrote
    /// it `Offline`: only a write to the database sets another (#4671). A
    /// tunnel client's presence is derived from its live socket
    /// (`fleet::agent::derive_tunnel_client_presence`), never stored. With two
    /// pods a disconnect's write could land after the reconnect on the other.
    fn live_row(tenant_id: ObjectId, client_id: ObjectId) -> bson::Document {
        doc! { "_id": client_id, "tenant_id": tenant_id, "deleted_at": null }
    }

    /// Per plan §"What changed from v1" #4 — the WS handler polls this row every 60 s
    /// and closes the connection if `status` leaves `{Online, Offline}` (only a write to
    /// the database moves it, #4671). The 60 s lag is acceptable for v1; a Redis pub/sub
    /// fast-path is a 3-day add later if it bites in practice.
    pub async fn touch_heartbeat(&self, client_id: ObjectId) -> DaoResult<bool> {
        self.base
            .update_by_id(
                client_id,
                doc! { "$set": { "last_seen_at": DateTime::now() } },
            )
            .await
    }

    pub async fn rename(
        &self,
        tenant_id: ObjectId,
        client_id: ObjectId,
        name: &str,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, client_id),
                doc! { "$set": { "name": name, "name_admin_set": true } },
            )
            .await
    }

    /// Set/clear the friendly display label (display-only, like the agent's).
    pub async fn set_display_name(
        &self,
        tenant_id: ObjectId,
        client_id: ObjectId,
        display_name: Option<&str>,
    ) -> DaoResult<bool> {
        let update = match display_name {
            Some(v) => doc! { "$set": { "display_name": v } },
            None => doc! { "$unset": { "display_name": "" } },
        };
        self.base
            .update_one(Self::live_row(tenant_id, client_id), update)
            .await
    }

    /// Replace the client's whole tag list.
    pub async fn set_tags(
        &self,
        tenant_id: ObjectId,
        client_id: ObjectId,
        tags: &[String],
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, client_id),
                doc! { "$set": { "tags": tags.to_vec() } },
            )
            .await
    }

    pub async fn quarantine(&self, tenant_id: ObjectId, client_id: ObjectId) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, client_id),
                doc! { "$set": {
                    "status": bson::to_bson(&AgentStatus::Quarantined).unwrap(),
                    "updated_at": DateTime::now(),
                } },
            )
            .await
    }

    /// Tombstone a LIVE row. `deleted_at` is the removal time and is written
    /// once: a repeat on a tombstone matches nothing and reports `false`
    /// rather than re-stamping it. The route 404s a repeat `DELETE` before
    /// reaching here (#1829).
    /// FR-103: the same update advances `token_gen`, so every tunnel-client
    /// token minted before the removal is refused, including after the same
    /// laptop re-enrolls and revives the row (as `AgentDao::soft_delete`).
    pub async fn soft_delete(&self, tenant_id: ObjectId, client_id: ObjectId) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, client_id),
                doc! {
                    "$set": { "deleted_at": DateTime::now() },
                    "$inc": { "token_gen": 1 },
                },
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use mongodb::{
        Client,
        options::{ReadPreference, SelectionCriteria},
    };

    use super::*;

    /// An overlay join's check after its write reads its tunnel client's row
    /// on the primary whatever the connection string prefers (#4674), while
    /// every other reader keeps the handle's preference. The driver connects
    /// lazily: no server is needed to read where a handle reads.
    #[tokio::test]
    async fn a_join_check_reads_its_tunnel_client_on_the_primary() {
        let client = Client::with_uri_str(
            "mongodb://127.0.0.1:9/?readPreference=secondaryPreferred&w=majority",
        )
        .await
        .unwrap();
        let clients = TunnelClientDao::new(&client.database("tunnel_client_reads"));

        // The control: the shared handle prefers a secondary, as the
        // connection string says.
        assert!(
            matches!(
                clients.base.collection().selection_criteria(),
                Some(SelectionCriteria::ReadPreference(
                    ReadPreference::SecondaryPreferred { .. }
                ))
            ),
            "the shared handle reads {:?}",
            clients.base.collection().selection_criteria()
        );

        let check = clients.on_the_primary.collection();
        assert_eq!(check.name(), TunnelClient::COLLECTION);
        assert!(
            matches!(
                check.selection_criteria(),
                Some(SelectionCriteria::ReadPreference(ReadPreference::Primary))
            ),
            "the check reads {:?}",
            check.selection_criteria()
        );
    }

    /// FR-163 P2 — an access pass reads a forward's tunnel client row on the
    /// primary, whatever the connection string prefers, while the forward
    /// gate's read of it keeps its preference.
    #[tokio::test]
    async fn an_access_pass_reads_a_forwards_tunnel_client_on_the_primary() {
        let (db, count) = crate::dao::base::read_probe::database("tunnel_client_reads");
        let clients = TunnelClientDao::new(&db);
        let (tenant, client) = (ObjectId::new(), ObjectId::new());

        let read = clients
            .find_any_in_tenant_on_the_primary(tenant, client)
            .await;
        assert!(read.is_err(), "no server answers, so the read ran");
        assert_eq!(
            crate::dao::base::read_probe::asked(&count),
            0,
            "the pass's read went by the connection string's preference"
        );

        // The control: the gate's read goes by it.
        assert!(clients.find_any_in_tenant(tenant, client).await.is_err());
        assert!(
            crate::dao::base::read_probe::asked(&count) > 0,
            "the probe saw no read"
        );
    }
}
