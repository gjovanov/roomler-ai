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
//!
//! **A socket that waits for its work has a time for it** (FR-162 P3: a
//! tunnel client's socket and a device's relay socket). Its task keeps the
//! clock and asks [`Permit::waited_long`] once that time has passed. With
//! its role's wait set, the socket is ended at `act`, and at `shadow` it is
//! taken out of its number's count from there, as at `act`. Unset, the wait
//! only counts. The wait's counts are its own (`waited_out` and the two
//! counted from it), apart from the number's: a socket the number marked and
//! the wait counted is counted once by each.
//!
//! **A person's sockets go by seats** ([`SocketBudget::admit_person`], FR-162
//! P2). No page has an answer for a socket the budget ended: it dials again
//! 3 s later whatever happened. So a number of sockets would end the socket
//! a page is using. Instead each page a person has open names itself and
//! holds one seat:
//!
//! - **A page's newest socket takes its seat at any count**, so a page that
//!   dials again is always let in. The sockets it replaced share the seat,
//!   are not counted again, and are left to end as they do with no budget: a
//!   call is tied to the connection that joined it, and its page may be
//!   taking that call over on the new socket. The budget ends a replaced
//!   socket only once [`REPLACED_FOR`] has passed, or when its seat keeps
//!   [`REPLACED_KEPT`] and the page replaces one more. Its time does not end
//!   it while a call or a session runs on it ([`Mark`]), and the count takes
//!   one that carries one only when each of them does: a seat keeps no more
//!   than [`REPLACED_KEPT`], whatever runs on them.
//! - **The number is a ceiling of seats.** One page more is let in, and the
//!   seat open longest that carries no call and no session ([`Mark`]) is the
//!   one ended, with its page told ([`Ended::Told`]).
//! - **Two dials are answered instead**, and they are the two cases where a
//!   person's newest socket is not let in: when every seat carries a call or
//!   a session the newest page is the one told, and a socket that names no
//!   page is answered before its upgrade completes ([`Admit::Answered`]), so
//!   that a page which cannot be told is never the reason another seat ends.
//!
//! With no number given for persons, all of this is counted and nothing ends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

/// How many sockets a page's seat keeps beside its newest one. A page that
/// replaces one more has the oldest of them that carries no call and no
/// session ended, and the oldest of them all when each carries one: a seat
/// keeps no more than this, whatever runs on its sockets.
///
/// Past what a page does in the time a call's join needs. A join that went
/// into a dead socket is made again about 18 s later (10 s for its answer,
/// 8 s for the new socket). In that time a page dials six or seven times at
/// 3 s apart, and at once only to move its socket for a remote-control
/// session: seven times in a row at most.
pub const REPLACED_KEPT: usize = 16;

/// How long a socket its page replaced is left to end by itself: a person's
/// socket that delivers no frame is ended after that long with no budget.
pub const REPLACED_FOR: Duration = Duration::from_secs(90);

/// What a page reads when its seat is ended at the ceiling
/// ([`Ended::Told`]): a text frame of this type, then the close frame.
pub const SEAT_ENDED_TYPE: &str = "socket:seat_ended";

/// The code of that close frame, in the range private use owns (4000 to
/// 4999). No other close of this server carries it, so a page tells its
/// seat's end from every other end by the code alone.
pub const SEAT_ENDED_CODE: u16 = 4030;

/// The reason of that close frame, for whoever reads a page's console.
pub const SEAT_ENDED_REASON: &str = "seat-ended";

/// What the budget's end of a socket asks of the socket's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// Drop it with nothing written: a waiting socket over its identity's
    /// number, or a socket its page replaced. Nobody listens on it.
    Dropped,
    /// Tell its page first, with a line and a close code of its own: a
    /// person's seat that ends at the ceiling. Its page waits for its person.
    Told,
}

/// What a person's dial is measured against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PersonPolicy {
    /// The ceiling: how many seats a person holds before one page more ends
    /// a seat. `None`: seats are counted, and nothing ends.
    pub seats_at_most: Option<usize>,
}

impl PersonPolicy {
    /// A person's seats are counted and nothing ends.
    pub const COUNTED: PersonPolicy = PersonPolicy {
        seats_at_most: None,
    };

    pub const fn seats_at_most(n: usize) -> PersonPolicy {
        PersonPolicy {
            seats_at_most: Some(n),
        }
    }
}

/// What the table answers a person's dial.
#[derive(Debug)]
pub enum Admit {
    /// Let in: the socket's task holds the permit. `None` at [`Level::Off`].
    ///
    /// The permit can be ended already ([`Permit::is_ended`], with
    /// [`Ended::Told`]): every seat of its person carries a call or a
    /// session, so this newest page is the one told. Its task tells it and
    /// closes, and takes nothing up.
    In(Option<Permit>),
    /// Answered ahead of the upgrade: a socket that names no page, with its
    /// person at the ceiling. No seat ends for it, and nothing is held.
    Answered,
}

/// What [`Permit::replaced_long`] finds of a socket its page replaced, once
/// its time is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacedLong {
    /// The budget ends it here: its task drops it with nothing written.
    Ends,
    /// It stays: counted, as with no number for persons and at `shadow`, or
    /// not replaced at all.
    Stays,
    /// A call or a session runs on it ([`Mark`]), so it stays and nothing
    /// is counted. Its task asks again once none does
    /// ([`Permit::unmarked`]).
    Carries,
}

/// A socket's end signal: raised once by the table, heard by the socket's
/// task wherever it waits.
#[derive(Default)]
struct End {
    raised: AtomicBool,
    /// Its page is told ([`Ended::Told`]). Set before `raised`.
    page_told: AtomicBool,
    /// A newer socket of its page took the seat.
    replaced: AtomicBool,
    told: Notify,
}

impl End {
    fn raise(&self) {
        self.raised.store(true, Ordering::SeqCst);
        self.told.notify_waiters();
    }

    /// Resolves once a newer socket of this socket's page has taken its seat.
    async fn heard_replaced(&self) {
        loop {
            // As `heard`: made before the flag is read.
            let told = self.told.notified();
            if self.replaced.load(Ordering::SeqCst) {
                return;
            }
            told.await;
        }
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
    /// Its wait for work ran out while it waited ([`Permit::waited_long`]).
    /// Counted once, in the wait's own counts (`waited_out`).
    waited: bool,
    /// Its wait ended it (`act`), or with its role's wait setting given
    /// would have (`shadow`). It is not counted against its identity's
    /// number again.
    wait_ends: bool,
    end: Arc<End>,
    /// A person's socket: the page it names. `None` for a socket that names
    /// none, and for every other role.
    page: Option<Arc<str>>,
    /// When its seat opened. Each socket that takes a page's seat is handed
    /// it by the one it replaces.
    seat_since: Instant,
    /// A newer socket of its page took the seat then. It shares the seat.
    replaced: Option<Instant>,
    /// The calls and sessions that run on it ([`Mark`]).
    marks: u32,
    /// What its connection goes by where a module names it
    /// ([`Permit::connection`]).
    conn: Option<Arc<str>>,
}

/// The seat a person's socket belongs to: its page's, or one of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seat<'a> {
    Page(&'a str),
    Alone(u64),
}

impl Slot {
    /// One socket of a role that goes by a number of sockets.
    fn plain(id: u64, working: bool, end: Arc<End>) -> Slot {
        let now = Instant::now();
        Slot {
            id,
            since: now,
            working,
            ending: false,
            marked: false,
            late: false,
            waited: false,
            wait_ends: false,
            end,
            page: None,
            seat_since: now,
            replaced: None,
            marks: 0,
            conn: None,
        }
    }

    fn seat(&self) -> Seat<'_> {
        match self.page.as_deref() {
            Some(page) => Seat::Page(page),
            None => Seat::Alone(self.id),
        }
    }

    /// Holds its seat against the ceiling: not told to end, and not the one
    /// `act` would have ended.
    fn seated(&self) -> bool {
        !self.ending && !self.marked
    }

    /// Counts against its identity's number: no work, not told to end, not
    /// marked, and not taken out of the number by its wait.
    fn counts(&self) -> bool {
        !self.working && !self.ending && !self.marked && !self.wait_ends
    }

    /// Held with no work yet.
    fn waits(&self) -> bool {
        !self.working && !self.ending
    }
}

/// The seat open longest that carries no call and no session, among one
/// person's seats that hold one against the ceiling: its page (or the id of
/// its one socket), and when it opened. A seat carries one while any socket
/// of it does, the ones its page replaced included: a page that has dialed
/// again has its call on the older socket until it takes it over.
fn idle_seat(slots: &[Slot]) -> Option<(Option<Arc<str>>, u64, Instant)> {
    let mut best: Option<&Slot> = None;
    for slot in slots.iter().filter(|s| s.seated()) {
        let seat = slot.seat();
        let works = slots
            .iter()
            .any(|s| !s.ending && s.seat() == seat && s.marks > 0);
        if works {
            continue;
        }
        if best.is_none_or(|b| (slot.seat_since, slot.id) < (b.seat_since, b.id)) {
            best = Some(slot);
        }
    }
    best.map(|s| (s.page.clone(), s.id, s.seat_since))
}

/// One line for a person at the ceiling of pages, said after the lock.
fn say_ceiling(
    identity: ObjectId,
    level: Level,
    policy: PersonPolicy,
    what: &str,
    held: usize,
    times: u32,
) {
    info!(
        role = Role::Person.word(),
        identity = %identity,
        level = level.word(),
        held,
        seats_at_most = ?policy.seats_at_most,
        times_this_hour = times,
        "socket budget: a person is at the ceiling of pages, and {what}"
    );
}

/// What one identity held at most in the hour, and how often its number was
/// passed.
#[derive(Default, Clone, Copy)]
struct Peak {
    all: u32,
    waiting: u32,
    over: u32,
    /// A person's seats.
    seats: u32,
}

/// What the budget did, or at `shadow` would have done, for one role. The
/// first four are the number's, and the last three the wait's (FR-162 P3):
/// a socket the number marked and the wait counted is counted once in each.
#[derive(Default, Clone, Copy)]
struct Tally {
    would_end: u64,
    would_end_then_worked: u64,
    ended: u64,
    ended_then_worked: u64,
    waited_out: u64,
    waited_out_ended: u64,
    waited_out_then_worked: u64,
}

/// What the seat rules did, or with nothing to act on would have done.
/// Persons only. A seat that ends at the ceiling is in [`Tally`].
#[derive(Default, Clone, Copy)]
struct SeatTally {
    /// Sockets let in that named no page.
    unnamed: u64,
    /// Replaced sockets still held when [`REPLACED_FOR`] had passed, each
    /// once no call and no session ran on it.
    replaced_late: u64,
    /// Replaced sockets a seat held beyond [`REPLACED_KEPT`]: for each one
    /// over, the oldest with no call and no session on it, and the oldest of
    /// them all when each carried one.
    replaced_over: u64,
    /// Newest pages told, with every seat carrying a call or a session.
    newest_told: u64,
    /// Sockets that named no page, answered at the ceiling.
    answered: u64,
}

/// How many seats the sockets `of` hold: one for each page, and one for each
/// socket that names none.
fn seats_of<'a>(of: impl Iterator<Item = &'a Slot>) -> usize {
    let mut seen: Vec<Seat<'a>> = Vec::new();
    for slot in of {
        if !seen.contains(&slot.seat()) {
            seen.push(slot.seat());
        }
    }
    seen.len()
}

/// The seats of one person's sockets that are held against the ceiling. At
/// `shadow` a seat `act` would have ended is not one of them, and neither is
/// a socket `act` would not have let in: each is counted once, and the
/// ceiling is read as `act` would have left it.
fn seats(slots: &[Slot]) -> usize {
    seats_of(slots.iter().filter(|s| s.seated()))
}

/// The seats one person's sockets hold, whatever `act` would have done.
fn seats_held(slots: &[Slot]) -> usize {
    seats_of(slots.iter().filter(|s| !s.ending))
}

#[derive(Default)]
struct Table {
    /// Each identity's sockets, oldest first.
    held: HashMap<(Role, ObjectId), Vec<Slot>>,
    /// The hour's peaks, kept for an identity that has left too.
    peaks: HashMap<(Role, ObjectId), Peak>,
    boot: [Tally; 4],
    hour: [Tally; 4],
    seat_boot: SeatTally,
    seat_hour: SeatTally,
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
    /// How long a socket its page replaced is left, in milliseconds.
    replaced_for_ms: AtomicU64,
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
            replaced_for_ms: AtomicU64::new(
                u64::try_from(REPLACED_FOR.as_millis()).unwrap_or(u64::MAX),
            ),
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

    /// How long a socket its page replaced is left before the budget ends
    /// it: [`REPLACED_FOR`].
    pub fn replaced_for(&self) -> Duration {
        Duration::from_millis(self.0.replaced_for_ms.load(Ordering::Relaxed))
    }

    /// A test's own time for [`replaced_for`](Self::replaced_for). A
    /// deployment never calls it: the time is the design's, and is measured
    /// against what a page does while it moves a call to its next socket.
    #[doc(hidden)]
    pub fn set_replaced_for(&self, time: Duration) {
        self.0.replaced_for_ms.store(
            u64::try_from(time.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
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
            slots.push(Slot::plain(id, working, end.clone()));
            let peak = peaks.entry(key).or_default();
            peak.all = peak.all.max(count(slots.len()));
            peak.waiting = peak
                .waiting
                .max(count(slots.iter().filter(|s| s.waits()).count()));
            if role == Role::Person {
                // However a person's socket is let in, it is a seat.
                peak.seats = peak.seats.max(count(seats_held(slots)));
            }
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

    /// Let a person's socket in and count it (FR-162 P2). `page` is the page
    /// the dial names, if it names one.
    ///
    /// A page's own replacement is let in at any count. One page more than
    /// the ceiling is let in too, and the seat open longest that carries no
    /// call and no session ends for it. Two dials are answered instead: see
    /// [`Admit`]. With no number in `policy`, and at [`Level::Shadow`],
    /// nothing ends: the table marks what `act` would have ended, and counts
    /// each case.
    pub fn admit_person(
        &self,
        identity: ObjectId,
        page: Option<&str>,
        policy: PersonPolicy,
    ) -> Admit {
        let level = self.0.level;
        if level == Level::Off {
            return Admit::In(None);
        }
        let acts = self.0.level == Level::Act && policy.seats_at_most.is_some();
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let end = Arc::new(End::default());
        let key = (Role::Person, identity);
        let r = Role::Person.at();
        let mut to_wake: Vec<Arc<End>> = Vec::new();
        let mut to_say: Option<(&'static str, usize, u32)> = None;
        {
            let mut table = self.0.table();
            let Table {
                held,
                peaks,
                boot,
                hour,
                seat_boot,
                seat_hour,
                youngest_ms,
                numbers,
                ..
            } = &mut *table;
            numbers[r] = policy.seats_at_most.map(count);
            let slots = held.entry(key).or_default();
            let now = Instant::now();
            let mut slot = Slot::plain(id, true, end.clone());
            slot.page = page.map(Arc::from);
            // The seat its page holds, when it holds one.
            let own = page.and_then(|p| {
                slots
                    .iter()
                    .filter(|s| !s.ending && s.page.as_deref() == Some(p))
                    .map(|s| s.seat_since)
                    .min()
            });
            let mut over: Option<&'static str> = None;
            if let (Some(since), Some(p)) = (own, page) {
                // The page's own replacement: it takes the seat at any count,
                // and the socket it replaces shares the seat from here.
                slot.seat_since = since;
                let of_page = |s: &Slot| !s.ending && s.page.as_deref() == Some(p);
                // Counting only: a seat `act` would have ended stays that
                // seat when its page dials again. At `act` its page waits
                // for its person there, so the dial opens no seat here, and
                // the seat is counted once however often its page dials.
                if slots
                    .iter()
                    .any(|s| of_page(s) && s.replaced.is_none() && s.marked)
                {
                    slot.marked = true;
                    slot.late = slots.iter().any(|s| of_page(s) && s.late);
                }
                for older in slots
                    .iter_mut()
                    .filter(|s| of_page(s) && s.replaced.is_none())
                {
                    older.replaced = Some(now);
                    older.end.replaced.store(true, Ordering::SeqCst);
                    to_wake.push(older.end.clone());
                }
                // The oldest of more than the seat keeps that carries no call
                // and no session: a page that has dialed again has its call on
                // an older socket until it takes it over. When each carries
                // one, the oldest of them all: a seat keeps no more than
                // `REPLACED_KEPT` whatever runs on them, so what one person
                // holds here has a bound for any page. One turn takes one
                // socket out of the count, so the turns are bounded.
                let kept = |s: &Slot| of_page(s) && !s.marked && s.replaced.is_some();
                for _ in 0..slots.len() {
                    if slots.iter().filter(|s| kept(s)).count() <= REPLACED_KEPT {
                        break;
                    }
                    let Some(oldest) = slots
                        .iter_mut()
                        .filter(|s| kept(s))
                        .min_by_key(|s| (s.marks > 0, s.replaced, s.id))
                    else {
                        break;
                    };
                    if acts {
                        oldest.ending = true;
                        oldest.end.raised.store(true, Ordering::SeqCst);
                        to_wake.push(oldest.end.clone());
                    } else {
                        oldest.marked = true;
                    }
                    seat_boot.replaced_over += 1;
                    seat_hour.replaced_over += 1;
                }
            } else if let Some(most) = policy.seats_at_most
                && seats(slots) >= most
            {
                // A new seat at the ceiling.
                if page.is_none() {
                    // A page that cannot be told is never the reason another
                    // seat ends: its dial is answered ahead of the upgrade.
                    seat_boot.answered += 1;
                    seat_hour.answered += 1;
                    over = Some(if acts {
                        "a socket that names no page is answered ahead of its upgrade"
                    } else {
                        "a socket that names no page would be answered ahead of its upgrade at act"
                    });
                    if acts {
                        let held_now = slots.len();
                        // A person who holds nothing here has no hour to
                        // count in, and leaves no entry behind.
                        let said = if held_now == 0 {
                            held.remove(&key);
                            None
                        } else {
                            let peak = peaks.entry(key).or_default();
                            peak.over = peak.over.saturating_add(1);
                            peak.over.is_power_of_two().then_some(peak.over)
                        };
                        drop(table);
                        if let (Some(what), Some(times)) = (over, said) {
                            say_ceiling(identity, level, policy, what, held_now, times);
                        }
                        return Admit::Answered;
                    }
                    // Counting only: it is let in, and it is no seat that
                    // `act` would have had to make room for.
                    slot.marked = true;
                } else if let Some((seat_page, seat_id, since)) = idle_seat(slots) {
                    // The seat open longest that carries no call and no
                    // session. Every socket of it ends, and its newest one
                    // tells its page.
                    let of_seat = |s: &Slot| match seat_page.as_deref() {
                        Some(p) => s.page.as_deref() == Some(p),
                        None => s.id == seat_id,
                    };
                    for s in slots.iter_mut().filter(|s| !s.ending && of_seat(s)) {
                        if acts {
                            s.ending = true;
                            if s.replaced.is_none() {
                                s.end.page_told.store(true, Ordering::SeqCst);
                            }
                            s.end.raised.store(true, Ordering::SeqCst);
                            to_wake.push(s.end.clone());
                        } else {
                            s.marked = true;
                        }
                    }
                    let age_ms = u64::try_from(now.saturating_duration_since(since).as_millis())
                        .unwrap_or(u64::MAX);
                    if acts {
                        boot[r].ended += 1;
                        hour[r].ended += 1;
                    } else {
                        boot[r].would_end += 1;
                        hour[r].would_end += 1;
                    }
                    youngest_ms[r] = Some(youngest_ms[r].map_or(age_ms, |y| y.min(age_ms)));
                    over = Some(if acts {
                        "the seat open longest with no call and no session is ended, and its page is told"
                    } else {
                        "the seat open longest with no call and no session would be ended at act"
                    });
                } else {
                    // Every seat carries a call or a session: nothing live
                    // is cut, and this newest page is the one told.
                    seat_boot.newest_told += 1;
                    seat_hour.newest_told += 1;
                    if acts {
                        slot.ending = true;
                        end.page_told.store(true, Ordering::SeqCst);
                        end.raised.store(true, Ordering::SeqCst);
                    } else {
                        slot.marked = true;
                    }
                    over = Some(if acts {
                        "every seat carries a call or a session, so the newest page is told"
                    } else {
                        "every seat carries a call or a session, so the newest page would be told at act"
                    });
                }
            }
            if page.is_none() {
                seat_boot.unnamed += 1;
                seat_hour.unnamed += 1;
            }
            slots.push(slot);
            let peak = peaks.entry(key).or_default();
            peak.all = peak.all.max(count(slots.len()));
            peak.seats = peak.seats.max(count(seats_held(slots)));
            if let Some(what) = over {
                peak.over = peak.over.saturating_add(1);
                if peak.over.is_power_of_two() {
                    to_say = Some((what, slots.len(), peak.over));
                }
            }
        }
        for end in to_wake {
            end.told.notify_waiters();
        }
        if let Some((what, held_now, times)) = to_say {
            say_ceiling(identity, level, policy, what, held_now, times);
        }
        Admit::In(Some(Permit {
            shared: self.0.clone(),
            role: Role::Person,
            identity,
            id,
            end,
        }))
    }

    /// What `role` holds on this pod now.
    pub fn gauges(&self, role: Role) -> Gauges {
        self.all_gauges()[role.at()]
    }

    /// Every role's gauges under one lock, and then persons' seats, for the
    /// pod's status snapshot.
    pub fn snapshot(&self) -> serde_json::Value {
        let [device, person, tunnel_client, relay] = self.all_gauges();
        serde_json::json!({
            "level": self.0.level.word(),
            "device": device,
            "person": person,
            "tunnel_client": tunnel_client,
            "relay": relay,
            "person_seats": self.seat_gauges(),
        })
    }

    /// What persons' pages hold on this pod now.
    pub fn seat_gauges(&self) -> SeatGauges {
        let table = self.0.table();
        let mut of = SeatGauges::default();
        for ((role, _), slots) in table.held.iter() {
            if *role != Role::Person {
                continue;
            }
            let held = seats_held(slots);
            of.seats += held;
            of.most_seats = of.most_seats.max(held);
            of.replaced += slots
                .iter()
                .filter(|s| !s.ending && s.replaced.is_some())
                .count();
            of.unnamed += slots
                .iter()
                .filter(|s| !s.ending && s.page.is_none())
                .count();
        }
        let tally = table.seat_boot;
        of.unnamed_total = tally.unnamed;
        of.replaced_late_total = tally.replaced_late;
        of.replaced_over_total = tally.replaced_over;
        of.newest_told_total = tally.newest_told;
        of.answered_total = tally.answered;
        of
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
            of.waited_out_total = tally.waited_out;
            of.waited_out_ended_total = tally.waited_out_ended;
            of.waited_out_then_worked_total = tally.waited_out_then_worked;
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
        let mut of_seats = HourOfSeats::default();
        let from_ms;
        {
            let mut table = self.0.table();
            from_ms = std::mem::replace(&mut table.since_ms, now_ms);
            let Table {
                held,
                peaks,
                hour,
                seat_hour,
                youngest_ms,
                numbers,
                ..
            } = &mut *table;
            let tally = std::mem::take(seat_hour);
            of_seats.level = self.0.level.word();
            of_seats.unnamed = tally.unnamed;
            of_seats.replaced_late = tally.replaced_late;
            of_seats.replaced_over = tally.replaced_over;
            of_seats.newest_told = tally.newest_told;
            of_seats.answered = tally.answered;
            for ((role, _), peak) in peaks.drain() {
                if role == Role::Person {
                    if let Some(b) = bucket(peak.seats) {
                        of_seats.peaks[b] += 1;
                    }
                    of_seats.most = of_seats.most.max(peak.seats);
                }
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
                roles[r].waited_out = tally.waited_out;
                roles[r].waited_out_ended = tally.waited_out_ended;
                roles[r].waited_out_then_worked = tally.waited_out_then_worked;
            }
            for (key, slots) in held.iter() {
                peaks.insert(
                    *key,
                    Peak {
                        all: count(slots.len()),
                        waiting: count(slots.iter().filter(|s| s.waits()).count()),
                        over: 0,
                        seats: if key.0 == Role::Person {
                            count(seats_held(slots))
                        } else {
                            0
                        },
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
            seats: of_seats,
        }
    }
}

/// What persons' pages hold on this pod now, and what the seat rules have
/// done, or with nothing to act on would have done, since the pod started.
/// A seat that ended at the ceiling is in the person's [`Gauges`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SeatGauges {
    pub seats: usize,
    /// The most seats one person holds.
    pub most_seats: usize,
    /// Sockets their page replaced, still held.
    pub replaced: usize,
    /// Sockets that name no page.
    pub unnamed: usize,
    pub unnamed_total: u64,
    /// Replaced sockets still held when [`REPLACED_FOR`] had passed, each
    /// once no call and no session ran on it.
    pub replaced_late_total: u64,
    /// Replaced sockets a seat held beyond [`REPLACED_KEPT`]: for each one
    /// over, the oldest with no call and no session on it, and the oldest of
    /// them all when each carried one.
    pub replaced_over_total: u64,
    /// Newest pages told, with every seat carrying a call or a session.
    pub newest_told_total: u64,
    /// Sockets that named no page, answered at the ceiling.
    pub answered_total: u64,
}

/// Persons' seats in one hour. The seats that ended at the ceiling are the
/// person's `ended` and `would_end` in [`HourOfRole`], measured against its
/// `number`, which is the ceiling.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct HourOfSeats {
    /// How far a person's seats went on this pod: [`Level::word`]. At `act`
    /// with a number in force, a peak is at most that number.
    pub level: &'static str,
    /// How many persons peaked in each of [`PEAK_BUCKETS`], by seats.
    pub peaks: [u64; 6],
    pub most: u32,
    pub unnamed: u64,
    pub replaced_late: u64,
    pub replaced_over: u64,
    pub newest_told: u64,
    pub answered: u64,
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
    /// Sockets still waiting when their wait for work ran out (FR-162 P3),
    /// at every level. The four counts above are the number's alone.
    pub waited_out_total: u64,
    /// Of those, the ones the wait ended: at `act`, with the role's wait
    /// setting given.
    pub waited_out_ended_total: u64,
    /// Of those whose wait ran out, the ones work reached after: the socket
    /// went on to carry work, or its work frame reached it once ended.
    pub waited_out_then_worked_total: u64,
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
    /// The wait's own counts (FR-162 P3), apart from the number's: sockets
    /// still waiting when their wait for work ran out, at every level; of
    /// those, the ones the wait ended (`act`, with the role's wait setting
    /// given); and of those whose wait ran out, the ones work reached after.
    pub waited_out: u64,
    pub waited_out_ended: u64,
    pub waited_out_then_worked: u64,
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
    /// Persons' seats (FR-162 P2).
    pub seats: HourOfSeats,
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
    /// That socket is counted: a hello had reached a socket the budget
    /// ended, from a daemon that may still hold it. It is the number's
    /// (`ended_then_worked`) where the number ended it, and the wait's
    /// (`waited_out_then_worked`) where its wait had run out.
    ///
    /// One step under the table's lock, so a socket is ended or at work and
    /// never both. Without it, a socket told to end between its task's last
    /// wait and this call would go on working while the table counted it as
    /// ended.
    #[must_use = "a socket the budget ended closes: it does not go on to carry work"]
    pub fn working(&self) -> bool {
        let r = self.role.at();
        let (goes_on, by_number, by_wait) = {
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
            if slot.late {
                return false;
            }
            // Work has reached the socket, once: it goes on to carry it, or
            // it was told to end first. Each count that holds the socket
            // counts it here.
            let goes_on = !slot.ending;
            if goes_on {
                slot.working = true;
            } else {
                slot.late = true;
            }
            // The number's: a socket it marked, or one it ended. A socket
            // told to end that the number did not end, its wait ended.
            let by_number = if goes_on && slot.marked {
                boot[r].would_end_then_worked += 1;
                hour[r].would_end_then_worked += 1;
                Some(hour[r].would_end_then_worked)
            } else if !goes_on && !slot.wait_ends {
                boot[r].ended_then_worked += 1;
                hour[r].ended_then_worked += 1;
                Some(hour[r].ended_then_worked)
            } else {
                None
            };
            // The wait's: a socket still waiting when its wait ran out.
            let by_wait = if slot.waited {
                boot[r].waited_out_then_worked += 1;
                hour[r].waited_out_then_worked += 1;
                Some(hour[r].waited_out_then_worked)
            } else {
                None
            };
            (goes_on, by_number, by_wait)
        };
        if let Some(times) = by_number
            && times.is_power_of_two()
        {
            warn!(
                role = self.role.word(),
                identity = %self.identity,
                role_times_this_hour = times,
                "socket budget: a socket had work to carry, and the budget {}",
                if goes_on {
                    "would have ended it at act"
                } else {
                    "had ended it"
                }
            );
        }
        if let Some(times) = by_wait
            && times.is_power_of_two()
        {
            warn!(
                role = self.role.word(),
                identity = %self.identity,
                ended = !goes_on,
                role_times_this_hour = times,
                "socket budget: a socket had work to carry after its wait for work ran out"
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

    /// What the budget's end asks of this socket's task, once it has ended
    /// the socket.
    pub fn end(&self) -> Option<Ended> {
        if !self.is_ended() {
            return None;
        }
        Some(if self.end.page_told.load(Ordering::SeqCst) {
            Ended::Told
        } else {
            Ended::Dropped
        })
    }

    /// Resolves once a newer socket of this socket's page has taken its
    /// seat. The socket's task then leaves it [`REPLACED_FOR`] and asks
    /// [`replaced_long`](Self::replaced_long).
    pub async fn replaced(&self) {
        self.end.heard_replaced().await
    }

    /// A socket its page replaced has had its time. [`ReplacedLong::Ends`]:
    /// the budget ends it here, and its task drops it with nothing written.
    /// [`ReplacedLong::Stays`]: it is counted and it stays, as with no number
    /// for persons and at `shadow`. [`ReplacedLong::Carries`]: a call or a
    /// session runs on it, so it is neither ended nor counted, and its task
    /// asks again once none does ([`unmarked`](Self::unmarked)). A page that
    /// has dialed again has its call on the older socket until it takes it
    /// over.
    ///
    /// The table keeps no clock for it: the socket's task does, so that a
    /// socket that ends by itself first costs nothing.
    #[must_use = "a replaced socket the budget ended is dropped by its task"]
    pub fn replaced_long(&self) -> ReplacedLong {
        let level = self.shared.level;
        let mut table = self.shared.table();
        let Table {
            held,
            seat_boot,
            seat_hour,
            numbers,
            ..
        } = &mut *table;
        let acts = level == Level::Act && numbers[self.role.at()].is_some();
        let Some(slot) = held
            .get_mut(&(self.role, self.identity))
            .and_then(|slots| slots.iter_mut().find(|s| s.id == self.id))
        else {
            return ReplacedLong::Stays;
        };
        if slot.ending {
            return ReplacedLong::Ends;
        }
        if slot.replaced.is_none() || slot.marked {
            return ReplacedLong::Stays;
        }
        if slot.marks > 0 {
            return ReplacedLong::Carries;
        }
        seat_boot.replaced_late += 1;
        seat_hour.replaced_late += 1;
        if acts {
            slot.ending = true;
            slot.end.raised.store(true, Ordering::SeqCst);
            ReplacedLong::Ends
        } else {
            slot.marked = true;
            ReplacedLong::Stays
        }
    }

    /// Resolves once no call and no session runs on this socket, at once
    /// when none does. A replaced socket's task waits here while
    /// [`replaced_long`](Self::replaced_long) answers
    /// [`ReplacedLong::Carries`]: the drop of its last [`Mark`] wakes it.
    pub async fn unmarked(&self) {
        loop {
            // As `End::heard`: made before the count is read, so a mark's
            // drop after the read is heard.
            let told = self.end.told.notified();
            if !self.carries() {
                return;
            }
            told.await;
        }
    }

    /// A call or a session runs on this socket.
    fn carries(&self) -> bool {
        let table = self.shared.table();
        table
            .held
            .get(&(self.role, self.identity))
            .and_then(|slots| slots.iter().find(|s| s.id == self.id))
            .is_some_and(|slot| slot.marks > 0)
    }

    /// A socket that carries no work has waited the time its role gives it
    /// for its work (FR-162 P3: a tunnel client's socket for its session or
    /// an admitted overlay join, a relay socket for its registration). `true`: the
    /// budget ends it here, and its task drops it with nothing written.
    /// `false`: it stays.
    ///
    /// `ends` is the role's wait setting. Set, the wait ends the socket at
    /// `act`, and at `shadow` the socket is taken out of its identity's
    /// number's count from there, as at `act`. Unset, the wait only counts,
    /// at every level, and the socket is still held against its number.
    /// The counts are the wait's own: `waited_out` at every level,
    /// `waited_out_ended` where it ends the socket, and
    /// `waited_out_then_worked` once work reaches the socket after. The
    /// number's four counts and the youngest
    /// are the number's alone. A socket at work, one already counted and one
    /// the budget already ended are not counted again, and only the last
    /// answers `true`.
    ///
    /// One step under the table's lock, so a socket is ended here or at work
    /// and never both. The table keeps no clock for it: the socket's task
    /// does, as for [`replaced_long`](Self::replaced_long).
    #[must_use = "a socket whose wait the budget ended is dropped by its task"]
    pub fn waited_long(&self, ends: bool) -> bool {
        let level = self.shared.level;
        let r = self.role.at();
        let end = {
            let mut table = self.shared.table();
            let Table {
                held, boot, hour, ..
            } = &mut *table;
            let Some(slot) = held
                .get_mut(&(self.role, self.identity))
                .and_then(|slots| slots.iter_mut().find(|s| s.id == self.id))
            else {
                return false;
            };
            if slot.ending {
                return true;
            }
            // A socket the number marked still waits, and its wait counts
            // it: once by each.
            if slot.working || slot.waited {
                return false;
            }
            slot.waited = true;
            boot[r].waited_out += 1;
            hour[r].waited_out += 1;
            if !ends {
                return false;
            }
            // Out of its identity's number from here, at `shadow` as at
            // `act`.
            slot.wait_ends = true;
            if level != Level::Act {
                return false;
            }
            slot.ending = true;
            // The flag in the same step, as at an admit over the number.
            slot.end.raised.store(true, Ordering::SeqCst);
            boot[r].waited_out_ended += 1;
            hour[r].waited_out_ended += 1;
            slot.end.clone()
        };
        end.raise();
        true
    }

    /// What this socket's connection goes by where a module names it, so
    /// that a call or a session on it can be marked ([`SocketBudget::mark`]).
    pub fn connection(&self, name: &str) {
        let mut table = self.shared.table();
        if let Some(slot) = table
            .held
            .get_mut(&(self.role, self.identity))
            .and_then(|slots| slots.iter_mut().find(|s| s.id == self.id))
        {
            slot.conn = Some(Arc::from(name));
        }
    }
}

/// A call or a session that runs on a person's connection. While it is held
/// that connection's seat is never the one ended at the ceiling. A socket
/// its page replaced is not ended by its time while it carries one, and is
/// the last its seat's count takes. Its drop takes the mark off, and so
/// does the socket's own end.
pub struct Mark {
    shared: Arc<Shared>,
    identity: ObjectId,
    id: u64,
}

impl Drop for Mark {
    fn drop(&mut self) {
        // The last mark of a replaced socket wakes its task, which waits for
        // it in `Permit::unmarked`. Woken after the lock.
        let freed = {
            let mut table = self.shared.table();
            table
                .held
                .get_mut(&(Role::Person, self.identity))
                .and_then(|slots| slots.iter_mut().find(|s| s.id == self.id))
                .and_then(|slot| {
                    slot.marks = slot.marks.saturating_sub(1);
                    (slot.marks == 0 && slot.replaced.is_some()).then(|| slot.end.clone())
                })
        };
        if let Some(end) = freed {
            end.told.notify_waiters();
        }
    }
}

impl std::fmt::Debug for Mark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mark").field("id", &self.id).finish()
    }
}

/// What [`SocketBudget::mark`] found.
#[derive(Debug)]
pub enum Marked {
    /// The connection carries the mark from here to the mark's drop.
    Carries(Mark),
    /// The budget ended that connection first, so the call or session is
    /// refused on it: a seat is ended or it carries work, and never both.
    Ended,
    /// This table holds no such connection of that person: it is off, the
    /// connection has gone, or another pod holds it.
    Unknown,
}

impl SocketBudget {
    /// Mark a person's connection as carrying a call or a session. One step
    /// under the table's lock, as [`Permit::working`] is for a device.
    pub fn mark(&self, identity: ObjectId, connection: &str) -> Marked {
        let r = Role::Person.at();
        let mut table = self.0.table();
        let Table {
            held, boot, hour, ..
        } = &mut *table;
        let Some(slots) = held.get_mut(&(Role::Person, identity)) else {
            return Marked::Unknown;
        };
        let Some(at) = slots
            .iter()
            .position(|s| s.conn.as_deref() == Some(connection))
        else {
            return Marked::Unknown;
        };
        if slots[at].ending {
            if !slots[at].late {
                slots[at].late = true;
                boot[r].ended_then_worked += 1;
                hour[r].ended_then_worked += 1;
            }
            return Marked::Ended;
        }
        if slots[at].marked {
            // Counted once for a seat `act` would have ended, whichever of
            // its sockets takes the call, and once for a replaced socket
            // `act` would have ended by itself.
            let of_seat = |s: &Slot| !s.ending && s.seat() == slots[at].seat();
            let whole_seat = slots
                .iter()
                .any(|s| of_seat(s) && s.replaced.is_none() && s.marked);
            let counted = if whole_seat {
                slots.iter().any(|s| of_seat(s) && s.late)
            } else {
                slots[at].late
            };
            if !counted {
                boot[r].would_end_then_worked += 1;
                hour[r].would_end_then_worked += 1;
            }
            slots[at].late = true;
        }
        slots[at].marks = slots[at].marks.saturating_add(1);
        Marked::Carries(Mark {
            shared: self.0.clone(),
            identity,
            id: slots[at].id,
        })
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
    // ─── FR-162 P2: a person's seats ─────────────────────────────────

    fn dial(
        budget: &SocketBudget,
        who: ObjectId,
        page: Option<&str>,
        most: Option<usize>,
    ) -> Admit {
        budget.admit_person(
            who,
            page,
            PersonPolicy {
                seats_at_most: most,
            },
        )
    }

    /// A dial the table let in.
    fn seat(
        budget: &SocketBudget,
        who: ObjectId,
        page: Option<&str>,
        most: Option<usize>,
    ) -> Permit {
        match dial(budget, who, page, most) {
            Admit::In(Some(permit)) => permit,
            other => panic!("not let in: {other:?}"),
        }
    }

    #[test]
    fn at_off_a_person_is_let_in_with_no_permit() {
        let budget = SocketBudget::new(Level::Off);
        assert!(matches!(
            dial(&budget, who(), Some("a"), Some(1)),
            Admit::In(None)
        ));
        assert_eq!(budget.seat_gauges(), SeatGauges::default());
    }

    #[test]
    fn a_page_that_dials_again_is_let_in_at_any_count_and_no_other_seat_ends() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(2));
        let b = seat(&budget, who, Some("b"), Some(2));
        let again: Vec<Permit> = (0..5)
            .map(|_| seat(&budget, who, Some("a"), Some(2)))
            .collect();
        assert!(!a.is_ended() && !b.is_ended());
        assert!(again.iter().all(|permit| !permit.is_ended()));
        let now = budget.seat_gauges();
        assert_eq!((now.seats, now.most_seats, now.replaced), (2, 2, 5));
        let person = budget.gauges(Role::Person);
        assert_eq!((person.sockets, person.ended_total), (7, 0));
    }

    #[tokio::test]
    async fn the_socket_a_page_replaced_hears_it_and_shares_the_seat() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let first = seat(&budget, who, Some("a"), Some(1));
        let heard = tokio::time::timeout(Duration::from_millis(50), first.replaced()).await;
        assert!(heard.is_err(), "nothing replaced it yet");
        let second = seat(&budget, who, Some("a"), Some(1));
        tokio::time::timeout(Duration::from_secs(5), first.replaced())
            .await
            .expect("the replaced socket hears it");
        let unheard = tokio::time::timeout(Duration::from_millis(50), second.replaced()).await;
        assert!(unheard.is_err(), "the newest holds the seat");
        assert!(!first.is_ended() && !second.is_ended());
        assert_eq!(budget.seat_gauges().seats, 1);
    }

    #[test]
    fn a_replaced_socket_whose_time_is_up_is_ended_at_act_and_counted_otherwise() {
        for (level, most, ends) in [
            (Level::Act, Some(4), true),
            (Level::Act, None, false),
            (Level::Shadow, Some(4), false),
        ] {
            let budget = SocketBudget::new(level);
            let who = who();
            let first = seat(&budget, who, Some("a"), most);
            let second = seat(&budget, who, Some("a"), most);
            assert_eq!(
                second.replaced_long(),
                ReplacedLong::Stays,
                "the newest was not replaced"
            );
            assert_eq!(budget.seat_gauges().replaced_late_total, 0);
            let answer = if ends {
                ReplacedLong::Ends
            } else {
                ReplacedLong::Stays
            };
            assert_eq!(first.replaced_long(), answer, "{level:?} {most:?}");
            assert_eq!(first.end(), ends.then_some(Ended::Dropped));
            // Asked again, it is counted once.
            assert_eq!(first.replaced_long(), answer);
            assert_eq!(budget.seat_gauges().replaced_late_total, 1);
            assert!(!second.is_ended());
        }
    }

    #[test]
    fn the_oldest_of_more_than_a_seat_keeps_is_ended_and_no_other() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        // The newest and as many replaced ones as the seat keeps.
        let held: Vec<Permit> = (0..=REPLACED_KEPT)
            .map(|_| seat(&budget, who, Some("a"), Some(4)))
            .collect();
        assert_eq!(ended(&held), vec![false; REPLACED_KEPT + 1]);
        let newest = seat(&budget, who, Some("a"), Some(4));
        let mut want = vec![false; REPLACED_KEPT + 1];
        want[0] = true;
        assert_eq!(ended(&held), want);
        assert_eq!(held[0].end(), Some(Ended::Dropped));
        assert!(!newest.is_ended());
        assert_eq!(budget.seat_gauges().replaced_over_total, 1);
        assert_eq!(budget.seat_gauges().seats, 1);
    }

    #[test]
    fn a_replaced_socket_with_a_call_on_it_is_not_ended_by_its_time_and_is_once_the_call_goes() {
        for (level, ends) in [(Level::Act, true), (Level::Shadow, false)] {
            let budget = SocketBudget::new(level);
            let who = who();
            let first = seat(&budget, who, Some("a"), Some(4));
            first.connection("conn-first");
            let Marked::Carries(call) = budget.mark(who, "conn-first") else {
                panic!("the connection is held here");
            };
            // The page dials again: its call is still on the socket it replaced.
            let second = seat(&budget, who, Some("a"), Some(4));
            assert_eq!(first.replaced_long(), ReplacedLong::Carries, "{level:?}");
            assert!(!first.is_ended(), "{level:?}: the call is on it");
            assert_eq!(
                budget.seat_gauges().replaced_late_total,
                0,
                "{level:?}: nothing is counted while the call is on it"
            );
            // With the call gone, it is asked again and goes as a replaced
            // socket with nothing on it does.
            drop(call);
            let answer = if ends {
                ReplacedLong::Ends
            } else {
                ReplacedLong::Stays
            };
            assert_eq!(first.replaced_long(), answer, "{level:?}");
            assert_eq!(first.is_ended(), ends, "{level:?}");
            assert_eq!(budget.seat_gauges().replaced_late_total, 1, "{level:?}");
            assert!(!second.is_ended());
        }
    }

    #[tokio::test]
    async fn a_replaced_socket_hears_the_drop_of_the_last_mark_on_it() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let first = seat(&budget, who, Some("a"), Some(4));
        first.connection("conn-first");
        let Marked::Carries(call) = budget.mark(who, "conn-first") else {
            panic!("the connection is held here");
        };
        let Marked::Carries(session) = budget.mark(who, "conn-first") else {
            panic!("the connection is held here");
        };
        let _second = seat(&budget, who, Some("a"), Some(4));
        let unmarked = first.unmarked();
        tokio::pin!(unmarked);
        let quiet = Duration::from_millis(50);
        assert!(
            tokio::time::timeout(quiet, &mut unmarked).await.is_err(),
            "a call and a session run on it"
        );
        drop(call);
        assert!(
            tokio::time::timeout(quiet, &mut unmarked).await.is_err(),
            "the session still runs on it"
        );
        drop(session);
        tokio::time::timeout(Duration::from_secs(5), &mut unmarked)
            .await
            .expect("the last mark's drop wakes it");
        tokio::time::timeout(Duration::from_secs(5), first.unmarked())
            .await
            .expect("with nothing on it, at once");
        assert_eq!(first.replaced_long(), ReplacedLong::Ends);
    }

    #[test]
    fn over_what_a_seat_keeps_the_oldest_replaced_socket_with_no_call_is_the_one_ended() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        // The page's first socket carries a call, and the page dials again
        // until its seat keeps one replaced socket more than it keeps.
        let first = seat(&budget, who, Some("a"), Some(4));
        first.connection("conn-first");
        let Marked::Carries(call) = budget.mark(who, "conn-first") else {
            panic!("the connection is held here");
        };
        let mut held = vec![first];
        held.extend((0..=REPLACED_KEPT).map(|_| seat(&budget, who, Some("a"), Some(4))));
        let mut want = vec![false; REPLACED_KEPT + 2];
        want[1] = true;
        assert_eq!(ended(&held), want, "the oldest with no call on it");
        assert_eq!(held[1].end(), Some(Ended::Dropped));
        assert_eq!(budget.seat_gauges().replaced_over_total, 1);
        drop(call);
    }

    #[test]
    fn over_what_a_seat_keeps_the_oldest_ends_when_each_replaced_socket_carries_a_call() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let mut held = Vec::new();
        let mut calls = Vec::new();
        // The newest and as many replaced ones as the seat keeps, each with
        // a call on it.
        for n in 0..=REPLACED_KEPT {
            let socket = seat(&budget, who, Some("a"), Some(4));
            let conn = format!("conn-{n}");
            socket.connection(&conn);
            let Marked::Carries(call) = budget.mark(who, &conn) else {
                panic!("the connection is held here");
            };
            held.push(socket);
            calls.push(call);
        }
        assert!(
            ended(&held).iter().all(|ended| !ended),
            "as many as the seat keeps"
        );
        assert_eq!(budget.seat_gauges().replaced_over_total, 0);
        // One dial more. A seat keeps no more than it keeps, whatever runs on
        // its sockets: the oldest goes, and it is the only one.
        let newer = seat(&budget, who, Some("a"), Some(4));
        let mut want = vec![false; REPLACED_KEPT + 1];
        want[0] = true;
        assert_eq!(ended(&held), want, "the oldest, when each carries a call");
        assert_eq!(held[0].end(), Some(Ended::Dropped));
        assert!(!newer.is_ended());
        let seats = budget.seat_gauges();
        assert_eq!(
            (seats.replaced, seats.replaced_over_total),
            (REPLACED_KEPT, 1)
        );
        // One call goes: at the page's next dial that socket is the one ended,
        // ahead of every older one that carries a call.
        drop(calls.remove(5));
        let newest = seat(&budget, who, Some("a"), Some(4));
        want[5] = true;
        assert_eq!(ended(&held), want, "the one with no call on it");
        assert!(!newer.is_ended() && !newest.is_ended());
        let seats = budget.seat_gauges();
        assert_eq!(
            (seats.replaced, seats.replaced_over_total),
            (REPLACED_KEPT, 2)
        );
    }

    #[test]
    fn at_shadow_a_seat_over_what_it_keeps_is_counted_and_no_socket_ends() {
        let budget = SocketBudget::new(Level::Shadow);
        let who = who();
        let mut held = Vec::new();
        let mut calls = Vec::new();
        for n in 0..=REPLACED_KEPT + 1 {
            let socket = seat(&budget, who, Some("a"), Some(4));
            let conn = format!("conn-{n}");
            socket.connection(&conn);
            let Marked::Carries(call) = budget.mark(who, &conn) else {
                panic!("the connection is held here");
            };
            held.push(socket);
            calls.push(call);
        }
        assert!(ended(&held).iter().all(|ended| !ended), "counting only");
        assert_eq!(budget.seat_gauges().replaced_over_total, 1);
    }
    #[test]
    fn one_page_more_than_the_ceiling_is_let_in_and_the_idle_seat_open_longest_is_told() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(2));
        let b = seat(&budget, who, Some("b"), Some(2));
        let c = seat(&budget, who, Some("c"), Some(2));
        assert_eq!(a.end(), Some(Ended::Told));
        assert!(!b.is_ended() && !c.is_ended(), "the newest is let in");
        let person = budget.gauges(Role::Person);
        assert_eq!((person.ended_total, person.ending), (1, 1));
        assert_eq!(budget.seat_gauges().seats, 2);
        // Another person's seats are counted apart.
        let other = seat(&budget, ObjectId::new(), Some("a"), Some(2));
        assert!(!other.is_ended());
    }

    #[test]
    fn a_seat_that_carries_a_call_is_not_the_one_ended_also_on_a_socket_its_page_replaced() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let a1 = seat(&budget, who, Some("a"), Some(2));
        a1.connection("conn-a1");
        let Marked::Carries(call) = budget.mark(who, "conn-a1") else {
            panic!("the connection is held here");
        };
        // The page dials again: its call is still on the socket it replaced.
        let a2 = seat(&budget, who, Some("a"), Some(2));
        let b = seat(&budget, who, Some("b"), Some(2));
        let c = seat(&budget, who, Some("c"), Some(2));
        assert_eq!(
            b.end(),
            Some(Ended::Told),
            "the idle seat, though it is the younger"
        );
        assert!(!a1.is_ended() && !a2.is_ended() && !c.is_ended());
        // The mark off, the page's seat is idle again, and the oldest.
        drop(call);
        let d = seat(&budget, who, Some("d"), Some(2));
        assert_eq!(
            a2.end(),
            Some(Ended::Told),
            "its newest socket tells its page"
        );
        assert_eq!(
            a1.end(),
            Some(Ended::Dropped),
            "nobody listens on the replaced one"
        );
        assert!(!c.is_ended() && !d.is_ended());
    }

    #[test]
    fn when_every_seat_carries_one_the_newest_is_told_and_no_seat_ends() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(2));
        let b = seat(&budget, who, Some("b"), Some(2));
        a.connection("conn-a");
        b.connection("conn-b");
        let _calls = [budget.mark(who, "conn-a"), budget.mark(who, "conn-b")];
        let c = seat(&budget, who, Some("c"), Some(2));
        assert_eq!(c.end(), Some(Ended::Told));
        assert!(!a.is_ended() && !b.is_ended(), "nothing live is cut");
        let now = budget.seat_gauges();
        assert_eq!((now.seats, now.newest_told_total), (2, 1));
        assert_eq!(budget.gauges(Role::Person).ended_total, 0);
    }

    #[test]
    fn a_socket_that_names_no_page_is_a_seat_and_is_answered_at_the_ceiling() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let unnamed = seat(&budget, who, None, Some(2));
        let a = seat(&budget, who, Some("a"), Some(2));
        assert_eq!(budget.seat_gauges().seats, 2);
        assert!(matches!(dial(&budget, who, None, Some(2)), Admit::Answered));
        assert!(!unnamed.is_ended() && !a.is_ended(), "no seat ends for it");
        let now = budget.seat_gauges();
        assert_eq!(
            (now.answered_total, now.unnamed_total, now.unnamed),
            (1, 1, 1)
        );
        assert_eq!(budget.gauges(Role::Person).sockets, 2);
        // It can be the seat that ends: it is the idle one open longest.
        let b = seat(&budget, who, Some("b"), Some(2));
        assert_eq!(unnamed.end(), Some(Ended::Told));
        assert!(!a.is_ended() && !b.is_ended());
    }

    #[test]
    fn a_person_with_no_socket_is_answered_only_at_a_ceiling_of_none() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        assert!(matches!(dial(&budget, who, None, Some(0)), Admit::Answered));
        assert_eq!(
            budget.gauges(Role::Person),
            Gauges::default(),
            "an answered dial holds no place in the table"
        );
        assert!(matches!(
            dial(&budget, who, None, Some(1)),
            Admit::In(Some(_))
        ));
    }

    #[test]
    fn a_mark_on_a_seat_the_ceiling_ended_is_refused_and_counted_once() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(1));
        a.connection("conn-a");
        assert!(matches!(budget.mark(who, "conn-b"), Marked::Unknown));
        assert!(matches!(
            budget.mark(ObjectId::new(), "conn-a"),
            Marked::Unknown
        ));
        let b = seat(&budget, who, Some("b"), Some(1));
        assert_eq!(a.end(), Some(Ended::Told));
        assert!(matches!(budget.mark(who, "conn-a"), Marked::Ended));
        assert!(matches!(budget.mark(who, "conn-a"), Marked::Ended));
        assert_eq!(budget.gauges(Role::Person).ended_then_worked_total, 1);
        assert!(!b.is_ended());
    }
    #[test]
    fn at_shadow_nothing_ends_and_each_case_at_the_ceiling_is_counted() {
        let budget = SocketBudget::new(Level::Shadow);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(2));
        let b = seat(&budget, who, Some("b"), Some(2));
        // One page more: the idle seat open longest is the one act would end.
        let c = seat(&budget, who, Some("c"), Some(2));
        let held = [a, b, c];
        assert_eq!(ended(&held), [false, false, false]);
        let person = budget.gauges(Role::Person);
        assert_eq!((person.would_end_total, person.ended_total), (1, 0));
        assert_eq!(budget.seat_gauges().seats, 3, "what the person holds");
        // A socket that names no page, at the ceiling, is let in and counted.
        let unnamed = seat(&budget, who, None, Some(2));
        assert!(!unnamed.is_ended());
        let now = budget.seat_gauges();
        assert_eq!((now.answered_total, now.seats), (1, 4));
        // The ceiling is read as act would have left it: the first page's
        // seat ended, and the socket that names no page not let in. So the
        // next page is one more than the ceiling again, and one seat's turn.
        let d = seat(&budget, who, Some("d"), Some(2));
        assert!(!d.is_ended());
        let person = budget.gauges(Role::Person);
        assert_eq!((person.would_end_total, person.ended_total), (2, 0));
        assert_eq!(budget.seat_gauges().newest_told_total, 0);
    }

    #[test]
    fn at_shadow_a_seat_act_would_have_ended_is_counted_once_while_its_page_dials_again() {
        let budget = SocketBudget::new(Level::Shadow);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(2));
        a.connection("conn-a");
        let _b = seat(&budget, who, Some("b"), Some(2));
        let _c = seat(&budget, who, Some("c"), Some(2));
        assert_eq!(budget.gauges(Role::Person).would_end_total, 1);
        // Its page dials again: act's page would be waiting for its person.
        let a2 = seat(&budget, who, Some("a"), Some(2));
        a2.connection("conn-a2");
        let _d = seat(&budget, who, Some("d"), Some(2));
        let person = budget.gauges(Role::Person);
        assert_eq!(
            person.would_end_total, 2,
            "the second page's seat, not the first's again"
        );
        // A call on either of its sockets is counted once for the seat.
        let _calls = [budget.mark(who, "conn-a2"), budget.mark(who, "conn-a")];
        assert_eq!(budget.gauges(Role::Person).would_end_then_worked_total, 1);
        assert!(ended(&[a, a2]).iter().all(|ended| !ended));
    }

    #[test]
    fn at_shadow_a_newest_page_that_act_would_tell_is_let_in_and_counted() {
        let budget = SocketBudget::new(Level::Shadow);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(1));
        a.connection("conn-a");
        let _call = budget.mark(who, "conn-a");
        let b = seat(&budget, who, Some("b"), Some(1));
        assert!(!a.is_ended() && !b.is_ended());
        let now = budget.seat_gauges();
        assert_eq!((now.newest_told_total, now.seats), (1, 2));
        assert_eq!(budget.gauges(Role::Person).would_end_total, 0);
    }

    #[test]
    fn at_shadow_a_seat_act_would_have_ended_that_then_takes_a_call_is_counted() {
        let budget = SocketBudget::new(Level::Shadow);
        let who = who();
        let a = seat(&budget, who, Some("a"), Some(1));
        a.connection("conn-a");
        let _b = seat(&budget, who, Some("b"), Some(1));
        assert!(matches!(budget.mark(who, "conn-a"), Marked::Carries(_)));
        assert!(matches!(budget.mark(who, "conn-a"), Marked::Carries(_)));
        let person = budget.gauges(Role::Person);
        assert_eq!(
            (person.would_end_total, person.would_end_then_worked_total),
            (1, 1)
        );
    }

    #[test]
    fn with_no_number_a_persons_seats_are_counted_and_nothing_ends_at_act_too() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let held: Vec<Permit> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|page| seat(&budget, who, Some(page), None))
            .collect();
        let unnamed = seat(&budget, who, None, None);
        assert!(held.iter().all(|permit| !permit.is_ended()) && !unnamed.is_ended());
        let now = budget.seat_gauges();
        assert_eq!(
            (
                now.seats,
                now.most_seats,
                now.answered_total,
                now.newest_told_total
            ),
            (6, 6, 0, 0)
        );
        let person = budget.gauges(Role::Person);
        assert_eq!((person.would_end_total, person.ended_total), (0, 0));
    }

    #[test]
    fn a_seat_is_given_back_when_its_last_socket_goes() {
        let budget = SocketBudget::new(Level::Act);
        let who = who();
        let a1 = seat(&budget, who, Some("a"), Some(1));
        let a2 = seat(&budget, who, Some("a"), Some(1));
        drop(a2);
        assert_eq!(
            budget.seat_gauges().seats,
            1,
            "the replaced socket still holds it"
        );
        drop(a1);
        assert_eq!(budget.seat_gauges(), SeatGauges::default());
        // The page's next dial opens a new seat, and nothing is over.
        let again = seat(&budget, who, Some("a"), Some(1));
        assert!(!again.is_ended());
    }

    #[test]
    fn an_hours_record_holds_persons_seats_and_the_next_starts_from_what_is_held() {
        let budget = SocketBudget::new(Level::Shadow);
        let (one, two) = (who(), ObjectId::new());
        let _a = seat(&budget, one, Some("a"), Some(2));
        let _a2 = seat(&budget, one, Some("a"), Some(2));
        let _b = seat(&budget, one, Some("b"), Some(2));
        let c = seat(&budget, one, Some("c"), Some(2));
        let _u = seat(&budget, two, None, Some(2));
        // A page that has gone by the hour's end still made the hour's peak.
        drop(c);
        let hour = budget.take_hour(wall_ms());
        // One person peaked at three seats, and one at one seat.
        assert_eq!(hour.seats.peaks, [1, 0, 1, 0, 0, 0]);
        assert_eq!((hour.seats.most, hour.seats.unnamed), (3, 1));
        assert_eq!((hour.person.would_end, hour.person.number), (1, Some(2)));
        assert_eq!(hour.person.identities, 2);
        let next = budget.take_hour(wall_ms());
        assert_eq!(next.seats.peaks, [1, 1, 0, 0, 0, 0], "from what was held");
        assert_eq!((next.seats.unnamed, next.person.would_end), (0, 0));
    }
    #[test]
    fn a_persons_seats_go_as_far_as_the_tables_level_and_the_hour_says_it() {
        for (level, ends) in [(Level::Shadow, false), (Level::Act, true)] {
            let budget = SocketBudget::new(level);
            let who = who();
            let a = seat(&budget, who, Some("a"), Some(1));
            let a2 = seat(&budget, who, Some("a"), Some(1));
            assert_eq!(
                a.replaced_long() == ReplacedLong::Ends,
                ends,
                "{level:?}: a replaced socket whose time is up"
            );
            let b = seat(&budget, who, Some("b"), Some(1));
            assert_eq!(
                (a2.is_ended(), b.is_ended()),
                (ends, false),
                "{level:?}: the idle seat open longest"
            );
            let person = budget.gauges(Role::Person);
            assert_eq!(
                (person.would_end_total, person.ended_total),
                if ends { (0, 1) } else { (1, 0) },
                "{level:?}"
            );
            assert_eq!(budget.take_hour(wall_ms()).seats.level, level.word());
        }
    }

    #[test]
    fn a_replaced_sockets_time_is_the_designs_and_a_test_can_shorten_it() {
        let budget = SocketBudget::new(Level::Act);
        assert_eq!(budget.replaced_for(), REPLACED_FOR);
        assert_eq!(REPLACED_FOR, Duration::from_secs(90));
        assert_eq!(REPLACED_KEPT, 16);
        budget.set_replaced_for(Duration::from_millis(40));
        assert_eq!(budget.replaced_for(), Duration::from_millis(40));
    }

    // FR-162 P3: the wait of a socket that waits for its work. Its counts are
    // its own, and the number's four are the number's alone.

    /// The number's four counts for `role`, then the wait's three.
    fn counted(budget: &SocketBudget, role: Role) -> ([u64; 4], [u64; 3]) {
        let now = budget.gauges(role);
        (
            [
                now.would_end_total,
                now.would_end_then_worked_total,
                now.ended_total,
                now.ended_then_worked_total,
            ],
            [
                now.waited_out_total,
                now.waited_out_ended_total,
                now.waited_out_then_worked_total,
            ],
        )
    }

    #[test]
    fn a_socket_whose_wait_ran_out_is_ended_at_act_when_its_wait_ends_sockets() {
        let budget = SocketBudget::starting_at(Level::Act, 0);
        let held = let_in(&budget, Role::TunnelClient, who(), Policy::COUNTED, 2);
        assert!(held[0].waited_long(true), "the wait ends it here");
        assert_eq!(ended(&held), [true, false], "and no other socket");
        assert!(held[0].waited_long(true), "asked again, it is still ended");
        assert_eq!(counted(&budget, Role::TunnelClient), ([0; 4], [1, 1, 0]));
        // Work that reaches it after its end is refused, and counted once, as
        // the wait's.
        assert!(!held[0].working());
        assert!(!held[0].working());
        assert_eq!(counted(&budget, Role::TunnelClient), ([0; 4], [1, 1, 1]));
        assert_eq!(budget.gauges(Role::TunnelClient).ending, 1);
        let hour = budget.take_hour(3_600_000);
        let of = &hour.tunnel_client;
        assert_eq!(
            (
                of.waited_out,
                of.waited_out_ended,
                of.waited_out_then_worked
            ),
            (1, 1, 1)
        );
        assert_eq!(
            (of.would_end, of.ended, of.ended_then_worked, of.number),
            (0, 0, 0, None)
        );
        assert_eq!(of.youngest_ms, None, "the youngest is the number's");
    }

    #[test]
    fn at_shadow_a_socket_whose_wait_ran_out_stays_and_work_that_reaches_it_is_counted() {
        let budget = SocketBudget::new(Level::Shadow);
        let held = let_in(&budget, Role::Relay, who(), Policy::COUNTED, 1);
        assert!(!held[0].waited_long(true), "at shadow it stays");
        assert!(!held[0].waited_long(true), "asked again, it stays");
        assert!(!held[0].is_ended());
        assert_eq!(
            counted(&budget, Role::Relay),
            ([0; 4], [1, 0, 0]),
            "counted once"
        );
        // It goes on to carry work, which at act it would not have.
        assert!(held[0].working());
        assert_eq!(counted(&budget, Role::Relay), ([0; 4], [1, 0, 1]));
    }

    #[test]
    fn a_wait_that_only_counts_ends_no_socket_at_any_level() {
        for level in [Level::Shadow, Level::Act] {
            let budget = SocketBudget::new(level);
            let held = let_in(&budget, Role::TunnelClient, who(), Policy::COUNTED, 1);
            assert!(!held[0].waited_long(false), "{level:?}");
            assert!(!held[0].waited_long(false), "{level:?}: asked again");
            assert!(!held[0].is_ended(), "{level:?}");
            assert_eq!(
                counted(&budget, Role::TunnelClient),
                ([0; 4], [1, 0, 0]),
                "{level:?}: counted once"
            );
            assert!(held[0].working(), "{level:?}");
            assert_eq!(
                counted(&budget, Role::TunnelClient),
                ([0; 4], [1, 0, 1]),
                "{level:?}"
            );
        }
    }

    #[test]
    fn the_wait_never_ends_a_socket_that_carries_work() {
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let held = let_in(&budget, Role::TunnelClient, id, Policy::COUNTED, 1);
        assert!(held[0].working());
        let at_work = budget.admit_working(Role::Relay, id).expect("a permit");
        assert!(!held[0].waited_long(true));
        assert!(!at_work.waited_long(true));
        assert!(!held[0].is_ended() && !at_work.is_ended());
        for role in [Role::TunnelClient, Role::Relay] {
            assert_eq!(
                counted(&budget, role),
                ([0; 4], [0; 3]),
                "{role:?}: nothing counted"
            );
        }
    }

    /// A socket its wait only counted is still held against its number. The
    /// number's end of it is the number's, and work that then reaches it is
    /// counted once by each.
    #[test]
    fn a_socket_its_wait_only_counted_is_still_held_against_its_number() {
        let budget = SocketBudget::new(Level::Act);
        let id = who();
        let policy = Policy::waiting_at_most(1);
        let first = budget
            .admit(Role::TunnelClient, id, policy)
            .expect("a permit");
        assert!(!first.waited_long(false));
        assert_eq!(counted(&budget, Role::TunnelClient), ([0; 4], [1, 0, 0]));
        let second = budget
            .admit(Role::TunnelClient, id, policy)
            .expect("a permit");
        assert!(
            first.is_ended() && !second.is_ended(),
            "over the number, the oldest that waits is ended"
        );
        assert_eq!(
            counted(&budget, Role::TunnelClient),
            ([0, 0, 1, 0], [1, 0, 0])
        );
        assert!(first.waited_long(false), "ended by the number");
        assert!(!first.working());
        assert_eq!(
            counted(&budget, Role::TunnelClient),
            ([0, 0, 1, 1], [1, 0, 1])
        );
    }

    /// The number marks at `shadow` the sockets it ends at `act`, whatever
    /// the wait counted, and the two count apart. With its wait set, a
    /// socket whose wait ran out is out of the number at `shadow` as at
    /// `act`. Unset, it is still held against the number at both.
    #[test]
    fn the_number_marks_at_shadow_what_it_ends_at_act_and_counts_apart_from_the_wait() {
        for ends in [true, false] {
            let (shadow, act) = (
                SocketBudget::new(Level::Shadow),
                SocketBudget::new(Level::Act),
            );
            let id = who();
            let policy = Policy::waiting_at_most(1);
            let mut held = Vec::new();
            for budget in [&shadow, &act] {
                let first = budget
                    .admit(Role::TunnelClient, id, policy)
                    .expect("a permit");
                let _ = first.waited_long(ends);
                held.push(first);
                held.extend(let_in(budget, Role::TunnelClient, id, policy, 2));
            }
            let (s, a) = (
                shadow.gauges(Role::TunnelClient),
                act.gauges(Role::TunnelClient),
            );
            let over = if ends { 1 } else { 2 };
            assert_eq!(
                (s.would_end_total, s.ended_total),
                (over, 0),
                "ends {ends}: {s:?}"
            );
            assert_eq!(
                (a.would_end_total, a.ended_total),
                (0, over),
                "ends {ends}: {a:?}"
            );
            assert_eq!(
                (s.waited_out_total, s.waited_out_ended_total),
                (1, 0),
                "ends {ends}: {s:?}"
            );
            assert_eq!(
                (a.waited_out_total, a.waited_out_ended_total),
                (1, u64::from(ends)),
                "ends {ends}: {a:?}"
            );
        }
    }

    /// A socket the number marked at `shadow` and whose wait then ran out is
    /// counted once by each, and work that reaches it after once by each.
    #[test]
    fn a_socket_the_number_marked_and_its_wait_counted_is_counted_once_by_each() {
        for ends in [true, false] {
            let budget = SocketBudget::new(Level::Shadow);
            let held = let_in(&budget, Role::Relay, who(), Policy::waiting_at_most(1), 2);
            assert_eq!(
                counted(&budget, Role::Relay),
                ([1, 0, 0, 0], [0; 3]),
                "ends {ends}: the number marks the oldest"
            );
            assert!(!held[0].waited_long(ends), "ends {ends}");
            assert!(!held[0].waited_long(ends), "ends {ends}: asked again");
            assert_eq!(
                counted(&budget, Role::Relay),
                ([1, 0, 0, 0], [1, 0, 0]),
                "ends {ends}"
            );
            assert!(held[0].working(), "ends {ends}: at shadow it goes on");
            assert_eq!(
                counted(&budget, Role::Relay),
                ([1, 1, 0, 0], [1, 0, 1]),
                "ends {ends}"
            );
        }
    }
}
