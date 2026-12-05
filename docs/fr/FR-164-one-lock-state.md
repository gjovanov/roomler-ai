# FR-164: One lock state — every part of the agent reads the console's lock from the session's own lock state

**Issue:** [#4853](https://github.com/gjovanov/roomler-ai/issues/4853) · **Status:** claimed with #4853. P1 (one PR:
the function, the callers, the guard, the idle source, the source on every decision line, the kill switch and the docs)
is built on `fr164-one-lock-state`. P2, the field reads, follows on an agent release that carries P1.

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

`console_lock(caller)` (`agents/roomlerd/src/lock_state.rs:515`) answers the lock question for every
caller. Its precedence is one pure function over stand-ins, `answer` (`:469`):

1. **The session's own state first.** WTS's lock state for the session the device shows (`win::session_lock_probe`,
   `lock_state.rs:978`), whatever this process's window station. One pure function picks that session,
   `session_to_ask` (`lock_state.rs:395`), over the daemon's one definition, `localapi::screen_session`
   (`crates/localapi/src/lib.rs:2826`): this process's own session when it is not session 0, else the console's.
   Locked or unlocked is the answer, `source=wts`.
2. **The input desktop's name only when WTS cannot answer:** no session to ask (this process's own session could not
   be read, or a daemon in session 0 finds no session on the console), a failed query, or a state WTS reports as
   unknown. The name answers in its place only where it can (D3): this process is on the interactive window
   station (`win::on_interactive_station`, `lock_state.rs:943`), and the probe did not fail (`Desktop::says`,
   `:581`). A refusal to open the input desktop still reads locked. The answer says `source=desktop`.
3. **Otherwise no answer** (`ConsoleLock::neither`, `lock_state.rs:266`): `source=none`, and each caller acts by its own
   rule (D3, the caller table's last column).

The answer, `ConsoleLock` (`lock_state.rs:230`), carries the state and its source (`LockSource`,
`:188`), and the words a decision line prints.

**The desktop question keeps its probe** (D5). Three callers ask "locked, or is input on a desktop this process cannot
reach", by their own documentation: keep busy, presence (and through it display match) and `lock_on_end`'s `auto`.
They read `console_lock_or_secure_desktop(caller)` (`lock_state.rs:678`): the lock from `console_lock`, and the input
desktop's name only when the console reads unlocked from the session's own state. A UAC prompt or Ctrl+Alt+Del then
reads `secure_desktop`, `source=desktop`. The input desktop is read at most once for both questions.

**The capture path's monitor carries both readings** (D1). Each poll is an `Observed` (`lock_state.rs:701`): the
desktop question as it always read it, and the lock question. Each consumer reads the row its own question needs (the
monitor's table below).

**Off Windows** the session's own state is a Mac's lock hint, read through the same function
(`nowin::session_lock_probe`, `lock_state.rs:1051`, FR-97 P2d-1); Linux answers nothing there, and its callers read
logind themselves, as before. The monitor reads nothing off Windows (`observe`, `:797`), so a Mac's hint
never paints the overlay or holds input (`docs/remote-control.md` §5.1d).

### The caller table

Every caller that asks "is the console locked": what its own documentation says it asks, what it read before FR-164
(what the kill switch gives back), and what it does when neither source answers (`source=none`, D3).

| Caller | Reads at | Its question | Before FR-164 | Now | `source=none` |
|---|---|---|---|---|---|
| `lock_on_end`'s `auto` (FR-99) | `lock_on_end.rs:413`, through presence (`presence.rs:519`) | locked or on the secure desktop (`lock_on_end.rs:49`), and nobody at the computer | the input desktop's name; the raw idle clock | `console_lock_or_secure_desktop`; the idle from presence's tracker (`found_from`, `lock_on_end.rs:366`) | read as locked, so the end locks; the line says `lock=unknown source=none` |
| keep busy's gate (FR-92) | `keep_busy/host_win.rs:88` | the lock screen or a secure desktop (`keep_busy/host_win.rs:84`) | the input desktop's name | `console_lock_or_secure_desktop` (`session_of`, `keep_busy/host_win.rs:50`) | waits as `locked` |
| presence's sampler (FR-108) | `presence.rs:345` | the secure desktop is up: locked, or the logon screen (`presence.rs:18`, `:72`) | the input desktop's name | `console_lock_or_secure_desktop` | `Locked` (`decided`, `presence.rs:504`); the tracker records no lock (`lock_seen`, `:363`) |
| display match (FR-108) | through presence (`display_match.rs:1700`) | presence's | presence's | presence's | refuses as `locked`, and waits for the unlock |
| consent's notice, `rc:consent.pending{host_locked}` (FR-34) | `signaling.rs:5772` | the console is locked | WTS about the console session, then the input desktop's name (FR-34 P3b) | `console_lock` | no notice: it is advisory |
| the cross-adapter trigger (FR-135 R17) | `system_context/gpu_cross.rs:435` | the console is locked, then its own desktop question | WTS about the console session alone | `console_lock`, then its own desktop question, unchanged | waits, in its own words: `the console's lock cannot be read (source=none)` |
| the capture path's monitor (M3's Z-path) | `lock_state.rs:1177`, started at `peer.rs:1191` | both questions, a row each (D1) | the input desktop's name | both readings, in `Observed` | a User worker holds on its desktop reading (a probe error stays locked); the SystemContext arm holds nothing and shows no chip |

Every caller that asks WTS now asks it about the session the device shows. Under the kill switch consent's notice and
the cross-adapter trigger ask it about the console session again, as they did before FR-164 (`Reading::asks`,
`lock_state.rs:366`).

Not callers: the code that binds capture and input to the input desktop asks the desktop question through
`win_service::desktop`, never through `lock_state`: `system_context/desktop_rebind.rs`, `system_context/capture_pump.rs`,
the cross-adapter child's own bind, and the capture smoke test. Off Windows the lock hints (`lock_state::locked_hint`,
`keep_busy::mac_screen_locked`, logind in `lock_on_end`'s Linux arm and in keep busy's Linux hosts) stay as they are.

### The monitor's rows (D1)

| Row | Reads | User worker | SystemContext arm | Where |
|---|---|---|---|---|
| 7a the "Host locked" overlay | `Observed::holds` (`lock_state.rs:716`) | the console locked, or input not on its desktop, a failed probe included | never: its capture follows the input desktop | `peer.rs:3142`, `:4925` |
| 7b the input hold | `holds` | the same | never: its input follows the input desktop | `peer.rs:10980`; its first line names `source=` (`:10993`) |
| 7c keyframe edges | `keyframe_edge` (`lock_state.rs:748`) | an edge of either reading | an edge of either reading | `peer.rs:3138`, `:4921`, `:9477` (`encode/kf_policy.rs:233`) |
| 7d `rc:host_locked`, the viewer's chip | `chip` (`lock_state.rs:723`) | what holds it | the console's lock alone | `peer.rs:1484`, `:1488` |
| 7e display match's re-decision | `presence_released_since` (`lock_state.rs:764`) | the falling edge of what presence reads: the console locked, or input not on this worker's desktop | the same | `peer.rs:1496`, `display_match.rs:1619` |

The arm is read inside `lock_state` (`system_arm`, `lock_state.rs:781`), as `peer.rs` reads it. The
monitor's lines keep their words and fields, and add `console=` and `source=` (`lock_state: monitor starting`,
`lock_state.rs:1225`; `lock_state: transition observed`, `:1275`).

**The one visible change:** under SystemContext a UAC prompt no longer shows the locked chip. The viewer sees the
prompt itself, as before.

**The monitor's and `auto`'s readings: off the runtime's threads, and bounded.** Each of the monitor's reads, the
first one included, runs through `spawn_blocking` (`spawn_read`, `lock_state.rs:1328`): the first under the bound
(`lock_state.rs:1207`), and a poll's through `read_off_runtime` (`lock_state.rs:1294`). A read asks WTS, a call
into the session manager that can answer slowly while sessions change, and a runtime worker thread must not wait on
it. A read whose probe panics reads as a failed probe, D1's row for a probe error (`failed_read`,
`lock_state.rs:838`), with one WARN for a run of them, and the monitor goes on. After a read whose probe panicked
the next waits `AFTER_A_PANIC`, 30 s (`lock_state.rs:101`), so a probe that keeps panicking does not panic at
every poll; the row stays a failed probe's meanwhile. `lock_on_end`'s `auto` reads the same way at a session's
start: the signalling loop awaits the reading before the session goes live (`read_start`, `lock_on_end.rs:259`;
`signaling.rs:6204`), and the session's start takes it and records the decision synchronously (`session_started`,
`lock_on_end.rs:344`), so no end can come between the reading and the record.

A session's start so awaits two readings inside the signalling loop, the monitor's first read
(`lock_state.rs:1207`) and `auto`'s (`lock_on_end.rs:219`), and each waits `READ_BOUND`, 5 s, at most
(`lock_state.rs:96`). Past it the monitor starts on a failed probe's row and its next poll reads again, and
`auto` reads nothing answered, so it locks at the end. Each logs one WARN that names the bound and the caller, and
the read is left to finish on its own: nothing waits on it. A poll's read in flight past the bound logs a WARN, once
per run of slow reads (a read that ends within its bound ends the run, a panicked one too), and the poll waits on for
it; it starts no second read. Consent's notice still reads on the signalling loop's own thread,
as it did before FR-164 (`signaling.rs:5772`).

### A person's idle time (AC3)

`auto`'s "nobody at the computer" is presence's tracker: no person's input for `UNATTENDED_AFTER` (`unattended`,
`lock_on_end.rs:378`). The tracker leaves out the controller's injected input and keep busy's own moves
(`Tracker::observe`, `presence.rs:126`), so neither counts as a person's. Presence starts before
keep busy when the daemon starts (`app.rs:5478`), so the tracker's first reading, which it counts as a
person's, comes before any move of keep busy's. No person's input known is never an empty chair, as before.

### Each decision line names its source

| Line | Adds |
|---|---|
| `lock_on_end: decided at the session's start` (`lock_on_end.rs:356`) | `lock=` (`locked`, `secure_desktop`, `unlocked` or `unknown`) and `source=` (`wts`, `desktop`, `hint` or `none`); `-` for a policy that reads nothing |
| `keep-busy: state` (`keep_busy/mod.rs:709`) | `lock=` and `source=` from the gate's last reading |
| `display-match: not switched`, `display-match: switched host display mode`, `display-match: the screen is handed back` (`display_match.rs:1432`, `:1445`, `:1692`) | `lock=` and `source=` of presence's reading; `-` when the decision read none |
| consent's `consent prompt on a LOCKED host` (`signaling.rs:5772`) | `source=` |
| the cross-adapter trigger's wait (`gpu_cross.rs:435`) | `(source=wts)` or `(source=desktop)` in its words, and `(source=none)` when neither answered |
| `lock_state: monitor starting`, `lock_state: transition observed` | `console=` and `source=` |
| `input: lock_state=Locked — suppressing input` | `source=` |
| new: `lock_state: the monitor's first lock reading did not return within its bound`, `lock_state: a poll's lock reading has been in flight longer than its bound`, `lock_on_end: the lock reading at a session's start did not return within its bound` | `bound_ms=` and `caller=` |

### The guard

Every raw probe is private to `lock_state`, in its module `win` (`lock_state.rs:904`,
`:978`), and so are the pure functions that read their answers (`classify`, `classify_session_flags`,
`lock_state.rs:141`, `:176`), so the compiler holds every path to them. A test,
`no_code_outside_lock_state_reads_a_raw_probe` (`:2940`), reads every source file of the crate but `lock_state.rs`,
and each file a `#[path]` or an `include!` pulls in from outside `src`, with comments left out, and fails on the name
of a raw probe, of the WTS session query or of its session flags anywhere in them. A `//` or a `/*` inside a string
or a character literal starts no comment (`the_guard_reads_a_comment_only_outside_a_literal`, `lock_state.rs:2899`).
It stops at a line it cannot read that way: an attribute that names a `path =` other than `#[path = "…"]`, read
whole on every line `cargo fmt` wraps it on (`logical_lines`, `lock_state.rs:2669`), whatever whitespace stands
between its `#`, `!` and `[`, or an `include!`, with any of its brackets, of anything but a literal path or a
generated one (`the_guard_reads_each_file_a_line_pulls_in_or_stops`, `lock_state.rs:2826`). An attribute still open
at the end of a file stops it too. The crate's sources hold no `include!` today. It has no allowlist.

### The kill switch: `lock_from_session` (D4)

- **The key:** `lock_from_session`, a tribool on `AgentConfig` (`crates/agent-core/src/config.rs:1698`). Unset
  or `true` reads the session's own state first; `false` gives each caller the reading it had before. On the config
  surface: remote desktop, advanced, live (`crates/agent-core/src/config_surface.rs:1910`).
- **Set at the device, as `lock_on_end` is, never pushed.** It is not on the server's pushable list, and a test pins
  that (`crates/remote_control/src/models.rs:10886`). It is not on the person socket's list. On the daemon's own
  endpoint only the console person may set it, as for `lock_on_end` (`crates/localapi/src/lib.rs:3748`).
- **`ROOMLERD_LOCK_FROM_SESSION` wins when set** (`0`, `false`, `no` or `off` switch it off). One pure function resolves
  the switch: the variable, then the key, then on (`from_session_setting`, `lock_state.rs:419`). The variable
  is read directly at each seed, not through the config bridge, whose values are read once at start, so a set made
  since never reads stale. It reaches only a process whose own environment carries it: on Windows a per-user worker
  does not inherit the service's environment (#3814), so the key is what a lab or field read sets.
- **Live.** The start seeds it (`app.rs:5473`), and a local `ConfigSet` of the key re-seeds it
  (`localapi_state.rs:1752`). Only a set of that key does, by equality, as `files_dir`'s rule (#2886): a hand
  edit of the file is picked up at the next start, as every key's is. A change is logged (`adopt_from_session`,
  `lock_state.rs:431`).
- **Its reach:** each caller reads exactly what it read before (`Caller::before`, `lock_state.rs:328`): the
  input desktop's name for `lock_on_end`, keep busy, presence and every row of the monitor; WTS about the console
  session, then the name, for consent's notice; WTS about the console session alone for the cross-adapter trigger. The
  idle source stays presence's tracker: it is not the lock question.

### Tests

| Cell | Where | Shows |
|---|---|---|
| `the_session_s_own_state_answers_before_the_desktop_name` | `lock_state.rs:1650` | AC1: WTS answers first, `source=wts`, whatever the name would say |
| `the_desktop_name_answers_only_when_the_session_s_state_cannot` | `lock_state.rs:1680` | AC1: each fallback, `source=desktop` |
| `neither_answers_off_the_interactive_station_or_after_a_failed_probe` | `lock_state.rs:1706` | AC1, D3: `source=none` |
| `wts_is_asked_about_the_session_the_device_shows` | `lock_state.rs:1810` | AC1: WTS is asked about the session the device shows, its own or, from session 0, the console's; no session to ask reads as no console, an own session it cannot read as unread |
| `under_the_switch_consent_asks_about_the_console_session` | `lock_state.rs:1853` | D4's reach: consent's notice and the cross-adapter trigger ask about the console session, as before |
| `the_kill_switch_gives_each_caller_the_reading_it_had`, `under_the_switch_every_row_reads_the_desktop_name` | `lock_state.rs:1759`, `:2128` | D4's reach |
| `the_switch_reads_the_environment_then_the_device_then_on` | `lock_state.rs:1893` | D4: the variable and the key, every row |
| `the_system_arm_never_holds_and_its_chip_reads_the_lock_alone`, `an_edge_of_either_reading_keyframes_in_both_arms`, `a_request_refused_on_a_secure_desktop_is_decided_again_when_it_is_gone`, `the_monitor_reads_what_presence_reads` | `lock_state.rs:2037`, `:2056`, `:2082`, `:2102` | D1's rows |
| `the_monitor_s_first_read_runs_off_the_runtime_s_threads`, `a_poll_s_reading_runs_off_the_runtime_s_threads` | `lock_state.rs:2228`, `:2237` | no reading on a runtime thread: a stand-in probe waits at a gate only a task on a one-thread runtime opens |
| `a_reading_that_panics_is_a_failed_probe_and_the_monitor_goes_on`, `a_failed_reading_is_the_probe_error_row` | `lock_state.rs:2247`, `:2283` | D1 for a reading whose probe panicked |
| `a_first_read_past_its_bound_starts_the_monitor_on_a_failed_probe`, `a_poll_s_read_past_its_bound_warns_once_and_the_poll_waits_for_it` | `lock_state.rs:2306`, `:2361` | the bound: a first read past it starts the monitor on a failed probe's row with one WARN, and the next poll reads again; a poll's read past it WARNs once and the poll waits on, with no second read |
| `slow_reads_in_a_row_warn_once_and_a_read_in_time_ends_the_run` | `lock_state.rs:2421` | the slow-read WARN, once per run of slow reads: a second poll in a row whose read is past the bound says nothing, and a read that ends within the bound ends the run |
| `a_probe_that_keeps_panicking_is_read_again_only_after_a_wait` | `lock_state.rs:2477` | after a read whose probe panicked the next waits, the row stays a failed probe's, and the run WARNs once |
| `lock_edge_fires_on_either_reading` | `encode/kf_policy.rs:451` | D1 row 7c in the FFmpeg pump's gate |
| `auto_finds_a_lock_a_secure_desktop_or_a_lock_it_cannot_read` | `lock_on_end.rs:553` | D3, D5 for `auto` |
| `keep_busy_s_moves_alone_leave_the_console_unattended` | `lock_on_end.rs:573` | AC3 |
| `auto_s_start_reads_the_lock_off_the_runtime_s_threads`, `a_sessions_start_is_taken_once` | `lock_on_end.rs:754`, `:703` | `auto`'s reading at a session's start, off the runtime's threads and nothing under `never` or `always`; taken once by the session's start |
| `auto_s_start_reading_past_its_bound_is_nothing_answered` | `lock_on_end.rs:800` | the bound: `auto`'s reading past it is nothing answered, so `auto` locks at the end, with one WARN |
| `keep_busy_waits_on_a_lock_or_a_secure_desktop`, `keep_busy_waits_when_nothing_answers` | `keep_busy/host_win.rs:193`, `:210` | D3, D5 for keep busy |
| `a_lock_a_secure_desktop_or_no_answer_reads_locked` | `presence.rs:648` | D3, D5 for presence |
| `no_code_outside_lock_state_reads_a_raw_probe` | `lock_state.rs:2940` | AC2: the guard |
| `the_guard_reads_a_comment_only_outside_a_literal` | `lock_state.rs:2899` | AC2: the guard's reader of comments, strings and `#[path]` |
| `the_guard_reads_each_file_a_line_pulls_in_or_stops` | `lock_state.rs:2826` | AC2: each file a `#[path]` or an `include!` (any of its brackets) pulls in, an attribute read whole on the lines `cargo fmt` wraps it on, whatever whitespace stands between its `#`, `!` and `[`, and a stop at a line the guard cannot read that way or at an attribute still open at the end |
| `off_windows_the_monitor_reads_nothing` | `lock_state.rs:2154` | AC6: off Windows the monitor reads nothing |
| `config_set_lock_from_session_is_live_and_no_other_set_moves_it` | `agents/roomlerd/src/localapi_state.rs:4747` | D4: live, and only a set of the key moves it |
| `lock_from_session_set_echo_clear` | `crates/agent-core/src/config_surface.rs:3982` | D4: the key on the surface |
| `only_the_console_user_sets_how_the_lock_is_read` | `crates/localapi/src/lib.rs:13216` | D4: the console gate |

The callers' cells read stand-ins of each source (`lock_state::stand_in`, `lock_state.rs:1366`), never a
live probe.

## Phases

| Phase | What | Kill switch |
|---|---|---|
| P1 | One PR: the function, the callers, the guard, the idle source, the source on every decision line, the kill switch, and the docs (`docs/remote-control.md` §5.1d) | `lock_from_session` (the device's own key; `ROOMLERD_LOCK_FROM_SESSION` wins) |
| P2 | The field reads, AC4 and AC5, on an agent release that carries P1; and a ceiling on the reads a WTS that does not answer leaves parked (the known limit in the field log, AC8) | the same |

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
- [ ] **AC8:** A WTS that does not answer leaves at most one read of each kind parked, across sessions: the monitor's,
  `auto`'s and display match's presence reads. A read that finds one of its kind in flight answers failed at once.
  Unit cells on a stand-in that never answers.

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

Known limit, for P2: nothing caps the reads that a WTS which does not answer leaves parked across session starts.
While it does not answer, each session's start can leave up to three threads of the blocking pool parked: the
monitor's first read past its bound, the poll's read after it, which the session's end leaves in flight, and
`auto`'s read past its bound. Display match's presence reads (`display_match.rs:1701`) park threads the same way,
each through `spawn_blocking`: the 250 ms watcher's (`peer.rs:1604`) and a viewer's request's (`peer.rs:11660`,
`:11675`). The daemon keeps tokio's default blocking pool, which other blocking work shares. The planned fix is a
process-wide in-flight flag per kind of read, so a read that finds one in flight answers failed at once; it covers
display match's presence reads too. It is P2's (the phase row above), and AC8 keeps the FR open until it holds.

| Date | Version | Read | Result |
|---|---|---|---|
