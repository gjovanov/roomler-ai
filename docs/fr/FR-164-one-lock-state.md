# FR-164: One lock state — every part of the agent reads the console's lock from the session's own lock state

**Issue:** [#4853](https://github.com/gjovanov/roomler-ai/issues/4853) · **Status:** claimed with #4853. P1 merged as
#4862 and rides agent-v0.4.245; P2a (this PR, built on `fr164-p2a-one-flight`) gives each kind of lock read one read
in flight, bounded, with a ceiling for a read that never returns and a kill switch of its own, and rides
agent-v0.4.246; P2's field reads follow on that release.

## Goal

Every part of the agent that asks whether the console is locked gets its answer from one place: the lock state of the
session the device shows, as Windows reports it for that session (WTS). That session is the daemon's own, or the
console's for a daemon in session 0, by the daemon's one definition of the screen's session. A per-user install used
over Remote Desktop so reads the session it runs in, not the one at the console, which belongs to someone else then.
The input desktop's name stays the answer to a different question, whether input reaches the desktop this process is
attached to, and it answers the lock question only when the session's own state cannot be read. The idle reading that
decides `lock_on_end = auto` counts a person's input, never the agent's own.

- One function answers, and the answer names the reading that gave it: `source=wts`, `source=desktop`, or
  `source=none` when neither could.
- A guard fails the tests when code outside `lock_state` calls a raw probe, so the next caller cannot pick the other
  source by accident.
- A kill switch per device, set at the device only, gives each caller back the reading it had before.
- Off Windows nothing changes.

## Evidence

The architecture this FR changes, read on master `727a52b16`:

| What | Where (master `727a52b16`) | What follows |
|---|---|---|
| Two probes answer "is the console locked": the input desktop's name (`probe_lock_state`, through `OpenInputDesktop`) and the console session's own lock state (`probe_lock_state_service`, through WTS's `WTSSessionInfoEx`) | `agents/roomlerd/src/lock_state.rs:212`, `:233` | one question has two answers, and each new caller picks one |
| The input desktop's name depends on the caller's window station: from the service's station it is that station's own `Default`, whatever the console shows (FR-34 P3b) | `lock_state.rs:221-232` | where a caller runs changes what it reads |
| The input desktop's name answers another question, whether input reaches the desktop this process is attached to: a UAC prompt or Ctrl+Alt+Del moves it as a lock does | `lock_state.rs:24-34`, `:43-50` | the right reading for capture and input, which bind to that desktop |
| Who reads which: consent's notice reads WTS, then the name (FR-34 P3b); the cross-adapter trigger reads WTS alone (FR-135 R17); `lock_on_end`, keep busy, presence (and through it display match) and the capture path's monitor read the name alone | `signaling.rs:5770-5771`, `system_context/gpu_cross.rs:433`, `lock_on_end.rs:273`, `keep_busy/host_win.rs:67`, `presence.rs:344`, `lock_state.rs:416` | one fact, read two ways, by caller |
| `auto`'s idle reading is the session's raw idle clock, which the controller's injected input and keep busy's own moves move too; presence's tracker already tells a person's input from the machine's | `lock_on_end.rs:281-283`, `presence.rs:126-139` | `auto` reads the tracker (AC3) |

## Design

### One question, one function

```mermaid
flowchart TD
    Q["console_lock(caller)"] --> K{"lock_from_session on?"}
    K -- "off: the kill switch" --> B["the reading this caller had before FR-164<br/>(Caller::before)"]
    K -- "on: the default" --> W{"WTS: the lock state of the session the device shows"}
    W -- "locked or unlocked" --> RW["the answer, source=wts"]
    W -- "no session to ask, a failed query, unknown" --> N{"can the input desktop's name answer here?<br/>this process on WinSta0, and the probe did not fail"}
    N -- "yes" --> RD["the answer, source=desktop"]
    N -- "no" --> RN["no answer, source=none<br/>(each caller's own rule, D3)"]
```

`console_lock(caller)` (`agents/roomlerd/src/lock_state.rs:609`) answers the lock question for every
caller. Its precedence is one pure function over stand-ins, `answer` (`:558`):

1. **The session's own state first.** WTS's lock state for the session the device shows (`win::session_lock_probe`,
   `lock_state.rs:1150`), whatever this process's window station. One pure function picks that session,
   `session_to_ask` (`lock_state.rs:438`), over the daemon's one definition, `localapi::screen_session`
   (`crates/localapi/src/lib.rs:2826`): this process's own session when it is not session 0, else the console's.
   Locked or unlocked is the answer, `source=wts`.
2. **The input desktop's name only when WTS cannot answer:** no session to ask (this process's own session could not
   be read, or a daemon in session 0 finds no session on the console), a failed query, or a state WTS reports as
   unknown. The name answers in its place only where it can (D3): this process is on the interactive window
   station (`win::on_interactive_station`, `lock_state.rs:1115`), and the probe did not fail (`Desktop::says`,
   `:707`). A refusal to open the input desktop still reads locked. The answer says `source=desktop`.
3. **Otherwise no answer** (`ConsoleLock::neither`, `lock_state.rs:292`): `source=none`, and each caller acts by its own
   rule (D3, the caller table's last column).

The answer, `ConsoleLock` (`lock_state.rs:247`), carries the state and its source (`LockSource`,
`:205`), and the words a decision line prints.

**The desktop question keeps its probe** (D5). Three callers ask "locked, or is input on a desktop this process cannot
reach", by their own documentation: keep busy, presence (and through it display match) and `lock_on_end`'s `auto`.
They read `console_lock_or_secure_desktop(caller)` (`lock_state.rs:815`): the lock from `console_lock`, and the input
desktop's name only when the console reads unlocked from the session's own state. A UAC prompt or Ctrl+Alt+Del then
reads `secure_desktop`, `source=desktop`. The input desktop is read at most once for both questions.

**The capture path's monitor carries both readings** (D1). Each poll is an `Observed` (`lock_state.rs:873`): the
desktop question as it always read it, and the lock question. Each consumer reads the row its own question needs (the
monitor's table below).

**Off Windows** the session's own state is a Mac's lock hint, read through the same function
(`nowin::session_lock_probe`, `lock_state.rs:1223`, FR-97 P2d-1); Linux answers nothing there, and its callers read
logind themselves, as before. The monitor reads nothing off Windows (`observe`, `:969`), so a Mac's hint
never paints the overlay or holds input (`docs/remote-control.md` §5.1d).

### The caller table

Every caller that asks "is the console locked": what its own documentation says it asks, what it read before FR-164
(what the kill switch gives back), and what it does when neither source answers (`source=none`, D3).

| Caller | Reads at | Its question | Before FR-164 | Now | `source=none` |
|---|---|---|---|---|---|
| `lock_on_end`'s `auto` (FR-99) | `lock_on_end.rs:476`, through presence (`presence.rs:536`); at a session's start, from its kind's read in flight through presence's tracker (`found_with`, `lock_on_end.rs:493`, P2a) | locked or on the secure desktop (`lock_on_end.rs:49`), and nobody at the computer | the input desktop's name; the raw idle clock | `console_lock_or_secure_desktop`; the idle from presence's tracker (`found_from`, `lock_on_end.rs:429`) | read as locked, so the end locks; the line says `lock=unknown source=none` |
| keep busy's gate (FR-92) | `keep_busy/host_win.rs:88` | the lock screen or a secure desktop (`keep_busy/host_win.rs:84`) | the input desktop's name | `console_lock_or_secure_desktop` (`session_of`, `keep_busy/host_win.rs:50`) | waits as `locked` |
| presence's sampler (FR-108) | `presence.rs:345` | the secure desktop is up: locked, or the logon screen (`presence.rs:18`, `:72`) | the input desktop's name | `console_lock_or_secure_desktop` | `Locked` (`decided`, `presence.rs:521`); the tracker records no lock (`lock_seen`, `:380`) |
| display match (FR-108) | through presence (`display_match.rs:1700`) | presence's | presence's | presence's | refuses as `locked`, and waits for the unlock |
| consent's notice, `rc:consent.pending{host_locked}` (FR-34) | `signaling.rs:5774`, on a task of its own (`tell_if_locked`, `:9934`, P2a) | the console is locked | WTS about the console session, then the input desktop's name (FR-34 P3b) | `console_lock`, through its form for an async caller (`console_lock_soon`, `lock_state.rs:626`) | no notice: it is advisory |
| the cross-adapter trigger (FR-135 R17) | `system_context/gpu_cross.rs:435` | the console is locked, then its own desktop question | WTS about the console session alone | `console_lock`, then its own desktop question, unchanged | waits, in its own words: `the console's lock cannot be read (source=none)` |
| the capture path's monitor (M3's Z-path) | `lock_state.rs:1351`, started at `peer.rs:1191` | both questions, a row each (D1) | the input desktop's name | both readings, in `Observed` | a User worker holds on its desktop reading (a probe error stays locked); the SystemContext arm holds nothing and shows no chip |

Every caller that asks WTS now asks it about the session the device shows. Under the kill switch consent's notice and
the cross-adapter trigger ask it about the console session again, as they did before FR-164 (`Reading::asks`,
`lock_state.rs:409`).

Not callers: the code that binds capture and input to the input desktop asks the desktop question through
`win_service::desktop`, never through `lock_state`: `system_context/desktop_rebind.rs`, `system_context/capture_pump.rs`,
the cross-adapter child's own bind, and the capture smoke test. Off Windows the lock hints (`lock_state::locked_hint`,
`keep_busy::mac_screen_locked`, logind in `lock_on_end`'s Linux arm and in keep busy's Linux hosts) stay as they are.

### The monitor's rows (D1)

| Row | Reads | User worker | SystemContext arm | Where |
|---|---|---|---|---|
| 7a the "Host locked" overlay | `Observed::holds` (`lock_state.rs:888`) | the console locked, or input not on its desktop, a failed probe included | never: its capture follows the input desktop | `peer.rs:3142`, `:4925` |
| 7b the input hold | `holds` | the same | never: its input follows the input desktop | `peer.rs:10876`; its first line names `source=` (`:10889`) |
| 7c keyframe edges | `keyframe_edge` (`lock_state.rs:920`) | an edge of either reading | an edge of either reading | `peer.rs:3138`, `:4921`, `:9391` (`encode/kf_policy.rs:233`) |
| 7d `rc:host_locked`, the viewer's chip | `chip` (`lock_state.rs:895`) | what holds it | the console's lock alone | `peer.rs:1484`, `:1488` |
| 7e display match's re-decision | `presence_released_since` (`lock_state.rs:936`) | the falling edge of what presence reads: the console locked, or input not on this worker's desktop | the same | `peer.rs:1496`, `display_match.rs:1619` |

The arm is read inside `lock_state` (`system_arm`, `lock_state.rs:953`), as `peer.rs` reads it. The
monitor's lines keep their words and fields, and add `console=` and `source=` (`lock_state: monitor starting`,
`lock_state.rs:1409`; `lock_state: transition observed`, `:1464`).

**The one visible change:** under SystemContext a UAC prompt no longer shows the locked chip. The viewer sees the
prompt itself, as before.

**Every lock reading: one in flight per kind, off the runtime's threads, and bounded (P2a, AC8).** Each kind of lock
read, one per caller (`Caller::kind`, `lock_state.rs:372`), has one read in flight in the process at most, across
sessions (`Slot`, `lock_state.rs:1715`; `join_or_start`, `:1763`). A read asks WTS, a call into the session manager
that can answer slowly while sessions change, so it runs on a thread of its own (`fly`, `lock_state.rs:1814`), and no
runtime worker thread waits on it. A read that finds a fresh one of its kind in flight joins it and takes its answer.
Each caller waits `READ_BOUND`, 5 s, at most (`lock_state.rs:110`): on its own thread (`read_here`,
`lock_state.rs:1928`), or on the runtime with no thread held (`read_soon`, `:1955`). Past the bound a caller reads
what it reads when nothing answered, D3's `source=none` by its own rule (`ConsoleLock::NOTHING`,
`lock_state.rs:267`), with one WARN per read, and the read finishes on its own thread. A read whose probe panics
answers failed to every caller that waits on it, with one WARN for a run of them, and the next read starts a new
one. The callers that read on a thread wait the same bound: presence's sampler and its first sample at the daemon's
start, display match through presence (its `spawn_blocking`, which runs the mode switch, stays), keep busy's gate and
the cross-adapter trigger.

The monitor's first read waits the bound (`lock_state.rs:1383`): past it the monitor starts on a failed probe's row,
D1's row for a probe error (`failed_read`, `lock_state.rs:1010`), with one WARN, and its polls join the read still in
flight. A poll (`read_off_runtime`, `lock_state.rs:1489`) logs one WARN per run of reads past the bound (a read that
ends within its bound ends the run, a panicked one too) and waits on for its read, with no thread held, up to the
read's ceiling (below); meanwhile the row keeps its last value. After a read whose probe panicked the next waits
`AFTER_A_PANIC`, 30 s (`lock_state.rs:115`), so a probe that keeps panicking does not panic at every poll; the row
stays a failed probe's meanwhile. Monitors of either arm can join one read: `observe` reads WTS and the input
desktop's name the same way for both (`lock_state.rs:969`), only `Observed::system` differs (`observed_from`,
`:989`), and each monitor sets its own on the answer it takes (`as_arm`, `:1547`).

`lock_on_end`'s `auto` reads at a session's start, which the signalling loop awaits before the session goes live
(`read_start`, `lock_on_end.rs:322`; `signaling.rs:6199`). On Windows the start joins its kind's read
(`read_in_flight`, `lock_on_end.rs:228`) and reads presence's tracker once the lock is in (`found_with`, `:493`); off
Windows it reads on the blocking pool under the same bound, as before (`read_off_runtime`, `:271`). Past the bound
`auto` reads nothing answered, so it locks at the end, with one WARN that names the bound and the caller. The
session's start takes the reading and records the decision synchronously (`session_started`, `lock_on_end.rs:407`),
so no end can come between the reading and the record.

Consent's notice reads on a task of its own (`tell_if_locked`, `signaling.rs:9934`, started at `:5773`): the
signalling loop goes on at once, and the notice follows when the console reads locked within the bound. Past the
bound, or after a read whose probe panicked, there is no notice: it is advisory. A late notice is harmless, since the
viewer takes it only while it awaits consent and the server relays it to a live session only.

**A read that never returns** (D6). A read in flight longer than `STALE`, 30 s (`lock_state.rs:1567`), takes no more
joiners: the next read of its kind starts another, on a new thread, and the stuck one stays in flight, parked. At most
`STALE_CAP`, 2 (`lock_state.rs:1573`), parked reads stay in flight per kind. With that many, and the kind's own read
past its ceiling too, a read starts nothing and answers at once as past its bound, with one WARN per run, until one of
them returns. A parked read that returns lands nothing for anyone, frees its place and ends its thread (`returned`,
`lock_state.rs:1841`). The thread bound stays 1 + `STALE_CAP` per kind. A kind stops reading only while all of its 1 +
`STALE_CAP` reads are stuck, and it reads again as soon as any of them returns. The monitor's poll stops waiting on a
read at its ceiling (`Flight::ceiling`, `lock_state.rs:1706`), and its next poll starts or joins a fresh one.

**Its kill switch** is the device's own key `lock_one_flight` (D6; `adopt_one_flight`, `lock_state.rs:520`): off,
every read is a read of its own, never joined, as before P2a. A read asked on a thread then runs on that thread, as
long as it takes, and makes none (`read_here`, `lock_state.rs:1928`); the monitor's, `auto`'s and consent's each run
on a thread of their own and are waited for their bound, and the monitor's poll waits on for its read with no
ceiling.

### A person's idle time (AC3)

`auto`'s "nobody at the computer" is presence's tracker: no person's input for `UNATTENDED_AFTER` (`unattended`,
`lock_on_end.rs:441`). The tracker leaves out the controller's injected input and keep busy's own moves
(`Tracker::observe`, `presence.rs:126`), so neither counts as a person's. Presence starts before
keep busy when the daemon starts (`app.rs:5485`), so the tracker's first reading, which it counts as a
person's, comes before any move of keep busy's. No person's input known is never an empty chair, as before.

### Each decision line names its source

| Line | Adds |
|---|---|
| `lock_on_end: decided at the session's start` (`lock_on_end.rs:419`) | `lock=` (`locked`, `secure_desktop`, `unlocked` or `unknown`) and `source=` (`wts`, `desktop`, `hint` or `none`); `-` for a policy that reads nothing |
| `keep-busy: state` (`keep_busy/mod.rs:709`) | `lock=` and `source=` from the gate's last reading |
| `display-match: not switched`, `display-match: switched host display mode`, `display-match: the screen is handed back` (`display_match.rs:1432`, `:1445`, `:1692`) | `lock=` and `source=` of presence's reading; `-` when the decision read none |
| consent's `consent prompt on a LOCKED host` (`signaling.rs:9950`) | `source=` |
| the cross-adapter trigger's wait (`gpu_cross.rs:435`) | `(source=wts)` or `(source=desktop)` in its words, and `(source=none)` when neither answered |
| `lock_state: monitor starting`, `lock_state: transition observed` | `console=` and `source=` |
| `input: lock_state=Locked — suppressing input` | `source=` |
| new: `lock_state: the monitor's first lock reading did not return within its bound`, `lock_state: a poll's lock reading has been in flight longer than its bound`, `lock_on_end: the lock reading at a session's start did not return within its bound` | `bound_ms=` and `caller=` |
| P2a: `lock_state: a lock reading has been in flight longer than its caller's bound` (`lock_state.rs:1883`), `lock_state: a lock reading did not return; read as nothing answered until one does` (`:1892`), `lock_state: a lock reading has been in flight past its ceiling` (`:1800`), `lock_state: this kind's lock readings past their ceiling are at their cap` (`:1789`), and at INFO `lock_state: a lock reading past its ceiling returned` (`:1863`) | `caller=`; `bound_ms=` past a bound; `after_ms=` and `parked=` past a ceiling; `parked=` and `stale_ms=` at the cap |
| P2a's kill switch: `lock_state: each kind of lock reading shares one reading in flight`, `lock_state: every lock reading is a reading of its own, as before P2a (the kill switch)` (`lock_state.rs:529`, `:531`) | `lock_one_flight=` and `from_env=` |

### The guard

Every raw probe is private to `lock_state`, in its module `win` (`lock_state.rs:1076`,
`:1150`), and so are the pure functions that read their answers (`classify`, `classify_session_flags`,
`lock_state.rs:158`, `:193`), so the compiler holds every path to them. A test,
`no_code_outside_lock_state_reads_a_raw_probe` (`:4188`), reads every source file of the crate but `lock_state.rs`,
and each file a `#[path]` or an `include!` pulls in from outside `src`, with comments left out, and fails on the name
of a raw probe, of the WTS session query or of its session flags anywhere in them. A `//` or a `/*` inside a string
or a character literal starts no comment (`the_guard_reads_a_comment_only_outside_a_literal`, `lock_state.rs:4147`).
It stops at a line it cannot read that way: an attribute that names a `path =` other than `#[path = "…"]`, read
whole on every line `cargo fmt` wraps it on (`logical_lines`, `lock_state.rs:3917`), whatever whitespace stands
between its `#`, `!` and `[`, or an `include!`, with any of its brackets, of anything but a literal path or a
generated one (`the_guard_reads_each_file_a_line_pulls_in_or_stops`, `lock_state.rs:4074`). An attribute still open
at the end of a file stops it too. The crate's sources hold no `include!` today. It has no allowlist.

### The kill switch: `lock_from_session` (D4)

- **The key:** `lock_from_session`, a tribool on `AgentConfig` (`crates/agent-core/src/config.rs:1698`). Unset
  or `true` reads the session's own state first; `false` gives each caller the reading it had before. On the config
  surface: remote desktop, advanced, live (`crates/agent-core/src/config_surface.rs:1910`).
- **Set at the device, as `lock_on_end` is, never pushed.** It is not on the server's pushable list, and a test pins
  that (`crates/remote_control/src/models.rs:10886`). It is not on the person socket's list. On the daemon's own
  endpoint only the console person may set it, as for `lock_on_end` (`crates/localapi/src/lib.rs:3748`).
- **`ROOMLERD_LOCK_FROM_SESSION` wins when set** (`0`, `false`, `no` or `off` switch it off). One pure function resolves
  the switch: the variable, then the key, then on (`from_session_setting`, `lock_state.rs:462`). The variable
  is read directly at each seed, not through the config bridge, whose values are read once at start, so a set made
  since never reads stale. It reaches only a process whose own environment carries it: on Windows a per-user worker
  does not inherit the service's environment (#3814), so the key is what a lab or field read sets.
- **Live.** The start seeds it (`app.rs:5477`), and a local `ConfigSet` of the key re-seeds it
  (`localapi_state.rs:1755`). Only a set of that key does, by equality, as `files_dir`'s rule (#2886): a hand
  edit of the file is picked up at the next start, as every key's is. A change is logged (`adopt_from_session`,
  `lock_state.rs:474`).
- **Its reach:** each caller reads exactly what it read before (`Caller::before`, `lock_state.rs:354`): the
  input desktop's name for `lock_on_end`, keep busy, presence and every row of the monitor; WTS about the console
  session, then the name, for consent's notice; WTS about the console session alone for the cross-adapter trigger. The
  idle source stays presence's tracker: it is not the lock question.

### Tests

| Cell | Where | Shows |
|---|---|---|
| `the_session_s_own_state_answers_before_the_desktop_name` | `lock_state.rs:2303` | AC1: WTS answers first, `source=wts`, whatever the name would say |
| `the_desktop_name_answers_only_when_the_session_s_state_cannot` | `lock_state.rs:2333` | AC1: each fallback, `source=desktop` |
| `neither_answers_off_the_interactive_station_or_after_a_failed_probe` | `lock_state.rs:2359` | AC1, D3: `source=none` |
| `wts_is_asked_about_the_session_the_device_shows` | `lock_state.rs:2463` | AC1: WTS is asked about the session the device shows, its own or, from session 0, the console's; no session to ask reads as no console, an own session it cannot read as unread |
| `under_the_switch_consent_asks_about_the_console_session` | `lock_state.rs:2506` | D4's reach: consent's notice and the cross-adapter trigger ask about the console session, as before |
| `the_kill_switch_gives_each_caller_the_reading_it_had`, `under_the_switch_every_row_reads_the_desktop_name` | `lock_state.rs:2412`, `:2788` | D4's reach |
| `the_switch_reads_the_environment_then_the_device_then_on` | `lock_state.rs:2547` | D4, D6: each switch's variable and key, every row |
| `the_system_arm_never_holds_and_its_chip_reads_the_lock_alone`, `an_edge_of_either_reading_keyframes_in_both_arms`, `a_request_refused_on_a_secure_desktop_is_decided_again_when_it_is_gone`, `the_monitor_reads_what_presence_reads` | `lock_state.rs:2697`, `:2716`, `:2742`, `:2762` | D1's rows |
| `the_monitor_s_first_read_runs_off_the_runtime_s_threads`, `a_poll_s_reading_runs_off_the_runtime_s_threads` | `lock_state.rs:2890`, `:2899` | no reading on a runtime thread: a stand-in probe waits at a gate only a task on a one-thread runtime opens |
| `a_reading_that_panics_is_a_failed_probe_and_the_monitor_goes_on`, `a_failed_reading_is_the_probe_error_row` | `lock_state.rs:2909`, `:2946` | D1 for a reading whose probe panicked |
| `a_first_read_past_its_bound_starts_the_monitor_on_a_failed_probe`, `a_poll_s_read_past_its_bound_warns_once_and_the_poll_waits_for_it` | `lock_state.rs:2970`, `:3025` | the bound: a first read past it starts the monitor on a failed probe's row with one WARN, and a poll takes that read's answer once it returns (P2a); a poll's read past it WARNs once and the poll waits on, with no second read |
| `slow_reads_in_a_row_warn_once_and_a_read_in_time_ends_the_run` | `lock_state.rs:3086` | the slow-read WARN, once per run of slow reads: a second poll in a row whose read is past the bound says nothing, and a read that ends within the bound ends the run |
| `a_probe_that_keeps_panicking_is_read_again_only_after_a_wait` | `lock_state.rs:3143` | after a read whose probe panicked the next waits, the row stays a failed probe's, and the run WARNs once |
| `lock_edge_fires_on_either_reading` | `encode/kf_policy.rs:451` | D1 row 7c in the FFmpeg pump's gate |
| `auto_finds_a_lock_a_secure_desktop_or_a_lock_it_cannot_read` | `lock_on_end.rs:629` | D3, D5 for `auto` |
| `keep_busy_s_moves_alone_leave_the_console_unattended` | `lock_on_end.rs:649` | AC3 |
| `auto_s_start_reads_the_lock_off_the_runtime_s_threads`, `a_sessions_start_is_taken_once` | `lock_on_end.rs:830`, `:779` | `auto`'s reading at a session's start off Windows (`read_off_runtime`), off the runtime's threads and nothing under `never` or `always`; taken once by the session's start |
| `auto_s_start_reading_past_its_bound_is_nothing_answered` | `lock_on_end.rs:876` | the bound off Windows: `auto`'s reading past it is nothing answered, so `auto` locks at the end, with one WARN |
| `keep_busy_waits_on_a_lock_or_a_secure_desktop`, `keep_busy_waits_when_nothing_answers` | `keep_busy/host_win.rs:193`, `:210` | D3, D5 for keep busy |
| `a_lock_a_secure_desktop_or_no_answer_reads_locked` | `presence.rs:674` | D3, D5 for presence |
| `no_code_outside_lock_state_reads_a_raw_probe` | `lock_state.rs:4188` | AC2: the guard |
| `the_guard_reads_a_comment_only_outside_a_literal` | `lock_state.rs:4147` | AC2: the guard's reader of comments, strings and `#[path]` |
| `the_guard_reads_each_file_a_line_pulls_in_or_stops` | `lock_state.rs:4074` | AC2: each file a `#[path]` or an `include!` (any of its brackets) pulls in, an attribute read whole on the lines `cargo fmt` wraps it on, whatever whitespace stands between its `#`, `!` and `[`, and a stop at a line the guard cannot read that way or at an attribute still open at the end |
| `off_windows_the_monitor_reads_nothing` | `lock_state.rs:2814` | AC6: off Windows the monitor reads nothing |
| `config_set_lock_from_session_is_live_and_no_other_set_moves_it` | `agents/roomlerd/src/localapi_state.rs:4755` | D4: live, and only a set of the key moves it |
| `lock_from_session_set_echo_clear` | `crates/agent-core/src/config_surface.rs:3997` | D4: the key on the surface |
| `only_the_console_user_sets_how_the_lock_is_read` | `crates/localapi/src/lib.rs:13234` | D4, D6: the console gate, for both keys |
| `each_caller_is_a_kind_of_its_own`, `a_read_past_its_bound_reads_as_nothing_answered` | `lock_state.rs:3222`, `:3241` | AC8: a kind per caller; a caller past its bound, or after a read whose probe panicked, reads nothing answered (`source=none`) |
| `a_wts_that_does_not_answer_leaves_one_read_in_flight_per_kind` | `lock_state.rs:3257` | AC8: eight monitors, eight callers on threads and eight on the runtime, on a stand-in that never answers: one probe entry per kind, and each caller answered within its bound |
| `joiners_take_the_answer_of_the_one_read_in_flight` | `lock_state.rs:3379` | AC8: callers that join a read take its one answer from one probe entry, and none fails; two monitors of different arms that join one read each hold as their own arm does (D1) |
| `a_read_that_panics_answers_failed_to_every_joiner_and_frees_its_slot` | `lock_state.rs:3472` | a read whose probe panics: every joiner reads failed, the kind's slot clears, and the next read starts a new one |
| `a_read_that_never_returns_does_not_wedge_its_kind` | `lock_state.rs:3550` | AC8, D6: a first read that never returns; past the ceiling a read answers again, with the stuck read parked and the probe entered twice, and a monitor whose first read never returned has its polls move again; a parked read that returns frees its place |
| `stale_reads_stop_at_the_cap` | `lock_state.rs:3631` | D6: with `STALE_CAP` reads parked and the kind's own read past its ceiling, a read starts nothing and answers at once, said once per run; when one returns, the next read starts one |
| `with_the_switch_off_every_read_is_its_own` | `lock_state.rs:3698` | D6's kill switch: a read asked on a thread runs on that thread, as long as it takes, and makes none; reads on the runtime each enter the probe, none joined, each bounded |
| `many_auto_reads_leave_one_read_in_flight` | `lock_on_end.rs:920` | AC8 for `auto` on Windows: eight session starts, one probe entry, each nothing answered within its bound with one WARN; nothing read under `never` or `always` |
| `consent_s_notice_waits_off_the_signalling_loop_s_thread` | `signaling.rs:9973` | consent's notice on a task of its own: the call returns while its read waits at a gate only a task on the runtime opens, and the notice follows; no notice after a read past its bound, a panicked read, or a console that reads unlocked |
| `config_set_lock_one_flight_is_live_and_no_other_set_moves_it` | `agents/roomlerd/src/localapi_state.rs:4836` | D6: live, and only a set of the key moves it |
| `lock_one_flight_set_echo_clear` | `crates/agent-core/src/config_surface.rs:4019` | D6: the key on the surface |

The callers' cells read stand-ins of each source (`lock_state::stand_in`, `lock_state.rs:1979`), never a
live probe.

## Phases

| Phase | What | Kill switch |
|---|---|---|
| P1 | One PR: the function, the callers, the guard, the idle source, the source on every decision line, the kill switch, and the docs (`docs/remote-control.md` §5.1d) | `lock_from_session` (the device's own key; `ROOMLERD_LOCK_FROM_SESSION` wins) |
| P2 | P2a, one PR: each kind of lock read has one read in flight in the process, joined and bounded, with a ceiling and a cap for a read that never returns (AC8, D6), and the docs. Then the field reads, AC4, AC5 and AC8, on an agent release that carries P1 and P2a | `lock_from_session` for the reading, as P1's; `lock_one_flight` for P2a's reads (the device's own key; `ROOMLERD_LOCK_ONE_FLIGHT` wins): off, the reads are as before P2a |

## Acceptance criteria

- [ ] **AC1:** On Windows one function answers the lock question: WTS first, the desktop name only when WTS cannot
  answer, with its source in the answer. Unit cells cover locked, unlocked, unknown and each fallback, on a stand-in.
- [ ] **AC2:** Every caller in the caller table that asks the lock question reads that function, and the guard test
  fails on a raw probe called outside `lock_state` (shown red on a planted call).
- [ ] **AC3:** `auto`'s idle reading leaves out the agent's own input: a unit cell where keep busy's moves alone leave
  the console unattended.
- [ ] **AC4:** Field, on two Windows 11 hosts on different builds, with the console locked and then unlocked: the
  decision lines of `lock_on_end`, keep busy and display match name `source=wts` and the state the console is in.
  Read from the decision lines only.
- [ ] **AC5:** The kill switch restores today's reading on one device, read from the same lines.
- [ ] **AC6:** macOS and Linux: today's tests hold, unchanged.
- [ ] **AC7:** Docs: the lock-state section with the caller table (mermaid, `file:line` anchors) and a
  `docs/README.md` row.
- [ ] **AC8:** A WTS that does not answer leaves at most one read of each kind in flight across sessions, and at most
  two stale ones (in flight past 30 s). A read that finds a fresh one of its kind joins it and takes its answer within
  its own bound. A read past the cap answers at once as past its bound. A stuck read never stops later reads: a kind
  stops reading only while all three of its reads are stuck, and reads again as soon as one returns. Unit cells cover
  a stand-in that never answers and one whose first read never returns.

## Decisions

- **D1, the capture path's monitor.** Ruled: the monitor carries both readings, and each consumer reads the row its
  question needs (the monitor's table above). In a User worker the overlay and the input hold read "the console
  locked, or input not on its desktop", and a probe error stays locked, so input never goes blind. The SystemContext
  arm holds nothing, as before. The keyframe edges follow either reading, in both arms, so one lock or unlock can log
  two `lock_state: transition observed` lines and force two keyframes about one poll apart, when WTS and the input
  desktop flip on different polls; that is not a flap. The chip in a User worker is
  what holds it; under SystemContext it is the console's lock alone, since a UAC prompt is no lock and the viewer sees
  the prompt. Display match's re-decision comes at the falling edge of what presence reads, in both arms, so a request
  is decided again on the question that refused it; this row was corrected before P1's code from the lock question's
  edge, because a wait must end on the edge of the question that began it. Off Windows the monitor reads nothing.
  Under the kill switch every row reads the input desktop's name.
- **D2, event-driven state.** Ruled: later, not P1. The query stays the check, and each read asks it. The
  session-change events land in the service process while every reader lives in the worker, a per-user install has
  no service, and a cache fed by events is wrong until the next event when one is missed. A sketch for later: the
  supervisor forwards lock and unlock to its worker, the worker keeps the last event, and the query stays the check on
  each read. No phase is opened for it.
- **D3, when neither source can answer.** Ruled. The input desktop's name cannot answer from a process off the
  interactive window station (FR-34 P3b), or when `OpenInputDesktop` fails with an error other than access denied;
  access denied stays locked (`source=desktop`). When neither answers (`source=none`): `auto` locks; keep busy waits
  as `locked` (it runs in a worker, in a session that is not 0, which is the session it shows, so no reading there
  says no session is on the console); display match refuses, as locked; consent shows no notice, since it is advisory; the cross-adapter
  trigger waits, in its own words; the monitor in a User worker holds on its desktop reading, and under SystemContext
  holds nothing while its keyframe edges still follow the desktop reading. The secure-desktop question (D5) reads this
  process's own input desktop on any window station, as before FR-164: off `WinSta0` a good probe never sees a secure
  desktop, and a failed probe reads as one. Off Windows nothing changes.
- **D4, the kill switch.** Ruled: `lock_from_session`, a device-only live tribool, set at the device as `lock_on_end`
  is, never pushed, and set on the daemon's own endpoint only by the console person (the console gate, as
  `lock_on_end`'s). The variable wins and is read directly, not through the config bridge, and only a set of the key
  re-seeds the switch (#2886's rule). Its reach is each caller's reading before FR-164; the idle source stays
  presence's tracker. No server, UI or remote-control model change.
- **D5, the callers that ask both questions.** Ruled: two functions. `console_lock(caller)` for the lock question
  (consent, the cross-adapter trigger); `console_lock_or_secure_desktop(caller)` for keep busy, presence (and through
  it display match) and `lock_on_end`, each keeping its documented meaning, "locked, or on the secure desktop", with
  the lock part from the session's own state and the input desktop read only when the console reads unlocked. Every
  raw probe is private, and the guard has no allowlist.
- **D6, a read that finds one of its kind in flight, and a read that never returns (P2a).** Ruled: a read that finds
  a fresh one of its kind in flight joins it and takes its answer within its own bound, rather than answering failed
  at once as AC8 first read. A slow WTS then costs each caller its own bound at most, and a poll keeps its row instead
  of reading failed, which in a User worker would hold input. A read in flight past `STALE` (30 s) takes no more
  joiners, and the next read of its kind starts another, so one stuck call holds its kind up no longer than `STALE`;
  at most `STALE_CAP` (2) such reads stay parked per kind, and a read past that cap answers at once as past its
  bound. The thread bound stays 1 + `STALE_CAP` per kind. A kind stops reading only while all of its 1 + `STALE_CAP`
  reads are stuck, and it reads again as soon as any of them returns. The kill switch is `lock_one_flight`, a
  device-only live tribool set as `lock_from_session` is (D4): never pushed, set on the daemon's own endpoint only by
  the console person, `ROOMLERD_LOCK_ONE_FLIGHT` wins, and like `lock_from_session` it is read directly, not through
  the config bridge, whose values are read once at the start. Off, the reads are as before P2a: a read asked on a
  thread runs on that thread, as long as it takes, and makes none; the monitor's, `auto`'s and consent's each run on
  a thread of their own and are waited for their bound. Consent's, which read on the signalling loop's own thread
  before, keeps its task either way.

## Out of scope

- Unlocking remotely, and capturing the lock screen (FR-34's).
- `lock_on_end`'s policies and its default (`never`).
- Privacy mode (FR-99).
- Lock detection off Windows beyond today's.
- Event-driven lock state (D2).
- The desktop question's own callers: the code that binds capture and input to the input desktop.

## Related

FR-34 (#917: the consent notice, and the WTS probe), FR-92 (#1942: keep busy), FR-108 (#2322: display match and
presence), FR-99 (#2091: `lock_on_end`), FR-97 P2d-1 (a Mac's lock hint), FR-135 R17 (the cross-adapter trigger).

## Field log

Open read for P2: what WTS reports as the lock state of a session that shows the logon screen with nobody signed in,
as the console session does on a client edition once a Remote Desktop connection has moved the person's session off
it. A service install's worker sits in the console session and asks about that session then; locked, unlocked and
unknown each read as the caller table says, and P2 reads which one Windows gives.

The reads a WTS that does not answer leaves parked, for P2 (AC8). Before P2a nothing capped them across session
starts: while WTS did not answer, each session's start could leave up to three threads of the blocking pool parked
(the monitor's first read past its bound, the poll's read after it, which the session's end left in flight, and
`auto`'s read past its bound), and display match's presence reads (`display_match.rs:1701`) parked threads the same
way, each through `spawn_blocking`: the 250 ms watcher's (`peer.rs:1604`) and a viewer's request's (`peer.rs:11556`,
`:11571`). P2a gives each kind of lock read one read in flight in the process, which every caller of that kind joins
and waits for its own bound at most, with a ceiling for a read that never returns and a cap on the parked ones (the
design's bound paragraph, D6). A WTS that never answers so leaves at most 1 + `STALE_CAP` reads in flight per kind,
whatever the number of sessions, and display match's `spawn_blocking` threads (the mode switch) each wait the bound
at most. AC8 stays open until it is read in the field.

| Date | Version | Read | Result |
|---|---|---|---|
