// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 — how many sockets an identity holds on this pod.
//!
//! One table for every socket role: a device's control socket, a signed-in
//! person's, a tunnel client's, and a device's on the relay. An upgrade takes
//! a [`Permit`] for its identity once the credential is checked and moves it
//! into the socket's task. The permit's drop is the one thing that takes the
//! socket out of the table again, so a count cannot leak: every way out of
//! the task drops it, and so does an upgrade that never completes.
//!
//! The table counts. Where a role's owner gives it a number ([`Policy`]), it
//! also ends an identity's oldest socket that carries no work when a newer
//! one is let in over that number. The rules below are the design, and each
//! of them reads like something that could be simplified away:
//!
//! - **A socket is never refused.** The newest one is the one its client is
//!   waiting on, so it is let in, and it is never the one that is ended.
//! - **A socket that carries work is never ended** ([`Permit::working`]).
//! - **The key is the identity, never the address.** A whole office
//!   reconnects from one address after a roll.
//! - **The lock is a plain mutex, taken and let go between awaits**, and
//!   nothing is woken or logged while it is held.
//!
//! At [`Level::Shadow`] nothing is ended: the table marks the socket `act`
//! would have ended and counts it, and counts again if that socket then goes
//! on to carry work, which is the case a number must not cause.
//!
//! At [`Level::Act`] a socket is ended or it carries work, and never both:
//! [`Permit::working`] is the one step that decides, under the table's lock.
//! A socket told to end before it takes that step hears `false` there and
//! closes. It is counted too: its hello had arrived. That count is a sign
//! and no measure: `docs/real-time.md` says what it holds and what it misses.
//!
//! What a socket does when it is told to end ([`Permit::ended`]), which
//! sockets count as working and how many an identity may hold are its role's
//! owner's to decide. Nothing here knows what a socket carries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use bson::oid::ObjectId;
use serde::Serialize;
use tokio::sync::Notify;
use tracing::{info, warn};

/// How far the budget goes on this pod, in order: `Off < Shadow < Act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// No permit is taken and nothing is counted: the code path of a build
    /// without this table.
    Off,
    /// Sockets are counted, and the one `act` would end is marked. Nothing
    /// is ended.
    Shadow,
    /// A role whose owner gives a number ends sockets by it. A role with no
    /// number is counted, as at `Shadow`.
    Act,
}

impl Level {
    /// The level a setting's word names, or `None` for a word that names no
    /// level.
    pub fn named(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "act" => Some(Self::Act),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Act => "act",
        }
    }
}

/// Whose socket it is. An identity is counted for each role apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// A device's control socket (`/ws?role=agent`).
    Device,
    /// A signed-in person's socket (`/ws`).
    Person,
    /// A tunnel client's socket (`/ws?role=tunnel-client`).
    TunnelClient,
    /// A device's socket on the relay (`/derp`).
    Relay,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Device, Role::Person, Role::TunnelClient, Role::Relay];

    pub fn word(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Person => "person",
            Self::TunnelClient => "tunnel_client",
            Self::Relay => "relay",
        }
    }

    fn at(self) -> usize {
        match self {
            Self::Device => 0,
            Self::Person => 1,
            Self::TunnelClient => 2,
            Self::Relay => 3,
        }
    }
}

/// What a role's owner tells the table when it takes a permit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Policy {
    /// How many sockets that carry no work yet an identity holds before the
    /// oldest of them is ended. `None`: the role's sockets are only counted.
    pub waiting_at_most: Option<usize>,
}

impl Policy {
    /// The role's sockets are counted and never ended.
    pub const COUNTED: Policy = Policy {
        waiting_at_most: None,
    };

    pub const fn waiting_at_most(n: usize) -> Policy {
        Policy {
            waiting_at_most: Some(n),
        }
    }
}

/// A socket's end signal: raised once by the table, heard by the socket's
/// task wherever it waits.
#[derive(Default)]
struct End {
    raised: AtomicBool,
    told: Notify,
}

impl End {
    fn raise(&self) {
        self.raised.store(true, Ordering::SeqCst);
        self.told.notify_waiters();
    }

    async fn heard(&self) {
        loop {
            // Made before the flag is read, so a raise after the read is
            // heard: `notify_waiters` wakes every `Notified` made before it,
            // polled or not.
            let told = self.told.notified();
            if self.raised.load(Ordering::SeqCst) {
                return;
            }
            told.await;
        }
    }
}

/// One socket of an identity.
struct Slot {
    id: u64,
    since: Instant,
    /// It carries work, and the budget never ends it.
    working: bool,
    /// Told to end (`act`). It is on its way out and is not counted again.
    ending: bool,
    /// The one `act` would have ended (`shadow`). It stays, and is not
    /// counted against the number again.
    marked: bool,
    /// Told to end, and its hello had arrived by then: [`Permit::working`]
    /// answered `false`. Counted once.
    late: bool,
    end: Arc<End>,
}

impl Slot {
    /// Counts against its identity's number.
    fn counts(&self) -> bool {
        !self.working && !self.ending && !self.marked
    }

    /// Held with no work yet.
    fn waits(&self) -> bool {
        !self.working && !self.ending
    }
}

/// What one identity held at most in the hour, and how often its number was
/// passed.
#[derive(Default, Clone, Copy)]
struct Peak {
    all: u32,
    waiting: u32,
    over: u32,
}

/// What the budget did, or at `shadow` would have done, for one role.
#[derive(Default, Clone, Copy)]
struct Tally {
    would_end: u64,
    would_end_then_worked: u64,
    ended: u64,
    ended_then_worked: u64,
}

#[derive(Default)]
struct Table {
    /// Each identity's sockets, oldest first.
    held: HashMap<(Role, ObjectId), Vec<Slot>>,
    /// The hour's peaks, kept for an identity that has left too.
    peaks: HashMap<(Role, ObjectId), Peak>,
    boot: [Tally; 4],
    hour: [Tally; 4],
    /// The youngest socket the budget ended or marked this hour.
    youngest_ms: [Option<u64>; 4],
    /// When the hour being counted began, in Unix milliseconds.
    since_ms: i64,
    /// The number each role's owner last gave: what an hour's ended and
    /// marked sockets were measured against.
    numbers: [Option<u32>; 4],
}

struct Shared {
    level: Level,
    next: AtomicU64,
    table: Mutex<Table>,
}

impl Shared {
    /// The table, also after a panic under the lock: every write to it is
    /// whole before the next statement, so a poisoned table is still right.
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The wall clock, in Unix milliseconds.
pub fn wall_ms() -> i64 {
    bson::DateTime::now().timestamp_millis()
}

/// What to say, after the lock, about one socket over its identity's number.
struct Over {
    age_ms: u64,
    held: usize,
    times: u32,
}

/// The pod's table of sockets by identity. Cheap to clone: one table.
#[derive(Clone)]
pub struct SocketBudget(Arc<Shared>);

impl SocketBudget {
    pub fn new(level: Level) -> Self {
        Self::starting_at(level, wall_ms())
    }

    /// A table whose first hour began at `since_ms` (Unix milliseconds).
    pub fn starting_at(level: Level, since_ms: i64) -> Self {
        Self(Arc::new(Shared {
            level,
            next: AtomicU64::new(1),
            table: Mutex::new(Table {
                since_ms,
                ..Table::default()
            }),
        }))
    }

    /// From the setting's word, and never above `at_most`, the most this
    /// build's sockets do: a level they could not act on would mark sockets
    /// as ended that nothing closes. A word that names no level is `off`.
    /// Both cases are said once, here.
    pub fn from_setting(word: &str, at_most: Level) -> Self {
        let named = Level::named(word).unwrap_or_else(|| {
            warn!(
                word,
                "ws.socket_budget names no level (off, shadow, act): the socket budget is off"
            );
            Level::Off
        });
        if named > at_most {
            warn!(
                asked = named.word(),
                runs_at = at_most.word(),
                "ws.socket_budget asks for more than this build's sockets do"
            );
        }
        Self::new(named.min(at_most))
    }

    pub fn level(&self) -> Level {
        self.0.level
    }

    /// Let a socket of `identity` in and count it. `None` at
    /// [`Level::Off`]. The socket's task holds the permit for as long as the
    /// socket lives.
    ///
    /// Never a refusal: where the identity is over `policy`'s number, its
    /// oldest socket with no work yet is ended (`act`) or marked (`shadow`),
    /// and never the one let in here.
    pub fn admit(&self, role: Role, identity: ObjectId, policy: Policy) -> Option<Permit> {
        self.admit_as(role, identity, policy, false)
    }

    /// [`admit`](Self::admit) for a socket that carries work from its first
    /// frame: a role with no hello to wait for. It is counted, it never
    /// waits, and so no number is held against it.
    ///
    /// Not `admit` followed by [`Permit::working`]: between the two the
    /// socket would have waited, and every identity's hour would read as
    /// one waiting socket that never was.
    pub fn admit_working(&self, role: Role, identity: ObjectId) -> Option<Permit> {
        self.admit_as(role, identity, Policy::COUNTED, true)
    }

    fn admit_as(
        &self,
        role: Role,
        identity: ObjectId,
        policy: Policy,
        working: bool,
    ) -> Option<Permit> {
        let level = self.0.level;
        if level == Level::Off {
            return None;
        }
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let end = Arc::new(End::default());
        let key = (role, identity);
        let r = role.at();
        let mut to_end: Vec<Arc<End>> = Vec::new();
        let mut to_say: Vec<Over> = Vec::new();
        {
            let mut table = self.0.table();
            let Table {
                held,
                peaks,
                boot,
                hour,
                youngest_ms,
                numbers,
                ..
            } = &mut *table;
            // A socket let in at work says nothing about its role's number.
            if !working {
                numbers[r] = policy.waiting_at_most.map(count);
            }
            let slots = held.entry(key).or_default();
            slots.push(Slot {
                id,
                since: Instant::now(),
                working,
                ending: false,
                marked: false,
                late: false,
                end: end.clone(),
            });
            let peak = peaks.entry(key).or_default();
            peak.all = peak.all.max(count(slots.len()));
            peak.waiting = peak
                .waiting
                .max(count(slots.iter().filter(|s| s.waits()).count()));
            if let Some(most) = policy.waiting_at_most {
                // One socket for each one over the number. A socket already
                // told to end, or marked, is not counted again, so a burst of
                // admits ends each socket once. Each turn takes one socket
                // out of the count, and the turns are bounded by the sockets
                // held all the same: nothing here can spin under the lock.
                for _ in 0..slots.len() {
                    if slots.iter().filter(|s| s.counts()).count() <= most {
                        break;
                    }
                    // The oldest that counts, and never the one let in here.
                    let Some(oldest) = slots.iter_mut().find(|s| s.counts() && s.id != id) else {
                        break;
                    };
                    let age_ms =
                        u64::try_from(oldest.since.elapsed().as_millis()).unwrap_or(u64::MAX);
                    if level == Level::Act {
                        oldest.ending = true;
                        // The flag in the same step, so `is_ended` and the
                        // table never differ. `raise`, after the lock, wakes.
                        oldest.end.raised.store(true, Ordering::SeqCst);
                        to_end.push(oldest.end.clone());
                        boot[r].ended += 1;
                        hour[r].ended += 1;
                    } else {
                        oldest.marked = true;
                        boot[r].would_end += 1;
                        hour[r].would_end += 1;
                    }
                    youngest_ms[r] = Some(youngest_ms[r].map_or(age_ms, |y| y.min(age_ms)));
                    peak.over = peak.over.saturating_add(1);
                    // 1, 2, 4, 8...: an identity that stays over its number
                    // does not fill the log.
                    if peak.over.is_power_of_two() {
                        to_say.push(Over {
                            age_ms,
                            held: slots.len(),
                            times: peak.over,
                        });
                    }
                }
            }
        }
        for end in to_end {
            end.raise();
        }
        for over in to_say {
            info!(
                role = role.word(),
                identity = %identity,
                level = level.word(),
                held = over.held,
                at_most = ?policy.waiting_at_most,
                age_ms = over.age_ms,
                times_this_hour = over.times,
                "socket budget: an identity is over its number of waiting sockets, and its oldest one {}",
                if level == Level::Act { "is ended" } else { "would be ended at act" }
            );
        }
        Some(Permit {
            shared: self.0.clone(),
            role,
            identity,
            id,
            end,
        })
    }

    /// What `role` holds on this pod now.
    pub fn gauges(&self, role: Role) -> Gauges {
        self.all_gauges()[role.at()]
    }

    /// Every role's gauges under one lock, for the pod's status snapshot.
    pub fn snapshot(&self) -> serde_json::Value {
        let [device, person, tunnel_client, relay] = self.all_gauges();
        serde_json::json!({
            "level": self.0.level.word(),
            "device": device,
            "person": person,
            "tunnel_client": tunnel_client,
            "relay": relay,
        })
    }

    fn all_gauges(&self) -> [Gauges; 4] {
        let mut roles = [Gauges::default(); 4];
        let table = self.0.table();
        for ((role, _), slots) in table.held.iter() {
            let of = &mut roles[role.at()];
            let waiting = slots.iter().filter(|s| s.waits()).count();
            of.sockets += slots.len();
            of.identities += 1;
            of.most = of.most.max(slots.len());
            of.waiting += waiting;
            of.waiting_identities += usize::from(waiting > 0);
            of.most_waiting = of.most_waiting.max(waiting);
            of.ending += slots.iter().filter(|s| s.ending).count();
        }
        for role in Role::ALL {
            let (of, tally) = (&mut roles[role.at()], table.boot[role.at()]);
            of.would_end_total = tally.would_end;
            of.would_end_then_worked_total = tally.would_end_then_worked;
            of.ended_total = tally.ended;
            of.ended_then_worked_total = tally.ended_then_worked;
        }
        roles
    }

    /// When the hour being counted began, in Unix milliseconds.
    pub fn hour_began_ms(&self) -> i64 {
        self.0.table().since_ms
    }

    /// The hour's record, and the start of the next one at `now_ms`: what
    /// each role's identities held at most, in [`PEAK_BUCKETS`], with counts
    /// and no identity. The next hour starts from what is held now.
    ///
    /// The peaks are kept for each identity, also one that has left, so a
    /// table whose hour is never taken keeps every identity it ever saw:
    /// whoever builds a table that counts takes its hours
    /// (`ws::budget_record`).
    pub fn take_hour(&self, now_ms: i64) -> Hour {
        let mut roles: [HourOfRole; 4] = Default::default();
        let from_ms;
        {
            let mut table = self.0.table();
            from_ms = std::mem::replace(&mut table.since_ms, now_ms);
            let Table {
                held,
                peaks,
                hour,
                youngest_ms,
                numbers,
                ..
            } = &mut *table;
            for ((role, _), peak) in peaks.drain() {
                let of = &mut roles[role.at()];
                of.identities += 1;
                if let Some(b) = bucket(peak.all) {
                    of.peaks[b] += 1;
                }
                if let Some(b) = bucket(peak.waiting) {
                    of.waiting_peaks[b] += 1;
                }
                of.most = of.most.max(peak.all);
                of.most_waiting = of.most_waiting.max(peak.waiting);
            }
            for role in Role::ALL {
                let r = role.at();
                let tally = std::mem::take(&mut hour[r]);
                roles[r].would_end = tally.would_end;
                roles[r].would_end_then_worked = tally.would_end_then_worked;
                roles[r].ended = tally.ended;
                roles[r].ended_then_worked = tally.ended_then_worked;
                roles[r].youngest_ms = youngest_ms[r].take();
                roles[r].number = numbers[r];
            }
            for (key, slots) in held.iter() {
                peaks.insert(
                    *key,
                    Peak {
                        all: count(slots.len()),
                        waiting: count(slots.iter().filter(|s| s.waits()).count()),
                        over: 0,
                    },
                );
            }
        }
        let [device, person, tunnel_client, relay] = roles;
        Hour {
            from_ms,
            to_ms: now_ms,
            device,
            person,
            tunnel_client,
            relay,
        }
    }
}

/// What a role holds on this pod now, and what the budget has done for it
/// since the pod started.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Gauges {
    pub sockets: usize,
    pub identities: usize,
    /// The most sockets one identity holds.
    pub most: usize,
    /// Sockets with no work yet.
    pub waiting: usize,
    pub waiting_identities: usize,
    pub most_waiting: usize,
    /// Told to end and still held by their tasks.
    pub ending: usize,
    pub would_end_total: u64,
    /// Marked at shadow, and then went on to carry work.
    pub would_end_then_worked_total: u64,
    pub ended_total: u64,
    /// Ended at act, and its hello had arrived by then: the socket closed
    /// all the same.
    pub ended_then_worked_total: u64,
}

/// The buckets an identity's peak falls in: how many sockets it held at most
/// in the hour.
pub const PEAK_BUCKETS: [&str; 6] = ["1", "2", "3-4", "5-8", "9-16", "17+"];

pub(super) fn bucket(peak: u32) -> Option<usize> {
    match peak {
        0 => None,
        1 => Some(0),
        2 => Some(1),
        3..=4 => Some(2),
        5..=8 => Some(3),
        9..=16 => Some(4),
        _ => Some(5),
    }
}

/// One role's hour.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct HourOfRole {
    /// Identities that held a socket in the hour.
    pub identities: u64,
    /// How many of them peaked in each of [`PEAK_BUCKETS`].
    pub peaks: [u64; 6],
    pub most: u32,
    /// The same for sockets with no work yet. An identity that held none is
    /// in no bucket.
    pub waiting_peaks: [u64; 6],
    pub most_waiting: u32,
    pub would_end: u64,
    pub would_end_then_worked: u64,
    pub ended: u64,
    pub ended_then_worked: u64,
    /// How long the youngest socket the budget ended, or marked, had been
    /// held.
    pub youngest_ms: Option<u64>,
    /// The number the role's owner last gave: what the four counts above
    /// were measured against. `None`: the role is counted only.
    pub number: Option<u32>,
}

/// One pod's hour: counts, and no identity.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Hour {
    /// When it began and when it was taken, in Unix milliseconds. A pod's
    /// first hour begins when the pod does.
    pub from_ms: i64,
    pub to_ms: i64,
    pub device: HourOfRole,
    pub person: HourOfRole,
    pub tunnel_client: HourOfRole,
    pub relay: HourOfRole,
}

/// One socket's place in the table. Its drop takes the socket out.
pub struct Permit {
    shared: Arc<Shared>,
    role: Role,
    identity: ObjectId,
    id: u64,
    end: Arc<End>,
}

impl Permit {
    /// The socket has work to carry: from here the budget never ends it.
    ///
    /// `false` if the budget ended this socket first (`act`). Its end is
    /// already told, so its task closes it and takes the work up nowhere.
    /// That socket is counted (`ended_then_worked`): a hello had reached a
    /// socket the budget ended, from a daemon that may still hold it.
    ///
    /// One step under the table's lock, so a socket is ended or at work and
    /// never both. Without it, a socket told to end between its task's last
    /// wait and this call would go on working while the table counted it as
    /// ended.
    #[must_use = "a socket the budget ended closes: it does not go on to carry work"]
    pub fn working(&self) -> bool {
        let r = self.role.at();
        let (goes_on, late) = {
            let mut table = self.shared.table();
            let Table {
                held, boot, hour, ..
            } = &mut *table;
            let Some(slot) = held
                .get_mut(&(self.role, self.identity))
                .and_then(|slots| slots.iter_mut().find(|s| s.id == self.id))
            else {
                return true;
            };
            if slot.working {
                return true;
            }
            if slot.ending {
                if slot.late {
                    return false;
                }
                slot.late = true;
                boot[r].ended_then_worked += 1;
                hour[r].ended_then_worked += 1;
                (false, Some(hour[r].ended_then_worked))
            } else {
                slot.working = true;
                if slot.marked {
                    boot[r].would_end_then_worked += 1;
                    hour[r].would_end_then_worked += 1;
                    (true, Some(hour[r].would_end_then_worked))
                } else {
                    (true, None)
                }
            }
        };
        if let Some(times) = late
            && times.is_power_of_two()
        {
            warn!(
                role = self.role.word(),
                identity = %self.identity,
                role_times_this_hour = times,
                "socket budget: a socket had work to carry, and the budget {}",
                if goes_on { "would have ended it at act" } else { "had ended it" }
            );
        }
        goes_on
    }

    /// Resolves once the budget has ended this socket. The socket's task
    /// selects on it wherever it waits, and closes.
    pub async fn ended(&self) {
        self.end.heard().await
    }

    pub fn is_ended(&self) -> bool {
        self.end.raised.load(Ordering::SeqCst)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut table = self.shared.table();
        let key = (self.role, self.identity);
        if let Some(slots) = table.held.get_mut(&key) {
            slots.retain(|s| s.id != self.id);
            if slots.is_empty() {
                table.held.remove(&key);
            }
        }
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit")
            .field("role", &self.role)
            .field("identity", &self.identity)
            .field("id", &self.id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who() -> ObjectId {
        ObjectId::new()
    }

    /// `n` sockets of one identity, let in one after another.
    fn let_in(
        budget: &SocketBudget,
        role: Role,
        id: ObjectId,
        policy: Policy,
        n: usize,
    ) -> Vec<Permit> {
        (0..n)
            .map(|_| budget.admit(role, id, policy).expect("a permit"))
            .collect()
    }

    fn ended(permits: &[Permit]) -> Vec<bool> {
        permits.iter().map(Permit::is_ended).collect()
    }

    #[test]
    fn a_word_that_names_no_level_is_none_and_the_table_made_from_it_is_off() {
        for (word, level) in [
            ("off", Level::Off),
            ("shadow", Level::Shadow),
            (" Act ", Level::Act),
        ] {
            assert_eq!(Level::named(word), Some(level), "{word:?}");
            assert_eq!(Level::named(level.word()), Some(level));
        }
        for word in ["", "on", "enforce", "true", "1"] {
            assert_eq!(Level::named(word), None, "{word:?}");
            assert_eq!(
                SocketBudget::from_setting(word, Level::Act).level(),
                Level::Off
            );
        }
    }

    #[test]
    fn a_setting_never_runs_above_what_the_build_does() {
        for (word, at_most, runs_at) in [
            ("act", Level::Act, Level::Act),
            ("act", Level::Shadow, Level::Shadow),
            ("shadow", Level::Act, Level::Shadow),
            ("off", Level::Shadow, Level::Off),
            ("act", Level::Off, Level::Off),
        ] {
            let budget = SocketBudget::from_setting(word, at_most);
            assert_eq!(budget.level(), runs_at, "{word} capped at {at_most:?}");
        }
    }

    #[test]
    fn at_off_no_permit_exists_and_nothing_is_counted() {
        let budget = SocketBudget::new(Level::Off);
        let id = who();
        assert!(
            budget
                .admit(Role::Device, id, Policy::waiting_at_most(1))
                .is_none()
        );
        assert!(budget.admit(Role::Device, id, Policy::COUNTED).is_none());
        assert_eq!(budget.gauges(Role::Device), Gauges::default());
        let hour = budget.take_hour(wall_ms());
        assert_eq!(
            (hour.device, hour.person, hour.tunnel_client, hour.relay),
            Default::default()
        );
    }

    #[test]
    fn a_permit_counts_and_its_drop_takes_the_count_back() {
        let budget = SocketBudget::new(Level::Shadow);
        let (a, b) = (who(), who());
        let mut of_a = let_in(&budget, Role::Device, a, Policy::COUNTED, 3);
        let of_b = let_in(&budget, Role::Device, b, Policy::COUNTED, 1);
        let now = budget.gauges(Role::Device);
        assert_eq!((now.sockets, now.identities, now.most), (4, 2, 3));
        assert_eq!(
            (now.waiting, now.waiting_identities, now.most_waiting),
            (4, 2, 3)
        );

        // The middle one leaves: the other two stay, in their order.
        drop(of_a.remove(1));
        let now = budget.gauges(Role::Device);
        assert_eq!((now.sockets, now.identities, now.most), (3, 2, 2));

        drop(of_a);
        drop(of_b);
        assert_eq!(budget.gauges(Role::Device), Gauges::default());
        // Nothing of an identity that left is still held.
        assert!(budget.0.table().held.is_empty());
    }

    #[test]
    fn an_upgrade_that_never_completes_counts_nothing() {
        // The upgrade moves its permit into the socket's task. Where the
        // upgrade never completes, that task never runs and is dropped with
        // what it holds.
        let budget = SocketBudget::new(Level::Shadow);
        let permit = budget.admit(Role::Person, who(), Policy::COUNTED);
        let task = async move {
            let _held = permit;
        };
        assert_eq!(budget.gauges(Role::Person).sockets, 1);
        drop(task);
        assert_eq!(budget.gauges(Role::Person).sockets, 0);
    }

    #[test]
    fn over_the_number_the_oldest_waiting_socket_is_ended_and_the_newest_never_is() {
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let policy = Policy::waiting_at_most(2);
        let mut held = let_in(&budget, Role::Device, id, policy, 2);
        assert_eq!(ended(&held), [false, false], "at the number nothing ends");

        held.extend(let_in(&budget, Role::Device, id, policy, 1));
        assert_eq!(ended(&held), [true, false, false], "one over: the oldest");

        held.extend(let_in(&budget, Role::Device, id, policy, 1));
        assert_eq!(ended(&held), [true, true, false, false], "the next oldest");

        let now = budget.gauges(Role::Device);
        assert_eq!((now.sockets, now.waiting, now.ending), (4, 2, 2));
        assert_eq!((now.ended_total, now.would_end_total), (2, 0));
    }

    #[test]
    fn a_working_socket_is_never_ended() {
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let policy = Policy::waiting_at_most(1);
        let first = budget.admit(Role::Device, id, policy).unwrap();
        assert!(first.working());
        // Five more, each over the number while the one before it waits.
        let later = let_in(&budget, Role::Device, id, policy, 5);
        assert!(!first.is_ended(), "the working socket stays");
        assert_eq!(ended(&later), [true, true, true, true, false]);
        // The four that were ended take no work up, and the one that waits
        // does. Nothing is left to end.
        let went_on: Vec<bool> = later.iter().map(Permit::working).collect();
        assert_eq!(went_on, [false, false, false, false, true]);
        // Two more: the first of them waits when the second is let in, so
        // one socket is over the number. It is that one, and neither of the
        // two older sockets at work.
        let newer = let_in(&budget, Role::Device, id, policy, 2);
        assert_eq!(ended(&newer), [true, false]);
        assert!(
            !first.is_ended() && !later[4].is_ended(),
            "a socket at work is never chosen"
        );
    }

    #[test]
    fn a_socket_is_ended_or_at_work_and_never_both() {
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let policy = Policy::waiting_at_most(1);
        let held = let_in(&budget, Role::Device, id, policy, 2);
        assert_eq!(ended(&held), [true, false]);
        // Told to end before its work came: it does not take the work up,
        // and a second ask answers the same and counts nothing more.
        assert!(!held[0].working());
        assert!(!held[0].working());
        let now = budget.gauges(Role::Device);
        assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 1));
        assert_eq!(
            (now.sockets, now.waiting, now.ending),
            (2, 1, 1),
            "it is on its way out, and not at work"
        );
        // The one let in goes on, and no later socket ends it.
        assert!(held[1].working());
        let later = let_in(&budget, Role::Device, id, policy, 2);
        assert!(!held[1].is_ended());
        assert_eq!(ended(&later), [true, false]);
        let now = budget.gauges(Role::Device);
        assert_eq!((now.ended_total, now.ended_then_worked_total), (2, 1));
    }

    #[test]
    fn a_number_of_zero_still_lets_the_newest_in() {
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let policy = Policy::waiting_at_most(0);
        let first = budget.admit(Role::Device, id, policy).unwrap();
        assert!(!first.is_ended(), "the only socket is the newest one");
        let second = budget.admit(Role::Device, id, policy).unwrap();
        assert!(first.is_ended() && !second.is_ended());
    }

    #[test]
    fn a_socket_told_to_end_is_not_counted_again_while_its_task_still_holds_it() {
        // A burst: ten sockets let in before any ended task has run. Each
        // socket over the number is ended once, and the count never runs
        // away with the sockets that are on their way out.
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let held = let_in(&budget, Role::Device, id, Policy::waiting_at_most(4), 10);
        assert_eq!(ended(&held).iter().filter(|e| **e).count(), 6);
        assert_eq!(ended(&held)[6..], [false, false, false, false]);
        assert_eq!(budget.gauges(Role::Device).ended_total, 6);
    }

    #[test]
    fn at_shadow_nothing_is_ended_and_the_count_says_what_act_would_have_done() {
        let act = SocketBudget::new(Level::Act);
        let shadow = SocketBudget::new(Level::Shadow);
        let id = who();
        let policy = Policy::waiting_at_most(4);
        let at_act = let_in(&act, Role::Device, id, policy, 10);
        let at_shadow = let_in(&shadow, Role::Device, id, policy, 10);
        assert_eq!(ended(&at_shadow), [false; 10]);
        let (a, s) = (act.gauges(Role::Device), shadow.gauges(Role::Device));
        assert_eq!(s.would_end_total, a.ended_total, "the same six");
        assert_eq!((s.ended_total, s.ending), (0, 0));
        assert_eq!(s.waiting, 10, "at shadow all ten are still held, waiting");
        drop(at_act);
    }

    #[test]
    fn a_role_with_no_number_is_only_counted_at_act_too() {
        let budget = SocketBudget::new(Level::Act);
        let held = let_in(&budget, Role::Person, who(), Policy::COUNTED, 40);
        assert_eq!(ended(&held), [false; 40]);
        let now = budget.gauges(Role::Person);
        assert_eq!((now.sockets, now.most, now.ended_total), (40, 40, 0));
    }

    #[test]
    fn a_socket_let_in_at_work_is_counted_and_never_waits() {
        let budget = SocketBudget::starting_at(Level::Act, 0);
        let (person, device) = (who(), who());
        let held: Vec<Permit> = (0..3)
            .map(|_| {
                budget
                    .admit_working(Role::Person, person)
                    .expect("a permit")
            })
            .collect();
        let now = budget.gauges(Role::Person);
        assert_eq!(
            (now.sockets, now.most, now.waiting, now.most_waiting),
            (3, 3, 0, 0)
        );
        // Called working again, it changes nothing and counts nothing.
        assert!(held[0].working());
        assert_eq!(budget.gauges(Role::Person).would_end_then_worked_total, 0);
        assert_eq!(ended(&held), [false; 3]);

        // It says nothing about its role's number, and takes no place among
        // the sockets that wait.
        let waiting = let_in(&budget, Role::Device, device, Policy::waiting_at_most(1), 1);
        let at_work = budget
            .admit_working(Role::Device, device)
            .expect("a permit");
        assert_eq!(ended(&waiting), [false]);
        assert!(!at_work.is_ended());

        let hour = budget.take_hour(3_600_000);
        assert_eq!(
            (hour.person.most, hour.person.most_waiting),
            (3, 0),
            "three held, none of them waiting"
        );
        assert_eq!(hour.person.peaks, [0, 0, 1, 0, 0, 0]);
        assert_eq!(hour.person.waiting_peaks, [0; 6]);
        assert_eq!(hour.person.number, None);
        assert_eq!(
            (
                hour.device.most,
                hour.device.most_waiting,
                hour.device.number
            ),
            (2, 1, Some(1))
        );

        let off = SocketBudget::new(Level::Off);
        assert!(off.admit_working(Role::Person, who()).is_none());
    }

    #[test]
    fn a_socket_shadow_marked_that_then_works_is_counted() {
        let budget = SocketBudget::new(Level::Shadow);
        let id = who();
        let policy = Policy::waiting_at_most(1);
        let held = let_in(&budget, Role::Device, id, policy, 3);
        // The newest was not marked: its work says nothing against the number.
        assert!(held[2].working());
        assert_eq!(budget.gauges(Role::Device).would_end_then_worked_total, 0);
        // The oldest was marked, and now carries work: at act it would have
        // been ended before it could. At shadow it goes on.
        assert!(held[0].working());
        assert!(held[0].working());
        let now = budget.gauges(Role::Device);
        assert_eq!(
            (now.would_end_total, now.would_end_then_worked_total),
            (2, 1)
        );
    }

    #[test]
    fn identities_and_roles_are_counted_apart() {
        let budget = SocketBudget::new(Level::Act);
        let (a, b) = (who(), who());
        let policy = Policy::waiting_at_most(1);
        let on_a = let_in(&budget, Role::Device, a, policy, 1);
        let on_b = let_in(&budget, Role::Device, b, policy, 1);
        // The same id as another role: a device's relay socket.
        let relay = let_in(&budget, Role::Relay, a, policy, 1);
        assert_eq!(ended(&on_a), [false]);
        assert_eq!(ended(&on_b), [false]);
        assert_eq!(ended(&relay), [false]);
        assert_eq!(budget.gauges(Role::Device).identities, 2);
        assert_eq!(budget.gauges(Role::Relay).identities, 1);
        assert_eq!(budget.gauges(Role::TunnelClient), Gauges::default());
    }

    #[test]
    fn the_snapshot_names_the_level_and_every_role() {
        let budget = SocketBudget::new(Level::Shadow);
        let _held = let_in(&budget, Role::TunnelClient, who(), Policy::COUNTED, 2);
        let snapshot = budget.snapshot();
        assert_eq!(snapshot["level"], "shadow");
        assert_eq!(snapshot["tunnel_client"]["sockets"], 2);
        assert_eq!(snapshot["tunnel_client"]["most"], 2);
        for role in Role::ALL {
            assert!(snapshot[role.word()].is_object(), "{}", role.word());
        }
    }

    #[test]
    fn a_peak_falls_in_its_bucket() {
        let buckets = [0, 1, 2, 3, 4, 5, 8, 9, 16, 17, 4000].map(bucket);
        assert_eq!(
            buckets,
            [
                None,
                Some(0),
                Some(1),
                Some(2),
                Some(2),
                Some(3),
                Some(3),
                Some(4),
                Some(4),
                Some(5),
                Some(5)
            ]
        );
        assert_eq!(PEAK_BUCKETS.len(), 6);
    }

    #[test]
    fn an_hours_record_holds_peaks_in_buckets_and_the_next_starts_from_what_is_held() {
        let budget = SocketBudget::starting_at(Level::Shadow, 1_000);
        assert_eq!(budget.hour_began_ms(), 1_000);
        let policy = Policy::waiting_at_most(2);
        let (a, b, c) = (who(), who(), who());
        // `a` peaks at five and keeps its oldest. `b` holds one and leaves.
        // `c` holds two that both carry work.
        let mut of_a = let_in(&budget, Role::Device, a, policy, 5);
        of_a.truncate(1);
        drop(let_in(&budget, Role::Device, b, policy, 1));
        let of_c = let_in(&budget, Role::Device, c, policy, 2);
        for permit in &of_c {
            assert!(permit.working());
        }
        let person = let_in(&budget, Role::Person, who(), Policy::COUNTED, 17);

        let hour = budget.take_hour(3_601_000);
        assert_eq!((hour.from_ms, hour.to_ms), (1_000, 3_601_000));
        assert_eq!(budget.hour_began_ms(), 3_601_000);
        assert_eq!(hour.device.identities, 3);
        assert_eq!(hour.device.peaks, [1, 1, 0, 1, 0, 0], "b 1, c 2, a 5");
        assert_eq!(hour.device.waiting_peaks, [1, 1, 0, 1, 0, 0]);
        assert_eq!((hour.device.most, hour.device.most_waiting), (5, 5));
        assert_eq!(hour.device.would_end, 3, "a's third, fourth and fifth");
        assert_eq!((hour.device.number, hour.person.number), (Some(2), None));
        assert!(hour.device.youngest_ms.is_some());
        assert_eq!(hour.person.peaks, [0, 0, 0, 0, 0, 1]);
        assert_eq!((hour.person.identities, hour.person.most), (1, 17));
        assert_eq!(hour.relay, HourOfRole::default());

        // The next hour: `b` is gone, `a` holds one that waits, `c` two that
        // work, and nothing was over a number in it.
        let next = budget.take_hour(7_200_000);
        assert_eq!((next.from_ms, next.to_ms), (3_601_000, 7_200_000));
        assert_eq!(next.device.identities, 2);
        assert_eq!(next.device.peaks, [1, 1, 0, 0, 0, 0]);
        assert_eq!(next.device.waiting_peaks, [1, 0, 0, 0, 0, 0]);
        assert_eq!((next.device.would_end, next.device.youngest_ms), (0, None));
        assert_eq!(
            next.device.number,
            Some(2),
            "nobody was let in, and it stays"
        );
        assert_eq!(next.person.peaks, [0, 0, 0, 0, 0, 1]);

        // The record holds counts and no identity.
        let written = serde_json::to_string(&hour).unwrap();
        for id in [a, b, c] {
            assert!(!written.contains(&id.to_hex()), "{written}");
        }
        drop((of_a, of_c, person));
    }

    #[test]
    fn an_ended_socket_leaves_the_table_when_its_task_drops_the_permit() {
        let budget = SocketBudget::new(Level::Act);
        let mut held = let_in(&budget, Role::Device, who(), Policy::waiting_at_most(4), 10);
        held.retain(|permit| !permit.is_ended());
        let now = budget.gauges(Role::Device);
        assert_eq!((now.sockets, now.waiting, now.ending), (4, 4, 0));
    }

    #[tokio::test]
    async fn a_socket_hears_its_end_told_before_it_waits_or_while_it_does() {
        use std::time::Duration;
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let policy = Policy::waiting_at_most(1);
        let first = budget.admit(Role::Device, id, policy).unwrap();
        let second = budget.admit(Role::Device, id, policy).unwrap();

        // Told before it waited.
        tokio::time::timeout(Duration::from_secs(5), first.ended())
            .await
            .expect("an end raised before the socket waited is heard");

        // Told while it waits.
        let waiting = tokio::spawn(async move {
            second.ended().await;
            second
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "nothing ended the second yet");
        let third = budget.admit(Role::Device, id, policy).unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("an end raised while the socket waits is heard")
            .unwrap();
        assert!(second.is_ended() && !third.is_ended());

        // A socket nobody ended hears nothing.
        let heard = tokio::time::timeout(Duration::from_millis(50), third.ended()).await;
        assert!(heard.is_err());
    }

    #[test]
    fn a_table_poisoned_by_a_panic_under_its_lock_still_counts() {
        let budget = SocketBudget::new(Level::Shadow);
        let held = let_in(&budget, Role::Device, who(), Policy::COUNTED, 1);
        let poisoner = budget.clone();
        let panicked = std::thread::spawn(move || {
            let _table = poisoner.0.table.lock().unwrap();
            panic!("under the lock");
        })
        .join();
        assert!(panicked.is_err() && budget.0.table.is_poisoned());

        let more = let_in(&budget, Role::Device, who(), Policy::COUNTED, 2);
        assert_eq!(budget.gauges(Role::Device).sockets, 3);
        drop((held, more));
        assert_eq!(budget.gauges(Role::Device).sockets, 0);
    }
}
