# FR-156: An update never cuts live work by surprise

**Issue:** [#4491](https://github.com/gjovanov/roomler-ai/issues/4491) · **Status:** P1, P1c and P1d built
([#4523](https://github.com/gjovanov/roomler-ai/pull/4523), [#4588](https://github.com/gjovanov/roomler-ai/pull/4588),
[#4646](https://github.com/gjovanov/roomler-ai/pull/4646)); P1 and P1c field-verified on 0.4.241, P1 on Windows and
Linux and P1c on Windows; F2, on the Mac, open; P1b done (#4457's hold kept, Decision 11); P2a, P2b1 and P2b1b merged
([#4756](https://github.com/gjovanov/roomler-ai/pull/4756), [#4757](https://github.com/gjovanov/roomler-ai/pull/4757),
[#4775](https://github.com/gjovanov/roomler-ai/pull/4775)), P2b1 and P2b1b not yet field-verified (F5b, F5c); P2b
(the push's arm) built, in review; the rest of P2, and P3–P5, not built. D1, D2, D4, D5, D6 and D7 are ruled
(Decisions 9, 12, 11, 10, 13 and 14), and
the report's shape with them (Decision 15); D3 and D8–D10 are open, each with a proposal.
**From:** the issue's design, and the operator's rulings of 2026-11-27 on
[#3429](https://github.com/gjovanov/roomler-ai/issues/3429#issuecomment-7214879318) (the push, the notice, the rejoin)
and [#4469](https://github.com/gjovanov/roomler-ai/issues/4469#issuecomment-7214882225) (fix the count, in P1). Where
the issue and a ruling differ, the ruling wins, and Decisions names each place.
**Builds on:** #3429's slice 1 (#4225: `busy.rs`, `periodic_gate`, `decide_defer`), #4245 and #4253 (`UpdateAsk`,
`cycle_arm`), #4457 (`OUTAGE_RECHECK_HOLD`), [FR-151](FR-151-mac-update-waits-for-live-work.md) (the Mac's root
update helper and its gate), [FR-96](FR-96-per-user-linux-installs-update-themselves.md) P2b (the replaced-binary
watch), [FR-101](FR-101-rc-session-hygiene.md) P4b-2 (`rc:idle`),
[FR-138](FR-138-the-session-outlives-its-control-socket.md) (the held session and `rc:agent.resume_window`)
**Related:** #4407 and #4469 (a dead SSH connection counted), [FR-2](FR-2-pin-update-downgrade-guard.md) and
[FR-67](FR-67-update-outcome-observability.md) (the push's pin guard and its refusals),
[FR-27](FR-27-consent-surfaces-and-desktop-companion.md) (the host's surfaces),
[FR-105](FR-105-roomler-ssh-as-system.md) (SSH through the Windows service),
[FR-147](FR-147-root-out-of-homes-macos.md) (the person's child on a Mac), #4372 (on a Mac one wake runs the
update helper twice; it has its own owner, and P2's Mac half waits for its work, as The Mac in P2 says)

**Anchors:** master `500b556e4` (2026-11-27), read in the tree. The russh anchors are in the sources of russh 0.62.7,
the version `Cargo.lock` pins.

## Goal

An agent update never cuts someone's live work by surprise, and never waits for work that is not there.

Today four things fall short of that. The busy model that #3429's slice 1 made the periodic check read counts an SSH
connection that a network move already ended, and it counts no tunnel flow at all. An admin's push installs at once
over everything. A restart that cuts a session tells nobody first, and the session's end reads as `agent_disconnect`.
The viewer then comes back as a new session, which a device that asks for consent asks about again.

After this FR one busy model answers "what would a restart cut?" for every restart the daemon makes, and it counts
only work it can prove is live. The restart paths differ only in their budgets: the periodic check keeps its hour and
its seven defers, and an admin's push becomes a deadline (15 minutes by default, 0 for now). Every path waits out a
state a restart could wedge. A restart that has to cut live work is announced 60 s ahead, to the viewer, on the host's
own surface and to each SSH session. Its end is recorded as an update, and the viewer rejoins by itself, so the update
reads as a pause.

## Evidence

- **Updates cut live sessions (#3429).** On 2026-11-03, during the 0.4.199 roll, a bulk push reached a device while a
  person worked through it (more than 1,000 input events). The session ended `agent_disconnect` 4 s after the update
  started, and the same controller was back 12 s later. On 2026-11-20 a periodic install on 0.4.229 cut a session of
  almost four hours: the installer spawned at 22:55:53, 0.4.230 ran at 22:55:58, and the viewer was back, as a new
  session, at 22:56:06 ([slice 1's comment](https://github.com/gjovanov/roomler-ai/issues/3429#issuecomment-7060976168)).
- **Slice 1 made the periodic check wait; a push still does not.** #4225's gate defers the periodic check on live
  work, and its field cell is GREEN on 0.4.237: a session and an SSH shell each deferred it by the hour, and the first
  check after each installed ([AC7](https://github.com/gjovanov/roomler-ai/issues/3429#issuecomment-7180986064)). A
  push takes another arm: `cycle_arm` sends an operator's ask to `CycleArm::Forced`, live work or not
  (`agents/roomlerd/src/updater.rs:3895-3899`), and the loop installs with a warning (`:3675-3696`). On a Mac the
  helper forces over both halves, a network move included, for a push the root half recorded
  (`agents/roomlerd/src/helper_gate.rs:210-214`). A push inside the 5-minute install cooldown is dropped
  (`updater.rs:3658-3670`). The server sends the push to every target that will act on it
  (`crates/modules/fleet/src/agent.rs:2332-2338`, `:2478-2486`), and the result says only whether a socket took it
  (`TriggerUpdateResult`, `:2248-2267`). The dashboard then promises a restart "shortly"
  (`ui/src/components/admin/AgentsSection.vue:2180-2192`).
- **A dead SSH connection counts (#4407, #4469).** `LIVE_CONNECTIONS` counts every open connection
  (`agents/roomlerd/src/ssh.rs:3131-3161`). Both server configs send no keepalive and end a connection after 600 s of
  silence (`:661-670`, `:748-756`), so the server learns that a network move ended a quiet connection only at that
  timeout. In #4407's lab on 0.4.235 the outage recheck read `busy=1 SSH connection(s), the network moved in the last
  10 min … next_check_secs=3600`, and the session ended 19 s later. #4457 holds that recheck once on Windows and Linux
  (`OUTAGE_RECHECK_HOLD`, `updater.rs:3831`; the hold, `:3910-3921`). The Mac has no hold: #4469, a reading of the code,
  not yet seen in the field.
- **A live tunnel flow does not count at all.** `Busy` has no field for one (`agents/roomlerd/src/busy.rs:32-48`). The
  exit side's four handlers (`agents/roomlerd/src/tunnel/acceptor.rs:106-208`, `:223`, `:354`, `:452`) and the
  daemon-hosted forwards (`agents/roomlerd/src/tunnel/client_mgr.rs:151-187`) keep byte counters per flow
  (`FlowStats`, `crates/tunnel-core/src/forward.rs:105-157`), but nothing lists the flows across the process, and the
  netstack's SOCKS front counts nothing (`copy_bidirectional`, `crates/tunnel-core/src/overlay/netstack_socks.rs:182`).
  So an update cuts a forward that carries an RDP or a database connection without a word.
- **Nobody is told, and the end reads as a disconnect.** The daemon spawns the installer and exits
  (`act_on_outcome_with`, `updater.rs:3460-3471`). The server sees its socket go: `end_agent_sessions` ends each
  session `AgentDisconnect` (`crates/modules/fleet/src/hub.rs:1234-1259`), or, with FR-138's window, the hub holds
  each for a claim (`detach_agent_sessions`, `crates/modules/fleet/src/hub/resume.rs:264-294`) that the restarted
  process, which holds no peer, never makes. The viewer redials an `agent_disconnect` (`isRetryableTerminateReason`,
  `ui/src/composables/useRemoteControl.ts:351-354`; `:9584-9596`). A redial is a new request, so a device that asks
  for consent asks again, as after a pod roll's cut (`docs/remote-control.md:5272`). An SSH client is not told: it
  waits for its carrier to give up (`docs/roomler-ssh.md:658-660`).

## Design

### One busy model, proven live (P1)

`busy::now` (`busy.rs:111-120`) stays the one answer, which every restart path reads, through `gate_now`
(`:125-128`) or directly. What it counts changes:

| Work | Counts while | The evidence of life |
|---|---|---|
| a remote-control session | it is in the session registry | unchanged: ICE keeps checking the pair, and a peer that fails ends its session (`agents/roomlerd/src/peer.rs:988-995`) |
| an SSH connection | its client sent a packet within D1's window (90 s) | the server sends a keepalive every 30 s, and any packet back stamps the connection |
| a tunnel flow | it moved bytes, either way, within the same window | a stamp beside every byte count its pumps add |
| a Fleet RPC run, a transfer, a recording | it runs | unchanged: local work |
| a network move in the last 10 min, an install in flight | its window lasts | unchanged; P2 makes both a wedge on every path, and narrows the move to one of the control path (D6) |

#### SSH: the keepalive and its answer

What russh 0.62.7's server does, read from its loop:

- **`keepalive_interval`** (default `None`) sends `keepalive@openssh.com` with want-reply once that long has passed
  since the client's last packet or the last keepalive (russh `src/server/session.rs:749-757`; the timer is reset at
  `:805-812`).
- **`keepalive_max`** (default 3) **closes the connection.** Each time the timer fires it adds one to a count that
  any packet from the client zeroes (`:797-804`), and a fire that takes the count past the maximum returns
  `KeepaliveTimeout` instead of sending (`:751-754`). At a 30 s interval the default ends a silent client after
  120 s. `keepalive_max = 0` never closes on keepalives (`:751`).
- **The answer reaches no handler.** A REQUEST_SUCCESS or REQUEST_FAILURE that answers a keepalive is dropped
  (russh `src/server/encrypted.rs:1697-1703`, `:1742-1748`). russh's own test of life is "any packet from the client"
  (`session.rs:797-804`), whose comment records OpenSSH 9.6p1 answering with REQUEST_FAILURE. The `Handle` cannot
  ping, since none of the messages it sends is a keepalive (`session.rs:34-90`); `send_ping`, which does report the
  answer, is a method of `Session` only (`:1172-1185`).
- **`inactivity_timeout`** (600 s here) is reset at the end of every pass of the loop that did not send a keepalive
  (`session.rs:813-820`). A keepalive's own pass leaves it, and the pass that reads the answer resets it.

So P1:

1. Sets `keepalive_interval: Some(30 s)` and `keepalive_max: 0` in both configs (`ssh.rs:661-670`, `:748-756`), and
   keeps `inactivity_timeout` at 600 s. Keepalives never close a connection.
2. Stamps the transport, since nothing above it hears an answer. A wrapper around the stream that `run_stream` reads
   (`serve_conn`, `ssh.rs:3086`) records the monotonic time of each read that returns bytes, and every packet from
   the client is such a read: a keepalive's answer, a keystroke, a window adjustment. On Windows the SYSTEM service's
   russh reads the carry's pipe (`ssh.rs:3122`), so there the stamp is the worker's, on the client's side of
   `splice_framed` (`agents/roomlerd/src/ssh_service.rs:916-920`), where the worker already holds the connection's
   `LiveConnection` (`:914`).
3. Turns `LIVE_CONNECTIONS` (`ssh.rs:3135`) into a registry of the open connections, each with its stamp, and
   `live_connections()` (`:3139-3141`) into a count of those heard within D1's window. A connection is stamped when it
   opens.

The gate stops waiting for a connection that stops answering, and the connection's own timeouts still decide when it
ends. A dead carrier ends as it does today, 600 s after the last pass that was not a keepalive's: the client's last
packet, or the session's last output. Two side effects follow:

- **An idle session whose client answers no longer ends after 600 s of silence** (D5), since its answers reset the
  timer. The 600 s was written as a reaper for a dropped carrier (`ssh.rs:662-663`), and that reaper stays. A client
  that sets `ServerAliveInterval` keeps an idle session open today already, a key-list session is unbounded by design
  (`docs/roomler-ssh.md:381`), and a grant's session ends at its `session_secs` (`:378`).
- **A connection whose client's host has closed its end ends sooner.** Once the path is back, the first keepalive the
  mesh carries draws a reset, as output in flight does (#4457). On a carrier that never comes back, russh keeps a
  record for each unanswered keepalive (`open_global_requests`, `session.rs:1158-1170`), one every 30 s until the
  connection ends: 20 for a quiet one, by the 600 s timeout.

Both clients answer. `roomler ssh` runs the system OpenSSH client (`agents/roomler-cli/src/sshcmd.rs:94-113`), which
answers a global request it does not know with REQUEST_FAILURE (RFC 4254 §4), as russh's comment records. russh's own
client answers `keepalive@openssh.com` with REQUEST_SUCCESS (russh `src/client/encrypted.rs:702-707`), and so do the
cells' test clients (`ssh.rs:3688`). Either answer is a packet, so either stamps.

#### Tunnel flows

- `FlowStats` (`forward.rs:105-157`) gains the time its counters last moved, stamped beside each add by the pumps of
  all four runners: `run_flow` (`:581-589`), `run_flow_quic` (`:748`), `run_flow_udp_dc` (`:954`) and
  `run_flow_udp_quic` (`:1008`).
- tunnel-core gains a process-wide list of the flows that run, each held in it for its runner's life by a guard, as
  `FlowGauge` holds a session's gauge (`:241-262`). The one list covers the exit side's handlers and the daemon's own
  forwards and SOCKS5 listeners, which run the same runners.
- The netstack's SOCKS front (`netstack_socks.rs:182`) copies through a counting copy that joins the list.
- `Busy` gains `tunnel_flows`, the flows that moved bytes within D1's window, counted in `cuttable_count`
  (`busy.rs:62-64`) and named `N tunnel flow(s)` by `Display` (`:80-107`).

Traffic over the kernel TUN (`overlay-l3`) has no pump of the daemon's to count, and whether a restart ends a
connection over it is the OS's to decide. It is out of scope.

#### The Mac

The root helper reads each half's `live_work` (`crates/localapi/src/lib.rs:1885-1907`, answered at
`agents/roomlerd/src/localapi_state.rs:1161-1179`), which counts from `busy::now`. So the SSH count is true there
with no change to the helper, as the ruling says. A tunnel flow is a new kind of work, so it needs a field:
`LiveWorkInfo` gains `tunnel_flows` (`#[serde(default)]`, so an older daemon reads as none). The helper maps it in
three places: where it builds a `Busy` from an answer (`Reading::counts`, `helper_gate.rs:98-110`), in `what_it_cuts`
(`:292-317`; both are full literals, which a new field breaks until they map it), and among the root half's work that
a person's ask may not cut (`root_beyond_sessions`, `:220-226`). FR-151's ruling stands: the outage recheck on a Mac
is an uncounted wake.

The person's half reaches the helper through FR-147's child (`roomlerd one-row-home live-work`), whose reply carries
the counts as `LiveWorkCounts` (`agents/roomlerd/src/one_row_home.rs:379-388`, every field required and unknown ones
refused). It carries `tunnel_flows` too, bound-checked as the other counts are (`Reply::parse`, `:619-626`); the child
is root's own version (its check of itself), so the field is required there like the others. Without it, a flow in
the person's half would never reach the helper.

#### The clock

A liveness age counts the time the host slept (P1's design choice, not a ruling): a laptop that slept for an hour
heard its client an hour ago, not just now. `std::time::Instant`, which tokio's clock reads outside tests, does not
promise that. Its documentation says "it is also not specified whether system suspends count as elapsed time or not.
The behavior varies across platforms and Rust versions" (std 1.95.0, `library/std/src/time.rs`), and it reads
`CLOCK_MONOTONIC` on Linux, `CLOCK_UPTIME_RAW` on macOS and `QueryPerformanceCounter` on Windows (tokio 1.52.3,
`src/time/clock.rs`, reads `std::time::Instant::now()` without `test-util`). So every stamp reads one seam,
`liveness::Clock` (`crates/tunnel-core/src/liveness.rs`), whose host arm is chosen per OS:

| OS | The stamp reads | Counts sleep | Source |
|---|---|---|---|
| Linux | `clock_gettime(CLOCK_BOOTTIME)` | yes | clock_gettime(2): `CLOCK_BOOTTIME` is "identical to `CLOCK_MONOTONIC`, except that it also includes any time that the system is suspended" (Linux 2.6.39 on; Rust's floor is 3.2), and `CLOCK_MONOTONIC`, Instant's, "does not count time that the system is suspended" |
| macOS | `clock_gettime(CLOCK_MONOTONIC)` | yes | Apple's clock_gettime(3): `CLOCK_MONOTONIC` "will continue to increment while the system is asleep", and `CLOCK_UPTIME_RAW`, Instant's, "does not increment while the system is asleep" (macOS 10.12 on, Rust's floor) |
| Windows | `Instant`, which is `QueryPerformanceCounter` | yes | Microsoft's "Acquiring high-resolution time stamps": QPC counts the ticks "since the Windows operating system was started, including the time when the machine was in a sleep state such as standby, hibernate, or connected standby" |
| any other | `Instant` | not promised | no clock is chosen where none is documented; no supported device runs one |

The clock is chosen once, at the first stamp. Were the kernel to refuse it (it cannot, on Rust's floor), every stamp
reads `Instant` instead, which then does not count the host's sleep: no reading mixes two clocks. The seam's other
arm, `Clock::Tokio`, is tokio's clock from an origin, which a paused test runtime moves: S1, S2, T1 and U1 run on it
(C2), and C1 checks the host arm against the clock that stops while the host sleeps. A touch is one clock read and one
relaxed store.

### One gate, a budget for each path (P2)

| Path | Today | After this FR |
|---|---|---|
| the periodic check (`run_periodic`, `updater.rs:3500`) | defers 1 h on live work and 2 min on a network move alone, and forces after 7 defers, over a move too (`decide_defer`, `:185-193`) | the same budget, on proven-live work. At the cap it forces over live work only, with the notice first (P3); a wedge is waited out, the move being one of the control path, rechecked every 120 s and backstopped at a day (D6) |
| the outage recheck (`agents/roomlerd/src/signaling.rs:785-789`) | the periodic cycle run early, held once beside a move (#4457) | unchanged; the hold kept (D4, Decision 11) |
| an admin's push, single or bulk (`rc:agent.update`) | installs at once over everything, and is dropped inside the install cooldown | a deadline. Nothing live: it installs at once. Live work: a look every 60 s until the work ends or the deadline passes, then the notice and the install. A wedge is waited out, by `0` too, up to D6's backstop. Reported for each target, by a word on the device's caps |
| the Mac's root helper (FR-151) | the periodic gate on both halves. A push the root half recorded forces over both, a move included | the same budgets, and a recorded push is a deadline, never over the root half's move |
| the replaced-binary restart (FR-96 P2b, a per-user Linux daemon) | waits for idle, never over a wedge, and cuts at 24 h (`agents/roomlerd/src/replaced_binary.rs:113-139`) | the same, on proven-live work. The notice comes before a cut at the ceiling, and a push's deadline bounds it (D7, in P2b2) |
| a person's own update (`roomlerd self-update`, "Apply update") | installs at once | unchanged: out of scope |

#### The push's deadline

- **The wire.** `ServerMsg::UpdateNow` (`crates/remote_control/src/signaling.rs:2750-2764`) gains
  `deadline_secs: Option<u32>`, and so do both request bodies (`TriggerUpdateRequest`, `agent.rs:2168-2183`;
  `BulkTriggerUpdateRequest`, `:2351-2365`). A body that names none gets the default, 900 s, and `0` is now. The
  route resolves the deadline and always sends a number: at most the periodic budget, 7 × 3600 s, and `0` while
  `rc.update_wait` is off. The device clamps it again. A frame with no number comes only from a server older than
  P2a, or one rolled back to it, and the device reads it as 900 s (Decision 12). The frame also carries `push_id`, an
  id the server gives each push, which the device's report names (The report). A device advertises the verb
  `update-wait` per install path, not per build
  (`RpcCap`, `crates/remote_control/src/models.rs:975`, matched by equality in `has_rpc`, `:1391-1393`): Windows and
  a Linux system daemon from P2b, a per-user Linux daemon under its root helper from P2b2, a Mac from P2c. So no row
  reads a wait that the device's path does not make. An older device reads the frame as today's push, since
  `ServerMsg` has no `deny_unknown_fields` (`signaling.rs:2336-2338`): it ignores `push_id` as it ignores
  `deadline_secs`, and installs at once. `TriggerUpdateResult` gains `waits` and the target's `push_id`, so each row
  says which of the two it was, and which push its report answers.
- **The daemon.** `UpdateAsk::Operator` (`updater.rs:3244-3255`) carries the deadline, and the loop keeps one pending
  push; a later push replaces it, deadline and pin. Its first look probes the feed (`probe_once`, `:1882-1927`). A
  device already on the release answers so and waits for nothing, and a newer release's version is what the report
  and the notice name. A pinned push names its pin, and runs `pin_version` (`:1830`) when it installs. The deadline
  runs on P1's host clock, which counts the host's sleep, so a device that slept past it reads it as passed (W18).
  Each look then reads `gate_now`:
  - a wedge (a move of the control path in the last 10 min, an install in flight: "What the update gate counts as a
    move", below): wait, and look again in 60 s, deadline or not, up to D6's backstop of a day;
  - nothing cuttable: download and verify, then read the gate again before the install, so a session that started
    during the download is waited for (W15);
  - live work before the deadline: wait, and look again in 60 s;
  - live work at the deadline: download and verify, then the install, with today's warning
    (`forced_update_warning`). The notice before it is P3's: until P3 ships, the install at the deadline carries the
    warning alone.
- **The budgets stay apart.** A push neither resets the periodic budget nor counts toward it: the timer's cycles keep
  their own count (`defers_after`, `updater.rs:3862-3873`), and whichever of the two reaches its end first installs.
  An install ends both.
- **The cooldown.** A push inside the install cooldown (`STARTUP_UPDATE_COOLDOWN`, `:71`) is no longer dropped
  (`:3658-3670`). The install the cooldown guards is in flight, which is a wedge (`update_in_flight`, `:437-439`,
  for 10 min after the marker, `:430`), so the push waits it out and then runs. The marker is never cleared
  (`recent_update_attempt`, `:261`), so a push in the 10 minutes after an install waits for the rest of them. The
  marker's wedge counts an install only (D6). The helpers drop a push in their own cooldown too: the Linux root
  helper's wait is P2b2's (D7), and the Mac helper's is P2c's.
- **The cap never forces over a wedge.** `decide_defer` (`:185-193`) forces at the cap over a move too, and two cells
  pin that (`:8094-8104`, `:8106-8118`). Under the ruling the periodic cap forces over cuttable work only, and a move
  at the cap defers again by 2 min, even with live work counted ("What the update gate counts as a move", below).
  Those two cells change in P2b. A wedge that never ends meets D6's backstop of a day.
- **The Mac.** The forwarder records the push with its deadline (`forward_triggers_to`, `updater.rs:4243-4245`;
  `AskedBy::Operator`, `:3268-3277`), and `live_work` answers it in a new defaulted field beside `ask_age_secs`
  (`lib.rs:1902-1906`). The helper's rule for the root half's fresh ask (`helper_gate.rs:210-214`) becomes the
  deadline rule over both halves, looked at every 60 s by the waiting helper (its `TICK` is 5 s, `:52`), and never
  over the root half's move. A push the person's half recorded keeps FR-151's reach under the same deadline: their own
  work and the root half's remote-control sessions (`:215-229`). An ask with no deadline is today's: an older
  daemon's, and the person's own click. The helper waits out its own cooldown instead of dropping the push (W21),
  and the daemon wakes it again while a push waits past the time the helper stays awake (W20).
  - **This half, P2c, waits for the Mac's F2 (AC3) and for #4372's last read.** #4372 is about how the helper is
    woken (its removal of the wake file fires `WatchPaths` again), and it has its own owner. A push waiting on a Mac
    must wake the helper again, so before this half starts, read #4372's state and wait for any open change to
    `helper_gate.rs`. An option here that changes how a wake is read, or how the wake file is removed, goes to the
    owner of #4372 first.

#### The report

Decision 15, ruled 2026-12-01 (anchors at `dcbfe139e`, not at the spec's own pin).

The device reports a push as a word on its caps, `update_wait`, beside `update_mode` and `last_install`
(`crates/remote_control/src/models.rs:471`, `:483`), never as a message of its own. The word is stamped at every
announcement, as those two are (`agents/roomlerd/src/signaling.rs:8813`, `:8819`). A beat's caps replace the row's,
so a word written only into the hello would be gone at the first beat that carries caps. Stamped every time, it stays
true across a reconnect and across FR-22's hand-over, each a new socket and a new hello, while the device still
waits, and it is at most one beat late.

- **What it says.** The push it answers, by its `push_id`, and the device's state for it, with the version: waiting
  (for what, in `Busy`'s words, and until when), installing, up to date, done, or dropped (a push it will not act
  on, W19). From P3 it also says noticed, with the cut's time. An install at D6's backstop says so, and a per-user
  Linux daemon with no supervisor says "installed; it restarts when it is next started", never "waiting" (D7).
- **Only the primary's row.** The word rides the per-enrollment stamp that `update_mode` uses. A secondary
  enrollment never acts on a push (`agents/roomlerd/src/signaling.rs:6756-6775`). Its `update_mode` word is there
  so the server refuses that push and says why. So only the primary enrollment's caps carry the word, and only its
  row shows the report.
- **The server's row.** The server keeps the word as it keeps the rest of the caps: the hello's and every beat's
  caps replace the row's. There is no new tag, so no `CLIENT_MSG_OWNERS` row and no re-recorded composition
  baseline, and the row gets no field, writer or filter of its own.
- **The dashboard.** It shows each device's report, and the bulk push's result lists each target's. From a push's
  time until a word that names that push arrives, the row reads "sent, no answer yet", never "waiting" on the
  strength of `waits` alone. That also covers a control socket that reads green while the device is offline.
- **Older ends.** An older server's serde drops the unknown caps field, since `AgentCaps` has no
  `deny_unknown_fields` (`crates/remote_control/src/models.rs:310-311`), so its dashboard shows `delivered` alone.
  An older device sends no word and advertises no `update-wait`, so its push reads `waits: false`, and its row says
  it installs at once.

The release lane pushes through the same routes, so it needs no session check of its own. After a roll it reads
each row's report for as long as a deadline lasts, not the version alone (Decision 12).

#### What the update gate counts as a move (D6)

Decision 13, ruled 2026-12-01 (anchors at `dcbfe139e`, not at the spec's own pin).

- **Today.** A move is netstate's Major: the default route moved, the uplink beneath an exit moved, or any address
  was lost on any interface (`crates/tunnel-core/src/overlay/netstate.rs:253-255`, `:283`). The sample skips only
  loopback, so a link-local IPv6 address counts too (`netstate.rs:665-667`). `net_transition_recent`
  (`agents/roomlerd/src/updater.rs:213`) reads a Major in the last 600 s.
- **The control path.** The update gate waits out a move of the control path only: the far-destination lookup
  moved (`default_route`, `netstate.rs:858`), the uplink beneath an exit moved, or an address was lost on the
  interface that either of them leaves by. Netstate keeps a second stamp for such a move, and `net_transition_recent`
  reads it. `busy::now` fills `Busy`'s move from it (`agents/roomlerd/src/busy.rs:130`), so every gate that reads
  `Busy` reads the narrower move: the periodic check and its cap, the outage recheck's hold (`updater.rs:3925`), a
  push, the replaced-binary watch, and the Mac helper, through `live_work` (`crates/localapi/src/lib.rs:1959`).
  Every other reader of netstate keeps today's Major. A lagged read of netstate counts as a control-path move, as
  `next_major` reads a lag as a Major (`netstate.rs:425-426`): a delta lost to the lag may have been one.
- **What it changes.** The end of a container's, a pod's or a WSL adapter's interface no longer holds an update. A
  corporate full-tunnel VPN that reroutes still does: it moves the lookup.
- **The route to the server.** Decision 16 adds the route toward the server's own address to the control path, built
  in P2b1b, so a split tunnel that routes that address holds an update too (F5c).
- **At the cap.** A move at the cap defers again and rechecks in 120 s, even with live work counted. Today
  `periodic_gate` picks the hour whenever work is counted (`updater.rs:3816-3820`), so P2b changes that choice too.
  Once the move's window has passed, the cap forces over the live work, with the warning (and the notice, from P3).
- **The backstop.** After 24 h of wedge, the push and the cap install at the first look whose last control-path
  move is older than 120 s. The install carries the warning, and P3's notice once P3 ships, and the report says it
  installed at the backstop. 24 h matches the replaced-binary watch's `CEILING`
  (`agents/roomlerd/src/replaced_binary.rs:48`).
- **The marker.** The marker's wedge (`update_in_flight`, `agents/roomlerd/src/updater.rs:449-451`) counts an
  install only. If FR-153's marker change lands first, P2b reads only an install's mark. If P2b lands first,
  FR-153's spec updates its readers.
- **The field cell** is F5b (Lab cells).

#### The per-user Linux daemon (D7)

Decision 14, ruled 2026-12-01, built in P2b2 after P2b (anchors at `dcbfe139e`, not at the spec's own pin).

Today a per-user Linux daemon forwards a push to its root helper's wake file (`forward_triggers_to`,
`agents/roomlerd/src/updater.rs:4239`). The helper installs with no gate, or drops the push inside its 300 s
cooldown (`updater.rs:4509-4515`). The install cuts nothing, since the running process keeps its image. The cut is
the replaced-binary watch's restart (`decide`, `agents/roomlerd/src/replaced_binary.rs:113-139`), which waits for
idle, never over a wedge, cuts at 24 h, and comes no sooner than 120 s after the swap (`SETTLE`,
`replaced_binary.rs:45`). The watch runs only under a supervisor that relaunches the daemon
(`replaced_binary.rs:206-212`).

After P2b2 the push's deadline bounds the watch, which cuts at the deadline and never over a wedge:

1. The per-user daemon keeps the pending push in-process, since the push arrives on its own socket. The watch reads
   it: before the deadline it restarts only when idle, and at the deadline it cuts.
2. The root helper waits out its cooldown instead of returning, so a push in the 5 minutes after an install is no
   longer lost while the dashboard reads `delivered`. That check runs before the helper splits by OS
   (`agents/roomlerd/src/updater.rs:4517-4545`), so the Mac's helper meets it too, and again in its cycle
   (`updater.rs:4650-4656`): the Mac's wait is P2c's.
3. A daemon with no supervisor has no watch, so it reports "installed; it restarts when it is next started", never
   "waiting".
4. The watch's bound and the deadline run on P1's host clock. The watch reads `Instant` today
   (`agents/roomlerd/src/replaced_binary.rs:113`), which stops during a suspend on Linux.
5. The per-user daemon advertises `update-wait` only from P2b2.

On this path a push gets more eager. Today it waits for idle for up to 24 h; under D7 it cuts at the deadline, 15
minutes by default, as on every path, and the dashboard and the docs say so. Even "now" restarts no sooner than
`SETTLE` after the swap. The path has its own install, its own watch and its own cells.

### The notice (P3)

- **When.** A restart that cuts live work is decided at least 60 s ahead, and the notice goes out then: at the push's
  deadline, at the periodic cap, at the replaced-binary watch's ceiling (`replaced_binary.rs:132-133`) and at the Mac
  helper's force. The package is downloaded and verified before the notice starts, so the restart follows the
  countdown and not a download's length later. If the work ends during the notice, the install runs at once. If a
  wedge appears, the notice is withdrawn and the path waits, as `rc:idle` withdraws with `ends_in_ms: null`. A restart
  that cuts nothing sends no notice.
- **The viewer.** `rc:update-notice {ends_in_ms, version}` on the session's control channel, in `rc:idle`'s shape
  (`agents/roomlerd/src/session_idle.rs:377-383`, sent at `:461-467`, parsed at `useRemoteControl.ts:1781-1788`). The
  viewer counts down: the device installs the version in 60 s, and the session reconnects by itself. An older viewer
  drops an unknown message.
- **The host.** The same countdown on the surfaces that show the session there (FR-27): the daemon's badge on Windows
  (`agents/roomlerd/src/indicator/mod.rs:167-180`), the companion's banner elsewhere. A host with no surface shows
  nothing, and the viewer and SSH still get theirs.
- **SSH.** One line on the stderr of each session channel (`Handle::extended_data`, russh
  `src/server/session.rs:135`), as `shutdown`'s broadcast does, and at the cut a disconnect by application whose text
  names the update (`Handle::disconnect`, `:456`). That needs a registry of the connections' handles beside P1's
  stamps. On Windows the SYSTEM service holds them, so the worker sends the notice to the service as a frame on the
  carry.
- **The Mac.** The helper asks each half to send it, through a new LocalAPI verb: the root half over the root socket,
  the person's half through FR-147's child (D8).
- **The end.** At the cut the device ends each session itself before it exits, with
  `Terminate {reason: AgentHangup, limit: "update"}` (`ClientMsg::Terminate`, `signaling.rs:1274-1289`). The hub
  takes `update` from the agent only, as it takes `idle` and `no_common_codec` (`device_end_limit`, `hub.rs:691-701`),
  and records it in `SessionEnded.limit` (`models.rs:6929-6937`), a field, so a pod on an older build still reads the
  row. The viewer gets `rc:terminate {reason, limit: "update"}` (`signaling.rs:2642-2658`), and the dashboards show
  "ended for an update". An end of its own also keeps FR-138's hold out of it: the hub would hold the session for a
  claim the new process cannot make.
- **The order of the roll.** A viewer that predates P3 does not redial an `agent_hangup`
  (`useRemoteControl.ts:351-354`). So the device ends sessions this way only once the server it last spoke to has
  announced it, in FR-138's pattern: a frame sent only to a device that advertises the verb
  (`rc:agent.resume_window`, `hub/resume.rs:346-362`). The server announces it only from the build that serves the
  viewer's rule, under which `limit: "update"` is retryable. Until then, and with the switch off, the device ends as
  today. A tab loaded before that build still reads the end as the device's own hang-up and stops there; that is
  bounded to tabs left open across that one promote.
- **Not covered.** A tunnel flow and a Fleet RPC run have no channel for a notice. They are cut on the same schedule,
  and the warning line counts them.

### The rejoin (P4)

- **The viewer.** On an `update` end the stage stays up as a pause, and the viewer redials through its ladder
  (`scheduleReconnect`, `useRemoteControl.ts:9777`; `RC_RECONNECT_LADDER_MS`, `:184`) with `continues`, the ended
  session's id, on its `rc:session.request`. It sits beside `replaces` (`signaling.rs:1215-1227`), which ends a held
  session; `continues` names one that has already ended. The restart took about 5 s on Windows and 9 s on Linux in
  #3429's reads, so the ladder's first steps fall inside it, and `agent_offline` is retried.
- **A new session, linked (D9).** The same session id cannot survive the restart: FR-138 keeps a row only while the
  device keeps its peer (`docs/remote-control.md` §11.16, `:4552`), and the process that held it is gone. The rejoin
  is a new session that names the one it continues. The audit links the two, and the org's maximum length (FR-101 P4b)
  counts from the first one's start.
- **Consent (D3).** The server admits `continues` only for a session that ended with `limit: "update"`, on the same
  device, for the same controller, within D3's window, and passes it to the device on `rc:request`. Where the device
  asks (`prompt`, and the host's half of `prompt_then_email`, `docs/remote-control.md:2698`), it skips the prompt only
  when its own record holds that session. The record lists the sessions the device ended for an update: written before
  it exits (0600, beside the `update-attempt` marker, `updater.rs:230-231`), read once at start, and expired after the
  window. The device never skips a prompt on the server's word alone. Where the server resolves consent (`email`,
  `push`), the server's check is the gate. The host's surface says the session reconnected after the update.

### The flow

```mermaid
flowchart TD
    C["a cycle: the timer, an outage recheck, a push's look,<br/>the Mac helper, the replaced-binary watch"] --> B["busy: proven-live work, and the wedges"]
    B --> W{"a wedge?<br/>a move of the control path in the last 10 min,<br/>an install in flight"}
    W -->|yes| WAIT["wait, look again at the path's recheck,<br/>and report it, up to D6's backstop at a day"]
    W -->|no| L{"proven-live work?"}
    L -->|no| I["download, verify, install"]
    L -->|yes| S{"the path's budget spent?<br/>7 defers, the push's deadline, the 24 h ceiling"}
    S -->|no| D["defer: 1 h, or 60 s for a push,<br/>and report it"]
    S -->|yes| N["download and verify,<br/>then the notice: 60 s"]
    N --> E{"during the 60 s"}
    E -->|the work ended| I
    E -->|a wedge| WAIT
    E -->|it passed| X["the update end, then the install"]
```

```mermaid
sequenceDiagram
    autonumber
    participant A as admin
    participant S as server
    participant D as device
    participant V as viewer
    participant C as SSH client
    A->>S: push, deadline_secs 900
    S->>D: rc:agent.update with deadline_secs 900, push_id p
    S-->>A: each target: delivered, waits, push_id p
    Note over A: the row reads sent, no answer yet, until a word names p
    D->>D: probe the feed: version v
    loop every 60 s, while live work and before the deadline
        D->>D: gate_now
        D->>S: the next beat's caps, update_wait: p, what it waits for, until when, v
    end
    Note over D: the deadline, a session still live
    D->>D: download and verify v
    D->>V: rc:update-notice, ends_in_ms 60000, v
    D->>C: stderr: the device installs v in 60 s
    Note over D: 60 s later, or at once if the work ends
    D->>S: rc:terminate, agent_hangup, limit update
    S->>V: rc:terminate, agent_hangup, limit update
    D->>C: a disconnect by application, naming the update
    D->>D: install, and v starts
    V->>S: rc:session.request, continues the ended session
    S->>D: rc:request with continues
    D-->>V: a linked session, with no prompt inside D3's window
```

### Wire compatibility

| Change | From → to | An older reader | Gate |
|---|---|---|---|
| `deadline_secs` and `push_id` on `rc:agent.update` | server → device | ignores both and installs at once (`signaling.rs:2336-2338`) | none needed: the result's `waits` is true only for `update-wait`. A newer device behind an older server reads no number as 900 s (Decision 12) |
| the verbs `update-wait`, `update-notice` | device → server, in the hello | ignored (`models.rs:1384-1393`) | none needed |
| the report, a word `update_wait` on the caps | device → server, in the hello and the beat | its serde drops an unknown caps field, so its dashboard shows `delivered` alone | none needed: no new tag (Decision 15) |
| `deadline_secs` on both push routes, `waits` and `push_id` on the result | dashboard → server | none: the dashboard ships with its server | — |
| `rc:update-notice` | device → viewer, on the control channel | dropped | none needed |
| the update end, `limit: "update"` | device → server → viewer | a viewer that predates P3 does not redial `agent_hangup` | sent only after the server announces it |
| `continues` | viewer → server → device | an older server or device decides it as a new request | none needed: a prompt is the safe answer |
| `tunnel_flows` and the push's deadline in `LiveWorkInfo` | daemon → the Mac's helper, over the LocalAPI | `#[serde(default)]`: no flows, and today's push | none needed |

### Kill switches

| Phase | Switch | Off means |
|---|---|---|
| P1 | `ROOMLERD_LIVE_WORK_PROOF=0` | no keepalives (both configs as today), every open SSH connection counts, and no tunnel flow counts |
| P2a | on the server, `rc.update_wait` (`ROOMLER__RC__UPDATE_WAIT`) | every push goes out with `deadline_secs: 0`, and the dashboard offers no deadline. A device that waits then installs at once over cuttable work, and still waits out a wedge |
| P2b1 | `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` | the update gate waits out any material Major again, as before D6, so a container's, a pod's or a WSL adapter's interface ending holds an update too. netstate's Major and its other subscribers are the same either way |
| P2b1b | `ROOMLERD_UPDATE_SERVER_ROUTE=0`, handed on with P2b1's | netstate keeps no control connection's address and looks up no route toward the server, so the control path is P2b1's: a split tunnel that routes the server's own address holds no update. `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` still waits out any material Major, whatever this switch says |
| P2b | `ROOMLERD_UPDATE_DEADLINE=0` | on Windows and a Linux system install: a push installs at once, and the cap forces over a move, both as today, and the device advertises no `update-wait`, so the server reads `waits: false` |
| P2b2 | `ROOMLERD_UPDATE_DEADLINE=0`, on the per-user daemon | the push wakes the root helper, and the watch restarts at idle or cuts at its 24 h ceiling, as today; no `update-wait` |
| P2c | the same switch, read by the daemon and carried to the Mac's helper in `LiveWorkInfo` | the helper's rules as today; no `update-wait` on the Mac |
| P3 | `ROOMLERD_UPDATE_NOTICE=0`; on the server, `rc.update_end` (`ROOMLER__RC__UPDATE_END`) | on the device: no notice and no update end, so the restart cuts as today. On the server: no announcement, so devices end their sessions as today |
| P4 | `ROOMLERD_UPDATE_REJOIN=0`; on the server, `rc.update_rejoin` (`ROOMLER__RC__UPDATE_REJOIN`) | `continues` is ignored, so the rejoin is P3's redial, decided as a new request |
| P5 | none | — |

The device's switches read through `tunnel_core::env::flag` (`crates/tunnel-core/src/env.rs:272`, with the prefixes
`ROOMLERD_` and `ROOMLER_NODE_`, `:197`); the server's are fields of `RcSettings` (`crates/config/src/settings.rs:967`).

On Windows each process reads its own environment, and the service hands each of these device switches to a worker
it starts as the person (P1c). The list is `tunnel_core::env::LIVE_WORK_SWITCHES`, which P2–P4 extend, and
`worker_switches` hands each one on with the value the service's own `flag` reads, through `node_env`. So
`roomlerd set-service-env-var`, with `roomlerd restart-service` after it, sets one for both. A machine-wide value
reaches the service and a SystemContext worker only after a reboot. The person's worker reads one at its next start
where the service reads none, since a value the service reads is the one handed on. A start that hands the switches
on and fails is followed by today's start, with a WARN that says so (`start_handing_on`).

On a Mac whose root daemon supervises the person's worker (`macos_supervise_gui_worker`: every one-row Mac, and a
supervised two-row Mac, whose package removes the person's LaunchAgent), the worker starts through `sudo`, whose
`env_reset` drops the root's environment. The root hands it the same list the same way (P1d): `worker_env_args` adds
the `worker_switches` of the root's own reads after the session knobs it forwards. So the root's plist is enough
there. The default two-row Mac, whose person's half is that LaunchAgent, still sets each switch in each half's own
plist.

### Security

| A local user or a party tries to | They get |
|---|---|
| hold updates off with fake live work: a busy forward, an SSH connection kept answering | at most the path's budget, as today: seven defers then the force, or the push's deadline |
| hold updates off by moving the network every few minutes | a wait while the control path keeps moving, since a wedge is never forced. After a day of it, D6's backstop installs at the first look whose last control-path move is older than 120 s (Decision 13). A move off the control path holds nothing. The device's report names the wait, and the dashboard shows the device waiting |
| hurry an update past someone's work | nothing new: only an admin's push sets a deadline, and the device clamps it |
| write another device's report | nothing: the report is a word on the device's own caps, which only that device's own socket sends (Decision 15) |
| claim an update end for a session | nothing: the hub takes `update` from the agent only (`hub.rs:691-701`) |
| skip consent with `continues` | nothing where the device asks: it skips a prompt only for a session its own record holds, for the same controller, inside D3's window |

## Tests

Each phase lands its cells seam first, as FR-151's P1 did. A first commit adds the types and the functions with
today's behaviour: every open SSH connection counts, `tunnel_flows` is 0, a push takes the forced arm, no notice, no
update end, and `continues` ignored. Every behaviour cell is shown RED there, and the behaviour commits turn them
GREEN. The wire pins arrive with the types, and each kill-switch cell is green on the seam by design. So is each
guard, a cell that pins today's behaviour where a phase must keep it: W1, W10 and W6's first half pass on master by
design, so the RED rule is not theirs.

| # | Cell | Asserts |
|---|---|---|
| S1 | `ssh::a_client_that_stops_answering_stops_counting` | a test client over a duplex stream goes silent: counted until 90 s after its last packet, then not; still open at 120 s, since keepalives never close it, and ended by the 600 s timeout (paused clock) |
| S2 | `ssh::an_idle_client_that_answers_keeps_counting` | a client that answers keepalives and sends nothing else: counted for 11 min, and still open (D5) |
| S3 | `ssh::both_configs_keep_alive_and_never_close_on_it` | the worker's config and the service's: interval 30 s, maximum 0, inactivity 600 s |
| S4 | `ssh_service::the_carry_stamps_the_clients_bytes` (Windows) | bytes from the client stamp the carry's entry, and bytes from the service alone do not |
| T1 | tunnel-core `forward::a_flow_that_moved_bytes_in_the_window_counts` | a stamp 30 s old counts and one 91 s old does not; a finished or an aborted runner leaves the list |
| T2 | tunnel-core `forward::every_runner_joins_the_list` | each of the four runners, on the exit side and as the daemon's own forward |
| T3 | tunnel-core `netstack_socks::the_socks_front_counts_its_connections` | a CONNECT that moves bytes is listed for its life |
| B1 | `busy::tunnel_flows_are_cut_work` | `cuttable_count` includes them and `Display` names them; with the switch off, none count |
| U1 | `updater::an_outage_recheck_beside_a_move_with_a_silent_connection_never_holds` | #4407's input with the connection unheard for 90 s: `Gated { DeferOnce, 120 s }`, not `Held` |
| H1 | `helper_gate::a_tunnel_flow_in_either_half_defers` | either half's flow defers, and a person's ask never cuts the root half's |
| L1 | `crates/localapi`: `live_work_without_tunnel_flows_reads_none` | an older answer parses with 0, and the new fields round-trip |
| S5 | `ssh::a_connection_leaves_the_registry_however_it_ends` | a connection leaves the registry when its client closes it, and when its task is aborted |
| C1 | tunnel-core `liveness::the_host_clock_keeps_real_time_and_counts_the_hosts_sleep` | the host clock keeps real time in milliseconds and never runs back; on Linux it reads no less than `CLOCK_MONOTONIC`, on macOS no less than `CLOCK_UPTIME_RAW` less 1 % (macOS's `CLOCK_MONOTONIC` follows the clock's frequency adjustments, which the RAW clocks do not): it is the clock that counts the host's sleep (P1 design, "The clock"). It runs on Linux in the agent lane, and on macOS in the macOS lane's route-monitor step |
| C2 | tunnel-core `liveness::a_stamp_on_a_test_clock_ages_with_the_paused_runtime` | the clock's seam: a stamp on a test's clock ages only as a paused runtime moves, which S1, S2, T1 and U1 run on |
| P1c-1 | tunnel-core `env::a_switch_the_service_reads_off_is_handed_on_off` (off Windows) | a switch the service reads off, under any off word, is handed on as `ROOMLERD_LIVE_WORK_PROOF=0` |
| P1c-2 | tunnel-core `env::a_service_that_sets_no_switch_hands_on_nothing` (off Windows) | a service that reads none hands on nothing, so its worker starts as before, and no other knob is handed on |
| P1c-3 | tunnel-core `env::prefers_roomlerd_then_falls_back_to_node_then_none`, `node_env`'s own (off Windows) | a switch set only under `ROOMLER_NODE_` is read, and where both spellings are set the current one wins, so what the service hands on is what it acts on. Phase A's P1c-3 and P1c-3b asserted it of the hand-on's own walk of the prefixes. Since the hand-on reads through `node_env` (phase B), they are `node_env`'s cells, and so is P1c-2b, a retired spelling read nowhere (`roomlerd_prefix_wins_and_the_retired_spelling_is_ignored_but_reported`) |
| P1c-4 | tunnel-core `env::any_value_but_an_off_word_is_handed_on_as_on` (off Windows) | any other value, an empty one too, is handed on as `1` |
| P1c-5 | `win_service::supervisor::the_services_live_work_switch_replaces_the_persons_own` (Windows CI) | the switch handed on replaces the person's own of that name however it is cased, so the worker's block holds one entry of it: the service's |
| P1c-6 | tunnel-core `env::a_worker_handed_the_switches_is_started_once_with_them` (off Windows) | a start that hands the switches on gives its worker, and the plain start is never tried |
| P1c-7 | tunnel-core `env::a_worker_the_switches_cannot_be_handed_to_is_started_as_before` (off Windows) | a start that hands them on and fails is followed by the plain start in the same attempt, after one WARN that names the error, the switch, what it costs and the way out |
| P1c-8 | tunnel-core `env::when_both_starts_fail_the_error_is_the_plain_starts` (off Windows) | the attempt's error is the plain start's, the one the supervisor backed off on before P1c |
| P1c-9 | tunnel-core `env::with_nothing_to_hand_on_the_worker_is_started_as_before` (off Windows) | with nothing to hand on, the plain start alone |
| P1c-10 | tunnel-core `env::the_switches_handed_on_include_p1s` (off Windows) | the switches handed on name P1's by its constant, `liveness::SWITCH` |
| P1c-11 | `win_service::supervisor::crash_sweep::every_worker_start_asks_for_the_sweep_first` (Windows CI) | both of the person's spawn calls follow the crash sweep, and every place each spawn call is written is checked, not only its first |
| P1d-1 | `macos_supervisor::the_roots_live_work_switch_read_off_reaches_the_worker_off` (Linux, macOS and Windows CI) | a Mac's root that reads the switch as any off word hands the worker it supervises `ROOMLERD_LIVE_WORK_PROOF=0` among its `env` arguments |
| P1d-2 | `macos_supervisor::any_other_value_of_the_roots_switch_reaches_the_worker_on` (Linux, macOS and Windows CI) | any other value, an empty one too, is handed on as `1` |
| P1d-3 | `macos_supervisor::with_no_switch_read_the_worker_is_handed_the_forwarded_knobs_alone` (Linux, macOS and Windows CI) | a root that reads no switch, every host today, hands its worker exactly the forwarded session knobs it reads, in `WORKER_ENV_FORWARD`'s order, as before |
| P1d-4 | `macos_supervisor::every_live_work_switch_the_root_reads_reaches_the_worker_once` (Linux, macOS and Windows CI) | each switch of `LIVE_WORK_SWITCHES` the root reads gives exactly one entry, after the forwarded knobs, so a switch P2–P4 add reaches the worker with no change to the cell |
| P1d-5 | `macos_supervisor::no_live_work_switch_is_also_a_forwarded_knob` (Linux, macOS and Windows CI) | no suffix is on both `LIVE_WORK_SWITCHES` and `WORKER_ENV_FORWARD`, so no switch is handed on twice |
| W1 | `updater::a_push_with_nothing_live_installs_at_once` | `Busy::IDLE`: install, no notice. A guard: it passes on master by design |
| W2 | `updater::a_push_waits_for_live_work_and_installs_when_it_ends` | a session: wait, a look in 60 s; the next look idle: install |
| W3 | `updater::a_push_at_its_deadline_installs_with_the_warning` | a session at the deadline: the install, with the warning, and no notice before P3 (N1 puts the notice first) |
| W4 | `updater::every_push_waits_out_a_wedge_now_included` | `deadline_secs` 0 beside a move, and a passed deadline beside an install in flight: wait |
| W5 | `updater::a_later_push_replaces_the_pending_one` | its deadline and its pin |
| W6 | `updater::a_push_leaves_the_periodic_budget_alone` | a push's looks leave `consecutive_defers` as it was (a guard: this half passes on master by design); the cap installs first when it comes first |
| W7 | `updater::the_cap_never_forces_over_a_wedge` | `decide_defer(0, true, 7)` defers; the cells at `updater.rs:8094-8118` change to say so. At the cap a move rechecks in 120 s, with live work counted too |
| W8 | `updater::a_push_in_the_cooldown_waits_it_out` | a marker 3 min old: wait, then the push runs |
| W9 | `helper_gate::a_recorded_push_is_a_deadline` | a root ask 5 s old with 900 s and a person's session: an uncounted defer and a look in 60 s; at 900 s: forced, with the warning; beside the root half's move: a defer |
| W10 | `helper_gate::an_ask_with_no_deadline_is_todays` | an older daemon's ask, and the person's click: forced, as today. A guard: it passes on master by design |
| W11 | fleet `agent::a_push_carries_its_deadline_and_says_who_waits` | the default 900, `0`, the clamp; `waits` true only for `update-wait`; each push's own `push_id`, on the frame and on its target's result |
| W12 | fleet `socket::the_update_wait_word_reaches_the_row_from_the_caps` | a hello's and a beat's caps carry the word to the row, and the next caps replace it, as `last_install`'s do |
| W13 | `remote_control`: `update_now_round_trips_its_deadline` | and its `push_id`; today's shape still parses it |
| W14 | UI: the bulk result lists each target's wait | `AgentsSection`; a row reads "sent, no answer yet" until a word names its push |
| W15 | `updater::a_push_reads_the_gate_again_after_its_download` | a session that starts during the download is waited for |
| W16 | `updater::update_wait_is_advertised_only_where_the_daemon_installs_itself` | the verb follows the loop. In P2b it is said where this daemon's own loop installs in-process: Windows, a Linux system daemon, and a per-user Linux daemon that installs itself. It is not said under the helper (a Mac, a per-user Linux daemon under its helper), nor where the daemon waits for a helper, nor with the switch or auto-update off. P2b2 and P2c each change their own path to yes |
| W17 | `signaling::the_update_wait_word_rides_every_announcement` | the word is stamped at every announcement, as `update_mode` and `last_install` are, and only on the primary enrollment's caps |
| W18 | `updater::a_push_deadline_runs_on_the_host_clock` | a host that slept past its deadline reads it as passed (C1's clock) |
| W19 | `updater::a_push_the_device_drops_is_reported` | auto-update off: the word answers the push as dropped. A secondary org's socket: dropped and logged as today, and that row carries no word, since only the primary's does; its `update_mode` already has the server refuse the push (Decision 15) |
| W20 | `helper_gate::a_waiting_helper_is_woken_again_while_a_push_waits` | a push that waits past the time the helper stays awake: the daemon wakes it again, by changing its wake file in place, as #4372's fix reads a wake |
| W21 | `helper_gate::a_push_in_the_helpers_cooldown_waits_it_out` | a push inside the helper's install cooldown is waited out, not dropped |
| W22 | tunnel-core `netstate::a_move_of_the_route_to_the_server_is_a_control_path_move_and_no_major` | the route toward the server's address alone moves: a split tunnel takes it, another gateway on the same interface, a lookup that newly fails, one that newly answers. Each is a move of the control path, immaterial and no Major, and a lagged reader's rule reads it as a control-path move and not as a Major |
| W23 | tunnel-core `netstate::a_server_address_in_one_snapshot_only_is_a_baseline_and_no_move` | an address new to netstate, and one no longer kept, give no delta. A guard: green on the seam by design |
| W24 | tunnel-core `netstate::an_address_lost_on_the_server_routes_interface_is_a_control_path_move` | an address lost on the interface the route to the server leaves by: a Major, as ever, and a move of the control path |
| W25 | tunnel-core `netstate::the_route_to_the_server_changes_no_other_verdict` | a container's end, a far lookup's move, a new address and a LAN capture's onset, each with the route to the server moving and not: the severity, `material`, the far lookup's move, the address counts and the exit's own capture are what the same change gives without a server address. A guard |
| W26 | tunnel-core `netstate::the_server_route_switch_off_looks_up_no_route` | `ROOMLERD_UPDATE_SERVER_ROUTE=0`: no lookup at all, and a split tunnel that takes the server's address moves nothing; on, one lookup per address. The switch's cell, green on the seam by design |
| W27 | tunnel-core `netstate::the_control_peers_keep_each_servers_last_address_once_up_to_the_cap` | a server's next address replaces its own and no other's; each address once; a loopback address never; an IPv4-mapped address kept as IPv4; past 8 servers the oldest goes. The seam's plumbing |
| W28 | tunnel-core `netstate::a_baseline_never_replaces_a_route_already_held` | a new address takes its baseline, and a route held stays as it was sampled. The seam's plumbing |
| W29 | tunnel-core `netstate::a_new_control_address_takes_a_baseline_and_its_routes_move_is_stamped` | the monitor: a connect's new address is looked up as a baseline and nothing is published; a split tunnel then takes the server's address: a move of the control path, stamped, no Major; the snapshot published holds the new lookup; one INFO line, `netstate: the route to the server moved`, and no `network changed` line |
| W30 | tunnel-core `netstate::the_flap_cooldown_does_not_hide_a_server_route_move_behind_a_containers_major` | the monitor: a container's veth ends (a Major, stamped, and not the control path); a second later a split tunnel takes the server's address: no Major, and the control path stamped, undamped |
| W31 | tunnel-core `env::the_switches_handed_on_include_the_server_routes` | `LIVE_WORK_SWITCHES` names the switch by its constant |
| W32 | tunnel-core `env::the_server_route_switch_is_handed_on_as_the_service_reads_it` | `0`, `false`, `Off` and ` no ` hand on `0`; `1` and an empty value hand on `1` |
| W33 | tunnel-core `env::a_worker_the_server_route_switch_cannot_be_handed_to_is_warned_about` | a start that cannot hand it on is followed by the plain start, and one WARN names the switch, its value and what the worker then counts |
| W34 | `win_service::supervisor::the_services_server_route_switch_replaces_the_persons_own` (Windows CI) | the service's `0` replaces the person's own `=1` in the worker's environment block |
| W35 | `ws_connect::a_control_sockets_address_is_its_tcp_peer_on_both_paths` | against a loopback front, the address netstate is handed is the TCP peer, under the server's `host:port`, on the address literal's path and on the address cache's. The seam's plumbing |
| W36 | `updater::the_gate_holds_for_a_move_of_the_route_to_the_server` | the gate holds for a move of the control path that is no Major, and with `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` it does not. A guard: P2b1 made the gate read the control path's stamp, and W22–W30 say what stamps it |
| W37 | `updater::a_day_of_wedge_meets_the_backstop` | D6's backstop: after a day of wedge, at the first look whose control path has been still for 120 s, the push and the cap install over it, with the warning. A minute short of the day, or a move in the last 120 s, still waits, and a look that reads no wedge starts the day again |
| K2a | fleet: `rc.update_wait` off | every push goes out with `deadline_secs: 0`, and the dashboard offers no deadline. Green on the seam by design |
| K2b | `updater::the_deadline_switch_off_keeps_todays_push_and_cap`: `ROOMLERD_UPDATE_DEADLINE=0` | a push takes today's forced arm, and inside the cooldown it is dropped as today; the cap forces over a move, an install in flight is no input to the periodic gate, and the device advertises no `update-wait`. Green on the seam by design |
| K2c | `helper_gate`: the switch carried in `LiveWorkInfo` | a daemon that reads it off gives the helper today's rule, and so does an older daemon's answer |
| L2 | `crates/localapi`: `LiveWorkInfo` with the push's deadline | an older answer parses with no deadline, and the new field round-trips; FR-147's child reply carries it, bounded as its other fields are |
| N1 | `updater::every_cut_is_noticed_60_s_ahead` | the push's deadline, the cap and the replaced-binary ceiling: the notice, then the cut; a restart that cuts nothing: no notice |
| N2 | `updater::work_that_ends_in_the_notice_installs_at_once` | the next look idle: install before the 60 s |
| N3 | `updater::a_wedge_in_the_notice_withdraws_it` | `ends_in_ms: null`, then the wait |
| N4 | `session_idle`'s shape: `the_update_notice_is_rc_idles_with_a_version` | the JSON |
| N5 | `ssh::the_notice_reaches_stderr_and_the_disconnect_names_the_update` | a test client reads the line as extended data 1, then a disconnect by application |
| N6 | fleet `hub::an_update_end_is_the_agents_word_only` | `device_end_limit(Agent, AgentHangup, "update")` names it; a controller's claim, or another reason, names nothing |
| N7 | fleet `hub::the_update_end_is_announced_only_to_a_device_that_advertises_it` | as `announce_resume_window` |
| N8 | UI: `rc:update-notice` parses, and `isRetryableTerminateReason('agent_hangup', 'update')` is true | `useRemoteControl`'s unit tests |
| R1 | UI: an update end keeps the stage and redials with `continues` | the pause |
| R2 | fleet: `continues` admitted only for an `update` end on the same device, for the same controller, inside the window | each other case is a new request |
| R3 | `roomlerd`: the record of the sessions ended for an update | 0600, read once, expired; a prompt skipped only for a recorded session and controller |
| R4 | fleet: the continued session's maximum length runs from the first one's start | |

The lanes: `cargo test -p roomlerd --lib` in rust-agent (`.github/workflows/ci.yml:673`, with `ssh-server`, `:731`),
in windows-agent-sessions (`:2135-2139`, where S4 runs) and in macos-overlay-check (`:1661`, whose filter has
`helper_gate::`); tunnel-core with `--features overlay-l3,overlay-netstack` (`:733-742`); `roomler-ai-remote-control`
and `roomler-localapi` (`:568-578`); the fleet module (`:542-543`); the UI's unit tests (`:3002-3003`). The server's
routes, the report and the announcement also get integration cells in `crates/tests`.

### Lab cells

On lab guests only (vmtest guests, never a device someone is using), each with the candidate and a newer release on
its feed. Each cell is read first on the release before its phase, where it shows its RED, and then on the candidate.
The periodic check runs at a 1-hour interval, as #3429's AC7 read set it.

| # | Phase | Steps | RED, on the release before the phase | GREEN, on the candidate |
|---|---|---|---|---|
| F1 | P1 | #4407's cell, on a Linux system install and on a Windows guest: `top` over SSH from a second guest on a direct mesh path; the control socket cut for 61 min or more (nftables on the server's address); the guest's network card replaced 4 min before the lift | `auto-updater: deferring once, uncounted — … consecutive_defers=0 next_check_secs=600 cycle=outage_recheck`: #4457's hold, taken for the dead connection | the recheck reads the move alone (`busy=the network moved in the last 10 min … next_check_secs=120`), no hold, and the install at the first look after the move's window |
| F1b | P1 | F1's control: an SSH session opened after the lift and kept live | — | `busy=1 SSH connection(s) … next_check_secs=3600`, and nothing installs over it |
| F2 | P1 | #4469's cell, on a lab Mac: a live SSH session to the root half over the mesh; the control socket cut for 61 min or more; the network moved before the lift; no defer chain pending | the helper defers by the hour and counts it: `busy=1 SSH connection(s), the network moved in the last 10 min … consecutive_defers=1 next_check_secs=3600 cycle=due` | the defer for the move alone, `next_check_secs=120`, then the install after the window; with F1b's live session, the hour |
| F3 | P1 | a forward through the guest that carries a TCP connection moving bytes every few seconds, at a periodic check | the install, no defer line, and the forwarded connection cut | `busy=1 tunnel flow(s) … next_check_secs=3600`, and the connection holds. The same forward idle for 2 min: the install |
| F4 | P2b | a bulk push to two guests, one with a remote-control session open | both install at once. The busy one logs `forced update proceeding despite: 1 remote-control session(s)` and its session is cut; the result shows only `delivered` | the idle guest installs at once. The busy one's row reads waiting, for 1 remote-control session, until the deadline, and it installs within a minute of the session's end |
| F5 | P2b | a push with "now" right after a network move on the guest | the install at once, beside the move | the row reads waiting for the move, and the install comes after its window |
| F5b | P2b1 | D6's cell: a lab Linux guest with Docker, running a container that exits every 3 minutes; a push, then a periodic check | read first: whether the container interface's end logs a Major (`netstate: network changed` with `severity=Major`). If it does, the periodic check defers for it 120 s at a time, and installs only when the cap forces | on P2b1: the periodic check installs at its first look, with no defer for a move, and netstate logs the container interface's end with `control_path=false`. With P2b: a push and a periodic check both install, and the row never reads waiting for a move |
| F5c | P2b1b | Decision 16's cell: on a lab Linux guest, a host route for the server's address through a second interface that also reaches it, added, and later removed, with nothing else changed; a periodic check inside the next 10 minutes of each. It runs after the release that carries P2b1b | read first: netstate logs neither change at INFO, and the periodic check goes ahead at its first look | each change logs `netstate: the route to the server moved` with `control_path=true` and `server_route=true`, and the periodic check inside the next 10 minutes defers 2 min at a time for the move (`the network moved in the last 10 min`), until its window has passed |
| F4m | P2c | F4 on a lab Mac, read twice: with the session on the root half, then on the person's half | the helper installs at once over the session, and the session is cut | on each half, the row reads waiting, for that session, until the deadline, and the update installs within a minute of the session's end |
| F5m | P2c | F5 on a lab Mac, with a session open on each half | the install at once, beside the move | the row reads waiting for the move; after its window the update installs over both sessions, with the warning |
| F6 | P3 | F4 with the session held past a 5-minute deadline, beside an SSH session | no countdown; the session ends `agent_disconnect`; the SSH client is told nothing and waits on its carrier | the viewer counts down 60 s with the version; the session ends `agent_hangup` with `limit: update`, shown as an update; the SSH client prints the line, then `Received disconnect … 11:` with the reason |
| F7 | P4 | F6 on a device whose consent mode is `prompt` | the viewer comes back as a new session about 12 s later, and the host is asked again | the viewer pauses and rejoins by itself, linked, with no prompt inside D3's window, and the host's surface says it reconnected |

Each lab cell's RED is read before its phase asks for its merge, and the GREEN after publication; each box below is
ticked only with its log lines in the field log.

Until a release newer than the candidate is published, no newer real package can be offered: an artifact carries
its version inside its signed bytes (`agents/roomlerd/src/artifact_version.rs`, `verify_artifact_version`), so a package
relabelled as newer is refused. A cell's feed is therefore a lab feed on the guest's loopback
(`ROOMLERD_UPDATE_URL`) that offers a fake newer release whose package nothing serves. The gate's go-ahead reads as
that download refused, followed by the early recheck. A hold reads as the gate's defer line. Nothing installs. P1
changes what the gate counts, not the download or the install. The install of a real newer release over the
candidate is read when the next release is published, from the fleet's own rollout and on a lab guest kept on the
candidate, and is logged under the same box; a failure there reopens it.

## Phases

Ship order: P1 first, since it is #4469's fix and the input every other phase reads; then P2, in six pull requests
(P2a, P2b1, P2b1b, P2b, P2b2 and P2c), then P3, P4 and P5. Each phase ships behind its switch and is field-proven before
the next one starts. The rule is read per platform, as ruled on 2026-12-01: P2a and P2b start on P1's Windows and
Linux proof (AC2, AC4), and P2c waits for the Mac's F2 (AC3) and for #4372's last read. P2a changes no device's
behaviour until a device advertises the verb. The server's half of P2, P3 and P4 is served before the agent release
that uses it, and P3's announcement only from the build that carries the viewer's rule. No part of P2 rides agent
0.4.242: its first agent changes, P2a's compile-only lines, P2b1 and P2b1b, ride 0.4.243, the first release after it.

| Phase | What | Kill switch, or back-out | Status |
|---|---|---|---|
| P0 | this spec and its row in `docs/fr/README.md` | none | merged 2026-11-27 ([#4499](https://github.com/gjovanov/roomler-ai/pull/4499), `dc0f6d8c0`) |
| P1 | proven liveness: the keepalives and the read stamp, the connections' registry and its window; the flows' stamps, the process-wide list and the SOCKS front's counting copy; `Busy.tunnel_flows`, `LiveWorkInfo.tunnel_flows` and the helper's mapping; S1–S4, T1–T3, B1, U1, H1, L1 | `ROOMLERD_LIVE_WORK_PROOF=0` | merged 2026-11-28 ([#4523](https://github.com/gjovanov/roomler-ai/pull/4523), `05c2e6fdf`), field-verified on 0.4.241 on Windows and Linux (F1, F1b, F3); the Mac's F2 open |
| P1b | D4: #4457's hold retired or kept, once F1 is GREEN on Windows and Linux | none: the hold's code is unchanged | done 2026-11-30: the hold kept (Decision 11, [the ruling](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7268438050)); its code unchanged, its two comments brought up to date with P1 |
| P1c | the Windows service hands the live-work switch it reads to the worker it starts as the person, and starts it as before if that fails; P1c-1–P1c-11 | the old binary (no switch of its own) | merged 2026-11-29 ([#4588](https://github.com/gjovanov/roomler-ai/pull/4588), `edaf8a422`), field-verified on 0.4.241 (P1c's row) |
| P1d | a one-row Mac's supervised worker, and a supervised two-row Mac's, is handed the FR-156 switches its root reads, from the one list P1c added; P1d-1–P1d-5 | the old binary (the worker reads the default) | merged 2026-11-29 ([#4646](https://github.com/gjovanov/roomler-ai/pull/4646), `62b051635`), not yet field-verified (F2, on the Mac) |
| P2a | first, the server: `deadline_secs` and `push_id` on `rc:agent.update` and on both push routes, which resolve the deadline (900 s by default, 7 h at most, 0 with the switch off); `waits`, the target's `push_id` and its `deadline_secs` on the result; `features.update_wait` on `/api/capabilities`, which the page reads fail-closed; the verb `update-wait`; the dashboard's deadline, each device's report from its caps, and "sent, no answer yet"; the two agent edits it needs to compile, which change nothing; W11–W14, K2a. It is served on prod before any agent release that carries P2b is published | `rc.update_wait` | merged 2026-12-01 ([#4756](https://github.com/gjovanov/roomler-ai/pull/4756), `9c5f3af1c`); served on prod from the first promote after agent 0.4.242's push; its agent edits ride 0.4.243 |
| P2b1 | D6's move of the control path, in a pull request of its own, ahead of the rest of P2b: netstate's second stamp (the far lookup or the uplink beneath an exit moved, or an address was lost on an interface that either of them leaves by), not damped by the flap cooldown; the update gate reads it wherever `Busy` is read (Windows, a Linux system install, the per-user daemon's restart onto a replaced binary, and a Mac's helper through `live_work`); the switch, handed on with P1's; its cells; F5b | `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` | merged 2026-12-01 ([#4757](https://github.com/gjovanov/roomler-ai/pull/4757), `f4ff64f77`); rides 0.4.243; not yet field-verified (F5b) |
| P2b1b | Decision 16's route to the server, in a pull request of its own, ahead of P2b's arm: the address of each control socket (its TCP peer, the last one per server, at most 8 servers), a route lookup toward each at every netstate sample beside the far lookup, and a move of one (another interface or gateway, or a lookup that newly fails or newly answers) is a move of the control path and no Major; its switch, handed on with P2b1's; W22–W36; F5c | `ROOMLERD_UPDATE_SERVER_ROUTE=0` | merged 2026-12-02 ([#4775](https://github.com/gjovanov/roomler-ai/pull/4775), `de942c359`); rides 0.4.243, the first release after 0.4.242; not yet field-verified (F5c) |
| P2b | after P2a's merge, the daemon on Windows and on a Linux system install: the push's arm (one pending push, a look every 60 s, the gate read again after the download, the install at the deadline with the warning), the cooldown waited out, the wedge rule on every path and at the cap (a move rechecks in 120 s), D6's backstop at a day and the marker's install-only wedge (D6's move of the control path is P2b1, and Decision 16's route to the server P2b1b, above), the report's word on the caps, and the verb wherever the daemon's own loop installs in-process, a per-user Linux daemon's included; W1–W8, W15–W19, W37, K2b; F4 and F5. It merges after P2b1b, since it ends the cap's force over a move, and its release is published only once P2a is served on prod | `ROOMLERD_UPDATE_DEADLINE=0` | built, in review; rides the agent release after P2a is served on prod |
| P2b2 | after P2b, the per-user Linux daemon under its root helper (D7): the pending push kept in-process and read by the replaced-binary watch, the root helper's cooldown waited out, an unsupervised daemon's report, the watch's bound and the deadline on P1's host clock, and the verb from this pull request; its own cells | `ROOMLERD_UPDATE_DEADLINE=0` | — |
| P2c | once the Mac's F2 (AC3) and #4372's last read are done, the Mac helper's deadline rule: a recorded push is a deadline over both halves, never over the root half's move; the helper's cooldown waited out, and a waiting helper woken again; the deadline in `LiveWorkInfo` and in FR-147's child reply; the verb on the Mac; W9, W10, W20, W21, K2c, L2; F4m and F5m | the same switch, carried to the helper in `LiveWorkInfo` | — |
| P3 | the notice and the update end: the arm, the viewer's countdown and its retry rule, the host's surfaces, SSH's line and disconnect with the Windows carry's frame, the Mac's verb, the hub's `update` limit and its announcement; N1–N8 | `ROOMLERD_UPDATE_NOTICE=0`; `rc.update_end` | — |
| P4 | the rejoin: the viewer's pause and `continues`, the server's admission, the device's record and consent as D3 decides, the audit's link, the maximum length; R1–R4 | `ROOMLERD_UPDATE_REJOIN=0`; `rc.update_rejoin` | — |
| P5 | the docs (AC12) | none | — |

## Acceptance criteria

- [x] **AC1** (P1 unit cells, each RED on master first): S1, S2 and T1, with B1, H1 and U1, are RED on the seam and
  GREEN after it; P1c-1 and P1c-4 are RED on phase A's seam and P1c-7 and P1c-8 on phase B's (WSL), each GREEN
  after; and P1d-1, P1d-2 and P1d-4 are RED on P1d's seam (WSL) and GREEN after. An SSH connection whose client stops
  answering keepalives stops counting within the window; an idle SSH connection whose client answers keeps counting;
  a tunnel flow with bytes in the window counts, and an idle one does not. Each cell's RED and GREEN are recorded in
  its pull request's body: [#4523](https://github.com/gjovanov/roomler-ai/pull/4523) (RED on the seam `5a96eaea1`,
  GREEN on `095ae7501` and in CI on `ebe045ee6`), [#4588](https://github.com/gjovanov/roomler-ai/pull/4588) (RED on
  phase A's seam `35cedfd9b`, GREEN on `47422b404`; RED on phase B's seam `1dd773b18`, GREEN on `8b52964ec`) and
  [#4646](https://github.com/gjovanov/roomler-ai/pull/4646) (RED on the seam `bbf5687b8`, GREEN on `20fc0007e`).
- [x] **AC2** (P1 field, Windows and Linux): F1 and F1b. F1's RED, the hold taken, is read on the release before P1.
  On the candidate the update installs at the first look after the move's window, and #4457's hold is never taken;
  with a session that is still live, the update keeps waiting. Field-verified on 0.4.241:
  [the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705); the install over
  the candidate is read at the next release (Lab cells).
- [ ] **AC3** (P1 field, Mac): F2, #4469's cell, with the same two outcomes. #4469 closes with it.
- [x] **AC4** (P1 field, tunnels): F3. A forward that carries bytes holds the update, and an idle one does not.
  Field-verified on 0.4.241: [the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705);
  the install over the candidate is read at the next release (Lab cells).
- [x] **AC5** (#4457's hold): after AC2, D4 is decided and recorded here, and the hold is retired or kept by a pull
  request of its own. D4 ruled 2026-11-30: the hold is kept
  ([the ruling](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7268438050)), recorded as Decision
  11, and its two comments brought up to date with P1.
- [ ] **AC6** (P2 unit cells, each RED on master first): W1–W10 and W15–W21 cover the push's arm on the daemon and on
  the Mac helper. With nothing live it installs at once; with live work it waits, and installs when the work ends;
  when the deadline passes it installs, with the warning (AC9 holds the notice); a wedge is waited out, even by
  "now". "Each RED on master first" holds for the cells that change behaviour. The guards W1, W10 and W6's first
  half pin today's behaviour and pass on master by design. W22–W36 cover Decision 16's route to the server (P2b1b),
  each RED on its seam, except its guards, its switch's cell and its plumbing (W23, W25–W28, W35, W36), green there
  by design. W37 covers D6's backstop at a day (P2b), RED on its seam.
- [ ] **AC7** (P2 field): F4 and F5, F5b and F5c on Linux, and F4m and F5m on the Mac. In a bulk push to two lab
  guests, one with a session open, the idle guest installs at once, the other waits and the admin sees it waiting,
  for each target, and it installs when its session ends. A push with "now" waits out a network move. On a Linux
  guest whose containers come and go, a push and a periodic check both install, and the row never reads waiting for
  a move (F5b). A host route for the server's own address through another interface, added and then removed, is
  each time a move that an update waits out (F5c). On a lab Mac the same holds with a session on the root half and
  with one on the person's (F4m, F5m).
- [ ] **AC8** (P3 field): F6. With a session open past the deadline, the viewer shows the countdown, the session ends
  as an update and is recorded and shown so, and an SSH client prints the notice, then the reason.
- [ ] **AC9** (P3 unit cells, each RED on master first): N1–N8, with the notice on every path that cuts, the
  replaced-binary ceiling included.
- [ ] **AC10** (P4 field): F7. The viewer rejoins by itself after the update, with consent as D3 decides.
- [ ] **AC11** (P4 unit cells, each RED on master first): R1–R4.
- [ ] **AC12** Docs: what shipped is described in the house style, with diagrams and `file:line` anchors: the update
  section of `docs/installation.md` ("An update waits for live work", `:3859`, and FR-151's helper notes, `:3984`),
  the viewer's countdown, the update end and the rejoin in `docs/remote-control.md`, the SSH lifetime and the notice
  in `docs/roomler-ssh.md` (`:381`, `:658-660`), the counted flows in `docs/tunnels.md`, FR-96 P2b's watch in
  `docs/linux-self-update.md` (`:412`), and the `docs/README.md` rows of those docs.

## Decisions

The operator's rulings of 2026-11-27, which bind this spec:

1. **One busy model, proven live.** Every restart the daemon makes reads it, it counts only work it can prove is
   live, and the restart paths differ only in their budgets (#3429).
2. **An admin's push is a deadline, not a trigger**: 15 minutes by default, and "now" is 0. A device with nothing live
   installs at once; one with live work rechecks every minute (#3429, answer 1). D2 set the longest deadline at 7 h on
   2026-12-01 (Decision 12).
3. **Every path waits out a state a restart could wedge, a push with "now" included** (#3429, answer 1). This refines
   the issue, whose design calls the periodic check "unchanged": at the cap the periodic check and the Mac helper force
   over a move today (`updater.rs:185-193`, `helper_gate.rs:270`), and after P2 they do not. D6 asks whether that wait
   needs a ceiling. D6 narrowed the move to the control path and gave the wait a backstop of a day on 2026-12-01
   (Decision 13).
4. **The device reports what it waits for and until when, and the bulk push shows it for each target.** The release
   lane's fleet push then needs no session check of its own (#3429, answer 1). The push is fire-and-forget today, so
   this needs the report and a verb (P2). The report is a word on the device's caps (Decision 15).
5. **A 60 s notice before any restart that cuts live work**, modelled on `rc:idle`: the viewer's countdown, the host's
   own surface, one stderr line for SSH, and the reason on the disconnect (#3429, answer 2).
6. **The end is an update**, recorded and shown so, never as `agent_disconnect` (#3429, answer 2). It ships with the
   viewer's rule that makes it retryable, and the device sends it only once the server announces it (P3, "The order
   of the roll"): sent sooner, it would stop the redial that viewers make today.
7. **The viewer rejoins by itself, into the same session where it can** (#3429, answer 2). A restart ends the process
   that holds the peer, so where it cannot, the rejoin is a linked session (D9).
8. **#4469: neither of its options; fix the count, in P1** (#4469's ruling), with no interim fix. SSH proof of life
   makes the count true on every OS at once, so the Mac helper reads a true SSH count with no change of its own. A
   tunnel flow is a new kind of work, which the helper does map (Design, "The Mac"). FR-151's ruling stands: the
   outage recheck on a Mac is an uncounted wake. #4469's lab cell is P1's Mac cell (F2), and #4469 closes with it.
   #4457's hold stays until P1 is field-verified on Windows and Linux, and D4 then decides whether it retires. D4
   kept it on 2026-11-30 (Decision 11).

The operator's rulings on D1 and D5, of 2026-11-27
([#4491](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7219804519)):

9. **D1: the liveness window is 90 s.** Both servers' configs take `keepalive_interval: Some(30 s)` and
   `keepalive_max: 0`, and `inactivity_timeout` stays 600 s. A connection counts while its client was heard within
   90 s, and a flow while it moved bytes within the same 90 s.

P1's design note on D1, not part of the ruling: a liveness age counts the time the host slept (Design, "The clock").

10. **D5: accepted.** The keepalives keep an idle SSH session whose client answers open past 600 s. The 600 s stays a
    reaper for a dead carrier, and there is no idle-limit setting.

The ruling on D4, of 2026-11-30, on the operator's word of 2026-11-27 that D1 and D5 were ruled on
([#4491](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7268438050); anchors at `faf64f139`):

11. **D4: #4457's hold is kept**, against the proposal to retire it. P1 counts an SSH connection or a tunnel flow
    until it has gone 90 s unheard (D1), so one that has ended still counts for up to 90 s after its end. A network
    move can be what brings the control socket back: the outage recheck then comes seconds after the move, inside
    those 90 s, and a session that the move ended still counts. Without the hold, that recheck defers by the hour and
    counts the defer (`periodic_gate`, `agents/roomlerd/src/updater.rs:3816-3820`), #4407's hour in a narrower
    window. With it (`cycle_arm`, `:3922-3926`), the next look comes once, 600 s later, and counts no defer
    (`defers_after`, `:3874-3885`). By then the ended connection no longer counts and the move's window has passed,
    so the update goes about 10 minutes after the recheck, as it would with no live work at all. The cost is
    bounded: a session that is really live waits 10 minutes more for its hour, and the hold runs no check, so it
    never installs over live work. P1 proves liveness for SSH connections and tunnel flows only. The other work the
    gate counts (a remote-control session, a transfer, a Fleet RPC run, a recording) is counted by its own state,
    and the hold also covers a move that ended one of those. The hold's code is unchanged. Its comment
    (`OUTAGE_RECHECK_HOLD`, `:3832-3843`) now says why it stays after P1, and that its old reasoning still holds
    with P1's proof off (`ROOMLERD_LIVE_WORK_PROOF=0`). So does the comment on the hold's condition (`:3916-3921`).

The rulings on D2, D6 and D7, of 2026-12-01, with the report's shape from P2's plan, on the operator's word of
2026-11-27 that D1, D4 and D5 were ruled on
([#4491](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7306118951); anchors at `dcbfe139e`):

12. **D2: a push's deadline is 900 s by default, and 7 h at most.** The route resolves the deadline and always sends a
    number: 900 s when the request names none, at most 7 h, and 0 when `rc.update_wait` is off. The device clamps it
    again. A frame with no number comes only from a server older than P2a, or one rolled back to it, and the device
    reads it as 900 s. That protects live work an older dashboard does not know about. The cost: behind such a
    server, a push the dashboard calls immediate waits up to 15 minutes on a busy device, and nobody sees why. It
    never cuts work early, and it is bounded. 7 h is the periodic budget: `MAX_CONSECUTIVE_DEFERS`, 7
    (`agents/roomlerd/src/updater.rs:84`), times `TRANSFER_DEFER_RECHECK`, 1 h (`:77`). Whichever budget ends first
    installs, so a longer deadline would buy nothing. Weighed and accepted:
    - A release's push names no deadline, so it waits up to 15 minutes on each busy device. The check after a roll
      reads each row's report for that long, not the version alone, and the release notes of the agent that carries
      P2b say so.
    - Until P3, the deadline delays the cut but does not announce it: the install at the deadline carries today's
      warning alone.
    - An SSH connection or a tunnel flow still counts for up to 90 s after it ends (D1), so the install comes
      90-150 s after its end. A remote-control session is counted by its own state.
    - The deadline runs on P1's host clock, which counts sleep (W18). A laptop that slept past its deadline reads it
      as passed.

13. **D6: the update gate waits out a move of the control path only, with a backstop at a day**, against the
    proposal of no ceiling. The wedge is `Busy::unforceable()` (`agents/roomlerd/src/busy.rs:81-83`): a move in the
    last 600 s (`NET_TRANSITION_WINDOW`, `agents/roomlerd/src/updater.rs:92`, read by `net_transition_recent`,
    `updater.rs:213`), or an install marker younger than 600 s. A move is netstate's Major: the default route
    moving, or any address lost on any interface (`crates/tunnel-core/src/overlay/netstate.rs:283`), a link-local
    IPv6 address too, since the sample skips only loopback (`netstate.rs:665-667`). Some hosts move their own
    network all day: a Docker host or CI runner, where a stopped container or a torn-down compose network takes its
    host-side interface with it; a cluster node, where pods come and go; a Windows host whose WSL or Hyper-V adapter
    comes and goes. If such an interface goes at least every 10 minutes, the host reads a move all the time. Today
    the cap forces over a move after seven 120 s defers, about 14 minutes (`NET_DEFER_RECHECK`, `updater.rs:98`).
    P2 rules that nothing forces over a wedge, so without a ceiling those hosts would never update again, by push or
    by timer, and nothing would say so. The ruling, whose field cell is F5b:
    - **The control path.** The update gate waits out a move of the control path only: the far-destination lookup
      moved (`default_route`, `netstate.rs:858`; a route lookup, not a scan of `/0`, so it sees through `/1`
      captures and policy routing, `netstate.rs:128`), the uplink beneath an exit moved, or an address was lost on
      the interface that either of them leaves by. Netstate keeps a second stamp for such a move, and
      `net_transition_recent` reads it. Every other reader keeps today's Major, and a lagged read of netstate still
      counts as a control-path move. The field case behind the rule, a corporate full-tunnel VPN that reroutes,
      moves the lookup, so it still counts.
    - **A backstop at a day.** After 24 h of wedge, the push and the cap install at the first look whose last
      control-path move is older than 120 s. The install carries the warning (and P3's notice once P3 ships), and
      the report says so. 24 h matches the replaced-binary watch's `CEILING`
      (`agents/roomlerd/src/replaced_binary.rs:48`).
    - **The marker's wedge counts an install only.** If FR-153's marker change lands first, P2b reads only an
      install's mark. If P2b lands first, FR-153's spec updates its readers.

14. **D7: the per-user Linux daemon, with five additions, in a pull request of its own, P2b2, after P2b.** The
    proposal stands: the push's deadline bounds the replaced-binary watch, which cuts at the deadline and never over
    a wedge. The code adds five things:
    1. The per-user daemon keeps the pending push in-process, since the push arrives on its own socket. The watch
       reads it: it restarts only when idle before the deadline, and cuts at the deadline.
    2. The root helper waits out its 300 s cooldown instead of returning (`agents/roomlerd/src/updater.rs:4509-4515`).
       Today a push in the 5 minutes after an install is lost while the dashboard reads `delivered`.
    3. A daemon with no supervisor has no watch, so it reports "installed; it restarts when it is next started",
       never "waiting".
    4. The watch's bound and the deadline run on P1's host clock, not `Instant`, which stops during a suspend on
       Linux.
    5. The per-user daemon advertises `update-wait` only from P2b2.

    P2b stays the system daemon on Windows and Linux, with its field cells on two guests. The per-user path has its
    own install, its own watch and its own cells. The verb is advertised per install path, so the split leaves no
    device claiming a wait it does not make. Weighed: on this path a push gets more eager. Today it waits for idle
    for up to 24 h. Under D7 it cuts at 15 minutes by default, as Decision 12 sets for every path, and the dashboard
    and the docs say so. Even "now" restarts no sooner than 120 s after the swap (`SETTLE`,
    `agents/roomlerd/src/replaced_binary.rs:45`).

15. **The report rides the caps as a word, not as a new message**, against the spec's `rc:agent.update_wait`. A
    beat's caps replace the row's, so a word stamped at every announcement stays true across reconnects and
    hand-overs, as `update_mode` and `last_install` already do (`agents/roomlerd/src/signaling.rs:8813`, `:8819`).
    It needs no new tag and no re-recorded composition baseline. A secondary enrollment never acts on a push
    (`agents/roomlerd/src/signaling.rs:6756-6775`). Its `update_mode` word is there so the server refuses that push
    and says why, so only the primary's row carries the report. The dashboard reads "sent, no answer yet" until a
    report for that push arrives, which also covers a control socket that reads green while the device is offline.
    So the word names the push it answers, and the push frame carries an id the server gives each push, beside
    `deadline_secs` (Design, "The report").

The rulings on P2b1's review, of 2026-12-01
([#4491](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7309679454)): the first two are Decision 16,
the third is in the kill switches, the phases and F5b's row, and the fourth is #4755.

16. **The control path is the route to the server itself.** P2b1 reads it from the far lookup and the uplink beneath
    an exit, and P2b1b adds the server's own route. The ruling:
    - **A split tunnel that routes the server's own address.** It moves neither the far lookup nor the uplink, so
      under P2b1 its connect and its disconnect hold no update. Before D6, its disconnect held one for the move's
      10-minute window. P2b1 is accepted with this gap, because the cap still forces over a move after about 14
      minutes, as it does today (Decision 13).
    - **The route to the server.** P2b's later part, which ends that force, adds a route lookup toward the address
      the control connection is connected to (the proxy's address, when it runs through a proxy). A move of that
      lookup's interface or gateway is a move of the control path.
    - **Built in P2b1b**, a pull request of its own ahead of P2b's arm and behind its own switch,
      `ROOMLERD_UPDATE_SERVER_ROUTE` (ruled 2026-12-01, after P2b1's review). The control socket dials
      no proxy, so the address is its TCP peer. A lookup that newly fails or newly answers is a move too; an
      address only one sample holds is a baseline and no move; the move alone is no Major.
    - **This device's own exit, a clarification of Decision 13.** Its coming or going stays a move of the control
      path. It moves the far lookup, as it does today. A restart in that window would land inside the setup or
      teardown of the capture, so the gate keeps waiting it out.

## Open decisions

Ruled, and moved to Decisions: D1 (Decision 9), D2 (Decision 12), D4 (Decision 11), D5 (Decision 10), D6 (Decision 13)
and D7 (Decision 14).

| # | Question | Proposal |
|---|---|---|
| D3 | consent on the rejoin | no prompt for the same controller within 2 minutes of the cut, and the host's surface says it reconnected |
| D8 | how the Mac helper asks the person's half to send the notice | a second verb of FR-147's child, beside `live_work` |
| D9 | the same session id, or a linked new session | a linked new session. FR-138 keeps a row only while the device keeps its peer, and the same id would need a new peer inside a held row, with its slot, its consent and its audit |
| D10 | should the Windows service hand on EVERY `ROOMLERD_*` value of its environment to the worker it starts as the person, the class the ICE bridge's note in `app.rs`'s `run_cmd` describes? | not taken in P1c, which hands on FR-156's switches only: it would change the behaviour of every knob an operator ever set that way on such a host, all of which have had no effect so far |

## Out of scope

- A shell that survives the daemon's restart: it needs a session host of its own.
- The server's pod roll (FR-138, FR-28).
- A per-user Windows daemon that does not come back after an update (#3507's class).
- A person's own update (`roomlerd self-update`, "Apply update"), and a restart a person or an operator asks for by
  name.
- Traffic over the kernel TUN (`overlay-l3`).
- A notice for a tunnel flow or a Fleet RPC run, which have no channel for one.
- A pin on a Mac: the helper still installs the latest release (`updater.rs:4246-4265`).

## Field log

Each lab cell's RED (Lab cells) is read on the release before its phase and logged here first, then its GREEN on the
candidate.

| date | what | result |
|---|---|---|
| 2026-11-27 | F1 on a Linux system install, on 0.4.239, the release before P1 ([the lab's REDs](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7229062291)) | **RED** (AC2): at the reconnect after a 64-min control outage, #4457's hold was taken for an SSH session that the network move had ended: `21:29:58.822206Z  INFO auto-updater: deferring once, uncounted — the network just moved, and the live work counted may have ended with it busy=1 SSH connection(s), the network moved in the last 10 min consecutive_defers=0 next_check_secs=600 cycle=outage_recheck`. That session, the only one, ended 14.6 s after the hold, and nothing had reached its client for 4 min 58 s |
| 2026-11-27 | F1 on a Windows 11 per-machine install, on 0.4.239 ([the lab's REDs](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7229062291)) | **RED** (AC2): the same hold, at the reconnect after a 63-min outage: `21:28:22.131452Z  INFO auto-updater: deferring once, uncounted — the network just moved, and the live work counted may have ended with it busy=1 SSH connection(s), the network moved in the last 10 min consecutive_defers=0 next_check_secs=600 cycle=outage_recheck`. The only session ended 2.4 s after the hold |
| 2026-11-27 | F3 on a Linux system install, on 0.4.238, which installs the published 0.4.239 ([the lab's REDs](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7229062291)) | **RED** (AC4): the periodic check installed over a forwarded TCP connection that moved a line every 2 s: `21:19:44.587996Z  WARN new release available — spawning installer and exiting current=0.4.238 latest=agent-v0.4.239`, with no `deferring` line in the journal. The connection was cut, and its client logged `CUT: no byte in 30 s` |
| 2026-11-28 | F2 on a lab Mac, on 0.4.239 with a lab feed ([the lab's VOID](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7235421975)) | **VOID**, no verdict: the SSH client never reached the Mac guest directly, so no cut was made. Its peer list read the guest's path as `relay:derp/tcp` three times, and the guest logged `06:21:44Z  overlay: make-before-break — direct probe did not handshake within deadline; kept relay (no stall)`. A relayed session rides the server's address, which the cut blocks, so it would end at the cut: a different failure from #4469's. F2 moves to a later Mac slot, with its SSH client on the same Mac |
| 2026-11-30 | F1 on a Linux system install, on the published 0.4.241 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705)) | **GREEN** (AC2): after a 64-min control outage and a network move 4 min before the lift, the outage recheck deferred for the move alone: `auto-updater: deferring — live work a restart would cut, or the network just moved busy=the network moved in the last 10 min consecutive_defers=1 next_check_secs=120 cycle=outage_recheck`. At the first look past the move's 10-min window, 653 s after the move, the gate's go-ahead: the download refused, `update check could not reach the release server reason=download: GET asset: …`, followed by the early recheck, `auto-updater: rechecking early — the last check failed on the network consecutive=1 next_check_secs=300`. The whole log holds no `deferring once, uncounted` line |
| 2026-11-30 | F1 on a Windows 11 system-context install, on the published 0.4.241 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705)) | **GREEN** (AC2): the same lines, in the service's log: a 63-min outage, the outage recheck's defer for the move (`consecutive_defers=1 … cycle=outage_recheck`), two periodic defers 120 s apart, then, 603 s after the move, the gate's go-ahead: the download of the `.msi` refused, followed by the early recheck, `rechecking early … consecutive=1 next_check_secs=300`. No `deferring once, uncounted` line. The 10-min window counts from the Major move, not from a Minor change 9 s after it |
| 2026-11-30 | F1b on the same Linux install, after F1's go-ahead, on 0.4.241 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705)) | **GREEN** (AC2): a quiet SSH session, whose client answered the server's keepalives (14 of them) and typed nothing, held the next look: `auto-updater: deferring — live work a restart would cut, or the network just moved busy=1 SSH connection(s) consecutive_defers=1 next_check_secs=3600 cycle=periodic`. No check followed inside the read |
| 2026-11-30 | F1b on the same Windows 11 install, after F1's go-ahead, on 0.4.241 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705)) | **GREEN** (AC2): `busy=1 SSH connection(s) consecutive_defers=1 next_check_secs=3600 cycle=periodic`, with 13 keepalives answered and no check after it from that worker |
| 2026-11-30 | F3 on a Linux system install, with a forward from a second guest over a relayed path, on 0.4.241 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705)) | **GREEN** (AC4): with the forwarded connection open and idle for 270 s, the gate went ahead (the download refused, followed by the early recheck). With the connection moving a line every 2 s, the gate deferred: `auto-updater: deferring — live work a restart would cut, or the network just moved busy=1 tunnel flow(s) consecutive_defers=1 next_check_secs=3600 cycle=periodic`. The connection held: 449 ticks, none cut |
| 2026-11-30 | P1c on a Windows 11 service with a person signed in, on 0.4.241 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7267788705)) | **GREEN** on every log line (P1c's row). Set for the service, the switch was handed to the worker started as the person: `supervisor: FR-156 P1c — the worker is handed this service's live-work switch name=ROOMLERD_LIVE_WORK_PROOF value=0`, then `supervisor: spawned worker pid=… session_id=1 elevated=false …`, and the same pair for each restart of that worker. A start of the SYSTEM worker alone logged no hand-on: `supervisor: spawned SYSTEM-context worker via winlogon-token pid=… session_id=1`. Not read: the owner of the person's worker in the process list. Each worker started as the person exits within 0.5 s in this lab (`code=78`, after the service's `supervisor: SystemContext is on, but SYSTEM can open no machine enrollment…`), so a list read 60 s apart cannot catch one |
| 2026-12-03 | F4 on two Linux system installs, on the published 0.4.242, the release before P2b ([the lab's RED](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7365832565)) | **RED** (AC7): two pushes about 15 s apart from the devices page to two lab guests, one with a remote-control session live, went ahead on both at once. The busy guest logged `2026-12-03T02:19:13.502906Z  WARN forced update proceeding despite: 1 remote-control session(s)` beside `rc:agent.update — operator-triggered self-update pin=None`, then the gate's go-ahead: the download refused, `update check could not reach the release server reason=download: GET asset: …`, followed by the early recheck, `auto-updater: rechecking early — the last check failed on the network consecutive=2 next_check_secs=900`. The idle guest logged the same go-ahead with no warning. The dashboard's result read "installs at once: its roomlerd does not wait for live work" for both, and each row "update sent: installs at once". The lab feed serves no package, so the session was not cut |
| 2026-12-03 | F4 on two Linux system installs, on the published 0.4.243 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7365832565)) | **GREEN** (AC7): the same push, with the dialog's default deadline of 15 min. The idle guest went ahead at once (`rc:agent.update — operator-triggered self-update pin=None deadline_secs=900 push_id=…`, then the download refused and the early recheck). The busy guest waited for its session: `2026-12-03T02:24:51.572957Z  INFO auto-updater: the operator's push waits — for live work a restart would cut, until its deadline push_id=… busy=1 remote-control session(s) until_unix=1796265591`, and its row read "update waits until …", the push's deadline in the browser's local time, while the session was live. The session ended at the viewer's Disconnect, and 44 s later the gate went ahead: the download refused, followed by the early recheck. No `forced update proceeding despite` line. Both result lines read "waits up to 15 min for its live work to end, then installs", and each row then read "update dropped", as a push whose download fails is answered |
| 2026-12-04 | F4 on a Windows system install (the SYSTEM-context service), on the published 0.4.242, the release before P2b ([the lab's Windows RED](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7422505072)) | **RED** (AC7): a push from the devices page, with the dialog's default of 15 min, to a lab guest with a remote-control session live, went ahead at once: `2026-12-04T19:07:39.101487Z  WARN forced update proceeding despite: 1 remote-control session(s)` beside `rc:agent.update — operator-triggered self-update pin=None`, then 1.2 s later `new release available — spawning installer and exiting current=0.4.242 latest=agent-v0.4.244 path=…`. The session dropped 2.3 s after the push, before the viewer's Disconnect. The result line read "installs at once: its roomlerd does not wait for live work", and the row "update sent: installs at once". The guest came back on 0.4.244 under the same device id: at the installer's service stop it logged `ephemeral device NOT unenrolling: an update is in flight — …`, so its ephemeral row stayed |
| 2026-12-04 | F4 on a Windows system install (the SYSTEM-context service), on the published 0.4.243, updated by the push to the published 0.4.244 ([the lab's Windows GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7422505072)) | **GREEN** (AC7): the same push waited for the session: `2026-12-04T19:14:20.033372Z  INFO auto-updater: the operator's push waits — for live work a restart would cut, until its deadline push_id=… busy=1 remote-control session(s) until_unix=1796412559`, and the row read "update waits until 08:29 PM" (the browser's own clock: the push + 15 min) while the session was live. The viewer's Disconnect ended the session 5 min after the push, and 51 s later the update installed: `new release available — spawning installer and exiting current=0.4.243 latest=agent-v0.4.244 path=…`. At the installer's service stop the daemon logged `ephemeral device NOT unenrolling: an update is in flight — …`, and 0.4.244 logged `auto-updater: the operator's push the last process installed for is done push_id=… version="0.4.244"`. The row, under the same device id throughout, then read "updated to 0.4.244". No `forced update proceeding despite` line |
| 2026-12-07 | F5b on a Linux system install with Docker, on the published 0.4.242, the release before P2b1 ([the lab's REDs](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7468218098)) | **RED read as no Major** (AC7): a container that exits every 3 min. On this host its interface carried only a link-local IPv6 address, and its end logged no `netstate: network changed` line, so the periodic check went ahead at its first look and at the next, 15 min later, with no `deferring` line. D6's case did not arise here, so this read shows nothing for the GREEN to change |
| 2026-12-07 | F5c on a Linux system install, on the published 0.4.242, the release before P2b1b ([the lab's REDs](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7468218098)) | **RED** (AC7): a host route for the server's address through a second interface that reaches it, added, then removed 734 s later, with nothing else on the network changed. The daemon was restarted between the two (in the lab, a clean stop followed by a fresh ephemeral enrollment under the same name, because an ephemeral lab device removes its own row on a clean stop), so a periodic check came 270 s after each. netstate logged neither change at INFO, and each of those checks went ahead at its first look: `2026-12-07T00:12:17.277596Z  INFO update check could not reach the release server reason=download: GET asset: …`, then `auto-updater: rechecking early — the last check failed on the network consecutive=2 next_check_secs=900`. No `deferring` line |
| 2026-12-07 | F5b on a Linux system install with Docker, on the published 0.4.243 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7468218098)) | **GREEN read as no Major, its two looks only** (AC7): with the same container churn, the containers' interfaces again carried only a link-local IPv6 address and their ends logged no `netstate: network changed` line, and the periodic check went ahead at its first look and at the next, 15 min later, with no `deferring` line. The daemon's one restart before the churn was a clean stop followed by a fresh ephemeral enrollment under the same name, as in the lab's other cells. The push was not sent, because the lab's browser was not available. As in the RED, D6's case did not arise, so this read shows nothing for P2b1 to change |
| 2026-12-07 | F5c on a Linux system install, on the published 0.4.243 ([the lab's GREEN](https://github.com/gjovanov/roomler-ai/issues/4491#issuecomment-7468218098)) | **GREEN** (AC7): the route's add logged `2026-12-07T00:07:48.565954Z  INFO netstate: the route to the server moved severity=Minor control_path=true server_route=true … server=… via <the second interface>`, and the periodic check 269 s later deferred for it, `busy=the network moved in the last 10 min consecutive_defers=1 next_check_secs=120 cycle=periodic`, twice more 120 s apart, then went ahead 629 s after the change, past the window. The daemon was restarted between the add and the removal, as in the RED (in the lab, a clean stop followed by a fresh ephemeral enrollment under the same name), so a periodic check came 270 s after each. The removal logged the same line, `via <the network card>`, and the same three defers and the go-ahead 630 s after it followed |
| 2026-12-08 | F5 on a Linux system install, on the published 0.4.242, the release before P2b ([the lab's REDs](https://github.com/roomler/roomler-ai/issues/4491#issuecomment-7534816897)) | **RED** (AC7): the guest's network card was replaced, a Major move (`2026-12-08T22:55:43.356424Z  INFO netstate: network changed severity=Major absorbed=7 sample_ms=2 delta.summary=default_moved=true v4_default=- addrs +0/-1 ifaces=1 (was 2, addrs 1→0)`), and 275 s later a push with the dialog's "Now: install at once" went ahead at once, beside the move: `2026-12-08T23:00:18.096770Z  WARN forced update proceeding despite: the network moved in the last 10 min`, then the download refused, `update check could not reach the release server reason=download: GET asset: …`, and the early recheck, `auto-updater: rechecking early — the last check failed on the network consecutive=2 next_check_secs=900`. The periodic check had deferred for the same move 6 s before the push arrived (`busy=the network moved in the last 10 min consecutive_defers=1 next_check_secs=120 cycle=periodic`). The dashboard's result line read "installs at once: its roomlerd does not wait for live work", and the row "update sent: installs at once". The daemon was restarted once before the swap (in the lab, a clean stop followed by a fresh ephemeral enrollment under the same name, because an ephemeral lab device removes its own row on a clean stop), and the push went to the row that enrollment made |
| 2026-12-08 | F5b on a Linux system install with Docker, on the published 0.4.242, the release before P2b1 ([the lab's REDs](https://github.com/roomler/roomler-ai/issues/4491#issuecomment-7534816897)) | **RED read as no Major** (AC7): a container that exits every 3 min. As on 2026-12-07, each container's interface carried only a link-local IPv6 address, and its end logged no `netstate: network changed` line, so the periodic check went ahead at its first look and at the next, 15 min later, with no `deferring` line. A push from the devices page with the dialog's default 15 min, sent during the same churn, went ahead at once with no warning, since nothing was busy: `2026-12-08T23:16:04.188428Z  INFO rc:agent.update — operator-triggered self-update pin=None`, then the download refused and the early recheck. Its result line read "installs at once: its roomlerd does not wait for live work". D6's case did not arise here, so this read shows nothing for the GREEN to change |
| 2026-12-08 | F5 on a Linux system install, on the published 0.4.243 ([the lab's GREEN](https://github.com/roomler/roomler-ai/issues/4491#issuecomment-7534816897)) | **GREEN** (AC7): after the same card swap (`2026-12-08T22:55:43.363320Z  INFO netstate: network changed severity=Major control_path=true server_route=true absorbed=7 sample_ms=2 delta.summary=default_moved=true v4_default=- addrs +0/-1 ifaces=1 (was 2, addrs 1→0) server=… via -`), a push with "Now: install at once" waited it out: `2026-12-08T23:00:45.468016Z  INFO auto-updater: the operator's push waits — out a network move or an install in flight push_id=… busy=the network moved in the last 10 min until_unix=0`. Its result line read "installs now", and its row "update waits". The push's look went ahead 650 s after the last change on the control path (the new card's lease, 12 s after the swap), past the move's 10-min window: `2026-12-08T23:06:45.504528Z  INFO update check could not reach the release server reason=download: GET asset: …`, followed by `auto-updater: rechecking early — the last check failed on the network consecutive=3 next_check_secs=3600`. No `forced update proceeding despite` line. The row then read "update dropped". The daemon was restarted once before the swap (in the lab, a clean stop followed by a fresh ephemeral enrollment under the same name, because an ephemeral lab device removes its own row on a clean stop), and the push went to the row that enrollment made |
| 2026-12-08 | F5b on a Linux system install with Docker, on the published 0.4.243 ([the lab's GREEN](https://github.com/roomler/roomler-ai/issues/4491#issuecomment-7534816897)) | **GREEN read as no Major, its two looks and its push** (AC7): with the same container churn, the containers' interfaces again carried only a link-local IPv6 address and their ends logged no `netstate: network changed` line, and the periodic check went ahead at its first look and at the next, 15 min later, with no `deferring` line. A push with the dialog's default 15 min went ahead at once: `2026-12-08T23:16:38.603374Z  INFO rc:agent.update — operator-triggered self-update pin=None deadline_secs=900 push_id=…`, then 49 ms later the download refused and the early recheck, with no `the operator's push waits` line. Its result line read "waits up to 15 min for its live work to end, then installs", and its row "update dropped", never "update waits". As in the RED, D6's case did not arise, so this read shows nothing for P2b1 to change |

The real install of a newer release over 0.4.241 is read at the next release, as the Lab cells rule says, and is
logged under the same boxes (AC2 and AC4); a failure there reopens them. F2 (AC3) did not run on 0.4.241: on the lab
Mac its network form waits for a choice of guest networking.

An observation, not a finding (anchors at `70c5e9a22`). On F3's Linux guest on 0.4.241, a live-work defer came
between two checks that failed on the network, and it did not reset the network-failure count: the early recheck's
line read `consecutive=2`, then came the defer, then `consecutive=3 next_check_secs=3600`. That is by design. The
count is of checks in a row that failed on the transport (`agents/roomlerd/src/updater.rs:3589-3590`,
`transport_failures`), and a defer `continue`s (`:3745`) before `recheck_after` (`:3776`), so it neither raises the
count nor resets it.
