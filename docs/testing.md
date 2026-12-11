# Testing

Four layers, plus purpose-built harnesses for the parts a normal test runner can't
reach (screen capture, hardware encoders, installers, the k8s topology).
*As of 0.3.0-rc.381: 33 integration modules · 30 Vitest spec files · 32 Playwright
specs — the totals drift, the commands don't.*

```mermaid
flowchart TB
    E2E["Playwright E2E (32 specs)<br/>real browser × real server"]
    INT["Rust integration (33 modules)<br/>real Axum servers × real MongoDB/Redis<br/>+ the agent library in-process"]
    UNIT["Unit: Vitest (30 files) ·<br/>in-crate #[cfg(test)] (signalling wire locks,<br/>consent, permissions, encoders, overlay)"]
    HARNESS["Harnesses: Xvfb capture smoke ·<br/>encoder-smoke · installer-smoke CI ·<br/>k8s e2e lane · nightly lane ·<br/>vmtest (throwaway-OS install matrix)"]

    UNIT --> INT --> E2E
    HARNESS -.-> INT & E2E
```

## Commands (most specific first)

| Layer | Command | Needs |
|---|---|---|
| Backend integration | `cargo test -p roomler-ai-tests` | MongoDB `localhost:27019`, Redis `6379` |
| Remote-control crate | `cargo test -p roomler-ai-remote-control --lib` | nothing (wire-format locks, Hub, consent) |
| Agent library | `cargo test -p roomlerd --lib` | nothing (default features) |
| Agent w/ media+input | `cargo test -p roomlerd --lib --features full` | libxcb*-dev on Linux. The tests that write the real clipboard or change an X display skip unless opted in ([below](#tests-that-change-a-real-desktop-3813)) |
| Agent overlay tests | add `--features overlay-l3` | ⚠️ feature-gated — the default `--lib` run silently skips them |
| Vendored webrtc's own tests | `bash scripts/vendored-webrtc-test.sh` | nothing: the fork builds on its own, from a copy of the workspace's lock and with the vendored `rtp`, `webrtc-ice` and `webrtc-sctp` patched in. Its peers gather on loopback ([below](#how-tests-bind-4500)) |
| Frontend types+build | `cd ui && bun run build` | includes `vue-tsc --noEmit` |
| Frontend types, the hosted image's way | `cd ui && bun --bun x vue-tsc --noEmit` | ⚠️ the image has no `node`, so vue-tsc runs on bun and types `.vue` through `env.d.ts`'s shim: a spec's `setProps({ realProp })` passes on Node and fails there (cast it as `VideoTileFr124.spec.ts` does). CI runs both (`ci.yml:3155`) |
| Frontend unit | `cd ui && bun run test:unit` (`:coverage`) | jsdom |
| E2E | `cd ui && bun run e2e` | dev stack on :5000/:5001 (`E2E_BASE_URL`, `E2E_API_URL`, `E2E_MAILPIT_URL` to point elsewhere) |
| Self-host quickstart | `bash scripts/selfhost-pull-check.sh` (lane `Self-host pull`, amd64 and arm64) | a throwaway machine with Docker, since it ends with `down -v`: no registry login, an empty image cache, `pull` then `up -d`, and every image pinned |
| A call over the self-host relay | `cd ui && E2E_EXPECT_TURN_RELAY=1 bun x playwright test e2e/selfhost-turn-relay.spec.ts` | a compose stack started with `ROOMLER__TURN__FORCE_RELAY=true` and an announced address outside its deny list, with the browser on the same machine as the server. Fails unless every connected peer connection selected a `relay` pair and both sides decode advancing remote frames |
| Phone-width smoke | `cd ui && bun run test:phone` | nothing — the built SPA with every `/api` call mocked (`ui/e2e-phone/`) |
| Soft-keyboard harness | `cd ui && bun run test:harness` | nothing — one harness page on the Vite dev server, in a real Chromium (`ui/e2e-harness/`, #2888) |
| Data-channel worker harness | the same run (`e2e-harness/dcworker.spec.ts`, FR-135 R3) | nothing — two peer connections looped in one page, `VideoEncoder` on one side and the real decode worker on the other, on both arms of `roomler-rc-dc-worker` ([below](#the-data-channel-worker-harness-fr-135-r3)) |
| Capture smoke | `./scripts/dev-xvfb.sh` | Xvfb — paints an xterm, runs the scrap-capture path headless |
| Encoder smoke | `roomlerd encoder-smoke [--encoder hardware] [--codec h264/hevc/av1]`, or `--name <encoder>` | the host's encoders: one cell opened as a session opens it, 10 synthetic frames, judged by [the L1 verdict](#the-plain-smoke-and-the-sweep-judge-by-the-same-verdict): only `ok` passes, and a failure says what it tried. The default asks for hardware; `--encoder software` is the software smoke |

## Rust integration tests (`crates/tests/`)

Each test spawns a **real Axum server** on a random port against a **unique
UUID-named database** (dropped on teardown). The agent-facing modules drive the
actual `roomlerd` library in-process for full `rc:*` round-trips against a
TestApp — enrollment, sessions, tunnels, overlay joins, exec.

Coverage areas: auth · tenant (+archive) · member · role · room/channel · message ·
reaction · recording · file · invite · notification · oauth · billing ·
multi-tenancy · pagination · rate-limit · CORS · export (xlsx/pdf) · conference
(+messages, +the FR-127 view: a view client's video consumers against its `media:view`
reports, the viewer's pause against the owner's, the kill switch, a report through the
other pod) · cluster · stats · relay-region · remote-control · agent
(+e2e, +crash, +exec, +presence) · overlay · tunnel.

## Frontend tests

- **Vitest** (`ui/src/__tests__/`): stores (auth, messages, rooms, ws — including
  the `rc:*` channel — notifications, conference, tenants, files, agents…),
  composables (`useRemoteControl` HID + button-mapping locks, validation,
  markdown, snackbar), API client, plugins.
- **The data-channel worker, black-box** (`ui/src/__tests__/workers/`, FR-135 R3):
  `rcDcWorker`, `rcMediaWindow`, `rcDecodeRecovery` and `rcDecodeWorkersColorSpace`
  drive the real `rc-dc-worker.ts` through the messages the page sends it, with
  WebCodecs, the canvas and the clock faked, once for each of the six codec strings
  the page names (`dcCodecs.ts`, which `useRemoteControl.spec.ts` checks against the
  composable's constants). One worker serves every codec, so a branch on the codec
  string shows up as the one codec whose cases fail. `rcDcWorker` also locks the
  `stats` message's keys and the crop handling on every codec, and reads a channel
  moved into the worker (its open, close, gap and messages, with no page hop) and the
  queue read at arrival beside the old one read at paint. `rcVideoChannel` covers the
  page's half: a transfer taken, a transfer refused, the delivery-gap clock.
- **The setup wizard's page** (`ui/src/__tests__/setupWizardPage.spec.ts`, FR-129 C): the
  real `index.html` and `app.js` of `agents/roomler-setup` in jsdom, with Tauri's `invoke`
  mocked. What is preselected, when Continue opens and which cards show are the product there,
  and no other lane runs that file.
- **Playwright** (`ui/e2e/`): auth, chat (multi-client, pagination, reactions,
  threads, mentions), rooms + files panel, conference (list/chat/multi),
  websocket + connection status, billing, invite, oauth, email flows,
  notifications, observability, profile, responsive, 404 — plus the
  remote-control lane: `remote-session-smoke`, `remote-file-upload-smoke`,
  `rc-vp9-444` (the data-channel worker behind two peers looped in one page; no
  agent, but it loads the worker from the Vite dev path, so it runs against
  `bun run dev` only: `scripts/e2e-expected-failures.txt`),
  `remote-recording-refused` and `remote-recording-smoke` (FR-85; the second
  needs an agent that advertises `record`), and a field-host upload spec. Chromium runs with fake media devices for WebRTC.
- **The phone-width smoke** (`ui/e2e-phone/`, FR-116 D6): the BUILT SPA served
  by `vite preview`, every `/api` call answered from `e2e-phone/fixtures.ts`, each
  signed-in route at 360 and 390 px (`playwright.phone.config.ts`). It needs no
  backend, and CI runs it on any PR that touches `ui/` (`ui-phone-smoke.yml`).
  It asserts three things per page:
  - the page does not scroll sideways: neither the document nor `.v-main`,
    which is the app's real scroller (FR-116 P2 clips it);
  - no button, link, field, chip or heading sits past the screen's edge,
    unless it is inside something within the page that is built to scroll
    sideways or sit off-screen (a table's own box, a tab slider, a closed
    drawer). `.v-main` is never that exemption, or a page that lost its clip
    would exempt itself;
  - the page's primary action is wholly on screen.

  Unmocked calls and page errors become annotations, not failures, because
  the smoke judges layout. Its first run found the Overlay ACL's **New rule**
  past the edge on master (FR-116 P3a fixes it) and the viewer's break-glass
  button 2 px past a 360 px screen. With `.v-main`'s clip removed, it fails
  the dashboard and Observability with the 4 px that production showed
  before FR-116.

  ```mermaid
  flowchart LR
      B["vite build"] --> P["vite preview :4173"]
      F["fixtures.ts<br/>every /api call"] --> PW["Playwright<br/>360 · 390 px"]
      P --> PW
      PW --> C0{"page scrolls<br/>sideways?"}
      PW --> C1{"visible content<br/>past the edge?"}
      PW --> C2{"primary action<br/>on screen?"}
  ```
- **The soft-keyboard harness** (`ui/e2e-harness/`, #2888): the viewer's key
  path in a REAL Chromium. The composable cannot be instantiated outside the
  app, and jsdom has no default actions — a keydown there never inserts a
  character, so the `input` event the soft keyboard types through never fires
  and a key's second owner is invisible. `softkbd.html` mounts the real
  `MobileKeyboard.vue` and a window-level capture listener running the real
  `routeKeyEvent` / `applyKeyRoute` (`ui/src/composables/useRemoteControl.ts:15921`,
  `:16011`), both recording what the host would get and WHO sent it.
  `softkbd.spec.ts` presses hardware keys (`page.keyboard.press`), types as the
  OS keyboard does (`insertText`: an `input` event and no keydown), composes
  through the IME (CDP `Input.imeSetComposition`), pastes, and asserts one
  owner per key in every viewer state: the soft keyboard open with the pointer
  outside the stage, inside it, or under keyboard lock; closed with the stage
  or the body focused; one of the viewer's own inputs focused. WHICH owner is
  part of the contract: a HID frame (a named key, a chord, a modifier) is the
  listener's; a printable character aimed at the textarea is the textarea's,
  through its `input` handler — where the toolbar's sticky Ctrl / Alt / Win
  become a chord, which a case locks (sticky Ctrl, then a hardware `c`: one
  Ctrl+C, the modifier cleared), as does the iOS-style letter (a real keydown
  with no physical code, then the insertion). The paste half runs the same
  `routeDeferredPaste` production runs, so its one `preventDefault` is not a
  copy: remove it and the Ctrl+V case fails. Behind it sits the files
  drawer's own `paste` listener, running the real `drawerPasteFiles` and
  registered FIRST, as `RemoteControl.vue` registers it (#2910): a files paste
  with the drawer open or shut must start exactly one upload, by the owner the
  case names — remove `routeDeferredPaste`'s `taken` and the drawer case
  shows two. The Vite DEV server serves the
  page (`playwright.harness.config.ts`); `vite build` never includes it. CI
  runs it as a step of the phone-smoke job on any PR that touches `ui/`
  (`ui-phone-smoke.yml`) — one runner slot for both, since slots are the
  scarce resource there.

  Its first run, on the code before the fix, measured the bug: with the soft
  keyboard open and the pointer off the stage, `a`, `Shift+A`, Space, Enter,
  Tab, Escape and the arrows reached the host twice, and Ctrl+V pasted on the
  host AND typed the browser's clipboard; Backspace, Delete, Home, F2 and
  Ctrl+C arrived once. ⚠️ The recorder keeps who sent each frame on purpose:
  a count that happens to add up to one is not the same as one owner.

  ```mermaid
  flowchart LR
      D["vite dev :4174<br/>e2e-harness/softkbd.html"] --> PW["Playwright<br/>Chromium · hasTouch"]
      PW --> K["press · insertText · IME · paste"]
      K --> L["window capture listener<br/>routeKeyEvent → applyKeyRoute"]
      K --> M["MobileKeyboard.vue<br/>input · compositionend · keydown"]
      L --> R["recorder: the frame + who sent it"]
      M --> R
      R --> A{"one owner<br/>per key?"}
  ```

## The data-channel worker harness (FR-135 R3)

`ui/e2e-harness/dcworker.spec.ts` runs the real `rc-dc-worker.ts` in a real Chromium on both arms of
`roomler-rc-dc-worker` ([remote-control.md §11.14.1](remote-control.md#11141-the-channel-in-the-worker-roomler-rc-dc-worker)).
jsdom has no `RTCPeerConnection`, no transferable channel and no WebCodecs, so only a browser can say whether it
takes the transfer, whether the moved channel's events reach the worker, and whether frames still decode once the
main thread is out of the path. `dcworker.ts` loops two peer connections in one page: the "viewer" side opens
`video-bytes` and moves it through the real `moveVideoChannelToWorker`, as `startDcPath` does, and the "agent"
side encodes a moving 320×180 picture with `VideoEncoder` (VP9 profile 0, else H.264, else AV1) and sends it framed
as the agent frames it, 13-byte header and 16 KiB messages. It needs no agent and no server. It runs with
`bun run test:harness`, beside the soft-keyboard harness, on the Vite dev server, and CI runs it with that job on
any PR that touches `ui/`.

| Case | Asserts |
|---|---|
| the relay | every frame decodes, the page's channel is not a husk, `fwd` counts the page's hop, and the far end's close reaches the page |
| the channel in the worker | the transfer is taken and the page is left a closed husk, the worker says it has the channel (`attached`) before it opens, every frame decodes off the moved channel, `fwd` counts nothing while `arr_gap` counts every arrival, `queueArrMs` is read, and the far end's close reaches the worker |
| a refused transfer | `DataCloneError` leaves the channel on the page, whole, and the relay carries every frame |
| every case | the size the worker paints is the picture's, 320×180. Chromium's software VP9 decoder reports a coded width 64 px wider, and with `classifyCrop` acting on VP9 this read 384×180 ([remote-control.md §11.14](remote-control.md#1114-one-data-channel-worker-fr-135-r3)) |

```mermaid
flowchart LR
  D["vite dev :4174<br/>e2e-harness/dcworker.html"] --> PW["Playwright Chromium"]
  PW --> E["VideoEncoder<br/>agent side"] -->|"video-bytes, 16 KiB"| V["viewer side"]
  V -->|"relay or transfer"| W["rc-dc-worker"]
  W --> R{"every frame decoded?<br/>fwd · arr_gap · close"}
```

⚠️ It proves the mechanism and not the gain: two peers on one loopback say nothing about a main thread under a
real page's load at 60 Mbit/s. That is S11's read, on a real session (FR-135 §8.2). Only Chromium runs here, so
Firefox's and Safari's transfers are unread.

## In-crate Rust unit tests

The load-bearing ones: `remote_control` locks the **wire format** (every `rc:*`
tag pinned, ObjectId-as-hex, pipe-separated `Permissions`) so a rename is a
deliberate break; agent-side crates cover encoder cascades, config migration,
ACLs, and overlay internals under their feature flags. The
**whole** `roomlerd --lib` suite also runs natively on Windows, in `ci.yml`'s
`windows-agent-sessions` job (#2886) — every `#[cfg(windows)]` test, with the features the
table below names; before it, the Windows jobs ran filtered subsets and a Windows-only failure
in an unfiltered module was invisible until someone ran the suite on a Windows box.

**The wizard's spawn gate** (`agents/roomler-setup/src/spawn_gate.rs`, FR-129 C) parses the source
of everything the wizard runs on Windows with a Windows build's `cfg` applied, and fails on a
program named by a bare literal or by an expression it has not been told about. It runs in
`cargo test -p roomler-setup --lib` on every OS, because it reads source, so a Linux runner guards
the Windows path. A new spawn on that path is a decision someone writes down in its table.

> [!WARNING]
> **A test that reads its own log lines goes through `roomler-log-capture`** (#3403). With one
> dispatcher registered, a parallel test's thread can make a capture miss a line its own thread
> logged (FR-90 P2i-1). The helper holds the second dispatcher, and clippy refuses a scoped
> default anywhere else: [Reading a test's own log lines](#reading-a-tests-own-log-lines-3403).

Flakes fixed on 2026-10-30, and what each one teaches:

> [!WARNING]
> **Two in-process webrtc-rs peers swap SDPs after gathering completes, never by trickle.**
> `add_ice_candidate` refuses a candidate that arrives before the far side's remote
> description (`ErrNoRemoteDescription`), and a test that ignores the refusal and loses every
> candidate both ways never connects. `privacy_dc` (10-30) and `control_dc_record` (10-28) hit
> their 30 s `on_data_channel` timeout that way in CI. The pattern: `exchange` in
> [`privacy_dc.rs:426`](../agents/roomlerd/tests/privacy_dc.rs#L426), as `dc_throughput.rs`'s
> `connect` always did; `control_dc_record` and `file_dc` follow it too.
>
> All three run in `ci.yml`'s recorder job, "Recorder tests (FR-85)", on every push to master
> and every PR that is not docs-only: `control_dc_record` in its "Test the recorder (FR-85)"
> step, `privacy_dc` and `file_dc` in steps of their own
> ([`ci.yml:883`](../.github/workflows/ci.yml#L883),
> [`:893`](../.github/workflows/ci.yml#L893)). A file under `agents/roomlerd/tests/` runs only
> where a step names it, and no step named `file_dc` until #4598.

> [!WARNING]
> **A Mongo TTL index deletes on a monitor pass every 60 s, at any moment after expiry.** A test
> that expires a row and then reads it races that pass: "one pairing row … 0" once in the
> integration lane (#3084). Don't count passes around the read to excuse a missing row:
> `serverStatus.metrics.ttl.passes` moves when a pass *ends*, so a pass still running has
> deleted the row and not been counted. Hold the sweep off in the test's own database instead:
> `pairing_tests`' `hold_off_the_ttl_sweep`
> ([`pairing_tests.rs:206`](../crates/tests/src/pairing_tests.rs#L206)) checks the index is
> the product's, then gives it an hour's grace with `collMod`.

> [!WARNING]
> **An external tool's deadline in a test is the test's, sized for the busiest runner.**
> `thread_dump`'s own-process test gave macOS's `/usr/bin/sample` 20 s, while ~830 other tests
> ran on a 3-CPU runner and `sample` read the whole test binary's symbols. It failed 26 times
> in three days. It now allows 120 s and a second try, and its panic prints how long each try
> took ([`thread_dump.rs:890`](../agents/roomlerd/src/thread_dump.rs#L890)). `exec`'s
> open-feed test is the same shape. Its "well before the deadline" was half of 60 s, and the
> busy Windows runner once needed 35.3 s to start PowerShell and echo, so it now runs under a
> deadline four times the others'.

Fixed since:

> [!WARNING]
> **A lib test that runs the signalling loop in process holds the probe's fixture for the whole
> run** (#3548). `signaling::run` starts the capability probe, and in a test binary the probe's
> child is the test binary itself. So each such test ran the real probe, and its fallback answer
> filled the process's first answer at a moment no other test controlled. Two probe tests failed
> whenever it landed inside them. The probe's state is now one value, `ProbeState`, and a test
> that asks whether there is an answer holds an instance of its own. A loop test is a plain
> `#[test]` that takes `caps::loop_fixture()`
> ([`caps.rs:2618`](../agents/roomlerd/src/encode/caps.rs#L2618)) and runs its body with the
> fixture's `block_on`. The first answer is in, the probe counts as started (no thread, no
> child), and `DENY_ENV_LOCK` is held, so no probe test runs beside the loop: unlocked, a loop's
> session ask landed in a retry test's quiet wait and held that test, and the lock, for 60 s.
> Each loop test ends by asserting that `caps_probe_spawns()` is zero. The pattern:
> [`unenrolled.rs:543`](../agents/roomlerd/src/unenrolled.rs#L543).

> [!WARNING]
> **A unit test announces a sleep on an announcement of its own, never on the process's**
> (#4743). Every signalling loop a lib test runs in process reads the one sleep announcement: a
> dial inside an announced sleep is held, and a connection that comes up inside one is told at
> once to say goodbye, so the loop sends `rc:agent.sleeping`, clears every session setup and
> closes its socket. `sleep_notice`'s reconnect test announced a sleep there for about 150 ms,
> behind a lock no other module took. A `session_setup_cells` cell that ran in that window lost
> its connection about 30 ms after its hello and failed at "the device answers the request", not
> at the end of its 20 s `PATIENCE`. Beside that test at `--test-threads=2` it failed 19 runs in
> 20, every other cell of the module failed the same way, and with one test thread it passed 20
> in 20: in a whole run it failed only when its turn on `DENY_ENV_LOCK` fell inside that window.
> The two tests that announce now make an `Announcement` of their own and pass it to
> `register_control_on` and `hold_for`
> ([`sleep_notice.rs:226`](../agents/roomlerd/src/sleep_notice.rs#L226),
> [`:351`](../agents/roomlerd/src/sleep_notice.rs#L351)); only the OS hooks write the
> process's ([`:323`](../agents/roomlerd/src/sleep_notice.rs#L323)). A test that needs the real
> one runs in a binary of its own, as `crates/tests/tests/sleep_announce_agent.rs` does.

> [!WARNING]
> **A cell that races a grace puts nothing but the step under test inside it** (#3443).
> `control_dc_record`'s pick-up cells drop a controller's session, and that controller's next
> session must find the recording still held by the reattach grace. Until #3443 the next
> session's whole setup sat between the drop and its status: a peer pair, ICE, DTLS, SCTP and the
> `record` channel's open. Nothing bounded it, a loaded host took seconds, and once in 76 runs the
> grace stopped the recording first (`session_ended`), so the cell read `idle` with an empty id.
> Each cell now sets its next session up before the drop and attaches it after
> ([`control_dc_record.rs:611`](../agents/roomlerd/tests/control_dc_record.rs#L611)), so only
> the status crosses the drop. Attach after, not before: `peer_replaced` marks every live handler
> of the session, so a next session attached before a re-offer would be marked with the old one.
> A cell that needs the drop seen before it asks now waits for that itself (the channel watch
> looks every 500 ms), because the setup no longer hides the wait. A failed pick-up prints when
> the status was asked and answered, counted from the drop, the grace and the recorder's last
> stop reason and detail ([`:863`](../agents/roomlerd/tests/control_dc_record.rs#L863)), which
> tells the grace's stop from a recorder that ended by itself. A longer grace, a longer sleep or
> a retry would have kept the dependency. To falsify the cells by hand,
> `ROOMLERD_TEST_NEXT_SESSION_DELAY_MS=15000` sets each next session up 15 s later
> ([`:836`](../agents/roomlerd/tests/control_dc_record.rs#L836)). Set up after the drop, eight
> cells fail: six read `idle` with an empty id, and the two grace-poll cells say they prove
> nothing, because the grace looked again first. Set up before it, they pass.

### Reading a test's own log lines (#3403)

A test that asserts on what it logged goes through **one helper**: the crate
`roomler-log-capture` ([`crates/log-capture/src/lib.rs`](../crates/log-capture/src/lib.rs)), a
dev-dependency of every crate whose tests capture and of nothing else. No other test code sets a
scoped default: clippy refuses one anywhere else, and so does a text gate that no attribute
silences (below).

| The test needs | It calls |
|---|---|
| a subscriber for one closure, the common case | `roomler_log_capture::with_default(subscriber, f)` |
| a capture held for as long as it reads: an async test, a capture kept in a struct | `roomler_log_capture::set_default(subscriber)`, which returns a `Scope` |
| the same, with a `Dispatch` it already holds | `with_dispatch` / `set_dispatch` |
| a future, captured each time it is polled | `roomler_log_capture::with_default_async(dispatch, fut).await` |
| the plain-text buffer most captures read | `Captured`, written by `roomler_log_capture::fmt(log.clone())` or `layer(..)`, read with `text()` and `saw(line)` |

**Why one helper.** With only one dispatcher registered, `tracing` caches a callsite's interest
from the default of whichever thread reaches it first. A parallel test's thread with no subscriber
caches `never`, and a capture on the test's own thread then never sees that line (FR-90 P2i-1;
#3317's extauth capture, #4351's timeout lines, the node core's config saves). The fix was copied
by hand into every capture, a second registered dispatcher beside it, and a capture that forgot it
lost lines. The helper's `Scope` holds that second dispatcher for the capture's whole life and drops
its scope first ([`lib.rs:85`](../crates/log-capture/src/lib.rs#L85)). `Dispatch::none()` is
no second dispatcher, because it never registers: the probe
([`another_thread_first.rs`](../crates/log-capture/tests/another_thread_first.rs)) turns red with
it. If a `tracing` upgrade changes how interest is cached, the helper is the one file to change,
and the probe says whether it must.

**Assert what the capture saw before what it must not.** A capture that holds nothing passes every
"this line is absent" check. So a test that asserts an absence first asserts a line its own thread
logged on the same path (`saw`, or a count), then reads the absence from that same text: the
media-plan test asserts `heard` before `!hz=5000`
([`session_media_plan_tests.rs:358`](../crates/tests/src/session_media_plan_tests.rs#L358)), and the
agent-socket test asserts one line found before it reads the absent fields from it
([`agent_socket_end_tests.rs:66`](../crates/tests/src/agent_socket_end_tests.rs#L66)).

**The lint.** The root `clippy.toml` lists six `disallowed-methods` for the scoped default:
`tracing::subscriber::{set_default, with_default}`, `tracing::dispatcher::{set_default,
with_default}`, `tracing::instrument::WithSubscriber::with_subscriber` and
`tracing_subscriber::util::SubscriberInitExt::set_default`. Only the helper and three production
callers carry `#[expect]`, each saying why: the clipboard's and enigo's drops on a dead X connection
(#3918), and the node core's hold of the start's WARN lines until the subscriber exists.
`WithSubscriber::with_current_subscriber` is left out: it carries the caller's dispatcher into a
spawned future, which is how production hands a subscriber on, and it is no capture. A
process-global subscriber (`try_init`, `set_global_default`) is another class, and the lint does
not cover it.

**The text gate (#4696).** clippy reports every `disallowed-methods` entry under one lint,
`clippy::disallowed_methods`. So an `#[expect]` or `#[allow]` written for any other entry also hides
these six for its whole scope. #3938's `fmt` entries are the ones a hand-written capture meets,
because it builds a `fmt` subscriber, and a fn-level expect for them hides the function's
`tracing::subscriber::set_default` beside it: clippy reports nothing. So
[`scripts/scoped-default-audit.cjs`](../scripts/scoped-default-audit.cjs) reads the calls by name,
whatever attribute covers them. It reads every `.rs` file under `agents/` and `crates/` except the
vendored forks, which the workspace excludes, with comments and literals blanked. It refuses each of
the six:

| Form | Example |
|---|---|
| a path | `tracing::subscriber::set_default(..)`, a leading `::`, a turbofish, the function as a value, `tracing_core::dispatcher::set_default` (re-exported by `tracing`) |
| an import | `use tracing::subscriber::set_default;` then `set_default(..)`, renamed with `as`, or through a glob |
| a module import | `use tracing::subscriber;` then `subscriber::with_default(..)`, a renamed crate, the trait imported and called by path |
| a crate path | `super::set_default(..)` or `crate::dispatcher::set_default(..)`, reaching a name another file imports |
| a qualified path | `<S as SubscriberInitExt>::set_default(..)` |
| a method | `.with_subscriber(..)`, and `.set_default()` with no argument. The config builder's `.set_default(key, value)` takes two and passes |
| a re-export | a `pub use` of one, so that no other crate can call it by a name of its own |

The callers it allows are listed by file, function and path
([`ALLOWED`, `scoped-default-audit.cjs:86`](../scripts/scoped-default-audit.cjs#L86)): the helper's
`scoped` and `polled`, and the three production callers above. A second call in a listed function
is refused like any other, and a new production caller is a reviewed edit of that list. The audit also
fails when its six differ from #3403's entries in the root `clippy.toml`, or when a listed caller is
no longer in the tree. A fault names the file, the line, the form, the path and the fix: move the
capture onto `roomler_log_capture`, or, for production code that is no capture, add the caller to the
list in review. The job `scoped-default-audit`
([`ci.yml:3517`](../.github/workflows/ci.yml#L3517)) runs the self-test and then the audit on every
PR and master push, docs-only ones too. The self-test plants 37 cells: #4696's shape (a
fn-level #3938 expect over a `fmt` subscriber and `tracing::subscriber::set_default`), each form above, a
listed path in an unlisted function, and both drifts, each of which must read exactly one fault. It
also plants the sound forms, which must read none: the config builder, the helper's own names, the
paths in comments and strings, the look-alikes and a vendored fork.

```bash
node scripts/scoped-default-audit.cjs --selftest && node scripts/scoped-default-audit.cjs
```

### Tests that change a real desktop (#3813)

A native `cargo test` runs on someone's own machine. A unit test that writes the real clipboard,
moves the pointer or replaces the keyboard layouts does that to the session of whoever is at it.
One did: the clipboard round trip ran in every native run that built `clipboard`, with no
opt-in, and replaced what a developer had copied. Each such test now runs only under an opt-in.
CI sets it in steps whose runner has nobody at its screen. Without it the test prints a skip line
and passes.

| Opt-in | Tests | What they do | CI step that sets it |
|---|---|---|---|
| `ROOMLERD_TEST_REAL_CLIPBOARD=1` | the clipboard round trip, every OS ([`clipboard.rs:4335`](../agents/roomlerd/src/clipboard.rs#L4335)); the change gate on X11 ([`:2633`](../agents/roomlerd/src/clipboard.rs#L2633), which also needs `ROOMLERD_TEST_X11=1`) and on a Mac ([`:3545`](../agents/roomlerd/src/clipboard.rs#L3545)) | write the clipboard; on X11, take `CLIPBOARD`, which empties it | "The real clipboard on X11", "… on a Mac", "… on Windows" ([`ci.yml:1316`](../.github/workflows/ci.yml#L1316), [`:1708`](../.github/workflows/ci.yml#L1708), [`:3760`](../.github/workflows/ci.yml#L3760)) |
| `ROOMLERD_TEST_X11=1` | `capture::pointer::x11_tests` ([`pointer.rs:325`](../agents/roomlerd/src/capture/pointer.rs#L325)), `capture::x11_cursor::x11_tests` ([`x11_cursor.rs:422`](../agents/roomlerd/src/capture/x11_cursor.rs#L422)) and `input::layout_x11`'s `x11_real_switch_round_trip` ([`layout_x11.rs:838`](../agents/roomlerd/src/input/layout_x11.rs#L838)), which until #3813 ran on any display they reached; and, from before, `indicator::x11`, `capture::xwayland_probe_tests`, `keep_busy::host_x11` and `virtual_desktop`'s X tests | move the pointer, set the root cursor, replace the layouts with `setxkbmap` and leave `us` behind, send XTest input, put a window up | the Xvfb step, "The recorder's pointer (FR-85 P1d) and keep busy (FR-92 P3) on X11" ([`ci.yml:1207`](../.github/workflows/ci.yml#L1207)) |

- **The gate.** A real-clipboard test calls `clipboard::real_clipboard_opted_in` first
  ([`clipboard.rs:2611`](../agents/roomlerd/src/clipboard.rs#L2611)). Only `1` opts in. Once it
  is set, a clipboard that does not open is a failure, so a step that sets it cannot pass by
  running nothing. The decision is a pure function
  ([`:2602`](../agents/roomlerd/src/clipboard.rs#L2602)) whose test neither reads nor sets the
  variable: a test that set it would open the gate for every real-clipboard test running beside
  it.
- **How a step proves it.** Each "real clipboard" step runs the clipboard module twice, from a
  build its job already has. The first run has no opt-in. A sentinel put on the clipboard before
  it (`xclip`, `pbcopy`, `Set-Clipboard`) must still be there afterwards, and each test's skip
  line is grepped: that is what a developer's own run has to leave alone. The second run has the
  opt-in, and each test's own line is grepped. The sentinel check was RED on the code before
  #3813, on X11 and on a Mac.
- **One test at a time (#3876).** Both runs of each step pass `--test-threads=1`, so that each
  grep finds its line whole. The runs without the opt-in are
  [`ci.yml:1327`](../.github/workflows/ci.yml#L1327),
  [`:1715`](../.github/workflows/ci.yml#L1715) and [`:3768`](../.github/workflows/ci.yml#L3768).
  A skip line is one `eprintln!` of four pieces, the variable's name and the test's among them
  ([`clipboard.rs:2614`](../agents/roomlerd/src/clipboard.rs#L2614)). Stderr is not buffered,
  so each piece is a write of its own. On several threads, libtest prints a finished test's
  `test NAME ... ok` while other tests still run, and those writes can land between the pieces.
  The grep then misses a line that was printed, and the step fails after every test passed: it
  did on macOS and on Windows. One at a time, libtest prints a test's name before the test
  starts and its result after it returns, so while a test runs, libtest writes nothing and no
  other test runs. A new step that greps a line a test prints runs its tests the same way.
- **A new test** that writes the real clipboard calls `real_clipboard_opted_in` first, and gets
  a line to grep in its OS's step. One that changes an X display runs only under
  `ROOMLERD_TEST_X11=1`. That variable alone never opens the clipboard: a developer may set it to
  run the X11 tests against their own display.

> [!WARNING]
> **A WSL shell is the same desktop.** Under WSLg `DISPLAY` is `:0`, and WSLg shares the X
> `CLIPBOARD` with the Windows clipboard. A test run in WSL reaches the clipboard and the display
> of the person at the Windows machine, as a native run does. Set neither opt-in there.

### How tests bind (#4500)

On Windows, the first UDP bind or TCP listen a program makes on an address other than loopback
asks the person at the machine whether to allow it. Cargo names a test binary after its crate and
a hash (`roomlerd-<hash>.exe`), so every new target dir or rebuilt hash is a program Windows has
not seen, and its prompt reads as if the installed daemon were asking. Until #4500 the `roomlerd`
lib tests and the vendored webrtc crate's own tests raised it on every fresh build: webrtc-rs
gathers host candidates on every interface and opens an mDNS socket on the multicast port, and
production code that tests reach bound `0.0.0.0`. So a test binds loopback, and a webrtc-rs peer
that a test builds gathers loopback candidates only.

| A test opens | It stays on loopback through | Where |
|---|---|---|
| a webrtc-rs peer of its own | `test_net::api()` or `setting_engine()`: an IP filter that keeps loopback, `set_include_loopback_candidate(true)`, mDNS `Disabled`, and the sockets it asks a STUN or TURN server from on loopback, `set_ice_server_socket_bind(Loopback)` (#4549) (`confine_to_loopback`) | [`test_net.rs:104`](../agents/roomlerd/src/test_net.rs#L104), [`webrtc_dc.rs:80`](../crates/tunnel-core/src/transport/webrtc_dc.rs#L80) |
| a peer on a vnet | `test_net::vnet_setting_engine()`: mDNS off and no filter, since a vnet's addresses are virtual | [`test_net.rs:114`](../agents/roomlerd/src/test_net.rs#L114) |
| a webrtc-rs peer of its own in an integration test: the DataChannel harnesses `file_dc`, `privacy_dc` and `control_dc_record` in `agents/roomlerd/tests/` (#4598); `dc_throughput`'s pair, `dc_track_codec`'s browser and the browsers of `crates/tests` (#4611) | `confine_to_loopback` on each peer's engine, called directly, since `test_net` is out of an integration test's reach (below) | [`file_dc.rs:325`](../agents/roomlerd/tests/file_dc.rs#L325), [`privacy_dc.rs:464`](../agents/roomlerd/tests/privacy_dc.rs#L464), [`control_dc_record.rs:778`](../agents/roomlerd/tests/control_dc_record.rs#L778), [`dc_throughput.rs:53`](../agents/roomlerd/tests/dc_throughput.rs#L53), [`dc_track_codec.rs:59`](../agents/roomlerd/tests/dc_track_codec.rs#L59), [`session_carrier_tests.rs:432`](../crates/tests/src/session_carrier_tests.rs#L432) |
| a peer on a vnet in an integration test: `l4_latency`'s controller, and its session through the L0 hook (#4611) | `set_vnet` with mDNS `Disabled` on each engine; the session peer is passed `Gather::AllInterfaces`, since a loopback filter would leave the vnet no address | [`l4_latency.rs:690`](../agents/roomlerd/tests/l4_latency.rs#L690), [`l4_latency.rs:724`](../agents/roomlerd/tests/l4_latency.rs#L724) |
| production code: the relay probe, the local TURN host, the exit's UDP dial (a forward's UDP flow, on either transport) | a switch that is the identity outside the lib's own tests (`cfg!(test)`): `any_v4`, and `any_v6` for an IPv6 target | [`relay_probe.rs:90`](../agents/roomlerd/src/relay_probe.rs#L90), [`rc_local_turn.rs:205`](../agents/roomlerd/src/rc_local_turn.rs#L205), [`dialer.rs:88`](../agents/roomlerd/src/tunnel/dialer.rs#L88) |
| production's session peer (#4611) | `rc_engine(setting, gather)`: where the session's loop says, through its `OrgCtx`. `OrgCtx::primary` and `secondary` write `Gather::AllInterfaces`, for which `rc_engine` returns the engine as it came; in the lib's own tests it confines whatever it is passed. It confines through `confine_to_loopback`, so a confined session peer also asks a STUN or TURN server from a socket on loopback (#4549). A test in another crate asks for loopback with `OrgCtx::with_rc_gather(Gather::LoopbackOnly)`, or passes `Gather::LoopbackOnly` as the last argument of `AgentPeer::new` for a session peer it builds itself | [`peer.rs:528`](../agents/roomlerd/src/peer.rs#L528), [`test_net.rs:51`](../agents/roomlerd/src/test_net.rs#L51), [`signaling.rs:971`](../agents/roomlerd/src/signaling.rs#L971) |
| production's tunnel peers (#4631) | `test_net::gather(asked)`: where the caller says, and loopback in the lib's own tests whatever it says. The answerer is asked by its loop, through the same `OrgCtx` field as the session peers; a flow's offerer by its hub, through `SessionParams::gather` into tunnel-core's driver, which confines the peer in tunnel-core's own tests as `TunnelPeer::new` does. `TunnelPeer::new_with` confines either peer through `confine_to_loopback`, so a confined tunnel peer also asks a STUN or TURN server from a socket on loopback (#4549). `OrgCtx::primary`, `OrgCtx::secondary` and `TunnelClientHub::new` write `Gather::AllInterfaces`, and so does the CLI's own `SessionParams`. A test in another crate asks for loopback with `OrgCtx::with_rc_gather(Gather::LoopbackOnly)` for the answerers and `TunnelClientHub::new_with(.., Gather::LoopbackOnly)` for the offerers | [`tunnel/peer.rs:105`](../agents/roomlerd/src/tunnel/peer.rs#L105), [`client_mgr.rs:420`](../agents/roomlerd/src/tunnel/client_mgr.rs#L420), [`driver.rs:1145`](../crates/tunnel-core/src/driver.rs#L1145), [`test_net.rs:72`](../agents/roomlerd/src/test_net.rs#L72), [`forward.rs:449`](../agents/roomler-cli/src/forward.rs#L449) |
| tunnel-core's `TunnelPeer` | `TunnelPeer::new` reads `cfg!(test)`, which holds only in tunnel-core's own tests; a test in another crate calls `new_with(.., Gather::LoopbackOnly)` | [`webrtc_dc.rs:112`](../crates/tunnel-core/src/transport/webrtc_dc.rs#L112) |
| a QUIC endpoint: tunnel-core's `QuicPeer`, the agent's `AgentQuicPeer` (#4548) | the test passes `QuicSocket::Loopback` to `server_with`, `client_with` or `setup_with`, in either crate (no `cfg!(test)`). quinn then gets a loopback socket as an `AsyncUdpSocket` of tunnel-core's own, which quinn-udp never sees, so its GSO probe never binds `[::]:0`. A bind off loopback is refused. Production's `server`, `client` and `setup` pass `QuicSocket::Quinn`, quinn's own socket | [`quic.rs:392`](../crates/tunnel-core/src/transport/quic.rs#L392), [`quic_peer.rs:418`](../agents/roomlerd/src/tunnel/quic_peer.rs#L418) |
| a peer in the vendored webrtc crate's own tests | under `cfg(test)`, `create_agent` confines an engine the test left at its defaults (no filter, no vnet), its STUN and TURN client sockets too | [`ice_gatherer.rs:349`](../crates/vendored/webrtc/src/ice_transport/ice_gatherer.rs#L349) |
| a peer, an agent loop, a session peer, a tunnel client hub or a tunnel peer in an integration test, left without its switch | no switch at run time: [`scripts/test-peers-audit.cjs`](../scripts/test-peers-audit.cjs) reads the test sources and fails the PR, naming the file, the line and the fix (#4611, #4631, below) | [`ci.yml:3490`](../.github/workflows/ci.yml#L3490) |

`cfg!(test)` is true only in the build of the crate whose tests run. That is why each switch
lives in the crate that binds, and why a caller in another crate passes `Gather`. Outside a test
build every switch returns production's own value, so a daemon on a real host binds as before.

An integration test is such a caller. The `roomlerd` it links is built without `cfg(test)`, so
`test_net` is out of its reach (`pub(crate)`, with its engines `cfg(test)`) and a production peer
it drives gathers where the test says. Its own peers call `confine_to_loopback`, or sit on a vnet
with mDNS off. An agent loop it runs (`signaling::run`) is given its `OrgCtx` as
`.with_rc_gather(Gather::LoopbackOnly)`, and every session peer and tunnel answerer that loop
builds gathers on loopback; a session peer it builds itself is passed `Gather::LoopbackOnly`
(#4611). A tunnel client hub it builds is `TunnelClientHub::new_with(.., Gather::LoopbackOnly)`,
and the offering peer of every `webrtc-dc-v1` flow driven on it gathers on loopback (#4631).
Production builds every `OrgCtx` through `primary` or `secondary`, which write
`Gather::AllInterfaces`, and calls `with_rc_gather` nowhere, so a daemon's sessions and tunnel
answerers gather on every interface, as before
(`a_daemons_session_peers_gather_on_every_interface` pins it,
[`signaling.rs:11097`](../agents/roomlerd/src/signaling.rs#L11097)). It builds its hubs with
`TunnelClientHub::new`, which writes `Gather::AllInterfaces`, and never with `new_with`, so a
daemon's flows gather on every interface too (`a_daemons_tunnel_flows_gather_on_every_interface`
pins it, [`client_mgr.rs:2940`](../agents/roomlerd/src/tunnel/client_mgr.rs#L2940)). The CLI writes
`Gather::AllInterfaces` into its own `SessionParams`, and no integration test drives its tunnel.

Left unconfined, `file_dc`'s peers gathered on all eight addresses of a WSL host in mirrored mode.
With the tests in parallel, each peer took about 7 s to gather, and 9 of 10 runs hit the 15 s
per-test timeout (#4598). `dc_track_codec`, unconfined, bound nine sockets off loopback on a WSL
host (four mDNS on the multicast group, three IPv4 host candidates, two link-local IPv6); confined,
it binds one on `127.0.0.1` and one on `::1` (#4611). The socket webrtc-ice asks a STUN or TURN
server from follows the confinement since #4549. The test server hands every session of the
agent loops in `crates/tests` a public STUN server, and a confined session peer asks it from
loopback, which reaches no public server.
So those sessions gather no server-reflexive candidate, and their pair is on loopback, as it was.

A test whose subject needs a bind off loopback says so in `#[cfg_attr(windows, ignore = "...")]`.
It runs on Linux CI and in no plain run on Windows:

| Tests | Why they bind off loopback |
|---|---|
| `ice_lifetime_tests`' `an_unanswered_mdns_resolution_ends_with_the_agent` | its subject is mDNS, on port 5353 |
| tunnel-core's `transport::quic::tests::the_production_socket_carries_a_stream_both_ways` | its subject is production's QUIC socket, quinn's own, and quinn-udp probes GSO on a socket it binds to `[::]:0` (on Windows once a process, at a connection's first send). Every other cell that gives QUIC a UDP socket, the agent's and tunnel-core's, builds its endpoints on `QuicSocket::Loopback` (#4548), except `quic_from_socket_loopback_roundtrips`, whose subject is the `*_from_socket` constructors, which hand the socket to quinn-udp |
| tunnel-core: `overlay::direct`'s `os_src_ip_for_returns_a_source_on_a_routable_dst`, `overlay::runtime`'s `lan_egress_socket_gate_off_then_on_selects_socket`, `transport::quic`'s `host_candidates_are_dialable_or_empty` | their subject asks the OS for a route's source address with a `connect()` on a socket bound to `0.0.0.0` (`os_src_ip_for`, `host_candidates`) |
| tunnel-core: `overlay::netcheck`'s `relay_band_probe_round_trips_via_the_allocation`, `overlay::relay_link`'s `single_relay_dialer_tracks_without_request_and_builds_raw_to_anchor_r` | their subject is the single-relay dialer's bind, a fresh socket on `0.0.0.0`, and the dialer reads its source as `os_src_ip_for` does |
| tunnel-core: `transport::quic`'s `quic_from_socket_loopback_roundtrips` | it gathers host candidates (`host_candidates` above), and quinn-udp probes GSO on the sockets it is handed, on `[::]:0` |
| `roomler-cli`'s `cli::tests::broken_pipe::a_deleted_tunnel_client_exits_7_after_one_dial` | it runs the CLI's `forward --transport quic` end to end, and that QUIC client is production's, bound on `0.0.0.0:0` ([`driver.rs:1917`](../crates/tunnel-core/src/driver.rs#L1917)); its server and the device it reaches are on loopback. Its subject is SIGPIPE, so its module is `#[cfg(unix)]` and no Windows build holds it (#4639) |
| vendored webrtc: `test_ice_gather_mdns_candidate_gathering` | its subject is mDNS, on port 5353 |

One tunnel-core cell is ignored on Windows for a reason other than a bind. `overlay::runtime`'s
`mbb_promotes_probe_on_handshake_latch` takes an hour off `Instant::now()`, which panics on a
Windows host up for less than an hour, as a CI runner is (#4634).

**How CI holds it.** `arm` in [`scripts/test-binds-audit.ps1`](../scripts/test-binds-audit.ps1)
turns on WFP auditing ("Filtering Platform Connection") and binds two UDP canaries of its own, on
`0.0.0.0` and `127.0.0.1`. After the tests, `report` binds an end canary, UDP on `127.0.0.1`, and
reads Security events 5158 (bind) and 5154 (listen) each second until the log holds it, for 60 s at
most. It reads once more 2 s later and reports from that read. The log holds an event a moment after
the bind. In #4550's first run, `report` read the log a second after a test's two binds on
`0.0.0.0`, and neither was in it. Every UDP bind and every TCP listen of the test binary's image must be on
loopback; a TCP bind with no listen is an outgoing connection and raises no prompt. A run whose log
has no start canary measured nothing and fails. So does a run whose log never held the end canary:
it exits 2 and names the canary's port and the wait. A binary that never ran fails too: each image
must make a bind, unless the run says that its tests may bind nothing (`TEST_BINDS_MAY_BIND_NOTHING=1`,
the report's `-MayBindNothing`), and a bind off loopback fails such a run as any other. Each bind
off loopback is printed with its time, to be read against the test output.
[`scripts/test-binds-run.sh`](../scripts/test-binds-run.sh) wraps a command in both halves. Two
lanes run under it:

- `ci.yml`'s `windows-agent-sessions`: the whole `roomlerd --lib` suite, as three shards since
  FR-166 ([`ci.yml:2258`](../.github/workflows/ci.yml#L2258)); and its `windows-agent-extras`:
  tunnel-core's lib tests with the overlay features
  ([`:3793`](../.github/workflows/ci.yml#L3793)) and the CLI's
  ([`:3796`](../.github/workflows/ci.yml#L3796)), each under an audit of its own binary (#4550).
  Shard 1 of `windows-agent-sessions` runs the slow set alone, the `tcp_shape` cells, which bind
  nothing, and says so ([`ci.yml:2256`](../.github/workflows/ci.yml#L2256)); shards 2 and 3 run the
  same binary under the same pattern and keep the rule. The two jobs run on a master push, and on a PR that changes what they are built from: tunnel-core,
  the CLI, `tcp-turn-conn`, the vendored forks, the workspace's `Cargo.toml` or `Cargo.lock`, the
  audit's scripts or `ci.yml` (the `changes` job's `binds`, [`ci.yml:83`](../.github/workflows/ci.yml#L83)).
  They are built first, outside the audit, and each run is cut off by GNU `timeout`, so a test
  that hangs on Windows still leaves its report.
- `test-binds.yml`'s `vendored-webrtc-windows`: the vendored webrtc crate's own tests
  ([`scripts/vendored-webrtc-test.sh`](../scripts/vendored-webrtc-test.sh)), on a PR or a master
  push that changes the vendored `webrtc`, `webrtc-ice`, `webrtc-sctp` or `rtp`, the audit scripts
  or the workflow. Also on a change to `crates/tcp-turn-conn`, a path dependency of the
  webrtc-ice fork, or to the workspace's `Cargo.lock` (#4945): both Windows jobs build from a
  copy of it, so a bump of tokio, webrtc-util or turn moves them with no line of the forks
  changing. Its `report-cases` job runs the report on eleven made-up event sets
  ([`scripts/test-binds-audit-test.ps1`](../scripts/test-binds-audit-test.ps1)). One of them,
  `no-end`, is a log without the end canary, and the report must exit 2 on it. On Linux the
  same tests run in full, the one ignored on Windows too, as the `webrtc` entry of `ci.yml`'s
  `vendored-tests` matrix ([below](#the-tests-of-the-vendored-forks-4503)). That matrix holds
  one entry per fork, so the Windows run is a job of `test-binds.yml`.
- `test-binds.yml`'s `vendored-webrtc-ice-windows` (#4945): the vendored webrtc-ice fork's
  reader cells, `agent_reader_test`, on the same triggers. Two of them are Windows's own: a
  host candidate that drew an ICMP port-unreachable, which Windows reports as WSAECONNRESET on
  the socket's next receive, still answers a binding request, and one under a flood of them
  answers within the reader's bound
  ([remote-control.md](remote-control.md#1124-a-candidates-reader-reads-on-past-an-error-about-an-earlier-datagram-4945)).
  `cargo test` passes a name filter that matches nothing, so the job counts the cells that
  passed and fails on fewer than the nine there are. The rest of the fork's suite stays off
  Windows: its agents gather on every interface. On Linux the seven cells of every platform run
  with the whole suite, as the `webrtc-ice` entry of the matrix.

`arm` changes the machine's audit policy, so it refuses to run outside GitHub Actions unless it is
given `-OnThisMachine`.

The bind audit watches those two lanes at run time and never an integration test; #4550 extends it.
Its static counterpart is [`scripts/test-peers-audit.cjs`](../scripts/test-peers-audit.cjs)
(#4611). It reads every test source under `agents/*/tests`, `crates/*/tests` and `crates/tests/src`,
never `crates/vendored/`, with comments and string literals blanked, and fails:

- an `APIBuilder::new()` whose engine is not confined: through `confine_to_loopback`, or on a vnet
  with mDNS off;
- a `signaling::run(` whose `OrgCtx` is not given `.with_rc_gather(Gather::LoopbackOnly)`;
- an `AgentPeer::new(` not passed `Gather::LoopbackOnly`, unless its function puts the session on
  a vnet with mDNS off through the L0 hook;
- a `TunnelClientHub::new(`, whose flows build their offering peers on every interface, and a
  `TunnelClientHub::new_with(` not passed `Gather::LoopbackOnly`;
- a `TunnelPeer::new(`, every interface outside tunnel-core's own tests, and a
  `TunnelPeer::new_with(` or an `AgentTunnelPeer::accept_offer(` not passed `Gather::LoopbackOnly`.

It cannot follow an alias or an engine made in another file, so a test writes its peers in these
forms. `--selftest` plants each fault and each sound form, 25 cells. The `ci.yml` job
`test-peers-audit` runs the self-test, then the audit, on every PR and master push, docs-only ones
too ([`ci.yml:3490`](../.github/workflows/ci.yml#L3490)). On master's tree before #4611 the audit
found 23 faults, and before #4631 13 more: the tunnel client hubs of `crates/tests`.

A new test that needs a socket binds `127.0.0.1:0` or `[::1]:0` and builds its peers through
`test_net`, and its QUIC endpoints with `QuicSocket::Loopback`. A STUN or TURN server it gathers
from listens on loopback, where the confinement binds the agent's sockets for it; an
`AgentConfig` built by hand sets `server_socket_bind: ServerSocketBind::Loopback` itself (#4549).
An integration test, out of `test_net`'s reach, passes its peers' engines through
`confine_to_loopback`, gives an agent loop's `OrgCtx` `.with_rc_gather(Gather::LoopbackOnly)`,
builds a tunnel client hub with `TunnelClientHub::new_with(.., Gather::LoopbackOnly)` and passes
a session peer or a tunnel peer it builds `Gather::LoopbackOnly`, in the forms `test-peers-audit`
reads. Where production code binds the
socket, its address goes through a `test_net` switch.
Where production code binds an address the test hands it, the test hands it loopback: the SSH
interception probes the overlay address its TUN factory is given with a bind and a listen
(`warn_if_os_listener`), so `ssh_mint`'s `intercepts_ssh` gives it `127.0.0.1`. A TURN
allocation in tunnel-core's tests goes through `allocate_turn_relay_from` with the egress
`Some((Ipv4Addr::LOCALHOST, None))`, the source pin production uses for the corp-VPN rescue,
so its TURN client socket binds loopback where `allocate_turn_relay` would bind `0.0.0.0`.
On Linux, `strace -f -e trace=bind,listen` on a test binary lists every bind with its address; run
directly, outside cargo, the binary needs `CARGO_MANIFEST_DIR`.

## CI & special lanes

| Lane | What it does |
|---|---|
| `ci.yml` | fmt + clippy (`--workspace -D warnings`, which compiles no test code, then `--all-targets` on the audited server crates, the capture helper and the agent-side crates whose tests capture that no other Linux lane lints (#3403), and every `roomler-ai-mod-*` crate through [`scripts/clippy-audited-crates.sh`](../scripts/clippy-audited-crates.sh), whose module list is read from the workspace, #3594) + tests + frontend build on every push to master and every PR. A **docs-only PR** (every changed path under `docs/`, a top-level `*.md` or `.claude/`, renames by both paths) skips the sixteen heavy jobs: the Rust lanes, the macOS and Windows jobs, both FFmpeg jobs, the profiles build and the vendored forks' tests. The docs audits and the frontend build, which builds the docs site, still run (FR-6 wave 35, the `changes` job at `ci.yml:54`, its path rule at `:77`). "Rust checks" passes a docs PR whose lanes all skipped, and fails if the `changes` job did not succeed (`:1491`). A push to master always runs everything |
| `installer-smoke.yml` | On a Windows runner: installs, audits and uninstalls the freshly built per-User MSI; upgrades, reinstalls, repairs and uninstalls the per-Machine MSI over its running service, and upgrades it once more while a test process holds `roomlerd.exe` open, failing on any boot-time delete that run leaves of a file in the install folder (the one installer run here that may end 3010, the restart its hold asks for; [`:1533`](../.github/workflows/installer-smoke.yml#L1533), #4196); upgrades the newest released MSIs of both flavours at or below the branch's version to the branch's, so a ref behind the newest release still upgrades (#3774). Every installer run goes through one runner ([`installer-smoke.yml:143`](../.github/workflows/installer-smoke.yml#L143), #3754) that waits for that process alone, fails the step past a 300 s deadline or on any exit but 0, prints the MSI log's `RESTART MANAGER` and held-in-use lines, and saves a process list with image paths and the service logs; a negative control proves the deadline on every run ([`:241`](../.github/workflows/installer-smoke.yml#L241)). Each per-Machine step has a timeout of its own (6 or 10 min, well under the job's 40; [`:1186`](../.github/workflows/installer-smoke.yml#L1186), #3810), so a step that never returns fails by itself and the evidence step runs, which adds the boot time, the System events 1074, 41 and 6008 since the job began and the service's state ([`:1951`](../.github/workflows/installer-smoke.yml#L1951)). A runner that goes away mid-job leaves a step that never reports an end: GitHub closes the job `cancelled` 5 min past its 40 min timeout, with the evidence step still `pending`. When the Windows job does not succeed, a check job on a fresh Ubuntu runner reads it through the API ([`:2910`](../.github/workflows/installer-smoke.yml#L2910), #3810), writes which steps reported an end and which did not, as an error annotation and in its summary, and ends 1. When not every step of attempt 1 reported an end, the workflow `installer-smoke-rerun`, which GitHub runs from the default branch's copy when the smoke run completes, asks GitHub to re-run that one job once, as attempt 2 of the same run, unless one of its guards refuses. Attempt 2 is never re-run by this workflow, and until a re-run replaces the lost job's check the run reads `cancelled` (the flow, the guards and the known limits: [below](#a-lost-windows-job-is-re-run-once-3810)). The per-Machine service is opted out of the live update channel from its first start: `ROOMLERD_AUTO_UPDATE=0` goes into the machine environment, from which each spawn builds the worker's environment ([`:1198`](../.github/workflows/installer-smoke.yml#L1198)), and the step fails if a log of the service says its updater was armed. On a macOS runner: installs the pkg with the live update channel shut by the product's own opt-out marker (`/etc/roomler/disable-auto-update`) until the job's last install, which asserts the update helper is installed by default; every step that runs the bundle's `roomlerd` first checks that its `--version` is the build's (#3774); `roomlerd caps` must report `has_input_permission` and `permissions` consistently, and the hosted image grants both Screen Recording and Accessibility |
| `deb-bare-image.yml` | On a PR that changes what a `.deb` declares: packages the latest release's binaries with the checkout's control file through the lane's own `cargo deb`, installs them on five bare images on both arches, by apt and by the real `install.sh`, and starts them. A control proves the check still refuses agent-v0.4.190, and for the reason that matters: the package does not start, not a container that could not reach its mirror (#3710). The release lane runs the same script on what it is about to publish (`verify-linux-debs`) — [installation.md](installation.md#what-a-bare-host-needs-3204) |
| `ci-apt-selftest.yml` | On a PR or a master push that changes the apt helper (`.github/actions/ci-linux-system-deps/`), `apt-seed-install`, `scripts/deb-bare-check.sh`, a release workflow or itself (#3710): the helper's offline tests against stub binaries, shellcheck, and actionlint (pinned) over every workflow that calls the helper, the release workflows included, which no PR runs. Then fault cells on `ubuntu-latest`, `ubuntu-22.04` and `ubuntu-22.04-arm` (healthy, the runner's own resolver dead, every resolver dead, and on arm64 only `ports.ubuntu.com` dead): a functional resolver-fault control on each job's own throwaway runner, which drops DNS answers carrying the Ubuntu mirror names and nothing else, proves the fault took effect before a cell's result counts, and proves at the end that it was hit. Each cell asserts the helper's failover, bounds and single `::error`, a container's resolver before and after the failover, and how `deb-bare-check.sh` reads a dead mirror (exit 3, never a package failure) — [build-caches.md](build-caches.md#5-how-apt-reaches-the-mirrors) |
| `selfhost-coturn.yml` | On a PR or a master push that changes either compose file, `turnserver.conf`, `.env.selfhost.example` or the check: starts the file's own coturn, with the stack it needs, and runs `scripts/selfhost-coturn-check.sh`, which fails a crash loop, a coturn left outside the server's namespace, a refused CreatePermission to the public address, a relay that carries no bytes, and a hole in the deny list. It runs on `docker-compose.selfhost.yml` with a documentation address as the public one, three times in a row, because a run that costs too many relay ports fails on its own leftovers; then after a `kill -9` of the server's process, on the same file with the example's defaults, and on `docker-compose.yml`. It pulls the published server image and compiles no Rust, so a run takes minutes. `scripts/selfhost-smoke.sh` runs the same check after a full install — [self-hosting.md](self-hosting.md#the-turn-relay) |
| `ci.yml`'s agent suites in shards (FR-166, jobs `rust-agent` and `rust-agent-overlay`, [`ci.yml:646`](../.github/workflows/ci.yml#L646); `windows-agent-sessions` and `windows-agent-extras`, [`ci.yml:2149`](../.github/workflows/ci.yml#L2149)) | The agent's Linux suite (`--features vp9-444,…`, about 5,450 tests) runs as **three shards**, each a job on a runner of its own, and the lane's other steps (the vp9-444 check, tunnel-core's and the CLI's suites, the kernel TUN, DERP) run in `rust-agent-overlay`. The Windows `--lib` suite (about 5,200 tests) runs the same way, each shard under the bind audit, beside `windows-agent-extras` (the real clipboard, tunnel-core's and the CLI's audited runs). Each shard runs [`scripts/test-shard.sh`](../scripts/test-shard.sh): it lists the suite through cargo, plans the shards with [`scripts/test-shard-plan.cjs`](../scripts/test-shard-plan.cjs), whose head says how, and runs its own. Shard 1 takes the real-time `media_delivery::shaped_link::tcp_shape` cells (two of about 220 s, which more cores do not shorten), and the other two the rest, dealt by unit: the shortest path prefix of a test's name that only tests starting with it contain, since libtest matches a filter anywhere in a name. A shard runs its units' prefixes and skips every earlier shard's, and the last shard skips them all, so each test runs in exactly one shard whatever a filter matches. A shard is handed filters, not names: a third of the suite's names is about 120 KB, and a Windows command line holds 32,767 characters. Before its run, each shard lists every shard's arguments through the test binary and fails unless they partition the suite as planned; after it, it fails unless libtest's result counts exactly the tests it was handed. The planner's self-test runs on every PR (job `test-shard-plan`). A job split off a lane starts warm from that lane's cache ([build-caches.md](build-caches.md#1-where-the-caches-live)) |
| `ci.yml`'s long lanes in parts (FR-166, jobs `windows-overlay-clippy`, [`ci.yml:1933`](../.github/workflows/ci.yml#L1933); `windows-recorder`, [`ci.yml:2296`](../.github/workflows/ci.yml#L2296); `macos-overlay-check`, [`ci.yml:1501`](../.github/workflows/ci.yml#L1501)) | Three lanes whose steps are many builds, one after another, each run as a matrix of **three parts**, each a job on a runner of its own. Each step runs in one part (its `if` names `matrix.part`), the parts grouped by the builds their steps share and measured per step, and each step is as it was. The Windows clippy lane: tunnel-core, roomlerd, the launcher, the LocalAPI, the MSI's DLL and the companion; the setup wizard and its EXE; the overlay and the privacy curtain. The Windows recorder: clippy and the identity rule's units; the pointer and FR-135's capture cells; the machine tree, the identity rule end to end and keep busy's host. The macOS overlay check: the agent's Mac-only units in their one test build; the agent's feature sets, each checked (its no-features check now a step of its own, "cargo check agent (lib and bins, no features)"); tunnel-core, the LocalAPI, the companion, the wizard, node-core, the packaging and the utun. A part's result is its own (`fail-fast: false`), and a part's cargo cache is a family of its own that starts from its lane's ([build-caches.md](build-caches.md#1-where-the-caches-live)). As single jobs the three took 12.8 to 22.6 min on master |
| `integration-tests.yml` | The integration suite against a real MongoDB and Redis, as **eight shards** (FR-6 waves 24 and 27; eight since 2026-12-10, when the repository had moved to the organisation's Enterprise runner pool). Each shard lists the same test binaries and sorts the (test, binary) pairs, so every shard computes the same plan: shard 1 runs the binaries under `crates/tests/tests/`, each a process of its own (`caps_probe_retry`'s one test takes about 6 min), and shards 2 to 8 take every seventh test of the crate's main binary with `--exact`. Between them the shards run each test once. Each shard must report every test it was handed, and the whole listing must clear a floor. 2 threads per shard, each with its own mongod: at 4 threads against one mongod, the dropped test databases' files reached the 64,000-descriptor ceiling and mongod aborted. Dispatch inputs: `filter`, `threads`, `mongo_tmpfs`, `report_time` (per-test durations and the slowest tests, in the step summary) |
| k8s e2e (`scripts/e2e-k8s.sh`, `Dockerfile.agent-e2e`) | The suite against a standing cluster namespace — validates the real multi-pod topology |
| Nightly (`scripts/e2e-nightly.sh`) | Full E2E against the current prod tag, **with the specs from the commit that image was built from** (master's can run ahead of the image: #2573), diffed against an expected-failures list; regressions file an issue. With the **agent-e2e harness** up, its six remote-session specs run against three synthetic-frame agents — [below](#the-agent-e2e-lane-fr-114) |
| vmtest (`roomler-ai-deploy/vmtest/vmtest.sh`, on demand) | Installs the product the way users do on throwaway Win11 / Ubuntu-Wayland / ARM / macOS VMs, enrols against prod, proves remote desktop + overlay + `roomler-desktop`, destroys the VM; one issue per failing condition, closed on green — [vmtest.md](vmtest.md) |
| **Overlay stress lane** (FR-81, `vmtest.sh run --lane stress`) | A throwaway VM enrolled into the **fleet** org measures latency distributions, SSH success, bulk transfer and carrier stability against the real fleet, on a direct and a forced-relay arm — [below](#the-overlay-stress-lane-fr-81) |
| **L0 latency harness** (FR-16, `ci.yml` recorder job) | A real remote-desktop session in one process measures capture → decode latency, and the bench probe's input → decoded-frame round trip (L4 in process), on one clock, over a simulated link, and proves it can fail — [below](#the-l0-latency-harness-fr-16) |
| **The Windows `roomlerd --lib` suite** (#2886, `ci.yml` job `windows-agent-sessions`) | The whole agent unit-test suite natively on Windows — `cargo test -p roomlerd --lib --features overlay-l3,ssh-server,system-context --no-fail-fast`, about 4,100 tests (4,140 on 2026-11-25; 2,400 when the lane began), one step, every test in parallel. Until 2026-10-25 the three Windows jobs each ran a **filtered subset**, so tests compiled into this very binary (`replaced_binary`, `win_service::companion_spawn`) ran on Windows nowhere, and two Windows-only failures went unseen until #2889. The filter was the only cost: about 8 s of a 5.5–7.2 min job is tests, the rest builds the binary from the restored cache. The media half (`full-hw`, `vp9-444`, `ffmpeg-encoder`) stays with `windows-recorder` and `windows-overlay-clippy`, which compile its Windows-only cells. ⚠️ Three things the first full runs surfaced were fixed at the source rather than retried or ignored: a `config_set` of **any** key re-seeded the process-global `files_dir` (now only a set of `files_dir` does); a sync `#[test]` was the first caller of `netstate::handle()`, whose lazy spawn needs a tokio context; and on the runner itself — a host no daemon has ever written under `%PROGRAMDATA%\roomler` — the staging sentinel's fallback to that root errored, so it now lists the nearest existing ancestor. A failure green on every enrolled dev box and red on a fresh runner is what this lane exists to find. ⚠️ On this runner, a clock reading is not a unique name. Two staging tests spawned back to back read the same 100 ns tick and shared one folder, so the first to finish deleted the other's upload (#2956). A temp name shared by parallel tests needs a counter as well as the time. ⚠️ A test's deadline is sized for that runner unless the deadline is what it tests. Under the whole suite, a PowerShell one-liner (the auto shell `exec::tests` use) took 8–10+ s to run, and a 10 s deadline made those tests the lane's most frequent red (#3002). ⚠️ A stall is not a slow start, and no deadline fixes one. Twice, on 2026-11-19 and 11-25, the four `exec::session_lifetime` cells whose PowerShell calls `Start-Process` started within 4 s of each other and all four sat silent to their 120 s deadline, against about 1.5 s green, while a cmd cell beside them passed (#4444). Each such cell now takes a turn (`exec::session_lifetime::Turn`, held by the pty and Roomler SSH quiet-shell cells too), its deadline counts from the turn, and a red says where its chain stopped: the stand-in's start, its runtime, the pty, PowerShell's start, `Start-Process`, or the pid file's write, with the stand-in's own output, its folder and what of it still runs. Since #3813 a step of its own follows the suite with `clipboard` added, so the suite builds and runs as before: the clipboard module without the opt-in, with a sentinel on the runner's clipboard that must survive, then the round trip with it ([above](#tests-that-change-a-real-desktop-3813)). Since #4500 the suite runs under the bind audit: a UDP bind or TCP listen off loopback by the test binary fails the step, even when every test passed ([above](#how-tests-bind-4500)). Since #4550 tunnel-core's lib tests and the CLI's follow it in the same job, each under the audit, on a master push and on a PR that changes what they are built from. On 2026-11-28 they added about 4 min to the job: a 3.2 min build of both, then 58 s for tunnel-core's run and 5 s for the CLI's. That is why the job's ceiling was 50 min, not 40. Since #4858 a step after the clipboard one runs the suite's four desktop-handle cells again from its build, with their output, and fails unless each printed its count (the row "The desktop-handle cells measured, not skipped" below). Since FR-166 (#4928) the suite runs as three shards, `Windows agent unit tests N/3`, each a job on a runner of its own with a 30 min ceiling, planned and held to the plan as the Linux suite's shards are (the row "`ci.yml`'s agent suites in shards" above). The bind audit wraps each shard's run and not its listings (`test-shard.sh --wrap 3`). The desktop-handle cells run on shard 2. The clipboard step and tunnel-core's and the CLI's audited runs moved, unchanged, to `windows-agent-extras` (ceiling 40 min), whose cache starts from this job's |
| **The tests' binds on Windows** (#4500, `test-binds.yml`) | On a PR or a master push that changes the vendored `webrtc`, `webrtc-ice`, `webrtc-sctp` or `rtp`, the bind audit's scripts or the workflow: the vendored webrtc crate's own tests on a Windows runner under the bind audit, and the audit's report on eleven made-up event sets ([above](#how-tests-bind-4500)). On Linux those tests run in the `vendored-tests` matrix (#4503, below). The `roomlerd` lib suite's audit runs in `windows-agent-sessions`, in each of its three shards (FR-166), on the build that shard already makes; tunnel-core's and the CLI's, since #4550, run in `windows-agent-extras`, on a build of their own |
| **Every peer a test builds gathers on loopback** (#4611, `ci.yml` job `test-peers-audit`, [`ci.yml:3490`](../.github/workflows/ci.yml#L3490)) | On every PR and master push, docs-only ones too, in seconds and with no `needs`: the audit's self-test on planted peers, then [`scripts/test-peers-audit.cjs`](../scripts/test-peers-audit.cjs) over every test source. It fails a webrtc-rs peer, an agent loop, a session peer, a tunnel client hub or a tunnel peer that an integration test leaves unconfined. The static counterpart of the bind audit, which #4550 extends ([above](#how-tests-bind-4500)) |
| **The desktop companion on Windows** (#3940, `ci.yml` job `windows-overlay-clippy`, step "The desktop companion on Windows — clippy + unit tests (#3940)", [`ci.yml:2113`](../.github/workflows/ci.yml#L2113)) | `cargo clippy -p roomler-desktop --all-targets -- -D warnings`, then `cargo test -p roomler-desktop --bins`, natively on Windows and with no features, as the release builds the companion. Before it no lane compiled the companion's `#[cfg(windows)]` code: its unit tests ran on Linux (step "Test the desktop companion (roomler-desktop)") and macOS only `cargo check`ed it. So a Windows-only error or lint first showed up in the release build: in the login start (the Run key), the service start's spawn with no inherited handles, the panels' capture exclusion or the machine-wide config path. It runs with `ROOMLERD_TEST_REQUIRE_ELEVATED=1`, as the setup wizard's step does, so the machine-config cases (`commands::tests::machine_config`, [desktop-companion.md](desktop-companion.md) §3.3) fail on a runner that is not elevated instead of skipping. The step sits beside the setup wizard's, in a job whose cache already holds the wizard's Tauri 2 tree; the companion's adds `tray-icon` and `protocol-asset`. The job's cache cap rose to 11,000 MB with it ([build-caches.md](build-caches.md#4-growth-control-the-accretion-gc)) |
| **The Windows jobs' shell** (#3352, [`scripts/windows-shell-guard.sh`](../scripts/windows-shell-guard.sh)) | Every `ci.yml` job on a Windows runner runs its `run:` steps in bash, which GitHub starts with `-eo pipefail`, so a step stops at its first failing command. Under the runner's default pwsh the LAST native command decided a step: six steps ran `cargo clippy … -D warnings` and then `cargo test`, and a lint was printed while the step passed with the tests. The default is set per job, because a workflow-wide bash would add `pipefail` to every Linux step. A guard in `rust-lint` fails a Windows job that leaves it out, after it has refused a planted workflow. A step that needs PowerShell says `shell: pwsh` and checks `$LASTEXITCODE` after each native command, which is also the rule in the release and installer workflows, whose Windows steps are PowerShell by design |
| **The vendored forks' own tests** (#4503, `ci.yml` jobs `vendored-tests` and `vendored-lanes-audit`, [`ci.yml:3353`](../.github/workflows/ci.yml#L3353)) | Each crate under `crates/vendored/` that has a `Cargo.toml`, six forks, runs its own tests in an entry of one matrix job, against the workspace's `Cargo.lock`, and each entry is a check of its own, `Vendored <fork> tests`. It runs on every push to master and every PR that is not docs-only. An audit on every PR fails a fork with no entry and an entry that names no fork. Not yet in the `rust` aggregator's needs. The `webrtc` fork's tests also run on Windows, under the bind audit, in `test-binds.yml` (#4500) — [below](#the-tests-of-the-vendored-forks-4503) |
| **A test sets a scoped default only through the capture helper** (#4696, `ci.yml` job `scoped-default-audit`, [`ci.yml:3517`](../.github/workflows/ci.yml#L3517)) | On every PR and master push, docs-only ones too, in seconds and with no `needs`: the audit's self-test on planted calls, then [`scripts/scoped-default-audit.cjs`](../scripts/scoped-default-audit.cjs) over every workspace source. It fails any of #3403's six scoped-default paths outside the capture helper and the production callers it lists, in every form clippy would see, whatever `#[expect]` or `#[allow]` covers the call, which clippy cannot do, because its six entries are one lint with every other `disallowed-methods` entry ([above](#reading-a-tests-own-log-lines-3403)) |
| **The SYSTEM service's capture arm on every PR** (#4813, `ci.yml` job `windows-recorder`, step "The recorder's pointer — Windows capture compiles, lints, and its units pass") | `system_context::dxgi_direct` is the SYSTEM service's capture on every Windows SCM install. It compiles only with `system-context`, `mf-encoder` and `scrap-capture` all on (`agents/roomlerd/src/lib.rs:320-321`, `agents/roomlerd/src/system_context/mod.rs:72-73`), and this step is the one PR lane that turns on all three. Its `cargo clippy … --tests -- -D warnings` lints the arm, and its `cargo test` runs the arm's units that need no desktop (`system_context::dxgi_direct`). Before #4813 no PR lane built the arm, so a compile error or a new lint there merged green and surfaced first in `installer-smoke.yml` after the merge, or at the tag. The lane has no `ffmpeg-encoder`, so code that only an FFmpeg caller uses carries that gate too (`primary_output_device`). |
| **FR-135's capture cells and keep busy's Windows host on every PR** (#4870, `ci.yml` job `windows-recorder`, steps "FR-135's capture cells — the CPU pool, D3D12, the gpu-cross child's rules and the COPY queue's readback (#4870)" and "Keep busy's Windows host — its units, built with enigo-input (#4870)") | `capture::cpu_pool`, `system_context::d3d12`, `system_context::gpu_cross` and `system_context::copy_readback` (FR-135 R17's CPU pool, D3D12 copies, `gpu-cross` child and COPY-queue readback) compile only with `system-context`, `mf-encoder` and `scrap-capture` all on (`agents/roomlerd/src/capture/mod.rs`, `agents/roomlerd/src/system_context/mod.rs:77-84`). The one step built with those, "The recorder's pointer" (#4813's row), filters for other modules, so the first step runs their 28 cells from that step's test binary, one at a time with `--nocapture`: three `copy_readback` cells return early when WARP refuses D3D12 or a step of the copy, and print a line ending `skipped`, which then sits beside the cell's name. `keep_busy::host_win` (FR-92, and FR-164's wait on a lock or a secure desktop) compiles only on Windows with `enigo-input` (`agents/roomlerd/src/keep_busy/mod.rs:59-60`), which no other Windows test lane builds. The second step adds `enigo-input` to the same features and runs its 2 cells, for one more build of roomlerd's tests (2 min 17 s on the runner). In the PR's run 47474807405 all 30 cells passed, none ignored and none skipped: the runner's WARP device did the three cells' D3D12 work. Before #4870 no lane ran any of them: the pointer step's clippy linted the four modules' cells without running them, and no Windows lane compiled keep busy's two. |
| **The desktop-handle cells measured, not skipped** (#4858, `ci.yml` jobs `windows-agent-sessions` (its shard 2, since FR-166) and `windows-recorder`, steps "The desktop-handle cells measured, none skipped (#4858)" and "The layout thread's desktop-handle cell measured, not skipped (#4858)") | The cells that count the handles a SYSTEM-context worker's desktop threads leave behind ([remote-control.md](remote-control.md) §18.2): `desktop threads`, `WinSta0 attaches`, `capture threads` and `cursor threads`, which the whole suite builds, and `layout threads`, which builds only with `enigo-input` and `system-context`, so among the Windows test lanes only keep busy's build has it (#4870's row). A cell counts only where the test's user opens the input desktop. Elsewhere it prints a `skipped:` line and passes. Each cell counts in a process of its own (`handle_cell::alone`) and echoes that process's output, which libtest keeps unless the run has `--nocapture`, so in the whole suite a cell's `ok` says that it built and did not fail, not that it counted. Each step runs its cells again from a build its job already has (the same features, so nothing builds), `--exact --nocapture --test-threads=1`, and tees their output to a log under `$RUNNER_TEMP`. [`scripts/handle-cells-measured.sh`](../scripts/handle-cells-measured.sh) then reads that log: a `skipped:` line fails the step, and so does a label with no line `<label>: 32 runs: the handle count grew by <n>`. A leak is still the cell's own assert's to fail, and the step ends there, before the check. Both steps run with `!cancelled()` after the step whose build they use, so a red in one never hides another's evidence |

Known environmental failures (conference specs without forwarded RTC ports,
mailpit-dependent flows, the containerized-Chromium Google-OAuth redirect test)
are tracked in `scripts/e2e-expected-failures.txt` rather than papered over.

### Long lanes in parallel (FR-166)

The jobs of a `ci.yml` run start together on the organisation's runners, so the run takes about as long as its
longest job. FR-166 cut each lane that took more than 12 min warm into jobs that each take less, and kept the work as
it was: every test and every check still runs, each exactly once.

```mermaid
flowchart LR
  CH["changes"]
  SK["the heavy jobs skip"]
  subgraph HV["the heavy jobs, all at once"]
    direction TB
    subgraph SH["an agent suite in three shards"]
      A["rust-agent 1/3 to 3/3"]
      W["windows-agent-sessions 1/3 to 3/3, under the bind audit"]
    end
    subgraph BE["the lane's other steps, beside its shards"]
      AO["rust-agent-overlay"]
      WE["windows-agent-extras"]
    end
    subgraph PA["a lane in three parts, a step in one part"]
      WC["windows-overlay-clippy 1/3 to 3/3"]
      WR["windows-recorder 1/3 to 3/3"]
      MC["macos-overlay-check 1/3 to 3/3"]
    end
    OT["the other lanes, as they were"]
  end
  RC["Rust checks"]
  CH -->|a PR that changes code, or master| HV
  CH -->|a PR that changes only docs| SK
  A --> RC
  AO --> RC
  OT -->|lint, unit, the recorder's two| RC
```

**A suite in shards.** Each shard runs [`scripts/test-shard.sh`](../scripts/test-shard.sh), which holds a shard to a
plan that every shard computes alike from the suite's own listing:

```mermaid
flowchart TB
  L["cargo test … -- --list: every test's name"] --> P["test-shard-plan.cjs: each shard's filters and skips"]
  P --> V["each shard's arguments listed through the test binary"]
  V -->|the lists hold every test once, as planned| R["this shard's run, under the wrapper if any"]
  V -->|any test missing, doubled or misplaced| F1["the shard fails before it runs"]
  R --> N["libtest's result line"]
  N -->|ran exactly the tests it was handed| OK["green"]
  N -->|any other count| F2["the shard fails"]
```

The slow set, `media_delivery::shaped_link::tcp_shape::`, runs alone in shard 1. On Windows each shard runs under the
bind audit ([above](#how-tests-bind-4500)). Shard 1's real-time cells bind nothing, so its audit takes
`-MayBindNothing`; shards 2 and 3 run the same binary under the same pattern and keep the rule that it makes a bind.

**A lane in parts.** A matrix of three parts, each a job on a runner of its own. A step's `if` names the one part it
runs in, and the parts are grouped by the builds their steps share, from each step's measured time.

**A split-off job starts warm.** Each new job and each part has a cache family of its own. Until its first master run
publishes that family, it restores its lane's (`fallback-family`,
[build-caches.md](build-caches.md#1-where-the-caches-live)).

**Measured** on PR run 48670804583 of 2026-12-10, the first with every phase in place. Its first job started and its
last ended 10.7 min apart.

| Lane | As one job: median of eight master runs | Its jobs on that PR run |
|---|---|---|
| Windows agent unit tests | 22.7 min | shards 9.9, 6.8 and 6.8 min; `windows-agent-extras` 10.4 |
| Windows recorder identity (FR-85) | 21.1 | parts 8.9, 5.8 and 7.5 |
| Windows overlay clippy | 19.9 | parts 7.8, 7.7 and 7.1 |
| Agent tests (vp9-444, overlay, kernel TUN) | 18.5 | shards 8.2, 7.3 and 5.3; `rust-agent-overlay` 6.5 |
| macOS overlay compile check | 17.7 | parts 9.4, 7.5 and 4.8 |

The run's longest jobs are lanes FR-166 left whole: `ffmpeg-encoder` (10.5 min), lint (10.1) and the recorder tests
(9.8). A master run reads slower than a PR run: master run 48643081444 ran the Windows recorder's steps about 1.5 times
as long as PR run 48637958652 did, on the same cache.

### A lost Windows job is re-run once (#3810)

A hosted runner that goes away mid-job (Windows restarted, the network lost, the runner's
process ended) cannot report the end of the step it was running. GitHub closes such a job
`cancelled` 5 min past its 40 min timeout
([`installer-smoke.yml:118`](../.github/workflows/installer-smoke.yml#L118)). In every loss
read so far, the step it was running stayed `in_progress` and every later step `pending`, the
evidence step among them although it runs on any failure or cancel, and the only annotation was
"The job has exceeded the maximum execution time of 40m0s". The job's check then reads
`cancelled`, and so does the run. Only a re-run of the same run, as attempt 2, replaces that
check, and a job cannot re-run its own run while the run is in progress. So the smoke run only
says what it read, and a second workflow asks for the re-run once the run has completed.

```mermaid
sequenceDiagram
    participant W as Windows job
    participant C as check job
    participant G as GitHub
    participant L as installer-smoke-rerun
    Note over W,C: attempt 1 of an installer-smoke run
    W--xG: a step never reports an end
    G->>W: closed cancelled, 5 min past its 40 min timeout
    G->>C: started, since the Windows job did not succeed
    C->>G: reads the job's steps, prints what it read, exits 1
    G->>L: the run completed, the default branch's file runs
    L->>G: G1, G2, the decision, then G3 last
    alt not every step reported an end, and every guard passes
        L->>G: re-run that one job, by its job id
        G->>W: attempt 2 of the same run, the check job after it
    else every step reported an end, or a guard refuses
        L->>L: one summary line that says why, exits 0
    end
```

| Part | Where | What it does |
|---|---|---|
| The decision | [`scripts/job-steps-ended.sh:13-20`](../scripts/job-steps-ended.sh#L13-L20) | `complete` when GitHub lists at least one step of the job and every one of them reports `completed`, `incomplete` otherwise. Neither the job's conclusion nor its annotations decide. Its lines name no cause: the job's conclusion, the steps that reported an end other than success or skipped, the steps that reported none with the API's own status word, GitHub's annotations, and whether the job is re-run ([`:174-181`](../scripts/job-steps-ended.sh#L174-L181)). Each control character in a string from the API is printed as a space, so no step name can start a line of its own |
| The check job | [`installer-smoke.yml:2907-2949`](../.github/workflows/installer-smoke.yml#L2907-L2949) | Runs in the smoke run when the Windows job neither succeeded nor was skipped, unless the run was cancelled first ([`:2910`](../.github/workflows/installer-smoke.yml#L2910)). It only reads (`actions`, `checks`, `contents`), prints the decision's lines as an error annotation and in its summary, and ends 1 whenever it runs. Its name, "Did every step of the Windows job report an end? (#3810)", is true on both attempts |
| The listener | [`installer-smoke-rerun.yml:36-39`](../.github/workflows/installer-smoke-rerun.yml#L36-L39) | Starts when an `installer-smoke` run completes, always from the default branch's file, and acts only on attempt 1 of a run that did not succeed ([`:53`](../.github/workflows/installer-smoke-rerun.yml#L53)). Its one job holds `actions: write` and `contents: read` ([`:58-60`](../.github/workflows/installer-smoke-rerun.yml#L58-L60)) and checks out the default branch's two scripts with no credentials kept, never a pull request's code ([`:62-68`](../.github/workflows/installer-smoke-rerun.yml#L62-L68)). One concurrency group per smoke run ([`:46-48`](../.github/workflows/installer-smoke-rerun.yml#L46-L48)) makes a second delivery of the same event wait for the first, so that its G1 reads the run's attempt after any re-run the first one asked for |
| The re-run | [`scripts/job-steps-ended-rerun.sh:88-149`](../scripts/job-steps-ended-rerun.sh#L88-L149) | G1: the run's live attempt is 1 ([`:88-92`](../scripts/job-steps-ended-rerun.sh#L88-L92)). G2: in attempt 1 the check job is listed and reads neither `skipped` nor `cancelled`, and the Windows job is listed ([`:94-108`](../scripts/job-steps-ended-rerun.sh#L94-L108)). The decision, on that same list ([`:110-119`](../scripts/job-steps-ended-rerun.sh#L110-L119)). G3, read last: no smoke run created after this one exists for the same branch, event and head repository ([`:121-141`](../scripts/job-steps-ended-rerun.sh#L121-L141)). Then ONE request, `POST /repos/{owner}/{repo}/actions/jobs/{job_id}/rerun`, which re-runs the Windows job and the check job that needs it ([`:143-149`](../scripts/job-steps-ended-rerun.sh#L143-L149)). Whatever it prints of the run is plain log inside a `::stop-commands::` block whose token is random per run ([`:65-72`](../scripts/job-steps-ended-rerun.sh#L65-L72)). After it comes ONE line in the script's own words, with only numbers and GitHub's status words from the run, in the log and in its summary. It always ends 0 |
| The tests | [`scripts/job-steps-ended-test.sh`](../scripts/job-steps-ended-test.sh), the `job-steps-ended` job of [`ci.yml`](../.github/workflows/ci.yml) | The decision on the API data of five real runs whose Windows job failed or was lost, and on made-up replies built from one of them; the re-run script against a stand-in `gh`, a test for each guard, each of them red on a deliberately broken copy; and the job names the listener matches by equality, held equal to `installer-smoke.yml`'s. On every pull request |

Two runs read the flow after the merge, on 2026-11-15:

- Smoke run 43679591433 lost its Windows job in attempt 1 (`cancelled`, 12 of its 39 steps with
  no end). Listener run 43682860831 asked for the re-run with the listener's own token, so
  attempt 2's triggering actor reads `github-actions[bot]`, and the one-job endpoint re-ran the
  job that had ended `cancelled`. Attempt 2 passed.
- Smoke run 43684707567 lost its Windows job on both attempts. Listener run 43688211403 asked
  for one re-run; listener run 43692046103, for attempt 2's end, was skipped, and no attempt 3
  followed.

Known limits:

- Until a re-run replaces the lost job's check, the run reads `cancelled`, and a reader that
  reads the checks by name stops on it. When attempt 2 passes, its check job is skipped and that
  reader passes with no re-run by hand (smoke run 43679591433).
- Attempt 2 is never re-run by this workflow; a person can still re-run it by hand. If it does
  not succeed either, lost again or out of time, its check job prints what it read in attempt 2
  and ends 1, no third attempt follows, and that reader stops on it (smoke run 43684707567).
- A job whose every listed step reported an end is never re-run, whatever ended it: a step that
  failed, the job's own timeout while its runner still answered, a failed "Set up job", a runner
  shut down after its last step reported, or one lost after its last step but before "Complete
  job". The check job still prints what it read and ends 1.
- A push that lands between G3's read and the request is not seen. Whether a re-run enters the
  smoke's concurrency group again, GitHub's documentation does not say, and neither run of
  2026-11-15 showed it: neither branch had a newer smoke run. If it does, it could cancel that
  newer push's run.
- G3 does not see a run of the same branch created in the same second, and reads one page of
  100 runs.
- For a pull request from a fork, G3's branch filter on GitHub's side was not read; there G2 is
  the guard (a superseded run's check job does not run).
- A person's cancel that arrives after the check job has ended is still followed by one re-run:
  the API does not say who cancelled.
- Whether the run reads attempt 2 as soon as GitHub accepts the re-run is still not read: in
  smoke run 43679591433 the first read after the accept came 38 seconds later, and it read
  attempt 2. If the run does not, a second delivery in that window passes G1 and asks again;
  GitHub's answer to that is not documented, and the script then ends 0 with a warning.
- That the runner ignores a workflow command printed inside the `::stop-commands::` block is
  GitHub's documented behaviour, not shown here: in listener run 43682860831 no line inside
  the block was shaped like a command.
- When no attempt 2 follows, look at the `installer-smoke-rerun` runs in the Actions list: the
  one for that smoke run says in one summary line, which names the run's id, what it did and
  why. It ends 0 on every path it controls, because a red run would sit on the default branch's
  head, where nobody reading the smoke run looks; a cancel or its own 5-minute timeout
  ([`installer-smoke-rerun.yml:55`](../.github/workflows/installer-smoke-rerun.yml#L55)) ends
  it otherwise.
- From a re-run run, the newest files carry the attempt in their names: what attempt 2 uploads
  is named `installer-smoke-msis-attempt-2`, `installer-smoke-pm-msis-attempt-2` or
  `msi-logs-attempt-2` ([`installer-smoke.yml:1917`](../.github/workflows/installer-smoke.yml#L1917),
  [`:1934`](../.github/workflows/installer-smoke.yml#L1934),
  [`:1975`](../.github/workflows/installer-smoke.yml#L1975)). Take the highest attempt's: the
  plain name holds only what attempt 1 uploaded before it was lost.
- A re-run runs the real test again, so a failure that comes and goes can pass on attempt 2.

### The tests of the vendored forks (#4503)

Each crate under `crates/vendored/` that has a `Cargo.toml` is an upstream crate that carries
roomler's patches, and the root `Cargo.toml` puts it in place of the crates.io copy through
`[patch.crates-io]`. No fork is a workspace member, so no other `cargo test` in `ci.yml` builds
one, and the drift checks in `rust-lint` compare a fork's text with its `.patch` file, not what
it does. Until #4503 two of the six forks ran their own tests in CI, in the jobs `vendored-sctp`
(#3755) and `vendored-ice` (FR-148 P4). The matrix job `vendored-tests`
([`ci.yml:3353-3462`](../.github/workflows/ci.yml#L3353-L3462)) now runs one entry per fork,
each a check named `Vendored <fork> tests`, so the two old checks keep their names.

| Fork | Runner | What the entry runs | Skipped, by exact name | Tests, by hand with the entry's command |
|---|---|---|---|---|
| `rtp` ([`:3396`](../.github/workflows/ci.yml#L3396)) | ubuntu-latest | `--lib` | none | 68 passed |
| `scrap` ([`:3404`](../.github/workflows/ci.yml#L3404)) | ubuntu-latest, after the apt sets of `ci-linux-system-deps` | `--lib`. The fork has no tests: the entry builds its X11 arm, patched too, as a test binary, which links libxcb, so a test added to the fork runs from its first PR. The quartz and DXGI arms compile in the macOS and Windows jobs' agent builds | none | 0 |
| `webrtc` ([`:3409`](../.github/workflows/ci.yml#L3409)) | ubuntu-latest | `--lib`, with the `webrtc-sctp`, `webrtc-ice` and `rtp` forks given as `--config` patches: the fork calls their patched API, and against crates.io's copies it does not compile. On Windows, `test-binds.yml` runs the same tests under the bind audit, where the one that binds off loopback on purpose, mDNS gathering, is ignored ([above](#how-tests-bind-4500)) | none | 154 passed, 1 ignored upstream (`test_rtp_transceiver_stopping`) |
| `webrtc-ice` ([`:3418`](../.github/workflows/ci.yml#L3418)) | ubuntu-latest | `--lib`. Since FR-148 P4 the fork holds the carrier rank, and `agent_carrier_rank_test.rs` is its only proof. Since #4945, `agent_reader_test.rs` proves a candidate's reader; its two Windows cells run in `test-binds.yml` ([above](#how-tests-bind-4500)) | none | 148 passed on ubuntu-latest, the four mDNS cells and the seven reader cells among them. By hand on a WSL2 host the four were skipped and each passed alone; `test_udp_mux` fails there, and `test_agent_restart_both_side` can hang (below) |
| `webrtc-sctp` ([`:3422`](../.github/workflows/ci.yml#L3422)) | ubuntu-latest | `--lib` | `fuzz_artifact_test::packet_crash_artifacts` and `fuzz_artifact_test::param_crash_artifacts`: both read `fuzz/artifacts`, which the crates.io package does not ship | 181 passed |
| `wintun-bindings` ([`:3438`](../.github/workflows/ci.yml#L3438)) | windows-latest | `--lib --all-features`: the features the agent ships (`tun` asks for `panic_on_unsent_packets`, `async`, `enable_inner_logging` and `winreg`) and `verify_binary_signature`, which the fork's one test needs. It checks the publisher's signature on the bundled `wintun/bin/amd64/wintun.dll`, with no driver, no admin and no revocation fetch | none | 1 passed, natively on Windows |

**Each entry** names its runner, its timeout (15 minutes each), its `args` to cargo and, where
it needs them, its `patches` and `system-deps`. Its skips sit in `skip`, one exact test name a
line, with their reason in a comment above them. The step
([`ci.yml:3449-3462`](../.github/workflows/ci.yml#L3449-L3462)):

- copies the workspace's `Cargo.lock` into the fork, so the fork's tests run against the
  versions the agent ships with, where a build of its own would resolve the newest. Cargo keeps
  the seeded versions of what the fork shares with the agent, and resolves afresh what only the
  fork's dev-dependencies use (on `webrtc-ice`, `env_logger` brings `jiff` 1.0.3 where the
  agent has 0.2.38);
- turns each patch into `--config 'patch.crates-io.<fork>.path="crates/vendored/<fork>"'`,
  because a standalone build does not read the root's `[patch.crates-io]`;
- runs `cargo test --manifest-path crates/vendored/<fork>/Cargo.toml`, then the patches, the
  args and `-- --exact`, with a `--skip` per name. With `--exact` each `--skip` matches one
  test, where the old jobs' `--skip fuzz_artifact_test` and `--skip mdns::` matched every test
  whose name holds the text.

The matrix values reach the script through `env`, so the quotes in a patch are bash's.
`fail-fast: false` keeps a red entry from cancelling the others, and the job runs bash on both
runners, as [`scripts/windows-shell-guard.sh`](../scripts/windows-shell-guard.sh) requires of a
job whose matrix names a Windows runner.

**Not in the `rust` aggregator's needs.** Four of the six entries had never run in CI, so each
earns a record of its own before it can turn "Rust checks" red. Until then a red entry is a red
check on the pull request that no rule requires. Adding the job to the aggregator's `needs` is a
follow-up.

**The audit**, [`scripts/vendored-lanes-audit.sh`](../scripts/vendored-lanes-audit.sh), runs in
the job `vendored-lanes-audit`
([`ci.yml:3464-3488`](../.github/workflows/ci.yml#L3464-L3488)), check "Every vendored fork has a
test lane (#4503)". It lists the directories under `crates/vendored/` that hold a `Cargo.toml`
and the `crate:` of each entry under the job's `matrix:` `include:`, and fails, naming each, on
a fork with no entry, an entry that names no fork, an entry with no `crate:`, a fork that two
entries name, and a missing job or list. A fork joins the tree by hand (its directory, a line in
the root `Cargo.toml`'s `exclude` and one in its `[patch.crates-io]`), and nothing there asks
for a lane. So the audit runs on every pull request, docs-only ones too, with no `needs`, and a
failed `changes` job cannot skip it. It is a job of its own because a step in `rust-lint` would
move every line below it that a doc anchors. It reads `ci.yml` as text, since the dev box has no
YAML parser: an entry written other than as `- crate: <fork>` with its keys under it is not
seen, and its fork then fails as one with no entry.

`--selftest` runs first: 18 cells on a throwaway tree and on a copy of the real `ci.yml`. A
missing entry fails and names the fork, a stray entry fails and names itself, CRLF line ends
read the same, and a commented-out entry, a list inside an entry or an `include:` outside the
matrix holds no entry. Each check of the audit, taken out of a copy of the script, turns at
least one cell red, and the cells pass under mawk and `gawk --posix` alike.

By hand, from the repository's root on Linux or WSL (`wintun-bindings` natively on Windows),
with an entry's own command:

```bash
cp Cargo.lock crates/vendored/webrtc/Cargo.lock
cargo test --manifest-path crates/vendored/webrtc/Cargo.toml \
  --config 'patch.crates-io.webrtc-sctp.path="crates/vendored/webrtc-sctp"' \
  --config 'patch.crates-io.webrtc-ice.path="crates/vendored/webrtc-ice"' \
  --config 'patch.crates-io.rtp.path="crates/vendored/rtp"' \
  --lib -- --exact
rm crates/vendored/webrtc/Cargo.lock   # a revendor --check or --regen reads a fork's lock as drift
bash scripts/vendored-lanes-audit.sh --selftest && bash scripts/vendored-lanes-audit.sh
```

Known limits:

- `webrtc-ice`'s `udp_mux::udp_mux_test::test_udp_mux` fails on a WSL2 host in mirrored
  networking mode, alone too. Its three connections are each registered by their first
  packet, and then only one of them carries its 8 KiB datagrams. It passed in the old
  `vendored-ice` job on ubuntu-latest, where the entry runs, so it is not skipped.
- `webrtc-ice`'s `agent::agent_test::test_agent_restart_both_side` hung on a WSL2 host in
  mirrored networking mode until a 30-minute timeout ended the run (#4549, 2026-11-28). Its two
  agents take no STUN or TURN URL and gather host candidates on every interface of the host. It
  passes on ubuntu-latest, where the entry runs.
- The four upstream mDNS cells of `webrtc-ice` run on ubuntu-latest since #4536, and no entry
  runs them on Windows: one of them hung for minutes on a Windows box. The fork's patch leaves
  `src/mdns/` alone, but the two connection cells resolve the other agent's `.local` names, the
  path #1740 patched, so they exercise it. Each passed alone on Linux, in 2 s or less.
- No test of `wintun-bindings`' own covers its patch (an adapter's drop leaves the NetworkList
  entries alone), and `scrap` has no tests: their entries prove that each fork builds as a test
  binary, and run what it has.
- `rtp` and `webrtc` have no `.patch` file and no drift check. Their deltas are described in the
  root `Cargo.toml` and in their own sources (`webrtc`'s in its `Cargo.toml` header).
- No entry checks how many tests ran: a fork that lost its tests would still pass.

## The agent-e2e lane (FR-114)

The remote-desktop specs that need a real agent run in the nightly against three
synthetic-frame agents in the `roomler-ai-e2e` namespace, one per recording state. Until FR-114 they were
listed and skipped every night: no harness, no tenant, a seed that could not
finish, and four specs that signed in with tokens the server stopped reading.
[FR-114](fr/FR-114-agent-e2e-lane-runs-nightly.md) · runbook
[`scripts/e2e-k8s/AGENT-E2E.md`](../scripts/e2e-k8s/AGENT-E2E.md).

```mermaid
flowchart LR
  subgraph ns["namespace roomler-ai-e2e"]
    subgraph pod["roomler2 pod"]
      app["roomler2 (the prod tag)"]
      pw["pwrunner sidecar (Playwright)"]
    end
    seed["Job agent-e2e-seed"]
    sts["StatefulSet agent-e2e ×3<br/>roomlerd-e2e, synthetic frames"]
  end
  seed -->|"admin + tenant 'agent-e2e'"| app
  sts -->|"tenant by slug → enroll"| app
  pw -->|"E2E_AGENT_E2E_TENANT_ID, by slug"| app
  pw <-->|"WebRTC, pod to pod"| sts
```

| Piece | Where | The rule it keeps |
|---|---|---|
| The image | `Dockerfile.agent-e2e`, pushed to `registry.roomler.ai/roomlerd-e2e:agent-e2e-v<version>` | the workspace's toolchain (rust 1.95); a release-named tag, never `latest` |
| The agents' version | the nightly's step 2b ([`e2e-nightly.sh:101`](../scripts/e2e-nightly.sh)), FR-126 | the newest `agent-v*` tag: built from **that tag's tree** and rolled into the StatefulSet when the harness runs anything else, the way §2 moves the server to prod's image. The overlay's pin is only the fallback a full apply uses. A failed build keeps the old agents; a release whose agent doesn't come up is rolled back and named in the verdict ([`:315`](../scripts/e2e-nightly.sh)), never silently. Kill switch: `E2E_AGENT_FOLLOW_RELEASE=0` in the cron line |
| The tenant | the seed ([`job-agent-e2e-seed.yaml:79`](../scripts/e2e-k8s/overlay-template/job-agent-e2e-seed.yaml)), the agents' bootstrap ([`Dockerfile.agent-e2e:119`](../Dockerfile.agent-e2e)), the nightly ([`e2e-nightly.sh:191`](../scripts/e2e-nightly.sh)) | found **by slug** through `GET /api/tenant`, never pasted into a Secret: a wiped e2e DB still resolves |
| The sign-in | [`signInContext`, `ui/e2e/fixtures/test-helpers.ts:99`](../ui/e2e/fixtures/test-helpers.ts) | the context's own cookie jar. Sessions are cookie-only (#691); a token in `localStorage` grants nothing |
| The recording states | the StatefulSet's ordinal lists ([`statefulset-agent-e2e.yaml:98`](../scripts/e2e-k8s/overlay-template/statefulset-agent-e2e.yaml)); the opt-in in the bootstrap ([`Dockerfile.agent-e2e:157`](../Dockerfile.agent-e2e)); no recorder in the run script ([`:193`](../Dockerfile.agent-e2e)) | `agent-e2e-0` records but is not opted in, `-1` is opted in, `-2` has no recorder. `record_remote_enabled` is device-owned, so the bootstrap writes it as the owner would, **replacing** the `= false` enroll wrote: a second copy is a duplicate TOML key, and the daemon refuses the whole config |
| The overlay | the deploy repo's `k8s/overlays/e2e` (manual apply, never ArgoCD) | that copy is the live truth: `install-overlay.sh` copies only new files ([`:28`](../scripts/e2e-k8s/install-overlay.sh)) and pins each image by name ([`pin_image`, `:52`](../scripts/e2e-k8s/install-overlay.sh)), the server with the name prod pulls (ghcr.io since FR-73), not just its tag |
| The run | [`e2e-nightly.sh:253`](../scripts/e2e-nightly.sh) | the tenant is passed only when `statefulset/agent-e2e` exists and resolves; otherwise the log says why and the specs skip as before. The spec tree is the image's own commit ([`:223`](../scripts/e2e-nightly.sh)), so a just-merged spec waits for its promote instead of failing against an image that predates it |

⚠️ **The proof is a skip count, night over night.** The nightly prints test
*starts*, not outcomes, so a lane that silently skips looks like one that runs.
With the harness up, the skipped count drops by seven (the six specs hold seven
tests).
⚠️ The image has no `enigo-input` (no X server): input round-trips stay out of
this lane.

## The L0 latency harness (FR-16)

Remote-desktop latency had no measurement that a change could be held to: the viewer's paint
age starts at capture, and every field read went through a person moving a window. L0 is the
first layer of [FR-16](fr/FR-16-rc-quality-benchmark.md)'s benchmark. It is a real session
in one test process, measured on one clock, so a regression in the pipeline fails CI.

```mermaid
flowchart LR
    subgraph P["one test process (agents/roomlerd/tests/l4_latency.rs)"]
        S["synthetic source<br/>paints seq N, records t_capture(N)"] --> E["production AgentPeer<br/>media pump + openh264"]
        E -- "RTP over a webrtc-util vnet<br/>(delay · jitter · loss)" --> C["webrtc-rs controller<br/>reassembles the access unit"]
        C --> D["openh264 decode<br/>read seq N from the luma"]
        D --> L["latency = t_decode − t_capture(N)"]
    end
```

- **The agent side is production code:** `AgentPeer`, its media pump and the openh264 encoder,
  on the synthetic source. The test's only seam is `peer::l0::set_setting_engine_hook`, which
  puts the session on a vnet. It is compiled only into the test-only `synthetic-frame-source`
  build.
- **The marker** (`capture/synthetic_backend.rs`, `marker`) is the frame's 12-bit sequence
  number and a CRC-4, painted as a 2×8 grid of 16×16 luma blocks. It survives 4:2:0, a high
  QP and a 4× downscale, and a misread is a miss, never a wrong number. The browser half of
  FR-16 (L4) reads the same layout.
- **The controller reassembles access units itself.** webrtc-rs' `SampleBuilder` holds a
  frame until the next one's first packet arrives, which would add a whole frame interval to
  every reading.

| Cell | Link | Must show |
|---|---|---|
| `clean` | no delay | ≥ 0.75× the source's 30 fps decoded; no freeze |
| `delay100` | +100 ms one way | p50 up by ≥ 80 ms: the metric sees the network |
| `gate50` | a planted 50 ms hold in the capture stage | p50 up by ≥ 20 ms: the metric sees the pipeline. **The negative control** |
| `lossy` | +20 ms, 5 ms jitter, 3 % of media packets dropped | the session survives and keeps decoding; its numbers are printed |
| `gate_lgcy` / `gate_slot` | no delay; the source emulates an event-driven backend (a 25 fps "compositor", frames landing ¾ of a period ahead of the legacy gate's cadence) behind each capture gate | the slot-first gate's p50 is lower by ≥ a quarter period ([FR-98](fr/FR-98-input-to-photon-budget.md) C1, AC3). The clock starts when a frame lands in the slot, so a frame the gate holds counts its wait |
| `playout0` | no delay; the agent's `playout-delay` 0/0 switch on ([FR-98](fr/FR-98-input-to-photon-budget.md) C6) | the extension is negotiated and on every video packet at 0/0, without costing frames. Every other cell runs with the switch off, and its answer must not negotiate the extension at all, though the controller offers it the way Chrome does |
| `replay` | no delay; the transport as the daemon reads it ([FR-101](fr/FR-101-rc-session-hygiene.md) P1a) | the controller's SRTCP PLI, delivered to the agent again a moment after a keyframe the agent cut on its own, cuts no keyframe: the replay window refuses it. In this cell and every other but `legacy`, the agent's ClientHello offers exactly `c02b c02f` |
| `legacy` | no delay; both FR-101 switches back, which is every session before P1a | the ClientHello offers the CBC suites `c00a c014` again: **the DTLS negative control**. A replay is still refused, because webrtc-srtp's session sets its own 64-packet window when none is given |
| `unguarded` | no delay; replay protection disabled through the setting engine, which no production setting does | each replay cuts a keyframe: **the replay negative control**. A refusal elsewhere is the window's doing |

**The FR-101 cells read the link itself.** A chunk filter on the vnet router sees every
datagram before a loss filter can drop it. It parses the DTLS hellos out of the
cleartext epoch-0 handshake records (RFC 6347), and keeps the controller's first SRTCP
PLI byte for byte: SRTCP leaves its first 8 bytes in the clear, so `0x81 0xCE` names it.
The replay goes back in through the agent's NIC (`Nic::on_inbound_chunk`), on the same
5-tuple, so ICE, the mux and the SRTCP session see a real retransmission of a real
packet. The agent answers the offer, so it is the DTLS client, as it is against a
browser.

Run it locally (it prints one `L0 …` line per cell):

```bash
cargo test -p roomlerd --features openh264-encoder,synthetic-frame-source --test l4_latency -- --nocapture
```

Reference run (2026-10-13, unoptimised, Windows dev box):

| Cell | fps | p50 | p95 | freezes | IDRs |
|---|---|---|---|---|---|
| `clean` | 30.2 | 10.2 ms | 14.8 ms | 0 | 4 |
| `delay100` | 30.2 | 122.3 ms | 124.9 ms | 0 | 4 |
| `gate50` | 15.1 | 63.3 ms | 77.9 ms | 0 | 3 |
| `lossy` | 25.2 | 46.6 ms | 62.1 ms | 3 | 7 |

With `gate50`'s hold set to zero the test fails on `gate50: p50 rose by 0.4 ms, want ≥ 20`. That
run is the proof that the gate can fail. The CI runner (Linux) on the merged head read `clean`
p50 12.7 ms, `delay100` +101 ms, `gate50` +52 ms, and `lossy` 1 freeze and 7 IDRs.

⚠️ The numbers come from an **unoptimised** build on whatever machine runs it, so the bounds are
deltas and generous ceilings, not targets. Field numbers come from L4 in the real viewer.
⚠️ CI has no FFmpeg, so the session uses the RTP track. A data-channel cell needs a decoder
binding the test does not have yet.
⚠️ On Windows a delayed vnet link costs about 10 ms more per direction than it is set to:
`delay100` reads +112 ms on the dev box and +101 ms on the Linux runner. The likely cause is the
router's sleep until each packet is due, which overshoots on Windows timers. The bounds leave
room for it.

### L4 in process: the bench probe

L0 starts the clock at capture, but input to photon starts at the viewer's input. So L4 adds a
**probe** that travels the input path, and the same test file runs it in process, in two more
cells. The browser half of L4 reads the same probe out of real decoded frames
([FR-16](fr/FR-16-rc-quality-benchmark.md#l4--input-to-photon-in-the-real-viewer)).

```mermaid
sequenceDiagram
    participant V as controller (a bench viewer)
    participant I as agent input handler
    participant S as synthetic source
    V->>I: {"t":"probe","seq":N} on the input DataChannel, stamped t_send(N)
    I->>S: probe::accept_json records N (bench mode only)
    Note over S: every following frame carries N<br/>in a second marker, bottom-right
    S-->>V: the frame, encoded, over RTP
    V->>V: decode, read N from the bottom-right<br/>round trip = t_decode − t_send(N)
```

| Cell | Link | Must show |
|---|---|---|
| `probe` | no delay, probes on | ≥ 20 probe round trips measured: a probe reaches the source and comes back in the picture |
| `probe50` | +50 ms one way, probes on | the round trip up by ≥ 80 ms. Either half alone would add 50, so only a probe that crosses the link **both** ways passes |

- **Gated at every entry point on the agent.** The probe path exists only in the test-only
  `synthetic-frame-source` build; no release profile has it. The input handler
  ([`peer.rs`](../agents/roomlerd/src/peer.rs), `attach_input_handler`) hands a probe to
  `synthetic_backend::probe` before it parses input, so a probe never reaches an injector. It
  is recorded only with `ROOMLERD_BENCH=1`. The hello advertises `bench` in `AgentCaps.video`
  only when the synthetic source is selected **and** bench mode is on. Only a session holding
  INPUT gets the input handler at all.
- **The two markers never overlap.** The frame's own number stays bottom-left. The probe's
  grid goes bottom-right only in a frame at least 288 px wide, and is refused, never squeezed,
  in a narrower one.
- ⚠️ **Probes go out at a jittered interval.** A 100 ms period is exactly three 30 fps frames.
  Every probe then lands on the same phase of the capture clock, and a cell reports one
  arbitrary point of the 0–33 ms wait for the next capture instead of its distribution. The
  viewer half must jitter too: 250 ms is exactly 15 frames at 60 fps.

Reference run of the probe cells (2026-10-13, unoptimised, Windows dev box):

| Cell | round trips | p50 | p95 |
|---|---|---|---|
| `probe` | 43 | 45.6 ms | 65.9 ms |
| `probe50` | 45 | 169.4 ms (+124) | 223.9 ms |

With the probe dropped in the input handler before it reaches the source, the test fails on
`probe: 0 round trips measured, want ≥ 20`.

### L4 in the real viewer

The same probe, timed by the browser that a person would actually use, on whatever paints the
frames. That is one of the two decode workers (the data-channel worker, one for every codec since
FR-135 R3, or the RTP transform's), or the plain `<video>` element on the RTP track.

```mermaid
sequenceDiagram
    participant P as prober (rcBench.ts)
    participant A as bench agent
    participant W as painter: decode worker or <video>
    P->>A: {"t":"probe","seq":N} on the input channel, t_send = epochNowMs()
    P->>W: bench-arm N (only now does the painter read frames)
    A-->>W: frames carrying N in the bottom-right marker
    Note over W: clone before paint, stamp paintedAt after it,<br/>copy only the 144×48 corner, decode, in paint order
    W->>P: bench-probe {seq: N, paintedAt}
    Note over P: round trip = paintedAt − t_send<br/>every 40 round trips, and the rest at the run's stop → console + one rc.l4 record
```

**Run it.** Start an agent built with `synthetic-frame-source` with `ROOMLERD_SYNTHETIC_FRAMES=1`
and `ROOMLERD_BENCH=1`; its hello then advertises `bench` in `AgentCaps.video`. In the viewer's
browser, set `localStorage['roomler-rc-bench'] = '1'`, reload, and connect with input. About
every ten seconds the console prints `[rc] bench L4 n=… lost=… p50=… p95=… max=… path=…`, and
the same batch is posted as one `rc.l4` line to `agent_logs`. When the run stops, what is left
(under 40 round trips) is printed and posted the same way. Since FR-135 R0 the line also names
what it measured (`target_fps`, `width`, `height`, `codec`, `chroma`, `carrier`, `render`,
`decoder_hw`), each absent when the page did not know it, so a record reads without a join
([remote-control.md §11.13.1](remote-control.md#11131-the-viewers-half-r0c)).

| Piece | File | What it does |
|---|---|---|
| Marker decoder | `ui/src/workers/rc-bench-marker.ts` | The Rust `marker` module ported bit for bit. Both test suites pin the same CRC words, so a drift on either side fails one of them |
| Worker sampler | `ui/src/workers/rc-bench-sampler.ts` | Armed per probe. Clones the frame before paint and reads only the corner region after. Reads one frame at a time in paint order; an unanswered probe expires after 2 s |
| Prober, `<video>` sampler, upload | `ui/src/composables/rcBench.ts` | Sends probes 250 ms apart plus up to 34 ms of jitter. Reads the `<video>` through `requestVideoFrameCallback`, stamped with its `presentationTime`. Posts `rc.l4` through FR-22's route: at most 6 full batches a minute, and apart from them at most 6 runs' last batches (#4664) |

- **Gated at every entry point in the viewer.** The knob is honoured only when the hello
  advertises `bench`. Each worker samples only when its `init-canvas` says `bench: true`.
  Probes ride the input channel's own gates, so a view-only session sends none.
- ⚠️ **The paint stamp is not the photon.** A worker stamps right after `drawImage`, and
  `<video>` uses the moment the frame was submitted for composition. The display's own latency
  (a vsync or two, and the panel) comes after both. That gap is what the FR-16 AC compares
  against a 240 fps camera.
- ⚠️ **Both stamps on the page's clock.** The prober stamps the send on the page's clock, and a
  decode worker stamps its paint on its own, which reads a constant apart from the page's when the
  worker was made after its page (7.25 ms, 162 s after the page, on the Windows dev box: #3566).
  So a worker hands `paintedAt` back on the page's clock, through the skew the page measured when
  it started the worker (`toPageEpochMs`, `ui/src/workers/rc-clock-cal.ts:191`;
  [remote-control.md §11.14.3](remote-control.md#11143-one-clock-for-the-page-and-its-worker-3566)).
  The `<video>` sampler stamps on the page's own clock. Under `roomler-rc-clock-cal=0`, or where
  no round trip came back fast enough to trust, a worker's stamp is its own, as before.
- ⚠️ **Readbacks are paid only while a probe is out.** A GPU-backed frame reads back whole
  however small the rect, so sampling every frame would tax the path being measured.
- ⚠️ **A run's records are filed under the names it started with** (#4664). A run is one input
  channel, which opens only once its session was created. When it opens, the viewer reads the org
  the records go under (the page's, else the device's), the device and the session
  (`startBench`, `ui/src/composables/useRemoteControl.ts:7878`). Every end clears one of them
  before `teardown()` stops the bench: Disconnect, a failure and a final `rc:terminate` or
  `rc:ended` drop the device, the ladder drops the session id, and a view that unmounts on its
  way off the org's routes no longer has the org in its URL. Read at the flush, a run's last batch
  went out with `agent_id: null` or no `session_id`, or was never posted, and a read by device
  missed it.
- ⚠️ **A run's last batch is capped apart from the full ones** (`BENCH_UPLOAD_FINAL_MAX_PER_MIN`,
  `ui/src/composables/rcBench.ts:60`; the uploader `:538`). Under the full batches' cap of 6 a
  minute, a stop within ~6.5 s of a run's last full batch made it the seventh record of the minute,
  and it was dropped. A run ends once, so its own cap of 6 a minute binds only a session that flaps,
  and the bench never posts more than 12 records a minute, FR-22's ceiling.

**Mining it** (the same place and the same 7-day TTL as `rc.connect`, above in
[remote-control.md](remote-control.md)):

```js
// Every L4 round trip per device and paint path: the distribution, not batch medians.
db.agent_logs.aggregate([
  { $match: { source: 'browser', 'lines.target': 'rc.l4' } },
  { $unwind: '$lines' },
  { $unwind: '$lines.fields.rtt_ms' },
  { $group: { _id: { agent: '$lines.fields.agent_id', paths: '$lines.fields.paths' },
              n: { $sum: 1 },
              p: { $percentile: { input: '$lines.fields.rtt_ms', p: [0.5, 0.95], method: 'approximate' } } } } ])

// Probes that never came back, per device: one count per record, so before any $unwind of rtt_ms.
db.agent_logs.aggregate([
  { $match: { source: 'browser', 'lines.target': 'rc.l4' } },
  { $unwind: '$lines' },
  { $group: { _id: '$lines.fields.agent_id', answered: { $sum: '$lines.fields.n' },
              lost: { $sum: '$lines.fields.lost' } } } ])
```

A record with `n` under 40 is the last batch of its run. A viewer from before #4664 posted that
batch with `agent_id: null` or without its `session_id`, or not at all, so a read by device of
its records counts each run without it.

### L4 on a release build: `roomlerd probe-target`

The probe above needs an agent built with the synthetic source, and no release profile has
it. `roomlerd probe-target` brings L4 to any Windows host. It opens a small topmost window
flush in the primary monitor's bottom-right corner. Its marker changes when a **real pointer
move** reaches one of the 16 cells across its pad. The probe is therefore an ordinary
`mouse_move`, and a round trip also counts what the in-process probe cannot: injection, the
host's compositor and the capture.

```mermaid
sequenceDiagram
    participant V as viewer (roomler-rc-bench=target)
    participant A as agent (any build)
    participant T as probe-target window
    participant S as painter: decode worker or <video>
    V->>A: mouse_move onto cell N (aimed with rc:video-info's native size)
    A->>T: injects it like any move (SendInput)
    Note over T: WM_MOUSEMOVE in the pad → paints N into its marker
    T-->>S: the next captured, encoded frames carry N bottom-right
    S->>V: bench-probe {seq: N, paintedAt}: round trip = paintedAt − sent
```

| | |
|---|---|
| Layout (`agents/roomlerd/src/probe_target.rs`) | 144 × 80 physical px: a 32 px pad of 16 cells × 9 px above the 48 px marker area. The marker area is exactly the region the viewer's bottom-right decoder reads, at native size or a 2× or 4× downscale |
| Aiming | The viewer aims at a cell's centre, `x = w − 144 + (cell − 1)·9 + 4`, `y = h − 64`, sent as `x / (w − 1)`, `y / (h − 1)`. That is the agent's own mapping (`map_normalised_to_virtual` rounds `x·(w − 1)`), so the move lands on that pixel exactly. Both suites pin the same vectors |
| Numbers | Probe numbers are the cells, 1..16. At ~4 probes a second, a number comes round again only after its last probe has expired (2 s) |

**Run it.**
1. On the host, start it in the signed-in desktop session: `roomlerd probe-target` from a
   terminal there. It prints its placement, and closes after `--seconds` (default 600) or
   on a right-click.
2. In the viewer, set `localStorage['roomler-rc-bench'] = 'target'`, reload, and connect with
   input. Keep the session on the **primary** monitor, at native resolution or an exact 2× or
   4× downscale.
3. Don't touch the mouse while it runs: a person's own move across the pad paints a number
   too.

The console and `rc.l4` records then read as they do for the probe.

⚠️ It covers the screen's corner, on Windows the taskbar clock, and re-asserts topmost every
500 ms to stay above the taskbar. It reads nothing but the pointer over its own pad: no hook,
no key reading (FR-92). It is Windows-only for now; a Linux or macOS host is benched with a
synthetic-source build.

#### A field run that holds up

What FR-98's first baseline cells (2026-10-30) learned about running L4 against a remote host:

1. **Start the window through `roomler exec`** where exec runs as the signed-in user: on a device
   no administrator has anchored, the console-session worker answers it. Stop it the same way, by
   its command line:

   ```bash
   roomler exec <host> -- 'Start-Process -FilePath "C:\Program Files\Roomler\roomlerd.exe" -ArgumentList "probe-target","--seconds","2400" -WindowStyle Minimized'
   ```

   Don't redirect its output. A child started with `-RedirectStandardOutput` inherits exec's pipe,
   and exec then waits it out ("no answer within 45 s"), although the window started. Send plain
   PowerShell: an encoded payload (base64 plus `Invoke-Expression`) is the shape endpoint
   protection flags.
2. **Keep the host at its native mode.** Set display match off for the bench device,
   `localStorage['roomler-rc-display-match.v2:<agent id>'] = '0'`, and put back what was there
   afterwards. Left on, it switches the host to the largest mode that fits the viewer on connect.
   The window was placed for the old mode, so it is no longer in the corner.
3. **Keep the viewer's page visible, and prove it.** An automation-driven tab went `hidden` about
   20 s after the last call into it, and Chrome then ran its timers once a second. The prober is
   a timer chain, so it probed at 1 Hz and read 3–8 ms high. Keep calling into the page, run a
   250 ms `setTimeout` chain beside the prober that records every gap, and drop each batch that
   overlaps a gap over 400 ms.
4. **Attribute the tail.** Run a 10 Hz ping from the viewer to its own gateway for the whole run.
   On the dev box's Wi-Fi it showed latency bursts about every 33 s, the pattern background scans
   produce, and in FR-98's cell 3 every probe over 80 ms fell inside one. The host's pump heartbeat sees it too: its `age_split`
   puts the spike in `transit`.
5. **Force a relay cell** with the viewer's peer connection built with
   `iceTransportPolicy: 'relay'`, minus any loopback relay. A corporate laptop at home with its
   VPN down goes direct otherwise.
6. **Count freezes** as the viewer's arrival gaps over 200 ms: sample the `video-bytes` channel's
   `bytesReceived` from `getStats()` every 50 ms. The sampler runs on the page's main thread, so a
   stall of that thread also reads as a gap; check it against the timer-gap monitor.

## The L1 encoder bench (FR-16)

L0 and L4 measure a session. L1 measures a host's encoders alone, with no network and no
session: what each one costs, and **which one actually opened**. Before it, a host that
advertised a hardware encoder and silently ran a software one could not be seen from anywhere
([FR-16](fr/FR-16-rc-quality-benchmark.md) L1). It is `roomlerd encoder-smoke --bench`, a mode of
the smoke that every build already carries, so the fleet profiles itself through `roomler exec`.

```mermaid
flowchart LR
    A["encoder-smoke --bench<br/>flags → plan()"] --> B["rows: cell × size × rate × motion<br/>(the cells this build can open)"]
    S["encoder-smoke, no --bench<br/>flags → smoke::plan(): one cell"] --> C
    B --> C["SessionOpener<br/>the constructor a session calls"]
    C -- "the opened encoder: name(),<br/>is_hardware(), codec, chroma" --> D["verdict()<br/>asked for vs opened"]
    C --> E["the bench's own thread:<br/>Scene::render → encode(),<br/>a keyframe each second of content"]
    D --> F["one L1 row,<br/>printed when its cell ends"]
    E --> F
    D --> G["the plain smoke: PASSED only on ok,<br/>else FAILED + what it tried, exit 1"]
```

**Run it.** The default profile fits `roomler exec`'s 30 s default timeout, so it needs no flag
there. A Windows target takes the command as one quoted argument, because `roomler exec`
re-splits argv.

```bash
roomlerd encoder-smoke --bench                                   # on the host
roomler exec <device> -- roomlerd encoder-smoke --bench          # through Fleet RPC
roomler exec <device> -- "roomlerd encoder-smoke --bench"        # a Windows target
roomler exec <device> --timeout 300 -- roomlerd encoder-smoke --bench --bench-full
roomlerd encoder-smoke --bench --bench-cells rtp:h264 --bench-motions static,drag,pan
roomlerd encoder-smoke --bench --name hevc_vaapi                 # one FFmpeg encoder, past every cascade
```

| Flag | Default | |
|---|---|---|
| `--bench` | off | The bench instead of the 10-frame smoke. It conflicts with `--reconfigure-sweep`, `--dump` and `--json`, and every `--bench-*` flag requires it, so none of them reaches the smoke the release lane runs (`release-agent.yml:1850`, `encoder-smoke --name h264_mf`; pinned by `the_release_lanes_encoder_smoke_is_still_the_plain_smoke`, `app.rs:8561`) |
| `--bench-full` | off | Every chroma a path takes, 10 cells less what the build cannot open, × 3 sizes (720p, 1080p, 1440p) × 2 rates (`auto`, 1.5 Mbps) × 3 motions: up to 180 rows, a 280 s budget. Pair it with `roomler exec --timeout 300` |
| `--bench-cells` | every cell the build can open | `path:codec[:chroma]`: path `rtp` or `dc`, codec `h264`, `h265`, `av1` or `vp9`, chroma `420` or `444`. A cell no session opens (`rtp:vp9`, `rtp:h264:444`, `dc:av1:444`) is refused before anything opens |
| `--bench-sizes` | `1280x720` | `WxH`, even sides |
| `--bench-bitrates` | `auto` | `auto` is what a session's encoder opens at for the size and rate (`initial_bitrate_for_fps`); or kbps: `3000`, `3000k`, `3M` |
| `--bench-motions` | `drag` (1000 px/s) | `static` (an idle desktop), `drag[:px/s]` (a text window crossing the frame at a set speed), `pan` (every pixel moves) |
| `--bench-frames` | 90 | Frames a row, 10 to 3600 |
| `--bench-fps` | 30 | The rate the encoder is told it runs at, 1 to 240 |
| `--bench-paced` | off | Feed frames at `--bench-fps` instead of back to back |
| `--bench-budget-secs` | 25, or 280 with `--bench-full` | Start no cell after this; the rest print `skipped` |
| `--encoder` | `hardware` | The smoke's own flag: what the RTP rows ask for |
| `--name` | — | One FFmpeg encoder by name (FR-78 P2), as path `named`. A Media Foundation cell's name (`h264_mf`, `hevc_mf`, `av1_mf`) opens that MF cascade alone and asks for MF on either MFT |

**What each cell opens.** The bench opens every cell through the constructor a session calls for
it (`SessionOpener`, `agents/roomlerd/src/encode/bench.rs:906`), so the encoder that answers is the
one a session would get. The quick profile is the seven cells a session opens by default (the
VP9 DataChannel is 4:4:4 by default), less what the build cannot open (`BuildCaps`, `bench.rs:329`).

| Cell | Opens through | Hardware on its path when the build has |
|---|---|---|
| `rtp:h264` | `encode::open_for_codec`: Media Foundation's cascade on Windows, then OpenH264 | `mf-encoder` (Windows) |
| `rtp:h265` | FFmpeg's HEVC cascade, then MF's | FFmpeg or MF |
| `rtp:av1` | MF's AV1 | MF |
| `dc:h264`, `dc:h265` (`:444` too), `dc:av1` | `FfmpegEncoder::new_*_adaptive`, as the pump's `FfmpegDcCodec::open` (`peer.rs:5634`) opens it first: no remembered backend, no quality bias, a direct transport | FFmpeg |
| `dc:vp9`, `dc:vp9:444` | the session's quick probe at 480×270, then FFmpeg's VP9 if it opened, else libvpx | FFmpeg |
| `named` | `encode::open_named`: an FFmpeg name past every cascade and the denylist; an MF cell's name, that MF cascade alone (MF still refuses a denied MF cell) | FFmpeg; an MF name asks for MF, not hardware |

⚠️ The DataChannel rows **mirror** the pump's open; they do not call it, because `FfmpegDcCodec`
is private to `peer.rs`. A change to how a session opens its encoder needs the same change in
`SessionOpener`, or the bench measures an encoder no session opens.

**Reading it.** Every line starts `L1 `, because the console log shares stdout: `grep '^L1 '` is
the table. An `L1 #` preamble (version, OS, build, encoder, fps, frames, pace, budget, rows,
clock) comes first, then the header, then one row per cell as each one finishes, so a run that
`roomler exec` cuts off keeps the rows it finished. An `L1 # done` line counts the verdicts.

The columns (`COLUMNS`, `bench.rs:792`) are a contract: a fleet run splits rows on whitespace and
reads them by position, so a column is only ever appended, never renamed, moved or dropped
(pinned by `the_header_is_the_contract`). An empty field is `-`.

| Column | |
|---|---|
| `path` `codec` `chroma` `size` `motion` `target_kbps` | What the row asked for |
| `opened` | The opened encoder's own `name()` |
| `hw` | Its `is_hardware()`. `mf-h264` names both Microsoft's hardware and software MFTs, and only this column tells them apart |
| `got` | The codec and chroma it produces: `h265:420` in a 4:4:4 row is a demotion |
| `verdict` | Below |
| `open_ms` | The open, cascade and probes included |
| `frames` | Frames encoded: fewer than asked when the budget ran out mid-row |
| `enc_p50_ms` `enc_p95_ms` `enc_max_ms` | One `encode()` call each, the colour conversion included and the painting not. Nearest-rank percentiles |
| `out_kbps` `rate` | The bytes produced over the content's own duration (frames ÷ fps, never the wall clock), and that over the target |
| `idr_n` `idr_p50_B` `idr_max_B` | Keyframes: the first frame, and one requested every `fps` frames after it. A frame is everything one `encode()` returned: OpenH264 returns an IDR as two packets (the parameter sets, then the slice), and counted by packet every IDR would count twice |
| `delta_p50_B` `delta_p95_B` `delta_max_B` | Every other frame |

The verdict (`verdict()`, `bench.rs:699`) is always read from the encoder that opened, never
from what was requested or advertised:

| Verdict | When |
|---|---|
| `ok` | It opened as asked |
| `fallback` | Hardware was asked for on a path that has a hardware encoder in this build, and software answered. **The class L1 exists to see** |
| `sw-only` | Hardware was asked for on a path with no hardware encoder in this build: the RTP track's H.264 off Windows, or VP9 from a build with libvpx and no FFmpeg. That is the build, not a fallback |
| `demoted` | It opened, and produces another codec or chroma |
| `none` | Nothing opened, or only the no-op encoder |
| `error` | It opened and an encode failed. The frames before the failure are kept |
| `skipped` | The budget ran out before the cell started |

The RTP rows ask for hardware only under `--encoder hardware`, the smoke's default; under `auto`
or `software` whatever opened reads `ok`, and `hw` still says which it was. The DataChannel
cascades and `--name` are hardware by construction, so they always ask.

- ⚠️ **`rate` is read against the encoder's rate control.** A CBR encoder (QSV, libvpx's realtime
  CBR) is held near 1.00. A quality-driven encoder under a cap (NVENC, AMF, VAAPI) sits below it on
  easy content, which is headroom, not a miss, as the FR-62 sweep found. The DataChannel rows get
  the target as their cap.
- ⚠️ **The table does not read the hello or the capability cache.** FR-16 AC1's "advertised" half
  is the device's record on the server (its hello's hardware encoders), which a fleet run joins
  to these rows. A row says what this build opened on this host when it ran. Read `video_cells`
  beside `hw_encoders` for that join: the legacy label is enumeration-only
  (`agents/roomlerd/src/encode/caps.rs:4638`), so on Windows it says `mf-h264-hw` even where the
  cascade lands on Microsoft's software MFT.
- ⚠️ The bench does not drain an encoder at the end of a row, so a frame an encoder still holds
  is not counted in `out_kbps`.
- `roomlerd encoder-smoke` is its own process, not the daemon: a driver that faults takes the
  bench down, never the daemon. On a host with a per-user install its log lines land in the live
  daemon's log, as every hand-run subcommand's do.

**Pacing and the clock.**

- **Back to back by default.** A frame starts when the last one's `encode()` returns, which
  measures the encoder's own cost on a CPU running flat out. `--bench-paced` feeds frames at
  `--bench-fps`, a session's cadence.
- **One thread, holding its clock.** Every cell opens, encodes and is dropped on one thread of the
  bench's own, the way a session's encoder lives on its thread (`encode::thread`). So a
  thread-affine encoder (QSV) never changes threads between frames. That thread asks for its
  clock first, once for every row, as a session's software encoder thread does
  ([FR-112](encoders.md#software-encoders-the-clock-and-60-fps-fr-112) P1, P3), and on Linux the
  threads an encoder starts inherit it. Without it, energy-aware scheduling clocks a periodic
  encoder down until its work fills the frame period: the same OpenH264 frame took 6 ms back to
  back and 16–20 ms at a 30 fps cadence on an Apple M2 Pro. The preamble's `clock=` says what the
  thread got: `clamped` (Linux), `qos-user-interactive` (macOS), `unthrottled` (Windows),
  `refused:<errno>` (on Linux, a kernel without `CONFIG_UCLAMP_TASK`, or a cgroup limit), `off`
  (`ROOMLERD_ENCODER_CLOCK=0`, or unset on macOS, where the request is
  [off by default](encoders.md#the-clock-on-macos-and-windows-fr-112-p3)) or `n/a` (no request on this
  OS). A paced row well above its back-to-back twin, on a host that answered `off` or `refused`,
  is the CPU's clock, not the encoder. ⚠️ On Windows a session's hardware encoder thread does not
  ask, so read a hardware row there at `ROOMLERD_ENCODER_CLOCK=0`.
- ⚠️ **Noise.** These are wall-clock times on a host doing other things. Run a cell twice and read
  the spread before comparing two hosts: the reference run below did, on a busy machine.
- ⚠️ **One frame rate to a comparison, one row to a process, and on Windows past 10 s.** At
  `--bench-fps 60` a frame carries half the motion of one at 30, so it costs less whatever the
  clock does: set a paced row against a back-to-back row at the same `--bench-fps`. On a hybrid
  Windows laptop a process runs at full speed for its first 3–4 seconds and at half speed after,
  at any cadence, if `ROOMLERD_ENCODER_CLOCK=0`. So a row that starts late in its process reads
  twice as slow for that reason alone, and an arm of 150 frames ends before most of it shows: use
  `--bench-frames 300` at 30 fps or 600 at 60
  ([FR-112 §9](fr/FR-112-software-encoding-at-60-fps.md#9-field-verification-log)).

**Reference run** (2026-10-30). A release build with the Linux release lane's features
(`release-agent.yml:552`) ran in an Ubuntu 24.04 container on a busy Windows dev box, with no GPU
and `clock=refused:95` (that kernel has no util clamp). The quick profile printed six rows in 2.0 s,
18.5 KB of output with its log lines:

| Cell | Opened | Verdict | Encode p50 / p95 | Produced (rate) | IDRs, p50 | Deltas p50 / p95 |
|---|---|---|---|---|---|---|
| `rtp:h264` | `openh264`, sw | `sw-only` | 6.56 / 12.87 ms | 3383 kbps (0.61) | 3, 42 722 B | 15 476 / 22 270 B |
| `rtp:h265` | `noop` | `none` | | | | |
| `dc:h264`, `dc:h265`, `dc:av1` | nothing | `none` | | | | |
| `dc:vp9:444` | `libvpx-vp9-444`, sw | **`fallback`** | 5.22 / 8.85 ms | 3594 kbps (0.65) | 3, 41 007 B | 8 604 / 40 698 B |

`dc:vp9:444` reads `fallback` because the build carries FFmpeg's VP9 hardware path, the container
has no device for it, and libvpx answered. The released 0.4.188 binary answers `--bench` with
`unexpected argument`, and its plain smoke gave the same result before and after
(`openh264`, 4 keyframes, 13 238 bytes). Run twice, `rtp:h264` over the three motions repeated
its sizes and rates to the byte, because the frames and the encoder are deterministic. Its encode
p50s were 3.7 and 4.7 ms (static), 8.1 and 7.5 (drag), 7.6 and 6.4 (pan), and its p95s up to 60 %
apart (27.8 and 17.2 ms on pan). So compare p50s across hosts, and p95s only between runs on a quiet
host. `pan` cost OpenH264 a fifth of `drag`'s bitrate (676 against 3383 kbps): a uniform shift is
what motion compensation predicts, and the dragged text's edges are what costs.

**A fleet run** ([the table](fr/FR-16-rc-quality-benchmark.md#l1-fleet-run-2026-10-31)). The bench
loads a machine someone may be using, so the live-use check goes inside the command, where it can
stop the run. A check beside the run only tells you afterwards. Prove it before the first bench:
once with an echo in the bench's place, and once with a limit nobody can pass, which must print a
skip and run nothing. Send plain text: an encoded payload is the shape endpoint protection flags.

| Stop on | Linux | Windows | macOS (first run 2026-11-20) |
|---|---|---|---|
| A live session | `roomlerd rc` | `roomlerd rc`. The 2026-11-20 runs read the server's record instead: no open session on the PC's row | `sudo -u <user> roomlerd rc`: the per-user half holds the sessions. The 2026-11-20 run read the server's record instead: no open session on either of the Mac's rows |
| A person within 15 minutes | The newest tty access of `who`: `stat -c %X /dev/<tty>` | `user32!GetLastInputInfo` through `Add-Type`, which in session 1 reads the console session. The 2026-11-20 runs read `quser`'s IDLE TIME instead, at 15 minutes for every interactive session, which needs no compiler on the PC. ⚠️ A running keep busy's moves reset both clocks, so read the row's `keep_busy` first: those runs went ahead only with it off | `CGEventSourceSecondsSinceLastEventType`. ⚠️ With keep busy on, its posted input resets that clock and `HIDIdleTime` alike: read keep busy's own `user_active` line in the per-user log instead |
| A busy host | `/proc/loadavg` at 3/4 of the CPUs | `LoadPercentage` at 50 | `vm.loadavg` below `hw.ncpu` |
| Another job's VMs | Any guest in `virsh list` but the host's own; count memory as allocated (`virsh dominfo`), never from `free` | | A running `tart` |

Match the whole sentence `nobody is viewing this device`, so a daemon that does not answer stops
the run too. Take the denominator from the server's device list, not from who answered exec.

A check can print its reading instead of stopping the run, for one run, on the word of whoever owns
the machine. On 2026-11-20 two Windows desktops in use ran the bench that way: the session and
idle checks printed what they read, and the load check still stopped at 50 %
([§ two Windows desktops](fr/FR-16-rc-quality-benchmark.md#l1-fleet-run-2026-11-20-two-windows-desktops)).

### The plain smoke and the sweep judge by the same verdict

`roomlerd encoder-smoke` without `--bench` is the bench's judgement on ONE cell (#3652). Its flags map
to a cell (`encode::smoke::plan`, `agents/roomlerd/src/encode/smoke.rs:97`), the cell opens through the
same `SessionOpener`, and `verdict()` judges what opened. Only `ok` passes and every other verdict exits
1. An encoder that opened and then failed to encode, or gave no keyframe, is `error`, and a request no
build can serve is refused before anything opens. The FR-62 sweep (`--reconfigure-sweep`) opens through
the same plan and verdict (`smoke::open`), so it measures only a cell the smoke would pass. Before this,
the smoke failed only when nothing opened: `--encoder hardware` passed on OpenH264 on every Linux host
whatever its GPU, and the release lane's Windows smoke passed on Microsoft's software MFT, or on
OpenH264 after Media Foundation failed.

| Request | Cell | Passes on | Otherwise |
|---|---|---|---|
| `--encoder hardware` (the default), H.264, a build with Media Foundation (the MSI) | `rtp:h264` | a hardware MFT | `fallback` on Microsoft's software MFT or on OpenH264 |
| the same, no Media Foundation, FFmpeg on (the `.deb`, the `.pkg`) | `dc:h264`: FFmpeg's H.264 cascade, under the denylist | a hardware FFmpeg encoder | `none`, naming each candidate that failed |
| the same, no Media Foundation and no FFmpeg (or `ROOMLERD_USE_FFMPEG=0`) | `rtp:h264` | nothing: the build has no hardware H.264 | `sw-only` on OpenH264 |
| `--encoder hardware --codec hevc` (or `h265`) | `rtp:h265`: FFmpeg's cascade, then MF's | a hardware encoder | `none` |
| `--encoder hardware --codec av1`, Media Foundation | `rtp:av1` | MF's AV1 | `none` |
| `--encoder hardware --codec av1`, no MF, FFmpeg on | `dc:av1` | a hardware FFmpeg AV1 encoder | `none` |
| `--encoder auto` | `rtp:<codec>` | whatever opens there, as a session's RTP track takes it | `none`, or `demoted` if another codec answers |
| `--encoder software`, H.264 (the `.deb` lanes' call) | `rtp:h264` | OpenH264 | `none` |
| `--encoder software`, HEVC or AV1 | — | refused before anything opens: no build has a software encoder for either | |
| `--codec` anything else, `vp9` included | — | refused: VP9 is the DataChannel's (`--bench --bench-cells dc:vp9:444`) | |
| `--name <FFmpeg encoder>` | `named:<codec>`, past every cascade and the denylist | that encoder | `none` |
| `--name h264_mf` (`hevc_mf`, `av1_mf`) | `named:<codec>`: that MF cascade alone | MF on either MFT, which is what the release lane's Windows smoke asks (`release-agent.yml:1850`) | `none`, with MF's own error |

A failure prints two lines on stdout, then the error:

```text
encoder smoke FAILED: verdict=sw-only cell=rtp:h264 request="--encoder hardware --codec h264" backend=openh264 hw=false
encoder smoke tried: media-foundation: Windows only; ffmpeg: not compiled into this build; openh264: in this build
```

`tried` (`Tried`, `smoke.rs:217`) names each backend the request could reach and why one was not there
(`Reach`, `bench.rs:366`); each candidate that failed to open, with its error, as FFmpeg's cascade and
the RTP track's Media Foundation note it (`media_plan::OpenTrail`, only names this build carries); and
each FFmpeg cell the denylist kept out. Tests assert on that value, not on its prose. The PASSED line
keeps its three fields first and appends the rest, so a script that reads it keeps working:
`encoder smoke PASSED: backend=… keyframes=… total_bytes=… verdict=ok cell=dc:h264 hw=true`.

## The overlay stress lane (FR-81)

Everything the mesh promises is a **latency and stability** claim, and before this lane nothing
measured either: the install matrix proves a device installs and pings once, the profile matrix
(FR-75) that a build carries traffic once. This lane asks the mesh to keep working for over an
hour under real traffic, against the machines people actually use — corporate laptops behind
middleboxes and the fleet servers — and records **distributions**, not a single ping.

```mermaid
flowchart LR
    D["vmtest driver<br/>(mars)"]
    subgraph H["fleet host (KVM)"]
        VM["throwaway Ubuntu VM<br/>enrolled into the FLEET org"]
    end
    subgraph T["targets"]
        L["3 corp laptops<br/>relay-only by their networks"]
        S["2 fleet servers"]
    end
    D -- "boot · enrol · drive · collect · delete the row" --> VM
    VM -- "ping ×40 · ssh ×3 · scp 32 MiB ↑↓<br/>roomler peers every 10 s" --> L & S
```

### The two arms

| arm | how the VM gets its carrier | why it exists |
|---|---|---|
| `direct` | the overlay's defaults — the carrier ladder picks the best path that works | the real-world numbers |
| `relay` | `overlay_direct = false` on the VM only ([`config.rs:522`](../crates/agent-core/src/config.rs#L522)), which leaves only relayed carriers | the relayed baseline for every target, including the servers that the direct arm reaches directly |

The direct arm's corp-laptop rows are the **control** for the relay arm: those laptops have no
direct path at all, so where both arms relay, matching numbers show the forcing knob is not what
the relay arm measures.

### What each measurement means — and why none asserts which carrier won

| column | what it measures | how |
|---|---|---|
| `carrier` | the carrier in use, with its `why` evidence | `roomler peers` / `roomler why` |
| latency | p50 / p95 / max / loss over 40 samples | `roomler ping` |
| SSH | grant-issued session success, 3 per target | `roomler ssh <t> -- <trivial>` |
| throughput | 32 MiB up and down, sha256-verified, per-direction ms timing | `scp` over `roomler proxy` with a client key in the target's `ssh_authorized_keys` |
| stability | carrier **transitions** over the arm | `roomler peers` sampled every 10 s from the VM |

⚠️ **The carrier is reported, never asserted.** The recon behind FR-81 found two of the corp
laptops with no UDP egress at all and the third behind a symmetric NAT with the relay band
blocked, so `direct` is structurally unreachable for them. A matrix demanding `direct` would report
three permanent reds for a mesh behaving correctly. The lane asserts only what must hold on every
carrier: the target is reachable, the bytes arrive intact, and the carrier stays put.

⚠️ **Stability counts transitions from an allow-list of carrier shapes** (`direct`, `lan`,
`relay:*`). The `CONN` column of `roomler peers` also carries *states* — `upgrading` (a
make-before-break probe on a relayed peer, [`localclient.rs:1284`](../agents/roomler-cli/src/localclient.rs#L1284)),
`stalled`, `offline` — and counting those as carriers once reported a healthy peer as flapping.
They are tallied separately, and any value outside both lists is **reported, never counted**.
A result reads `transitions=<n>/<k>samples`: for three runs the lane printed
`carrier_transitions=0` over **zero** samples (the sampler's output was never collected), so a
zero is only a measurement next to its sample count.

⚠️ **Throughput is VM-sender-limited**, about 1 MiB/s on any carrier, while bare-metal
server-to-server over the same mesh does ~56–66 MiB/s. The column proves integrity and
both-direction completion; it is not a capacity figure, and the lane says so in-line
(`throughput_is=vm-sender-limited`).

### What it found

The lane has paid for itself in product bugs — each invisible to CI, because each needs a real
corporate laptop, a real relay path, or both:

| found | defect | fix |
|---|---|---|
| round 2 | `scp` exited 1 after every *successful* transfer: the sftp subsystem never sent an exit status | #1559 — the pump waits for the child and reports it ([`ssh.rs:1600`](../agents/roomlerd/src/ssh.rs#L1600)) |
| round 2 | a device whose stored SSH host key was unreadable published **no** key, permanently, so no caller could verify it | #1565 — an unreadable key counts as no key and is replaced ([`ssh.rs:512`](../agents/roomlerd/src/ssh.rs#L512)) |
| round 3 | a caller with a faster control path than the target dialled before the target had its grant: `Permission denied (publickey)`, 0/3 on one laptop | FR-83 (#1597) — the server answers only after the device confirms the grant ([`agent_ssh.rs:478`](../crates/modules/network/src/routes/agent_ssh.rs#L478)) |
| round 3 | `roomler proxy`'s own `--help` recipe could not work (`%h` arrives as `<name>.roomler`) | #1573 — the suffix and the MagicDNS domain are stripped ([`localclient.rs:623`](../agents/roomler-cli/src/localclient.rs#L623)) |

### Reference run — `20260924-155559`, every target on agent 0.4.101

| target | carrier (direct · relay) | loss | p50 / p95 ms (direct) | SSH (both arms) | scp 32 MiB | transitions (per arm) |
|---|---|---|---|---|---|---|
| CORPLAP-1 | relay · relay | 0 % | 43 / 70 | 6/6 | ✅ sha256 | 0 / 189 samples |
| CORPLAP-2 | relay · relay | 0 % | 56 / 79 | 6/6 | ✅ sha256 | 0 / 189 |
| CORPLAP-3 | relay · relay | 0 % | 47 / 90 | 6/6 | ⛔ the target has no `sftp-server` | 0 / 189 |
| fleet server A | relay · relay | 0 % | 2 / 3 | 6/6 | ✅ sha256 | 0 / 189 |
| fleet server B | **direct** · relay | 0 % | 0 / 0 | 6/6 | ✅ sha256 | 0 / 189 |

### The rails

- **It enrols into the fleet org** — the one lane that does, because the mesh is tenant-scoped and a
  test-org VM cannot see a fleet-org laptop at all. The org does not allow ephemeral keys, so the
  VM joins with a standard single-use token and there is **no self-cleaning net**: the cell deletes
  its own device row from an `EXIT` trap and the run asserts the device count is back at baseline.
- **Nothing on a corp laptop is configured, restarted or left behind.** Carrier pinning happens
  only on the VM; the transfer payload is deleted and the deletion verified as the identity that
  wrote it.
- ⚠️ `PUT …/agent/{id}/ssh-policy` is a **full replace**. The lane grants the VM `can_originate`
  through that object, so any probe that writes a partial policy onto a live lane VM revokes it —
  measured: a whole arm's SSH column read 0/15 *"not permitted to originate"* while the verdict
  stayed green. Read the stored policy, change one field, restore the original.
- It is **opt-in** (`--lane stress`) and takes about 2 h 50 min for both arms. The target list,
  credentials and the client key live in a private env file on the driver host, never in git — they
  name real machines.

## The room-capacity bench (FR-115 O4)

What one meeting room carries. A room is one mediasoup router on one worker thread, and
nothing pipes a room across workers, so this measures the room's ceiling directly: one worker
with production's settings (`media::worker_pool::worker_settings`) and one router with
production's codecs (`media::room_manager::media_codecs`), under synthetic participants that
send what the client sends (one VP8 camera stream with no simulcast and one Opus stream each,
every participant consuming every other one's).

```bash
RUST_LOG=warn cargo run --release -p roomler-ai-mod-conference --example room_capacity -- \
    --steps 5,10,15,20,25,30 --video-kbps 1700     # 0 = audio only
```

```mermaid
flowchart LR
  G["generator thread<br/>Opus every 20 ms, a VP8 frame every 1/fps"] -->|RTP| ST["N send PlainTransports<br/>(comedia)"]
  ST --> W(("ONE worker thread<br/>production settings"))
  W -->|"SRTP, N·(N−1) per stream"| RT["N recv PlainTransports"]
  RT --> S["sink threads<br/>count RTP, not RTCP"]
  P["/proc/self/task/TID/stat"] -.->|the worker thread's CPU| W
```

| Column | Means |
|---|---|
| `cpu_%` | the worker THREAD's CPU, from procfs. mediasoup's `get_resource_usage` is process-wide when the worker runs as a thread, so it would count the bench too |
| `delivered` | RTP that reached the receivers over RTP that should have: each generated packet once per other participant. The knee is where it leaves 100 % |
| `fwd_Mb/s` | what the worker says it sent (`rtp_bytes_sent`). Beside `out_Mb/s` it tells a slow receiver from a saturated worker |
| `bench_%`, `late` | the bench's own CPU, and the sends its generator skipped. Neither may be the bottleneck |

- ⚠️ **An upper bound.** ICE consent and DTLS, receiver RTCP (reports, transport-cc, NACKs),
  retransmission and the senders' SRTP decryption are not modelled, and each costs the real
  worker more.
- ⚠️ **Run it on production's CPU class.** Measured 2026-10-26 (FR-115, *O4, measured*): the
  knee with cameras on is N = 20 on a Zen 5 and N = 15 on a Zen 1.
- `--log-level` overrides production's worker log level (mediasoup 0.20's default is `Debug`
  with every tag on, whatever its doc says), and `--no-liburing` turns io_uring off. Neither
  moved the knee. Each row's JSON twin (`O4 {…}`) records both settings.
- A saturated worker floods the log with `BitrateProber … probe delay too high` WARNs, so
  filter the output for the table rows.
