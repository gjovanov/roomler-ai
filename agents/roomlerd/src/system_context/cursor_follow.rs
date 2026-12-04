// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4849 — a SYSTEM-context worker's pointer, read on a thread that follows
//! the input desktop, as its input and its capture are.
//!
//! The cursor channel's poller (`peer.rs`, `attach_cursor_handler`) is a tokio
//! task, and `GetCursorInfo` answers for the input desktop only when the
//! calling thread is bound to it. A tokio worker thread never calls
//! `SetThreadDesktop`: it stays on the desktop it first connected to, the
//! window station's `Default`. While the lock screen or a UAC prompt holds the
//! input (the secure desktop, `Winlogon`), every poll there read no pointer,
//! the gate sent one `cursor:hide`, and the viewer drew no pointer, though the
//! same worker streamed the real lock screen and typed into it. Input and
//! capture never had this: each runs on a thread of its own that rebinds to
//! the input desktop before every event or frame
//! (`input::system_context_backend`, `system_context::capture_pump`), through
//! [`desktop_rebind::try_change_desktop`].
//!
//! So on such a worker the poll runs on a thread of its own too,
//! [`THREAD_NAME`], one per cursor channel ([`DesktopFollower`]):
//!
//! - The poller's task keeps its cadence, its channel checks, its gate, its
//!   scale, its sends and its end line. Each tick it asks the thread for one
//!   poll and awaits the answer, so `polls` counts what it always counted.
//! - The thread owns the tracker. For each ask it rebinds, then polls, then
//!   answers on a oneshot, a send that never blocks it.
//! - A rebind that fails reads as no pointer: the gate sends its one
//!   `cursor:hide`, the WARN is held to capture's rate, and the next ask
//!   rebinds again. A failed rebind never ends the thread or the poller.
//! - The thread ends when the poller lets go of it: at the session's end, when
//!   the channel goes, or when the task is dropped. The poller's end waits for
//!   it and joins it ([`DesktopFollower::end`]) before writing its line. As it
//!   ends, it goes back to the desktop it started on and closes the input
//!   desktop's handle ([`desktop_rebind::HomeDesktop`]), which it would
//!   otherwise keep open until the process exits, one handle a session.
//!
//! Every other worker polls in the task as before ([`PointerSource::Inline`]):
//! a user-context worker cannot open the secure desktop at all, so it keeps
//! its one `cursor:hide` while that desktop shows.
//!
//! ⚠️ Not latest-wins. [`CursorTracker::poll`] carries a shape only on the
//! first poll that sees it, so a tick dropped between two reads would lose
//! that shape for the rest of the session. One answer per ask keeps every
//! tick, and adds no staleness: the poll runs when the tick asks for it.
//!
//! The rebind runs before every poll, 125 a second: one `OpenInputDesktop` and
//! one `SetThreadDesktop`, about a microsecond each, the rule input and capture
//! follow. `try_change_desktop` rebinds even when the names match, because a
//! Win+L cycle leaves the old handle with stale rights
//! (`desktop_rebind.rs:180-191`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use tracing::{info, warn};

use super::desktop_rebind::{self, DesktopChange, HomeDesktop};
use super::worker_role::WorkerRole;
use crate::capture::cursor::{CursorTick, CursorTracker};
use crate::capture::pace::{FLOOD_LINE_EVERY, LineEvery};

/// The thread's name, beside `roomlerd-system-input` and
/// `roomlerd-system-capture`.
pub const THREAD_NAME: &str = "roomlerd-system-cursor";

/// How long a poller's end waits for its thread. The thread ends as soon as
/// it finds the poller gone: at once between two asks, or after the rebind and
/// the poll it is in, a few microseconds. Past this, the end goes on without
/// it, says so, and the thread ends when its call returns: it then goes back to
/// the desktop it started on and closes its handle, as when joined.
pub const END_WITHIN: Duration = Duration::from_secs(1);

/// A failed rebind's WARN: the first 3 a thread sees in a row, then one per
/// [`FLOOD_LINE_EVERY`] across the process, as capture's own
/// (`NO_INPUT_DESKTOP_LINE`, #3275). A poll is 8 ms, so a line a poll would be
/// 125 a second.
static REBIND_FAILED_LINE: LineEvery = LineEvery::new(FLOOD_LINE_EVERY);

/// Whether this path has put the process on WinSta0.
/// [`desktop_rebind::attach_to_winsta0`] opens a window-station handle it
/// never closes, so this path calls it once a process, not once a session.
/// Nothing moves the process off WinSta0 afterwards.
static ON_WINSTA0: AtomicBool = AtomicBool::new(false);

/// The thread's two moves, as a seam: the cells drive the thread with fakes.
pub trait FollowPorts {
    /// Bind the calling thread to the input desktop
    /// ([`desktop_rebind::try_change_desktop`]).
    fn rebind(&mut self) -> anyhow::Result<DesktopChange>;
    /// Read the pointer on the desktop the thread is bound to now
    /// ([`CursorTracker::poll`]).
    fn poll(&mut self) -> Option<CursorTick>;
}

/// The real moves: the input desktop, and the tracker, both on the thread.
struct InputDesktop {
    tracker: CursorTracker,
    /// The desktop the thread started on. The ports drop at the end of
    /// [`serve`], on the thread, and this with them: the thread goes back to
    /// it and closes the input desktop's handle (#4849). `None` when it could
    /// not be read: that handle then stays open, as before.
    _home: Option<HomeDesktop>,
}

impl InputDesktop {
    /// Built on the thread. The process goes to WinSta0 first (the worker
    /// starts on a noninteractive window station, `desktop_rebind`'s doc), so
    /// the tracker's first USER call (`LoadCursorW`) connects this thread to
    /// WinSta0's `Default` desktop, as any thread of the process that never
    /// called `SetThreadDesktop`. The stock cursors it loads are session-wide
    /// handles, the same on every desktop of the session. The home is read
    /// last: the thread is connected by then, and its first rebind waits for
    /// the first ask.
    fn on_this_thread() -> Self {
        to_winsta0_once();
        let tracker = CursorTracker::new();
        let home = match HomeDesktop::here() {
            Ok(home) => Some(home),
            Err(e) => {
                warn!(
                    error = %e,
                    "cursor poller: no desktop to go back to; the thread's desktop handle stays open as it ends (#4849)"
                );
                None
            }
        };
        Self {
            tracker,
            _home: home,
        }
    }
}

impl FollowPorts for InputDesktop {
    fn rebind(&mut self) -> anyhow::Result<DesktopChange> {
        desktop_rebind::try_change_desktop()
    }

    fn poll(&mut self) -> Option<CursorTick> {
        self.tracker.poll()
    }
}

/// [`desktop_rebind::attach_to_winsta0`], once a process from this path. A
/// failure is not remembered, so the next thread tries again; meanwhile each
/// rebind reports what it costs.
fn to_winsta0_once() {
    if ON_WINSTA0.load(Ordering::Acquire) {
        return;
    }
    match desktop_rebind::attach_to_winsta0() {
        Ok(()) => ON_WINSTA0.store(true, Ordering::Release),
        Err(e) => warn!(
            error = %e,
            "cursor poller: attach_to_winsta0 failed; the input desktop may be out of reach (#4849)"
        ),
    }
}

/// Whether a worker of `role` reads its pointer on a thread that follows the
/// input desktop: a SYSTEM-context worker, on a build that has the Windows
/// pointer tracker (`cursor.rs:97`, `mf-encoder`). Without the tracker every
/// poll reads no pointer wherever it runs, so there is nothing to follow.
pub fn follows(role: &anyhow::Result<WorkerRole>) -> bool {
    cfg!(feature = "mf-encoder") && matches!(role, Ok(WorkerRole::SystemContext))
}

/// A cursor poller's three last fields on its end line (#4849).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FollowEnd {
    /// The poll ran on a thread that followed the input desktop.
    pub desktop_follow: bool,
    /// Rebinds that found another desktop than the thread's.
    pub desktop_switches: u64,
    /// Rebinds that failed.
    pub rebind_failed: u64,
}

/// What a following poller's thread counted, read for the end line.
#[derive(Debug, Default)]
struct Counts {
    switches: AtomicU64,
    failed: AtomicU64,
}

/// An ask: the sender the answer goes back on.
type Ask = oneshot::Sender<Option<CursorTick>>;

/// Fires when the thread's loop is over, whether it returned or unwound.
struct Ended(Option<oneshot::Sender<()>>);

impl Drop for Ended {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// The poller's side of a thread that follows the input desktop: one thread
/// per cursor channel, one poll per ask.
pub struct DesktopFollower {
    /// Dropping this ends the thread: its wait for the next ask fails.
    asks: Option<std_mpsc::Sender<Ask>>,
    ended: Option<oneshot::Receiver<()>>,
    thread: Option<thread::JoinHandle<()>>,
    counts: Arc<Counts>,
}

impl DesktopFollower {
    /// Starts the thread. `ports` is built on it, so whatever it binds or
    /// loads belongs to that thread.
    pub fn spawn<P, F>(ports: F) -> std::io::Result<Self>
    where
        P: FollowPorts,
        F: FnOnce() -> P + Send + 'static,
    {
        let (asks, asked) = std_mpsc::channel::<Ask>();
        let (ended_tx, ended) = oneshot::channel();
        let counts = Arc::new(Counts::default());
        let thread_counts = Arc::clone(&counts);
        let thread = thread::Builder::new()
            .name(THREAD_NAME.into())
            .spawn(move || {
                let _ended = Ended(Some(ended_tx));
                serve(ports(), &asked, &thread_counts);
            })?;
        Ok(Self {
            asks: Some(asks),
            ended: Some(ended),
            thread: Some(thread),
            counts,
        })
    }

    /// One poll on the thread: a rebind, then the read. `None` when the
    /// rebind failed, the pointer is hidden, or the thread is gone.
    pub async fn poll(&mut self) -> Option<CursorTick> {
        let (ask, answer) = oneshot::channel();
        self.asks.as_ref()?.send(ask).ok()?;
        answer.await.ok().flatten()
    }

    /// The poller's end. Lets go of the thread, which then ends at once,
    /// waits for it up to [`END_WITHIN`], joins it, and returns its counts.
    pub async fn end(mut self) -> FollowEnd {
        drop(self.asks.take());
        let gone = match self.ended.take() {
            Some(ended) => tokio::time::timeout(END_WITHIN, ended).await.is_ok(),
            None => true,
        };
        if let Some(thread) = self.thread.take() {
            if gone {
                // The loop is over, so the join waits only for the thread's
                // own exit: microseconds.
                if thread.join().is_err() {
                    warn!("cursor poller: its desktop thread panicked (#4849)");
                }
            } else {
                // Dropped, it is detached. Its asks are gone, so it ends as
                // soon as the call it is in returns.
                warn!(
                    within_ms = END_WITHIN.as_millis() as u64,
                    "cursor poller: its desktop thread did not end in time; it ends when its call returns (#4849)"
                );
            }
        }
        FollowEnd {
            desktop_follow: true,
            desktop_switches: self.counts.switches.load(Ordering::Relaxed),
            rebind_failed: self.counts.failed.load(Ordering::Relaxed),
        }
    }
}

/// The thread's loop: for each ask, a rebind, then a poll, then the answer,
/// until the poller lets go.
fn serve<P: FollowPorts>(mut ports: P, asked: &std_mpsc::Receiver<Ask>, counts: &Counts) {
    // Failed rebinds in a row: the first 3 always WARN.
    let mut failing: u64 = 0;
    while let Ok(ask) = asked.recv() {
        let tick = match ports.rebind() {
            Ok(change) => {
                failing = 0;
                if let DesktopChange::Switched(desktop) = change {
                    let switches = counts.switches.fetch_add(1, Ordering::Relaxed) + 1;
                    info!(
                        %desktop,
                        switches,
                        "cursor poller: rebound to the input desktop (#4849)"
                    );
                }
                ports.poll()
            }
            Err(e) => {
                failing += 1;
                let total = counts.failed.fetch_add(1, Ordering::Relaxed) + 1;
                let due = REBIND_FAILED_LINE.due(Instant::now()).is_some();
                if failing <= 3 || due {
                    warn!(
                        error = %e,
                        count = failing,
                        total,
                        "cursor poller: cannot reach the input desktop; this poll reads no pointer (#4849)"
                    );
                }
                None
            }
        };
        // A oneshot holds its one value, so this never blocks. A poller that
        // stopped waiting (its session ended mid-ask) drops the answer.
        let _ = ask.send(tick);
    }
}

/// Where a cursor poller's pointer comes from.
pub enum PointerSource {
    /// In the poller's own task, as on every worker but a SYSTEM-context one.
    Inline(CursorTracker),
    /// On a thread that follows the input desktop.
    Following(DesktopFollower),
}

impl PointerSource {
    /// This session's source. Reads the worker's role once, here: a
    /// following one on a SYSTEM-context worker with the tracker
    /// ([`follows`]), the inline one otherwise.
    pub fn for_session() -> Self {
        #[cfg(test)]
        if let Some(source) = test_hook::take() {
            return source;
        }
        let role = crate::system_context::worker_role::probe_self();
        Self::open(follows(&role), InputDesktop::on_this_thread)
    }

    /// `follow` false: the inline source, and `ports` is never built, so
    /// nothing rebinds. A thread that cannot start leaves the inline source
    /// too, with a WARN: the pointer then behaves as it did before #4849.
    pub fn open<P, F>(follow: bool, ports: F) -> Self
    where
        P: FollowPorts,
        F: FnOnce() -> P + Send + 'static,
    {
        if !follow {
            return Self::Inline(CursorTracker::new());
        }
        match DesktopFollower::spawn(ports) {
            Ok(follower) => Self::Following(follower),
            Err(e) => {
                warn!(
                    error = %e,
                    "cursor poller: no thread to follow the input desktop; polling in the task (#4849)"
                );
                Self::Inline(CursorTracker::new())
            }
        }
    }

    /// One poll, as [`CursorTracker::poll`] answers it.
    pub async fn poll(&mut self) -> Option<CursorTick> {
        match self {
            Self::Inline(tracker) => tracker.poll(),
            Self::Following(follower) => follower.poll().await,
        }
    }

    /// The poller's end: a following source's thread is gone (joined, or
    /// said to be late) when this returns.
    pub async fn end(self) -> FollowEnd {
        match self {
            Self::Inline(_) => FollowEnd::default(),
            Self::Following(follower) => follower.end().await,
        }
    }
}

/// A cell puts a source here for the next [`PointerSource::for_session`] on
/// its own thread to take: how a cell drives the real poller (`peer.rs`) with
/// fake ports.
#[cfg(test)]
pub(crate) mod test_hook {
    use super::PointerSource;
    use std::cell::RefCell;

    thread_local! {
        static NEXT: RefCell<Option<PointerSource>> = const { RefCell::new(None) };
    }

    pub(crate) fn place(source: PointerSource) {
        NEXT.with(|next| *next.borrow_mut() = Some(source));
    }

    pub(super) fn take() -> Option<PointerSource> {
        NEXT.with(|next| next.borrow_mut().take())
    }
}

/// Fake ports for the cells, here and in `peer.rs`.
#[cfg(test)]
pub(crate) mod fakes {
    use super::{CursorTick, DesktopChange, FollowPorts};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// What the ports were asked, in order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Call {
        Rebind,
        Poll,
    }

    /// What the cells read back.
    #[derive(Clone, Default)]
    pub(crate) struct Seen {
        pub(crate) calls: Arc<Mutex<Vec<Call>>>,
        /// The ports were built: the thread ran its factory.
        pub(crate) built: Arc<AtomicBool>,
        /// The ports were dropped: the thread's loop is over.
        pub(crate) dropped: Arc<AtomicBool>,
    }

    impl Seen {
        pub(crate) fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
        pub(crate) fn built(&self) -> bool {
            self.built.load(Ordering::SeqCst)
        }
        pub(crate) fn dropped(&self) -> bool {
            self.dropped.load(Ordering::SeqCst)
        }
    }

    /// Answers each rebind from `rebinds` in turn (`Unchanged` past its end),
    /// and each poll with `pointer`.
    pub(crate) struct FakePorts {
        pub(crate) rebinds: VecDeque<Result<DesktopChange, &'static str>>,
        pub(crate) pointer: Option<CursorTick>,
        pub(crate) seen: Seen,
    }

    impl FakePorts {
        /// The ports, and a factory that builds them on the thread.
        pub(crate) fn factory(
            rebinds: impl IntoIterator<Item = Result<DesktopChange, &'static str>>,
            pointer: Option<CursorTick>,
        ) -> (Seen, impl FnOnce() -> FakePorts + Send + 'static) {
            let seen = Seen::default();
            let ports = FakePorts {
                rebinds: rebinds.into_iter().collect(),
                pointer,
                seen: seen.clone(),
            };
            let factory = move || {
                ports.seen.built.store(true, Ordering::SeqCst);
                ports
            };
            (seen, factory)
        }
    }

    impl FollowPorts for FakePorts {
        fn rebind(&mut self) -> anyhow::Result<DesktopChange> {
            self.seen.calls.lock().unwrap().push(Call::Rebind);
            match self.rebinds.pop_front() {
                Some(Ok(change)) => Ok(change),
                Some(Err(e)) => Err(anyhow::anyhow!(e)),
                None => Ok(DesktopChange::Unchanged),
            }
        }

        fn poll(&mut self) -> Option<CursorTick> {
            self.seen.calls.lock().unwrap().push(Call::Poll);
            self.pointer.clone()
        }
    }

    impl Drop for FakePorts {
        fn drop(&mut self) {
            self.seen.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// A pointer at (10, 20), image 7, with no new shape.
    pub(crate) fn pointer() -> CursorTick {
        CursorTick {
            x: 10,
            y: 20,
            shape_id: 7,
            shape: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{Call, FakePorts, pointer};
    use super::*;

    /// Waits up to `within` for `cond`.
    async fn eventually(within: Duration, cond: impl Fn() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cond()
    }

    fn at(tick: Option<CursorTick>) -> Option<(u64, i32, i32)> {
        tick.map(|t| (t.shape_id, t.x, t.y))
    }

    /// Each poll is one rebind and then one read, in that order, on the
    /// thread. Red with the read ahead of the rebind.
    #[tokio::test]
    async fn a_following_poller_rebinds_before_every_poll() {
        let (seen, ports) = FakePorts::factory([], Some(pointer()));
        let mut follower = DesktopFollower::spawn(ports).expect("the thread");
        for _ in 0..5 {
            assert_eq!(at(follower.poll().await), Some((7, 10, 20)));
        }
        let end = follower.end().await;
        assert_eq!(
            seen.calls(),
            [Call::Rebind, Call::Poll].repeat(5),
            "a rebind before every poll"
        );
        assert_eq!(
            end,
            FollowEnd {
                desktop_follow: true,
                desktop_switches: 0,
                rebind_failed: 0
            }
        );
    }

    /// A rebind that finds another desktop counts, one for each, and the poll
    /// after it reads the pointer there.
    #[tokio::test]
    async fn a_switch_is_counted() {
        let (_seen, ports) = FakePorts::factory(
            [
                Ok(DesktopChange::Switched("Winlogon".into())),
                Ok(DesktopChange::Unchanged),
                Ok(DesktopChange::Switched("Default".into())),
            ],
            Some(pointer()),
        );
        let mut follower = DesktopFollower::spawn(ports).expect("the thread");
        for _ in 0..4 {
            assert_eq!(at(follower.poll().await), Some((7, 10, 20)));
        }
        assert_eq!(
            follower.end().await,
            FollowEnd {
                desktop_follow: true,
                desktop_switches: 2,
                rebind_failed: 0
            }
        );
    }

    /// A rebind that fails reads as no pointer, with no read on a desktop the
    /// thread may not be on; it counts; and the next ask rebinds and reads
    /// again. Red when a failed rebind ends the thread: every later poll then
    /// reads `None`.
    #[tokio::test]
    async fn a_failed_rebind_reads_as_no_pointer_counts_and_the_poller_goes_on() {
        let (seen, ports) = FakePorts::factory(
            [
                Ok(DesktopChange::Unchanged),
                Err("no input desktop"),
                Ok(DesktopChange::Unchanged),
                Err("no input desktop"),
                Err("no input desktop"),
                Ok(DesktopChange::Unchanged),
            ],
            Some(pointer()),
        );
        let mut follower = DesktopFollower::spawn(ports).expect("the thread");
        let mut read = Vec::new();
        for _ in 0..7 {
            read.push(at(follower.poll().await));
        }
        let shown = Some((7, 10, 20));
        assert_eq!(
            read,
            [shown, None, shown, None, None, shown, shown],
            "each failed rebind reads no pointer, and the poller goes on"
        );
        use Call::{Poll, Rebind};
        assert_eq!(
            seen.calls(),
            [
                Rebind, Poll, Rebind, Rebind, Poll, Rebind, Rebind, Rebind, Poll, Rebind, Poll
            ],
            "no read after a failed rebind"
        );
        assert_eq!(
            follower.end().await,
            FollowEnd {
                desktop_follow: true,
                desktop_switches: 0,
                rebind_failed: 3
            }
        );
    }

    /// The poller's end joins the thread: the ports are gone, so the loop is
    /// over, by the time it returns, well inside its bound. Red when the
    /// thread does not stop.
    #[tokio::test]
    async fn the_thread_ends_with_its_poller() {
        let (seen, ports) = FakePorts::factory([], Some(pointer()));
        let mut follower = DesktopFollower::spawn(ports).expect("the thread");
        assert_eq!(at(follower.poll().await), Some((7, 10, 20)));
        let started = Instant::now();
        follower.end().await;
        let took = started.elapsed();
        assert!(seen.dropped(), "the thread outlived its poller's end");
        assert!(took < END_WITHIN / 2, "the end took {took:?}");
    }

    /// A poller dropped without its end (its task aborted) lets go of the
    /// thread too, and the thread ends by itself. Red when the thread does not
    /// stop.
    #[tokio::test]
    async fn the_thread_ends_when_its_poller_is_dropped() {
        let (seen, ports) = FakePorts::factory([], Some(pointer()));
        let mut follower = DesktopFollower::spawn(ports).expect("the thread");
        assert_eq!(at(follower.poll().await), Some((7, 10, 20)));
        drop(follower);
        assert!(
            eventually(END_WITHIN, || seen.dropped()).await,
            "the thread outlived its dropped poller"
        );
    }

    /// The inline source never builds the ports, so nothing rebinds, and its
    /// end line says it did not follow: `false` and zeros, as on every worker
    /// but a SYSTEM-context one. Red if the inline source followed.
    #[tokio::test]
    async fn a_non_following_poller_never_calls_the_binder() {
        let (seen, ports) = FakePorts::factory([], Some(pointer()));
        let mut source = PointerSource::open(false, ports);
        assert!(matches!(source, PointerSource::Inline(_)));
        for _ in 0..5 {
            // The real tracker, inline: whatever this host's pointer is.
            let _ = source.poll().await;
        }
        assert_eq!(
            source.end().await,
            FollowEnd {
                desktop_follow: false,
                desktop_switches: 0,
                rebind_failed: 0
            }
        );
        assert!(!seen.built(), "the inline source built the ports");
        assert!(seen.calls().is_empty(), "the inline source rebound");
    }

    /// A following source asks its thread.
    #[tokio::test]
    async fn a_following_source_polls_on_its_thread() {
        let (seen, ports) = FakePorts::factory([], Some(pointer()));
        let mut source = PointerSource::open(true, ports);
        assert!(matches!(source, PointerSource::Following(_)));
        assert_eq!(at(source.poll().await), Some((7, 10, 20)));
        let end = source.end().await;
        assert!(end.desktop_follow);
        assert_eq!(seen.calls(), [Call::Rebind, Call::Poll]);
    }

    /// Only a SYSTEM-context worker follows, and only where the tracker is
    /// compiled in.
    #[test]
    fn only_a_system_context_worker_with_the_tracker_follows() {
        assert_eq!(
            follows(&Ok(WorkerRole::SystemContext)),
            cfg!(feature = "mf-encoder")
        );
        assert!(!follows(&Ok(WorkerRole::User)));
        assert!(!follows(&Err(anyhow::anyhow!("no token"))));
    }

    /// A following thread closes its desktop handle as it ends (#4849): each
    /// thread here builds the real ports, rebinds once and ends, as a cursor
    /// channel's thread does, and the process's handle count does not grow
    /// with them. Red with the leave removed: each thread leaves its bound
    /// input desktop open, one handle a thread.
    ///
    /// The slack: a leak is one handle a thread, so `THREADS` a try, on every
    /// try. A clean try reads 0, give or take what the cells running beside
    /// this one open or close between its two reads, which can be more than
    /// `THREADS`. Half of `THREADS` sits between the two, and a try over it is
    /// taken again a moment later, up to `TRIES` times: a leak comes back on
    /// every try, another cell's handles do not.
    #[test]
    fn a_following_thread_closes_its_desktop_handle_as_it_ends() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        const THREADS: u32 = 32;
        const TRIES: usize = 10;
        fn handle_count() -> u32 {
            let mut count = 0;
            // SAFETY: the pseudo-handle is always valid and `count` outlives
            // the call.
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
            count
        }
        // One thread: the real ports built on it, one rebind, and its end,
        // where the ports drop, as at the end of `serve`.
        fn one_thread() -> anyhow::Result<DesktopChange> {
            thread::spawn(|| {
                let mut ports = InputDesktop::on_this_thread();
                ports.rebind()
            })
            .join()
            .expect("the thread")
        }
        // The first also pays what the process pays once (WinSta0's handle,
        // `to_winsta0_once`), and tells whether this user reaches the input
        // desktop at all, as `desktop_rebind`'s own handle cell asks.
        if let Err(e) = one_thread() {
            eprintln!("skipped: the input desktop does not open for this test's user: {e:#}");
            return;
        }
        let mut grown = Vec::new();
        for _ in 0..TRIES {
            let before = handle_count();
            let failed: Vec<String> = (0..THREADS)
                .filter_map(|_| one_thread().err().map(|e| format!("{e:#}")))
                .collect();
            let grew = handle_count().saturating_sub(before);
            assert!(
                failed.is_empty(),
                "a rebind failed after the first worked: {failed:?}"
            );
            eprintln!("{THREADS} threads: the handle count grew by {grew}");
            if grew < THREADS / 2 {
                return;
            }
            grown.push(grew);
            // The next try reads another moment of the cells beside this one.
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "over {THREADS} threads the handle count grew by {grown:?}, on each try: \
             each thread left its desktop handle open"
        );
    }
}
