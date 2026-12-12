// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3716 — a session's peer close runs to its end, whoever stops waiting.
//!
//! A close site waits for a peer's close at most
//! [`PEER_CLOSE_BUDGET`](crate::signaling::PEER_CLOSE_BUDGET)
//! ([`close_within_budget`](crate::signaling::close_within_budget)), and
//! before #3716 a close that overran was dropped where it stood. Since
//! `RTCPeerConnection::close` marks the peer closed at its first step, no
//! later close could finish the job: the ICE agent, every socket and the SCTP
//! association it had not reached yet lived until the daemon exited (17 UDP
//! sockets a session in the field). The causes found are fixed where they live
//! (the vendored webrtc, webrtc-sctp and webrtc-ice); this is the net under
//! the ones not found yet.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use webrtc::peer_connection::RTCPeerConnection;

use crate::signaling::PEER_CLOSE_BUDGET;

/// How long a peer's close goes on in the background after its caller stopped
/// waiting at [`PEER_CLOSE_BUDGET`]. It is spent in [`CEILING_STEP`]s
/// ([`within_steps`]), so a sleep does not use it up.
pub(crate) const PEER_CLOSE_CEILING: Duration = Duration::from_secs(60);

/// One step of the ceiling: the most of it that a sleep costs a close.
const CEILING_STEP: Duration = Duration::from_secs(1);

/// What [`within_steps`] saw: the close's own output, or `None` when the
/// ceiling was spent first, and the steps that ran out before either.
struct Stepped<T> {
    out: Option<T>,
    steps: u32,
}

/// #4593 — `closing` under `ceiling`, spent one `step` at a time.
///
/// One timer over the whole ceiling has run out at the first poll after a
/// sleep, however little of the ceiling the close had used: on Windows the
/// monotonic clock, and with it every tokio timer, counts a sleep (#3530).
/// The close was cut there, and the ICE agent or the SCTP association it had
/// not reached stayed alive. A sleep lands in a close by design: before one
/// the loop says its goodbye, and only then closes its peers.
///
/// Spent in steps, a sleep costs the step it landed in. That timer has run
/// out at the wake, and the next one starts from the clock as it reads then.
/// It holds for whatever stopped the process (a sleep, a hibernate, a paused
/// VM, a frozen process) and on every OS, with no clock of the OS's own to
/// read. The price is one timer a step while a close is under way.
async fn within_steps<F: Future>(
    ceiling: Duration,
    step: Duration,
    closing: F,
) -> Stepped<F::Output> {
    tokio::pin!(closing);
    // A step of no length would spend nothing, and never end.
    let step = step.max(Duration::from_millis(1));
    let mut left = ceiling;
    let mut steps = 0;
    loop {
        let this = step.min(left);
        if let Ok(done) = tokio::time::timeout(this, &mut closing).await {
            return Stepped {
                out: Some(done),
                steps,
            };
        }
        steps += 1;
        left -= this;
        if left.is_zero() {
            return Stepped { out: None, steps };
        }
    }
}

/// `pc.close()` on a task of its own, bounded by [`PEER_CLOSE_CEILING`]. A
/// caller that stops waiting no longer cuts the close short: it runs to the
/// end, and says so when that end came past the budget, in a panic, or never
/// came. Its own result goes back to a caller still waiting for it.
pub(crate) async fn close(
    pc: Arc<RTCPeerConnection>,
    session: bson::oid::ObjectId,
) -> Result<(), webrtc::Error> {
    close_with(async move { pc.close().await }, session).await
}

/// [`close`] around any close. The tests give it one that ends when they
/// say, or never.
async fn close_with<F>(closing: F, session: bson::oid::ObjectId) -> Result<(), webrtc::Error>
where
    F: Future<Output = Result<(), webrtc::Error>> + Send + 'static,
{
    let started = Instant::now();
    let close = tokio::spawn(async move {
        // A panic is caught here, not where the task is joined: a caller past
        // its budget has dropped the handle, and the panic reached stderr only.
        let closing = std::panic::AssertUnwindSafe(closing);
        let closing = futures::FutureExt::catch_unwind(closing);
        let stepped = within_steps(PEER_CLOSE_CEILING, CEILING_STEP, closing).await;
        // `took_ms` is by the clock, and `steps` is what the close was given.
        // Far apart, a sleep fell inside the close (#4593).
        let took_ms = started.elapsed().as_millis() as u64;
        let steps = stepped.steps;
        match stepped.out {
            Some(Ok(result)) => {
                if took_ms > PEER_CLOSE_BUDGET.as_millis() as u64 {
                    info!(
                        session = %session,
                        took_ms,
                        steps,
                        "peer close finished in the background, past its budget (#3716)"
                    );
                }
                result
            }
            // What the close had not reached yet stays alive, and a service
            // has no stderr to read the panic from.
            Some(Err(payload)) => {
                let panic = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                warn!(
                    session = %session,
                    took_ms,
                    %panic,
                    "peer close panicked — what it did not reach stays alive (#3716)"
                );
                Err(webrtc::Error::new(format!(
                    "the peer's close panicked: {panic}"
                )))
            }
            None => {
                warn!(
                    session = %session,
                    ceiling_ms = PEER_CLOSE_CEILING.as_millis() as u64,
                    took_ms,
                    "peer close did not finish within its ceiling — what it did not reach stays alive (#3716)"
                );
                Ok(())
            }
        }
    });
    // A JoinError is the runtime going down, which takes the rest with it.
    close.await.unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;
    use tokio::time::advance;

    const CEILING: Duration = Duration::from_secs(60);
    const STEP: Duration = Duration::from_secs(1);

    /// A close that ends when its sender says so, as a peer's close ends when
    /// what it waits for comes.
    async fn close_on(signal: oneshot::Receiver<()>) -> &'static str {
        let _ = signal.await;
        "closed"
    }

    /// The process runs for `d`: every timer that comes due in it fires at
    /// its own time, as on a computer that is awake.
    async fn awake(d: Duration) {
        tokio::time::sleep(d).await;
    }

    /// The computer sleeps for `d`: the clock jumps, and nothing ran in
    /// between.
    async fn asleep(d: Duration) {
        advance(d).await;
    }

    /// A close that is done comes back at once, with no step spent.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_ends_is_returned_with_no_step_spent() {
        let started = tokio::time::Instant::now();
        let stepped = within_steps(CEILING, STEP, async { "closed" }).await;
        assert_eq!(stepped.out, Some("closed"));
        assert_eq!(stepped.steps, 0);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// A close that never ends is cut when the ceiling is spent: sixty
    /// seconds of running, and no more.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_never_ends_is_cut_at_its_ceiling() {
        let started = tokio::time::Instant::now();
        let stepped = within_steps(CEILING, STEP, std::future::pending::<()>()).await;
        assert_eq!(stepped.out, None);
        assert_eq!(stepped.steps, 60);
        assert_eq!(started.elapsed(), CEILING);
    }

    /// #4593 — the computer sleeps for three hours with a close under way.
    /// At the wake the clock is hours past the ceiling, and the close has had
    /// two and a half seconds of it. It goes on, and ends when its own end
    /// comes.
    #[tokio::test(start_paused = true)]
    async fn a_sleep_costs_a_close_one_step_and_not_its_ceiling() {
        let (end, signal) = oneshot::channel();
        let closing = tokio::spawn(within_steps(CEILING, STEP, close_on(signal)));
        tokio::task::yield_now().await;
        awake(Duration::from_millis(2_500)).await;
        asleep(Duration::from_secs(3 * 3600)).await;
        awake(Duration::from_millis(4_500)).await;
        assert!(!closing.is_finished(), "cut at the wake");
        end.send(()).expect("the close is still there to be ended");
        let stepped = closing.await.expect("the task");
        assert_eq!(stepped.out, Some("closed"));
        // Two steps before the sleep, the one the sleep landed in, and four
        // after it.
        assert_eq!(stepped.steps, 7);
    }

    /// A second sleep costs one more step, and the ceiling still ends a close
    /// that never does: sixty steps, however long the sleeps between them.
    #[tokio::test(start_paused = true)]
    async fn sleeps_do_not_lift_the_ceiling() {
        let closing = tokio::spawn(within_steps(CEILING, STEP, std::future::pending::<()>()));
        tokio::task::yield_now().await;
        awake(Duration::from_millis(500)).await;
        asleep(Duration::from_secs(8 * 3600)).await;
        awake(Duration::from_millis(500)).await;
        asleep(Duration::from_secs(8 * 3600)).await;
        // Each sleep spent the step it landed in. Fifty-eight are left, one
        // second of running each.
        awake(Duration::from_millis(57_500)).await;
        assert!(!closing.is_finished(), "a step is still left");
        awake(STEP).await;
        assert!(closing.is_finished(), "sixty steps, and it goes on");
        let stepped = closing.await.expect("the task");
        assert_eq!(stepped.out, None);
        assert_eq!(stepped.steps, 60);
    }

    /// A ceiling that is no whole number of steps is spent whole: its last
    /// step is what is left of it.
    #[tokio::test(start_paused = true)]
    async fn the_last_step_is_what_is_left_of_the_ceiling() {
        let started = tokio::time::Instant::now();
        let ceiling = Duration::from_millis(2_500);
        let stepped = within_steps(ceiling, STEP, std::future::pending::<()>()).await;
        assert_eq!(stepped.out, None);
        assert_eq!(stepped.steps, 3);
        assert_eq!(started.elapsed(), ceiling);

        // A ceiling under one step is that one short step.
        let started = tokio::time::Instant::now();
        let short = Duration::from_millis(300);
        let stepped = within_steps(short, STEP, std::future::pending::<()>()).await;
        assert_eq!(stepped.steps, 1);
        assert_eq!(started.elapsed(), short);
    }

    /// #4593 — the peer's close as its callers run it. The computer sleeps
    /// for three hours with the close under way, and the close is still there
    /// at the wake. It ends when its own end comes, with its own result.
    #[tokio::test(start_paused = true)]
    async fn a_peer_close_under_way_at_a_sleep_goes_on_at_the_wake() {
        let (end, signal) = oneshot::channel::<()>();
        let reached = Arc::new(AtomicBool::new(false));
        let last = Arc::clone(&reached);
        let closing = tokio::spawn(close_with(
            async move {
                let _ = signal.await;
                // What the close had not reached when the computer slept.
                last.store(true, Ordering::SeqCst);
                Ok::<(), webrtc::Error>(())
            },
            bson::oid::ObjectId::new(),
        ));
        tokio::task::yield_now().await;
        awake(Duration::from_millis(2_500)).await;
        asleep(Duration::from_secs(3 * 3600)).await;
        awake(Duration::from_millis(4_500)).await;
        assert!(!closing.is_finished(), "cut at the wake");
        end.send(()).expect("the close is still there to be ended");
        let result = closing.await.expect("the task");
        assert!(result.is_ok(), "{result:?}");
        assert!(
            reached.load(Ordering::SeqCst),
            "the close never reached its end"
        );
    }

    /// The ceiling holds in the peer's close: one that never ends is let go
    /// after sixty seconds of running, and its caller is not failed for it.
    #[tokio::test(start_paused = true)]
    async fn a_peer_close_that_never_ends_is_let_go_at_its_ceiling() {
        let started = tokio::time::Instant::now();
        let result = close_with(std::future::pending(), bson::oid::ObjectId::new()).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(started.elapsed(), PEER_CLOSE_CEILING);
    }

    /// A close that panics is its caller's error, and not its caller's panic
    /// (#3716).
    #[tokio::test(start_paused = true)]
    async fn a_peer_close_that_panics_is_its_callers_error() {
        let broken = async { panic!("the close broke") };
        let result = close_with(broken, bson::oid::ObjectId::new()).await;
        let error = result.expect_err("a panic is an error").to_string();
        assert!(error.contains("the close broke"), "{error}");
    }
}
