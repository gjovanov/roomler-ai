// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use std::collections::HashMap;

use bson::{DateTime, Document, doc, oid::ObjectId};
use mongodb::Database;
use roomler_ai_remote_control::models::{
    AccessPolicy, Agent, AgentCaps, AgentStatus, DesiredConfig, DisplayInfo, EnrollingProgram,
    ExecAnchor, ExecPolicy, ExternalAccessPolicy, GuiWorkerBrief, InstallInfo, OsKind,
    PeerRelayPolicy, SshPolicy, TokenRotation,
};

use super::base::{BaseDao, DaoError, DaoResult, PaginatedResult, PaginationParams};

pub struct AgentDao {
    pub base: BaseDao<Agent>,
    /// The same rows, read on the primary: the token rotation's reads
    /// ([`Self::find_any_in_tenant_on_the_primary`]), and an access pass's
    /// ([`Self::find_live_in_tenant_on_the_primary`]).
    on_the_primary: BaseDao<Agent>,
}

/// FR-92 P7 — the slice of the agent row a heartbeat read BEFORE it wrote
/// ([`AgentDao::touch_heartbeat`]): what the device last said about keep
/// busy, and the name to denormalise into a history row.
#[derive(Debug, Clone)]
pub struct HeartbeatBefore {
    /// The previous stored brief; `None` = the device had not said (unknown,
    /// never "off").
    pub keep_busy: Option<roomler_ai_remote_control::models::KeepBusyBrief>,
    pub name: String,
    pub display_name: Option<String>,
}

impl HeartbeatBefore {
    /// The label the device list shows: the admin's friendly name, else the
    /// machine's.
    pub fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }
}

impl AgentDao {
    pub fn new(db: &Database) -> Self {
        Self {
            base: BaseDao::new(db, Agent::COLLECTION),
            on_the_primary: BaseDao::on_the_primary(db, Agent::COLLECTION),
        }
    }

    /// `install` is the enroll request's claim, already clamped by the route
    /// (FR-102 P3); `None` = the request did not say, stored as `unknown` so
    /// a row this code created can be told from one that predates it.
    ///
    /// `enrolling_program` (#3565) is the program that enrolled, already
    /// clamped by the route. The row takes no version: only its daemon's
    /// hello writes one ([`Self::update_hello`]).
    ///
    /// `access_policy` is the caller's, because what a NEW row starts on is the
    /// server's setting (`fleet::agent::new_device_policy`, #3357).
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        tenant_id: ObjectId,
        owner_user_id: ObjectId,
        name: String,
        machine_id: String,
        os: OsKind,
        enrolling_program: EnrollingProgram,
        agent_token_hash: String,
        install: Option<InstallInfo>,
        access_policy: AccessPolicy,
    ) -> DaoResult<Agent> {
        let agent = Self::new_row(
            tenant_id,
            owner_user_id,
            name,
            machine_id,
            os,
            enrolling_program,
            agent_token_hash,
            install,
            access_policy,
        );
        let id = self.base.insert_one(&agent).await?;
        self.base.find_by_id(id).await
    }

    /// FR-51 P2 — create a device that arrived on an EPHEMERAL enrollment
    /// key: same fresh row as [`Self::create`], stamped ephemeral with the
    /// key's TTL and the key's id. There is deliberately no rehydrate
    /// counterpart — an ephemeral enrollment must never revive or take over
    /// an existing row (FR-51 F1), so its caller treats a duplicate-key
    /// refusal as final.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_ephemeral(
        &self,
        tenant_id: ObjectId,
        owner_user_id: ObjectId,
        name: String,
        machine_id: String,
        os: OsKind,
        enrolling_program: EnrollingProgram,
        key_id: ObjectId,
        ttl_secs: Option<u64>,
        install: Option<InstallInfo>,
        access_policy: AccessPolicy,
    ) -> DaoResult<Agent> {
        let mut agent = Self::new_row(
            tenant_id,
            owner_user_id,
            name,
            machine_id,
            os,
            enrolling_program,
            String::new(),
            install,
            access_policy,
        );
        agent.ephemeral = true;
        agent.ephemeral_ttl_secs = ttl_secs;
        agent.enroll_key_id = Some(key_id);
        let id = self.base.insert_one(&agent).await?;
        self.base.find_by_id(id).await
    }

    /// The one place a fresh device row is shaped — both `create` paths call
    /// it, so a new `Agent` field is decided here exactly once.
    #[allow(clippy::too_many_arguments)]
    fn new_row(
        tenant_id: ObjectId,
        owner_user_id: ObjectId,
        name: String,
        machine_id: String,
        os: OsKind,
        enrolling_program: EnrollingProgram,
        agent_token_hash: String,
        install: Option<InstallInfo>,
        access_policy: AccessPolicy,
    ) -> Agent {
        let now = DateTime::now();
        Agent {
            id: None,
            tenant_id,
            owner_user_id,
            enrolled_by: Some(owner_user_id),
            name,
            display_name: None,
            tags: Vec::new(),
            name_admin_set: false,
            machine_id,
            // FR-51 — permanent unless the ENROLLMENT CREDENTIAL said
            // otherwise (`create_ephemeral` overrides these three from the
            // key; the request body must never be able to set them).
            ephemeral: false,
            ephemeral_ttl_secs: None,
            enroll_key_id: None,
            os,
            // FR-97 P0d — the hello reports it; enrolment never does.
            arch: None,
            arch_emulated: false,
            // #3565 — the daemon's hello reports it; an enrollment never does,
            // whichever program enrolled. Not reported yet until then.
            agent_version: None,
            // FR-27 — unknown until the device's first heartbeat, for the same
            // reason as the host key below: enrolment never reaches the machine.
            companion_version: None,
            keep_busy: None,
            // FR-55 P4 — the heartbeat reports the posture and the device
            // announces its sleeps; enrolment does neither.
            power: None,
            sleep: None,
            // Unknown until the device's first hello — enrolment does not
            // reach the machine, so there is nothing to record yet.
            ssh_host_pubkey: String::new(),
            // FR-100 P1a — and the device key is made on the device, at its
            // first hello.
            peer_auth_key: String::new(),
            agent_token_hash,
            // FR-103 — a new row starts at generation 0; a removal and a
            // token rotation (FR-155) advance it.
            token_gen: 0,
            token_exp: None,
            token_rotation: None,
            status: AgentStatus::Offline,
            last_seen_at: now,
            last_presence: None,
            warm_relay_endpoint: None,
            displays: Vec::new(),
            capabilities: AgentCaps::default(),
            // #3357 — the caller's. Only a row being created, or revived as
            // a new device, gets one here: `rehydrate` leaves a live known
            // machine's policy as it is.
            access_policy,
            // Fleet RPC off on a new device — enabling it is a deliberate
            // admin act, never a side effect of enrollment.
            exec_policy: ExecPolicy::default(),
            // FR-94 — and never anchored by enrolling: anchoring is its own
            // elevated, admin-issued act (`POST /api/agent/anchor`).
            exec_anchor: None,
            // FR-105 — published by the device's SYSTEM service, never here.
            ssh_service: None,
            // FR-104 — stamped by the enroll route once the row exists
            // (`record_enrollment`).
            enrolled_with_jti: None,
            // FR-102 P3 — the request's claim, or `unknown` when it made none.
            // Always `Some` on a row this code creates: `None` is reserved
            // for rows that predate the install trace.
            install: Some(install.unwrap_or_else(InstallInfo::unknown)),
            // #3565 — how the device was enrolled: the program and its version.
            enrolling_program: Some(enrolling_program),
            ssh_policy: SshPolicy::default(),
            peer_relay_policy: Default::default(),
            // FR-52 gate 2 closed, and NO connect code. A code is minted on
            // demand rather than at enrollment, so a fleet that never uses
            // this feature carries nothing for it — and until one exists the
            // device is simply unaddressable from outside the org.
            external_access_policy: Default::default(),
            connect_code: None,
            connect_code_rotated_at: None,
            // Nothing requested until an operator asks for something
            // (docs/remote-config.md). A freshly enrolled device must not
            // arrive carrying a config intent nobody wrote.
            desired_config: DesiredConfig::default(),
            // The device has never spoken, so it has said nothing. Distinct
            // from "it said nothing happened" — see `Agent::config_report`.
            config_report: None,
            key_rotation: None,
            key_rotation_report: None,
            overlay_identity: None,
            routes: Vec::new(),
            advertised_routes: Vec::new(),
            relay_home: None,
            relay_rtt: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        }
    }

    /// Locate an agent by `(tenant_id, machine_id)` regardless of soft-delete
    /// state. The unique index on this pair is unconditional, so a soft-deleted
    /// row still occupies the slot. The enroll path calls this to tell its
    /// three cases apart rather than failing with E11000: no row (create), a
    /// live row ([`Self::rehydrate`]) and a removed one ([`Self::revive`]).
    pub async fn find_by_tenant_and_machine(
        &self,
        tenant_id: ObjectId,
        machine_id: &str,
    ) -> DaoResult<Option<Agent>> {
        self.base
            .find_one(doc! {
                "tenant_id": tenant_id,
                "machine_id": machine_id,
            })
            .await
    }

    /// Refresh a LIVE agent row at re-enrollment time, for a device nobody
    /// removed (a lost token, a reinstall): update os and the enrolling
    /// program from the new enrollment payload, bump `updated_at`. Returns the updated row so
    /// the caller can issue a fresh agent token against it. Everything the
    /// device was allowed stays.
    ///
    /// Live only: `NotFound` when the row is a tombstone, which includes a
    /// removal that landed after the caller read the row live. This used to
    /// clear `deleted_at` by `_id` alone, so such a removal was undone and the
    /// device came back with every grant it held. A removed row comes back
    /// through [`Self::revive`], and only there.
    ///
    /// `name` is refreshed ONLY while `name_admin_set` is unset: machine-
    /// reported names keep flowing for never-renamed devices, but a re-enroll
    /// must not silently revert an admin rename (it used to — the rename
    /// route existed while every re-enroll clobbered its effect).
    ///
    /// `install` (FR-102 P3) is refreshed only when the re-enrolling request
    /// SAID how it was installed: a re-enroll by an agent from before P3, or
    /// a `roomlerd re-enroll` (which sends nothing), must not downgrade a
    /// known method to `unknown`.
    ///
    /// #3565: the row's version is left as it is. It is its daemon's own,
    /// written by its hello ([`Self::update_hello`]), whichever program
    /// enrolls the machine again. `enrolling_program` records the program of
    /// this enrollment instead.
    pub async fn rehydrate(
        &self,
        agent_id: ObjectId,
        name: &str,
        os: OsKind,
        enrolling_program: &EnrollingProgram,
        install: Option<&InstallInfo>,
    ) -> DaoResult<Agent> {
        let os_bson = bson::to_bson(&os).unwrap_or(bson::Bson::Null);
        let mut set = doc! {
            "os": os_bson,
            "enrolling_program": bson::to_bson(enrolling_program).unwrap_or(bson::Bson::Null),
            "updated_at": DateTime::now(),
        };
        if let Some(install) = install {
            set.insert(
                "install",
                bson::to_bson(install).unwrap_or(bson::Bson::Null),
            );
        }
        // `deleted_at: null` matches null or absent: the live predicate every
        // reader of this collection uses.
        let live = doc! { "_id": agent_id, "deleted_at": null };
        let matched = self
            .base
            .collection()
            .update_one(live.clone(), doc! { "$set": set })
            .await?
            .matched_count;
        if matched == 0 {
            return Err(DaoError::NotFound);
        }
        // Second, FILTERED update for the name half. Matching zero docs (an
        // admin-renamed row) is the intended no-op, not an error.
        let mut unrenamed = live;
        unrenamed.insert("name_admin_set", doc! { "$ne": true });
        self.base
            .update_one(unrenamed, doc! { "$set": { "name": name } })
            .await?;
        self.base.find_by_id(agent_id).await
    }

    /// Bring a REMOVED device's row back for a new enrollment of the same
    /// machine id, as a new device (#3627): the row becomes what
    /// [`Self::create`] makes from this request, and keeps only what identifies
    /// it and its history. Before, a revive cleared `deleted_at` and nothing
    /// else, so the row came back with everything the removed device had been
    /// allowed.
    ///
    /// Kept from the tombstone: `_id` (sessions, audits, logs and crash reports
    /// hang off it), `tenant_id` and `machine_id` (the unique key),
    /// `created_at` and `enrolled_by` (when and by whom the row was first
    /// enrolled), `token_gen` (FR-103: the removal advanced it, so every token
    /// minted before the removal stays refused), `desired_config.revision`
    /// (a counter, so the next save is one above every revision this row has
    /// used) and a `Quarantined` status (a restriction, not a grant: enrolling
    /// the machine again must not be the way to lift it). Everything else is a
    /// new enrollment's: the SSH, exec and access
    /// policies, the org-relay and External access approvals, the connect
    /// code, approved routes, the pending config, the key-rotation order, the
    /// owner (now `owner_user_id`, the enroller), labels, and what the removed
    /// device last reported. That holds by construction: the document is
    /// REPLACED with [`Self::new_row`]'s, so a field added to `Agent` later
    /// comes back at its new-enrollment default too, with no list here to
    /// forget it in. `access_policy` is the caller's, as for [`Self::create`]:
    /// what a new device starts on is the server's setting (#3357).
    ///
    /// The write is a compare-and-swap on THIS tombstone: `deleted_at` must
    /// still be the removal time the caller read. A concurrent revive (the row
    /// is live) or a revive followed by a second removal (a new removal time,
    /// a higher `token_gen`) makes it match nothing, and the answer is `None`:
    /// the caller reads the row again and decides again. A stale read can
    /// therefore never write a lower generation back.
    #[allow(clippy::too_many_arguments)]
    pub async fn revive(
        &self,
        tombstone: &Agent,
        owner_user_id: ObjectId,
        name: String,
        os: OsKind,
        enrolling_program: EnrollingProgram,
        install: Option<InstallInfo>,
        access_policy: AccessPolicy,
    ) -> DaoResult<Option<Agent>> {
        let (Some(id), Some(removed_at)) = (tombstone.id, tombstone.deleted_at) else {
            return Err(DaoError::Validation(
                "only a removed row with an id can be revived".to_string(),
            ));
        };
        // #3565: like a new row, a revived one has no version until its
        // daemon's hello reports one.
        let mut row = Self::new_row(
            tombstone.tenant_id,
            owner_user_id,
            name,
            tombstone.machine_id.clone(),
            os,
            enrolling_program,
            String::new(),
            install,
            access_policy,
        );
        row.id = Some(id);
        row.created_at = tombstone.created_at;
        row.enrolled_by = tombstone.enrolled_by;
        row.token_gen = tombstone.token_gen;
        row.desired_config.revision = tombstone.desired_config.revision;
        if tombstone.status == AgentStatus::Quarantined {
            row.status = AgentStatus::Quarantined;
        }
        let matched = self
            .base
            .collection()
            .replace_one(
                doc! {
                    "_id": id,
                    "tenant_id": tombstone.tenant_id,
                    "machine_id": &tombstone.machine_id,
                    "deleted_at": removed_at,
                },
                &row,
            )
            .await?
            .matched_count;
        if matched == 0 {
            return Ok(None);
        }
        self.base.find_by_id(id).await.map(Some)
    }

    /// FR-104 — record which enrollment token enrolled (or revived) this row.
    /// An `anchor: true` token may anchor exactly this device afterwards; a
    /// later enrollment with another token moves the binding to that one.
    pub async fn record_enrollment(&self, agent_id: ObjectId, jti: &str) -> DaoResult<bool> {
        self.base
            .update_by_id(agent_id, doc! { "$set": { "enrolled_with_jti": jti } })
            .await
    }

    pub async fn list_for_tenant(
        &self,
        tenant_id: ObjectId,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<Agent>> {
        self.base
            .find_paginated(
                doc! { "tenant_id": tenant_id, "deleted_at": null },
                Some(doc! { "created_at": -1, "_id": -1 }),
                params,
            )
            .await
    }

    /// FR-157 P2 — the org's live Macs that are online and whose screen
    /// worker's word (`capabilities.gui_worker.state`) is `state`, paged and
    /// ordered like [`Self::list_for_tenant`]. Online is the presence ledger
    /// (`last_presence`), as the overviews' `gui_workers` counts read it, so
    /// the filter names what they count online and never a word an offline
    /// row last said. [`GuiWorkerBrief::UNKNOWN`] names the Macs that sent no
    /// word, the rows the counts put under it; a word this build has never
    /// heard of is matched as the word it is.
    pub async fn list_online_macs_by_gui_worker(
        &self,
        tenant_id: ObjectId,
        state: &str,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<Agent>> {
        let word = if state == GuiWorkerBrief::UNKNOWN {
            // Absent or null, as `$ifNull` counts it, or the word itself.
            bson::Bson::Document(doc! { "$in": [bson::Bson::Null, GuiWorkerBrief::UNKNOWN] })
        } else {
            bson::Bson::String(state.to_string())
        };
        self.base
            .find_paginated(
                doc! {
                    "tenant_id": tenant_id,
                    "deleted_at": null,
                    // `OsKind::Macos` on the row.
                    "os": "macos",
                    "last_presence": "online",
                    "capabilities.gui_worker.state": word,
                },
                Some(doc! { "created_at": -1, "_id": -1 }),
                params,
            )
            .await
    }

    /// Every non-tombstoned device in the tenant, unpaginated.
    ///
    /// For whole-org operations (archiving revokes them all) rather than UI
    /// lists — those want [`Self::list_for_tenant`] and its pagination.
    pub async fn list_all_active_for_tenant(&self, tenant_id: ObjectId) -> DaoResult<Vec<Agent>> {
        self.base
            .find_many(doc! { "tenant_id": tenant_id, "deleted_at": null }, None)
            .await
    }

    /// FR-163 — the ids of every non-tombstoned device in the tenant, and
    /// nothing else of their rows: for a reader that needs only the ids (the
    /// remote module finding the pods that hold one of an org's devices). A
    /// projection over the raw document, as [`Self::enrollments_for_tenants`]
    /// reads.
    pub async fn live_ids_for_tenant(&self, tenant_id: ObjectId) -> DaoResult<Vec<ObjectId>> {
        use futures::TryStreamExt;
        let coll = self.base.collection().clone_with_type::<Document>();
        let mut cursor = coll
            .find(doc! { "tenant_id": tenant_id, "deleted_at": null })
            .projection(doc! { "_id": 1 })
            .await?;
        let mut out = Vec::new();
        while let Some(d) = cursor.try_next().await? {
            if let Ok(id) = d.get_object_id("_id") {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// FR-88 P1a — `(tenant_id, created_at)` of every device ever enrolled
    /// in any of `tenant_ids`, tombstones included: the activation view asks
    /// whether an org enrolled a device within a window, and a device that
    /// was later removed still answers yes. (An ephemeral row is hard-deleted
    /// by its reaper and is genuinely gone — that under-count is accepted.)
    /// A projection over the raw document, not the typed row: two fields per
    /// device is all the join needs.
    pub async fn enrollments_for_tenants(
        &self,
        tenant_ids: &[ObjectId],
    ) -> DaoResult<Vec<(ObjectId, DateTime)>> {
        use futures::TryStreamExt;
        if tenant_ids.is_empty() {
            return Ok(Vec::new());
        }
        let coll = self.base.collection().clone_with_type::<Document>();
        let mut cursor = coll
            .find(doc! { "tenant_id": { "$in": tenant_ids } })
            .projection(doc! { "_id": 0, "tenant_id": 1, "created_at": 1 })
            .await?;
        let mut out = Vec::new();
        while let Some(d) = cursor.try_next().await? {
            if let (Ok(tid), Ok(at)) = (d.get_object_id("tenant_id"), d.get_datetime("created_at"))
            {
                out.push((tid, *at));
            }
        }
        Ok(out)
    }

    /// S5 — active (non-tombstoned) devices in the tenant, for the plan
    /// device-cap check at enrollment.
    pub async fn count_active_for_tenant(&self, tenant_id: ObjectId) -> DaoResult<u64> {
        self.base
            .count(doc! { "tenant_id": tenant_id, "deleted_at": null })
            .await
    }

    /// The per-device lookup every per-agent route, write and session start
    /// wants: this id, this tenant, and LIVE. A removed device is `NotFound`
    /// here exactly as it is absent from [`Self::list_for_tenant`] — the two
    /// disagreeing was #1821: `GET …/agent/{id}` answered 200 with the whole
    /// tombstone, and every per-device write (config, policies, owner
    /// settings) landed on it, so a stale page could keep editing a device
    /// that no longer existed.
    ///
    /// There is deliberately no un-suffixed `find_in_tenant` any more: a
    /// caller chooses LIVE or [`Self::find_any_in_tenant`] by name, and the
    /// compiler asks the question of every future call site too.
    pub async fn find_live_in_tenant(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
    ) -> DaoResult<Agent> {
        self.base.find_by_id_in_tenant(tenant_id, agent_id).await
    }

    /// [`Self::find_live_in_tenant`], read on the primary whatever the
    /// connection string prefers. FR-163: an access pass decides on the
    /// device's allow-lists as it reads them.
    pub async fn find_live_in_tenant_on_the_primary(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
    ) -> DaoResult<Agent> {
        self.on_the_primary
            .find_by_id_in_tenant(tenant_id, agent_id)
            .await
    }

    /// The rows of `ids`, as the tunnel forward gate reads a forward's exit
    /// and device origin (`base.find_by_ids`: by id alone, a tombstone
    /// included), read on the primary whatever the connection string prefers.
    /// FR-163: an access pass decides a live forward's flows on them.
    pub async fn find_by_ids_on_the_primary(&self, ids: &[ObjectId]) -> DaoResult<Vec<Agent>> {
        self.on_the_primary.find_by_ids(ids).await
    }

    /// The per-device lookup that also returns a TOMBSTONE — for the readers
    /// whose job is the tombstone, and nothing else:
    ///
    /// * the revocation checks (`auth_agent`, the agent WS upgrade, DERP) read
    ///   `deleted_at` to tell a device *why* it is refused. The WS one sends
    ///   the typed `rc:goodbye AgentDeleted` the daemon exits 7 on — a plain
    ///   `NotFound` there would drop the socket and leave the device
    ///   reconnecting forever against what reads as a network fault;
    /// * an audit view of a removed device's history, where "removed" must
    ///   not mean "unauditable": `recording-`, `transfer-` and
    ///   `privacy-activity`, the device's `…/logs` and `…/crash`;
    /// * External access's re-read of its gates as a session opens
    ///   (`extauth::org_gates_open`). A removed device is its removal's to
    ///   end (`removal::kick`), not this read's, and a tombstone answering
    ///   here keeps a removal that raced the open from reading as a failed
    ///   read.
    ///
    /// Never for a write, never for a session start, never for a GET of the
    /// device itself — those are [`Self::find_live_in_tenant`].
    #[expect(
        clippy::disallowed_methods,
        reason = "a revocation must say why a removed device is refused, and an audit view reads a removed device"
    )]
    pub async fn find_any_in_tenant(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
    ) -> DaoResult<Agent> {
        self.base
            .find_any_by_id_in_tenant(tenant_id, agent_id)
            .await
    }

    /// [`Self::find_any_in_tenant`], read on the primary whatever the connection string
    /// prefers. For the token rotation (FR-155): its admission decides on the row's
    /// generation and last rotation as read, its update compares against the primary's
    /// row ([`Self::rotate_token`]), and after an update that matched nothing it reads
    /// the row again to say why. The agent socket's (P1c) and DERP's (P1d) registrations
    /// read it here, as do an answer asked again (P1e) and an overlay join's check of its
    /// owner after its write (#4674). Each read must see what the primary has applied.
    #[expect(
        clippy::disallowed_methods,
        reason = "the token rotation tells a removed device that it was removed, as the revocation checks do"
    )]
    pub async fn find_any_in_tenant_on_the_primary(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
    ) -> DaoResult<Agent> {
        self.on_the_primary
            .find_any_by_id_in_tenant(tenant_id, agent_id)
            .await
    }

    /// The filter every ADMIN-driven setter below writes through: this row,
    /// in this tenant, and LIVE (#1821). The routes look the device up live
    /// first; this closes the window between that read and the write, and
    /// holds for a caller that never did the read ("a gate applies at every
    /// entry point, or it is a courtesy"). A tombstone matches nothing, so the
    /// setter reports `false` and the removal time it carries stays as it was.
    ///
    /// The DEVICE-written fields (`record_config_report`, the key-rotation
    /// report, the overlay identity) deliberately keep the plain
    /// `{_id, tenant_id}` filter: their writer was already gated by
    /// `auth_agent`, and a report that races the removal is still what the
    /// host said — it is the server's own audit rows that settle a dispute.
    fn live_row(tenant_id: ObjectId, agent_id: ObjectId) -> Document {
        doc! { "_id": agent_id, "tenant_id": tenant_id, "deleted_at": null }
    }

    /// FR-43 P2c — refresh only the capability blob, mid-connection.
    ///
    /// Caps otherwise arrive once, in `rc:agent.hello`, which is too early for
    /// a macOS daemon: it must say hello immediately (being reachable before
    /// anyone logs in is the whole reason its half exists), while the GUI
    /// worker whose `permissions` it reports attaches later — or never, when
    /// nobody is logged in.
    ///
    /// ⚠️ Deliberately narrower than [`Self::update_hello`]: it touches
    /// `capabilities` and nothing else. A heartbeat is not a hello, and letting
    /// it rewrite `agent_version` / `displays` / `ssh_host_pubkey` would let a
    /// frequent message quietly restate things only a reconnect should.
    pub async fn update_capabilities(
        &self,
        agent_id: ObjectId,
        capabilities: &AgentCaps,
    ) -> DaoResult<bool> {
        let caps_bson = bson::to_bson(capabilities).unwrap_or(bson::Bson::Null);
        self.base
            .update_by_id(agent_id, doc! { "$set": { "capabilities": caps_bson } })
            .await
    }

    /// #3565: the one writer of the row's `agent_version`, from the daemon's
    /// own hello. An enrollment never writes it.
    ///
    /// #4685 — written only on a row that is live and not quarantined: the
    /// row a registration admits (the fleet module's `refusal_reason`). On a
    /// removed or quarantined row a hello writes nothing, its `Online` and its
    /// `conn_id` included, and answers `false`, as it does for a row that is
    /// gone. So a registration writes nothing on a row that its own read of
    /// the row, after the admit, then refuses.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_hello(
        &self,
        agent_id: ObjectId,
        agent_version: &str,
        displays: &[DisplayInfo],
        capabilities: &AgentCaps,
        advertised_routes: &[String],
        ssh_host_pubkey: &str,
        peer_auth_key: &str,
        arch: &str,
        arch_emulated: bool,
        conn_id: &str,
    ) -> DaoResult<bool> {
        let displays_bson = bson::to_bson(displays).unwrap_or(bson::Bson::Array(vec![]));
        let caps_bson = bson::to_bson(capabilities).unwrap_or(bson::Bson::Null);
        let advertised_bson = bson::to_bson(advertised_routes).unwrap_or(bson::Bson::Array(vec![]));
        // Written on EVERY hello, including when empty. A device that
        // switched SSH off, or downgraded to a build without it, must stop
        // advertising a key it no longer holds — leaving the old value would
        // have clients verifying against an identity that is gone.
        let mut set = doc! {
            "agent_version": agent_version,
            "displays": displays_bson,
            "capabilities": caps_bson,
            "advertised_routes": advertised_bson,
            "ssh_host_pubkey": ssh_host_pubkey,
            // FR-100 P1a — on every hello, the empty string included, for
            // the host key's reason: a rollback to a build without a device
            // key must not leave browsers expecting its signature.
            "peer_auth_key": peer_auth_key,
            "status": bson::to_bson(&AgentStatus::Online).unwrap(),
            "last_seen_at": DateTime::now(),
            // #2552 — the connection that wrote this hello: its teardown
            // writes `Offline` only while the row still names it
            // ([`Self::mark_offline_if_conn`]).
            "conn_id": conn_id,
        };
        // FR-97 P0d — the hardware does not change, so only a hello that
        // reports it writes it: a rollback to an agent predating the field
        // keeps the last value instead of erasing it.
        if !arch.is_empty() {
            set.insert("arch", arch);
            set.insert("arch_emulated", arch_emulated);
        }
        // #4704 — the row a registration admits ([`Self::admitted`]). Every
        // presence write that sets a `status` takes the same filter, so none
        // of them changes the `status` of a removed or a quarantined row,
        // and a hello's write is one of them.
        let admitted = Self::admitted(doc! { "_id": agent_id });
        // FR-55 P4 — a hello is the device awake again: whatever it last
        // said about going to sleep is over ([`Self::record_sleep`]).
        self.base
            .update_one(admitted, doc! { "$set": set, "$unset": { "sleep": "" } })
            .await
    }

    /// FR-55 P4 — the device said it is going to sleep (`rc:agent.sleeping`):
    /// record when, and its power posture, for the device lists to show why it
    /// is offline. Answers whether it wrote.
    ///
    /// Keyed by `conn_id` like [`Self::mark_offline_if_conn`], and for the same
    /// reason: only the connection that wrote the row's hello speaks for the
    /// device. A displaced connection's late notice matches nothing, so it can
    /// never mark a device that has already reconnected as asleep.
    pub async fn record_sleep(
        &self,
        agent_id: ObjectId,
        conn_id: &str,
        notice: &roomler_ai_remote_control::models::SleepNotice,
    ) -> DaoResult<bool> {
        // The posture at the moment of sleep is also the freshest one the
        // device has given, so it replaces the last heartbeat's.
        let power = bson::to_bson(&notice.power)?;
        let notice = bson::to_bson(notice)?;
        self.base
            .update_one(
                doc! { "_id": agent_id, "conn_id": conn_id },
                doc! { "$set": { "sleep": notice, "power": power } },
            )
            .await
    }

    /// #2552 — a connection's teardown: `Offline`, but only while the row
    /// still names `conn_id`, the connection that wrote its hello. A newer
    /// hello (a fast reconnect, on this pod or another) has written its own
    /// `conn_id`, so this late write matches nothing and the row stays
    /// `Online`, in whichever order the two writes land. Answers whether it
    /// wrote.
    ///
    /// ⚠️ A row this connection's hello never reached (that write is best
    /// effort) names some other `conn_id`, or none, and is left as it is:
    /// the presence sweep heals it from the heartbeat, as it heals the row a
    /// hard-killed pod leaves `Online`.
    pub async fn mark_offline_if_conn(&self, agent_id: ObjectId, conn_id: &str) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::admitted(doc! { "_id": agent_id, "conn_id": conn_id }),
                doc! {
                    "$set": {
                        "status": bson::to_bson(&AgentStatus::Offline).unwrap(),
                        "last_seen_at": DateTime::now(),
                    }
                },
            )
            .await
    }

    pub async fn mark_status(&self, agent_id: ObjectId, status: AgentStatus) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::admitted(doc! { "_id": agent_id }),
                doc! {
                    "$set": {
                        "status": bson::to_bson(&status).unwrap(),
                        "last_seen_at": DateTime::now(),
                    }
                },
            )
            .await
    }

    /// Refresh `last_seen_at` from a periodic agent heartbeat. Hello +
    /// mark_status touch the same field, but they only fire at session
    /// boundaries (connect / disconnect); without this method a long-
    /// lived but quiet agent stays at "last_seen = hello time" forever.
    /// 30 s heartbeat cadence on the agent keeps the field fresh enough
    /// that "agent online" can be defined as `last_seen_at > now - 90 s`.
    ///
    /// Phase A-1: also re-asserts `status: Online`. A heartbeat only
    /// arrives over a live registered WS, so Online is definitionally
    /// true — and this bounds any status-clobber race (a displaced
    /// handler's or a late reaper's wrongful `Offline`) to ≤30 s.
    ///
    /// #4704 — `Online` only on a row that is live and not quarantined
    /// ([`Self::admitted`]). A removed or a quarantined row keeps its
    /// `status` and takes every other field of the beat.
    ///
    /// FR-92 P7: hands back the row as it was BEFORE this beat
    /// ([`HeartbeatBefore`]), so the caller can derive a keep-busy edge from
    /// the previous brief against the new one: ONE `find_one_and_update` on
    /// a live row, two on any other. `None` = no row matched: the row is
    /// gone.
    pub async fn touch_heartbeat(
        &self,
        agent_id: ObjectId,
        warm_relay: Option<&str>,
        companion_version: Option<&str>,
        keep_busy: Option<&roomler_ai_remote_control::models::KeepBusyBrief>,
        power: Option<&roomler_ai_remote_control::models::PowerBrief>,
    ) -> DaoResult<Option<HeartbeatBefore>> {
        // C4 stage 2 — the standing warm allocation's relayed address rides
        // the same per-heartbeat write: stored pair-less so a peer can be
        // handed a dial target for this agent without waking its (possibly
        // captured) control WS; `$unset` while no leg is live so a stale
        // address can never be served.
        let mut set = doc! { "last_seen_at": DateTime::now() };
        let mut unset = Document::new();
        match warm_relay {
            Some(ep) => {
                set.insert("warm_relay_endpoint", ep);
            }
            None => {
                unset.insert("warm_relay_endpoint", "");
            }
        }
        // FR-27 — the companion version follows the same present/absent rule
        // as the warm leg, and for the same reason: a stale value is worse
        // than none. An agent that stops finding a companion (uninstalled, or
        // a probe that started failing) must clear the field rather than leave
        // the grid asserting a version that is no longer on the host.
        //
        // ⚠️ A PRE-FR-27 agent sends no field at all, which arrives here as
        // `None` and therefore `$unset` — correct, because such an agent also
        // never set it, so there is nothing to erase.
        match companion_version {
            Some(v) => {
                set.insert("companion_version", v);
            }
            None => {
                unset.insert("companion_version", "");
            }
        }
        // FR-92 P5b — keep busy, by the same present/absent rule: a device
        // that stops saying (an older build after a rollback, a supervised
        // Mac's daemon) must read as unknown, not as the last thing it said.
        match keep_busy.and_then(|b| bson::to_bson(b).ok()) {
            Some(b) => {
                set.insert("keep_busy", b);
            }
            None => {
                unset.insert("keep_busy", "");
            }
        }
        // FR-55 P4 — the power posture, by the same rule: an agent that stops
        // reporting it (a rollback to a pre-P4 build) reads as unknown.
        match power.and_then(|p| bson::to_bson(p).ok()) {
            Some(p) => {
                set.insert("power", p);
            }
            None => {
                unset.insert("power", "");
            }
        }
        // `update_one` would stamp this; a raw find-and-update must itself.
        set.insert("updated_at", DateTime::now());
        // #4704 — the first write takes `Online` with the other fields and
        // matches only a row a registration admits ([`Self::admitted`]): one
        // round trip on a live row. A row it does not match, removed or
        // quarantined, takes the other fields in a second write, which hands
        // back the row as it was too. A row that is gone matches neither.
        let mut online = set.clone();
        online.insert("status", bson::to_bson(&AgentStatus::Online).unwrap());
        let admitted = Self::admitted(doc! { "_id": agent_id });
        let mut before = self.heartbeat_write(admitted, online, &unset).await?;
        if before.is_none() {
            before = self
                .heartbeat_write(doc! { "_id": agent_id }, set, &unset)
                .await?;
        }
        Ok(before.map(|d| HeartbeatBefore {
            // An unreadable stored brief reads as "the device did not say",
            // the same as an absent one: unknown, never off.
            keep_busy: d
                .get_document("keep_busy")
                .ok()
                .and_then(|b| bson::from_document(b.clone()).ok()),
            name: d.get_str("name").unwrap_or_default().to_string(),
            display_name: d.get_str("display_name").ok().map(str::to_string),
        }))
    }

    /// Multi-region relay PoPs: persist the agent's derived `relay_home` and
    /// its full probe table (observability). Called from the WS probe-report
    /// handler, already hysteresis- and rate-limited there.
    pub async fn set_relay_home(
        &self,
        agent_id: ObjectId,
        relay_home: Option<&str>,
        relay_rtt: &[roomler_ai_remote_control::signaling::RelayRegionRtt],
    ) -> DaoResult<bool> {
        let rtt_bson = bson::to_bson(relay_rtt).unwrap_or(bson::Bson::Array(vec![]));
        self.base
            .update_by_id(
                agent_id,
                doc! { "$set": {
                    "relay_home": relay_home,
                    "relay_rtt": rtt_bson,
                    "updated_at": DateTime::now(),
                } },
            )
            .await
    }

    /// Phase A-1 graceful shutdown: bulk-offline the agents whose WSs
    /// this pod held (belt-and-braces behind the per-socket teardowns).
    pub async fn mark_status_many(&self, ids: &[ObjectId], status: AgentStatus) -> DaoResult<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.base
            .update_many(
                Self::admitted(doc! { "_id": { "$in": ids.to_vec() } }),
                doc! { "$set": {
                    "status": bson::to_bson(&status).unwrap(),
                    "last_seen_at": DateTime::now(),
                } },
            )
            .await
    }

    /// P4 — CAS on the `last_presence` broadcast ledger. Returns `true` iff
    /// THIS caller moved the field (i.e. it should fan the `device:presence`
    /// transition out); a concurrent path on any pod that already recorded
    /// the same value loses the race and stays silent. Tombstoned rows never
    /// match — a deleted device must not resurrect as a badge event.
    pub async fn set_presence_if_changed(
        &self,
        agent_id: ObjectId,
        presence: &str,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                doc! {
                    "_id": agent_id,
                    "deleted_at": null,
                    "last_presence": { "$ne": presence },
                },
                doc! { "$set": { "last_presence": presence } },
            )
            .await
    }

    /// P4 — the presence sweeper's scan set: every non-tombstoned row whose
    /// Mongo status still claims Online OR whose last BROADCAST presence was
    /// online/stale. The second arm is what catches a pod that died without
    /// teardown (its shutdown belt may have flipped `status` while the
    /// ledger still says "online" — the offline event is still owed).
    pub async fn find_presence_scan_set(&self) -> DaoResult<Vec<Agent>> {
        self.base
            .find_many(
                doc! {
                    "deleted_at": null,
                    "$or": [
                        { "status": bson::to_bson(&AgentStatus::Online).unwrap() },
                        { "last_presence": { "$in": ["online", "stale"] } },
                    ],
                },
                None,
            )
            .await
    }

    /// P9 — batched heartbeat freshness for the overlay netmap's presence
    /// check: which of `ids` heartbeated within `within_ms`? One `$in` query;
    /// ids missing from the result read STALE (an orphaned overlay row must
    /// not look dialable).
    pub async fn last_seen_fresh(
        &self,
        ids: &[ObjectId],
        within_ms: i64,
    ) -> DaoResult<HashMap<ObjectId, bool>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let cutoff = DateTime::from_millis(DateTime::now().timestamp_millis() - within_ms);
        let rows = self
            .base
            .find_many(doc! { "_id": { "$in": ids.to_vec() } }, None)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|a| a.id.map(|id| (id, a.last_seen_at > cutoff)))
            .collect())
    }

    pub async fn update_access_policy(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        policy: &AccessPolicy,
    ) -> DaoResult<bool> {
        let policy_bson = bson::to_bson(policy).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "access_policy": policy_bson } },
            )
            .await
    }

    /// Replace the device's Fleet-RPC policy (gate 3). A `MANAGE_AGENTS`
    /// admin action, deliberately separate from `update_access_policy`:
    /// "may watch your screen" and "may run a root shell" must never be
    /// reachable through the same call.
    pub async fn update_exec_policy(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        policy: &ExecPolicy,
    ) -> DaoResult<bool> {
        let policy_bson = bson::to_bson(policy).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "exec_policy": policy_bson } },
            )
            .await
    }

    /// Replace the device's roomler-SSH policy (gate 3). A `MANAGE_AGENTS`
    /// admin action, exactly like [`Self::update_exec_policy`] — and kept
    /// separate from it so enabling one can never be a side effect of
    /// enabling the other.
    pub async fn update_ssh_policy(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        policy: &SshPolicy,
    ) -> DaoResult<bool> {
        let policy_bson = bson::to_bson(policy).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "ssh_policy": policy_bson } },
            )
            .await
    }

    /// FR-19 gate 3 — replace the device's org-relay approval. A
    /// `MANAGE_AGENTS` + `EXEC_DEVICE` admin action (`routes::peer_relay`),
    /// kept separate from the exec/SSH setters for the reason they are
    /// separate from each other: approving one power must never be a side
    /// effect of approving another.
    pub async fn update_peer_relay_policy(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        policy: &PeerRelayPolicy,
    ) -> DaoResult<bool> {
        let policy_bson = bson::to_bson(policy).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "peer_relay_policy": policy_bson } },
            )
            .await
    }

    /// Every live device the tenant has approved to serve as an org relay.
    /// Gate 3 only: whether it is also SERVING is gate 4, read off its
    /// advertised `relay-server` capability, and whether it is online is the
    /// presence path's answer — neither is this row's to give.
    pub async fn list_relay_approved(&self, tenant_id: ObjectId) -> DaoResult<Vec<Agent>> {
        self.base
            .find_many(
                doc! {
                    "tenant_id": tenant_id,
                    "deleted_at": null,
                    "peer_relay_policy.serve": true,
                },
                Some(doc! { "name": 1 }),
            )
            .await
    }

    /// FR-52 gate 2 — replace the device's cross-org access approval. A
    /// `MANAGE_AGENTS` + `REMOTE_CONTROL` admin action
    /// (`routes::external_access`), kept separate from the exec / SSH /
    /// peer-relay setters for the same reason those are separate from each
    /// other: approving one power must never be a side effect of approving
    /// another, and this one admits a stranger.
    pub async fn update_external_access_policy(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        policy: &ExternalAccessPolicy,
    ) -> DaoResult<bool> {
        let policy_bson = bson::to_bson(policy).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "external_access_policy": policy_bson } },
            )
            .await
    }

    /// FR-94 — record the device's anchor, replacing any earlier one: the fresh
    /// `anchor_id` is what revokes the credentials an earlier anchor minted.
    ///
    /// Through [`Self::live_row`] because a removal ends the anchor (#2133): one
    /// written after the removal would sit on the removed device's record as a
    /// live SYSTEM credential. (Before a revive started the row from a new
    /// device's settings, it also came back with the machine's next
    /// enrollment.)
    pub async fn set_exec_anchor(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        anchor: &ExecAnchor,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "exec_anchor": bson::to_bson(anchor)? } },
            )
            .await
    }

    /// Store the config an admin wants this device to apply
    /// (`docs/remote-config.md`). Through [`Self::live_row`], so a push that races
    /// the removal does not wait on the row for the machine's next enrollment.
    pub async fn set_desired_config(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        desired: &DesiredConfig,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "desired_config": bson::to_bson(desired)? } },
            )
            .await
    }

    /// FR-52 — mint or rotate the device's connect code.
    ///
    /// Rotation IS the revocation story for a leaked code, so the previous
    /// value is overwritten rather than kept: a code that still resolved after
    /// being rotated away would make rotation cosmetic.
    ///
    /// ⚠️ The unique index on `connect_code` is global and covers tombstones,
    /// so a collision here is a genuine (astronomically unlikely) 60-bit
    /// birthday hit, not a soft-deleted row in the way. The caller retries;
    /// see `routes::external_access::rotate_connect_code`.
    pub async fn set_connect_code(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        code: &str,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": {
                    "connect_code": code,
                    "connect_code_rotated_at": DateTime::now(),
                } },
            )
            .await
    }

    /// FR-52 — resolve a canonical connect code to its device.
    ///
    /// ⚠️ **Live rows only.** The unique index deliberately covers tombstones
    /// so a code can never be recycled onto a different machine, but a removed
    /// device must not answer: `deleted_at: null` here is what makes removal
    /// final for external callers too, exactly as
    /// `find_live_by_tenant_and_machine` does for re-enrollment.
    ///
    /// ⚠️ Not tenant-scoped, because a stranger types a code with no org
    /// context. That is safe only because the code is not the authorization —
    /// every gate is still evaluated against the row this returns.
    pub async fn find_by_connect_code(&self, code: &str) -> DaoResult<Option<Agent>> {
        self.base
            .find_one(doc! { "connect_code": code, "deleted_at": null })
            .await
    }

    /// Every live device the tenant has approved for cross-org access. Gate 2
    /// only: whether the device itself opted in is gate 3 and lives on the
    /// host, and whether a password is set is gate 4 — neither is this row's
    /// to answer.
    pub async fn list_external_approved(&self, tenant_id: ObjectId) -> DaoResult<Vec<Agent>> {
        self.base
            .find_many(
                doc! {
                    "tenant_id": tenant_id,
                    "deleted_at": null,
                    "external_access_policy.approved": true,
                },
                Some(doc! { "name": 1 }),
            )
            .await
    }

    /// Record the DEVICE's own report on a pushed desired-config
    /// (`docs/remote-config.md`).
    ///
    /// ⚠️ Unlike every other setter on this type, the writer here is the
    /// DEVICE, not an admin — so this must never grow into a general "let the
    /// agent patch its own row" primitive. It writes one field, whose whole
    /// meaning is "this is what the host claims"; `config_audit` holds the
    /// server's own record of what was asked for, and that is the side a
    /// dispute is settled on.
    ///
    /// Last-report-wins: the question this answers is "did the current
    /// revision land?", which is about now, not about history.
    pub async fn record_config_report(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        report: &roomler_ai_remote_control::models::ConfigReport,
    ) -> DaoResult<bool> {
        let report_bson = bson::to_bson(report).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                doc! { "_id": agent_id, "tenant_id": tenant_id },
                doc! { "$set": { "config_report": report_bson } },
            )
            .await
    }

    /// FR-40 — record an operator's standing rotation order on the row (the
    /// desired state the connect-time reconcile reads). Replaces any earlier
    /// order: a rotation is idempotent in intent, and the report is matched by
    /// `request_id`, so an answer to the superseded order cannot be mistaken
    /// for an answer to this one.
    pub async fn record_key_rotation_request(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        request: &roomler_ai_remote_control::models::KeyRotationRequest,
    ) -> DaoResult<bool> {
        let bson = bson::to_bson(request).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "key_rotation": bson } },
            )
            .await
    }

    /// FR-40 — stamp the moment an order reached a live socket. Guarded on
    /// the `request_id` so a late delivery of a superseded order cannot mark
    /// the current one as delivered.
    pub async fn mark_key_rotation_delivered(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        request_id: &str,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                doc! {
                    "_id": agent_id,
                    "tenant_id": tenant_id,
                    "key_rotation.request_id": request_id,
                },
                doc! { "$set": { "key_rotation.delivered_at": bson::DateTime::now() } },
            )
            .await
    }

    /// FR-40 — the DEVICE's answer (same discipline as
    /// [`Self::record_config_report`]: one field, written by the device,
    /// meaning "this is what the host claims"; `key_rotation_audit` holds the
    /// server's own record of what was ordered).
    pub async fn record_key_rotation_report(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        report: &roomler_ai_remote_control::models::KeyRotationReport,
    ) -> DaoResult<bool> {
        use roomler_ai_remote_control::models::KeyRotationOutcome;

        let bson = bson::to_bson(report).unwrap_or(bson::Bson::Null);
        // P1b — a rotation that happened, happened. A LATER refusal for the
        // SAME order (the duplicate-delivery race: the reconnect re-received
        // the order and the device refused it under its own ceiling) must
        // not overwrite the device's `rotated`. Any report about a different
        // order, and any `rotated`, still replaces. Returns `false` when the
        // write was withheld.
        let filter = if report.outcome == KeyRotationOutcome::Rotated {
            doc! { "_id": agent_id, "tenant_id": tenant_id }
        } else {
            doc! {
                "_id": agent_id,
                "tenant_id": tenant_id,
                "$nor": [ {
                    "key_rotation_report.request_id": &report.request_id,
                    "key_rotation_report.outcome": "rotated",
                } ],
            }
        };
        self.base
            .update_one(filter, doc! { "$set": { "key_rotation_report": bson } })
            .await
    }

    /// FR-40 — what the device presented at its overlay join, as `ws::overlay`
    /// verified it. Stamped on EVERY join (not only after a rotation), so the
    /// row always carries the device's current overlay public key.
    pub async fn record_overlay_identity(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        identity: &roomler_ai_remote_control::models::OverlayIdentity,
    ) -> DaoResult<bool> {
        let bson = bson::to_bson(identity).unwrap_or(bson::Bson::Null);
        self.base
            .update_one(
                doc! { "_id": agent_id, "tenant_id": tenant_id },
                doc! { "$set": { "overlay_identity": bson } },
            )
            .await
    }

    /// Replace the agent's advertised subnet-router CIDRs (mesh Phase 2). A
    /// `MANAGE_AGENTS` admin action. Callers pass already validated +
    /// canonicalized CIDR strings (see `normalize_routes` in the agent route
    /// handler); the mesh client longest-prefix-matches a LAN target IP
    /// against these to pick the covering agent. Still gated server-side by
    /// the tenant's `tunnel_policies` — routes only steer the dial, they
    /// don't authorize it.
    pub async fn update_routes(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        routes: &[String],
    ) -> DaoResult<bool> {
        let routes_bson = bson::to_bson(routes).unwrap_or(bson::Bson::Array(vec![]));
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "routes": routes_bson } },
            )
            .await
    }

    pub async fn rename(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        name: &str,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                // The flag is what stops the next re-enroll's `rehydrate`
                // from clobbering this rename with the machine-reported name.
                doc! { "$set": { "name": name, "name_admin_set": true } },
            )
            .await
    }

    /// Set/clear the friendly display label. Display-only — never propagates
    /// to the overlay/MagicDNS name.
    pub async fn set_display_name(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        display_name: Option<&str>,
    ) -> DaoResult<bool> {
        let update = match display_name {
            Some(v) => doc! { "$set": { "display_name": v } },
            None => doc! { "$unset": { "display_name": "" } },
        };
        self.base
            .update_one(Self::live_row(tenant_id, agent_id), update)
            .await
    }

    /// Replace the device's whole tag list (the UI edits it as a set).
    pub async fn set_tags(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        tags: &[String],
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "tags": tags.to_vec() } },
            )
            .await
    }

    /// FR-105 — record what this device's SYSTEM service published about its
    /// SSH endpoint. Written only while the row is LIVE and still carries the
    /// anchor the publishing credential named, so a publish racing a
    /// re-anchor, an un-anchor or a removal writes nothing (`false`).
    pub async fn publish_ssh_service(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        endpoint: &roomler_ai_remote_control::models::SshServiceEndpoint,
    ) -> DaoResult<bool> {
        let mut filter = Self::live_row(tenant_id, agent_id);
        filter.insert("exec_anchor.anchor_id", endpoint.anchor_id.as_str());
        let endpoint = bson::to_bson(endpoint)?;
        self.base
            .update_one(filter, doc! { "$set": { "ssh_service": endpoint } })
            .await
    }

    /// Tombstone a LIVE row. `deleted_at` is the removal time and is written
    /// once: a repeat on a tombstone matches nothing and reports `false`
    /// rather than re-stamping it. The route 404s a repeat `DELETE` before
    /// reaching here (#1821); this keeps the removal hooks' and the archive
    /// sweep's calls to the same answer.
    ///
    /// #2133: a removal also ENDS the device's FR-94 exec anchor, in the same
    /// update. Removing a device must do at least what un-anchoring it does:
    /// the service credential still on the machine's disk is refused from the
    /// removal on. (Enrolling the same machine again brings this row back as a
    /// new device, [`Self::revive`], which has no anchor either.)
    ///
    /// FR-103: the same update advances `token_gen`, so every agent token
    /// minted before the removal is refused from now on, including after a
    /// revival: [`Self::revive`] keeps the generation and re-enrollment mints
    /// at it. `rehydrate` touches neither field, because re-enrolling a LIVE
    /// device keeps both.
    pub async fn soft_delete(&self, tenant_id: ObjectId, agent_id: ObjectId) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! {
                    "$set": { "deleted_at": DateTime::now() },
                    "$unset": { "exec_anchor": "" },
                    "$inc": { "token_gen": 1 },
                },
            )
            .await
    }

    /// FR-103: record the `exp` (unix seconds) of the token a device just
    /// connected with, for the device list's "credential expires". Best-effort
    /// by design: the caller logs a failure and carries on.
    pub async fn stamp_token_exp(&self, agent_id: ObjectId, exp_unix: i64) -> DaoResult<bool> {
        self.base
            .update_by_id(
                agent_id,
                doc! { "$set": { "token_exp": DateTime::from_millis(exp_unix.saturating_mul(1000)) } },
            )
            .await
    }

    /// FR-155 — commit one token rotation, as ONE conditional update: the row
    /// moves from generation `from_gen` to `from_gen + 1` and records the
    /// rotation (`token_rotation`) and the new token's `exp`, only when it is
    /// at `from_gen`, live, not quarantined, and its last rotation is absent
    /// or earlier than `last_rotation_before`. One rotation per generation: a
    /// committed rotation leaves the row at `from_gen + 1`, which a filter at
    /// `from_gen` does not match. The last condition is the once-an-hour
    /// ceiling, so it needs no state of its own. `false` when nothing matched;
    /// the caller reads the row again to say why.
    ///
    /// `deleted_at: null` is the live predicate, null or absent, as in every
    /// live reader of this collection (`BaseDao::find_by_id_in_tenant`); a
    /// tombstone carries a date. A row from before FR-103 has no `token_gen`
    /// field, which the model reads as 0, so generation 0 also matches the
    /// absent field, and `$inc` then writes 1.
    pub async fn rotate_token(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        from_gen: u32,
        rotation: &TokenRotation,
        last_rotation_before: DateTime,
        token_exp_unix: i64,
    ) -> DaoResult<bool> {
        let generation = if from_gen == 0 {
            bson::Bson::Document(doc! { "$in": [0_i64, bson::Bson::Null] })
        } else {
            bson::Bson::Int64(i64::from(from_gen))
        };
        let filter = doc! {
            "_id": agent_id,
            "tenant_id": tenant_id,
            "token_gen": generation,
            "deleted_at": null,
            "status": { "$ne": "quarantined" },
            "$or": [
                { "token_rotation.at": { "$exists": false } },
                { "token_rotation.at": { "$lt": last_rotation_before } },
            ],
        };
        self.base
            .update_one(
                filter,
                doc! {
                    "$inc": { "token_gen": 1 },
                    "$set": {
                        "token_rotation": bson::to_bson(rotation)?,
                        "token_exp": DateTime::from_millis(token_exp_unix.saturating_mul(1000)),
                    },
                },
            )
            .await
    }

    /// FR-155 P1e — mark the end of the work a rotation's commit started
    /// (`token_rotation.settled_at`), only while the row's rotation is the
    /// one that work ran for: its `generation` and its key's hash. `false`
    /// when the row records another rotation, or none, so an earlier work
    /// never marks a later rotation's record. [`Self::rotate_token`] writes
    /// each rotation's record anew, without the mark.
    pub async fn mark_rotation_settled(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        generation: u32,
        key_sha256: &str,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                doc! {
                    "_id": agent_id,
                    "tenant_id": tenant_id,
                    "token_rotation.gen": i64::from(generation),
                    "token_rotation.key_sha256": key_sha256,
                },
                doc! { "$set": { "token_rotation.settled_at": DateTime::now() } },
            )
            .await
    }

    /// FR-51 — remove an EPHEMERAL row outright. The `(tenant_id, machine_id)`
    /// unique index is not partial on `deleted_at`, so a tombstoned ephemeral
    /// row would reserve its random, never-reused machine_id forever — every
    /// reaped CI run would permanently burn an index entry. Guarded on
    /// `ephemeral: true` in the filter so this can never hard-delete a
    /// permanent device, whatever the caller believed about the row.
    pub async fn hard_delete_ephemeral(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
    ) -> DaoResult<bool> {
        let n = self
            .base
            .hard_delete(doc! {
                "_id": agent_id,
                "tenant_id": tenant_id,
                "ephemeral": true,
            })
            .await?;
        Ok(n > 0)
    }

    /// FR-51 — rows the reaper should LOOK AT: live, ephemeral, and silent for
    /// at least the floor TTL. Deliberately its own query, never the presence
    /// sweep's scan set — `run_presence_sweep` settles an absent row to
    /// `last_presence: "offline"`, after which it matches neither branch of
    /// `find_presence_scan_set` and is never scanned again, so a reaper hung
    /// off that loop would see each row exactly once and any deadline longer
    /// than one sweep interval would silently never fire.
    ///
    /// This is only the CANDIDATE set (pre-filtered by the 60 s floor so the
    /// fetch stays tiny); the reaper re-checks each row against its own
    /// effective TTL and against live presence before removing anything.
    pub async fn find_ephemeral_reap_candidates(
        &self,
        min_silence_ms: i64,
    ) -> DaoResult<Vec<Agent>> {
        let cutoff = DateTime::from_millis(DateTime::now().timestamp_millis() - min_silence_ms);
        self.base
            .find_many(
                doc! {
                    "ephemeral": true,
                    "deleted_at": null,
                    "last_seen_at": { "$lt": cutoff },
                },
                None,
            )
            .await
    }

    /// FR-51 — stamp a row ephemeral (with an optional per-device TTL
    /// override). P2's enrollment path sets this at CREATE time from the
    /// enrollment key; this setter exists for the reaper's tests and for
    /// backfilling a row minted before its key's flag was honoured. There is
    /// deliberately no inverse: a device never becomes permanent again — the
    /// two directions must not be crossable after the fact.
    pub async fn set_ephemeral(
        &self,
        agent_id: ObjectId,
        ttl_secs: Option<u64>,
    ) -> DaoResult<bool> {
        let ttl_bson = match ttl_secs {
            Some(t) => bson::Bson::Int64(t as i64),
            None => bson::Bson::Null,
        };
        self.base
            .update_by_id(
                agent_id,
                doc! { "$set": { "ephemeral": true, "ephemeral_ttl_secs": ttl_bson } },
            )
            .await
    }

    /// Reassign the device owner (a `MANAGE_AGENTS` admin action). Leaves
    /// `enrolled_by` untouched — that's the audit trail of who first enrolled it.
    pub async fn update_owner(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        owner_user_id: ObjectId,
    ) -> DaoResult<bool> {
        self.base
            .update_one(
                Self::live_row(tenant_id, agent_id),
                doc! { "$set": { "owner_user_id": owner_user_id } },
            )
            .await
    }

    /// FR-155 P1c — `(agent, tenant, token_gen)` of each row among
    /// `agent_ids` that is live and not quarantined, read on the primary in
    /// one query with a projection: a pod's check of the entries it holds
    /// (`generation_check` in the fleet module). A row from before FR-103 has
    /// no `token_gen`, which reads as 0. A removed or quarantined row is left
    /// out, as `refusal_reason` comes before the generation everywhere.
    pub async fn live_generations_on_the_primary(
        &self,
        agent_ids: &[ObjectId],
    ) -> DaoResult<Vec<(ObjectId, ObjectId, u32)>> {
        use futures::TryStreamExt;
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let coll = self
            .on_the_primary
            .collection()
            .clone_with_type::<Document>();
        let mut cursor = coll
            .find(doc! {
                "_id": { "$in": agent_ids },
                "deleted_at": null,
                "status": { "$ne": "quarantined" },
            })
            .projection(doc! { "_id": 1, "tenant_id": 1, "token_gen": 1 })
            .await?;
        let mut out = Vec::with_capacity(agent_ids.len());
        while let Some(d) = cursor.try_next().await? {
            let (Ok(agent_id), Ok(tenant_id)) =
                (d.get_object_id("_id"), d.get_object_id("tenant_id"))
            else {
                continue;
            };
            let generation = match d.get("token_gen") {
                None | Some(bson::Bson::Null) => Some(0),
                Some(bson::Bson::Int32(n)) => u32::try_from(*n).ok(),
                Some(bson::Bson::Int64(n)) => u32::try_from(*n).ok(),
                Some(_) => None,
            };
            if let Some(generation) = generation {
                out.push((agent_id, tenant_id, generation));
            }
        }
        Ok(out)
    }

    /// #4704 — each row among `agent_ids` as it stands, removed and
    /// quarantined rows included, read on the primary in one query with a
    /// projection: the round of `generation_check` in the fleet module. The
    /// selection is [`Self::live_generations_on_the_primary`]'s without its
    /// two live clauses; an id with no row is not in the answer.
    pub async fn row_liveness_on_the_primary(
        &self,
        agent_ids: &[ObjectId],
    ) -> DaoResult<Vec<RowLiveness>> {
        use futures::TryStreamExt;
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let coll = self
            .on_the_primary
            .collection()
            .clone_with_type::<Document>();
        let mut cursor = coll
            .find(doc! { "_id": { "$in": agent_ids } })
            .projection(doc! {
                "_id": 1, "tenant_id": 1, "token_gen": 1, "deleted_at": 1, "status": 1,
            })
            .await?;
        let quarantined = bson::to_bson(&AgentStatus::Quarantined).unwrap();
        let mut out = Vec::with_capacity(agent_ids.len());
        while let Some(d) = cursor.try_next().await? {
            let Ok(agent_id) = d.get_object_id("_id") else {
                continue;
            };
            out.push(RowLiveness {
                agent_id,
                tenant_id: d.get_object_id("tenant_id").ok(),
                // As `live_generations_on_the_primary` reads it.
                token_gen: match d.get("token_gen") {
                    None | Some(bson::Bson::Null) => Some(0),
                    Some(bson::Bson::Int32(n)) => u32::try_from(*n).ok(),
                    Some(bson::Bson::Int64(n)) => u32::try_from(*n).ok(),
                    Some(_) => None,
                },
                removed: !matches!(d.get("deleted_at"), None | Some(bson::Bson::Null)),
                quarantined: d.get("status") == Some(&quarantined),
            });
        }
        Ok(out)
    }

    /// #4704 — `filter`, narrowed to the row a registration admits: live and
    /// not quarantined (the fleet module's `refusal_reason`). The hello's
    /// write and every presence write that sets a `status` take it
    /// ([`Self::update_hello`], [`Self::mark_offline_if_conn`],
    /// [`Self::mark_status`], [`Self::mark_status_many`], and the `Online`
    /// of [`Self::touch_heartbeat`]), so none of them changes the `status`
    /// of a removed or a quarantined row.
    fn admitted(mut filter: Document) -> Document {
        filter.insert("deleted_at", bson::Bson::Null);
        filter.insert(
            "status",
            doc! { "$ne": bson::to_bson(&AgentStatus::Quarantined).unwrap() },
        );
        filter
    }

    /// #4704 — one write of a heartbeat on the row `filter` matches, handing
    /// back that row as it was ([`Self::touch_heartbeat`]).
    async fn heartbeat_write(
        &self,
        filter: Document,
        set: Document,
        unset: &Document,
    ) -> DaoResult<Option<Document>> {
        let update = if unset.is_empty() {
            doc! { "$set": set }
        } else {
            doc! { "$set": set, "$unset": unset.clone() }
        };
        // Projected, so it is read as a plain document: an `Agent` cannot
        // deserialise from three fields.
        let before = self
            .base
            .collection()
            .clone_with_type::<Document>()
            .find_one_and_update(filter, update)
            .projection(doc! { "keep_busy": 1, "name": 1, "display_name": 1 })
            .return_document(mongodb::options::ReturnDocument::Before)
            .await?;
        Ok(before)
    }
}

/// #4704 — a row as the round reads it
/// ([`AgentDao::row_liveness_on_the_primary`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowLiveness {
    pub agent_id: ObjectId,
    /// `None` when the row's `tenant_id` is unreadable.
    pub tenant_id: Option<ObjectId>,
    /// A row from before FR-103 has no `token_gen`, which reads as 0.
    /// `None` when the stored value is unreadable.
    pub token_gen: Option<u32>,
    /// The row's `deleted_at` is set.
    pub removed: bool,
    /// The row's `status` is `quarantined`.
    pub quarantined: bool,
}

#[cfg(test)]
mod tests {
    use mongodb::{
        Client,
        options::{ReadPreference, SelectionCriteria},
    };

    use super::*;
    use crate::dao::base::read_probe;

    /// FR-163 P2 — an access pass reads the device's row, and so its
    /// allow-lists, on the primary, whatever the connection string prefers,
    /// while a lookup of the device keeps its preference.
    #[tokio::test]
    async fn an_access_pass_reads_the_devices_row_on_the_primary() {
        let (db, count) = read_probe::database("agent_reads");
        let agents = AgentDao::new(&db);
        let (tenant, agent) = (ObjectId::new(), ObjectId::new());

        let read = agents
            .find_live_in_tenant_on_the_primary(tenant, agent)
            .await;
        assert!(read.is_err(), "no server answers, so the read ran");
        assert_eq!(
            read_probe::asked(&count),
            0,
            "the pass's read went by the connection string's preference"
        );

        // The control: a lookup of the device goes by it.
        assert!(agents.find_live_in_tenant(tenant, agent).await.is_err());
        assert!(read_probe::asked(&count) > 0, "the probe saw no read");
    }

    /// FR-163 P2 — an access pass reads a forward's devices, its exit and its
    /// device origin, on the primary, whatever the connection string prefers,
    /// while the forward gate's read of them keeps its preference.
    #[tokio::test]
    async fn an_access_pass_reads_a_forwards_devices_on_the_primary() {
        let (db, count) = read_probe::database("agent_reads");
        let agents = AgentDao::new(&db);
        let ids = [ObjectId::new(), ObjectId::new()];

        let read = agents.find_by_ids_on_the_primary(&ids).await;
        assert!(read.is_err(), "no server answers, so the read ran");
        assert_eq!(
            read_probe::asked(&count),
            0,
            "the pass's read went by the connection string's preference"
        );

        // The control: the gate's read goes by it.
        assert!(agents.base.find_by_ids(&ids).await.is_err());
        assert!(read_probe::asked(&count) > 0, "the probe saw no read");
    }

    /// The token rotation decides on the row it reads and writes on a compare
    /// with it, so its reads go to the primary whatever the connection string
    /// prefers, while every other reader keeps the handle's preference. The
    /// driver connects lazily: no server is needed to read where a handle
    /// reads.
    #[tokio::test]
    async fn the_rotation_reads_its_row_on_the_primary() {
        let client = Client::with_uri_str(
            "mongodb://127.0.0.1:9/?readPreference=secondaryPreferred&w=majority",
        )
        .await
        .unwrap();
        let db = client.database("agent_reads");
        let agents = AgentDao::new(&db);

        // The control: the shared handle prefers a secondary, as the
        // connection string says.
        assert!(
            matches!(
                agents.base.collection().selection_criteria(),
                Some(SelectionCriteria::ReadPreference(
                    ReadPreference::SecondaryPreferred { .. }
                ))
            ),
            "the shared handle reads {:?}",
            agents.base.collection().selection_criteria()
        );

        let rotation = agents.on_the_primary.collection();
        assert_eq!(rotation.name(), Agent::COLLECTION);
        assert!(
            matches!(
                rotation.selection_criteria(),
                Some(SelectionCriteria::ReadPreference(ReadPreference::Primary))
            ),
            "the rotation reads {:?}",
            rotation.selection_criteria()
        );
        assert_eq!(
            format!("{:?}", rotation.write_concern()),
            format!("{:?}", db.write_concern()),
            "the rotation's handle keeps the write concern"
        );
    }

    /// #4704 — every presence write that sets a `status` matches what it
    /// matches on, and only on the row a registration admits: live and not
    /// quarantined, the hello's own filter.
    #[test]
    fn a_presence_write_matches_only_a_row_a_registration_admits() {
        let id = ObjectId::new();
        let admitted = doc! { "deleted_at": null, "status": { "$ne": "quarantined" } };
        let with = |mut filter: Document| {
            filter.extend(admitted.clone());
            filter
        };
        for filter in [
            doc! { "_id": id },
            doc! { "_id": id, "conn_id": "this-connection" },
            doc! { "_id": { "$in": [id] } },
        ] {
            assert_eq!(AgentDao::admitted(filter.clone()), with(filter));
        }
    }
}
