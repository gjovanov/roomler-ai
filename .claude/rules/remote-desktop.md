---
paths:
  - "agents/roomlerd/src/**"
  - "agents/roomler-desktop/**"
  - "crates/remote_control/**"
  - "crates/modules/remote/**"
  - "crates/modules/fleet/**"
  - "ui/src/components/remote/**"
  - "ui/src/views/remote/**"
  - "ui/src/composables/useRemote*"
---

# Remote desktop — pillar 1 invariants

<!-- Moved verbatim from CLAUDE.md on 2026-10-28, when that file had grown to 58 KB and was
     loaded on every prompt and into every subagent. docs/development.md keeps the encoder preference order, and CLAUDE.md a pointer here. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules). Keep it under 40,000
     characters: from Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like
     this one are stripped before the model sees the file. -->

Design: `docs/remote-control.md` · encoders: `docs/encoders.md` + the `encoder-cells` skill · rate control: `docs/rate-control.md`.

### Remote desktop

Design: `docs/remote-control.md` · encoders: `docs/encoders.md` + the
`encoder-cells` skill · rate control: `docs/rate-control.md`.

One native agent per controlled host, the API as a **signalling-only** relay, the
browser as controller. All media + input flow over direct WebRTC P2P (TURN-relayed
if needed) — the server never sees raw pixels or keystrokes.

**Wire**: `rc:*` JSON over the existing `/ws`. `ClientMsg`/`ServerMsg` in
`crates/remote_control/src/signaling.rs`. ObjectIds are raw hex strings and
`Permissions` serialises pipe-separated (bitflags 2.x convention) — both locked by
tests.

**Agent capability verbs** (`AgentCaps.rpc`): the wire stays `Vec<String>` because
fleet agents span many releases and a typed wire format would strand them, but both
sides go through **`models::RpcCap`**. Adding a verb: variant → `wire()` arm (the
match is exhaustive, so the compiler makes you) → `ALL` entry (a test makes you).
⚠️ Unrecognised verbs are **IGNORED, never an error** — a newer agent may advertise
something this server has never heard of, and an additive list is only additive if
old readers skip what they don't know.
⚠️ **`ssh` is a PREFIX of `ssh-consent`** ("runs a server" vs "honours
`consent_mode`"), and `config` is a prefix of `config-report`. Matching must stay
**equality** — `starts_with`/`contains` would silently mark every ssh-capable agent
consent-capable, fleet-wide. Locked by `ssh_does_not_imply_ssh_consent`.
⚠️ The wire spellings are a compatibility surface: renaming one doesn't fail
loudly, it makes every deployed device look like it lacks the feature.

### Input: a chord only `mods` names (#3046)

The arbiter reads `InputMsg::Key.mods`, and no backend does. A key press naming a
modifier the session does not hold (the soft keyboard's sticky keys, a controller's
one-key chord) is tapped whole on its `down` frame, with nothing recorded as held
(`chord_tap`, `docs/remote-control.md` §6).
⚠️ **Don't split it into a press now and a release on the up frame, and don't have the
viewer send modifier frames for it.** The input channel is `ordered: false,
maxRetransmits: 0`, so a lost up frame is a stuck Ctrl on the host, which is worse
than a bare letter.
⚠️ On a Mac host a held Cmd answers the Ctrl bit, because a viewer rewrites Ctrl to
Cmd in the key's code and not in `mods` (FR-13). Without it every Ctrl+C from a
viewer presses a second, literal Ctrl.

### Encoders — load the `encoder-cells` skill

Preference resolution: **CLI `--encoder` > env `ROOMLERD_ENCODER` >
`encoder_preference` in config TOML > `Auto`**.

Everything else about the encoder surface — the child-process capability probe and
its two phases, the cache, the `encoder_cells_deny` kill switch, the codec ×
backend × chroma cell matrix, and the per-backend traps (NVENC / QSV / AMF /
VAAPI / D3D12 / Vulkan / VideoToolbox) — lives in the **`encoder-cells` skill** and
`docs/encoders.md`. Three that must not be re-learned the hard way:

- ⚠️ The probe runs in a **child process**, and a failure costs the cell it died in
  or, with no cell to blame, "no hardware" (#3267). A capability probe is untrusted
  third-party code by definition (vendor drivers, GPU firmware) and does not belong
  in the daemon's address space — before this, a fault inside one took `roomlerd`
  down and the service manager restarted it straight back into the same probe.
- ⚠️ **A gate applies at every entry point, or it is a courtesy**: the cell
  denylist was probe-only until 0.4.90, and a session happily opened a denied cell
  the hello never advertised.
- ⚠️ **A probe proves an OPEN; only a SESSION proves a CELL.**

### Input: typed text never attaches per frame (#3047)

`KeyText` reads the target's CapsLock through `AttachThreadInput`, and that call resets
the target's key state. Read once a frame, it landed between the target reading
Shift-down and reading the key Shift was for, and the character came out unshifted.
⚠️ **The read stays once per run of typing (`caps_for_frame`, `docs/remote-control.md`
§6.4), and nothing on the per-frame path may attach to another thread's input.**
⚠️ A keyboard hook cannot see this bug: every lost character shows Shift held, because
the injected keys were right. Read what the target translated.

### Host consent (FR-27, closed — the macOS native panel is still unverified)

Moved from CLAUDE.md's Known Issues, verbatim; the full field log is in `docs/fr/FR-27-consent-surfaces-and-desktop-companion.md`.

- **[MEDIUM]** [2026-04-17, rewritten 2026-08-29 by **FR-27**, #854] Host consent now
  has a **`PromptSurface` chain** — native (`win`·`mac`·`x11`) → companion
  (`roomler-desktop` over LocalAPI) → notification (Linux, the desktop's own, with
  Approve/Deny: FR-93 P6f) → cli (`roomlerd consent`) → none, which reports
  `no_prompt_surface` instead of a silent deny, and the chosen surface is logged per
  prompt (before it, "the prompt didn't appear" was unattributable). ⚠️ On
  **Wayland** the native panel is the X11 one, through Xwayland: a per-user daemon
  shows it, with no guarantee of stacking above native windows (mutter offers no
  `wlr-layer-shell` at all; KWin offers `zwlr_layer_shell_v1`, but only to a native
  Wayland client, #2286), and a root daemon has no `DISPLAY` and falls through to the
  companion **by design, not by omission**. ⚠️ An agent-side prompt **timeout** must not come back as a bare
  `granted:false` — "nobody was at the machine" reaching the controller as "a human
  refused you"; the hub waits 5 s **longer** than the window it announces, because
  with equal timers its own fallback fired ~130 ms before the agent's reasoned
  verdict. ⚠️ So an RC prompt's window runs from the request, its surfaces beside it
  (#4000): never make it wait for them again. On a Linux root daemon they take up to
  11 s, and the hub's timer then answers a bare timeout first. ⚠️ A server directive must never override a device's
  `auto_grant_session=false` — `consent::strictest_of` makes the local setting a
  floor. ⚠️ The folder whose files can answer a prompt is the daemon's own
  (`ConsentBroker::for_daemon`, #3939) or there is none: then the file channel is off
  and the broker's books hold the markers and the answers. Never add a stand-in folder
  (one below the temporary folder, or that folder itself, was removed by #3939).
  ⚠️ On a **Mac** the tray's socket is never the asking root daemon's: on one row it
  is the screen worker's, on two rows the per-user half's. Each lists and decides the
  root's questions over the root's person socket (`consent_relay`, #3864, #3967). The
  root counts the tray only while that road is open and the person socket answers
  within 1 s. On one row the road is a worker that said `relay-consent`, matched by
  equality. On two rows it is a per-user half that said `consent_relaying` over the
  person socket: taken from that socket's own person only, never root, and held only
  for that connection's life. A closed road keeps the floor (`no_prompt_surface` at
  the window's end), never an answer at once. Write nothing into the person's home
  for this: the announcement lives in the root's memory.
  ⚠️ A **Mac's** native panel is a surface only while the window server serves its
  process (#4053): a root daemon that launchd started before login is refused, and a
  log-out detaches one that was served, each for the rest of its life. Then
  `indicator::panel_gate` answers `false`, and the question goes to the app as a
  taken panel's does. Never turn that `false` into a deny or an accept, and never
  restart the daemon to bring the panel back: a restart ends every live session on
  the Mac. Drawing from the person's own session is FR-149 (#4054).
  ⚠️ A native panel's refusal says **why** (#4164, `indicator::NotShown`): `Busy`
  while it shows another question, `NoPanel` where it cannot reach the screen,
  whatever it holds (`panel_takes`: no panel first, read with no lock held, then
  busy). The road is the same, and the caller's words are not: a question nothing
  else showed reads the busy panel's sentence, which never says that nobody is at
  the screen, and busy wins over a closed road (`Prompted::why_not_shown`). Never
  fold the two back into one `false`.
  ⚠️ On a **one-row Mac** the screen worker draws the root daemon's questions on its
  own panel (FR-149 P1, `indicator::session_panel`). **A session process's word routes
  a question and never decides one:** its `PanelTold` only marks the question
  `Native`, and the panel's Approve reaches the root over the app's road, the person
  socket's gates and the seat asked again (`consent_relay::panel_clicked`). Never add
  a frame or verb that decides a question from the worker's word, and never make
  `native` from an attached worker, a word said or a seat read: only a `shown` within
  `PANEL_WITHIN`. **At most one panel on the screen:** once the session panel was
  asked, the root daemon's own panel is not tried, and neither panel takes a question
  while the other shows one. `consent-panel` is matched by equality, as
  `relay-consent` is.
  ⚠️ The console-session read is a **root process's only** (`reads_console_session`):
  a root daemon's window-server connection belongs to the console session it started
  in. A two-row Mac's per-user half has a GUI session of its own, which a fast user
  switch away and back leaves alive, and the switch posts the same names: a read
  there ends its panel at the first switch. Never give a per-user process the reader.
<!-- RETIRED-NAME-ANCHOR: the env-var spelling on the line below carries a
     retired product name deliberately — it is what the daemon actually reads,
     so renaming it would silently disable every virtual-desktop host. FR-27. -->
  ⚠️ A `ROOMLER_AGENT_VIRTUAL_DESKTOP=1` host is **not** a consent surface even
  though its X display connects: the only viewer of that Xvfb is a remote
  controller, so an unattended host reports `timeout` where the truth is
  `no_prompt_surface`, and an attended one lets viewer A approve viewer B.
  Field-verified: `no_prompt_surface` (2026-08-29, 2026-09-25), `prompt_owner` on
  GNOME Wayland (2026-10-23), all five consent modes, two concurrent viewers
  through `free` ↔ `exclusive`, and the `exec` and `ssh` prompts on the same
  surface as an RC one (2026-10-24; two BROWSERS on one PC are enough).
  `push` reaches the owner in-app AND by web push. Prod has had a push service
  since 2026-10-24. Each browser opts in through the notification panel's
  *Turn on* (#2817); a page load never prompts. The controller is told who is asked
  (`consent_asks` on `rc:session.created`, #2810) and words the wait and the
  outcome for that person. The X11 panel was field-verified through Xwayland in
  FR-93 AC10 (0.4.141). Still unverified: the macOS native panel.
  Detail: `docs/fr/FR-27-*.md`.

### Input: a Noop is not final (#2066, #3164)

An injector without permission is dropped and opened again, so a first event before a
display, `/dev/uinput` or a grant no longer kills input until a restart
(`docs/remote-control.md` §6.1b).
⚠️ Off macOS each try is a real open and each failure warns, so the wait doubles up to a
minute. Don't shorten it: a root daemon with no `DISPLAY` never gets an injector.
⚠️ That daemon's try opens nothing (#3787): `input/no_display.rs` says why once a session,
at INFO with nobody signed in at the screen and at ERROR when someone is. The kind is read
from the error's TYPE (`NoDisplayToOpen`), never from enigo's text.
⚠️ Who is at the screen is a look at the seat taken for the session's first line, not the
desktop brief alone, which can be a minute old. The look runs on threads of its own, 1.5 s
at most, because the input arbiter's thread serves every injector and must never wait on
logind (#3830). Without an answer in time, the brief's kind stands. Later, only a NEWER read
of the seat changes the kind.
⚠️ `has_permission()` must stay true for any backend that works. This retry drops
whatever reports false.

### The virtual desktop's X server exit (#3671, #3918)

What was open when the daemon's virtual desktop lost its X server follows the new
server or is told to reconnect (`docs/linux-capture.md` §2.4, `docs/remote-control.md`
§6.1c).
⚠️ **No tokio signal listener ahead of the run loop's own.** The supervisor tells a
stop from an X server exit by a stop grace, never by a signal: tokio installs the
process's SIGTERM handler for good at the first `signal(SignalKind::terminate())`, and a
listener made earlier, when the desktop starts, would swallow a SIGTERM that lands before
the run loop's, and the daemon would run on. `git grep -n 'SignalKind::terminate()' --
agents crates` must show one call in the agent, `terminate_signal` in `app.rs` (the other
hits are the server's `crates/api/src/main.rs` and a doc comment).
⚠️ **A capture whose X server went away answers `Ok(None)`, never `Err`.** The pumps
reopen a capturer that errs, so an error there would reopen the session's capture on the
new server by itself, which belongs to FR-135's capture contract (#3293). The CI test
counts frames only, so it does not tell the two apart.
