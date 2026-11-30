// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 — the socket table's hour, written down.
//!
//! [`SocketBudget`] counts in memory, and a pod's memory ends with the pod.
//! As each hour of the clock ends, a pod takes its table's hour and writes it
//! as one document of `stats_sockets`: for each role how many identities
//! peaked at how many sockets, and what the budget did or would have done.
//! Counts, and no identity. The number a role's owner gives the budget is
//! chosen from these records.
//!
//! - **The hour is the clock's**, so the pods' records line up. A pod's first
//!   record is short, and so is its last ([`record_now`]).
//! - **The hour is taken whether it is written or not.** The table keeps its
//!   peaks for each identity, so an hour nobody takes would keep every
//!   identity the pod ever saw.
//! - **`stats.enabled = false` stops the write**, like every stats write.
//! - **A record that cannot be written is logged whole and let go.** The
//!   next hour is not held up for it, and the write has a bound of its own.
//! - **A record is its pod's, its process's and its hour's** (`_id`), so a
//!   second write of the same hour replaces the first and a restarted pod
//!   never writes over what the process before it left.

use std::time::Duration;

use bson::{Bson, Document, doc};
use tracing::{debug, warn};

use crate::cluster::identity::PodIdentity;
use crate::state::Core;
use crate::ws::budget::{
    Hour, HourOfRole, HourOfSeats, Level, PEAK_BUCKETS, Role, SocketBudget, wall_ms,
};
use roomler_ai_services::dao::stats::StatsDao;

/// An hour, in milliseconds.
pub const HOUR_MS: i64 = 3_600_000;

/// The record's shape. A reader that meets a later one says so.
pub const RECORD_VERSION: i32 = 1;

/// How often the recorder looks at the clock.
const LOOK: Duration = Duration::from_secs(20);

/// The most an hour's write may take.
const WRITE_WITHIN: Duration = Duration::from_secs(5);

/// The most the last write of a stopping pod may take: every second of a
/// stop is a second its node serves nothing.
const LAST_WRITE_WITHIN: Duration = Duration::from_secs(2);

/// Whether the hour that began at `began_ms` is over at `now_ms`: the
/// clock's hour is a later one. A clock set back is not a new hour, and
/// would name a record this process has written before.
pub fn hour_is_over(began_ms: i64, now_ms: i64) -> bool {
    now_ms.div_euclid(HOUR_MS) > began_ms.div_euclid(HOUR_MS)
}

fn long(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn buckets(peaks: &[u64; 6]) -> Document {
    PEAK_BUCKETS
        .iter()
        .zip(peaks)
        .map(|(name, n)| ((*name).to_string(), Bson::Int64(long(*n))))
        .collect()
}

fn role_document(of: &HourOfRole) -> Document {
    doc! {
        "number": of.number.map(i64::from),
        "identities": long(of.identities),
        "peaks": buckets(&of.peaks),
        "most": i64::from(of.most),
        "waiting_peaks": buckets(&of.waiting_peaks),
        "most_waiting": i64::from(of.most_waiting),
        "would_end": long(of.would_end),
        "would_end_then_worked": long(of.would_end_then_worked),
        "ended": long(of.ended),
        "ended_then_worked": long(of.ended_then_worked),
        "youngest_ms": of.youngest_ms.map(long),
        "waited_out": long(of.waited_out),
        "waited_out_ended": long(of.waited_out_ended),
        "waited_out_then_worked": long(of.waited_out_then_worked),
    }
}

/// Persons' seats in the hour (FR-162 P2), inside the person's role. The
/// record's version is the same with it: a pod that counts no seats writes
/// none, the reader says so, and a read that spans both folds both.
fn seats_document(of: &HourOfSeats) -> Document {
    doc! {
        "level": of.level,
        "peaks": buckets(&of.peaks),
        "most": i64::from(of.most),
        "unnamed": long(of.unnamed),
        "replaced_late": long(of.replaced_late),
        "replaced_over": long(of.replaced_over),
        "newest_told": long(of.newest_told),
        "answered": long(of.answered),
    }
}

/// One pod's hour as its `stats_sockets` document, and the document's `_id`.
///
/// `ts` is the start of the clock's hour the record began in, which the
/// collection's expiry and every read go by. `from` and `to` are what the
/// record really covers.
pub fn hour_document(pod: &PodIdentity, level: Level, hour: &Hour) -> (String, Document) {
    let index = hour.from_ms.div_euclid(HOUR_MS);
    let id = format!("{}:{}:{index}", pod.pod_id, pod.epoch);
    let mut roles = Document::new();
    for (role, of) in [
        (Role::Device, &hour.device),
        (Role::Person, &hour.person),
        (Role::TunnelClient, &hour.tunnel_client),
        (Role::Relay, &hour.relay),
    ] {
        let mut document = role_document(of);
        if role == Role::Person {
            document.insert("seats", seats_document(&hour.seats));
        }
        roles.insert(role.word(), document);
    }
    let document = doc! {
        "v": RECORD_VERSION,
        "ts": bson::DateTime::from_millis(index.saturating_mul(HOUR_MS)),
        "from": bson::DateTime::from_millis(hour.from_ms),
        "to": bson::DateTime::from_millis(hour.to_ms),
        "pod": pod.pod_id.as_str(),
        "epoch": pod.epoch.as_str(),
        "level": level.word(),
        "roles": roles,
    };
    (id, document)
}

/// Take the hour that ends at `now_ms`, and write it down where stats are
/// written at all.
async fn record(
    budget: &SocketBudget,
    stats: &StatsDao,
    pod: &PodIdentity,
    write: bool,
    now_ms: i64,
    within: Duration,
) {
    let hour = budget.take_hour(now_ms);
    if !write {
        return;
    }
    let (id, document) = hour_document(pod, budget.level(), &hour);
    let said = || serde_json::to_string(&hour).unwrap_or_default();
    match tokio::time::timeout(within, stats.put_socket_hour(&id, document)).await {
        Ok(Ok(())) => debug!(from_ms = hour.from_ms, "fr-162: socket hour written"),
        Ok(Err(e)) => {
            warn!(%e, hour = %said(), "fr-162: an hour of the socket table was not written")
        }
        Err(_) => warn!(
            within_ms = u64::try_from(within.as_millis()).unwrap_or(u64::MAX),
            hour = %said(),
            "fr-162: an hour of the socket table was not written in time"
        ),
    }
}

/// Take this pod's socket hours as the clock's hours end, for as long as the
/// pod runs. `None` at `off`: a table that takes no permit holds nothing to
/// take.
pub fn spawn_recorder(core: &Core) -> Option<tokio::task::JoinHandle<()>> {
    if core.socket_budget.level() == Level::Off {
        return None;
    }
    let budget = core.socket_budget.clone();
    let stats = core.stats.clone();
    let pod = core.pod.clone();
    let write = core.settings.stats.enabled;
    Some(tokio::spawn(async move {
        let mut look = tokio::time::interval(LOOK);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            look.tick().await;
            let now_ms = wall_ms();
            if hour_is_over(budget.hour_began_ms(), now_ms) {
                record(&budget, &stats, &pod, write, now_ms, WRITE_WITHIN).await;
            }
        }
    }))
}

/// The hour so far, taken and written now. A pod that is stopping calls this
/// so that its last, short hour is on record, and a test calls it to read
/// what a pod would write.
pub async fn record_now(core: &Core) {
    if core.socket_budget.level() == Level::Off {
        return;
    }
    record(
        &core.socket_budget,
        &core.stats,
        &core.pod,
        core.settings.stats.enabled,
        wall_ms(),
        LAST_WRITE_WITHIN,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use bson::oid::ObjectId;

    use super::*;
    use crate::ws::budget::{Admit, PersonPolicy, Policy, bucket};
    use roomler_ai_services::dao::stats::STATS_SOCKETS;

    fn keys(of: &Document) -> Vec<&str> {
        of.keys().map(String::as_str).collect()
    }

    fn pod() -> PodIdentity {
        PodIdentity {
            pod_id: "pod-a".to_string(),
            epoch: "1a2b3c4d".to_string(),
        }
    }

    #[test]
    fn an_hour_is_over_when_the_clocks_hour_is_a_later_one() {
        let h = HOUR_MS;
        assert!(!hour_is_over(5 * h + 1, 5 * h + 2));
        assert!(!hour_is_over(5 * h, 6 * h - 1));
        assert!(hour_is_over(6 * h - 1, 6 * h));
        assert!(hour_is_over(5 * h + 1, 8 * h));
        // A clock set back is not a new hour: it would name a record the
        // process wrote before, and the write would replace that record.
        assert!(!hour_is_over(6 * h + 5, 6 * h - 5));
        assert!(!hour_is_over(6 * h + 5, 2 * h));
    }

    #[test]
    fn a_record_is_its_pods_its_processs_and_its_hours() {
        let budget = SocketBudget::starting_at(Level::Shadow, 7 * HOUR_MS + 1_234);
        let hour = budget.take_hour(8 * HOUR_MS + 10);
        let (id, document) = hour_document(&pod(), Level::Shadow, &hour);
        assert_eq!(id, "pod-a:1a2b3c4d:7");
        let at = |key: &str| document.get_datetime(key).unwrap().timestamp_millis();
        assert_eq!(at("ts"), 7 * HOUR_MS, "the start of the clock's hour");
        assert_eq!(at("from"), 7 * HOUR_MS + 1_234);
        assert_eq!(at("to"), 8 * HOUR_MS + 10);
        assert_eq!(document.get_str("pod").unwrap(), "pod-a");
        assert_eq!(document.get_str("epoch").unwrap(), "1a2b3c4d");
        assert_eq!(document.get_str("level").unwrap(), "shadow");
        assert_eq!(document.get_i32("v").unwrap(), RECORD_VERSION);

        // The same pod after a restart writes another document for the hour.
        let restarted = PodIdentity {
            epoch: "99999999".to_string(),
            ..pod()
        };
        assert_ne!(hour_document(&restarted, Level::Shadow, &hour).0, id);
        // And the same process's next hour is another one too.
        let next = budget.take_hour(9 * HOUR_MS + 3);
        assert_eq!(
            hour_document(&pod(), Level::Shadow, &next).0,
            "pod-a:1a2b3c4d:8"
        );
    }

    #[test]
    fn a_record_names_every_role_and_every_bucket_and_no_identity() {
        let budget = SocketBudget::starting_at(Level::Shadow, 0);
        let device = ObjectId::new();
        let held: Vec<_> = (0..6)
            .filter_map(|_| budget.admit(Role::Device, device, Policy::waiting_at_most(4)))
            .collect();
        // The oldest was marked at the fifth, and then carries work.
        assert!(held[0].working());
        let hour = budget.take_hour(HOUR_MS);
        let (_, document) = hour_document(&pod(), Level::Shadow, &hour);

        let roles = document.get_document("roles").unwrap();
        assert_eq!(
            roles.keys().map(String::as_str).collect::<Vec<_>>(),
            ["device", "person", "tunnel_client", "relay"]
        );
        let of = roles.get_document("device").unwrap();
        for (key, is) in [
            ("number", 4),
            ("identities", 1),
            ("most", 6),
            ("most_waiting", 6),
            ("would_end", 2),
            ("would_end_then_worked", 1),
            ("ended", 0),
            ("ended_then_worked", 0),
            ("waited_out", 0),
            ("waited_out_ended", 0),
            ("waited_out_then_worked", 0),
        ] {
            assert_eq!(of.get_i64(key).unwrap(), is, "{key}");
        }
        assert!(of.get_i64("youngest_ms").is_ok());
        for key in ["peaks", "waiting_peaks"] {
            let peaks = of.get_document(key).unwrap();
            assert_eq!(
                peaks.keys().map(String::as_str).collect::<Vec<_>>(),
                PEAK_BUCKETS
            );
            assert_eq!(peaks.get_i64("5-8").unwrap(), 1, "{key}");
            assert_eq!(peaks.get_i64("1").unwrap(), 0, "{key}");
        }

        // A role nobody connected as: zeros, and null where there is nothing
        // to say.
        let relay = roles.get_document("relay").unwrap();
        assert_eq!(relay.get("number"), Some(&Bson::Null));
        assert_eq!(relay.get("youngest_ms"), Some(&Bson::Null));
        assert_eq!(relay.get_i64("identities").unwrap(), 0);

        assert!(!document.to_string().contains(&device.to_hex()));
        drop(held);
    }

    /// The wait's counts (FR-162 P3) are fields of every role, apart from
    /// the number's.
    #[test]
    fn a_record_holds_the_waits_counts_apart_from_the_numbers() {
        let budget = SocketBudget::starting_at(Level::Act, 0);
        let client = ObjectId::new();
        let held: Vec<_> = (0..2)
            .filter_map(|_| budget.admit(Role::TunnelClient, client, Policy::COUNTED))
            .collect();
        assert!(held[0].waited_long(true), "its wait ends it at act");
        assert!(!held[1].waited_long(false), "its wait only counts");
        assert!(held[1].working(), "and then it carries work");
        let hour = budget.take_hour(HOUR_MS);
        let (_, document) = hour_document(&pod(), Level::Act, &hour);
        let roles = document.get_document("roles").unwrap();
        let of = roles.get_document("tunnel_client").unwrap();
        for (key, is) in [
            ("waited_out", 2),
            ("waited_out_ended", 1),
            ("waited_out_then_worked", 1),
            ("would_end", 0),
            ("would_end_then_worked", 0),
            ("ended", 0),
            ("ended_then_worked", 0),
        ] {
            assert_eq!(of.get_i64(key).unwrap(), is, "{key}");
        }
        assert_eq!(of.get("youngest_ms"), Some(&Bson::Null));
        for role in ["device", "person", "relay"] {
            let of = roles.get_document(role).unwrap();
            for key in ["waited_out", "waited_out_ended", "waited_out_then_worked"] {
                assert_eq!(of.get_i64(key).unwrap(), 0, "{role}: {key}");
            }
        }
        drop(held);
    }

    /// A person's role carries the seats, by name, and no page's id.
    #[test]
    fn a_persons_record_holds_the_seats_and_no_page() {
        let budget = SocketBudget::starting_at(Level::Shadow, 0);
        let person = ObjectId::new();
        let ceiling = PersonPolicy::seats_at_most(2);
        let held: Vec<_> = [Some("page-one"), Some("page-two"), Some("page-three"), None]
            .into_iter()
            .map(|page| budget.admit_person(person, page, ceiling))
            .collect();
        assert!(held.iter().all(|admit| matches!(admit, Admit::In(Some(_)))));
        let hour = budget.take_hour(HOUR_MS);
        let (_, document) = hour_document(&pod(), Level::Shadow, &hour);

        let roles = document.get_document("roles").unwrap();
        let of = roles.get_document("person").unwrap();
        assert_eq!(of.get_i64("number").unwrap(), 2);
        assert_eq!(of.get_i64("would_end").unwrap(), 1);
        let seats = of.get_document("seats").unwrap();
        assert_eq!(
            seats.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "level",
                "peaks",
                "most",
                "unnamed",
                "replaced_late",
                "replaced_over",
                "newest_told",
                "answered"
            ]
        );
        for (key, is) in [
            ("most", 4),
            ("unnamed", 1),
            ("answered", 1),
            ("newest_told", 0),
        ] {
            assert_eq!(seats.get_i64(key).unwrap(), is, "{key}");
        }
        assert_eq!(seats.get_str("level").unwrap(), "shadow");
        assert_eq!(
            seats.get_document("peaks").unwrap().get_i64("3-4").unwrap(),
            1
        );
        for role in ["device", "tunnel_client", "relay"] {
            assert!(roles.get_document(role).unwrap().get("seats").is_none());
        }
        assert!(!document.to_string().contains("page-one"));
        assert!(!document.to_string().contains(&person.to_hex()));
    }

    /// The fleet read (`scripts/socket-budget-read.cjs`) finds a record by
    /// its collection and reads it by its fields' names. A rename here alone
    /// would leave that read with zeros, and a number chosen from nothing.
    #[test]
    fn the_reader_reads_the_record_the_pod_writes() {
        let reader = include_str!("../../../../scripts/socket-budget-read.cjs");
        let named = |name: &str| {
            let start = format!("const {name} = ");
            reader
                .lines()
                .find_map(|line| line.strip_prefix(start.as_str()))
                .and_then(|rest| rest.strip_suffix(';'))
                .unwrap_or_else(|| panic!("the reader names {name}"))
        };
        let list = |name: &str| -> Vec<&str> {
            named(name)
                .trim_matches(['[', ']'])
                .split(", ")
                .map(|word| word.trim_matches('\''))
                .collect()
        };
        assert_eq!(named("COLLECTION").trim_matches('\''), STATS_SOCKETS);
        assert_eq!(
            named("RECORD_VERSION").parse::<i32>().unwrap(),
            RECORD_VERSION
        );
        assert_eq!(named("HOUR").parse::<i64>().unwrap(), HOUR_MS);
        assert_eq!(list("BUCKETS"), PEAK_BUCKETS);
        // Its tops are each bucket's last peak, so what it counts as over a
        // number is exact.
        let tops = list("BUCKET_TOP");
        assert_eq!(tops.len(), PEAK_BUCKETS.len());
        for (at, top) in tops.iter().enumerate() {
            match top.parse::<u32>() {
                Ok(top) => {
                    assert_eq!(bucket(top), Some(at), "{top}");
                    assert_eq!(bucket(top + 1), Some(at + 1), "{top} + 1");
                }
                Err(_) => {
                    assert_eq!((*top, at), ("Infinity", PEAK_BUCKETS.len() - 1));
                    assert_eq!(bucket(u32::MAX), Some(at));
                }
            }
        }

        let hour = SocketBudget::starting_at(Level::Shadow, 0).take_hour(HOUR_MS);
        let (_, document) = hour_document(&pod(), Level::Shadow, &hour);
        assert_eq!(list("RECORD"), keys(&document));
        let roles = document.get_document("roles").unwrap();
        assert_eq!(list("ROLES"), keys(roles));
        // A role's fields are the reader's four lists together.
        let mut reads = [list("SUMS"), list("MOSTS"), list("OTHERS"), list("WAITS")].concat();
        reads.sort_unstable();
        let mut writes = keys(roles.get_document("device").unwrap());
        writes.sort_unstable();
        assert_eq!(reads, writes);
        // A person's role holds the same fields and its seats, which are the
        // reader's list in the record's order.
        let person = roles.get_document("person").unwrap();
        let mut writes = keys(person);
        writes.retain(|key| *key != "seats");
        writes.sort_unstable();
        assert_eq!(reads, writes);
        assert_eq!(list("SEATS"), keys(person.get_document("seats").unwrap()));
    }

    #[test]
    fn a_count_too_large_for_the_record_is_its_largest() {
        assert_eq!(long(7), 7);
        assert_eq!(long(u64::MAX), i64::MAX);
    }
}
