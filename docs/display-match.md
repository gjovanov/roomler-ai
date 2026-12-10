# Display match — the host's display follows the viewer, never on a screen someone is using

> **Status** (FR-108, [#2322](https://github.com/gjovanov/roomler-ai/issues/2322); spec:
> [`docs/fr/FR-108-display-follows-the-viewer.md`](fr/FR-108-display-follows-the-viewer.md))
>
> | Phase | What | State |
> |---|---|---|
> | rc.191 | the viewer asks; the agent switches the primary display to the largest mode inside the viewer's stage, and restores it when the session ends | shipped |
> | P1 | the device decides: its owner's `display_match`, and under `auto` whether someone is using the screen; every request answered | shipped (0.4.140); field-verified on Windows |
> | P1b | a locked host switches once unlocked with nobody at it; a person coming back gets their mode back | shipped (0.4.140); field-verified on Windows |
> | P2 | Linux virtual desktops: the desktop runs on Xorg with the dummy driver, which takes any mode, so the viewer's stage size becomes the mode exactly; restored at the end | shipped in 0.4.143 and field-verified on its released binary (FR-108 §8 row 14; the operator settled decision 4 on 2026-10-17) |
> | FR-97 P3e-2 | a person's own X11 display (a per-user install in an X11 session): the one active output switched to a mode it lists, presence from the X idle clock, a restore guard a crash cannot strand | shipped in 0.4.148 (#2623); its release check's pointer-clamp hand-back fixed (#2644) |
> | P1c | a recording holds the display ([#3467](https://github.com/gjovanov/roomler-ai/issues/3467)): a mode switched before it starts goes back first, and every request while it runs is refused `recording`, then decided again at its end | shipped in 0.4.201 and field-verified on its released binary on an X11 host (FR-108 §8 row 16; the operator settled decision 7 on 2026-11-05) ([below](#a-recording-holds-the-display-3467)) |
> | P1d | the controller's unlock is the machine's ([#2322](https://github.com/roomler/roomler-ai/issues/2322#issuecomment-7603445901)): step 1 says it, the person time on every decision line and the tracker's own line for each move it gives the person ([below](#the-controllers-unlock-seen-p1d)); steps 2–4 (the probe, the move attributed by its cause, the field) owed | step 1 built, not yet released |
> | P3–P4 | modes no monitor offers, several displays | not built |

## Why it exists, and what went wrong with it

Remote text is only crisp when the pixels run 1:1 end to end: the host renders at the size the viewer
shows it, the stream carries those pixels untouched, and the viewer paints them unscaled. RDP gets there by
changing the session's resolution. Display match is Roomler's equivalent: the viewer sends its stage size,
and the agent switches the host's primary display to the largest mode that fits inside it
([`display_match.rs:60`](../agents/roomlerd/src/display_match.rs#L60) `pick_display_mode`). The change is
temporary (`CDS_FULLSCREEN`), so even a crash gives the mode back.

The toggle has been **on by default** since 2026-08-02, and until FR-108 nothing asked who was sitting at the
screen. On 2026-10-16 a vmtest guest with its person at the console was switched from 1280×800 to
**640×480** for a whole session: a 1280×720 browser reports a 946×598 stage, and 800×600 is 2 px too tall
(FR-108 §8 row 2). On a machine someone is using, that takes their screen.

## The decision

```mermaid
sequenceDiagram
    participant V as Viewer
    participant A as Agent (worker)
    participant P as presence
    V->>A: rc:display-match {width, height} (on connect, and on toggle)
    A->>A: the owner's display_match
    alt never
        A-->>V: rc:display-match.state {on:false, refused:"disabled_on_device"}
    else a recording holds the display (P1c)
        A-->>V: {on:false, refused:"recording"} (decided again at its end)
    else always
        A->>A: switch to the largest mode inside the stage
        A-->>V: {on:true, mode:{w,h}}  or  {on:false, refused:"no_fitting_mode" | "switch_failed"}
    else auto
        A->>P: who is at the screen?
        alt locked
            A-->>V: {on:false, refused:"locked"}
        else a person within 5 minutes
            A-->>V: {on:false, refused:"attended"}
        else nobody for 5 minutes
            A->>A: switch
            A-->>V: {on:true, mode:{w,h}}
        end
    end
    Note over V,A: the session's end, or {enable:false}, restores the mode (only the session that applied it)
```

[`display_match.rs:1336`](../agents/roomlerd/src/display_match.rs#L1336) `may_switch` is the decision, pure and
unit-tested. [`display_match.rs:1381`](../agents/roomlerd/src/display_match.rs#L1381) `request_for` runs it,
switches, and logs rc.191's lines ("switched host display mode", "could not switch mode") as before. The
control-channel arm sends the answer ([`peer.rs:11458`](../agents/roomlerd/src/peer.rs#L11458)).

### The answers

Every request gets exactly one `rc:display-match.state`
([`display_match.rs:1730`](../agents/roomlerd/src/display_match.rs#L1730) `state_json`):

| `refused` | It means | The viewer says |
|---|---|---|
| — (`on: true`, `mode: {w, h}`) | the host runs at that mode for this session | "the host runs at W×H for this session" |
| `attended` | someone touched the keyboard or mouse in the last 5 minutes | "someone is using this computer" |
| `locked` | the secure desktop is up (locked, or the logon screen) | "the computer is locked; it switches once unlocked" (P1b) |
| `recording` | a recording, local or remote, holds the display: it is made at the display's own mode, so nothing switches under it. Decided again once it has stopped (P1c, [below](#a-recording-holds-the-display-3467)) | "a recording is running on this computer" |
| `disabled_on_device` | the owner set `display_match = never` | "this device's owner turned display match off" |
| `no_fitting_mode` | no mode the display offers fits inside the stage | "no display mode fits this window" |
| `switch_failed` | `ChangeDisplaySettingsExW` refused, or on Linux `xrandr` did, or on a Mac `CGDisplaySetDisplayMode` did | "the display could not be switched" |
| `unsupported` | neither a Windows host, a Linux virtual desktop on Xorg with the dummy driver (P2), a person's X11 display with one active output (FR-97 P3e-2), nor a Mac with one active display (FR-97 P2d-2b) | "this device can't switch its display" |

⚠️ An agent from before FR-108 answers nothing, and the viewer then shows the toggle as it always did. A word
this viewer does not know, from a newer agent, is shown as it came and never read as success
([`displayMatch.ts:39`](../ui/src/composables/displayMatch.ts#L39) `describeDisplayMatchRefusal`). The viewer
puts the answer under the toggle ([`RemoteControl.vue:4634`](../ui/src/views/remote/RemoteControl.vue#L4634)
`displayMatchSaid`).

⚠️ `attended` and `disabled_on_device` hand the screen back: a mode this session applied earlier is restored
([`display_match.rs:1373`](../agents/roomlerd/src/display_match.rs#L1373) `hands_the_screen_back`). `locked`
does not, because the worker cannot touch the secure desktop (below). `recording` does not either: the
recording's hold handed the screen back before its recorder launched (P1c).

## The owner's key

```sh
roomler config set display_match auto     # auto (default) | always | never
```

| Value | Display match switches |
|---|---|
| `auto` | only while nobody is using the screen |
| `always` | whenever a controller asks (rc.191's behaviour), for a machine its owner never sits at |
| `never` | never |

- **Device-owned:** set over the LocalAPI only by the person at the console
  ([`lib.rs:3773`](../crates/localapi/src/lib.rs#L3773), the `CONSOLE_PERSON_KEYS` entry since #2871), and absent from `DesiredConfig`, so a server cannot
  push it ([`models.rs:10916`](../crates/remote_control/src/models.rs#L10916)). A server that could set it could
  take every screen it reaches.
- **Read live** at every request ([`display_match.rs:1259`](../agents/roomlerd/src/display_match.rs#L1259)
  `set_device_policy`).
- ⚠️ A value this build does not know reads as `never`, the strictest, and never fails the config file
  ([`config.rs:2969`](../crates/agent-core/src/config.rs#L2969) `DisplayMatchPolicy`).

## Who is at the screen

"Nobody" means what FR-99's `lock_on_end = auto` means by it: no local input for **5 minutes**
(`lock_on_end::UNATTENDED_AFTER`). It is read FR-92's way, with no hook, no raw input and no key polling:
the session's idle clock, `GetLastInputInfo`.

That clock moves for every input, and FR-108's P0 measured both kinds moving it: the person's
(QMP on a vmtest guest) and the controller's injected moves. So
[`presence.rs:126`](../agents/roomlerd/src/presence.rs#L126) `observe` follows it and keeps the last move
**the machine does not explain**:

| Input | Noted by | On the clock as |
|---|---|---|
| the controller's injected events | the input arbiter ([`keep_busy/mod.rs:92`](../agents/roomlerd/src/keep_busy/mod.rs#L92) `note_remote_input`) | the machine's |
| keep busy's own pointer moves | keep busy's mover ([`keep_busy/mod.rs:103`](../agents/roomlerd/src/keep_busy/mod.rs#L103) `note_own_move`) | the machine's |
| the X server clamping the pointer into a smaller mode, during our own switch (FR-97) | each mode set's run ([`display_match.rs:651`](../agents/roomlerd/src/display_match.rs#L651) `own_switch_explains`) | the machine's |
| anything else | — | **a person's** |

A move within 250 ms of a machine input is that input
([`presence.rs:58`](../agents/roomlerd/src/presence.rs#L58) `MACHINE_SLACK_MS`). A sampler reads the clock
every 500 ms from the worker's start ([`presence.rs:480`](../agents/roomlerd/src/presence.rs#L480) `start`),
so a request mid-session still tells the controller's input from a person's.

- **Before the first reading nothing is known**, and an unknown is never read as an empty chair: the first
  reading counts as a person's.
- **The decision** ([`presence.rs:87`](../agents/roomlerd/src/presence.rs#L87) `decide`): locked wins over
  everything; a lock after the person's last input means away (P1b, below); otherwise a person's input
  inside the window is `attended`.
- **The source scan** ([`presence.rs:1128`](../agents/roomlerd/src/presence.rs#L1128)) fails the build on a
  hook, raw input or a keyboard poll in `presence.rs` or `display_match.rs`, FR-92's rule.

### Locked waits for the unlock (P1b)

P0 tried it: on the lock screen the worker's `ChangeDisplaySettingsExW` returns `-1`, and the screen stays as
it was. So a locked host answers `locked`, and the request waits
([`display_match.rs:1381`](../agents/roomlerd/src/display_match.rs#L1381) `request_for` keeps it per session).
An unattended office PC is usually locked, so this is the main path, not an edge.

At the session's unlock the device decides again
([`display_match.rs:1620`](../agents/roomlerd/src/display_match.rs#L1620) `on_unlock`, called from the
session's lock watcher, [`peer.rs:1498`](../agents/roomlerd/src/peer.rs#L1498)):

| Who unlocked it | What the clock shows | The answer |
|---|---|---|
| the controller, typing the password through the session | machine input only since the lock | **switched** (`on: true`): the person left by locking |
| the person, at the keyboard | a person's input after the lock | `attended` |

⚠️ The rule that makes the first row work: **a lock after the person's last input means they are away**,
however recent that input was ([`presence.rs:158`](../agents/roomlerd/src/presence.rs#L158)
`away_since_lock`). Without it, someone who locked their screen and walked off a minute ago would still
read as `attended` for four more minutes, and the request would be refused for nothing.

### The controller's unlock, seen (P1d)

⚠️ The first row above has a known gap. On 2026-12-10, on neo16 (agent 0.4.246), the controller signed a
locked console back in through the session, and in one pass of two presence read a person, so the request
that waited for the unlock was refused `attended` (FR-108 §8 row 17). In that pass the switch back to the
user's desktop came 293 ms after the controller's Enter, outside the 250 ms window; in the pass that read
nobody it came after 214 ms. The likely cause is a move of the idle clock that the unlock itself makes, which
no machine input explains. No line said which move the tracker had given the person, or when.

P1d's first step makes the agent say both, and decides nothing
([FR-108](fr/FR-108-display-follows-the-viewer.md) 3e3 has the phase: the probe, the move attributed by its
cause, the field). `Tracker::observe` is as it was; the samplers call
[`presence.rs:737`](../agents/roomlerd/src/presence.rs#L737) `see` in its place (Windows
[`presence.rs:360`](../agents/roomlerd/src/presence.rs#L360), X11
[`presence.rs:426`](../agents/roomlerd/src/presence.rs#L426), a Mac
[`presence.rs:323`](../agents/roomlerd/src/presence.rs#L323)), which hands the reading to `observe` through
[`presence.rs:712`](../agents/roomlerd/src/presence.rs#L712) `Tracker::moved` and says what it gave the
person.

```mermaid
sequenceDiagram
    participant C as Controller
    participant A as Agent (arbiter)
    participant T as presence tracker
    participant D as display match
    Note over T: locked, nobody since (P1b: away)
    C->>A: the sign-in, then Enter at t
    A->>T: note_remote_input at each injected event (the machine's)
    Note over T: the session unlocks, and the idle clock moves at t + 293 ms (likely the unlock's own move)
    T->>T: 293 ms from the last machine input, outside 250 ms: a person's, and back
    T-->>T: presence line, kind=back machine_ms=+293 (P1d)
    D->>T: on_unlock: who is at the screen?
    T-->>D: attended
    D-->>C: refused attended (its line: not switched, why=attended, person_ms_ago=N, P1d)
```

**The person time on the decision lines.** `person_ms_ago=` sits beside FR-164's `lock=` and `source=`:

| Line | Where |
|---|---|
| `display-match: not switched` | [`display_match.rs:1431`](../agents/roomlerd/src/display_match.rs#L1431) |
| `display-match: switched host display mode` | [`display_match.rs:1438`](../agents/roomlerd/src/display_match.rs#L1438) |
| `display-match: the screen is handed back` (a person, or the owner's `never`) | [`display_match.rs:1693`](../agents/roomlerd/src/display_match.rs#L1693) |
| `lock_on_end: decided at the session's start` | [`lock_on_end.rs:424`](../agents/roomlerd/src/lock_on_end.rs#L424), from [`lock_on_end.rs:55`](../agents/roomlerd/src/lock_on_end.rs#L55) `Found::person` |

| `person_ms_ago=` | It means ([`presence.rs:601`](../agents/roomlerd/src/presence.rs#L601) `PersonAgo`) |
|---|---|
| a number | milliseconds since the person's last input, as the decision read it ([`presence.rs:142`](../agents/roomlerd/src/presence.rs#L142) `person_ms_ago`) |
| `none` | no person's input is known (the idle clock could not be read), which is never an empty chair; or `lock_on_end`'s reading did not answer within its bound |
| `-` | the decision read no presence: `always`, `never`, the daemon's own virtual desktop, a host where presence does not sample, or `lock_on_end` on Linux, which reads logind's hints |

**The tracker's own line.** Each move of the idle clock that the tracker gives the person is said in one
line ([`presence.rs:828`](../agents/roomlerd/src/presence.rs#L828) `say`), with the lock as the same sample
read it:

```text
presence: a move of the idle clock is a person's kind="back" tick=60293 machine_ms=+293 lock=unlocked source=wts unsaid=0
```

| Field | It is |
|---|---|
| `kind` | `first`: the tracker's first reading, a person's whatever it is. `back`: the first move given to the person since the screen locked, from which P1b reads them back at the screen. `near`: within 2 s of a machine input. `far`: any other ([`presence.rs:667`](../agents/roomlerd/src/presence.rs#L667) `MoveKind`) |
| `tick` | the move, on the idle clock's own clock (on Windows `GetLastInputInfo`'s `dwTime`) |
| `machine_ms` | the move minus the nearest machine input (the controller's last injection, keep busy's last move, our own X11 switch): `+293` came after it, `-12` before it, `none` when no machine input is known |
| `lock`, `source` | FR-164's words for the lock, as the same sample read it |
| `unsaid` | the moves given to the person since the line before, which were not said |

It is quiet, because it is said at most this often
([`presence.rs:780`](../agents/roomlerd/src/presence.rs#L780) `Lines`):

| `kind` | Said |
|---|---|
| `first`, `back` | always: once per daemon start, and once per lock |
| `near` | at most every 10 s ([`presence.rs:643`](../agents/roomlerd/src/presence.rs#L643) `NEAR_EVERY`) |
| `far` | at most every 5 minutes ([`presence.rs:647`](../agents/roomlerd/src/presence.rs#L647) `FAR_EVERY`) |

So a desktop in use, which moves no machine input, says at most twelve lines an hour, and a move the machine
explains says nothing. The line carries no key, no key's code and no device; the source scan above covers it
with the rest of `presence.rs`.

## The person comes back (P1b)

While a session holds a mode it applied, a watcher checks four times a second
([`peer.rs:1596`](../agents/roomlerd/src/peer.rs#L1596), wherever display match runs). It hands the screen
back at once and tells the viewer ([`display_match.rs:1670`](../agents/roomlerd/src/display_match.rs#L1670)
`on_tick`):

| What changed | The answer | Restored |
|---|---|---|
| a person's input (under `auto`) | `refused: attended` | yes |
| the owner set `display_match = never` | `refused: disabled_on_device` | yes |
| the screen locked | — | no: nobody came back, and the secure desktop cannot be switched anyway |
| a recording started (P1c) | `refused: recording`, said by this watcher | yes, by the recording's start, before its recorder launched |

The mode is not re-applied until the viewer asks again (toggle off and on): a returning person never fights a
timer for their own screen ([`display_match.rs:1649`](../agents/roomlerd/src/display_match.rs#L1649)
`hand_back`). A recording's end is the exception, because nobody came back: the request it refused is
decided again, through the whole guard (P1c, below).

## A recording holds the display (#3467)

A recording is made at the display's own mode, by a capturer of its own that opens once
([`recording.md`](recording.md) §1). Until #3467 nothing asked whether one was running, so on an unattended
host every viewer that connected switched the display under it. Read on release 0.4.199 on an X11 guest
(FR-85's field log): a local recording kept its 1920×1080 frames, but everything outside the matched
800×600 froze for as long as the session held the switch, and a remote recording started in a switched
session was recorded at 800×600. Where the capturer sees the new size instead, a size change ends the
recording's file (`display_changed`).

So from just before the recorder launches until it has stopped, the recording holds the display:

```mermaid
sequenceDiagram
    participant S as a session's viewer
    participant D as display match
    participant M as RecordingManager
    participant R as roomlerd record
    Note over S,D: earlier, nobody at the screen: the host runs at S's mode
    M->>D: hold_for_recording (a local start, or a remote controller's)
    D->>D: the mode S applied goes back
    D-->>M: the hold
    M->>R: launch: its capture opens at the display's own mode
    D-->>S: (S's watcher) on:false, refused recording
    S->>D: rc:display-match (another viewer, a resize, the unlock)
    D-->>S: on:false, refused recording (the request waits)
    R-->>M: stopped (the file is final)
    M->>D: the hold is let go
    D-->>S: (S's watcher) decided again: on:true with the mode, or why not
```

| When | What happens | Code |
|---|---|---|
| a recorder is about to launch: the person's `RecordStart`, or a remote controller's start | the hold is taken after the one-at-a-time check and before the launch. A mode a session switched goes back first, logged `the screen is handed back … why="recording"`, and that session's request then waits for the recording's end | [`manager.rs:651`](../agents/roomlerd/src/recording/manager.rs#L651) (in `start_inner`), [`display_match.rs:1504`](../agents/roomlerd/src/display_match.rs#L1504) `hold_for_recording` |
| a request while the recording runs: a viewer that connects, a second viewer, an unlock | `refused: recording`, and the request waits | [`display_match.rs:1336`](../agents/roomlerd/src/display_match.rs#L1336) `may_switch`, [`display_match.rs:1394`](../agents/roomlerd/src/display_match.rs#L1394) `waits_for` |
| the session whose mode went back | its watcher tells its viewer once, within a quarter second | [`display_match.rs:1594`](../agents/roomlerd/src/display_match.rs#L1594) `recording_turn`, [`peer.rs:1600`](../agents/roomlerd/src/peer.rs#L1600) |
| the recorder stopped: it reported `stopped`, `refused` or `error`, or its output closed | the hold is let go, and each waiting request is decided again within a quarter second through the whole guard, so an attended screen still refuses | [`manager.rs:776`](../agents/roomlerd/src/recording/manager.rs#L776), [`display_match.rs:1670`](../agents/roomlerd/src/display_match.rs#L1670) `on_tick` |
| a session that ends during the recording | what it waited for is dropped, and its close restores nothing, since the mode went back already | [`display_match.rs:1716`](../agents/roomlerd/src/display_match.rs#L1716) `forget` |
| the viewer turns display match off | what it waited for is dropped. Before this a `locked` wait survived it, and the unlock switched a screen whose viewer had turned the match off | [`display_match.rs:1724`](../agents/roomlerd/src/display_match.rs#L1724) `turn_off` |

- ⚠️ **A recording wins under `always` too** (FR-108 decision 7, settled by the operator on 2026-11-05). A
  switch under a recording freezes it or ends its file, and the session's end would change the display under
  it anyway. Only the owner's `never` answers first, because it outlasts the recording. One function decides
  it ([`display_match.rs:1361`](../agents/roomlerd/src/display_match.rs#L1361) `a_recording_wins`), so
  giving `always` its rc.191 meaning back is a one-line change.
- ⚠️ **One change of the mode at a time.** A decision with its switch, an owner's restore, and the hold
  with its hand-back take one lock
  ([`display_match.rs:1480`](../agents/roomlerd/src/display_match.rs#L1480) `DECIDING`). A request that
  read "no recording" has switched before the hold hands the screen back, never after it, and no restore
  is still running when the recorder launches.
- **The hold is a count**, the shape of `recording::manager::is_recording`: each recording's hold adds one
  and takes it away once, so a recording that ends as the next one starts never lets the display go under
  the second.
- **It is let go before the stop answers**: the reader drops it on the recorder's last event, before it
  marks the recording ended, so `roomler record stop` returns with display match free again.
- **The display is the primary one**: the one display match switches and the recorder records (FR-108 §7).
  Several displays wait for P4.
- **Not seen:** a `roomlerd record` started by hand in a terminal, outside the daemon. The daemon does not
  supervise it, so display match cannot know it runs.

## A Linux virtual desktop (P2)

A daemon started with `ROOMLERD_VIRTUAL_DESKTOP=1` runs a desktop of its own: an X server, a window manager
and the startup apps. Nobody sits at that screen, since it is the daemon's own, so display match switches it
without asking who is there ([`display_match.rs:1410`](../agents/roomlerd/src/display_match.rs#L1410)). The
owner's `never` still holds.

```mermaid
sequenceDiagram
    participant V as Viewer
    participant A as roomlerd
    participant X as the desktop's Xorg (dummy driver)
    participant C as capture
    V->>A: rc:display-match {946, 598}
    A->>X: xrandr --newmode roomler-946x598 … · --addmode · --output DUMMY0 --mode
    X-->>A: the screen is 946x598
    A-->>V: rc:display-match.state {on, mode 946x598}
    A->>C: mode generation +1
    C->>C: open again at 946x598 (the encoder follows the new size)
    V->>A: the session ends
    A->>X: --output DUMMY0 --mode roomler-1920x1080 · --delmode · --rmmode
    A->>C: mode generation +1
```

- **The server is Xorg with the dummy driver** wherever `xserver-xorg-video-dummy` and `xrandr` are installed
  ([`virtual_desktop.rs:138`](../agents/roomlerd/src/virtual_desktop.rs#L138) `xorg_dummy`). Xvfb has one
  mode, its start size, and cannot switch at all (the spec's §8 row 5), so a desktop on Xvfb still answers
  `unsupported`.
- The real Xorg binary runs **unprivileged**, never the console-only wrapper. It gets a config of its own
  and an **empty** config directory, so no `xorg.conf.d` snippet of the host's (a GPU's, an input device's)
  leaks in, and no input device at all: input arrives through XTest, as on Xvfb
  ([`virtual_desktop.rs:210`](../agents/roomlerd/src/virtual_desktop.rs#L210) `xorg_args`). It starts at the
  configured size exactly, as a `roomler-WxH` modeline
  ([`virtual_desktop.rs:166`](../agents/roomlerd/src/virtual_desktop.rs#L166) `xorg_conf`).
- ⚠️ **The config declares `ReducedBlanking`.** The modelines carry reduced blanking, and without the option
  Xorg drops the start mode ("monitor doesn't support reduced blanking") and starts at the dummy driver's
  2048×1536, leaving no named mode to restore to. Found in the build's own probe.
- **A request becomes a mode of exactly that size**, even on both axes for the encoders: the dummy driver
  takes any size, so a 946×598 stage gets 946×598, not the nearest standard mode (`cvt` would have rounded it
  to 952) ([`display_match.rs:175`](../agents/roomlerd/src/display_match.rs#L175) `virtual_mode_for`,
  [`display_match.rs:151`](../agents/roomlerd/src/display_match.rs#L151) `modeline`). Below 640×480 the display is
  left alone, as on Windows. Above the framebuffer (`VideoRam`, room for 8K) the request is scaled down.
- **The switch** adds the mode and makes it current
  ([`display_match.rs:263`](../agents/roomlerd/src/display_match.rs#L263) `lin::apply_mode`). **The restore**
  makes the start mode current again, then removes the modes the session added, in that order, because X
  refuses to delete the mode in use ([`display_match.rs:303`](../agents/roomlerd/src/display_match.rs#L303)).
- **The capture opens again at the new size.** X11's capturer takes its size when it opens, so every switch
  and restore bumps a counter the capture worker watches
  ([`scrap_backend.rs:289`](../agents/roomlerd/src/capture/scrap_backend.rs#L289)). The encoder already
  rebuilds when the frame size changes.
- **A failing Xorg costs the switch, never the desktop:** if it does not come up, the desktop runs on Xvfb, on
  the same display ([`virtual_desktop.rs:1712`](../agents/roomlerd/src/virtual_desktop.rs#L1712) `start_server`). An
  Xorg that hung is not tried again while the daemon runs; one that exited is tried again at the next
  start of the desktop.
- Kill switches: `ROOMLERD_VIRTUAL_DESKTOP_SERVER=xvfb` keeps the desktop on Xvfb; `display_match = never`
  stops the switching.

## A person's own X11 display (FR-97 P3e-2)

A per-user install in an X11 session switches the person's own display: the daemon has the session's
`DISPLAY` and no `WAYLAND_DISPLAY`, and runs no virtual desktop of its own
([`display_match.rs:333`](../agents/roomlerd/src/display_match.rs#L333) `x11_offered`).
The decision is Windows': the owner's `display_match`, and under `auto` whether someone is at the screen.

```mermaid
sequenceDiagram
    participant V as Viewer
    participant A as roomlerd (per-user, X11)
    participant P as presence
    participant X as the session's Xorg
    participant G as $XDG_RUNTIME_DIR
    V->>A: rc:display-match {1366, 768}
    A->>P: who is at the screen?
    P-->>A: unattended (the X idle clock: no person's input for 5 min)
    A->>X: xrandr --current
    X-->>A: one active output, its modes, the one shown
    A->>G: the restore guard {output, start 1280x800, ours 1280x720}
    A->>X: xrandr --output Virtual-1 --mode 1280x720
    A-->>V: rc:display-match.state {on, mode 1280x720}
    Note over A,P: a person's input: the watcher hands the screen back (P1b)
    V->>A: the session ends
    A->>X: xrandr --output Virtual-1 --mode 1280x800
    A->>G: the guard removed
```

| | Windows | A person's X11 display |
|---|---|---|
| Who is at the screen | `GetLastInputInfo`, and the secure desktop | the X server's idle clock (MIT-SCREEN-SAVER), which XTest input moves as injected input moves Windows' clock, and logind's `LockedHint` ([`presence.rs:211`](../agents/roomlerd/src/presence.rs#L211)) |
| The modes | the display's own list | the one active output's list in `xrandr --current`; none is added, this is someone's monitor ([`display_match.rs:370`](../agents/roomlerd/src/display_match.rs#L370) `parse_xrandr_outputs`) |
| Several displays | the primary only | more than one active output answers `unsupported` |
| After a crash | `CDS_FULLSCREEN`: Windows reverts the mode itself | a restore guard in `$XDG_RUNTIME_DIR`, written before the switch; the next start puts the start mode back, only while the screen still shows the mode display match set ([`display_match.rs:425`](../agents/roomlerd/src/display_match.rs#L425) `guard_undoes`, [`display_match.rs:610`](../agents/roomlerd/src/display_match.rs#L610) `recover`) |
| A locked screen | answers `locked`, decided again at the unlock | the same, the unlock read from logind's hint ([`peer.rs:1543`](../agents/roomlerd/src/peer.rs#L1543)) |
| The person comes back | the session's watcher, every quarter second | the same watcher ([`peer.rs:1583`](../agents/roomlerd/src/peer.rs#L1583)) |
| Kill switch | `display_match = never` | `ROOMLERD_X11_DISPLAY_MATCH=0`, and `display_match = never` |

- ⚠️ **The X server says how long ago, not when.** "Now minus the idle time" moves by each read's latency,
  and the tracker would take every such move for a new input, a person's, so nobody would ever read as away.
  A reading within 50 ms of the last names the same input
  ([`presence.rs:200`](../agents/roomlerd/src/presence.rs#L200) `steady`).
- ⚠️ **No hook, no raw input.** The X idle clock is the Linux twin of `GetLastInputInfo`; the source scan that
  fails the build on a Windows hook now fails it on XRecord, an XInput2 event stream and an input device node
  as well.
- **GNOME and XFCE keep a mode set from outside it.** Measured on GNOME 46 and on XFCE 4.18, both on Xorg
  (FR-97 §8): an `xrandr` mode change stayed. On XFCE the agent's own switch held through a 25 s session and was
  put back when the session closed. GNOME does put back an outside XKB group lock, which is why the layout
  picker is not offered there (`docs/remote-control.md` §18.3.2); XFCE keeps that too.
- ⚠️ **Our own switch is not a person.** A switch to a mode smaller than where the pointer sits makes the X server
  clamp the pointer into the new screen, and the clamp resets the X idle clock as an input would. Each mode set
  records its run, and presence counts an idle-clock move inside it, give or take `MACHINE_SLACK_MS`, as the
  machine's ([`display_match.rs:651`](../agents/roomlerd/src/display_match.rs#L651) `own_switch_explains`). Until
  #2644, presence read the clamp as a person and handed the screen back 0.2 s after every such switch
  (FR-97 §8, 0.4.148's release check).
- **The guard needs somewhere to live.** No `$XDG_RUNTIME_DIR`, no switch: an X11 mode outlives the process
  that set it, and a mode a crash stranded would be the person's screen until they fixed it themselves.
  The guard's folder is the account's own runtime folder, a person's `$XDG_RUNTIME_DIR` where it names an
  absolute folder. A root process has none, whatever it was started with, so it keeps no guard and makes no
  switch (#3866, [`display_match.rs:497`](../agents/roomlerd/src/display_match.rs#L497) `guard_path`).

## A Mac's main display (FR-97 P2d-2b)

A Mac switches its main display the way the other two do: the owner's `display_match`, and under `auto`
whether someone is at the screen. It runs in the process that serves the session, which is the per-user half,
or on a supervised Mac the GUI worker that the root half's sessions are delegated to
([`display_match.rs:351`](../agents/roomlerd/src/display_match.rs#L351) `mac_offered`). Kill switch
`ROOMLERD_MAC_DISPLAY_MATCH=0`.

```mermaid
sequenceDiagram
    participant V as Viewer
    participant A as roomlerd (the GUI session's)
    participant P as presence
    participant W as WindowServer
    V->>A: rc:display-match {width, height}
    A->>P: who is at the screen?
    P-->>A: unattended (the HID idle clock: no person's input for 5 min)
    A->>W: CGDisplayCopyAllDisplayModes (low-resolution duplicates too)
    W-->>A: the modes, and the one shown (1024x768 pt at 2048x1536 px)
    A->>W: CGDisplaySetDisplayMode (672x504 pt at 1344x1008 px)
    A-->>V: rc:display-match.state {on, mode 1344x1008}
    Note over A,W: the capture opens its stream again at the new size
    V->>A: the session ends
    A->>W: CGDisplaySetDisplayMode (the start mode)
    Note over A,W: if the process dies instead, WindowServer puts the mode back itself
```

| | A person's X11 display | A Mac's main display |
|---|---|---|
| Who is at the screen | the X idle clock | the HID idle clock (`CGEventSourceSecondsSinceLastEventType` over the HID system state), which injected input moves as it moves Windows' clock, and the session's lock as keep busy reads it ([`presence.rs:277`](../agents/roomlerd/src/presence.rs#L277)) |
| The modes | the active output's list | the display's own list with its low-resolution duplicates, at the scale it shows, so a HiDPI desktop stays HiDPI and its text keeps the size the person reads it at; at the chosen size, its refresh rate where offered, else the highest ([`display_match.rs:119`](../agents/roomlerd/src/display_match.rs#L119) `pick_mac_mode`) |
| Several displays | more than one active output answers `unsupported` | the same, for more than one active display |
| After a crash | a restore guard in `$XDG_RUNTIME_DIR` | nothing to do: a mode set by `CGDisplaySetDisplayMode` lasts only as long as the process that set it ([`display_match.rs:677`](../agents/roomlerd/src/display_match.rs#L677)) |
| Our own switch | an idle-clock move inside it is the machine's (`own_switch_explains`) | never seen: the pointer clamp moves the session's combined clock, not the HID one |
| A supervised Mac | — | the root hands its worker its kill switch and its `display_match`, and the worker keeps the stricter of that policy and its own ([`display_match.rs:1244`](../agents/roomlerd/src/display_match.rs#L1244) `with_root_floor`; FR-43's `WORKER_ENV_FORWARD`) |
| Kill switch | `ROOMLERD_X11_DISPLAY_MATCH=0` | `ROOMLERD_MAC_DISPLAY_MATCH=0`, and `display_match = never` |

- 🔍 **Measured before it was built** (FR-97 §8, a tart Mac, macOS 15.7.7). A mode set by `CGDisplaySetDisplayMode`
  was back to the person's 3 s after the setting process was killed with SIGKILL, and after a normal exit. A
  configuration completed `ForAppOnly` behaved the same, and only `ForSession` outlived its process. So a Mac
  needs no restore guard, as Windows' `CDS_FULLSCREEN` needs none. The FR-97 spec had assumed the opposite.
- 🔍 **The pointer clamp, measured.** A switch to a smaller mode under the pointer moved the pointer to the new
  edge and reset the session's combined idle clock, but not the HID one. A move posted at the HID tap, as the
  agent's injector posts it, reset both. So presence reads the HID clock and explains the controller's input
  with the tracker it shares with Windows, with no exception for the switch itself.
- **The capture follows the mode.** A Mac's stream is a `CGDisplayStream` opened at a size, so after a switch it
  opens again, as X11's capturer does
  ([`capture/scrap_backend.rs:336`](../agents/roomlerd/src/capture/scrap_backend.rs#L336)).
- **Off the main thread.** `CGDisplaySetDisplayMode` from a second thread switched the mode and returned 0
  (measured), so the switch does not wait on the AppKit pump.

## What it does not do

- Wayland hosts and a Linux system install: display match runs on Windows, on a Linux virtual desktop, on a
  person's own X11 display with one active output (FR-97 P3e-2), and on a Mac with one active display (FR-97
  P2d-2b).
- DPI and scaling are never changed.
- One primary display; several displays at once are P4.

## Related

- [FR-108](fr/FR-108-display-follows-the-viewer.md): the spec, the field log, the phases.
- [FR-92](fr/FR-92-keep-busy.md): the idle clock and the no-hooks rule.
- [Privacy mode](privacy-mode.md): the other thing a session does to the screen of the person at the host.
- [Screen recording](recording.md): the recorder, its own capture at the display's own mode, and why a
  recording holds the display (P1c).
- [`remote-control.md` §18.6.1](remote-control.md): the zoom pill that shows whether the pixels run 1:1.
