// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-158 P2 — `tunnel_sessions`: one record per tunnel session kept across
//! its sockets' drops. Every write a pod decides is fenced on the record's
//! `attach_seq`, and a write on a half also on the connection that holds it,
//! so a late write from an older connection or pod matches nothing. The
//! indexes are the network module's (`index_plan`).

use bson::{DateTime, Document, doc, oid::ObjectId};
use futures::TryStreamExt;
use mongodb::{Collection, Database};
use roomler_ai_remote_control::models::{TunnelEndSource, TunnelSessionRecord};

use super::base::DaoResult;

/// The half of a record a write names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HalfKey {
    Client,
    Exit,
}

impl HalfKey {
    fn field(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Exit => "exit",
        }
    }
}

/// How an end is fenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndFence<'a> {
    /// An end a device asked for (its own terminate), or a removal: any
    /// number.
    Asked,
    /// An end the server decided, at the number it holds or read; for a
    /// drop, also on the connection that held the half.
    Decided {
        seq: i64,
        half: Option<(HalfKey, &'a str)>,
    },
    /// The end at `resume_by`, at the number read, once it has passed.
    Past { seq: i64 },
}

pub struct TunnelSessionDao {
    coll: Collection<TunnelSessionRecord>,
}

/// An open record: `ended_at` is null. `$type`, never `{ended_at: null}`,
/// which also matches a record without the field.
fn open() -> Document {
    doc! { "$type": "null" }
}

fn plus(at: DateTime, ms: i64) -> DateTime {
    DateTime::from_millis(at.timestamp_millis().saturating_add(ms))
}

impl TunnelSessionDao {
    pub fn new(db: &Database) -> Self {
        Self {
            coll: db.collection(TunnelSessionRecord::COLLECTION),
        }
    }

    /// Insert the record of a session that went live. `false` when a record
    /// with its id is already there: a repeat is a no-op.
    pub async fn insert(&self, row: &TunnelSessionRecord) -> DaoResult<bool> {
        match self.coll.insert_one(row).await {
            Ok(_) => Ok(true),
            Err(e) => match *e.kind {
                mongodb::error::ErrorKind::Write(mongodb::error::WriteFailure::WriteError(
                    ref w,
                )) if w.code == 11000 => Ok(false),
                _ => Err(e.into()),
            },
        }
    }

    /// The record of `id`, if any.
    pub async fn get(&self, id: ObjectId) -> DaoResult<Option<TunnelSessionRecord>> {
        Ok(self.coll.find_one(doc! { "_id": id }).await?)
    }

    /// Detach `half`, which `conn` holds at `seq`: the half's connection
    /// cleared and its `detached_at` set, the record's `detached_at` and
    /// `resume_by` lowered to these (the earliest half away decides), and its
    /// retention to a day past `resume_by`. `false` = it matched nothing: the
    /// record ended, its number moved, or another connection holds the half.
    pub async fn detach(
        &self,
        id: ObjectId,
        half: HalfKey,
        seq: i64,
        conn: &str,
        at: DateTime,
        resume_by: DateTime,
    ) -> DaoResult<bool> {
        let h = half.field();
        let mut filter = doc! { "_id": id, "ended_at": open(), "attach_seq": seq };
        filter.insert(format!("{h}.conn"), conn);
        let mut set = Document::new();
        set.insert(format!("{h}.conn"), bson::Bson::Null);
        set.insert(format!("{h}.detached_at"), at);
        let update = doc! {
            "$set": set,
            "$min": {
                "detached_at": at,
                "resume_by": resume_by,
                "expires_at": plus(resume_by, TunnelSessionRecord::AWAY_RETENTION_MS),
            },
        };
        Ok(self.coll.update_one(filter, update).await?.matched_count > 0)
    }

    /// FR-158 P2b — a claim's commit (FR-138's `commit_resume` shape): one
    /// conditional update from the number the claim read (`seq`) to the next.
    /// It matches only an open record at `seq` whose `resume_by` has not
    /// passed at `at`, or that has none. The claimed `half` takes `conn` on
    /// `pod`, attached at `at`.
    ///
    /// `whole` names the other half as the committing pod holds it attached
    /// (its key and connection), and then the record must still name that
    /// connection: the session is whole on this pod, its `detached_at` and
    /// `resume_by` go, and its retention is the attach plus 30 days (O7 b).
    /// Otherwise the session waits for its other half: `resume_by` is lowered
    /// to `wait_until` (set, on a record a dead pod left attached), so the
    /// wait is always bounded, and the retention to a day past it.
    ///
    /// `false` = it matched nothing: the record ended, its number moved, its
    /// `resume_by` passed, or the other half is no longer where `whole` says.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_claim(
        &self,
        id: ObjectId,
        half: HalfKey,
        seq: i64,
        conn: &str,
        pod: &str,
        at: DateTime,
        whole: Option<(HalfKey, &str)>,
        wait_until: DateTime,
    ) -> DaoResult<bool> {
        let h = half.field();
        let mut filter = doc! {
            "_id": id,
            "ended_at": open(),
            "attach_seq": seq,
            "$or": [
                { "resume_by": bson::Bson::Null },
                { "resume_by": { "$gt": at } },
            ],
        };
        let mut set = doc! { "attach_seq": seq.saturating_add(1) };
        set.insert(format!("{h}.conn"), conn);
        set.insert(format!("{h}.pod"), pod);
        set.insert(format!("{h}.attached_at"), at);
        set.insert(format!("{h}.detached_at"), bson::Bson::Null);
        let update = match whole {
            Some((other, other_conn)) => {
                filter.insert(format!("{}.conn", other.field()), other_conn);
                set.insert(
                    "expires_at",
                    plus(at, TunnelSessionRecord::WHOLE_RETENTION_MS),
                );
                doc! {
                    "$set": set,
                    "$unset": { "detached_at": "", "resume_by": "" },
                }
            }
            None => doc! {
                "$set": set,
                "$min": {
                    "resume_by": wait_until,
                    "expires_at": plus(wait_until, TunnelSessionRecord::AWAY_RETENTION_MS),
                },
            },
        };
        Ok(self.coll.update_one(filter, update).await?.matched_count > 0)
    }

    /// FR-158 P2b — the session became whole on this pod after a claim that
    /// committed it waiting (the other half's claim landed here meanwhile):
    /// at `seq`, while both halves still name these connections, its
    /// `detached_at` and `resume_by` go and its retention is 30 days from
    /// `at`. `false` = it matched nothing: a later write moved it, and that
    /// write's own path keeps the record right.
    pub async fn whole_again(
        &self,
        id: ObjectId,
        seq: i64,
        client_conn: &str,
        exit_conn: &str,
        at: DateTime,
    ) -> DaoResult<bool> {
        let filter = doc! {
            "_id": id,
            "ended_at": open(),
            "attach_seq": seq,
            "client.conn": client_conn,
            "exit.conn": exit_conn,
        };
        let update = doc! {
            "$set": { "expires_at": plus(at, TunnelSessionRecord::WHOLE_RETENTION_MS) },
            "$unset": { "detached_at": "", "resume_by": "" },
        };
        Ok(self.coll.update_one(filter, update).await?.matched_count > 0)
    }

    /// FR-158 P2b — the registration read: the open records of `tenant`
    /// naming `agent` as either half (the client as a device), created
    /// before `before` (the device's registration), that are not in
    /// `claimed` (the hello's claims), oldest first, at most `limit`.
    pub async fn open_unclaimed_before(
        &self,
        tenant: ObjectId,
        agent: ObjectId,
        before: DateTime,
        claimed: &[ObjectId],
        limit: i64,
    ) -> DaoResult<Vec<TunnelSessionRecord>> {
        let claimed: Vec<bson::Bson> = claimed.iter().map(|id| bson::Bson::ObjectId(*id)).collect();
        let cursor = self
            .coll
            .find(doc! {
                "tenant_id": tenant,
                "ended_at": open(),
                "created_at": { "$lt": before },
                "_id": { "$nin": claimed },
                "$or": [
                    { "client.kind": "agent", "client.id": agent },
                    { "exit.agent_id": agent },
                ],
            })
            .sort(doc! { "created_at": 1 })
            .limit(limit)
            .await?;
        Ok(cursor.try_collect().await?)
    }

    /// End the record, fenced as `fence` says: `ended_at`, the reason the
    /// end sent (when it sent one), what ended it, and a week's retention.
    /// `false` = it matched nothing (already ended, or fenced out).
    pub async fn end(
        &self,
        id: ObjectId,
        fence: EndFence<'_>,
        reason: Option<&str>,
        source: TunnelEndSource,
        at: DateTime,
    ) -> DaoResult<bool> {
        let mut filter = doc! { "_id": id, "ended_at": open() };
        match fence {
            EndFence::Asked => {}
            EndFence::Decided { seq, half } => {
                filter.insert("attach_seq", seq);
                if let Some((half, conn)) = half {
                    filter.insert(format!("{}.conn", half.field()), conn);
                }
            }
            EndFence::Past { seq } => {
                filter.insert("attach_seq", seq);
                filter.insert("resume_by", doc! { "$lte": at });
            }
        }
        let mut set = doc! {
            "ended_at": at,
            "end_source": source.as_str(),
            "expires_at": plus(at, TunnelSessionRecord::ENDED_RETENTION_MS),
        };
        if let Some(reason) = reason {
            set.insert("end_reason", reason);
        }
        Ok(self
            .coll
            .update_one(filter, doc! { "$set": set })
            .await?
            .matched_count
            > 0)
    }

    /// The open records past their `resume_by`, earliest first, at most
    /// `limit` (the sweep; `{ended_at, resume_by}` serves it).
    pub async fn open_past(
        &self,
        now: DateTime,
        limit: i64,
    ) -> DaoResult<Vec<TunnelSessionRecord>> {
        let cursor = self
            .coll
            .find(doc! { "ended_at": open(), "resume_by": { "$lte": now } })
            .sort(doc! { "resume_by": 1 })
            .limit(limit)
            .await?;
        Ok(cursor.try_collect().await?)
    }

    /// The open records naming `agent` as either half, oldest first, at most
    /// `limit` of each (a removal; the two half indexes serve it).
    pub async fn open_naming(
        &self,
        agent: ObjectId,
        limit: i64,
    ) -> DaoResult<Vec<TunnelSessionRecord>> {
        let mut out: Vec<TunnelSessionRecord> = Vec::new();
        for key in ["client.id", "exit.agent_id"] {
            let cursor = self
                .coll
                .find({
                    let mut f = doc! { "ended_at": open() };
                    f.insert(key, agent);
                    f
                })
                .sort(doc! { "created_at": 1 })
                .limit(limit)
                .await?;
            let rows: Vec<TunnelSessionRecord> = cursor.try_collect().await?;
            for row in rows {
                if !out.iter().any(|o| o.id == row.id) {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }
}
