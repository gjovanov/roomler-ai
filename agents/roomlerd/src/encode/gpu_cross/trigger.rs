// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17, D19 = C: when a session runs the `gpu-cross` child.
//!
//! At a consented session's start, in the SYSTEM worker
//! (`system_context::gpu_cross::at_session_start`, called where the session's
//! `rc:media-plan` starts in `peer.rs`; the server forwards an offer only
//! after its consent):
//!
//! 1. Only when the session's switches ask for the proof ([`wanted`]):
//!    `cross_adapter` or `copy_readback` on from the device's
//!    `rc_media_canary`, and a pushed `rc_media_legacy` naming neither.
//!    Legacy wins.
//! 2. On a thread of its own ([`start`]). The session never waits for it.
//! 3. Only on `Default`: it reads the input desktop once a second and waits
//!    while it is anything else. A wait is not a try, and if the session ends
//!    first, nothing happens. While it waits the plan shows
//!    `waiting:desktop:<why>`, once, and again when the reason changes. There
//!    it reads the key, up to [`KEY_TRIES`] times a second apart
//!    (`waiting:pair:<why>`), before it claims the child, so a session that
//!    retries holds no other back; after the last try,
//!    `could_not_try:pair:<why>`, and no child.
//! 4. One child at a time per worker process. A session that starts while
//!    another's child runs waits for it (`waiting:child:<why>`), reading the
//!    key again right before each claim, then reads the verdict it left, or runs
//!    its own if the key moved meanwhile. Two workers that overlap at a session
//!    switch can each run one, and the file's atomic write keeps it whole.
//! 5. Only when the verdict on disk does not hold for this boot's key
//!    ([`super::needs_run`]). One child at most per session.
//! 6. A session that ends while its child runs ends the child, and nothing is
//!    cached or counted (`stopped`).
//!
//! What it did reaches the session's `rc:media-plan` as `gpu_cross`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{ChildRun, CrossFile, CrossKey, cached_state, fold, needs_run};
use crate::media_paths::{MediaPath, MediaPaths};

/// The two names that ask for the proof. `copy_readback`'s new code also reads
/// the verdict the proof leaves (`system_context::copy_readback`).
const NAMES: [MediaPath; 2] = [MediaPath::CrossAdapter, MediaPath::CopyReadback];

/// Whether this session's switches ask for the proof: either name on (only a
/// device's canary turns one on, since neither is on by default), and neither
/// sent back by `rc_media_legacy`. A pushed legacy entry naming either one
/// stops the proof, whatever the canary says of the other.
pub(crate) fn wanted(paths: &MediaPaths) -> bool {
    let legacy = paths.legacy_wire();
    NAMES.iter().any(|p| paths.is_new(*p)) && !NAMES.iter().any(|p| legacy.contains(&p.wire()))
}

/// What the trigger needs from the host: the SYSTEM worker's in a session, a
/// stand-in in the tests.
pub(crate) trait Host: Send + Sync {
    /// `Ok` when the input desktop is `Default` now, else why not.
    fn on_default(&self) -> Result<(), String>;
    /// This boot's key, or why there is none.
    fn key(&self) -> Result<CrossKey, String>;
    /// The NVENC cells whose GPU-input form the `gpu` phase proved.
    fn cells(&self) -> Vec<String>;
    /// The verdict file as it is now.
    fn load(&self) -> Option<CrossFile>;
    /// Write the verdict file, atomically.
    fn store(&self, file: &CrossFile) -> Result<(), String>;
    /// One child, ended when `stop` says so.
    fn run(&self, cells: &[String], stop: &dyn Fn() -> bool) -> ChildRun;
    fn now_unix(&self) -> u64;
    /// Held while this worker process's one child runs.
    fn one_child(&self) -> &AtomicBool;
    /// How long a wait's poll sleeps: a second in a session.
    fn tick(&self) -> Duration;
}

/// How many times a session reads the key before it gives up (Q1). The worker
/// reads it before anything may have attached it to `WinSta0` (the session's
/// capture or input thread does), and nobody has proven that DXGI finds the
/// panel's output from the service's window station.
pub(crate) const KEY_TRIES: u32 = 10;

/// Why a session waits while another session's child runs.
const ANOTHER_CHILD: &str = "another session's child is running";

/// The claim on the process's one child, given back when dropped.
struct Claim<'a>(&'a AtomicBool);

impl<'a> Claim<'a> {
    fn take(flag: &'a AtomicBool) -> Option<Self> {
        // Build the claim only once the flag is ours: a `Claim` built on the
        // losing side and dropped there gives back the flag the winner holds.
        if flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Some(Claim(flag))
        } else {
            None
        }
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Run one session's proof on a thread of its own, if its switches ask for
/// one. `ended` is the session's end; `show` writes the plan's `gpu_cross`.
pub(crate) fn start(
    paths: &MediaPaths,
    host: Arc<dyn Host>,
    ended: impl Fn() -> bool + Send + 'static,
    show: impl Fn(&str) + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    if !wanted(paths) {
        return None;
    }
    // A plain thread, never `spawn_blocking`: a runtime's shutdown waits on
    // those, and the child is tied to this process anyway.
    std::thread::Builder::new()
        .name("gpu-cross".into())
        .spawn(move || run(host.as_ref(), &ended, &show))
        .map_err(
            |e| tracing::warn!(%e, "gpu-cross: no thread for the proof; this session runs none"),
        )
        .ok()
}

/// One session's proof, on the calling thread.
pub(crate) fn run(host: &dyn Host, ended: &dyn Fn() -> bool, show: &dyn Fn(&str)) {
    // A wait names its step, as every state does, and shows once, and again
    // only when its reason changes (N5).
    let mut shown = String::new();
    let mut wait = |step: &str, why: &str| {
        let state = format!("waiting:{step}:{why}");
        if state != shown {
            show(&state);
            shown = state;
        }
    };
    // Each tick: wait for `Default`; there, read the key, up to `KEY_TRIES`
    // failed reads, and with it claim this process's one child at once. While
    // another session's child runs, every tick reads the key again right before
    // the claim: a key read before that wait can be dead by its end (PR 1's
    // review, nit 3), and the verdict is stored and read under the key the
    // claim was taken with.
    let mut tries = 0;
    let mut read = false;
    let (_claim, key) = loop {
        if ended() {
            return;
        }
        match host.on_default() {
            Err(why) => wait("desktop", &why),
            Ok(()) => match host.key() {
                Ok(key) => {
                    if !read {
                        // Q1's field read: which try found the panel.
                        tracing::info!(tries = tries + 1, "gpu-cross: the key read");
                        read = true;
                    }
                    match Claim::take(host.one_child()) {
                        Some(claim) => break (claim, key),
                        None => wait("child", ANOTHER_CHILD),
                    }
                }
                Err(why) => {
                    tries += 1;
                    // No pair, so no key to count under, and no child: nothing
                    // to cache.
                    if tries >= KEY_TRIES {
                        let state = format!("could_not_try:pair:{why}");
                        tracing::info!(tries, %why, "gpu-cross: no key; this session runs no child");
                        show(&state);
                        return;
                    }
                    wait("pair", &why);
                }
            },
        }
        std::thread::sleep(host.tick());
    };
    let cells = host.cells();
    let previous = host.load();
    if !needs_run(previous.as_ref(), &key, &cells) {
        if let Some(file) = &previous {
            show(&cached_state(file));
        }
        return;
    }
    show("running");
    let run = host.run(&cells, ended);
    let folded = fold(&run, &key, &cells, host.now_unix(), previous.as_ref());
    if let Some(file) = &folded.store
        && let Err(e) = host.store(file)
    {
        tracing::warn!(%e, "gpu-cross: the verdict could not be written; the next session asks again");
    }
    // #4921: the frames the child took, which its stdout alone carries.
    let frames = super::parse(&run.stdout)
        .frames
        .map_or_else(|| "not said".to_string(), |frames| frames.words());
    tracing::info!(
        state = %folded.state,
        child_ms = run.elapsed_ms,
        ?cells,
        %frames,
        "gpu-cross: the proof ran"
    );
    show(&folded.state);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{all_proven, cells, key, pair};
    use super::super::{Ended, Source};
    use super::*;
    use crate::media_paths::{Entries, parse, resolve};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    /// What the stand-in's child does.
    #[derive(Clone, Copy)]
    enum Child {
        /// Proves everything after `ms`.
        Proves { ms: u64 },
        /// Runs until it is told to stop, then reads as our own kill.
        UntilStopped,
    }

    struct Fake {
        /// `on_default`'s answers in turn; the last one repeats.
        desktop: Mutex<Vec<Result<(), String>>>,
        /// How many times `on_default` was asked.
        polls: AtomicUsize,
        /// What each child does in turn; the last one repeats.
        children: Mutex<Vec<Child>>,
        /// How many reads of the key fail before one reads it.
        key_fails: AtomicUsize,
        key_reads: AtomicUsize,
        /// Whether a read of the key ever came while the claim was held.
        read_under_claim: AtomicBool,
        /// What a read of the key returns once it reads.
        key: Mutex<CrossKey>,
        file: Mutex<Option<CrossFile>>,
        runs: AtomicUsize,
        stores: AtomicUsize,
        one: AtomicBool,
    }

    /// The next answer of a script whose last answer repeats.
    fn next<T: Clone>(script: &Mutex<Vec<T>>) -> T {
        let mut answers = script.lock().unwrap();
        if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0].clone()
        }
    }

    /// What `Worker::key` says on a boot where DXGI finds no panel.
    const NO_PAIR: &str = "no hardware adapter owns the panel";

    fn winlogon() -> Result<(), String> {
        Err("the input desktop is Winlogon, not Default".into())
    }

    impl Fake {
        fn new(child: Child) -> Arc<Self> {
            Arc::new(Self {
                desktop: Mutex::new(vec![Ok(())]),
                polls: AtomicUsize::new(0),
                children: Mutex::new(vec![child]),
                key_fails: AtomicUsize::new(0),
                key_reads: AtomicUsize::new(0),
                read_under_claim: AtomicBool::new(false),
                key: Mutex::new(key()),
                file: Mutex::new(None),
                runs: AtomicUsize::new(0),
                stores: AtomicUsize::new(0),
                one: AtomicBool::new(false),
            })
        }

        fn runs(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
        }
    }

    impl Host for Fake {
        fn on_default(&self) -> Result<(), String> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            next(&self.desktop)
        }
        fn key(&self) -> Result<CrossKey, String> {
            if self.one.load(Ordering::SeqCst) {
                self.read_under_claim.store(true, Ordering::SeqCst);
            }
            let read = self.key_reads.fetch_add(1, Ordering::SeqCst);
            if read < self.key_fails.load(Ordering::SeqCst) {
                Err(NO_PAIR.into())
            } else {
                Ok(self.key.lock().unwrap().clone())
            }
        }
        fn cells(&self) -> Vec<String> {
            cells()
        }
        fn load(&self) -> Option<CrossFile> {
            self.file.lock().unwrap().clone()
        }
        fn store(&self, file: &CrossFile) -> Result<(), String> {
            self.stores.fetch_add(1, Ordering::SeqCst);
            *self.file.lock().unwrap() = Some(file.clone());
            Ok(())
        }
        fn run(&self, cells: &[String], stop: &dyn Fn() -> bool) -> ChildRun {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let started = Instant::now();
            let ended = match next(&self.children) {
                Child::Proves { ms } => {
                    std::thread::sleep(Duration::from_millis(ms));
                    Ended::Clean
                }
                Child::UntilStopped => {
                    while !stop() {
                        assert!(started.elapsed() < Duration::from_secs(10), "never stopped");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ended::Stopped
                }
            };
            ChildRun {
                ended,
                stdout: all_proven(&pair(), cells),
                last_step: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
                source: Source::Duplicate,
            }
        }
        fn now_unix(&self) -> u64 {
            7
        }
        fn one_child(&self) -> &AtomicBool {
            &self.one
        }
        fn tick(&self) -> Duration {
            Duration::from_millis(10)
        }
    }

    type Shown = Arc<Mutex<Vec<String>>>;

    fn states() -> Shown {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn show_into(shown: &Shown) -> impl Fn(&str) + Send + 'static {
        let shown = shown.clone();
        move |s: &str| shown.lock().unwrap().push(s.to_string())
    }

    fn canary(list: &str) -> MediaPaths {
        resolve(&Entries::default(), &parse(Some(list)))
    }

    fn never() -> impl Fn() -> bool + Send + 'static {
        || false
    }

    /// D19 item 5, red first: with both names off, no child.
    #[test]
    fn both_names_off_start_no_child() {
        let fake = Fake::new(Child::Proves { ms: 0 });
        assert!(!wanted(&MediaPaths::default()));
        let shown = states();
        let started = start(
            &MediaPaths::default(),
            fake.clone(),
            never(),
            show_into(&shown),
        );
        assert!(started.is_none());
        assert_eq!(fake.runs(), 0);
        assert!(shown.lock().unwrap().is_empty());
    }

    /// D19 item 5, red first: a canary and no verdict, one child, and its
    /// verdict cached.
    #[test]
    fn a_canary_and_no_verdict_run_one_child() {
        for list in [
            "cross_adapter",
            "copy_readback",
            "copy_readback,cross_adapter",
        ] {
            let fake = Fake::new(Child::Proves { ms: 0 });
            let shown = states();
            start(&canary(list), fake.clone(), never(), show_into(&shown))
                .expect("the canary asks for the proof")
                .join()
                .unwrap();
            assert_eq!(fake.runs(), 1, "{list}");
            assert_eq!(*shown.lock().unwrap(), vec!["running", "proven"], "{list}");
            let file = fake.file.lock().unwrap().clone().expect("the verdict");
            assert_eq!(file.key, key());
            assert!(!fake.one.load(Ordering::SeqCst), "the claim is given back");
        }
    }

    /// D19 item 5, red first: a verdict for the key, no child; the plan says
    /// what it read.
    #[test]
    fn a_verdict_for_the_key_runs_none() {
        let fake = Fake::new(Child::Proves { ms: 0 });
        run(fake.as_ref(), &never(), &|_| {});
        assert_eq!(fake.runs(), 1, "the first session proves");
        let shown = states();
        run(fake.as_ref(), &never(), &show_into(&shown));
        assert_eq!(fake.runs(), 1, "the second reads the verdict");
        assert_eq!(*shown.lock().unwrap(), vec!["cached:proven"]);
    }

    /// D19 item 5, red first: legacy over canary, no child, for each name and
    /// across them.
    #[test]
    fn legacy_over_canary_runs_none() {
        for (legacy, canary) in [
            ("cross_adapter", "cross_adapter"),
            ("copy_readback", "copy_readback"),
            ("copy_readback", "cross_adapter"),
            ("cross_adapter", "copy_readback,cross_adapter"),
        ] {
            let paths = resolve(&parse(Some(legacy)), &parse(Some(canary)));
            assert!(!wanted(&paths), "{legacy} over {canary}");
            let fake = Fake::new(Child::Proves { ms: 0 });
            assert!(start(&paths, fake.clone(), never(), |_| {}).is_none());
            assert_eq!(fake.runs(), 0, "{legacy} over {canary}");
        }
    }

    /// D19 item 5, red first: two sessions at once, one child. The second
    /// waits for the first's, says so (N5), and reads the verdict it left.
    #[test]
    fn two_sessions_at_once_run_one_child() {
        let fake = Fake::new(Child::Proves { ms: 300 });
        let (first, second) = (states(), states());
        let a = start(
            &canary("cross_adapter"),
            fake.clone(),
            never(),
            show_into(&first),
        )
        .unwrap();
        // The second session starts while the first one's child runs.
        let deadline = Instant::now() + Duration::from_secs(5);
        while fake.runs() == 0 {
            assert!(Instant::now() < deadline, "the first child never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = start(
            &canary("cross_adapter"),
            fake.clone(),
            never(),
            show_into(&second),
        )
        .unwrap();
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(fake.runs(), 1);
        assert_eq!(*first.lock().unwrap(), vec!["running", "proven"]);
        assert_eq!(
            *second.lock().unwrap(),
            vec![
                "waiting:child:another session's child is running",
                "cached:proven"
            ]
        );
    }

    /// PR 1's review, nit 3, red first: a session that waits for another
    /// session's child reads the key again right before its claim. Before, it
    /// claimed with the key it read before the wait: with the key moved
    /// meanwhile (here a Windows update's revision), it showed the verdict
    /// left under the dead key and ran no child.
    #[test]
    fn a_key_that_moves_while_another_child_runs_is_read_again_before_the_claim() {
        let fake = Fake::new(Child::Proves { ms: 300 });
        let (first, second) = (states(), states());
        let a = start(
            &canary("copy_readback"),
            fake.clone(),
            never(),
            show_into(&first),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while fake.runs() == 0 {
            assert!(Instant::now() < deadline, "the first child never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = start(
            &canary("copy_readback"),
            fake.clone(),
            never(),
            show_into(&second),
        )
        .unwrap();
        // The second session has read the key and waits for the first's child.
        while second.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the second session never waited");
            std::thread::sleep(Duration::from_millis(5));
        }
        let moved = CrossKey {
            os: "26300.2".into(),
            ..key()
        };
        *fake.key.lock().unwrap() = moved.clone();
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(fake.runs(), 2, "the second session ran its own child");
        assert_eq!(
            *second.lock().unwrap(),
            vec![
                "waiting:child:another session's child is running",
                "running",
                "proven"
            ]
        );
        let stored = fake.file.lock().unwrap().clone().expect("the verdict");
        assert_eq!(stored.key, moved, "stored under the key read at the claim");
    }

    /// D19 item 5 and A3 item 4, red first: a session that ends while its
    /// child runs ends the child, and nothing is cached or counted.
    #[test]
    fn a_session_that_ends_first_ends_the_child_and_caches_nothing() {
        let fake = Fake::new(Child::UntilStopped);
        let shown = states();
        let started = Instant::now();
        let ended = move || started.elapsed() > Duration::from_millis(200);
        start(
            &canary("cross_adapter"),
            fake.clone(),
            ended,
            show_into(&shown),
        )
        .unwrap()
        .join()
        .unwrap();
        assert_eq!(fake.runs(), 1);
        assert_eq!(*shown.lock().unwrap(), vec!["running", "stopped"]);
        assert_eq!(fake.stores.load(Ordering::SeqCst), 0, "both counts stay 0");
        assert!(fake.file.lock().unwrap().is_none());
        assert!(!fake.one.load(Ordering::SeqCst), "the claim is given back");
    }

    /// D19 item 3: a session that starts on `Winlogon` waits there, and tries
    /// once when the desktop becomes `Default`; one that ends while it waits
    /// runs nothing and says only that it waits (N5).
    #[test]
    fn a_session_on_winlogon_waits_and_one_that_ends_there_runs_nothing() {
        let fake = Fake::new(Child::Proves { ms: 0 });
        *fake.desktop.lock().unwrap() = vec![winlogon(), winlogon(), winlogon(), Ok(())];
        let shown = states();
        run(fake.as_ref(), &never(), &show_into(&shown));
        assert_eq!(fake.runs(), 1);
        assert_eq!(
            *shown.lock().unwrap(),
            vec![
                "waiting:desktop:the input desktop is Winlogon, not Default",
                "running",
                "proven"
            ]
        );

        let locked = Fake::new(Child::Proves { ms: 0 });
        *locked.desktop.lock().unwrap() = vec![winlogon()];
        let started = Instant::now();
        let ended = move || started.elapsed() > Duration::from_millis(100);
        let shown = states();
        run(locked.as_ref(), &ended, &show_into(&shown));
        assert_eq!(locked.runs(), 0);
        assert_eq!(
            *shown.lock().unwrap(),
            vec!["waiting:desktop:the input desktop is Winlogon, not Default"]
        );
    }

    /// N5, red first: a session whose poll never reads `Default` says that it
    /// waits and why: once, and again only when the reason changes. Before,
    /// its plan looked like that of a session that never asked.
    #[test]
    fn a_wait_shows_once_a_reason() {
        let locked = || Err::<(), String>("the console is locked".into());
        let fake = Fake::new(Child::Proves { ms: 0 });
        *fake.desktop.lock().unwrap() = vec![locked(), locked(), winlogon(), winlogon(), locked()];
        // It ends once the script and two more polls are read.
        let polled = fake.clone();
        let ended = move || polled.polls.load(Ordering::SeqCst) >= 7;
        let shown = states();
        run(fake.as_ref(), &ended, &show_into(&shown));
        assert_eq!(fake.runs(), 0);
        assert_eq!(
            *shown.lock().unwrap(),
            vec![
                "waiting:desktop:the console is locked",
                "waiting:desktop:the input desktop is Winlogon, not Default",
                "waiting:desktop:the console is locked",
            ]
        );
    }

    /// Q1, red first: a key that reads only on the third try still runs the
    /// child, and while it retries the plan says why, once. No read of the key
    /// holds the claim, so a retrying session holds no other back.
    #[test]
    fn a_key_that_reads_on_the_third_try_runs_the_child() {
        let fake = Fake::new(Child::Proves { ms: 0 });
        fake.key_fails.store(2, Ordering::SeqCst);
        let shown = states();
        run(fake.as_ref(), &never(), &show_into(&shown));
        assert_eq!(fake.key_reads.load(Ordering::SeqCst), 3);
        assert_eq!(fake.runs(), 1);
        assert_eq!(
            *shown.lock().unwrap(),
            vec![
                "waiting:pair:no hardware adapter owns the panel",
                "running",
                "proven"
            ]
        );
        assert!(
            !fake.read_under_claim.load(Ordering::SeqCst),
            "the key is read before the claim"
        );
    }

    /// Q1, red first: a key that never reads is tried 10 times, then the
    /// session gives up as before: `could_not_try:pair`, no child, nothing
    /// stored, and no count.
    #[test]
    fn a_key_that_never_reads_gives_up_after_ten_tries() {
        let fake = Fake::new(Child::Proves { ms: 0 });
        fake.key_fails.store(usize::MAX, Ordering::SeqCst);
        let shown = states();
        run(fake.as_ref(), &never(), &show_into(&shown));
        assert_eq!(fake.key_reads.load(Ordering::SeqCst), 10);
        assert_eq!(fake.runs(), 0);
        assert_eq!(fake.stores.load(Ordering::SeqCst), 0);
        assert!(fake.file.lock().unwrap().is_none());
        assert_eq!(
            *shown.lock().unwrap(),
            vec![
                "waiting:pair:no hardware adapter owns the panel",
                "could_not_try:pair:no hardware adapter owns the panel"
            ]
        );
        assert!(!fake.one.load(Ordering::SeqCst), "no claim is left held");
    }

    /// N7: a first child that ends `stopped` decides nothing, so the session
    /// that waited for the claim runs a child of its own (D19 item 3: the
    /// next consented session asks again).
    #[test]
    fn a_first_child_that_stopped_leaves_the_waiting_session_its_own() {
        let fake = Fake::new(Child::UntilStopped);
        *fake.children.lock().unwrap() = vec![Child::UntilStopped, Child::Proves { ms: 0 }];
        let (first, second) = (states(), states());
        let started = Instant::now();
        let a = start(
            &canary("cross_adapter"),
            fake.clone(),
            move || started.elapsed() > Duration::from_millis(300),
            show_into(&first),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while fake.runs() == 0 {
            assert!(Instant::now() < deadline, "the first child never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Bounded, so a claim never given back fails the test, not the run.
        let b_started = Instant::now();
        let b = start(
            &canary("cross_adapter"),
            fake.clone(),
            move || b_started.elapsed() > Duration::from_secs(5),
            show_into(&second),
        )
        .unwrap();
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(fake.runs(), 2, "the waiting session ran its own child");
        assert_eq!(*first.lock().unwrap(), vec!["running", "stopped"]);
        let second: Vec<String> = second
            .lock()
            .unwrap()
            .iter()
            .filter(|s| !s.starts_with("waiting:"))
            .cloned()
            .collect();
        assert_eq!(second, vec!["running", "proven"]);
        assert_eq!(fake.stores.load(Ordering::SeqCst), 1, "only the second's");
        assert!(!fake.one.load(Ordering::SeqCst), "the claim is given back");
    }
}
