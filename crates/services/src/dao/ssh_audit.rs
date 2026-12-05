// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Roomler-SSH audit log (`ssh_audit`).
//!
//! Every session REQUEST lands here — granted or refused. The refused rows are
//! the point: without them, someone probing which devices will let them in
//! leaves no trace at all.
//!
//! What this log can and cannot answer is set by the architecture, not by
//! effort. The server hands back an address and a grant and then steps out of
//! the way — the session rides the overlay directly and the server never sees
//! it. So these rows record the DECISION (who asked, for which device, as
//! which account, allowed or refused) and never the session's content,
//! duration or outcome. See [`SshAuditEvent`].
//!
//! Writes are best-effort and must never gate the request; the caller logs a
//! failed insert and proceeds. Rows TTL out after 90 days
//! (`crates/db/src/indexes.rs`), matching `exec_audit` / `remote_audit`.

use bson::{DateTime, Document, doc, oid::ObjectId};
use mongodb::Database;
use roomler_ai_remote_control::models::SshAuditEvent;

use super::base::{BaseDao, DaoResult, PaginatedResult, PaginationParams};

pub struct SshAuditDao {
    pub base: BaseDao<SshAuditEvent>,
    /// The same rows, read on the primary: an access pass's reads of the
    /// grants it decides ([`Self::granted_pairs`], [`Self::granted_rows`]).
    on_the_primary: BaseDao<SshAuditEvent>,
}

impl SshAuditDao {
    pub fn new(db: &Database) -> Self {
        Self {
            base: BaseDao::new(db, SshAuditEvent::COLLECTION),
            on_the_primary: BaseDao::on_the_primary(db, SshAuditEvent::COLLECTION),
        }
    }

    pub async fn record(&self, event: SshAuditEvent) -> DaoResult<ObjectId> {
        self.base.insert_one(&event).await
    }

    /// Org-wide "who has been opening sessions on my fleet?", newest first.
    pub async fn list_for_tenant(
        &self,
        tenant_id: ObjectId,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<SshAuditEvent>> {
        self.base
            .find_paginated(
                doc! { "tenant_id": tenant_id },
                Some(doc! { "at": -1 }),
                params,
            )
            .await
    }

    /// Per-device history, newest first — "who has been on this machine?"
    pub async fn list_for_agent(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<SshAuditEvent>> {
        self.base
            .find_paginated(
                doc! { "tenant_id": tenant_id, "agent_id": agent_id },
                Some(doc! { "at": -1 }),
                params,
            )
            .await
    }

    /// "Where did this person get a shell?" — where an incident review starts.
    pub async fn list_for_user(
        &self,
        tenant_id: ObjectId,
        user_id: ObjectId,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<SshAuditEvent>> {
        self.base
            .find_paginated(
                doc! { "tenant_id": tenant_id, "user_id": user_id },
                Some(doc! { "at": -1 }),
                params,
            )
            .await
    }

    /// FR-163 P2 — the people with a grant on `agent_ids` written at or after
    /// `since` and before `until` (of `tenant_id`, and only `user_id`, when
    /// they are `Some`): the distinct (org, person, device) of those granted
    /// rows, at most `limit`. What an access pass decides, once per person and
    /// device, however many grants they hold. Grouped in the database, so a
    /// pass reads one document a person and device; served by the
    /// `{agent_id, at}` index. Read on the primary, whatever the connection
    /// string prefers.
    pub async fn granted_pairs(
        &self,
        tenant_id: Option<ObjectId>,
        user_id: Option<ObjectId>,
        agent_ids: &[ObjectId],
        since: DateTime,
        until: DateTime,
        limit: i64,
    ) -> DaoResult<Vec<GrantedPair>> {
        use futures::TryStreamExt;
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut filter = granted_on(agent_ids, since, until);
        if let Some(tenant_id) = tenant_id {
            filter.insert("tenant_id", tenant_id);
        }
        if let Some(user_id) = user_id {
            filter.insert("user_id", user_id);
        }
        let pipeline = vec![
            doc! { "$match": filter },
            doc! { "$group": { "_id": {
                "tenant_id": "$tenant_id", "user_id": "$user_id", "agent_id": "$agent_id",
            } } },
            doc! { "$limit": limit },
        ];
        let mut cursor = self.on_the_primary.collection().aggregate(pipeline).await?;
        let mut out = Vec::new();
        while let Some(d) = cursor.try_next().await? {
            let Ok(id) = d.get_document("_id") else {
                continue;
            };
            if let (Ok(tenant_id), Ok(user_id), Ok(agent_id)) = (
                id.get_object_id("tenant_id"),
                id.get_object_id("user_id"),
                id.get_object_id("agent_id"),
            ) {
                out.push(GrantedPair {
                    tenant_id,
                    user_id,
                    agent_id,
                });
            }
        }
        Ok(out)
    }

    /// FR-163 P2 — `pair`'s granted rows written at or after `since` and
    /// before `until`, newest first, at most `limit`: the grants an access pass
    /// ends when it refuses the person on the device. Read with a projection of
    /// the four fields it uses; served by the `{tenant_id, user_id, at}` index.
    /// Read on the primary, whatever the connection string prefers.
    pub async fn granted_rows(
        &self,
        pair: GrantedPair,
        since: DateTime,
        until: DateTime,
        limit: i64,
    ) -> DaoResult<Vec<GrantedRow>> {
        use futures::TryStreamExt;
        let mut filter = granted_on(&[pair.agent_id], since, until);
        filter.insert("tenant_id", pair.tenant_id);
        filter.insert("user_id", pair.user_id);
        let mut cursor = self
            .on_the_primary
            .collection()
            .clone_with_type::<Document>()
            .find(filter)
            .projection(doc! { "_id": 0, "grant_id": 1, "at": 1, "session_secs": 1, "ran_as": 1 })
            .sort(doc! { "at": -1 })
            .limit(limit)
            .await?;
        let mut out = Vec::new();
        while let Some(d) = cursor.try_next().await? {
            let (Ok(grant_id), Ok(at)) = (d.get_str("grant_id"), d.get_datetime("at")) else {
                continue;
            };
            let session_secs = d
                .get_i64("session_secs")
                .ok()
                .or_else(|| d.get_i32("session_secs").ok().map(i64::from))
                .map(|s| s.max(0) as u64);
            out.push(GrantedRow {
                grant_id: grant_id.to_string(),
                at: *at,
                session_secs,
                ran_as: d.get_str("ran_as").ok().map(str::to_string),
            });
        }
        Ok(out)
    }
}

/// FR-163 P2 — the granted rows (a grant id and no refusal) on `agent_ids`
/// written at or after `since` and before `until`. A pass's `until` is the
/// moment it began, so a grant written at or after it is the next pass's; the
/// bound is strict, since a row stamped in that same millisecond may have been
/// written after it.
fn granted_on(agent_ids: &[ObjectId], since: DateTime, until: DateTime) -> Document {
    doc! {
        "agent_id": { "$in": agent_ids },
        "at": { "$gte": since, "$lt": until },
        "grant_id": { "$exists": true },
        "denied": { "$exists": false },
    }
}

/// FR-163 P2 — one person on one device of one org, with a grant in an
/// access pass's window ([`SshAuditDao::granted_pairs`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GrantedPair {
    pub tenant_id: ObjectId,
    pub user_id: ObjectId,
    pub agent_id: ObjectId,
}

/// FR-163 P2 — one grant as an access pass reads it
/// ([`SshAuditDao::granted_rows`]): its id, when the server wrote it, the
/// session's bound, and who serves the session (`ran_as`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantedRow {
    pub grant_id: String,
    pub at: DateTime,
    pub session_secs: Option<u64>,
    pub ran_as: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dao::base::read_probe;

    /// FR-163 P2 — an access pass reads the people and devices it decides on
    /// the primary, whatever the connection string prefers, while a reader of
    /// the log keeps its preference.
    #[tokio::test]
    async fn an_access_pass_reads_its_people_and_devices_on_the_primary() {
        let (db, count) = read_probe::database("ssh_audit_reads");
        let audit = SshAuditDao::new(&db);
        let now = DateTime::now();

        let read = audit
            .granted_pairs(None, None, &[ObjectId::new()], now, now, 1)
            .await;
        assert!(
            read.is_err(),
            "no server answers, so the read ran: {read:?}"
        );
        assert_eq!(
            read_probe::asked(&count),
            0,
            "the pass's read went by the connection string's preference"
        );

        // The control: a read of the log goes by it.
        assert!(audit.base.find_one(doc! {}).await.is_err());
        assert!(read_probe::asked(&count) > 0, "the probe saw no read");
    }

    /// FR-163 P2 — an access pass reads the grants of a person it refuses on
    /// the primary, whatever the connection string prefers, while a reader of
    /// the log keeps its preference.
    #[tokio::test]
    async fn an_access_pass_reads_a_persons_grants_on_the_primary() {
        let (db, count) = read_probe::database("ssh_audit_reads");
        let audit = SshAuditDao::new(&db);
        let now = DateTime::now();
        let pair = GrantedPair {
            tenant_id: ObjectId::new(),
            user_id: ObjectId::new(),
            agent_id: ObjectId::new(),
        };

        let read = audit.granted_rows(pair, now, now, 1).await;
        assert!(
            read.is_err(),
            "no server answers, so the read ran: {read:?}"
        );
        assert_eq!(
            read_probe::asked(&count),
            0,
            "the pass's read went by the connection string's preference"
        );

        // The control: a read of the log goes by it.
        assert!(audit.base.find_one(doc! {}).await.is_err());
        assert!(read_probe::asked(&count) > 0, "the probe saw no read");
    }

    /// FR-163 P2 — both reads of a pass take the granted rows written from the
    /// window's floor and strictly before the pass began, and no others.
    #[test]
    fn a_pass_reads_only_the_grants_written_before_it_began() {
        let agent = ObjectId::new();
        let since = DateTime::from_millis(1_000_000);
        let until = DateTime::from_millis(2_000_000);
        let filter = granted_on(&[agent], since, until);

        let at = filter
            .get_document("at")
            .expect("a bound on the row's time");
        assert_eq!(at.get_datetime("$gte"), Ok(&since), "from the floor: {at}");
        assert_eq!(
            at.get_datetime("$lt"),
            Ok(&until),
            "strictly before the pass began: {at}"
        );
        assert_eq!(at.len(), 2, "no other bound on the row's time: {at}");
        assert_eq!(
            filter.get_document("grant_id"),
            Ok(&doc! { "$exists": true }),
            "a grant"
        );
        assert_eq!(
            filter.get_document("denied"),
            Ok(&doc! { "$exists": false }),
            "and no refusal"
        );
    }
}
