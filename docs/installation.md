# Installation

Every way to put the Roomler node stack on a machine, on every supported platform.
"Daemon" means `roomlerd` — the full node: remote-desktop target, tunnel exit, and
overlay-mesh member. "Tunnel client" means just the `roomler` CLI for opening
forwards/SOCKS5 from the machine you sit at. *Re-checked against master on
2026-09-02 (0.4.47).*

## Which installer do I want?

```mermaid
flowchart TB
    START["I want to install…"] --> ROLE{"role?"}
    ROLE -->|"reach THIS machine remotely<br/>(desktop · tunnel exit · mesh)"| DAEMON["daemon (roomlerd)"]
    ROLE -->|"open tunnels FROM here only"| TC["tunnel client (roomler CLI)"]

    DAEMON --> OS1{"OS?"}
    OS1 -->|Windows| WGUI{"GUI or terminal?"}
    WGUI -->|GUI| WIZ["roomler-setup wizard<br/>role picker → MSI"]
    WGUI -->|terminal| PS1["irm roomler.ai/api/setup/install.ps1 | iex"]
    OS1 -->|Linux| LGUI{"GUI or terminal?"}
    LGUI -->|"GUI (FR-129 B1)"| LWIZ["roomler-setup wizard<br/>per-user or system daemon →<br/>the embedded install.sh halves,<br/>one pkexec prompt"]
    LGUI -->|terminal| SH["curl roomler.ai/api/setup/install.sh | sh<br/>--role daemon (.deb x86_64/arm64)"]
    OS1 -->|macOS| MGUI{"GUI or terminal?"}
    MGUI -->|"GUI (FR-129 B1, B2)"| MWIZ["roomler-setup wizard<br/>per-user daemon + the root half<br/>(the overlay box) → install.sh halves,<br/>one osascript admin prompt"]
    MGUI -->|terminal| PKG["install.sh --role daemon (.pkg, arm64)"]
    LWIZ -.->|"only when the server says<br/>wizard_linux_daemon: true"| LGUI
    MWIZ -.->|"only on<br/>wizard_macos_daemon: true"| MGUI

    TC --> OS2{"OS?"}
    OS2 -->|Windows| TCW["wizard (tunnel-client role)<br/>or the zip"]
    OS2 -->|Linux/macOS| TCU["install.sh --role tunnel<br/>(tarball / .deb)<br/>or the wizard (tunnel client only)"]
```

Everything needs an **enrollment token** — minted in the admin UI
(**Devices → Enroll → Device** for daemons, **Devices → Enroll → Tunnel client**
for CLIs), valid 10 minutes, single-use — or, for a daemon, a **pairing**
(FR-129): the wizard's "Set up in the browser", and `--pair` on the terminal
installers ([below](#pairing-from-a-terminal)), mint that same token into the
installing process after you approve a code at `/pair`, so nothing is copied or
pasted.

### The wizard's first page: the background service by default (FR-129 C1)

The Welcome page opens with a role already picked, which the person can change
before anything happens: the background service on a machine with nothing
installed, and an existing install's own flavour otherwise, so a default never
switches a flavour or changes a device's security posture. Rust decides
(`agents/roomler-setup/src/role.rs:331`, `default_role`, carried as
`defaultRole` on the detection); the SPA only applies it, when nothing is picked
yet, and never saves it (a click does). The "Join the overlay network" box keeps
its per-OS default, ticked for every preselected daemon role.

| OS | nothing installed | a per-user install | a machine-wide install (or both) |
|---|---|---|---|
| Windows | **background service** (perMachine + SystemContext: the lock screen, UAC dialogs, admin apps) | this user only | the service's SystemContext switch (`ROOMLERD_ENABLE_SYSTEM_SWAP` in the `Roomler` service's SCM Environment, read as the daemon reads it): on → background service; off or absent → attended service (SystemContext would make the lock screen remotely controllable, a choice left to the person); unreadable → nothing preselected |
| Linux | **system service** (root), once the server offers the Linux daemon cards; the tunnel client while it does not | this user only | system service |
| macOS | **this Mac** (with the root half, the overlay box being ticked), once the server offers the macOS cards; the tunnel client while it does not | this Mac | this Mac |

Where an installed flavour is not offered (a Linux or macOS server with the
switch off), nothing is preselected: the tunnel client would be another product
than the one the device has. An installed tunnel client does not change the
default; the daemon roles carry the `roomler` CLI too.

**A new launch resumes a run only from the Server or the Token page.** The
wizard's saved state (`%LOCALAPPDATA%\roomler\roomler-setup\data\wizard-state.json`
on Windows) restores its role and device name only when the run was killed on
one of those two pages; a run that finished, stopped on Welcome, or was cut off
during the install starts a new run at Welcome, with the default device name.
The server URL is kept either way. Before FR-129 C1 a finished run's role and
name came back: a test run's tunnel-client role preselected the tunnel card on
the operator's own machine, and its device name was offered again.

### The Token page judges a token on the server's clock (#3523)

On the paste path the Token page reads the token without verifying it and shows its
issuer, type and expiry. It judges the token's `exp` on the **configured server's
clock**, never on this computer's clock alone. A fresh enrollment token lives 10
minutes, and a computer whose clock ran ahead (a cloned Windows VM boots about 3 h
ahead) used to refuse tokens the server would still accept. The server verifies the
token at enrollment either way.

- **The reading** is the `Date` header of the server's answer to the setup-features
  request the page sends when it loads (`agents/roomler-setup/src/features.rs:285`). It
  counts only when the answer is the server's own: a 2xx JSON object from the origin that
  was asked (`agents/roomler-setup/src/features.rs:241`, `tells_the_servers_clock`). The
  target of a redirect to another origin, a proxy's or a captive portal's page, and an
  older server's 404 leave the clock unknown. A reading is kept with the monotonic time it
  arrived (`agents/roomler-setup/src/server_clock.rs:50`) and carried forward on that
  clock, so a wall-clock step does not move it. It is used for 5
  minutes by either clock; after that the check asks the server again
  (`agents/roomler-setup/src/server_clock.rs:112`).
- **The verdict** (`agents/roomler-setup/src/commands.rs:608`, `judge_expiry`):

| The server's clock | Expired by the server's clock | Expired by this computer's clock only | Neither |
|---|---|---|---|
| known | **blocks**: "This token has already expired" | warns with the gap ("3 h ahead of the server's"); Continue stays enabled | continues |
| unknown: no answer, no `Date` that parses, or an answer that is not the server's own | (cannot be known) | warns; Continue stays enabled | continues |

A token with no `exp` blocks, as before. The macOS second token follows the same rule
(`agents/roomler-setup/src/front/app.js:1105`, `rootTokenProblem`). The expiry the page shows
("in N min", "N min ago") is counted on the server's clock when the wizard has a reading of it.

### The install page: a list of steps, and a failure that says why (#3432, #3590)

The Install page draws what Rust sends it and keeps nothing of its own about the
run. Two models in the wizard make that hold: the checklist is the run's list of
steps, and a failure is one typed value built in one place. Before them, a
failed install read `resolve installer: GET <url>` for a refused connection, a
name that does not resolve, a refused certificate, a timeout and a 503 alike,
under a terminal event whose step was always `install`, and rows the page kept
per event type stayed on the hourglass.

```mermaid
flowchart LR
  S["a pipeline step"] -->|"begin and end marks, events"| T["Steps tracker (steps.rs)"]
  S -->|"an error, .or_fail(code)"| T
  T -->|"ProgressEvent::Steps, the whole checklist"| P["Install page (app.js)"]
  T -->|"settle the rows, then Failure::build"| F["Failure (failure.rs)"]
  F -->|"conclude: ProgressEvent::Error"| P
  F -->|"the same line"| L["the wizard's log"]
  T -->|"warnings()"| D["Done page"]
```

**The checklist.** Each pipeline starts the tracker with the steps every run of
it takes (`Steps::started`, `agents/roomler-setup/src/steps.rs:377`): on Windows
preflight, resolve, download, verify, package, enroll
(`agents/roomler-setup/src/orchestrator_agent.rs:216`); for the tunnel client
preflight, resolve, download, verify, extract, integrate, enroll
(`agents/roomler-setup/src/orchestrator_tunnel.rs:82`); on Linux and macOS
preflight, package, the person's steps
(`agents/roomler-setup/src/orchestrator_unix.rs:115`). The begin and end marks
the opt-in diagnostics already record move the rows (`Steps::begin`,
`steps.rs:389`). A step the plan does not name (the service restart, the
companion, the anchor, the root half) gets its row where the run is when it
begins (`steps.rs:250`), and a pending row the run passes over is dropped: it
did not apply. After every change the tracker sends the whole checklist as one
`ProgressEvent::Steps { rows }` snapshot
(`crates/roomler-setup-core/src/progress.rs:227`, each row a
`StepRow { step, state, label, detail }`, `progress.rs:247`), and the page draws
the last one (`handleProgress`, `agents/roomler-setup/src/front/app.js:1766`;
`renderInstall`, `app.js:1845`).

| Row state | When | The page shows |
|---|---|---|
| `pending` | the plan names the step and the run has not reached it | ○ |
| `running` | its begin mark came and its end has not | ⏳ |
| `done` | the step ended well, or the next one began | ✓, with what the step's last event said |
| `failed` | the run failed in it, or a best-effort step (the companion) failed and the run went on | ✗; "Cancelled" when the person cancelled |
| `not_reached` | the run failed before it | –, dimmed |
| `warning` | a warning-class event, a row of its own after the step it came in | ⚠ and its words |

The looks are `agents/roomler-setup/src/front/styles.css:318-325`.

Every event is placed in one exhaustive match (`seen`, `steps.rs:553`), so a new
event does not compile until it says what it does to the checklist.
`PreflightWarning`, `AnchorSkipped`, `DaemonRestartSkipped`, `CompanionAbsent`
and `ElevationUnavailable` each keep a row of their own, in the order they came
(`steps.rs:289`). A progress event (the version resolved, the checksum, the
signer, the installer's exit, the preflight's words) replaces only its own
step's words (`steps.rs:305`); the download's ticks and a script's lines have
panels of their own. The daemon's and the companion's downloads are separate
rows. No row names an MSI flavour: `AssetResolving` is drawn nowhere, and the
preflight says what is installed here already and what the install does to it,
in a person's words (`label_existing`, `orchestrator_agent.rs:1798`,
`orchestrator_unix.rs:1592`; `orchestrator_tunnel.rs:452`), for example
"Roomler is installed for the whole computer (version 0.4.207): this install
replaces it". A switch to the other kind is the switch's warning row to say.
Done lists every warning the run raised, each once (`Steps::warnings`,
`steps.rs:479`, into `DoneReport.warnings`,
`agents/roomler-setup/src/commands.rs:745`; `renderDone`, `app.js:1934`): the
anchor's note there carries only its manual command.

**The failure.** An error site hands over the error itself (`.or_fail(code)`
takes an error, never a `String`) and adds what it was doing with
`.context(…)`, so no site can format the cause away. The tracker first settles
every row (`steps.rs:324`: the open step fails and each pending row reads not
reached) and sends them, then builds the failure (`fail_as`, `steps.rs:527`,
which calls `Failure::build`, `agents/roomler-setup/src/failure.rs:129`, the one
place the words are made). The step is the tracker's open step, never the
site's say. One function sends the terminal
`ProgressEvent::Error { step, kind, status, words, chain }`
(`progress.rs:216`) to the page and the replay log and writes the same line to
the wizard's log (`conclude`, `failure.rs:187`). The page titles it "Install
failed at: ‹the failed row's label›" (`app.js:1888`), shows the words, and keeps
the whole chain under Details.

The kind (`Kind`, `failure.rs:46`) is decided by walking the error's causes and
downcasting each, never by reading its text, and the words follow from it
(`failure.rs:300`):

| Kind | Decided on |
|---|---|
| `name_not_resolved` | `NameNotResolved`, from the wizard's own resolver (`crates/roomler-setup-core/src/http.rs:105`) |
| `secure_connection_failed` | `native_tls::Error`, raised in the handshake: an untrusted certificate, or a handshake a middlebox cut, so the words name the usual cause rather than claim one (`failure.rs:313`) |
| `connection_refused`, `timed_out` | the `io::Error` kind under a request, `reqwest::Error::is_timeout()`; an enroll that ran out after it was sent says that its token may have been used (#4815, below) |
| `status` | `HttpStatus` (`crates/roomler-setup-core/src/http.rs:155`), the enroll's `EnrollRejected`, `reqwest::Error::status()` |
| `bad_answer`, `unreachable` | an answer that does not decode, any other request error |
| `local_file` | an `io::Error` no request raised |
| `refused` | a `package_step::Refusal`, or words with no cause under them (`Said`) |
| `cancelled` | the person's cancel |

Against local endpoints the wizard's own client reads, for a closed port, "could
not reach 127.0.0.1: the connection was refused"; for a `.invalid` name, "could
not find ‹name›: the name did not resolve"; for a self-signed certificate,
"could not set up a secure connection to 127.0.0.1. The usual cause is a
certificate this computer does not trust"; for a server that never answers,
"it did not answer in time"; and for a 503, "answered 503 Service Unavailable,
so it could not serve this right now". Each with the whole chain under it, from
`GET <url>` to the operating system's own error.

### Every request the wizard sends has a bound (#4815)

Up to #4815 the enroll's request had no timeout at all: its client was the
shared builder with nothing added. A network that accepts the connection and
never answers (a TLS-inspecting middlebox, a proxy that keeps the connection, a
path whose far end is gone) left the Enroll row on its hourglass, with no words and
no Retry, for as long as the person waited. Two other requests, the Welcome
page's features fetch and the opt-in diagnostics' send, built their clients
beside the shared builder.

Now the one builder takes the bound: `wizard_shared::http::builder(bound)`
(`crates/roomler-setup-core/src/http.rs:96`) sets reqwest's `timeout` (the whole
request, from the connect to the end of the answer's body) and its
`connect_timeout` (the name, the TCP connect, a proxy's tunnel and the TLS
handshake). A `Bound` is made only by `Bound::new(total, connect)`
(`crates/roomler-setup-core/src/http.rs:66`), which refuses a connect phase with no time, one longer than the
whole, and a whole longer than an hour (`Bound::LONGEST`). Each bound is a
`const` beside its request, so a refused one fails the build. There is no
unbounded `Bound`: a request that truly must not time out would have to add one,
by name and with its reason, and none does. The test `request_gate`
(`agents/roomler-setup/src/request_gate.rs`) parses both wizard crates' source,
on every platform, and fails on a reqwest client built anywhere but the builder
and on a `timeout`, `connect_timeout` or `read_timeout` set anywhere but there.

| Request | Its bound | Whole | Connect phase |
|---|---|---|---|
| Every enroll: the Windows daemon roles (`enroll_issued`), the Linux and macOS person's and system scope's (`enroll_folded`), a Mac's root half and a one-row Mac (`enroll_fresh_as`), the tunnel client (`tunnel_enroll::enroll`) | `ENROLL`, `agents/roomler-setup/src/enroll_step.rs:77` | 60 s | 30 s |
| The features fetch, the Welcome page's and the install's, and the one-row form's release | `FETCH_BOUND`, `agents/roomler-setup/src/features.rs:48` | 5 s | 5 s |
| The opt-in diagnostics' send | `SEND_BOUND`, `agents/roomler-setup/src/diagnostics.rs:53` | 3 s | 3 s |
| The installer's metadata, the companion's release list | `METADATA`, `crates/roomler-setup-core/src/asset_resolver.rs:34` | 30 s | 30 s |
| The installer's download | `DOWNLOAD`, `asset_resolver.rs:39` | 15 min | 30 s |

Two requests the wizard makes through the daemon's crate build their clients
there, on that crate's own builder with a bound of their own (#4865, below):
the pairing's start and poll (`REQUEST_BOUND`, 20 s,
`crates/agent-core/src/pairing.rs:53`) and the removal of a refused ephemeral
row (`UNENROLL`, 3 s, `crates/agent-core/src/enrollment.rs:44`).

**The enroll's 60 s comes from a measurement.** When it was chosen,
the slowest successful enroll step the wizard's opt-in diagnostics
had recorded over 90 days took 5.7 s (on Windows, where the step
also holds the wait for a reinstalled daemon), a refused one was
answered in about 1 to 1.5 s, and none had ended without an answer.
The sample is small and Windows only, so the bound is ten times its
slowest, with room for a slow corporate proxy, and the connect
phase has half of it.

```mermaid
flowchart LR
  R["an enroll request"] --> C{"connected within 30 s?<br/>name, TCP, proxy tunnel, TLS"}
  C -->|"no"| N["timed_out: nothing was sent,<br/>so the words say nothing of the token"]
  C -->|"yes: the request is sent"| A{"answered within 60 s<br/>of its start?"}
  A -->|"yes"| E["enrolled, or the server's refusal"]
  A -->|"no"| S["timed_out, and the words add<br/>that the token may have been used"]
```

**What a timed-out enroll says.** It ends as `timed_out` with a Retry, as any
request that ran out does, and reaches the opt-in diagnostics as a failed
`enroll` step with `enroll_network`, where before it wrote nothing. The
enrollment token is single-use, and a request that was sent may have been
answered by a server that spent the token while its answer was lost; the wizard
cannot tell. So on the two steps that spend a token, the enroll and a Mac's root
half (`spends_a_token`, `agents/roomler-setup/src/failure.rs:218`), a request
that ran out after its connect phase (`!reqwest::Error::is_connect()`,
`failure.rs:282`) adds to its words "The server may have used the enrollment
token before its answer was lost: if Retry then says the token was already used,
get a new one (or pair again) and Retry." (`MAY_HAVE_SPENT_THE_TOKEN`,
`failure.rs:199`). A request that ran out in its connect phase sent nothing,
says nothing of the token, and its Retry can use it.

**The token on that Retry.** No enroll path in the wizard can mint a fresh token
by itself: Setup has no sign-in, and a pairing delivers its token once
(`crates/agent-core/src/pairing.rs:21`). So every path's Retry sends the same
token. A Retry that the server refuses as the token's second use, after a
timeout that came once the request was sent, is fixed with a new token, or with
a new pairing, as the words above say. A lost answer leaves nothing to clean up:
an enroll with a new token for the same machine refreshes the row the lost one
made (`crates/modules/fleet/src/agent.rs:404-410`). The server does not answer a
repeat of a spent token as it answered the first: without a binding to the
client that sent the first request, a spent token would work again for anyone
who holds it and knows the machine id, which is no secret.

### Every request the daemon's crate sends has a bound (#4865)

Up to #4865 the enrollment that `roomler-node-core` sends for the daemon and
the companion had no timeout either: its client was `reqwest::Client::new()`.
On a network that accepts the connection and never answers, `roomlerd enroll`
and `roomlerd re-enroll` waited, with no words, for as long as the person did;
the companion's Enroll and Re-enroll stayed on their spinner; and a join an
administrator pushed (Add to another organization) never ended on a device
without the one-row lock.

Now that crate builds every client one way, as the wizard does:
`roomler_node_core::http::builder(bound)` (`crates/agent-core/src/http.rs:90`)
sets reqwest's `timeout` and `connect_timeout` from a `Bound` (`crates/agent-core/src/http.rs:41`),
made only by `Bound::new(total, connect)` (`crates/agent-core/src/http.rs:59`) with the same three
refusals as the wizard's. The two crates do not depend on each other, so each
has its own. The test `request_gate`
(`crates/agent-core/src/request_gate.rs`) parses the crate's source and fails
on a reqwest client built anywhere but the builder and on a `timeout`,
`connect_timeout` or `read_timeout` set anywhere but there. On the code before
#4865 it named nine such sites, in the enrollment, the removal, the pairing's
two calls and the log upload.

| Request | Its bound | Whole | Connect phase |
|---|---|---|---|
| Every enrollment the daemon and the companion send: `roomlerd enroll` (with a token or `--pair`), `roomlerd re-enroll`, a pushed join, the companion's Enroll and Re-enroll | `ENROLL`, `crates/agent-core/src/enrollment.rs:38` | 60 s | 30 s |
| A pushed join while it holds the one-row lock (root's daemon on a Mac, FR-155 P3b) | `JOIN_EXCHANGE`, `agents/roomlerd/src/one_row/write.rs:53` | 30 s | 15 s |
| The pairing's start and poll, the wizard's and `roomlerd enroll --pair`'s | `REQUEST_BOUND`, `crates/agent-core/src/pairing.rs:53` | 20 s | 20 s |
| The removal of a row: an ephemeral device's at its stop, a refused ephemeral row's (#4352) | `UNENROLL`, `enrollment.rs:44` | 3 s | 3 s |
| A batch of log lines | `UPLOAD_BOUND`, `crates/agent-core/src/logs_upload.rs:422` | 30 s | 30 s |

Only the enrollment's bound is new. The others keep the whole they had, and
their connect phase may take all of it. The enrollment's 60 s is the wizard's
`ENROLL`, from the measurement above: the daemon and the companion send the
same request to the same route. A pushed join under the one-row lock was bounded
before, by a timer around the whole exchange (30 s), which could not tell a
request that was sent from one that was not; its bound is now the request's own
(`agents/roomlerd/src/org_join.rs:150`).

**What a timed-out enrollment says.** Each caller names where the enrollment was
asked for (`Asked`, `enrollment.rs:347`), and `explained` (`enrollment.rs:433`)
puts that place's words on an enrollment that ran out of its bound: the server
did not answer in time, and what to do there. It reads the error's causes for
reqwest's own timeout (`RanOut::of`, `crates/agent-core/src/http.rs:111`), never their text. When the
request ran out after its connect phase (`!reqwest::Error::is_connect()`), the
words add #4815's sentence on the single-use token, in that place's terms. A
refusal, a refused connection and a name that does not resolve read as before.

| Where | Ran out before the request was sent | Added once it was sent |
|---|---|---|
| `roomlerd enroll` (`agents/roomlerd/src/app.rs:3017`) | `Error: enrollment failed`, caused by "the server did not answer in time. Check this computer's network or proxy, then run `roomlerd enroll` again." | "The server may have used the enrollment token before its answer was lost: if `roomlerd enroll` then says the token was already used, get a new one (or pair again) and run it again." |
| `roomlerd re-enroll` (`app.rs:3524`) | `Error: re-enrollment failed`, caused by the same words, ending "then run `roomlerd re-enroll` again." | "… if `roomlerd re-enroll` then says the token was already used, get a new one and run it again." |
| a pushed join (`agents/roomlerd/src/org_join.rs:174`), in the device's log as `rc:agent.join_org failed` | "exchanging the pushed enrollment token: the server did not answer in time. Add the device to that organization again (Add to another organization)." | "The server may have used the pushed enrollment token before its answer was lost: if that organization then lists the device as already added, remove it on that organization's Devices page and add it again." |
| the companion's Enroll (`agents/roomler-desktop/src/commands.rs:752`) | "Enrollment failed: the server did not answer in time. Check this computer's network or proxy, then try again." | "The server may have used the enrollment token before its answer was lost: if trying again says the token was already used, get a new one and enroll with it." |
| the companion's Re-enroll (`commands.rs:825`) | "Re-enrollment failed: …", the same words | "… get a new one and re-enroll with it." |

Each is followed by its causes, from `POST /api/agent/enroll` to reqwest's
own. The companion's page puts "Enrollment failed: " or "Re-enrollment failed: "
before what its command returns (`agents/roomler-desktop/src/front/onboarding.js:201`,
`:177`), so the command no longer says it too. The server refuses a second use
of a token with 401 "This enrollment token has already been used"
(`crates/core/src/error.rs:178`), and an enrollment with a new token for the same
machine finds the row the lost answer made (`crates/modules/fleet/src/agent.rs:404-410`),
so a new token is all `roomlerd enroll` and the companion need. A pushed join has
no token the device could send again: each push mints a new one, and the
picker greys out an organization that already holds the device's live row
(`crates/modules/fleet/src/agent_org.rs:366-373`,
`ui/src/components/admin/AgentsSection.vue:2820-2822`), so that row is removed
before the next push.

```mermaid
flowchart LR
  R["an enrollment:<br/>roomlerd, a pushed join, the companion"] --> C{"connected within 30 s?<br/>15 s for a join under the one-row lock"}
  C -->|"no"| N["the server did not answer in time:<br/>nothing was sent, the token is unused"]
  C -->|"yes: the request is sent"| A{"answered within 60 s?<br/>30 s for a join under the one-row lock"}
  A -->|"yes"| E["enrolled, or the server's refusal, as before"]
  A -->|"no"| S["the server did not answer in time,<br/>and the token may have been used"]
```

## Enrollment — what every path does

```mermaid
sequenceDiagram
    participant I as Installer (wizard / script / MSI)
    participant S as roomler.ai
    participant D as roomlerd

    I->>S: GET /api/agent/latest-release (or /api/setup, /api/tunnel)
    S-->>I: manifest (version, per-platform assets, sha256)
    I->>S: GET /api/agent/installer/{flavour}
    Note over I,S: artifact streams through roomler.ai —<br/>corporate AV allow-lists trust the origin
    I->>I: sha256 verify → install → register autostart
    I->>S: POST /api/agent/enroll {enrollment_token, machine_id, …, install: {method, scope}}
    S-->>I: {agent_id, tenant_id, agent_token} → written to config.toml
    D->>S: /ws?role=agent — the machine appears in Devices
```

⚠️ **Not every download streams through roomler.ai.** The MSI downloads (the
wizard's and `install.ps1`'s) and the tunnel CLI's installers do
(`/api/agent/installer/{flavour}`, `/api/tunnel/installer/…`). These fetch the asset's own URL from the manifest,
which is GitHub's (`github.com/…/releases/download/…`, redirected to
`release-assets.githubusercontent.com`, measured 2026-10-18):
- `install.sh`'s daemon and companion packages (`.deb`, `.rpm`, tarball, `.pkg`);
- `install.ps1`'s companion, `roomler-desktop.exe` (`scripts/install.ps1:399`);
- every self-update, and the daemon's own refresh of its companion (`download_asset`,
  `agents/roomlerd/src/updater.rs:1433`).

A host behind an allow-list needs both GitHub hosts for those. `install.ps1`
also fetches the Visual C++ runtime from `aka.ms` when it is missing
(`scripts/install.ps1:173`).

**The release itself is looked up through roomler.ai** (`GET /api/agent/latest-release`, or
`ROOMLERD_UPDATE_URL`). Only the bytes come from GitHub's download hosts:

| Lookup | Asks | GitHub's API, `api.github.com` |
|---|---|---|
| the update check (`check_once`) | the feed | only when roomler.ai cannot answer (`fetch_latest_release`) |
| the Windows tray refresh, the Linux companion's sync: the daemon's own release (#3818) | the feed, for the exact tag `agent-v<own>` | never. When roomler.ai cannot answer, they skip and retry |
| a crash-loop rollback, an operator's pinned update (`pin_version`) | the feed first | by tag, only when the feed cannot name the release (one older than the feed's page, or the feed down), logged |

So a daemon host that reaches roomler.ai needs `github.com` and `release-assets.githubusercontent.com`,
and not `api.github.com`.

`machine_id` is a stable hardware hash and `(tenant_id, machine_id)` is unique —
re-running an installer on a known machine reuses its identity instead of
duplicating it.

**A reinstall keeps the device's settings** (#2338, FR-129 B1). `roomlerd
enroll` and the setup wizard, on every OS, fold the new enrollment into the
config already at its path instead of replacing it
(`agents/roomler-setup/src/enroll_step.rs`). A refresh of the same organization
keeps the mesh and its key, the routes, the lock and consent policy and every
other operator-owned key; of the wizard's Advanced boxes, only the ones the
person *touched* are written over them. An enrollment into **another
organization** is added beside the primary one (`roomlerd org ls`):

- none of the Advanced boxes is written then, touched or not, because they are
  the primary enrollment's settings (`auto_grant_session` is the device's
  consent policy for every organization);
- the added organization's private network starts off (`roomlerd org overlay
  <label> netstack` joins it), and the daemon mints that organization's own
  key at its first start on the mesh (`org_join::heal_org_keys`);
- the Done page names the added organization's device, not the primary's;
- on Windows, a token minted to anchor the device does not anchor it: the
  machine's one SYSTEM anchor stays with the primary organization.

**On Windows the reinstalled daemon runs the new enrollment at once** (#3116).
The perMachine MSI restarts the service *before* the wizard enrolls, so the
daemon then running loaded the config from before the reinstall. Up to 0.4.187
its first startup save wrote that copy back over the wizard's a second later,
so a reinstall's new enrollment never took, and neither did a touched box or a
new name. Two changes close it:

| Where | What it does |
|---|---|
| the daemon's start (`agents/roomlerd/src/app.rs:4294`, `crates/agent-core/src/config.rs:4978`) | The saves a daemon makes while it starts (a migration, a minted key, the crash bookkeeping) write the copy it loaded. Each one now checks first that the file is still the one it loaded or last wrote itself. A config another process wrote in the meantime is not written over; the daemon runs it from its next start. Every later writer already reloads under the daemon's write lock. On a one-row Mac, root's daemon takes the one-row lock for each of these saves (FR-155 P3b): a start that finds it held writes nothing, connects, and saves its changes once the lock is free. |
| the wizard (`agents/roomler-setup/src/orchestrator_agent.rs:660`, `:1009`) | On a perMachine reinstall it reads the config to fold into only once the daemon the MSI restarted answers on its LocalAPI (up to 90 s), which a daemon serves only after its startup saves, so an older daemon's save cannot land after the wizard's write either. After the write it asks that daemon to restart through its own LocalAPI (`RestartDaemon`, the companion's Apply now), as `install.sh` restarts the Linux unit. That is the internal arm: the restart is not counted as a crash, and an ephemeral device does not take it for the OS stop that unenrolls it. When the daemon declines or does not answer, the Done page says why: the enrollment is written and takes effect at its next start. |

**A reinstall of the pre-logon service needs Roomler Setup run as
administrator.** Once that config is there, the daemon keeps its folder to
SYSTEM and Administrators (#3073, #3609), and a wizard that is not elevated
cannot open it. The wizard says so on its first page, before a token is pasted
or paired (`agents/roomler-setup/src/orchestrator_agent.rs:1310`), and the
install refuses it before anything is downloaded (`:299`). Before the enroll it
also stops on a config it may not read (`agents/roomler-setup/src/machine_write.rs:195`,
never reported as a damaged config) or a folder it may not write (`:201`). The
token is never spent on a config that cannot be written. A **fresh** install of
that role still works from a double-click, with its one prompt: the step that
runs the installer as administrator also writes the machine enrollment (#3609,
described with the step below). The folder can outlive the
service (`install.ps1 -Uninstall` leaves it), so the note says "This device
already has the background service" only when detection found one, and
otherwise "An earlier background service left its settings on this device"
(#3247 item 11, `agents/roomler-setup/src/front/app.js`, `elevationNoteLead`).

**The wizard asks for those rights itself** (FR-129 C3). The note on its first
page carries a **Restart as administrator** button: the wizard starts its own
image again through the shell's `runas` verb (one UAC prompt,
`crates/roomler-setup-core/src/elevation.rs`) with
`--role <role> [--server <url>] [--session-data <folder>] --after-elevation <its pid>`
(the folder is its own `%LOCALAPPDATA%`), and exits once the elevated copy has started,
handing it the right to take the foreground. Nothing secret is on that command line:
it happens on Welcome, before a token exists. The elevated copy
(`agents/roomler-setup/src/launch.rs`):

1. waits, at most 30 s, for the limited copy to exit, **before** Tauri's
   single-instance plugin looks for a running copy — otherwise it would find
   the dying copy's lock, hand it its arguments and quit. With over-the-shoulder
   credentials (a standard user typing an administrator's password) the copy is
   another account, may be refused a handle on the limited one, and polls the
   process list instead; it also runs in that account's profile, which is why
   the role travels on the command line rather than in the saved state;
2. keeps its WebView2 data in its own folder, under the LIMITED copy's
   `%LOCALAPPDATA%` (`...\ai.roomler.setup\elevated`): WebView2 shares one browser
   process among every host naming the same folder, the limited copy's can
   outlive it by a moment, and an elevated host must not join a limited browser
   process. The folder goes through the API (Tauri's `data_directory`, so the
   main window is created by the wizard's setup hook and `tauri.conf.json` says
   `"create": false`), never through `WEBVIEW2_USER_DATA_FOLDER`: an elevated
   WebView2 host ignores every `WEBVIEW2_*` environment variable — for the same
   reason an elevated wizard's debugging port comes only from the HKLM policy.
   It sits in the limited copy's profile because WebView2's browser process
   de-elevates to the session's user, who cannot open an administrator's
   profile: with the folder there, over-the-shoulder credentials give a white
   window that goes away after about a minute. A limited run keeps Tauri's folder
   unchanged;
3. comes to the front, or it would open behind the browser the wizard was
   started from;
4. opens on Welcome with the handed role preselected, over the detected
   default, and the Continue gate as usual.

A right-click **Run as administrator** by a person who is an administrator works
as it always has, in that account's own folder. **With another account's password**
that start has no limited copy to name the session's folder, so it finds it (#3229): the
owner of the session's `explorer.exe` from `WTSEnumerateProcessesW`, and that SID's folder
from the machine's `ProfileList`. It then opens with only the machine-wide service on offer,
as the button does. If it finds another account's shell but no folder that person can use
(say a profile whose `AppData\Local` is elsewhere), it says so and stops, before any window,
instead of the white window above or Edge's "We couldn't create the data directory". A
session with no Explorer at all (a replaced shell) cannot be told apart from a person elevating
themselves, and still shows that white window: there, start the wizard normally and use the
button.

**The cards follow what can work here** (`role::RoleLimit`,
`agents/roomler-setup/src/role.rs:235`), and a note on Welcome says why:

| The situation | The cards | Why |
|---|---|---|
| Another account's password was typed at the prompt (the limited copy's `%LOCALAPPDATA%`, passed as `--session-data`, differs from this process's) | the background service only | anything else would install into that administrator's profile and still report Done |
| The machine's policy refuses prompts from a standard user (`ConsentPromptBehaviorUser=0`, set by the CIS and STIG baselines) | **this user only**, preselected, and the tunnel client | a machine role would lead through pairing and the download into "blocked by your system administrator" |

`cmd_install` and `cmd_pair_start` hold the same rule for a run that resumes past Welcome.

**An elevated wizard opens the pairing page through Explorer.** A browser started directly
would take its token: under another account's password that was Edge as the administrator,
at high integrity, on the standard user's desktop (FR-129's log, 2026-11-02).
`launch::open_through_the_shell` leaves it to the session's own Explorer, so the page opens in
that person's browser and profile, at medium integrity.

**What an elevated wizard trusts.** Its folder is usually Downloads, a limited process can write
that folder and `HKCU\Environment`, and the same image goes on to run elevated:

- it loads DLLs from System32 alone (the linker's `/DEPENDENTLOADFLAG:0x800`,
  `SetDefaultDllDirectories`, and `secur32.dll`, `wintrust.dll` and `wtsapi32.dll` delay-loaded, since that flag
  does not reach an import's own imports), and `pe-dependent-load-flags.ps1` reads the flag and the import table
  back from the EXE in CI, in the release lane and in the verifier;
- it names every program it starts by a full path from the kernel, and
  `agents/roomler-setup/src/spawn_gate.rs` fails CI on a bare name;
- `launch::start_clean`, the second line of `main`, gives the machine's folder variables their
  true values on every run and leaves the current directory, and an elevated run drops
  `ROOMLER*`, `WEBVIEW2_*`, `TAURI_*` and `SSL_CERT_*`, so the staging override a test fixture
  uses works limited and nowhere else;
- its WebView2 folder is made new at each start, following no link.

A declined prompt leaves the limited wizard as it was, with one line saying so;
any other failure shows its reason and the right-click way. Nothing else in the
wizard elevates itself: a fresh machine-wide install gets one prompt, for the
wizard's own step below.

**What the wizard runs is what it checked (#3246).** A digest comes from the same origin as the
URL, so it says the bytes came through intact and never who made them. The anchor is the publisher:
a valid Authenticode signature by `code_signature::EXPECTED_PUBLISHER`, compiled in.

| What arrived (Windows unless named) | Digest published | What happens |
|---|---|---|
| MSI or desktop companion, signed by the publisher | matches | installs |
| the same | none | installs, with a warning row: the signature decides |
| anything | mismatch | refused |
| unsigned, tampered, another publisher, or a root this machine does not trust | any | refused, whatever the digest says |
| an older release with no signature | any | refused, as the updater refuses it |
| tunnel zip, every file but plain text signed | matches, or none with a warning | extracts |
| tunnel zip, any other file unsigned | any | refused, and nothing was extracted into place |
| Linux or macOS tunnel archive | none | refused: there is no other anchor, as for the daemon there |
| a `tag` or `filename` from the server that is not one plain name | any | refused before anything is written |

A check is only worth something if nothing can change the file before it runs, and on the
machine-wide roles the run crosses to the administrator. A process at the person's level can write
their `%TEMP%` and can end or inject into a limited wizard, so anything that wizard holds it can
drop. The check that counts therefore happens on the far side of the prompt, in the same EXE
(`agents/roomler-setup/src/package_step.rs`):

```mermaid
sequenceDiagram
    participant W as Limited wizard
    participant U as UAC prompt
    participant S as Elevated step, no window
    participant M as msiexec
    W->>W: download to %TEMP%, hold it, check digest and publisher
    Note over W: a refusal here needs no prompt
    W->>U: runas this EXE with a file, a folder name, the digest, a yes or no
    U->>S: names Roomler Setup and its publisher
    S->>S: new folder under %ProgramData%, SYSTEM and Administrators only, from its creation
    Note over S: refused if the name exists, whoever made it
    S->>S: copy in, hold it refusing writers, digest and publisher through that handle
    S->>M: full path, TEMP set to that folder, arguments it built itself
    M-->>S: exit code
    S-->>W: exit code, the one channel back
```

- **The step takes nothing on trust.** A limited process can start it with any arguments, so it
  parses exactly its own, reads the file as a claim, and builds `msiexec`'s command line itself: no
  property, no transform, nothing we did not sign. Pointed at a genuine older MSI it installs that
  after the person approves, which is no more than `runas msiexec` could do.
- **It writes and deletes only inside its new folder.** An elevated write or delete under the
  person's `%TEMP%` goes wherever a link planted there says, so the log no longer sits beside the
  staged MSI there. A failed install leaves its log at
  `%ProgramData%\roomler-setup-<hex>\<file>.log`, which the wizard names and only an administrator
  can open, and the MSI copy is deleted. Otherwise the folder is removed.
- **It opens no window and writes no state for the wizard.** Under another account's password it
  runs as that administrator, so its exit code comes back through the handle the shell returned.
  On the background-service role it also writes the machine enrollment, and says so on a channel
  of the wizard's (below).
- **An elevated wizard does the same in its own process.** It downloads into such a folder from the
  start, because `%TEMP%` comes from `HKCU\Environment`, and it never starts a copy of its own image:
  that file sits in Downloads, a limited process can rename another into its place, and an elevated
  `runas` raises no prompt.
- **A per-user install holds the file and checks it** with nothing to cross: `msiexec` runs at the
  level of anything that could change it.

**On the background-service role the step also writes the machine enrollment** (#3609). That
config is the one the service runs as SYSTEM, which it does only from files SYSTEM and
Administrators alone may change, so an administrator's process writes it: an elevated wizard in its
own process, and for a wizard started without elevation (a person signed in, an administrator's
credentials at the prompt) the step that ran the installer, which stays for it. Still one prompt,
and nothing on the checklist moves (`agents/roomler-setup/src/machine_write.rs`):

```mermaid
sequenceDiagram
    participant W as Limited wizard
    participant S as Elevated step
    participant N as Server
    W->>W: a channel of its own, made before the prompt
    W->>S: runas this EXE (the one prompt)
    S->>S: stage, check, msiexec
    S-->>W: msiexec's exit code, on the channel (0 or 3010, else it exits as before)
    W->>S: prepare
    S->>S: take and seal %ProgramData%\roomler, read the config to fold into, probe its path
    S-->>W: its machine id, whether there was one, warnings
    W->>N: enroll (this spends the token)
    N-->>W: the device's identity
    W->>S: write, with that identity and the Advanced options
    S->>S: fold, defaults, options, take the machine folder, save
    S-->>W: the device it wrote, warnings
```

| | What it does |
|---|---|
| the channel (`crates/roomler-setup-core/src/step_channel.rs:166`) | a named pipe the wizard makes before the prompt, named after the step's random stage folder: the first and only instance, local clients only, and SYSTEM and Administrators alone may open it. The wizard takes one connection, the step's: its process id must be the one the shell returned (`:188`). The step opens it with identification as its security quality of service (`:255`), so the wizard can tell who connected and never act as it |
| what crosses | the server's answer to the enroll (`Issued`, `crates/agent-core/src/enrollment.rs:257`: the server, the device and organization ids, the agent token, the machine id and name, ephemeral) and the five Advanced options, nothing else. The step builds the config with the one literal `enroll` uses (`Issued::into_config`), folds it into the machine config it read itself, and writes only the machine path: no path and no other key is on the wire (`machine_write.rs:661`, `:795`) |
| who writes | `ConfigWriter::new` (`machine_write.rs:334`): the step's channel when there is one; an elevated wizard in its own process; and a limited wizard never, which stops the install instead (nothing enrolled, the token unused) |
| a wizard that goes away | the step reads the end of the channel and exits without writing. The service is installed and waits for a machine enrollment ([the SystemContext checklist](operator-systemcontext-smoke.md), step 2a); Setup run again writes it |
| a step that does not finish | it ends itself after 20 minutes, never in the middle of the write (`machine_write.rs:595`) |
| the step's exit codes after the install | `0x5245_0001`-`0x5245_0004` (`agents/roomler-setup/src/package_step.rs:112`): the installer ran and the enrollment was not written, so Setup says to run it again with the same token |

**The enroll says how it was installed** (FR-102 P3, the install trace in
[growth-observability.md](growth-observability.md)): the device row records
`install {method, scope}`, shown on the device (`GET …/agent/{id}`) and counted
in the daily digest. The wizard says `wizard`; the served scripts say
`script-sh` / `script-ps1`; a hand-typed `roomlerd enroll` says `manual`. If you
script installs yourself, say what you are:

```bash
roomlerd enroll --server … --token … --name … --install-method deb --install-scope system
# or, equivalently, for a daemon of any version (an older one ignores the variables):
ROOMLER_INSTALL_METHOD=container ROOMLER_INSTALL_SCOPE=system roomlerd enroll …
```

`--install-method` ∈ `wizard` `script-sh` `script-ps1` `msi` `deb` `pkg` `manual`
`container` `other`; `--install-scope` ∈ `system` `per-user` `attended` `unknown`.
The flag beats the env var. A misspelled **flag** is refused at the prompt,
before the single-use token is spent; an unknown **env** value enrolls as
`other` / `unknown` with a warning, because the variables usually come from a
script that can be newer than the daemon it installs. ⚠️ The served scripts set
the **environment**, never the flag: a script installs whatever release is
current, and a daemon from before the flag existed would refuse an argument it
does not know. A `re-enroll` sends nothing and leaves the row's recorded install
alone.

### Pairing from a terminal

`roomlerd enroll --pair` (FR-129 A4; `install.sh --pair` and `install.ps1 -Pair`
run it for you once the package is placed) is the token step without the token:

```text
To pair this device, open   https://roomler.ai/pair
and type the code           BCDF-GHJK

(The code expires in 15 minutes. Waiting for the approval…)

Approved in the browser.
  Organization: Acme Corp  (slug: acme)
  Approved by:  Dana Smith  (username: dana)
Join «Acme Corp» (acme) as approved by «Dana Smith» (@dana)? [y/N] y
Enrollment successful. Device id: …
```

- The page's address never carries the code: you type it there, signed in (or
  after creating an account and an org on that page). The daemon polls, and on
  the approval enrolls **in the same process** through exactly the `--token`
  path — the delivered token never touches a command line, a log line, or any
  file but the enrolled config.
- **Check the two unique handles before you answer.** Anybody can give an org or
  an account any display name; the org's slug and the approver's username are
  unique — but only byte for byte. An approval into an org you don't recognise
  ends at this question: `n` (or nothing)
  enrolls nothing, the pairing stays delivered on the server, and its token
  expires unused in 10 minutes. Everything the server sent is shown with its
  control and invisible characters escaped (`\u{1b}`), and a slug the admin UI
  could not have made (`ACME`, `acme `, a Cyrillic `а`) or a username with
  spaces or non-ASCII letters carries a `WARNING:` line — that is what an
  org dressed up as yours looks like.
- The question is asked on the **terminal** (`/dev/tty`; the console on
  Windows), never on stdin — under `curl … | sh` stdin is the script itself.
  With no terminal at all (a scheduler, `ssh host 'curl … | sh -s -- --pair'`
  without `-t`) the only way to enroll is **`--pair-org <slug>`**: the device
  enrolls only if the approval names exactly that org — **byte for byte**, so
  `ACME` is not `acme`. On a terminal the flag replaces the question; a
  mismatch refuses either way. On Windows the question goes to the console
  `roomlerd.exe` is attached to, so where nobody can see that console (a
  scheduled task, a tool that hosts programs on a hidden console) pass
  `--pair-org` too.
- A poll that fails (a network blip, a server restarting) is retried at a
  longer interval until the code expires; nothing needs restarting.
- `--pair` and `--token` refuse each other; `--pair` refuses `--ephemeral` (a
  pairing mints a standard token, never an ephemeral key). An older server, or
  one with `[pairing] enabled = false`, answers "this server does not support
  pairing; use --token", and the command exits 1.
- The served scripts: `install.sh --role daemon --pair [--pair-org SLUG]`
  (per-user, `--system`, and on macOS the per-user half) and
  `install.ps1 -Role … -Pair [-PairOrg SLUG]`. The tunnel role still takes
  `--token` (the `roomler` CLI has no `--pair` yet). The macOS root half is a
  second enrollment, paired afterwards as root — the install prints the two
  commands (the macOS section below). One approval for both halves is the
  wizard's (FR-129 B2); the terminal keeps two runs, because one would hand a
  credential across the `sudo` boundary with no Retry.

### "The host must be re-enrolled" — when to believe it

Re-enrolling is **destructive**: removal is final, and a re-enrolled device
never gets its old overlay address back. So the log lines that prescribe it
have to be true whenever they appear. Since FR-66 they are: `roomlerd` reads its
`config.toml` two ways, and which one a caller uses states whether a missing
file is a *normal* answer for that caller.

| Reader | For | When the file is absent or unreadable |
|---|---|---|
| `config::load` (`crates/agent-core/src/config.rs:3789`) | the config the process **runs on** | promotes `config.toml.prev` if it parses, without the copy's run marks (#4157) — ERROR *"…from the previous good copy"*, and the host carries on; with no usable previous copy, ERROR *"…the host must be enrolled (again)"* or *"…the host must be re-enrolled"* (`:3879`, `:3887`), and the load fails. Each line is worded for what happened to the live file (below) |
| `config::read_if_present` (`crates/agent-core/src/config.rs:3918`) | a **probe** for a file that may legitimately not exist | `None`, and at most a `debug!` |
| `config::load_without_restore` (`crates/agent-core/src/config.rs:6252`, #4379) | the config the macOS supervisor's **enrolled worker** runs on | the load fails as it is: no `config.toml.prev` is read and nothing is written, and that worker ends with exit 78 and its own line (below) |

A start restores a missing file too (#4157). An enrolled device's start whose `config.toml` is missing but whose `config.toml.prev`
loads and holds an enrollment takes the single-instance lock, then `load` restores the copy with the *"config missing — RESTORED"*
line and without its run marks, so the next start counts no crash (`agents/roomlerd/src/app/config_at_start.rs:52`,
`agents/roomlerd/src/app.rs:4116-4121`). With no copy, or one that does not load or holds no enrollment, it stops with
*"no config found"* before the lock, as before. An unenrolled one-row Mac's screen worker never restores at its start: it writes the
person a new file with no enrollment (`agents/roomlerd/src/app.rs:4266-4278`). Nor does the macOS supervisor's enrolled worker
(`run --supervised` without `--unenrolled`): it ends as before, with exit 78, because on a one-row Mac an earlier release converted, the person's `config.toml.prev` can still hold the enrollment that moved to root (#4184; a conversion now keeps its new file there).
Since #4379 that worker restores no copy when its `config.toml` is there and does not load either: it ends with exit 78 and its own
line, *"the config at … does not load (…), and this worker does not restore its last good copy"*, both files left as they are
(`config_at_start::load`, `agents/roomlerd/src/app/config_at_start.rs:121`). Every other start, the unenrolled screen worker's among
them, still restores a config that does not load, as below. And the root daemon replaces such a `.prev` itself (#4379, "What the
person's folder keeps", under [macOS](#macos)).
So removing `config.toml` alone does not make a device forget its enrollment: remove `config.toml.prev` too. A Windows SystemContext install
restores its missing machine config the same way (#4176), with one rule more: only from a copy that passes every check the config itself
would. That is the machine tree's check, and the rule that `%PROGRAMDATA%\roomler`, the machine folder and the copy were the machine's
as found (#3609, #3666, [below](#windows)), read through one function
(`crates/agent-core/src/machine_tree.rs:2022`). While only the copy is there, the repair leaves the tree as it found it unless the
copy, the machine folder and its keys were the machine's as found, inherited entries counted (`machine_tree.rs:1072`). The service host
asks that function after the machine config and the SYSTEM profile's own config, the order of the worker's ladder
(`agents/roomlerd/src/win_service/supervisor.rs:990`), so a SYSTEM-profile config that opens runs, and nothing is restored. For a copy
that passes, it starts the SYSTEM worker, whose start restores the file as above: written from the bytes the check judged, and put in
place only where no `config.toml` is. For a copy that fails a check, does not load or holds no enrollment, it keeps running the
signed-in person's own enrollment as that person, and says why once: *"config: the machine config is missing, and its copy is not
restored: …"*. The desktop's "Two configurations found" clean-up sets the copy aside with the config it retires.

```mermaid
flowchart TD
    Q["a caller needs config.toml"] --> A{"is 'no file' a normal answer<br/>for THIS caller?"}
    A -->|"yes — an optional-flag probe,<br/>a first enrollment"| P["read_if_present<br/>→ None · debug at most"]
    A -->|"no — the config the<br/>process runs on"| L["load"]
    L --> T{"live file loads?"}
    T -->|"yes"| OK["the config"]
    T -->|"no"| V{"config.toml.prev parses?"}
    V -->|"yes"| W{"was the live file there?<br/>(the read's own error)"}
    W -->|"no — NotFound"| RM["promoted to live, run marks cleared<br/>ERROR 'config missing — RESTORED'<br/>— no action needed"]
    W -->|"yes"| R["promoted to live, run marks cleared<br/>ERROR 'config unreadable — RECOVERED'<br/>— no action needed"]
    V -->|"no"| X{"was the live file there?<br/>(the read's own error)"}
    X -->|"no — NotFound"| EM["the load fails<br/>ERROR 'config missing … must be enrolled (again)'<br/>— believe it"]
    X -->|"yes"| E["the load fails<br/>ERROR 'config unreadable … must be re-enrolled'<br/>— believe it"]
```

The recovery's line says what happened to the live file (#4058). Both are ERROR: either way the
host now runs on an older config, and that must never look like a normal boot.

| The live file | ERROR line | Where |
|---|---|---|
| **is not there**: the read's own `NotFound` | *"config missing — RESTORED from the previous good copy; the live file was not there"* | `crates/agent-core/src/config.rs:3832` |
| **is there and does not load**: it may not be read (`PermissionDenied`), does not parse, or is all NUL | *"config unreadable — RECOVERED from the previous good copy; the live file was likely truncated by an unclean shutdown"* | `:3672` |

"Not there" is read off the read's own error (`not_found`, `:3919`), never off an `exists()`
that could race the read, and a parse error is never read as missing. Before #4058 a live file
that a person or a test had removed took the second line, which named a truncation that never
happened.

With no usable previous copy the load fails with the live file's own error, and its line tells
the same two cases apart (#4102). Both stay ERROR and keep their advice, because this is the
config the process runs on (FR-66). The missing line's words also fit a device that was never
enrolled. Both lines carry `path`, `error` (the live file's), `prev` and `prev_error` (why the
copy could not be used).

| The live file | ERROR line | Where |
|---|---|---|
| **is not there**: the read's own `NotFound` | *"config missing and no usable previous copy — the host must be enrolled (again)"* | `crates/agent-core/src/config.rs:3879` |
| **is there and does not load**: it may not be read, does not parse, or is all NUL | *"config unreadable and no usable previous copy — the host must be re-enrolled"* | `:3719` |

Before #4102 both took the second line, so a device with no config at all, such as one never
enrolled where `roomlerd org ls` ran, was told its config was unreadable.

Before FR-66, two callers that expect to find nothing went through `load` and
printed the destructive remedy about perfectly healthy hosts: the Windows
supervisor's `netd_enabled()` flag probe
(`agents/roomlerd/src/win_service/supervisor.rs:1415`), on **every service
start** of every user-context install; and enrollment itself, reusing an
existing `machine_id` — during the very operation that enrolls the machine.
The noise also buried the genuine case, which prints the identical line.

⚠️ **Pick the reader by the question, not by the mechanism.** A shared helper
that logs at the severity of its worst caller makes every caller inherit that
reading. Do not fix a false alarm by softening `load`'s ERROR: for the config a
process runs on, it is exactly as serious as it was. And never use
`read_if_present` for *that* config — silently getting `None` there is the
"running on an older config must never look like a normal boot" failure the
ERROR exists to prevent. FR-66's P2 audited all 37 `load` call sites on this
question; two moved to `read_if_present`.

### What a save keeps: the keys this build does not know (#2078)

`roomlerd` rewrites `config.toml` far more often than anyone edits it. It saves at every
start, clean stop and end of its own choosing (`mark_run_starting`, `mark_clean_shutdown`,
`crates/agent-core/src/config.rs:2741`, `:2763`), at the clean-run promotion
(`record_clean_run_at`, `:2750`), at every `ConfigSet`, and at enrollment. The daemon, the
desktop app and the setup wizard all write it through `config::save` (`:4930`). Each save
serialises the `AgentConfig` struct, and before #2078 that erased every key the running build
does not model:

- **A key set ahead of the update that knows it** was gone by the old daemon's stop, so the
  new daemon started on the default and nothing said so. Measured twice: `mutter_input`,
  written while 0.4.131 ran on the FR-93 lab, and `hive_worker` under 0.4.177 on a vmtest
  cell (#2972).
- **A rollback** erased every key newer than the version it rolled back to, and the next
  upgrade did not bring them back.

Now `save` writes the struct **plus** every key of the file it replaces that this build
ignores (`serialise_for`, `:4363`):

| In the file being replaced | After the save |
|---|---|
| a key this build does not know, top level or a whole table | kept where it was |
| a key it does not know inside a table it knows (`[forward_acl]`) | kept inside that table |
| a key it does not know inside an `[[orgs]]` or `[[tunnel_routes]]` entry | kept on that entry wherever the save moved it, found by the org's `tenant_id` or the route's `id` — this build's own key for that array, never one read off the entry; **dropped, with a WARN naming it,** once that entry is gone, or when it has no identity (a route with an empty `id`) |
| a key this build knows and the save cleared | stays cleared: only ignored keys are copied |
| nothing it does not know | written exactly as before, byte for byte |
| comments | lost, as before; keeping them needs an in-place editor |

```mermaid
flowchart TD
    S["save(cfg)"] --> P["plain = cfg serialised"]
    P --> R{"the base parses as a config?<br/>(the file being replaced, or on a<br/>recovery the .prev copy that loaded)"}
    R -->|"no file"| W["write plain"]
    R -->|"there, and no"| WP["write plain<br/>WARN: it does not parse"]
    R -->|"yes"| U{"keys this build<br/>ignores in it?"}
    U -->|"none"| W
    U -->|"some"| M["copy each into plain's table,<br/>where it was"]
    M --> C{"reads back, and serialises<br/>to exactly plain?"}
    C -->|"yes"| WM["write the merged text"]
    C -->|"no"| WW["write plain<br/>WARN, the keys named"]
```

"Unknown" means exactly what this build's deserializer skipped: `serde_ignored` names the
keys (`unknown_keys`, `:4169`). A key this build knows is written as this build read it: a
value a newer build wrote that this one cannot represent — `peer_auth = "enforce"`, read as
`audit` (`:2918`) — is rewritten to that reading, for instance after a rollback. Only the keys
the deserializer skipped are kept as written.

⚠️ **An array entry is found by its identity, never by its position** (`same_entry`,
`:4237`): an org by its `tenant_id`, a route by its `id` — this build's own key for that
array (`entry_identity`, `:4221`), never one read off the entry on disk. A newer build's
entry can carry a key that looks like an identity (an `id` on an org) which no entry this
build writes has: keyed on it, the entry is found nowhere, and every key on it is lost, in
exactly the array the merge exists for. Positions move: removing an org shifts the ones
after it, and promoting an org puts the demoted primary at the promoted org's index, under
the promoted org's label, with the array's length unchanged (`promote_org_to_primary`).
Matched by position, or by label, a key would land on another org, which is worse than
losing it. A route's `id` may be empty, and an empty id is no identity: a key on such a
route is dropped, never copied onto another, even with one such route. An array with no identity
(`[[forward_acl.allowlist]]`) drops the keys inside its entries at every save, with the
WARN; a test holds every array of tables this build writes to naming its identity, or its
lack of one.

⚠️ **A key at the top level stays at the top level when the primary identity changes.**
`promote_org_to_primary` and `enroll --replace` swap the identity the file's scalar keys
describe, and a key this build does not know beside them stays beside them. A newer build
may scope such a key to the org and would have moved it with the demoted one; this build
keeps it with the new primary, as `preserve_operator_config` keeps every operator setting
with the file.

Two guards keep the worst case at the old behaviour. The merged text must read back and
serialise to exactly what the struct alone would have written (`:4315`), so the merge can only
add what this build ignores and never change a key it knows. And any failure writes the struct
alone, with a WARN that names the keys it could not keep.

`load` names them once per process and file (`note_unknown_keys`, `:4509`), with WARN *"config
keys this build does not know: ignored here, and kept in the file through every save"* and the
key paths. After a rollback, "my setting did nothing" has its answer in the log.

`load`'s recovery keeps them too. It reinstates the `config.toml.prev` copy it loaded over a
live file that does not parse, and names the copy as the base (`save_with_base`): the keys to
keep are the copy's, and the live file holds nothing a merge can read. Every other save reads
the file it replaces, and if that does not read as a config, its last good copy (#3087), so
the wizard's enrollment and `adopt-enrollment`, which recover through `read_merge_base`, keep
them as well. When neither reads it says so — WARN *"the config being replaced does not read
as a config, and neither does its last good copy: keys this build does not know in them, if
any, are NOT kept through this save"*, a fixed string, never the parser's.

⚠️ **Key paths only, never values.** The file holds the agent token and the overlay keys. A
TOML parse error quotes the line it stopped at, and its message can quote a value, so the merge
reports fixed strings and never passes a parser message on.

⚠️ **No error about this file carries anything from it** (#3086). A typo on `agent_token`'s line
used to print the token into the daemon's log, which uploads to the server, onto the wizard's
page and into the terminal. The parser's error now ends where it happens (`parse_failure` in
`crates/agent-core/src/config.rs`, and its copy in `agents/roomler-cli/src/config.rs`): what
leaves is *"TOML parse error at line 3, column 81"* with no source behind it, so no `{:#}` or
`{:?}` further up can reach the parser's words. The one message kept is `missing field
\`name\``, the schema's word for a key it wanted. A key name read off the file is never kept,
because a broken line can turn a value into one. The person has the file and the line.

⚠️ **A key a build retires now stays in the file** and is logged as unknown at every start,
where the next save used to scrub it. Every key retired so far was a knob or a kill switch. A
retired key that held a secret would need an explicit scrub; no code relies on a save to
remove one today.

## Windows

**Recommended: the `roomler-setup` wizard**, downloadable from the admin UI or
`https://roomler.ai/api/setup/windows`. Since `setup-v0.4.197` (FR-129 C2), that
link serves the **signed EXE itself**,
`roomler-setup-<v>-x86_64-pc-windows-msvc.exe`, whose bytes equal the release's
`.exe.sha256` and carry a GPG `.asc` like every other asset;
`https://roomler.ai/api/setup/windows?format=zip` serves the same EXE in a zip,
for a proxy that refuses an EXE download. A release without the EXE asset keeps
serving its zip. One wizard, four roles:

| Wizard role | What it installs | Runs as |
|---|---|---|
| **Daemon — system** | perMachine MSI + SystemContext enabled | SCM service `Roomler` (LocalSystem) — controls lock screen, UAC, pre-logon |
| **Daemon — per user** | perUser MSI | the account's own Scheduled Task, `Roomler-<SID>` ([one per account](#two-accounts-on-one-machine-a-task-each-3801)), at logon (limited), with no window: [what the task runs](#what-the-per-user-scheduled-task-runs-3292) |
| **Daemon — machine (attended)** | perMachine MSI | SCM service, no SystemContext. Its worker runs only as the person signed in at the **console**: an RDP session never gets one, and while nobody is signed in there the service runs with no worker and the device shows offline (`agents/roomlerd/src/win_service/supervisor.rs:826` spawns in the console session, `:2165` idles without a user token). A server reached only over RDP wants **Daemon — system** |
| **Tunnel client** | CLI archive + PATH entry | on demand |

Details worth knowing:

- **Two MSI flavours** exist (`peruser`, `permachine`) — the wizard maps roles
  onto them and flips SystemContext separately (`roomlerd enable-system-context`).
- **What Apps & Features lists** (FR-133 P1): the per-user MSI as **Roomler**
  and the per-machine one as **Roomler (per-Machine)**; the Start-menu entry of
  the per-user MSI is **Roomler** too, and a signed MSI's UAC prompt reads
  *Roomler installer*.
  <!-- RETIRED-NAME-ANCHOR: the names a machine installed before FR-133 P1 still
       lists until its next update replaces the entry; they go once no machine
       can still carry one. -->
  A machine installed before P1 lists **Roomler Agent** / **Roomler Agent (per-Machine)**
  until its next update. The name is display only: Windows Installer matches an
  upgrade by the MSI's UpgradeCode, and so does `roomlerd`'s `install_detect`
  (`agents/roomlerd/src/install_detect/mod.rs:324`), so an update leaves one
  entry, under the new name. `install.ps1 -Uninstall` matches both names,
  exactly (`scripts/install.ps1:109`). An IT detection rule (Intune, Configuration
  Manager) written against a name has to follow it; one written against the
  UpgradeCode never moves (`agents/roomlerd/src/install_detect/upgrade_codes.rs:14`,
  `:17`).
- **Running the perMachine MSI by hand** (`msiexec /i roomlerd-<v>-perMachine-….msi /qn`):
  `ENABLE_SYSTEM_CONTEXT=1` turns SystemContext on, `=0` turns it off, and
  **leaving it out keeps the mode the machine was last switched to** (#1727).
  The installer runs `roomlerd keep-system-context`, which follows the product's
  own record of the last `enable-system-context` / `disable-system-context`
  (`%PROGRAMDATA%\roomler\last-system-context-attempt.json`). A major upgrade
  re-creates the service, so the switch itself does not survive one; since
  #3115 a reinstall of the same version keeps the service, switch included
  ([below](#what-an-msi-run-does-to-the-roomler-service)). From 0.4.200 an
  upgrade carries every other entry of the service's `Environment` across
  ([#3375](#what-the-services-environment-keeps-3375)).
  ⚠️ Before #1727, leaving it out switched SystemContext **off**: the service
  kept running, the worker could no longer find its enrollment and exited in a
  loop, and the device went offline. To rescue a host in that state, run
  `roomlerd enable-system-context` from an elevated shell. Start `msiexec` with
  `Start-Process -Wait -PassThru` so the exit code you read is the installer's.
- **What the background service runs before the machine has an enrollment**
  (#3387). Its worker runs as SYSTEM and runs the machine's own enrollment only:
  the one Setup or `roomlerd enroll --machine-global` writes to
  `%PROGRAMDATA%\roomler\roomler\config.toml`, or the SYSTEM profile's own.
  Until the machine has one that SYSTEM can read (an MSI-only install, a switch
  from the attended role, the seconds before Setup writes it), the service runs
  the signed-in person's own enrollment, if they have one, **as that person**,
  with their standard rights, the way the attended role does. The device is
  then reachable while someone is signed in, but not at the lock or sign-in
  screen. `roomler status` says so (`machine     no machine enrollment yet`),
  and so does the viewer's Ctrl+Alt+Del button. The service starts the SYSTEM
  worker within a second of the machine enrollment appearing, with no restart,
  and on a fresh install Setup's Done confirms that the service runs the
  enrollment it wrote. A person's own config is never copied to the machine
  location: step 2 of [the SystemContext checklist](operator-systemcontext-smoke.md)
  gives a machine its own. A machine config that went missing counts as there
  when its `config.toml.prev` passes every check the config itself would and
  holds an enrollment (#4176), after the SYSTEM profile's own config, which
  runs first when it opens: the service starts the SYSTEM worker, whose
  start restores the file
  ([above](#the-host-must-be-re-enrolled--when-to-believe-it); step 2d of the
  checklist).
- **The machine enrollment runs only from files that SYSTEM and Administrators
  alone may change** (#3609, `crates/agent-core/src/machine_tree.rs`). They are
  `%PROGRAMDATA%\roomler`, the machine folder, `config.toml` and its `.prev`,
  the device keys in `peer-auth\`, and the attempt record. Before every check
  (the service's start, the worker's start, every save of the machine config,
  and `keep-system-context`) the daemon repairs what drifted, in-process:
  - an entry of `%PROGRAMDATA%\roomler`'s own that lets another account change
    anything is cut to read and execute (Explorer adds one, full control, for
    the account that confirms its folder-access prompt), except in a tree the
    as-found rule leaves as found (below). What it inherits from `%PROGRAMDATA%`
    stays, so an attended host's daemon still stages received files below it.
    Outside a save, the repair changes `%PROGRAMDATA%\roomler` only once the
    machine folder holds a machine config, or the copy of a missing one, that
    was the machine's as found. With neither, it changes nothing but the
    attempt record until an elevated save of the machine config, and when that
    leaves such an entry, or an administrator's own account as the owner (the
    last item), the service log says so once (#4485);
  - the machine folder, once it holds a machine config that was the
    machine's as found (below), becomes Administrators', with SYSTEM and
    Administrators alone; the config gets the same, `.prev` and the keys only
    when that entry was closed as found too, and the attempt record the same
    with read for Users (Setup reads it as the person who started it, to say
    which stage of a failed install failed), not inheriting, so an entry added
    to a folder above later does not reach them;
  - an entry owned by an administrator's own account is given to the
    Administrators group, the computer's own account database deciding (an
    account of this computer directly or through a group, a domain account
    only when the group names it directly). One owned by any other account is
    left as it is.

  **The as-found rule** (#3666). A seal makes the check pass on whatever an
  entry holds, so the repair reads the tree before it seals anything. A
  machine config is the machine's as found only when `%PROGRAMDATA%\roomler`
  gave no account other than an administrator a right through which the
  machine folder in it can be replaced (to delete what `%PROGRAMDATA%\roomler`
  holds, to delete it, or to change its permissions or owner; the right to add
  files and folders that `%PROGRAMDATA%` hands Users does not count), and the
  machine folder and the config gave none a right to add to or
  change them, their owners included. Generic rights count as what they map
  to, a deny never offsets an allow, and an entry kind the check does not read
  counts against it. An administrator here is SYSTEM, the Administrators
  group, TrustedInstaller, or an account the computer's own account database
  names, as above. Outside a save, while the machine folder holds a config, or
  with none the copy a start would restore it from (#4176), the repair leaves
  the tree as it found it, a replace right on `%PROGRAMDATA%\roomler` included,
  unless that file, the folder and its keys were the machine's as found,
  inherited entries counted, and a `.prev` beside a config inherited no right for
  another account to change it (`machine_tree.rs:1072`). With neither file, it
  leaves the tree as it is (above, #4485). It repairs the attempt
  record in every case, and what was not closed stays refused at every start and
  tick, until an elevated save writes a closed tree. An elevated save whose config does not load takes the `.prev` beside it only where a start would, by the same rule: from one a start refuses it recovers nothing, and it says so in one line (#4453, `crates/agent-core/src/config.rs:4051`). Whatever the config's state, an elevated save (its merge base, its write, and the taking of the machine folder and its parent) keeps aside each file in the machine folder that a reader loads and that was not the machine's as found, by this rule, and deletes none. Each goes to a name no reader loads (`-1` to `-9` when that name is in use, so nothing is written over): a `.prev` to `config.toml.prev.set-aside` beside it, saying `machine tree: a config.toml.prev that a start would not take is set aside`; a key file in `peer-auth\` to `peer-auth.<name>.set-aside` in the machine folder, saying `machine tree: a key file that was not the machine's as found is kept aside`, after which the device makes a new key and each browser that knew the old one warns once; `peer-auth\` itself, when it is not a plain folder or its owner is not an administrator, to `peer-auth.set-aside`, whole, saying `machine tree: peer-auth that was not the machine's as found is kept aside whole`; and a config the save refused, or one a fresh save keeps nothing of, to `config.toml.set-aside`, saying `machine tree: the machine config that was not the machine's as found is kept aside` (`crates/agent-core/src/machine_tree.rs:4719`). On a tree that passes the check, nothing is kept aside. A `.prev` whose own owner or entries were open, and which cannot be moved, stays at its name, keeping the entries it was found with as its own. Anything else that cannot be moved stops the save with every owner and entry as found, naming the file and what to do (`machine tree: a file that was not the machine's as found is not moved; the save stops`), and Setup, its seal of `%PROGRAMDATA%\roomler` included, and `roomlerd enroll --machine-global` stop there before they spend the enrollment token. While the save reads the machine folder, no other account can change what it holds: the folder, `%PROGRAMDATA%\roomler` and `peer-auth\` are closed to every account but SYSTEM and Administrators, each on that entry alone, and each is then set by the save's own writes as they always set it, or written back as it was found. `%PROGRAMDATA%\roomler` or `peer-auth\`, when it must close and this process may not change its DACL, stops the save the same way, and so does any of the three when the write that closes it fails (`… could not be closed while the save judges what it holds (…). The save stops: run it again as SYSTEM or from an elevated prompt`). Where this process may not change the machine folder's owner and DACL, nothing is closed and nothing is kept aside. With `ROOMLERD_MACHINE_TREE_CHECK=0`, a `.prev` a start would not take is still set aside, and a key file, `peer-auth\` or a config that was not the machine's is said in one line ending `ROOMLERD_MACHINE_TREE_CHECK=0, so it is left where it is`, and left. A config that was not the
  machine's is never run, never folded into (below), and `roomlerd re-enroll` and `roomlerd
  org` refuse it with nothing sent (they load only the config file they judged, read through
  the same open file). Such a device stays without SYSTEM mode until the entry is removed and
  an elevated Setup or `roomlerd enroll --machine-global` writes a fresh config: an Explorer
  prompt confirmed by an account that is an administrator only through a domain group is the
  realistic way there.

  Then it checks the tree: each entry a plain folder or file, owned by SYSTEM
  or Administrators, and changeable by no other account (`.prev` where it is
  read: to recover a config that does not parse, its own owner and
  permissions; to restore a config that is not there, everything the config
  itself would pass, as found and as it is, #4176). A machine config that
  fails is not run: the device runs as in the item above, and the service log
  names the entry and the reason once. `keep-system-context` reads a record
  that fails as no record, so SystemContext off. The writers create each file
  they write and give it its owner and permissions before it takes its name,
  never writing into a file of that name that was there. Since FR-145 P3a a
  process running as SYSTEM, or elevated, makes the machine config, its
  `.prev`, the attempt record, the machine attention file and the companion's
  launch marker below the folder that holds each, held by handle at the end of
  a walk from `%PROGRAMDATA%` that never passes through a link
  (`crates/agent-core/src/machine_tree/held.rs:477`). When
  `%PROGRAMDATA%\roomler` or the machine folder is owned by an account that is
  not an administrator of this computer, each stops before it changes
  anything; a save fails with `…\config.toml is not written, and nothing on
  its way is changed: …`, naming the folder and its owner
  (`crates/agent-core/src/config.rs:5269`). The repair, the adoption and
  Setup's seal of `%PROGRAMDATA%\roomler` open what they change below the same
  kind of walk. The daemon's own key
  files in `peer-auth\` (a new enrollment's device key, a browser key the
  device has not seen before), and a `peer-auth\` it makes for them, are
  created sealed, the owner and permissions in the call that creates them
  (#3956), so the repair finds nothing to change on them. Each change the
  repair makes is a `machine tree: repaired` WARN line, which the default
  filter keeps; on an upgrade the first repair is made by one of the
  per-Machine MSI's own steps, which log into
  `service-logs\roomlerd-installer.log` beside the service's own log once
  their build has #3230
  ([where those steps log](#where-the-per-machine-msis-own-steps-log-3230-3640)).
  Read the logs with `roomler logs` (`--source installer` for that one) or
  an elevated shell rather than through Explorer's prompt.
  `ROOMLERD_MACHINE_TREE_REPAIR=0` in the service's `Environment` stops the
  repair, and `ROOMLERD_MACHINE_TREE_CHECK=0` makes the check log only. The
  fixes per log line are step 3 of
  [the SystemContext checklist](operator-systemcontext-smoke.md#3-confirm-the-acl-is-locked-down).

  The elevated writers of the machine config do two things more. Setup's
  machine write (always an administrator's: an elevated Setup's own, or the
  step that ran the installer for one started without elevation) and
  `roomlerd enroll --machine-global` take the machine folder and
  `%PROGRAMDATA%\roomler` for Administrators before they save
  (`crates/agent-core/src/config.rs:5647`): the repair takes over nothing
  another account owns, and a person's daemon may have made both to stage
  received files before the service ever ran. The folder's owner; for
  `%PROGRAMDATA%\roomler` its owner, and what it inherits derived again for
  that owner, so the entry `%PROGRAMDATA%` hands whoever made it names
  Administrators (`machine_tree.rs:1533`). Where the owner as found is not an
  administrator of this computer, the take also writes that folder's DACL: of
  its own entries only the allows for SYSTEM and Administrators stay, both with
  full control, so that account keeps no entry of its own there (FR-145 P3b-3,
  `crates/agent-core/src/machine_tree.rs:493`). A folder whose permissions keep
  Administrators out is taken too: the take opens it with the right to restore
  files and directories in effect on its own thread, for that one open, never
  through a link. Where a take's DACL write fails after its owner's, the take
  warns, but Setup stops before the enrollment token where that leaves `%PROGRAMDATA%\roomler`
  or the machine folder as the service's check at a start would refuse it, or Setup's look could
  not open it, and names the command that resets that folder's permissions. A link is
  refused, never taken over. What that person made below them stays theirs. Setup also seals
  `%PROGRAMDATA%\roomler` (rc.52), through one handle to it, the one on which
  it was judged a plain folder (#4488, `machine_tree.rs:1789`): no step after
  that check names it by path. Its new DACL is planned before anything is
  written; then Administrators are made its owner, and that DACL, protected,
  with full control for SYSTEM and Administrators, is written in one call. The
  folder and what it holds end as the seal by path left them. A folder that
  holds an entry of its own that is neither an allow nor a deny is not sealed:
  its permissions and everything in it stay as they were, and the wizard
  warns. And with
  `roomlerd adopt-enrollment` they carry an
  existing machine config over only when it is private to the computer's
  administrators once the repair has run (`machine_tree.rs:2202`), and was the
  machine's as found before it (#3666; Setup reads it before it seals
  `%PROGRAMDATA%\roomler`): one that is not is not carried over, and a fresh one
  is written in its place, keeping no `.prev` and no key this build does not know
  from the files it replaces.
- **The private network is on by default for the two machine roles** (FR-84 S2):
  the Advanced **overlay** box follows the role — checked for *Daemon — system* and
  *Daemon — machine*, unchecked for *Daemon — per user* (the WireGuard adapter
  needs a service install; a per-user host can still join through the userspace
  netstack) — until you touch it, after which your choice sticks across role
  changes. The served `install.ps1` / `install.sh` keep their own defaults.
- **The wizard ships with every agent release** (FR-84 S1): `agent-v<V>` also
  publishes `setup-v<V>` at the same commit, so `/api/setup/*` serves a wizard as
  new as the daemon it installs.
- **The wizard can anchor the device for SYSTEM exec** (FR-104, from 0.4.135) when
  its token was minted with *Also let administrators run commands as SYSTEM on this
  device* (the admin UI's enrollment dialog, Windows, a machine-wide scope). The
  Token step says it will; after enrolling, the wizard asks for a **second
  administrator prompt** and runs `roomlerd anchor create` with the same token. A
  declined prompt leaves the install complete and unanchored, and the Done page
  carries the command to anchor later. Details: [`fleet-rpc.md`](./fleet-rpc.md)
  § Anchoring a device.
- Daemon installs also place **`roomler-desktop`** (tray companion: status,
  tunnels pane, consent prompts) and **`roomler.exe`** — a small shim that
  re-execs `roomlerd cli`, so CLI and daemon can never version-skew.
  On a machine-wide install a limited wizard cannot write under `%ProgramFiles%`, so
  it leaves `roomler-desktop` to the service, waits up to a minute for it
  (`service_places_companion`, `wait_for_file`) and reports what is there, as Done
  and the install trace do on every path (#3174). If the EXE is still absent the
  checklist says so: the service adds it at its next start, or within 4 hours.
- Terminal alternative: `irm https://roomler.ai/api/setup/install.ps1 | iex`
  runs the script with its defaults (`-Role daemon-system` from an elevated
  shell, nothing enrolled — it asks for nothing). To pass parameters, which
  mirror the sh script's, download it first or use
  `& ([scriptblock]::Create((irm https://roomler.ai/api/setup/install.ps1))) -Role daemon-system -Pair`:
  `-Pair [-PairOrg <slug>]` pairs in the browser instead of taking `-Token`
  ([above](#pairing-from-a-terminal)).
- Binaries are Authenticode-signed; the MSI's payload EXEs are signed before
  packaging.
- On a perMachine install the SCM host writes the Defender rule
  `Roomler UDP-In (roomlerd)` **before** it spawns the worker, so an attended
  install never sees the "Allow access?" prompt — and removes, once, the
  `Roomler Daemon` Block rules an earlier install's prompt left behind (only
  rules whose id carries the prompt's own signature; a Block an administrator
  placed deliberately is left alone — #1698,
  [`overlay-wfp.md`](./overlay-wfp.md)). The perUser flavour cannot elevate
  and is unchanged.

### What the per-user Scheduled Task runs (#3292)

```mermaid
flowchart LR
    TS["Task Scheduler<br/>logon · OS start · after a registration"] --> W["roomlerdw.exe<br/>windows subsystem, no console<br/>kill-on-close job"]
    W -->|"CREATE_NO_WINDOW<br/>stdio NUL"| D["roomlerd.exe run --supervisor task"]
    D -->|"stderr: same file<br/>(capped per day)"| L[("roomlerd.log.YYYY-MM-DD")]
    D -->|"tracing"| L
    D -->|"spawns, outside the job"| M["msiexec, watcher,<br/>companion, session shells"]
```

`roomlerd.exe` is a console program and stays one: `enroll`, `service` and the
diagnostics answer on the terminal they were run from. Task Scheduler gives a console
program started with an interactive token a new console, so until #3292 a per-user
daemon kept a terminal of raw logs on the person's desktop, and closing it stopped the
device. Now the task runs `roomlerdw.exe` (`agents/roomlerdw/src/main.rs`), which has no
console, passes its arguments on, and leaves with the daemon's exit code. Since FR-150 P2 it
also starts a daemon that crashed again (below).

| What | Behaviour | Why |
|---|---|---|
| The task's `Running`, `IgnoreNew`, `LastTaskResult` | Unchanged: the launcher stays while it runs the daemon, across a restart after a crash too, and leaves with the code of the daemon's last end | Task Scheduler watches the process it started |
| `schtasks /End` | Ends the launcher, whose kill-on-close job takes the daemon. Nothing restarts it: the launcher has gone | Measured without the job: `/End` says success, the task reads `Ready`, the daemon runs on |
| What the daemon spawns | Outside that job (`SILENT_BREAKAWAY_OK`, `BREAKAWAY_OK`) | `msiexec` and its watcher have to outlive the daemon on an update |
| Sign-out | The launcher is shut down last (`SetProcessShutdownParameters`), and starts nothing into the ending session | Otherwise it could take the daemon down through the job before its `WM_ENDSESSION` |
| stderr | The rolling log, the same dated file tracing writes; `NUL` past 256 MiB in a day | A panic, a stack overflow and FFmpeg print only there; the launcher must not create the log folder (`appdirs::use_old_segment`) |
| stdout | `NUL` | Tracing only, and the rolling log has the same events |
| The MSI's custom actions, the Start menu entry | Run through the launcher too | Each opened a terminal in the foreground |
| The default terminal | No window with Windows Terminal or `conhost` | `CREATE_NO_WINDOW` makes no console to show. Measured a start and a repair with the default set to `conhost` |
| A running daemon, at an upgrade or an uninstall | The MSI stops it. An uninstall: `StopDaemon`, a plain `service stop`, before `UnregisterAutostart`. An upgrade: `StopOldDaemon`, `service stop --for-upgrade`, from the new product after `InstallFiles`, so it also reaches a daemon from a release without these actions | Restart Manager does not: the daemon declines its `ENDSESSION_CLOSEAPP` on purpose ([`ephemeral-nodes.md`](./ephemeral-nodes.md)), and the log still says "Successfully shut down all applications", with no event 10002. Measured from 0.4.196 to 0.4.197 by hand: the old daemon ran on until the next sign-in, and an uninstall left it running with its files gone, both with exit 0 |

**A self-update whose install succeeds brings the device back by itself.** The daemon has
exited for the installer, and registering the task is all the MSI's custom action does. So
`service install`, when a config exists, adds one-shot `<TimeTrigger>`s one, three and ten
minutes on (`start_soon_triggers`, `agents/roomlerd/src/service.rs`). With `IgnoreNew`
the later ones do nothing once the daemon is up, and `StartWhenAvailable` keeps them
through a sleep. A fresh MSI has no config and starts nothing. A `service stop` inside
those ten minutes can therefore be undone once, and a device removed inside them gets
one more start, which hears the server's goodbye and leaves again with exit 7, as the
next sign-in's start would (measured, a start with the row already gone). An install that
fails is the section [below](#when-a-per-user-upgrade-fails).

**The task stays its account's to replace, whichever token registered it (FR-150, #3507).**
A self-update registers the task again from the daemon's own token, at medium. Before
FR-150 a task registered from an elevated token (the MSI or the wizard run as
administrator, `install.ps1 -AllowElevated`, `service install` in an elevated prompt) was
owned by Administrators and only readable by its account. So every later update's
registration was refused (`Access is denied`). `RegisterAutostart` ignores a failure, so
the old task kept its long-past one-shots, and the device stayed offline until the next
sign-in, with `last-install.json` at `SucceededVerified`. Now each definition names a
security descriptor of the account's own in `<RegistrationInfo>` (`task_descriptor`,
`agents/roomlerd/src/service.rs`):

```text
O:<the account's SID>D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;<the account's SID>)
```

That is the owner and the access a registration at medium already gives the account.
From a medium token the scheduler refuses a higher run level and any other principal, so
full access to its own task gives the account nothing more. Task Scheduler applies a
descriptor when it creates a task, and only then: a `/Create /F` over a task that is there
keeps that task's descriptor, whoever asks. So a task an elevated registration left before
FR-150 needs one more step, read on a lab guest before it was built (#4128):

```mermaid
flowchart TD
    I["service install<br/>the MSI's RegisterAutostart, the wizard, by hand"] --> C{"/Create /F of<br/>the account's task"}
    C -->|accepted| Q{"may the account replace it,<br/>from a medium token?"}
    Q -->|yes| OK["done: its updates replace it"]
    Q -->|"no: only an elevated run gets here"| R["delete it and register it again:<br/>the descriptor applies,<br/>a running daemon runs on"]
    C -->|"refused, the task is there"| S["register Roomler start-SID:<br/>service start at 1, 3 and 10 min,<br/>gone within the hour"]
    S --> F["the step fails, and its record<br/>in the person's log names the repair"]
```

| The task | What `service install` does | Where |
|---|---|---|
| New, from any token | Registered with the descriptor: the account owns it | `user_task::register` |
| Left by an elevated registration before FR-150, and `service install` runs elevated | The replace succeeds and keeps the old descriptor, so the task is deleted and registered again. The daemon running under it runs on, and a one-shot of the new task finds the instance lock held. The account's legacy `Roomler` is deleted too | `user_task::repair` |
| The same, at medium: a self-update | Refused. On an enrolled device it registers `Roomler start-<SID>`, a task of the account's own whose one-shots one, three and ten minutes on run the launcher with `service start`. That is a `/Run` of the account's task, which a medium process may still do, and the task's `IgnoreNew` drops the later starts. It deletes itself an hour after the registration (`DeleteExpiredTaskAfter`), and a registration that succeeds deletes it sooner | `user_task::refused`, `render_start_task_xml` |

**The repair is one elevated `roomlerd service install`**, or the installer run as
administrator, as the account whose task it is. Until then the daemon says so: at its
start, one WARN in the person's log names the task and the repair, and `roomlerd service
status` prints the same note under its first line. Nothing is sent to the server. Both
read the descriptor of the task's file under `%SystemRoot%\System32\Tasks` with a medium
copy of the process's own token (`win_token::medium_may_write_and_delete`). At medium the
scheduler's copy in the registry is not readable, and the file's is. `ROOMLERD_TASK_SD=0` in
the environment of `service install` registers the task as before FR-150: no descriptor, no
repair and no start task.

**Each per-user step writes its record.** Windows Installer throws a custom action's
output away, so a refused registration used to leave only the MSI log's `returned actual
error code 1`. Every custom action of the per-user MSI now writes the same start and end
lines as a per-Machine step (#3230), in the person's dated log: `service install`,
`uninstall`, `start`, `stop` with and without `--for-upgrade`, and `cleanup-legacy-install
--target-flavour perUser` (`is_per_user_step`, `agents/roomlerd/src/app.rs`). The same verb
run by hand writes them too, and so does each start `Roomler start-<SID>` runs.
On an update, `StopOldDaemon` usually has nothing to stop: the updater's daemon has already
left, and the old product's `UnregisterAutostart` has deleted the task. With no daemon of
this config holding its stop event and no task of the account's own to end, `stop
--for-upgrade` exits 0 and says so, where it used to fail for want of a task and so write a
failed step into every healthy update (`nothing_to_stop`,
`agents/roomlerd/src/service/user_task.rs:190`, #4128's C10). A task still there, or a
daemon still holding its event, is stopped as before.

**After every update the daemon runs, or the record says why not (FR-150 P1b).** The
post-install watcher has always settled a per-Machine service after every verdict
(`settle_service`, `agents/roomlerd/src/post_install.rs:1641`). Its per-user arm started the
task only after a failed install, because an exit 0 means the new task's one-shots do it, and
#3507 was an exit 0 that had registered nothing. So the per-user arm is now a ladder
(`relaunch_user_daemon`, `post_install.rs:1232`, run by `settle_user_daemon`, `:1385`). "Up"
is the daemon's stop event held for this config (`user_stop_event_held`,
`agents/roomlerd/src/win_service/stop_event.rs:514`), in the person's session, where the
watcher runs too:

```mermaid
flowchart TD
    V["the installer went through"] --> W{"up within 120 s?"}
    F["the installer failed or timed out"] --> W0{"up already?<br/>a rollback's start"}
    W -- yes --> R1["running, by the task"]
    W0 -- yes --> R1
    W -- no --> S["service start:<br/>a /Run of the account's task"]
    W0 -- no --> S
    S --> W2{"up within 30 s?"}
    W2 -- yes --> R2["running, started through the task"]
    W2 -- no --> I["the installed binary's service install,<br/>then service start"]
    I --> W3{"up within 30 s?"}
    W3 -- yes --> R3["running, after the task was registered again"]
    W3 -- no --> L["the installed launcher itself,<br/>with the task's own command line"]
    L --> W4{"up within 30 s?"}
    W4 -- yes --> R4["running, outside its task"]
    W4 -- no --> R5["not running"]
```

| `daemon` in `last-install.json` | What brought it back |
|---|---|
| `running: true`, `how: "by the task"` | the install's own one-shot, or a rollback's start; `rungs` is empty |
| `how: "started through the task"` | `service start`: the task is there, and its account may run it even where it may not replace it |
| `how: "after the task was registered again"` | the task was gone, and the installed binary's `service install` put it back |
| `how: "outside its task"` | neither start worked, so the watcher started the launcher itself (`run --supervisor task`); the next `service start` puts it back under its task |
| `running: false` | nothing: every rung was taken, and `rungs` says what each answered |

- **120 s** is past the first one-shot, which fires 60 s after `RegisterAutostart`, so no start
  of the watcher's races Restart Manager's late stop (#2711). A failed install starts at the
  first rung, as #3292's start did.
- **The rungs run the binary the install laid down** (`--origin-exe`; `UserDaemon::resolve`,
  `post_install.rs:1300`), never the watcher's own image. That is a copy in the staging
  folder, and a task registered from it would name a launcher in `%TEMP%`. The launcher is
  spawned with no handle of the watcher's (`:1364`).
- **The record says it in three places.** The field sits in `last-install.json`, in
  `NodeStatus.last_install` (`InstallDaemon`, `crates/localapi/src/lib.rs:655`, additive both
  ways), and in the next daemon's `last install:` line, a WARN when the watcher left no daemon
  running (`post_install.rs:2292`).
- **The first update onto P1b runs the old release's watcher**, so P1b protects the hops after
  it. P1a's `Roomler start-<SID>` protects that one.
- `ROOMLERD_WATCHER_RELAUNCH=0` in the daemon's environment, which the watcher inherits, keeps
  the old arm: a start only after a failure (`start_user_daemon_after_a_failure`,
  `post_install.rs:1106`; the switch, `:1153`).

**The first update onto the launcher looks a little different.** It runs the old
product's table and the old daemon's own console: one terminal can flash when the old
`UnregisterAutostart` runs, and nothing after that. From a launcher release onward nothing
is shown. Measured on both jumps.

**A machine whose AppLocker policy refuses the launcher keeps the console window.** The
launcher is a file of its own, so a rule that allows `roomlerd.exe` by path refuses it:
MSI exit 0, the task failing `0x800704EC` each minute, an 8004 event each time, the row
offline for good (measured on a policy that lets only `roomlerd.exe` start). No custom
action can tell, because the installer's token is `SANDBOX_INERT`, which AppLocker does not
check: the blocked launcher ran all of them. A task is the one start with the token the
real task gets. So `service install`, only where the compiled policy
`%SystemRoot%\System32\AppLocker\Exe.AppLocker` exists, starts the launcher with `--version`
through a throwaway task of the account's own, `Roomler launcher check-<SID>` (#3801), and reads its
`LastTaskResult` for at most ten seconds (the answer was there in 0.6 s). `0x800704EC`
means the real task names `roomlerd.exe`: a console window a person can close, on a device
that is online. Any other answer keeps the launcher, so a person who is not signed in at
that moment gets the launcher, and the block, until the next registration. Once the policy
allows the launcher, the next update takes the window away.

**`last-install.json` can stay at `InProgress` on a self-update.** Restart Manager can shut
the staged watcher down (event 10002) before it writes a verdict: read on both jumps, while
another launcher-to-launcher update read `SucceededVerified`. The device comes back either
way, and the next daemon settles the record at its clean-run threshold (#3302). A watcher
from a release with #4302 adds to the record that a console control event stopped it, and
which files of the install folder it held when it began
([update-outcome.md](update-outcome.md) §3).

**A resume from sleep needs no start.** The processes sleep with the machine and carry
on, with the same process ids: after a hibernate the row was back online 13 s after the
resume, and no terminal appeared. The task's second trigger is `Kernel-General` event 12,
an OS start, which does not fire on a resume. S3 and Modern Standby are unread: the test
guest offers only S4.

**The launcher starts a daemon that crashed again (FR-150 P2, #3295).** Task Scheduler does
not: `<RestartOnFailure>` restarted nothing after exit 1 or after `0xC000013A`, five minutes
on, with `Count` 10 and `PT1M` registered. It retries only a start that could not begin at
all: with a task naming a missing launcher it fired each minute, answering `0x80070002`. So
before P2 a per-user daemon that crashed stayed down until the next sign-in or `roomlerd
service start`. Now the launcher runs the daemon in a loop (`supervise`,
`agents/roomlerdw/src/ends.rs:149-180`) and reads each end from one table (`end_of`,
`ends.rs:65-79`), one more row of `Install`'s (`agents/roomlerd/src/service.rs:29-43`):

```mermaid
flowchart TD
    T["the task: roomlerdw.exe run --supervisor task"] --> S["start roomlerd.exe"]
    S -->|started| E{"the daemon's end"}
    S -->|"could not start"| B["wait: 2 s, doubling to 60 s"]
    E -->|"0 · 7 · 8 · 9 · 75 · 78,<br/>or the session is ending"| L["leave with the daemon's code"]
    E -->|"anything else: a crash"| B
    B --> S
```

| The daemon's end | The launcher | Why |
|---|---|---|
| 0 | leaves | a clean stop: `service stop`, the MSI's `StopOldDaemon`, an update's exit |
| 7 | leaves | the server removed the device, which stays down, as on Linux ([device-credentials.md](device-credentials.md)) |
| 8 | leaves | another daemon holds the instance lock |
| 9 | leaves | a requested restart, whose caller starts the task again |
| 78 | leaves | no enrollment yet: since P2 the task's `run` exits 78 for it, as the service host's worker does (#4028) |
| 75 | leaves | an install in flight at the daemon's start (below) |
| any code, while the session ends (`SM_SHUTTINGDOWN`) | leaves | a daemon is never started into a closing session |
| anything else: 1, a stall's 2, a panic's 101, an exception code | starts it again after the service supervisor's backoff, 2 s doubling to 60 s, from 2 s again after a run of 5 minutes | a crash. The watchdog's stall exit counts on that restart |
| a start that fails, e.g. an EDR holding the replaced file at logon | tries again with the same backoff | that only delays the start. Before P2 it left the device offline until the next sign-in, with `LastTaskResult` 127 its only trace |

- **Only the daemon's own run is supervised.** The launcher also runs `--version` for the
  AppLocker check, `service start` for the start task and the Start menu entry, and each of
  the MSI's custom actions. It supervises only the exact command `run --supervisor task`,
  compared by equality and never as a prefix (`is_the_daemons_run`, `ends.rs:98-101`), and
  waits once for every other, as before. A task from before 0.4.198 names `roomlerd.exe`
  itself, with no launcher, so nothing restarts its daemon until an update registers the
  task again.
- **A restart is still a crash.** The daemon counts a run that ended unhealthily at its
  next start, so three inside ten minutes on a version not yet promoted trip the rollback
  check. On Windows that raises `rollback_failed`, and the daemon stays up, with no
  download (#3289).
- **An install in flight.** A `run --supervisor task` that starts while an update of ours
  was attempted within ten minutes (the `update-attempt` marker) and Windows Installer runs
  an install (its mutex, `Global\_MSIExecute`) leaves with 75 before it takes the instance
  lock, so it holds no file the install replaces. The person's log says why: `an install of
  Roomler is running …` (`leave_if_an_install_runs`,
  `agents/roomlerd/src/daemon_error.rs:362-377`). Either sign alone starts the daemon as
  before. The new task's one-shots start it after the install, and the last, ten minutes
  after the registration, finds the marker stale whatever install still runs: the per-user
  MSI touches the marker in `StopOldDaemon`, before `RegisterAutostart` writes the task.
- **`schtasks /End` and sign-out stay final.** `/End` ends the launcher, and the job the
  daemon with it, so nothing is left to restart it. After an exit, the launcher reads
  `SM_SHUTTINGDOWN` and starts nothing into an ending session.
- **The kill switch.** `ROOMLERDW_SUPERVISE=0` in the person's environment, which the
  task's process inherits, makes the launcher wait once and leave with the daemon's code,
  as before P2.

**Known gaps of the launcher**, each small enough to name and not to build yet:

| Gap | What a person sees | Why it stands |
|---|---|---|
| A hand upgrade while the daemon is still starting | The stop event does not exist yet, so nothing stops it: the daemon runs on renamed files, and the one-shots exit 8, until the next sign-in | The window is the seconds before `run_cmd`'s last `select!`. `installer-smoke` waits 45 s for it |
| A disk that is full at the day's log roll | The file log stays silent until the next start | `tracing-appender` prints that failure on stderr, which is now a file on the same disk, and its thread dies of it |
| WDAC, or an EDR that quarantines the launcher | The AppLocker check answers nothing for them, so the launcher stays, and the row is offline | The check reads AppLocker's rules; a second kind of probe is not worth its code before one is seen in the field |
| The Start menu entry on a machine that refuses the launcher | "Blocked by group policy" | It names the launcher, and the MSI cannot tell at build time |

**Unread: Windows 10.** Every read above is on Windows 11. An older `ucrtbase.dll` may buffer a
redirected stderr, and then the last lines before a crash die with it.
`logging::tests::stderr_capture` on a Windows 10 guest settles it.

#### When a per-user upgrade fails

`RemoveExistingProducts` runs before any file of the new product, so by the time anything
can fail the old product's `UnregisterAutostart` has deleted the task, and past
`StopOldDaemon` the daemon has gone too. A rollback restores the old files. Nothing
restored the task until #3292, because the old table has no rollback action of its own.

| Failure, measured on signed candidates by a forced failing action | Before | Now |
|---|---|---|
| From a release before the launcher, after `StopOldDaemon` | Exit 1603, old files, **no task, no daemon, row offline** | Exit 1603, old files, the old task back, the old daemon started by `DaemonBackOnRollback` within a second, row online on the old version |
| The same, just before `InstallFinalize` | Exit 1603, old files, **a task naming a launcher the rollback removed** (`0x80070002` each minute), row offline | The same as above: `AutostartBackOnRollback` overwrites it |
| The same, before `InstallFiles` | Exit 1603, old files, **no task**. The old daemon was never stopped, so the row stays online until the next sign-in, when nothing starts it | Exit 1603, old files, the old task back. `DaemonBackOnRollback`'s start answers 8, because the old daemon still runs. Row online on the old version |
| From a release with the launcher, after `StopOldDaemon` | Exit 1603, old files, **no task, no daemon, row offline** | The same as the first row, on the launcher |
| From a release with the launcher, just before `InstallFinalize` | Exit 1603, old files, the restored task, whose one-shot starts the daemon a minute on | The same device, with the daemon back within a second |

`AutostartBackOnRollback` and `DaemonBackOnRollback` (`agents/roomlerd/wix/main.wxs`) run
the restored `roomlerd.exe`, the one file every release has, so the task is the one that
release writes, and each can flash a terminal, on a failed upgrade only. They sit ahead
of `RemoveExistingProducts` because a rollback plays the script backwards: the old files
are back when they run. `service install` comes back first, because `service start` needs
its task. An uninstall that fails gets the same pair (measured: exit 1603, "Removal failed", the
daemon back within a second, row online). `InstallExecute` sits between them and
`RemoveExistingProducts`, because that action refuses to run with anything spooled ahead of
it: `Error 2613`, exit 1603, on every upgrade, healthy ones included (measured on signed
candidates; ICE63 only warns). It flushes those two and nothing else, so the old product's
removal still comes before any new file. `installer-smoke` holds the order against the
built MSI, because WiX orders actions that share a parent by itself.

**An install that never reaches its script has no rollback.** `msiexec` exits 1618 while
another install holds the machine's mutex, so on a self-update the daemon has left and no
action ran. The watcher starts the task on a failed verdict (#3292), and since FR-150 P1b
climbs the rest of its ladder (above) when that does not bring the daemon back. It runs in
the watcher of the release being updated FROM, so the first update onto a release with that
start does not have it: that device stays down until the next sign-in.

**A standard user's rollback cannot restore the Installer's own registration.** The files
come back and the registration does not: the rollback's registry opens under
`HKU\<SID>\Software\Microsoft\Installer\Products` and
`HKLM\…\Installer\UserData\<SID>\Products` answer error 5, and the MSI log counts about 166
`Error in rollback skipped`. The failed product stays registered, with its cached package
deleted. The released tables do the same, so this is older than #3292.

| After, measured on signed candidates | The Installer's products (`ProductsEx`) | Apps & Features | What runs |
|---|---|---|---|
| A healthy upgrade | 1: the new version | 1: the new version | The new version |
| A failure past `InstallFiles` | 2: the failed version (installed, no package), the old one (advertised, no version) | 1: **the failed version, which is not what runs** | The old version |
| A failure before `InstallFiles` | 1: the old one (advertised, no version) | **None** | The old version |
| A failed uninstall | 1: the product (advertised, no version) | **None** | The same version |
| The next release over a failure past `InstallFiles`, by the updater | 3: the new version, the failed one, the old one | 2: the failed version, the new one | The new version |
| The next release over a failure before `InstallFiles`, by the updater | 2: the new version, the old one (advertised) | 1: the new version | The new version |
| A failure inside the old product's removal | 1: the new version | 1: the new version | The new version |
| A cached package deleted from `C:\Windows\Installer`, then the next release by the updater | 2: the new version, the old one (installed, no package) | 2: the old version, the new one | The new version |

**`IgnoreRemoveFailure` keeps such a device updating.** Without it the next release's
`RemoveExistingProducts` finds a product with no package and stops the install: Error 1714,
System Error 1612, exit 1603, on every release from then on. A cached package deleted from
`C:\Windows\Installer` does the same to a healthy machine, and on a self-update the device
also stays offline, because the daemon has left (measured to +6 min, on a watcher without the
start above). With it that 1612 is ignored, and a self-update lays the new files, the task
and the one-shots as usual (measured from the released 0.4.197's updater and from a release
with the attribute). A daemon still on its way out when the copy reaches `roomlerd.exe` makes
that exit 3010, with the file replaced in use and the row online on the new version in 15 s;
the watcher records 3010 as `InstallerFailed` (#3340). A failure inside the old product's
removal is ignored too: its table has already unregistered it and nothing is played back, so
the install carries on to exit 0 and one product. Without the attribute that failure was exit
1603, no Apps entry and no task.

What it does not do:

- **It does not remove the stale entry.** The entry stays through every later release. A
  person's Uninstall of it answers 1612 and changes nothing, because its package is gone.
  Uninstalling the current entry stops the daemon and removes the task, and the stale
  product keeps the files it shares with that release in the folder.
- **It does not help a hand upgrade with the daemon running.** The old product did not leave
  and `StopOldDaemon` comes after `InstallFiles`, so `roomlerd.exe` is in use: Error 1310,
  exit 1603, no change, row online on the old version. `roomlerd service stop` first, and it
  goes through.
- **It does not help the failed version again.** That answers 1612, so an updater retrying the
  same release gets that until a newer one publishes.
  The watcher's start after a failed verdict has the device back in seconds; on the first
  update onto a release with that start, the device stays down until the next sign-in.

The per-machine table has no such attribute, and none of this was read on it.

### Two accounts on one machine: a task each (#3801)

Each per-user install registers its autostart as a task of its account's own,
`Roomler-<SID>`, named for the SID of the account it runs as
(`agents/roomlerd/src/service/user_task.rs:71`): the form Windows' own per-user tasks
take. Until #3801 every account registered `\Roomler`, one name in the one task library a
machine has, so two accounts with a per-user install each could not both hold it. The second
account's registration was refused, so its device never started at sign-in. And the per-user
arm of `cleanup-legacy-install`, run for one account, deleted the task by name whichever
account's it was, which took that device offline (seen in the agent-v0.4.218 release lab).

```mermaid
flowchart TD
    P["a path of this account:<br/>service install · start · stop · status · uninstall"] --> O{"Roomler-&lt;its SID&gt;<br/>there?"}
    O -->|yes| A["acts on it"]
    O -->|no| L{"Roomler, or the name before the P3d rename,<br/>there, and its principal is this account?"}
    L -->|yes| B["acts on it:<br/>an install not updated yet"]
    L -->|"no, or the principal<br/>cannot be read"| N["leaves it alone:<br/>another account's, or nobody's to touch"]
```

One rule, in one file, decides which task a path acts on, and every path goes through it:

| Path | Who runs it | What it acts on |
|---|---|---|
| `service install` | the MSI's `RegisterAutostart`, the tray, by hand | registers `Roomler-<SID>` with the account's own descriptor; an elevated run registers again one its account cannot replace, and a refused replace leaves `Roomler start-<SID>` ([FR-150](#what-the-per-user-scheduled-task-runs-3292)); then deletes `Roomler`, or the name before the P3d rename, when its principal is this account, never before its own task is registered (`register`, `agents/roomlerd/src/service/user_task.rs:228`) |
| `service start`; the hard stop's `schtasks /End` | the wizard, the tray's and `roomler restart`'s restart, the updater's watcher after a failed install, the Start menu entry; `service stop` and the MSI's `StopDaemon` and `StopOldDaemon` | `Roomler-<SID>`, else a legacy task whose principal is this account (`own_autostart`, `agents/roomlerd/src/service/user_task.rs:170`). With neither, and no daemon holding its stop event, `StopOldDaemon` has nothing to stop and exits 0 (`nothing_to_stop`, `agents/roomlerd/src/service/user_task.rs:190`) |
| `service status` | the tray every 10 s, by hand | the same, read (`status`, `agents/roomlerd/src/service/user_task.rs:196`) |
| `service uninstall` | the MSI's `UnregisterAutostart`, by hand | `Roomler-<SID>`, its start task and its launcher check, and the legacy ones whose principal is this account (`unregister`, `agents/roomlerd/src/service/user_task.rs:353`) |
| the per-user arm of `cleanup-legacy-install` | an operator, by hand | the tasks of the account signed in to the step's session ([below](#what-the-per-user-arm-of-the-clean-up-removes-3801)), each ended and then deleted, and then that account's daemon still running ([#3885](#the-accounts-running-daemon-3885)) |

A legacy task is this account's only when its principal says so (`is_own`, `agents/roomlerd/src/service/user_task.rs:163`). The
principal is read from the task's definition (`schtasks /Query /XML`): a SID, or an account name
the system resolves to one. A definition this process may not read, one that does not parse,
and one that names a group are not its own, and nothing acts on them. A standard account sees
only its own tasks, so to it another account's task is simply not there.

**The launcher check is each account's own too**: `Roomler launcher check-<SID>`
(`launcher_check`, `agents/roomlerd/src/service/user_task.rs:76`), the throwaway task `service install` runs where an AppLocker
policy is in force ([above](#what-the-per-user-scheduled-task-runs-3292)). `service uninstall`
deletes the one under the shared name only when its principal is this account.

**An install from before #3801 moves on its own account's update.** The old product's
`UnregisterAutostart` deletes its `Roomler`, as every update has, and the new product's
`RegisterAutostart`, run as the same account, registers `Roomler-<SID>` with the one-shot
starts that bring the daemon back. Until that account updates, its `Roomler` keeps starting its
daemon, and no other account's code acts on it: not a registration, a start, a stop, an
uninstall or the clean-up. Nothing falls back to the shared name: without `/F`, `schtasks
/Create` asks on its input whether to replace a task, and with it, a registration could replace
another account's task that this account cannot see. A failed upgrade's rollback runs the old
release's `service install`, which puts `Roomler` back for the old release.

**Read a task by hand** with its account's SID, which `whoami /user` prints:
`schtasks /Query /TN Roomler-<SID> /FO LIST`. The default table gives a task's name a column of
40 characters, and an account's own name is about 55, so the table breaks it; the daemon reads
every query as CSV for the same reason. An administrator sees every account's task; a standard
account sees its own.

**A limit that stays:** another account on the machine can register a task under this
account's name first. This account's registration is then refused, as the second account's
always was under the shared name.

#### What the per-user arm of the clean-up removes (#3801)

`cleanup-legacy-install --target-flavour perMachine`, run by hand, removes the per-user
install of the account signed in to the step's session: the same account whose data trees it
removes ([where a step finds its folders](#where-a-step-on-the-service-account-finds-its-folders-3702)).
That account is read from the session (`account_cleaned`,
`agents/roomlerd/src/install_cleanup.rs:523`), and the choice is
`clean_up_choice` (`agents/roomlerd/src/service/user_task.rs:399`):

| Task it finds | What it does | Its report line |
|---|---|---|
| `Roomler-<SID>` of the account it cleans | ends it (`schtasks /End`), then removes it ([#3885](#the-accounts-running-daemon-3885)) | `Scheduled Task Roomler-<this account's SID>` |
| `Roomler`, or the name before the P3d rename, that runs as that account | ends it, then removes it | `Scheduled Task Roomler` |
| `Roomler-<SID>` of another account | leaves it | `Scheduled Task Roomler-<another account's SID> left in place: it runs as another account` |
| `Roomler`, or the name before the P3d rename, that runs as another account | leaves it | `Scheduled Task Roomler left in place: it runs as another account` |
| `Roomler`, or the name before the P3d rename, whose principal it cannot read | leaves it | `… left in place: this step cannot tell which account it runs as` |
| any of them, with nobody signed in to its session, an account it cannot tell, or a build without `system-context` | leaves them all | `… left in place: nobody is signed in to this step's session, so this step removes no account's task` |

No line names an account: an account's own task is shown with its SID left out. The arm's
task calls run `schtasks.exe` from System32, where it ran a bare `schtasks`.

#### The account's running daemon (#3885)

Deleting a task does not end the process it started, so until #3885 the arm left the account's
daemon running beside the per-Machine service's: two daemons on one machine, on one TUN name and
GUID, one LocalAPI pipe, and the host-wide exit, DNS and WFP state. The arm now ends each task
before it deletes it, and then stops what of the account's daemon still runs
(`clean_up_user_tasks`, `agents/roomlerd/src/install_cleanup.rs:550`). The machine's guard
(#4280) keeps a per-user daemon from STARTING beside a running service: it finds the guard held
and leaves with 8, which its launcher takes as a deliberate end. One that already runs holds no
guard, so the arm still stops it
([multi-org.md §2](multi-org.md#the-machines-guard-one-daemon-per-machine-enforced-4280)):

```mermaid
flowchart TD
    L["list the processes named roomlerd.exe or roomlerdw.exe,<br/>pick the account's daemon"] --> E["schtasks /End each task it removes:<br/>the launcher, and through its job the daemon"]
    E --> D["schtasks /Delete each:<br/>nothing starts the daemon again"]
    D --> S["stop each pick, or find it gone;<br/>list again and stop what still runs"]
    S --> F["remove the data trees"]
```

| Process listed as `roomlerd.exe` or `roomlerdw.exe` | What the arm does | Its report line |
|---|---|---|
| runs as the account it cleans, started from `roomlerd.exe` or `roomlerdw.exe` in that account's per-user install (`<profile>\AppData\Local\Programs\Roomler`, below the profile the data trees' plan names) | stops it: the task's end, or a terminate checked through the handle that ends it | `daemon pid N (roomlerd.exe) stopped` |
| the same, when Windows refuses to end it or it does not go within 5 s | leaves it, as an error | `daemon pid N (roomlerd.exe) still running: stop it with taskkill /F /PID N` |
| the per-Machine install's daemon (`Program Files\Roomler`), whichever account it runs as | nothing | none |
| this step's own process | nothing | none |
| the process that started this step | leaves it: ending a launcher ends what its job holds, this step with it | `pid N (roomlerdw.exe) left running: it started this step` |
| runs as another account | leaves it | `pid N (roomlerd.exe) left running: it runs as another account` |
| its account cannot be read | leaves it | `… left running: this step cannot read which account it runs as` |
| the account's, started from another folder | leaves it | `… left running: it runs from another folder` |
| the account's, its file cannot be read | leaves it | `… left running: this step cannot read the file it was started from` |

The pick is `Pick::fate` (`agents/roomlerd/src/install_cleanup.rs:827`). The file a process
was started from is the first entry of its module list, which a rename does not change, else its
image now (`read_named`, `agents/roomlerd/src/win_service/companion_procs.rs:357`). Each stop
reads the process again through the handle that ends it, so a pid another process took after the
list is never ended (`terminate_checked`, `agents/roomlerd/src/win_service/companion_procs.rs:395`).

**Why this order.** Until a task is deleted, something can start it again: its one-shot
triggers 60, 180 and 600 s after each registration, its logon and boot triggers, and
`service start` (the tray's restart, `roomler restart`, the updater's watcher, the Start menu
entry). `<RestartOnFailure>` restarts nothing ([#3292](#what-the-per-user-scheduled-task-runs-3292)).
A daemon stopped before the delete can come back, and the delete cannot come first:
`schtasks /End` needs the task. After the delete nothing of the product starts the daemon, so
what the second list holds is what is left. A launcher started just before the delete is in that
list, as `roomlerdw.exe` is picked too, and its job ends its daemon with it. The data trees go
last, once nothing of the account runs from them.

With no account to clean the arm looks at no process (`no running daemon stopped: <why>`). When
it cannot name the account's per-user install folder (no profile recorded for the account, or the
step on the service account or unable to read its own account), it still ends each task before
deleting it, and looks for nothing else (`no running daemon looked for: …`). A process list it
cannot read is an error line. An administrator other than the account may be refused that
account's processes: they are then left as unreadable, with their lines, and only the task's end
stops the daemon. `--dry-run` reads the list, ends and stops nothing, and adds
`[dry-run] schtasks /End /TN …` before each `[dry-run] schtasks /Delete …`, and
`[dry-run] stop daemon pid N (roomlerd.exe)` for each pick.

### What an MSI run does to the `Roomler` service

Every perMachine MSI run that is not an uninstall runs **RegisterService**
(`roomlerd service install --as-service`, deferred, as LocalSystem,
`agents/roomlerd/wix-perMachine/main.wxs:361`). One of the SystemContext actions
follows it (Enable, Disable or Keep), which restarts the service, and then the
MSI's own StartServices. On an upgrade the carried `Environment` is written back
between RegisterService and that action
([#3375](#what-the-services-environment-keeps-3375)). What happens to the service
depends on the run (#3115):

| The run | What stops the service first | What happens to the `Roomler` entry |
|---|---|---|
| A fresh install | nothing is running | created (`agents/roomlerd/src/win_service/lifecycle.rs:436`, `register`) |
| A **reinstall** of the installed version: a maintenance run, such as the wizard over the same release or a hand-run `msiexec /i` of the same MSI | the SystemContext action's restart | **reconfigured in place**: `ChangeServiceConfigW`, the description and the recovery actions. It keeps running until that restart, and its `Environment` survives whole: the SystemContext switch and every entry `set-service-env-var` wrote |
| A **major upgrade** to a newer release: the auto-updater, the wizard, a hand-run install | Windows Installer's Restart Manager, at InstallValidate: `roomlerd.exe` is in use and the run has no UI, so it shuts down what holds it. Where Restart Manager is off (the "Prohibit use of Restart Manager" policy), the OLD product's `UnregisterService` does, because `MajorUpgrade` is `afterInstallInitialize` (`main.wxs:90`) and the old product is removed before the new files land | retired by the old binary, then created by the new one. If the old binary deleted it while it was still stopping (1072), the new one waits for the entry to go first. From 0.4.200 its `Environment` comes back: the new package reads it before the removal and writes it into the new entry ([below](#what-the-services-environment-keeps-3375)) |
| An uninstall | `UnregisterService` (`main.wxs:698`) | retired (`lifecycle.rs:384`, `retire`), its `Environment` with it |

**The waits are derived from the host's own shutdown**, so the two cannot drift
apart (`lifecycle.rs:81`, pinned by the test
`the_stop_wait_covers_the_hosts_whole_shutdown`):

| Bound | Value | What it covers |
|---|---|---|
| `HOST_STOP_BOUND` | 14.5 s | the supervisor's whole shutdown (`agents/roomlerd/src/win_service/supervisor.rs:693`: a 0.5 s poll tick, the worker's 8 s graceful budget at `:681`, the terminate and netd's reap at 1.5 s each), then the 3 s the host process gives its runtime after it reports STOPPED (`agents/roomlerd/src/runtime_exit.rs:30`) |
| `STOP_WAIT_BOUND` | 29 s | twice that, for a loaded box. A retire waits this long for STOPPED **and** for the host process to exit (`lifecycle.rs:275`), and only then deletes |
| `GONE_WAIT_BOUND` | 10 s | after the delete, for the SCM to answer 1060. A handle held elsewhere (services.msc on the service's properties) outlasts it, and the retire says so |
| `MARKED_WAIT_BOUND` | 39 s | how long an install waits for an entry that an earlier delete marked (1072) before it creates the service |

⚠️ Up to 0.4.189, every run but an uninstall deleted the service and created it
again, after waiting at most **5 s** for its stop. That is less than the
worker's own 8 s graceful budget. A healthy stop that took longer (7.8 s on a
Win11 laptop in the field, 3.4–6.2 s on a vmtest cell) went like this:

1. `DeleteService` only *marked* the service, which was still stopping;
2. `CreateService` answered 1072 (`ERROR_SERVICE_MARKED_FOR_DELETE`);
3. EnableSystemContext failed on the missing service, and the MSI rolled back
   (1603);
4. when the host finally exited, the SCM removed the marked entry. The machine
   had **no service and no daemon** until someone installed again.

An MSI rollback never re-creates the service. No action has a rollback partner
that would, and the service is not in the MSI's `ServiceInstall` table. So
`RegisterService` stays `Return="ignore"` on purpose (`main.wxs:346`): under
`"check"`, a failure there would roll a major upgrade back to the old files
with no service at all.

The env-block paths now name the service that is actually missing (`the Roomler
service is not registered`, or `… is marked for deletion (1072)`). They used to
fall back to the service's pre-rename name whenever `Roomler` was missing, and
failed on the registry key of a service retired months before
(`agents/roomlerd/src/win_service/environment.rs:179`,
`agents/roomlerd/src/win_service/mod.rs:116`).

```mermaid
sequenceDiagram
    participant W as worker (updater)
    participant M as msiexec
    participant Old as old roomlerd.exe
    participant New as new roomlerd.exe
    participant S as SCM
    W->>M: msiexec /i new.msi /qn, the service still running
    Note over W: the worker exits 0, the host stays up and spawns a fresh worker
    M->>S: InstallValidate, Restart Manager stops it (roomlerd.exe is in use)
    M->>Old: UnregisterService, the old product's removal
    Old->>S: wait for STOPPED (5 s up to 0.4.189, 29 s after), delete
    M->>New: RegisterService
    New->>S: open answers 1072 while the old host still stops
    New->>S: wait for 1060 (up to 39 s), then create
    M->>New: EnableSystemContext writes the Environment and restarts it
    M->>S: StartServices
```

**Auto-updates and upgrades** (the open question in #3115). The updater does
not stop the service before it runs msiexec. `spawn_installer_with_watch`
(`agents/roomlerd/src/updater.rs:2004`) launches `msiexec /i … /qn` elevated
(`:2127`, `:2527`) while the service runs; the worker that launched it exits 0,
and its host stays up (`:442`). Measured on a vmtest Win11 cell, released code,
with each stop held to the field's 7.8 s:

| Run | The first Stop came from | Released code |
|---|---|---|
| a major upgrade, Restart Manager on | Restart Manager at InstallValidate, 10.3 s before the old product's `UnregisterService` | completed |
| a major upgrade, Restart Manager off by policy | the old `UnregisterService`, which deleted the service 6.5 s before its host stopped | completed by about 40 ms: the new RegisterService's own 5 s wait covered the rest |
| a reinstall of the same version | `RegisterService`, after its 5 s | **1603, and no service**: the field case |

So an upgrade had a head start that a reinstall lacked: it survived stops of
about 11 s (Restart Manager off) to 15 s (on), where a reinstall survived 5 s.
Since #3115 no run deletes a service before it has stopped and its host has
exited, and an install waits out an entry that an older binary deleted early.
⚠️ `OpenService` can succeed on such a marked entry (the upgrade above opened
one); only a change is refused with 1072. So the install asks with a change that
changes nothing (`lifecycle.rs:242`, `is_marked`), never by the open alone.

### What the service's `Environment` keeps (#3375)

The `Roomler` service's `Environment`, a `REG_MULTI_SZ` under
`HKLM\SYSTEM\CurrentControlSet\Services\Roomler`, is where
`roomlerd set-service-env-var` writes. The service starts with it and the
SystemContext worker inherits it, so it holds the SystemContext switch and
whatever an operator set there, such as the SFTP kill switch
`ROOMLERD_SFTP_AS_USER=0` ([roomler-ssh.md](roomler-ssh.md)).

Up to 0.4.199 a major upgrade kept the switch alone. The old product's removal
ran its `UnregisterService` (`main.wxs:698`), which deleted the service, its
registry key and the `Environment` in it. The new `RegisterService` created an
entry with none, and the SystemContext action after it wrote the switch back.
Every other entry lapsed at the next release, and nothing said so.

From 0.4.200 the per-Machine MSI carries the block across with three actions
(`agents/roomlerd/wix-perMachine/main.wxs:560`), two of them in a custom-action
DLL, `agents/roomler-msi-ca`:

| Action | Runs | Does |
|---|---|---|
| `CaptureServiceEnvironment` (`agents/roomler-msi-ca/src/msi.rs:359`) | immediate, before `InstallInitialize`, on an upgrade (`main.wxs:640`): before the old product's removal | reads the old service's `Environment` into the hidden private property `RoomlerServiceEnvironment` |
| `SetRestoreServiceEnvironment` (`main.wxs:680`) | after `RegisterService` | hands that value to the restore as its `CustomActionData` |
| `RestoreServiceEnvironment` (`msi.rs:369`) | deferred, as LocalSystem, before every SystemContext action (`main.wxs:683`) | puts the carried entries back into the new service's `Environment` and writes it once |

Each SystemContext action restarts the service, so what was carried is in
effect from its first start. The capture belongs to the NEW package, so the
update into 0.4.200 itself keeps the block: nothing has to be set again.

| The run | The service's `Environment` |
|---|---|
| A self-update, or the wizard or `msiexec /i` with a newer release (0.4.200 or later) | carried: every entry comes back as it was, except the SystemContext switch, which the SystemContext action decides |
| A repair or a reinstall of the installed version (`msiexec /fa`, the wizard over the same release) | kept: the service is reconfigured in place (#3115), so there is nothing to carry |
| An uninstall | removed with the service; a later install starts with none |
| An upgrade whose capture or restore fails | the upgrade completes and nothing is carried, as up to 0.4.199; the MSI log says why |

The merge rule (`agents/roomler-msi-ca/src/carry.rs:190`, `merge`): a carried
entry replaces an entry of the same name, compared without regard to case as
Windows compares environment names, and is added where there is none. The
exceptions are `ROOMLERD_ENABLE_SYSTEM_SWAP` and `ROOMLER_NODE_ENABLE_SYSTEM_SWAP`,
both spellings the daemon reads (`crates/tunnel-core/src/env.rs:177`,
`carry.rs:37`). The installer decides the switch: the updater passes
`ENABLE_SYSTEM_CONTEXT=1` while it is on (`agents/roomlerd/src/updater.rs:2265`;
it reads the service's environment for a per-Machine install only, so a per-user
install's update, which has no service, logs nothing about the switch, #3889),
and otherwise KeepSystemContext follows the record of the last
`enable-system-context` or `disable-system-context`. A carried switch never
overrides that decision, so `set-service-env-var` says to use those two verbs for
it (`agents/roomlerd/src/app.rs:6734`). A block larger than 64 KiB is not carried
(`carry.rs:47`). An entry with no `=` after its name is left out alone, because
the restore refuses any block that holds one, and the log names it by the name
characters it starts with, never what follows (`carry.rs:219`, `carriable`).

No value reaches a command line or the MSI's log:

- the restore runs in the DLL and reads `CustomActionData`, so `roomlerd.exe`
  never gets the values as arguments;
- both properties are in `MsiHiddenProperties` (`main.wxs:561`), the restore's
  under the action's own name, which is the name Windows Installer logs
  `CustomActionData` under, and the restore is `HideTarget`;
- the DLL's log lines name entries, never values:
  `roomler_msi_ca: capture: carrying 3 entries: ROOMLERD_ENABLE_SYSTEM_SWAP ROOMLERD_SFTP_AS_USER ROOMLERD_UPDATE_URL`,
  then `roomler_msi_ca: restore: put back 2 entries: ROOMLERD_SFTP_AS_USER ROOMLERD_UPDATE_URL`.

Neither action can fail an upgrade. Both are `Return="ignore"`, and both return
success after logging a miss: an action that failed here would stop this
device's updates, and a systematic failure every device's. A DLL that cannot
load is no exception: it carries nothing and the upgrade completes, where
`Return="check"` would make it Error 1723 and a rollback (measured on
2026-11-04 for both actions, with a DLL that cannot load and with one that lacks
its entry point). What the DLL's build buys is the carry itself: it links its
CRT (`+crt-static`) and imports only what Windows ships, so it loads on a
machine with no VC++ runtime. The release lane reads it out of the built MSI,
checks its imports with a negative control, and checks that it carries the
payload's signature (`.github/workflows/release-agent.yml:2202`). `ROOMLER_TEST_CA_FAIL=capture` or
`=restore` (`main.wxs:563`) fails one of the two on purpose; installer-smoke uses
it to show an upgrade completing through either failure
(`.github/workflows/installer-smoke.yml:1139`). Its only effect is that nothing is
carried.

```mermaid
sequenceDiagram
    participant M as msiexec, the new package
    participant D as roomler_msi_ca.dll
    participant Old as the old product
    participant New as new roomlerd.exe
    participant R as the Roomler service key
    M->>D: CaptureServiceEnvironment, before InstallInitialize
    D->>R: read Environment
    D-->>M: RoomlerServiceEnvironment, hidden
    M->>Old: RemoveExistingProducts runs its UnregisterService
    Old->>R: delete the service, Environment with it
    M->>New: RegisterService creates the entry
    M->>D: RestoreServiceEnvironment, deferred, as LocalSystem
    D->>R: merge the carried entries and write Environment once
    M->>New: the SystemContext action decides the switch and restarts the service
```

**Why a DLL.** Of the new package, only its immediate actions run before the old
product's removal, and of those only a DLL can hand a value on:

- AppSearch reads a `REG_MULTI_SZ` as a value that begins with a null (the
  RegLocator table's documentation), so a condition sees an empty string;
- an EXE action cannot set a property, and before `InstallFiles` a `FileKey` one
  runs the OLD `roomlerd.exe`;
- a script action would put a script engine inside a SYSTEM `msiexec` on every
  corporate laptop's update.

The other direction was to keep the registration through the upgrade. That needs
a change to the product being removed, so it cannot help the update into the
first release that has it, and it gives the rollback a second path. The carry
leaves the rollback as it was (#3230): no action has a rollback partner, and the
restore writes only the new entry's `Environment`.

**The one new way an upgrade can fail.** An entry the old release ran with but
the new one cannot start with used to be dropped, and the upgrade succeeded. Now
it is carried, and every SystemContext action restarts the service and waits up
to 120 s for RUNNING (`agents/roomlerd/src/app.rs:6601`,
`agents/roomlerd/src/win_service/environment.rs:409`):

| The run | The action that runs | What that entry does to the upgrade |
|---|---|---|
| `ENABLE_SYSTEM_CONTEXT=1`, which the updater passes while SystemContext is on | `EnableSystemContext`, `Return="check"` (`main.wxs:452`) | fails it, and the MSI rolls the upgrade back |
| `ENABLE_SYSTEM_CONTEXT=0`, or no property (a hand-run upgrade, or the updater while SystemContext is off) | `DisableSystemContext` or `KeepSystemContext`, both `Return="ignore"` | the upgrade completes, and the service does not reach RUNNING |

The cure in both cases is to remove the entry with
`roomlerd set-service-env-var --name <NAME>` (no `--value`). An installer
change has its own rule here: an entry the installer writes itself goes into
`INSTALLER_OWNED` or is written after the restore, because the restore puts a
carried entry over any entry of the same name (`carry.rs:190`).

### A file in use at the old product's removal is still there after the boot (#4196)

A per-Machine upgrade removes the old product first: `MajorUpgrade` is
`afterInstallInitialize` (`agents/roomlerd/wix-perMachine/main.wxs:90`). When
something holds one of its files open at that moment, the old product's
`RemoveFiles` cannot simply delete it, and what Windows Installer does instead
depends on the handle:

| What holds `roomlerd.exe` | What the old product's `RemoveFiles` does | What is left pending at the install path |
|---|---|---|
| a running image: the old service's host if it has not exited, a worker it started in a session, the old `UnregisterService` action's own process, a `roomler` call that re-execs `roomlerd.exe` | an image can be renamed but not deleted, so it renames the file to an `.rbf` in `C:\Config.Msi` and schedules THAT file's delete | nothing |
| an open handle that does not share delete: a scanner, a backup or indexing agent, any process reading the file | it can neither delete nor rename it: `Note: 1: 2329 2: 32`, then `Info 1903.Scheduling reboot operation: Deleting file C:\Program Files\Roomler\roomlerd.exe`, and the run ends 3010 | a delete in `PendingFileRenameOperations` |

The new product's `InstallFiles` then puts its own `roomlerd.exe` at that path
(`Overwrite`, when the file there is of a lower version) or keeps the one there
(`Won't Overwrite`, an equal version). Neither cancels the pending delete, and up
to #4196 the session manager ran it at the next boot, before any service starts.
Measured on a Windows 11 lab VM, with a test process that did nothing but open
the file to read it, sharing read only, from the old product's
`InstallInitialize` until Windows Installer had scheduled the delete:

| Cell | Up to #4196 |
|---|---|
| per-Machine, released 0.4.229 → 0.4.230 (a newer file version) | exit 3010 with the delete pending; after the boot `roomlerd.exe` is gone, the `Roomler` service is `STOPPED` with `AUTO_START`, and the SCM logs event 7000: the device stays offline until someone installs again |
| per-Machine, one binary at two ProductVersions (an equal file version) | the same |
| per-User, both shapes | unaffected: Windows Installer schedules no boot-time delete in a folder the user can write (`Warning: File …\Programs\Roomler\roomlerd.exe in unsafe path/junction present, skipping delete`), so the run ends 0 and the file stays |

**The spare.** The per-Machine MSI takes those deletes out again, with two more
actions in the custom-action DLL of [#3375](#what-the-services-environment-keeps-3375)
(declared at `agents/roomlerd/wix-perMachine/main.wxs:621` and `:627`, sequenced at
`:644` and `:647`):

| Action | Runs | Does |
|---|---|---|
| `ListInstalledFiles` (`agents/roomler-msi-ca/src/msi.rs:723`) | immediate, after `InstallValidate` (1401 in the built MSI), where the component states are final; every run but an uninstall | lists the full path of every file whose component is installed when the run ends (`agents/roomler-msi-ca/src/pending_ops.rs:59`, `stays_local`) and hands the list on as the spare's `CustomActionData` |
| `SpareInstalledFiles` (`msi.rs:733`) | deferred, as LocalSystem, after `InstallFiles` and after every action scheduled after it (4009, after `EnableSystemContext`'s 4008); every run but an uninstall | takes every delete of a listed file out of `PendingFileRenameOperations` and `PendingFileRenameOperations2` (`pending_ops.rs:217`, `plan`) and writes each value back with every other operation byte for byte as it was |

```mermaid
sequenceDiagram
    participant M as msiexec, the new package
    participant D as roomler_msi_ca.dll
    participant Old as the old product's removal
    participant H as a handle without share-delete
    participant P as PendingFileRenameOperations
    participant B as the next boot
    M->>D: ListInstalledFiles, after InstallValidate
    D-->>M: the paths of the files that stay
    M->>Old: RemoveExistingProducts, right after InstallInitialize
    H-->>Old: roomlerd.exe held open
    Old->>P: a delete of the install path, 1903
    M->>M: InstallFiles puts roomlerd.exe there, or keeps it
    M->>D: SpareInstalledFiles, deferred, as LocalSystem
    D->>P: the delete of a file that stays taken out
    M-->>M: exit 3010, the restart still asked for
    B->>P: runs what is left, and roomlerd.exe stays
```

**Why after `InstallFiles`, and in the NEW package.** The old product's removal
runs inside this run, right after `InstallInitialize`, so the delete it
schedules exists before `InstallFiles`, and whatever this product's copy had to
schedule exists after it. A fix in the product being removed could not help the
update into the first release that has it; the spare does, because the old
product only schedules the delete. It acts on the outcome, not on the holder, so
it covers every row of the first table, and with them a delete left behind by an
earlier run that never rebooted (an uninstall and a reinstall, or an earlier
upgrade that hit this): the next install, repair or upgrade drops it. A wait for
the service would cover only the running images, which need nothing.

**What it takes out, and what it never touches:**

- only a delete, an operation whose destination is empty, whose source is EQUAL
  to a listed path once `MoveFileEx`'s `*1`, `!` and `\??\` are taken off and
  case is ignored. Equality, never a prefix: `roomlerd.exe2` and the folder
  itself are not `roomlerd.exe`;
- never a delete that is the first half of a replacement: a later rename in the
  same value, or any rename in the other value, onto the same path keeps it,
  because the file that rename brings is the one wanted;
- never a rename, whatever its paths;
- nothing on an uninstall (`REMOVE="ALL"`), whose deletes are wanted, and
  nothing in a value that is not a `REG_MULTI_SZ` or whose strings do not pair
  up.

The values are read raw (`RegQueryValueExW`): their empty strings ARE the
deletes, and a plain multi-string reader drops them
(`agents/roomler-msi-ca/src/carry.rs:94`, `split_multi_sz`, does), so the spare
has its own. Just before it writes, it reads the value again and compares it; if
another program changed it in between, it plans again, three times at most. A
value with no operation left is deleted, as the session manager deletes it after
a boot.

The run still ends 3010 when Windows Installer scheduled anything: it did ask for
a restart, and the restart no longer takes the daemon with it. Neither action
can fail an install: both are `Return="ignore"` and return success after a
logged miss, like the carry, and a DLL that cannot load spares nothing, as before
#4196. One limit, by design: a stale pending replacement onto the same path (a
delete followed by a rename onto it) still runs at the next boot. It puts an
older file there, never no file, and whoever scheduled it asked for it.

For an EDR this is `msiexec.exe`'s own custom-action server running a DLL from
the MSI's `Binary` table as LocalSystem, as the carry already does, and it only
ever removes entries from the two values, never adds one.

The MSI log says what it did, by path, in lines that start
`roomler_msi_ca: list:` and `roomler_msi_ca: spare:`, for example
`roomler_msi_ca: spare: dropped the delete of *1\??\C:\Program Files\Roomler\roomlerd.exe from PendingFileRenameOperations`.

**How it is tested.** installer-smoke upgrades pm-6 to pm-7 (one binary, one
version apart) while a test process holds `roomlerd.exe` open the way the lab's
did, and fails on any boot-time delete of a file in the install folder
(`.github/workflows/installer-smoke.yml:1533`). A runner cannot boot again, so the
cell reads what the next boot would run. Its positive control is the log's own
1903 line for the file: without it the hold did nothing, and the cell fails. The
built-MSI step checks the two actions' order, their `Return="ignore"`, the
spare's deferred LocalSystem type and the DLL's exports
(`installer-smoke.yml:1058`). The parsing and the plan are unit-tested on every
platform (`pending_ops.rs:260`), on the value as Windows 11 writes it.

### What the SYSTEM worker's console carries (#3438)

```mermaid
flowchart LR
    H["roomlerd service-run<br/>the SCM's host, session 0"] -->|"CREATE_NO_WINDOW<br/>no standard handles"| W["roomlerd run<br/>the SystemContext worker"]
    W -.->|"stdio: a console with no window"| C["its own conhost.exe<br/>Normal priority, read by nobody"]
    W -->|"tracing"| L[("roomlerd.log.YYYY-MM-DD<br/>in service-logs")]
    W -->|"stderr: same file<br/>(capped per day)"| L
```

The service host starts the SystemContext worker with `CREATE_NO_WINDOW` and passes it
no standard handles (`agents/roomlerd/src/system_context/winlogon_token.rs:434-435`). So the
worker's stdout and stderr are a console with no window, served by a `conhost.exe` of its
own at Normal priority, and nobody reads it. Until #3438 every log line went there first.
The console layer sat ahead of the file layer, so the file got a line only once the
console write had returned, and the thread that logged it waited too. On a host whose
CPUs belong to higher-priority work, that conhost runs only now and then. Measured on a
4-vCPU guest under eight High-priority spinners, with the daemon raised to High and its
conhost left at Normal, the exit-DNS purge's 10 s bound logged its warning 40.1 s and
46.0 s after the purge began. With the conhost raised too, 10.28 s.

| What the worker writes | Since #3438 | Why |
|---|---|---|
| tracing | The rolling log only (`crates/agent-core/src/logging.rs:283`) | The file has every line, and a console write waits for its conhost |
| stderr | The rolling log, the same dated file tracing writes, from the end of `init` (`:283`); `NUL` past 256 MiB in a day, as for the per-user daemon (#3292) | The watchdog's last words (`say_on_stderr`), a panic, a stack overflow and FFmpeg print only there |
| stdout, other than tracing | The console, as before | Only tracing's lines were measured waiting there |

The rule asks two things (`console_nobody_reads`, `crates/agent-core/src/logging.rs:337`):
the process logs for a service role, and its stdout is a console that has no window. A
verb a person runs, in a terminal or over `roomler ssh`, keeps its console lines when it has
no service role. The per-Machine MSI's own steps have one, the installer role
([below](#where-the-per-machine-msis-own-steps-log-3230-3640)); run in a terminal they keep
their console lines too, since a terminal's console has a window. The service host and netd have no console as their stdio, so they are
unchanged. With no usable log directory the console keeps its lines, since no file holds
them. The worker says so once at its start: `logging: this console has no window, so
every line goes to the log file, stderr's too (#3438)`.

`a_console_with_no_window_gets_no_line_and_stderr_reaches_the_log`
(`crates/agent-core/src/logging.rs:2604`) pins it. It runs its own test binary again with
`CREATE_NO_WINDOW`, hands the child that console as its stdout and stderr, and reads the
console's text back; a control line proves the console is read at all. It runs in the
Windows lane's `logging::tests::stderr_capture` step.

### Where the per-Machine MSI's own steps log (#3230, #3640)

```mermaid
flowchart LR
    M["msiexec<br/>the per-Machine MSI"] -->|"deferred custom action<br/>Impersonate='no'"| V["roomlerd, one verb<br/>as LocalSystem"]
    V -->|"tracing: its start, its lines,<br/>its answers, its end"| L[("roomlerd-installer.log.YYYY-MM-DD<br/>in service-logs")]
    V -.->|"stdout and stderr"| X["thrown away<br/>by Windows Installer"]
```

Each step of its own that the per-Machine MSI runs is a deferred custom action with
`Impersonate='no'`: one `roomlerd` verb, run as LocalSystem. Windows Installer throws away
what such a process prints on stdout and stderr, and `msiexec /l*v` records only its return
code. Until #3230 a step logged, like any command without a role, into its profile's data
folder, and its answer and its error reached no file. Under a hand-run `msiexec` that profile
was not LocalSystem's: the field read found 0.4.208's steps in the log of the account that ran
msiexec (`%LOCALAPPDATA%\roomler\roomler\data\logs\roomlerd.log.*`), and only a step started as
LocalSystem itself, from a scheduled task, in LocalSystem's
([#3230](https://github.com/gjovanov/roomler-ai/issues/3230#issuecomment-6775283704)). An upgrade
by the updater, where msiexec runs as LocalSystem, was not run. Each step now logs into
`%PROGRAMDATA%\Roomler\roomler\service-logs\roomlerd-installer.log`, beside the service's
own log (`ServiceLogRole::Installer`, `crates/agent-core/src/logging.rs:134`). Since FR-145 P2
a step writes it as the service writes its own: below `service-logs`, held by handle for the
step's whole run and never reached through a link
(`crates/agent-core/src/logging/held_logs.rs:339`). A link above `service-logs` sends the
step's log to LocalSystem's profile instead, its first line naming the link (#3073). The steps:

| Custom action | The verb | When it runs |
|---|---|---|
| `CleanupLegacyPerUser` (`agents/roomlerd/wix-perMachine/main.wxs:404`, sequenced at `:666`) | `cleanup-legacy-install --target-flavour perMachine` | every install, repair and upgrade, first after `InstallFiles` |
| `RegisterService` (`agents/roomlerd/wix-perMachine/main.wxs:361`, `:650`) | `service install --as-service` | every install, repair and upgrade, right after `CleanupLegacyPerUser` |
| `EnableSystemContext` (`agents/roomlerd/wix-perMachine/main.wxs:447`, `:689`), and its rollback partner `RollbackSystemContext` (`:465`) | `enable-system-context`; the rollback runs `disable-system-context` | `ENABLE_SYSTEM_CONTEXT=1`, which the updater passes while SystemContext is on |
| `DisableSystemContext` (`agents/roomlerd/wix-perMachine/main.wxs:484`, `:692`) | `disable-system-context` | `ENABLE_SYSTEM_CONTEXT=0` |
| `KeepSystemContext` (`agents/roomlerd/wix-perMachine/main.wxs:508`, `:695`) | `keep-system-context` | no `ENABLE_SYSTEM_CONTEXT`, as in a hand-run install or upgrade |
| `UnregisterService` (`agents/roomlerd/wix-perMachine/main.wxs:379`, `:698`) | `service uninstall --as-service` | `REMOVE="ALL"`, before `RemoveFiles`: an uninstall, and in an upgrade the old product's removal, which runs the OLD product's binary. Its lines are here only when the old build has #3230 too |

The order is the built MSI's `InstallExecuteSequence`, not the order of the file.
`CleanupLegacyPerUser` and `RegisterService` are both `After='InstallFiles'`, and WiX v3 (which
`cargo wix` runs in the release lane) numbers actions scheduled after the same action in the
order of their names: `InstallFiles` is 4000, `CleanupLegacyPerUser` 4001 and `RegisterService`
4002. The three after `RestoreServiceEnvironment` follow the same rule against the file's order:
`DisableSystemContext` 4005, `KeepSystemContext` 4006, `RollbackSystemContext` 4007, then
`EnableSystemContext` 4008 after its rollback partner. 0.4.208 and the two test builds of the
fix carry these numbers. #4196's `SpareInstalledFiles` is `After='InstallFiles'` too, and its
name sorts after `RegisterService`, so it takes 4009, after all of them (installer-smoke prints
the numbers of the built MSI on every run). On a Windows 11 lab guest msiexec's log showed this order on every
install, repair and upgrade, and the installer log's timestamps agree
([#3640](https://github.com/gjovanov/roomler-ai/issues/3640#issuecomment-6775284876)). On an
upgrade the old product goes first: `MajorUpgrade` removes it right after `InstallInitialize`
(`agents/roomlerd/wix-perMachine/main.wxs:91`), so its `service uninstall --as-service` runs
before the new product's cleanup, `service install --as-service` and SystemContext step.

`resolve_config_path` repairs the machine tree for every SYSTEM command
(`agents/roomlerd/src/app.rs:1182`), so the first `machine tree: repaired` line comes from the
first of these steps to run: on an install or a repair the cleanup step, and on an upgrade the
old product's `service uninstall --as-service`, then the new product's cleanup step. It is in
this log once that step's build has #3230. Which step writes it is read from the source, not
seen in the field: on a clean lab guest no step had anything to repair, so none wrote it.

What a step writes, in order. Its own lines have the target `roomler_node_core::logging::step`
(`crates/agent-core/src/logging.rs:658`), which the filter keeps at INFO under any `RUST_LOG`:

| Line | Fields | Written by |
|---|---|---|
| `installer step started: roomlerd <verb and arguments>` | `version`, `pid`, `account` (the process's SID, `S-1-5-18` for LocalSystem) | `begin_step` (`crates/agent-core/src/logging.rs:680`), right after `logging::init` (`agents/roomlerd/src/app.rs:1676`) |
| everything the verb logs | as the verb logs it | the verb |
| each answer: `Service registered…`, `Service reconfigured in place…`, `Service deregistered`, the cleanup's summary, the SystemContext verbs' answers | none | `answer` (`crates/agent-core/src/logging.rs:698`): on stdout as before, and inside a step in the log |
| `installer step ended: roomlerd <verb and arguments>`, INFO | `exit_code`, `elapsed_ms`, `result` (the last answer) | `end_step` (`crates/agent-core/src/logging.rs:717`), from `main` (`agents/roomlerd/src/app.rs:1439`) |
| `installer step failed: roomlerd <verb and arguments>`, ERROR | `exit_code`, `elapsed_ms`, `error` (the whole cause chain) | the same |

`end_step` ends with `logging::finish` (`crates/agent-core/src/logging.rs:749`). It drops the
file writer's guard, which writes every queued line before the process exits. The guard lives
in a static, and no exit drops a static: without the flush, one run in six of the test below
lost the last 1,101 of its 20,000 lines, and the answer and the end line with them. A restart
exit flushes the same way instead of sleeping 200 ms (`agents/roomlerd/src/app.rs:2371`).

One function decides which commands take the installer role: `is_installer_step`
(`agents/roomlerd/src/app.rs:1468`). It gives the role to `service install` and
`service uninstall` with `--as-service`, to `cleanup-legacy-install --target-flavour perMachine`,
and to the three SystemContext verbs. `the_installer_role_is_what_each_msi_runs_as_local_system`
(`agents/roomlerd/src/app.rs:8294`) reads every custom action with an `ExeCommand` in both WiX
files, parses the command with the CLI's own parser, and holds `Impersonate='no'` to the
installer role and `Impersonate='yes'` to none, so a verb added to either MSI cannot miss it.

The per-user MSI does not change. Its actions run as the person (`Impersonate='yes'`), who
cannot write the service log folder, and none of its verbs takes the role: its `service install`
has no `--as-service`, and its cleanup is `--target-flavour perUser`
(`agents/roomlerd/wix/main.wxs:505`), which keeps the person's profile log (#3640).

Run by hand in a terminal, a step shows what it always showed: its answer once, and the
verb's lines. The start and end lines go to the file only: the console's writer drops them
(`crates/agent-core/src/logging.rs:280`). A per-layer filter on the console instead would leave the
whole stack with no level, which tracing reads as TRACE in every daemon that keeps its console,
and `init_keeps_the_level_of_the_default_filter` keeps one out. With no log folder it can
write, the console keeps them too. One line moved:
`service uninstall --as-service` logs `Companion login start removed.` rather than printing it
(`agents/roomlerd/src/app.rs:6514`), and its answer stays `Service deregistered`.

Read the log with `roomler logs --source installer` on the device, or through `roomler exec`
([Fleet RPC](fleet-rpc.md)). One table names every service role's log, `ServiceLogRole::ALL`
and `basename` (`crates/agent-core/src/logging.rs:122`, `:128`), and the appender, the prune
(`rolling_basenames`, `crates/agent-core/src/logging.rs:1159`) and the `--source` reader
(`newest_service_log`, `crates/agent-core/src/logging.rs:1093`) all read it, so netd's dated
files age out too. Two transports do not return this log yet, and each needs a wire change:
the RC data channel's `logs:fetch` reads only the serving process's own `roomlerd.log*`
(`agents/roomlerd/src/logs_fetch.rs:52`), and an installer step starts no log upload (a
follow-up of #3230).

`logging::tests::installer_log` (`crates/agent-core/src/logging.rs:2006`) pins the folder and
the names, the prune and the source. It runs a failing step in a child with stdout on `NUL`,
as under msiexec, and finds its start line, all 20,000 of its lines, its answer and its whole
error chain in the file (`crates/agent-core/src/logging.rs:2215`); run with a console, the same
step shows what it always showed (`crates/agent-core/src/logging.rs:2245`). A daemon's `init`,
run in a child with a log file and a console, leaves tracing at the default filter's own level,
INFO, not TRACE (`crates/agent-core/src/logging.rs:2288`). The Windows lane runs the module
beside `stderr_capture` (`.github/workflows/ci.yml:2057`). In `roomlerd`,
`the_log_role_of_each_command` (`agents/roomlerd/src/app.rs:8388`) and
`a_failed_step_ends_with_its_whole_chain_and_its_exit_code` (`agents/roomlerd/src/app.rs:8421`)
pin the role per command and the end line of a failure.

### Where a step on the service account finds its folders (#3702)

A step of the per-Machine package and a daemon on the service account (LocalSystem) take every
folder they name from the system, never from the environment they were started with.

| What | Where it comes from | Code |
|---|---|---|
| The folder variables of a process on the service account | Set first thing in `main`, before the process has a second thread: the machine's (`ProgramData`, `ProgramFiles` and the rest) from the kernel and the machine's registry, and `USERPROFILE`, `APPDATA`, `LOCALAPPDATA` of the service account's own profile. A process on any other account keeps the environment the system gave it. | `crates/agent-core/src/appdirs.rs:537`, `agents/roomlerd/src/app.rs:1418` |
| The machine's data and program folders | `machine_program_data`, `machine_program_files`: the machine's registry, on the kernel's system drive. The machine tree, the SystemContext attempt record, the per-Machine install folder, the peer-presence marker and the cleanup step's service-log sweep are rooted there. | `crates/agent-core/src/appdirs.rs:517`, `crates/agent-core/src/appdirs.rs:528` |
| The service account's profile | `system_profile`: the machine's profile list entry for `S-1-5-18` (`profile_of_account`), else `config\systemprofile` in the system directory. | `crates/agent-core/src/appdirs.rs:579`, `crates/agent-core/src/appdirs.rs:538` |
| The SystemContext ladder's second rung | The profile config, only when it lies in that profile; the service host asks the same question. | `agents/roomlerd/src/app.rs:1148`, `agents/roomlerd/src/win_service/supervisor.rs:977` |
| The one-time folder move | Only for the account that owns the folders (`may_migrate`): never in an installer step, and only over folders in the profile the system names for the account the process runs as (its profile list entry, found by its SID; on Unix its home in the account database, `own_home`), by no link below it (`kept_in_place`). On Linux the move of root's config into `/etc/roomler` keeps the same rule. A folder left in place says why in the daemon's log, and the read-both resolution keeps working. The Windows machine folder is never moved (FR-145 P3b): a device installed before rc.194 may keep the older machine folder (its path is under **How the folder move runs** in [this section](#where-a-step-on-the-service-account-finds-its-folders-3702)), and the agent uses whichever one is present, the newer `%ProgramData%\roomler\roomler` when it is there (`resolve_machine_global`). | `crates/agent-core/src/appdirs.rs:1150`, `crates/agent-core/src/appdirs.rs:1159`, `crates/agent-core/src/appdirs.rs:1052`, `crates/agent-core/src/appdirs.rs:1345`, `crates/agent-core/src/appdirs.rs:963`, `crates/agent-core/src/appdirs.rs:833` |
| The one-time sweep of the vacated install folder | Reached by handle from the folder it lives below (FR-145): the machine's `Program Files` for a per-Machine install; for a per-User one, the profile the system records for the step's own account, found by its SID, then `AppData\Local\Programs`. Each folder on the way is opened below the one above it, never through a link. The product files are deleted below the held folder, and the folder itself, when empty, through the held folder above it. A folder that is a link, or sits below one, is left as it is, with a line that names it. | `agents/roomlerd/src/install_cleanup.rs:308`, `agents/roomlerd/src/install_cleanup.rs:349` |
| The service logs of the cleanup step (`cleanup-legacy-install --target-flavour perUser`, run by hand) | Both segments' `service-logs` (the `roomler` app segment's and the retired one's, below `ProgramData\roomler`), FR-145: `ProgramData` held by handle, `roomler\<segment>` walked below it, never through a link, and `service-logs` removed bottom-up by handle through that walk (`HeldPath::remove_tree`). A link on the way or in the tree is never followed and never deleted: that tree stays, with a line that names the link, and the other segment's is still handled. | `agents/roomlerd/src/install_cleanup.rs:1112`, `agents/roomlerd/src/install_cleanup.rs:1160` |
| The per-user data trees of the cleanup step (`cleanup-legacy-install --target-flavour perMachine`, run by hand; the package's own custom action stops at the same-flavour check) | The step deletes the Scheduled Tasks of the account signed in to its session, and no other account's ([#3801](#what-the-per-user-arm-of-the-clean-up-removes-3801)): that account's `Roomler-<SID>`, and `Roomler` or the one under the retired name when their principal is that account, each ended before it is deleted, and then it stops that account's daemon still running ([#3885](#the-accounts-running-daemon-3885)). Then it removes the four data trees (the `roomler` app segment and the retired one, each under `AppData\Local` and `AppData\Roaming`) below the profile the system records for the account signed in to the step's session (`plan_per_user_removal`). FR-145: that account is told by its SID, from the session's user and domain names (`session_account_sid`: `WTSQuerySessionInformationW`, then `LookupAccountNameW`, a user account only), and its profile is `ProfileList\<SID>` (`profile_of_account`), never a folder named after the user. Each tree is reached by handle from that profile, each folder on the way opened below the one above it and never through a link, and removed bottom-up by handle through the walk that checked it (`remove_per_user_trees`). A link on the way or in a tree is never followed and never deleted: that tree is left in place with a line that names the link, and the other trees are still handled. When the step cannot read the SID of the account it runs as, or runs on the service account, which `is_service_account` names as the pin does, it looks up no profile and removes no tree, the Scheduled Task clean-up still runs, and its line says both. With nobody signed in to its session, or an account it cannot tell, it removes no tree and no task; when the system records no profile for that account, it removes no tree. Its lines say which. | `agents/roomlerd/src/install_cleanup.rs:233`, `agents/roomlerd/src/install_cleanup.rs:446`, `agents/roomlerd/src/service/user_task.rs:399`, `agents/roomlerd/src/install_cleanup.rs:550`, `agents/roomlerd/src/install_cleanup.rs:990`, `agents/roomlerd/src/install_cleanup.rs:1042`, `agents/roomlerd/src/system_context/user_profile.rs:62`, `crates/agent-core/src/appdirs.rs:452`, `crates/agent-core/src/appdirs.rs:514` |

**Which tree an account's folders are in (#3747).** An account's tree is the one that holds its
config folder: the NEW one when it holds one, else the OLD one when it holds one. Only when
neither tree holds a config folder do the local data folders decide, the NEW one first; with none
of the four, the NEW tree, as on a fresh install (`segment_of`,
`crates/agent-core/src/appdirs.rs:61`). A process takes this choice once, at its first folder
lookup, and uses it for every per-user folder (`use_old_segment`,
`crates/agent-core/src/appdirs.rs:367`). A path into another account's profile follows that
account's tree by the same rule, through one helper (`segment_in_profile`,
`crates/agent-core/src/appdirs.rs:896`): the SystemContext worker's keep-busy store in the
signed-in person's local data (`data_local_dir_in_profile`,
`crates/agent-core/src/appdirs.rs:851`, called from `agents/roomlerd/src/keep_busy/state.rs:215`)
and the service host's read of the console user's config (`config_dir_in_profile`,
`crates/agent-core/src/appdirs.rs:878`, called from
`agents/roomlerd/src/companion/launch_once.rs:566`). On macOS the config and data folders are one
folder, so the two cannot disagree (`macos_config_dir_in_home`,
`crates/agent-core/src/appdirs.rs:402`). The machine folder has a rule of its own: the NEW folder
if it exists, else the OLD one (`machine_global_dir`, `crates/agent-core/src/appdirs.rs:812`).
<!-- RETIRED-NAME-ANCHOR(6): the machine folder an install before rc.194 made; the agent reads it for as long as it alone is there (FR-145 D7). Named so an operator knows which folder such a device uses. -->
**How the folder move runs.** It runs when `roomlerd` starts, before logging starts and before
anything asks for one of its folders (`agents/roomlerd/src/app.rs:1623`), and not while the
desktop companion runs (`crates/agent-core/src/appdirs.rs:970`). The per-user pairs are the
config folder, then the Roaming data, then the Local data (on Linux the config, then the data; on
macOS one folder). The Windows machine folder is not moved (FR-145 P3b): the agent uses
`%ProgramData%\roomler\roomler-agent` for as long as it is there and `%ProgramData%\roomler\roomler`
is not (`resolve_machine_global`, `crates/agent-core/src/appdirs.rs:833`). Whether the pairs move is
decided for all of them before any moves: none moves when a folder of a pair with a legacy folder
lies outside its root (the profile) or is reached through a link below it (`kept_in_place`,
`crates/agent-core/src/appdirs.rs:1159`). They then move in that order (`migrate_dirs_within`,
`crates/agent-core/src/appdirs.rs:1192`):

- The first pair, which holds `config.toml`, moves by one rename or not at all. One whose NEW
  folder is already there is left in place, and the move goes on
  (`crates/agent-core/src/appdirs.rs:1257`). When the config pair's move fails, there is no NEW
  config folder, nothing after it moves, the daemon reads its config from the OLD tree, and the
  next start tries again. The empty `%APPDATA%\roomler\roomler` made for the rename can stay:
  which tree is used is decided by the config folders, and by the local data folders only where
  neither tree holds a config folder (`crates/agent-core/src/appdirs.rs:61`).
- A data pair converges (#3746; macOS has none). Its folder moves by one rename when the NEW
  folder is not there. When the NEW folder is there (an earlier start's logging makes one after
  a failed move), or the system refuses the rename, the OLD folder is merged into the NEW one
  entry by entry and removed once it is empty (`migrate_children`,
  `crates/agent-core/src/appdirs.rs:1465`). A data pair whose merge leaves an entry behind stops
  nothing: the next pair still moves (`crates/agent-core/src/appdirs.rs:1208`).
- A name both folders hold is settled by one rule (`settle`,
  `crates/agent-core/src/appdirs.rs:1801`). A folder both hold is merged by the same rule, entry
  by entry. Anything else (two files, a link, a file and a folder) keeps the copy modified last
  under the name, and the other copy beside it as `<name>.older`, or `.older-2`, `.older-3` and
  on when that name is taken (`put_beside`, `crates/agent-core/src/appdirs.rs:1886`). With equal
  times, or a time that cannot be read, the NEW folder's copy keeps the name. The newer copy
  wins because the tree a copy sits in does not say which one is live: a device whose config
  stayed in the OLD tree writes its state there (#3747). The update marker's age is what it says
  (`recent_update_attempt_at`, `agents/roomlerd/src/updater.rs:299`), the newest install record
  is the one its reader takes (`newest_record_path`, `agents/roomlerd/src/post_install.rs:349`),
  and the host-mute, privacy-curtain and keep-busy files hold the latest state. A move keeps a
  file's modification time. Of two fragments of one day's log both are kept: a kept-beside log
  ages out with the logs (`prune_old_logs_at`, `crates/agent-core/src/logging.rs:1201`), and the
  log fetch never takes one for the current log (`agents/roomlerd/src/logs_fetch.rs:67`,
  `crates/agent-core/src/appdirs.rs:1582`).
- Nothing is overwritten or deleted. A file or a link moves only onto a free name
  (`rename_no_replace`: `crates/agent-core/src/appdirs.rs:1916` on Windows, `:1946` on Linux),
  a link moves as itself and is never followed, and a folder is removed only when it is empty.
- The move ends in one of two states: everything in the NEW folder and the OLD folder gone, or an
  entry the system would not move (on Windows, a file another process holds open without delete
  sharing) left in the OLD folder, named in the note and moved at the next start. Either way
  nothing is lost.
- Two processes of one account can run the move at once (the service host's children on the
  service account, or two of a person's processes), and the merge stays correct while the other
  one runs: an entry already gone was moved by the other process, a folder it has just made is
  merged into, and no rename replaces a file. A process that started on the OLD tree keeps
  writing there until it restarts, and the next start merges what it wrote.
- A process that runs elevated from a split token does not run the merge: the account's own
  daemon, which runs unelevated, merges at its next start, so the merge never runs above the
  integrity level of the folder owner's own processes. When the token cannot be read, the merge
  is left too (`DataMerge`, `crates/agent-core/src/appdirs.rs:1533`;
  `agents/roomlerd/src/app.rs:8012`). A data folder whose NEW folder is not there still moves by
  one rename.
- Every run writes a note that names what it moved, what it kept beside, and what it left for
  the next start (`crates/agent-core/src/appdirs.rs:1646`).

**The rule for a service's `Environment` entry.** A variable that this pin sets, named in a
service's `Environment` value, is replaced for the service account by the folder the system
names: a daemon on the service account takes its folders from the system whatever its service
entry says. A process on any other account keeps what its entry gives it.

**The gate.** A source test, `folder_gate::only_appdirs_reads_a_folder_variable`
(`crates/agent-core/src/folder_gate.rs:1308`), holds the daemon's code to this: a read of a
folder variable outside `appdirs.rs` carries a row that says why it is there. Whatever the
test's name says, `appdirs.rs` is not the only reader: Windows has a few reads outside it, and
Linux and macOS have many, of `HOME`, the XDG folder variables and the lookups that read them.

It scans every package of this repository that `roomlerd` links, so a crate is scanned the day
it is linked. It takes them from the link graph with no network:
`cargo metadata --no-deps --offline` reads the workspace members' manifests, and `Cargo.lock`
gives the edges through the packages that are not members (`Graph::read`,
`crates/agent-core/src/folder_gate.rs:1840`). In each package it reads the files its library
compiles, and the daemon's binary too, through every `mod` the build keeps
(`crates/agent-core/src/folder_gate.rs:1168`), once as a Windows, once as a Linux and once as a
macOS non-test build (`crates/agent-core/src/folder_gate.rs:369`). A `mod` whose file is moved
by `#[path]`, or by a `cfg_attr` that applies one, fails the gate, which does not follow it
(`moves_file`, `crates/agent-core/src/folder_gate.rs:1125`, refused at
`crates/agent-core/src/folder_gate.rs:1147-1151`). The vendored forks are linked and not
scanned, and each is listed with the reason (`crates/agent-core/src/folder_gate.rs:1804`);
`the_scan_is_what_roomlerd_links` (`crates/agent-core/src/folder_gate.rs:1976`) fails on a
linked package of this repository that is neither scanned nor listed.

A function, `const`, `static` or macro outside `appdirs.rs` counts as a read when it reads the
environment and names a folder variable of the build it is read as
(`crates/agent-core/src/folder_gate.rs:373`):

- on Windows, `ProgramData`, `ALLUSERSPROFILE`, `ProgramFiles`, `ProgramW6432`,
  `ProgramFiles(x86)`, `APPDATA`, `LOCALAPPDATA`, `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`,
  `TEMP`, `TMP`, `OneDrive`, `OneDriveCommercial` or `OneDriveConsumer`, in any case
  (`crates/agent-core/src/folder_gate.rs:67`);
- on Linux and macOS, `HOME`, or a name that starts with `XDG_` and ends in `_HOME`, `_DIR` or
  `_DIRS` (`XDG_CONFIG_HOME`, `XDG_RUNTIME_DIR`, `XDG_DATA_DIRS`, the `XDG_*_DIR` user
  folders), as written (`crates/agent-core/src/folder_gate.rs:99`). `XDG_` alone, the prefix a
  walk of the environment filters by, stands for all of them. `XDG_CURRENT_DESKTOP`,
  `XDG_SESSION_TYPE` and the other XDG names name no folder, and they are not counted
  (`crates/agent-core/src/folder_gate.rs:93-95`).

Each of these shapes counts:

- a read through `std::env`'s `var`, `var_os`, `vars` or `vars_os`, a renamed import too
  (`crates/agent-core/src/folder_gate.rs:112`);
- a read through a system call such as `GetEnvironmentVariableW`, `ExpandEnvironmentStringsW`
  or `getenv` (`crates/agent-core/src/folder_gate.rs:116`);
- a call of a helper of the scanned code that reads by a name its caller gives it
  (`crates/agent-core/src/folder_gate.rs:584`);
- the name in a literal, alone or inside a longer string such as `%APPDATA%\roomler` or
  `$HOME/.config` (`TEMP` and `TMP` inside a longer string only as `%TEMP%` or `$env:TEMP`,
  `crates/agent-core/src/folder_gate.rs:634`);
- the name in a macro's arguments (`crates/agent-core/src/folder_gate.rs:692`);
- the name held by a `const` or `static` (`crates/agent-core/src/folder_gate.rs:586`).

Two lookups count as a read on their own. A call of `std::env::home_dir`, by its path, imported
or renamed (`crates/agent-core/src/folder_gate.rs:562`), counts on every build: it takes `HOME`
on Linux and macOS and `USERPROFILE` on Windows (`crates/agent-core/src/folder_gate.rs:106-108`).
A `directories` lookup (`ProjectDirs`, `BaseDirs`, `UserDirs`), which takes its folders from
`HOME` and the XDG variables, counts on Linux and macOS
(`crates/agent-core/src/folder_gate.rs:131`); on Windows `directories` asks the system for the
folders, so there it is no read (`crates/agent-core/src/folder_gate.rs:1051-1058`).
`the_gate_sees_what_it_is_for` (`crates/agent-core/src/folder_gate.rs:1444`) holds a case for
each shape, `std::env::home_dir` on Windows among them
(`crates/agent-core/src/folder_gate.rs:1757-1765`), and cases for names that are no read, such
as `XDG_CURRENT_DESKTOP` and `HOME` on Windows (`crates/agent-core/src/folder_gate.rs:1604-1610`).

Every read outside `appdirs.rs` has a row for each build that flags it
(`crates/agent-core/src/folder_gate.rs:159`), of one of two kinds
(`crates/agent-core/src/folder_gate.rs:138`). A **right** row says why the read is right where
it is. A **tracked** row says that the read is not right for an entry point it names, with the
platform, the account that runs that entry point and the folder the read returns there, and it
names the issue that removes it. A row also names the reads it covers: the set of folder
variables and lookups its function reads on that build
(`crates/agent-core/src/folder_gate.rs:147-156`), the functions of one name in one file counted
together (`crates/agent-core/src/folder_gate.rs:1222-1227`). The gate compares the two sets
(`crates/agent-core/src/folder_gate.rs:1238-1253`): a read of a variable or lookup the row does
not name fails, added beside the row's or in place of one of them, and so does a name of the
row that the function no longer reads; a second read of a variable the function already reads
changes nothing. A row whose function reads none of them any more fails as stale, of either
kind (`crates/agent-core/src/folder_gate.rs:1272`). A function has one row for a build: a second
row for it, of either kind, fails (`crates/agent-core/src/folder_gate.rs:1255-1262`). Every run
prints how many tracked rows there are and the issues they name
(`crates/agent-core/src/folder_gate.rs:1329`), so the number is in the log of every run.

The gate does not see a helper called with method syntax, a helper of a helper (a function that
passes the name its caller gives it on to a helper), a helper outside the scanned code, or a
name put together at run time (`crates/agent-core/src/folder_gate.rs:52-56`). It does not count
`std::env::temp_dir()` either, though that takes the temp folder from the environment
(`crates/agent-core/src/folder_gate.rs:1611-1612`).

## Linux

```bash
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --token <enrollment-jwt> [--server https://roomler.ai] [--name lab-1]

# or pair in the browser instead of pasting a token (FR-129 A4):
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --pair [--pair-org <org-slug>] [--server https://roomler.ai] [--name lab-1]
```

- Installs the `.deb` (x86_64 **and** arm64) or tarball, verifies SHA-256,
  enrolls, and enables a **systemd user unit** (`roomler.service` →
  `systemctl --user enable --now`).
- **It updates itself unattended, per-user or `--system`.** A per-user daemon
  runs as you and cannot write `/usr`, so for a per-user install `install.sh`
  also enables a **root update helper**, and so does the `.deb` itself however
  it is installed (apt, the Software app, `dpkg -i`). `roomler-update.service`
  is woken by `roomler-update.timer` (5 min after boot, or at once when the
  install turns it on, then every 6 h) and by `roomler-update.path` (the file
  a pushed update touches). It checks, verifies and installs as root, and the
  daemon then restarts onto the new binary once nothing it serves would be cut
  (FR-96). On a system install the helper steps aside: that root daemon
  installs its own updates.
  - The helper is enabled only when the installed release's daemon steps aside
    for it (`roomlerd update-helper --capabilities` lists `step-aside`).
  - `--system` turns it off: that root daemon installs its own updates, and two
    updaters must never race.
  - Opt out with `/etc/roomler/disable-auto-update`, on a per-user and a
    system install alike. The update helper reads it on every run, and a
    system install's root daemon reads it at its start (#2901: before that
    it read only `auto_update`, so a system install frozen this way kept
    updating itself). `auto_update = false` also turns one daemon's own
    updater off.
  - A re-run of `install.sh` restarts the running daemon only when nothing
    else will: when it is too old to restart itself onto a new version, or
    when the re-run just turned the helper on, since the daemon decides at its
    start who installs its updates.
  - Details: [linux-self-update.md](linux-self-update.md#the-update-half-of-a-per-user-install-fr-96).
- ⚠️ The user unit is **sandboxed** (`ProtectSystem=strict`,
  `ProtectHome=read-only`). The daemon can write only these:
  - its own config and data folders;
  - the runtime dir (`%t`), which holds the single-instance lock and the
    LocalAPI socket;
  - `~/.local/state/roomler`, the portal's restore token, created 0700 by an
    unsandboxed `ExecStartPre=-+` (a failure costs one prompt per session, never the start);
  - `~/Downloads` (incoming files) and `~/Videos` (screen recordings, FR-85 P2c).

  Every `ReadWritePaths=` entry that may be missing carries systemd's `-`
  prefix. Without it a missing path fails the whole unit with `226/NAMESPACE`,
  and until P2c the pre-rename folders listed there without it kept the unit
  from starting on any host that never ran the pre-rename agent, wherever the
  sandbox applies. CI starts a unit with these sandbox lines on a fresh runner
  (`ci.yml`, "The Linux user unit's sandbox").
- ⚠️ **The unit stops with the graphical session, and the session starts it
  again** (`PartOf=` plus `WantedBy=graphical-session.target`, FR-93 P5,
  #2144). Until then only `default.target` wanted it, so wherever the user's
  systemd manager outlived a logout — a lingering user (the headless recipe in
  `README.Debian`), an SSH login still open — the daemon stopped at the logout
  and the next login never started it: the device stayed offline until a reboot
  (measured on the FR-93 lab's GNOME 50 per-user guest, 0.4.132). A daemon
  enabled before the fix enables itself again once at start
  (`service.rs`, `repair_session_wants_at_start`; kill switch
  `ROOMLERD_UNIT_REPAIR=0`), through `systemctl --user enable`: the sandbox
  leaves `~/.config/systemd/user` read-only to the daemon itself.
- ⚠️ **Until #1997 the per-user daemon could not start wherever the sandbox
  applies**, Fedora among them: it restarted every 5 s with `acquiring
  single-instance lock` … `Read-only file system`, because `%t` was not
  writable. The P2c cell could not see it: a system unit's `%t` is
  `/run`, and its oneshot never takes the lock. A second cell ("…where its
  user manager sandboxes it") starts the shipped unit under the runner's own
  user manager, with AppArmor's user-namespace restriction lifted (Fedora's
  configuration). It fails unless the daemon ran in its own mount namespace,
  then waits for the LocalAPI socket. ⚠️ Not `StateDirectory=`: on systemd 255
  it took the existing `~/.config/roomler` for its own pre-XDG-state location
  and symlinked `~/.local/state/roomler` to it.
- ⚠️ **The sandbox is best-effort for a user unit.** A user manager applies
  it only inside an unprivileged user namespace in which it may mount, and
  otherwise runs the unit with **no sandbox at all** (home fully writable,
  `ProtectSystem` off), in one of two ways:
  - it cannot create the namespace: systemd logs `Failed to set up user
    namespacing for unprivileged user, ignoring` (measured on systemd 255
    with `user.max_user_namespaces=0`: the unit that fails `226/NAMESPACE`
    with namespaces allowed starts, and writes `~/Videos`);
  - it creates one but may not mount in it: **default Ubuntu 24.04**, whose
    AppArmor restricts unprivileged user namespaces
    (`kernel.apparmor_restrict_unprivileged_userns=1`). systemd skips the
    mounts at debug level, so no journal line shows it. Field-verified on a
    fresh 24.04 vmtest guest (kernel 6.8, systemd 255): the running daemon's
    user namespace differs from the session's but its **mount** namespace is
    the same, `/home` has no read-only remount, and the unit started without
    the pre-rename folders.

  🔑 To tell which a host got, compare `readlink /proc/self/ns/mnt` with the
  daemon's `/proc/<pid>/ns/mnt` (the same means unsandboxed); the journal
  cannot say. The root system unit (`roomlerd.service`) has no sandbox
  either way.
- `--role tunnel` installs just the CLI (tarball or `.deb`).
- **The system service from the CLI** (FR-97 P6c): `sudo roomlerd service install --as-service` (alias
  `--system`) enables `roomlerd.service`, the root unit `install.sh --system` uses, after the fact. It refuses
  until `/etc/roomler/config.toml` exists (`sudo roomlerd --config /etc/roomler/config.toml enroll …`): without
  a config the unit would restart every 5 s. It warns when a per-user daemon also runs (one daemon per machine),
  and it leaves the update helper alone, because the helper steps aside by itself while the system unit is
  enabled. `service uninstall|status|start|stop --as-service` complete it; uninstall keeps the config
  (`agents/roomlerd/src/service.rs`, `pub mod system`).
- Useful flags: `--download-only`, `--no-enroll`; and `--uninstall
  [--keep-config]` removes it all again ([below](#uninstall-every-platform)).
- Headless servers: the daemon's virtual-desktop mode gives the machine a
  display, so "Connect" drops you into a live console.
- Design notes for the tarball/self-update path: [linux-self-update.md](linux-self-update.md).

### What the script says it installed (#3881)

A daemon install, on Linux and on a Mac, names the release its download came from and, at the end,
what the installed daemon reports. Both lines are information for the person and for the labs that
read this output. Neither is a verification, and neither changes a command the script runs or its
exit code (`scripts/install.sh:2288-2367`):

```text
==> resolving the latest roomlerd release from https://roomler.ai
==> host: linux/x86_64, installing the .deb
==> release named by the server's feed: agent-v0.4.221
==> downloading roomlerd.deb
==> sha256 verified: roomlerd.deb
…
==> installed daemon's own --version: 0.4.221
==> done.
```

| Line | What it says | When its source cannot be read |
|---|---|---|
| `release named by the server's feed: <tag>` (`name_release`, called at `:727` on Linux and `:897` on a Mac) | the tag of the release that holds the file the script downloads. The script takes the first matching file over the whole feed, so when the newest release lacks this host's file, the download comes from an older release, and that one is named | `unreadable (empty, over 64 characters, or outside A-Z a-z 0-9 . _ + -)` |
| `installed daemon's own --version: <v>` (`report_installed_version`, `:2337`, called at `:2429`) | the first line of the daemon's `--version`, without its `roomlerd ` prefix; `none (download-only installs nothing)` on a `--download-only` run | `no answer (<binary> --version exited <rc>)`, `no answer (<binary> --version printed nothing)`, or the `unreadable (…)` words above |
| `NOTE: the installed daemon's <v> differs from the release this script resolved, <tag>` | printed only when both are readable and the tag without `agent-v` is not `<v>` | not printed |

What the feed or the binary says is printed only when it fits the alphabet `A-Z a-z 0-9 . _ + -` and
64 characters (`fits_alphabet`, `:2294`), so a tag cannot carry terminal control onto the screen. The
tag is read from the line its release object starts on, which begins with `"tag_name"` as the server
writes it; any other shape reads as unreadable, never as another release's tag. The tunnel role prints
neither line: its CLI names itself after an install (`installed: roomler <v>`, `:1526`).

`scripts/install-sh-output-check.sh` pipes the real script into the shell as the one-liner does, under
dash, bash 5 and bash 3.2 (macOS's `/bin/sh`), both bashes in POSIX mode, against stand-ins for the
feed, the downloads, `sudo`, `dscl` and the daemon. It checks every line above, that no control byte but newline
and tab reaches the output, and that each case runs the commands `scripts/install-sh-output-check.calls`
records for its mode. CI runs it in the "macOS post-install roads" job (`.github/workflows/ci.yml:3318-3329`).
Since #3931 it also runs every mode with every stand-in reading its stdin on every call, under dash
with the script padded so that one of dash's 8 KiB reads ends inside the main block (from the
`# ─── main ─` line to the end), and with the script cut short at sampled lines above the main block,
at every line of it and at every byte of the last line. It checks the script's shape as well (the next section).

### Nothing the script starts reads the piped script (#3931)

`curl … | sh` makes the script the shell's stdin. The shell reads it as it goes: bash one byte at a
time, dash 8 KiB at a time. Any command the script started that read its stdin (`installer -pkg`,
`dpkg` asking about a configuration file, one of our own binaries) took the lines the shell had not
read yet, and the shell carried on without them, often to exit 0 with half an install behind it.
Four fixes put `</dev/null` on the calls each one named (#3917, #3924, #3930, #3926), 18 lines by
the time of #3931, and the next new call would have had the script on its stdin again. Since #3931 the
script's shape guards every call:

```mermaid
flowchart TD
    A["the shell reads the header's comments"] --> B["it reads main() { … }<br/>to the closing brace:<br/>a definition, nothing runs"]
    B --> C["it reads the last line, main #quot;$@#quot;,<br/>and calls main"]
    C --> D["main's first statement:<br/>exec &lt;/dev/null"]
    D --> E["every command main starts<br/>reads an end of file on stdin"]
    E --> F["main ends with exit"]
```

| Rule | Where | Why |
|---|---|---|
| The whole script, below the header's comments, is one function, `main` | `scripts/install.sh:94` to `:2291` | the shell has read every byte before the first command runs |
| Its first statement is `exec </dev/null` | `:94` | what it starts reads an end of file in every mode: piped, from a file (where stdin would be the person's keystrokes) and from the wizard |
| The last line, `main "$@"`, is its only call, and nothing follows it | `:2292` | dash runs bytes that arrive in the same read as the call, and any shell runs them from a file |
| Its last statement is `exit` | `:2290` | a byte after the last line never runs, whatever path `main` takes |
| `main` is called as a plain command | `:2292` | `main \|\| …`, `if main` and `! main` each turn `set -e` off for the whole script |

What the script asks a person goes to the terminal device, never to stdin: `sudo` asks for its
password there, and so does the pairing's *"Join …?"* (see [Pairing from a terminal](#pairing-from-a-terminal)).
The body is not indented, on purpose: no line moved when the function was made, so every
`file:line` anchor into the script held.

A download cut short installs nothing. The shell parses the whole function before it runs any of
it, so a script cut inside `main` stops on a syntax error (exit 2), and a script cut before the call
never calls it. The harness pipes each cut it makes, checks that no installing, enrolling or removing
command ran, and prints the exit code. Under dash, bash 5 and bash 3.2 alike:

| Cut after | Exit code |
|---|---|
| a header comment (line 1 to 93), or the closing brace | 0, and nothing is printed |
| any line of `main` | 2: a syntax error, because the brace never closes |
| `m`, `ma` or `mai`, part of the call | 127: command not found |
| `main` or `main `, the call without its arguments | 1: the usage, because no `--role` was given |
| `main "` to `main "$@`, the call cut inside its quotes | 2 |
| `main "$@"` without its newline | the complete run |

The first row is the only cut that ends silently with 0. curl reports its own failure on stderr,
and with `set -o pipefail` (bash, zsh) the pipeline's status is curl's.

### What a bare host needs (#3204)

The daemon's `.deb` has to start on a host with nothing on it: a bare server, a
container, a cluster node. FFmpeg, libvpx and libva ride in the package, so
`depends` is short (`agents/roomlerd/Cargo.toml:964`), and every name in it backs
a library the binary links directly:

| `Depends` | Why it reads this way |
|---|---|
| `libasound2t64 (>= 1.0.29) \| libasound2 (>= 1.0.29)` | ALSA, for the Opus system-audio track. The binary binds its symbols at load, so it must be the real library. See below |
| `libssl3t64 (>= 3.0.0) \| libssl3 (>= 3.0.0)` | `libssl.so.3` and `libcrypto.so.3`. The first name is Ubuntu 24.04's and Debian 13's, the second Ubuntu 22.04's and Debian 12's. Debian 12's base image has neither |
| `libc6`, `libxcb1`, `libxcb-shm0`, `libxcb-randr0` | One name on every release we support |

⚠️ **The ALSA line looks over-specified, and every part of it is load-bearing.** From
Ubuntu 24.04 and Debian 13 the library is `libasound2t64`, and `libasound2` is a
virtual name. Ubuntu's other provider of that name is `liboss4-salsa-asound2`, a
stub without the symbols the daemon binds: the package installs with exit 0, and
the daemon dies with `undefined symbol: snd_device_name_get_hint`. The real
packages' `Provides` carry a version and the stub's do not, so only a versioned
dependency refuses it. Measured on the released binary:

| Spelling | Fresh 24.04 | 24.04 with the stub already installed |
|---|---|---|
| `libasound2` (0.4.191 and earlier) | **the stub**: cannot start | stays on the stub: cannot start |
| `libasound2t64 \| libasound2` | the real library | **stays on the stub**: cannot start |
| `libasound2 (>= 1.0.29)` | the real library | **apt exits 100**, and `dpkg -i` plus `apt-get -f install` **removes the package** |
| `libasound2t64 (>= 1.0.29) \| libasound2 (>= 1.0.29)` | the real library | **replaced by the real library**, through apt, `install.sh` and the updater |

On Ubuntu 26.04 the stub provides `libasound2t64` as well, so an unversioned first
alternative is no better there. 1.0.29 is the floor `dpkg-shlibdeps` derives from
the binary's symbols.

Neither floor can strand a running daemon on the updater's offline `dpkg --install`
rung (`agents/roomlerd/src/updater.rs:2450-2452`), which is the reason libva and
`iproute2` stay out of `depends`. A host where the daemon runs already has the real
library and OpenSSL, because without them it cannot start. A healthy install
upgrades on every rung with no mirror reachable. A stub host stops on that rung, half-configured,
and loses nothing: its daemon could not start before either, so no updater runs
there, and re-running the install heals it.

**`install.sh` installs a `.deb` in two steps** (`deb_install`,
`scripts/install.sh:1746`), and the wizard's root half is the same code:

```mermaid
flowchart TD
    A["dpkg --force-confold -i pkg.deb"] -->|"the dependencies are here"| OK["installed, no mirror needed"]
    A -->|"one is missing: dpkg leaves the package half-configured"| B["apt-get update<br/>(a failure only warns)"]
    B --> C["apt-get install -y --fix-broken<br/>-o Dpkg::Options::=--force-confold pkg.deb"]
    C -->|resolved| OK
    C -->|"cannot fetch it"| F["exit 100, and the script stops.<br/>Nothing is removed, and what dpkg unpacked stays"]
```

Neither step asks anything. Both read `/dev/null` for stdin and hand dpkg `--force-confold`
(#3926), so a configuration file a person edited or deleted stays as they left it, with the
package's version beside it as `.dpkg-dist`. Only the companion's package ships one today, its
login start. The daemon's updater and the CLI's `self-update` follow the same rule
([linux-self-update.md](linux-self-update.md#every-package-install-keeps-an-edited-configuration-file-and-asks-nothing-3932)).

⚠️ **Never `apt-get -f install` with no package named.** When it cannot reach a
dependency it "fixes" the host by removing the package it was meant to finish, and
exits 0. Naming the package keeps it in apt's solution, so apt refuses instead.
`--fix-broken` has to stay as well: without it apt will not touch a package dpkg
left half-configured.

| State | `dpkg -i \|\| apt-get -f install -y` (until #3204) | `deb_install` |
|---|---|---|
| a fresh image, no package lists | **package removed**, exit 0 | fetches the lists and installs |
| a working daemon, nothing reachable, and a new package that wants something this host lacks | **daemon deleted**, exit 0 | exit 100, and the daemon still runs |
| Ubuntu 26.04 with the stub installed | **package removed**, exit 0 | replaces the stub and starts |

The companion takes the same two steps and comes off again if they fail, because a
half-configured companion blocks apt for the whole host. The CLI's arm keeps
`apt-get -f install` on purpose: it checks the result and falls back to the tarball
(`scripts/install.sh:1480`, #2472).

**What checks all this.** `scripts/deb-bare-check.sh` installs the finished packages
on Ubuntu 22.04, 24.04 and 26.04 and Debian 12 and 13, with
`--no-install-recommends`, because a Recommends can carry a library a Depends forgot
(that is how `libssl3` hid on Debian 12: apt's default install started there, and
`install.sh`'s path did not). It installs them again through the real `install.sh`
on an image with no package lists. Then it starts what they ship: every library
resolves under `ldd`, and `roomlerd --version`, `roomler --version` and
`roomlerd encoder-smoke` run. The companion needs a display to get past `main`, so
the loader check is all a bare image can ask of it.

| Lane | What goes through it |
|---|---|
| `release-agent.yml`, `verify-linux-debs` (`.github/workflows/release-agent.yml:1325`) | The packages about to be published, x86_64 and aarch64. `release` needs it, so a package that fails here is never published |
| `deb-bare-image.yml` | A PR that changes what a package declares: the latest release's binaries under the checkout's control file, through the lane's own `cargo deb`. A control step proves the check still refuses agent-v0.4.190, for that reason. A container that cannot refresh its index from the mirror is not a package failure: it prints `MIRROR UNREACHABLE` and the script exits 3, while a package that does not start prints `DOES NOT START: <package>` and exits 1. In CI, `ci-apt.sh reach --containers` runs first, so a dead runner resolver fails over before any container starts ([build-caches.md](build-caches.md#5-how-apt-reaches-the-mirrors), #3710) |

⚠️ The lane's earlier "Verify the bundled agent loads" step proves the **bundle**,
not the package. Its package list is written by hand, so it named the real ALSA
library and passed while a bare 24.04 got the stub.

### The wizard on Linux (FR-129 B1)

The same `roomler-setup` wizard that installs the daemon on Windows installs it
on a Linux desktop, with two daemon cards — **this user only** (the systemd user
unit, the overlay through the userspace netstack) and **system service** (the
root `roomlerd.service`, the TUN overlay, config at `/etc/roomler/config.toml` —
the terminal path's `--system`; the card preselected on a machine with nothing
installed, [FR-129 C1](#the-wizards-first-page-the-background-service-by-default-fr-129-c1)).
It is a GUI front
end to the **embedded `install.sh`**, never a second implementation of its steps
(`agents/roomler-setup/src/unix_daemon.rs`, `orchestrator_unix.rs`):

```mermaid
sequenceDiagram
    participant W as wizard (the person)
    participant P as polkit prompt
    participant R as install.sh --privileged-steps (root)
    participant U as install.sh --user-steps (the person)
    Note over W: system scope only: ask the root daemon which device it is, then enroll in-process → a 0600 file in a 0700 scratch dir
    W->>P: pkexec /bin/sh #lt;script#gt; --privileged-steps --role daemon --server … --name … --desktop [--system --config-from #lt;file#gt;]
    P-->>W: ONE password dialog (GNOME Shell / KDE)
    P->>R: as root, its stdout and stderr to files in the scratch dir
    R->>R: resolve · sha256 (REQUIRED) · deb_install / tarball · FR-96 helper · companion .deb/.rpm
    R->>R: --system: roomlerd adopt-enrollment folds the file into an existing config (#35;2338), then enable or RESTART roomlerd.service
    R-->>W: lines tailed as written · exit 0 (file shredded) · before its first line: 126 = cancelled, 127 = no prompt → the terminal command · after it: the script's own exit
    Note over W: per-user scope: enroll in-process now, folded into ~/.config/roomler/config.toml, then make the unit's folders
    W->>U: /bin/sh #lt;script#gt; --user-steps --role daemon [--system]
    U->>U: systemctl --user enable --now roomler.service (restarted beside an enabled helper)
```

- **The wizard needs WebKitGTK 4.1.** The Fedora KDE lab image lacked it
  (`sudo dnf install webkit2gtk4.1`). On Debian and Ubuntu the package is
  `libwebkit2gtk-4.1-0`. Its import table names `libwebkit2gtk-4.1.so.0` before
  `libsoup-3.0.so.0` and `libjavascriptcoregtk-4.1.so.0`, so without the package a
  terminal start stops at `error while loading shared libraries:
  libwebkit2gtk-4.1.so.0`, before any window, and exits 127. Opened from the file
  manager it shows nothing at all: the line goes only to the journal. Read on an
  Ubuntu 24.04 desktop with the package removed (#3202); the stock desktop has it,
  through `ubuntu-desktop-minimal`. Since #3202 every place a person gets
  it says so: the Linux download block in the add-device dialog and on both
  homepages (`LINUX_WIZARD_NEEDS`, `ui/src/utils/enrollCommands.ts`), the public
  Linux install page, and the tarball's `README.md`
  (`agents/roomler-setup/README-linux.md`), with the one-line install as the way
  that needs nothing first.
- **Two CPUs, two downloads.** `/api/setup/linux` is the x86_64 wizard and
  `/api/setup/linux-aarch64` the ARM64 one (`normalise_platform`,
  `crates/modules/fleet/src/setup_release.rs`). A browser can't be trusted to say
  which CPU it runs on, because Chromium's Linux user agent always reads x86_64.
  So since #3247 item 13 each place that offers the Linux wizard also links the
  ARM64 one (`LINUX_ARM64_LABEL`, the same file).
- **The cards appear only when the chosen server says so**: the wizard reads
  `GET /api/setup/features` and shows the Linux cards on a JSON
  `wizard_linux_daemon: true`, or on `wizard_unix_daemon: true`, which a server
  from before the per-OS split (B1-s2) sends for both OSes, and on nothing
  else — a 404 (an older server), a 503, a timeout, a string `"true"` all mean
  the tunnel-client card alone (`ROOMLER__SETUP__WIZARD_LINUX_DAEMON`, default
  off; the legacy `ROOMLER__SETUP__WIZARD_UNIX_DAEMON` turns Linux and macOS
  on together). One helper decides it for the Welcome cards, the Server page
  and the pipeline (`SetupFeatures::daemon_offered`,
  `agents/roomler-setup/src/features.rs:95-101`). The server is picked after the role, so the
  Server page asks again when the URL changes and the pipeline once more before
  it installs.
- **On production, both OSes since 2026-10-30 (22:33Z).** The deploy repo's
  `roomler2-config` ConfigMap sets the legacy
  `ROOMLER__SETUP__WIZARD_UNIX_DAEMON: "true"`, with a bump of the deployment's
  `roomler.ai/config-rev` annotation in the same change: the pods read the
  ConfigMap through `envFrom`, which does not roll them, and the annotation
  does. `GET /api/setup/features` answers every key `true`.
- **Taking one OS off** (the operator). Delete the legacy key and set the other
  OS's, `ROOMLER__SETUP__WIZARD_LINUX_DAEMON: "true"` to leave Linux on, with
  the same annotation bump. A wizard from `setup-v0.4.190` on reads its own OS's
  key and keeps its cards (field-measured 2026-10-31). A wizard released before
  the split reads only `wizard_unix_daemon`, which the server answers as Linux
  AND macOS, so it then shows no daemon card until it is downloaded again.
- **One prompt, through the desktop's own agent.** `pkexec` is launched from
  the wizard's process, which GNOME and Plasma put in the user manager; polkit
  resolves it to the seat session and GNOME Shell or `polkit-kde-agent` shows
  the dialog. `pkexec` strips `DISPLAY`, so the half cannot see a desktop:
  the wizard passes `--desktop`, because the companion is the device's consent
  prompt surface. Until the half prints its first line, exit **126** is the
  person's No ("cancelled", nothing installed) and **127** is "no prompt
  possible" (no agent in this session, `pkexec` absent, the password refused):
  the wizard then shows the identical half as `sudo /bin/sh …` for a terminal
  — no secret on it — waits for the person to say it ran, and checks the daemon
  is there. After that line every exit is the script's own: a step whose
  command is missing exits 127 too, and that is a failed step, never a reason
  to show the terminal command.
- **Cancel** while the dialog is up closes it, and nothing was installed. Once
  the password is accepted the half runs as root, and nothing the wizard does
  can stop it: a cancel then is reported, the half runs to its end, and the
  install stops there and says what the half left. The window does not close
  while the half runs, since the wizard's exit would remove the files the half
  is still using. **Retry** picks up where it stopped: a half that ran to its
  end is not run again (no second password), and a system scope is not enrolled
  twice with a token already spent.
- **A missing digest is an error here**, where the terminal path only warns:
  a GUI that elevated to root places nothing it cannot verify (AC12). A system
  scope has enrolled by then, so the refusal leaves an offline device row and a
  spent token on the server, and Retry reuses them.
- **The token never leaves the wizard's process** — not in argv, a URL or a
  line. A system scope enrolls *before* the prompt into a private file the half
  places root-owned 0600; the file is shredded once placed, kept for a Retry
  when the half failed (the single-use token is already spent, so the Retry
  reuses the enrollment), and shredded at the wizard's exit at the latest.
- **A reinstall keeps the device's settings (#2338).** The wizard folds the new
  enrollment into the config already at its path, as `roomlerd enroll` does;
  for the root config, which the person cannot read, the privileged half runs
  `roomlerd adopt-enrollment` as root. Only the Advanced boxes the person
  *touched* are written over an existing config. And because `systemctl enable
  --now` leaves an active unit as it is, the half **restarts** a running
  `roomlerd.service` onto the placed config.
  - An enrollment into **another organization** is added beside the primary
    one, and none of the Advanced boxes is written then
    ([every path's rule](#enrollment--what-every-path-does)); for the root
    config, `adopt-enrollment` applies that rule as root and says so.
  - A config there that **does not load** is not treated as absent: the wizard
    (or, for the root config, `adopt-enrollment`) says so, folds the enrollment
    into its last good copy (`config.toml.prev`) when that one loads, and keeps
    the damaged file as `config.toml.unreadable`.
  - `adopt-enrollment`'s **last line says what was at the target** (#3589). The
    outcome alone cannot: a target that was not there and one that was there
    and held no enrollment both end as a fresh primary, so the verb records what
    its merge-base read found and words only that arm from it. What is written
    and kept is the same on every row; only the words differ.

    | At the target | The last line says | Where |
    |---|---|---|
    | nothing | *"written fresh (no config was here)"* | `agents/roomlerd/src/app/adopt_line.rs:54` |
    | a config that loads and holds no enrollment | *"written into the config here, which held no enrollment (its settings kept)"* | `:55-57` |
    | a config that does not load, with no usable `.prev` | *"written fresh: the config here could not be read and had no usable last good copy (kept as …`.unreadable`)"* | `:58-65` |
    | a config that does not load, whose `.prev` loads and holds no enrollment | *"written into the config's last good copy, which held no enrollment (its settings kept); the config here could not be read (kept as …`.unreadable`)"* | `:66-73` |
    | Windows, the machine-global config, not private to its administrators (#3609) | *"written fresh: the config here was not private to this computer's administrators, so nothing of it was carried over"* | `:74-76` |
    | an enrolled config | the words it always had: refreshed, replaced, refreshed org, appended | `agents/roomlerd/src/app.rs:3367-3374` |

    The record is made where the read is matched
    (`agents/roomlerd/src/app.rs:3286-3316`) and the words are chosen at
    `:3366`. A copy that could not be kept says why instead of where, and the
    WARNING above it is unchanged.
  - A system scope's machine id is **derived from the host name** (the person
    cannot read the one in root's config). On a renamed host, or a VM cloned
    together with its config, the server therefore enrolls a **new device**: the
    old private-network key, which the old row still claims, is dropped so the
    mesh comes up on a fresh one, and the old device is named — remove it if it
    was this machine, keep it if it is the machine this one was cloned from.
- **The overlay on a per-user install** goes through the userspace netstack:
  the wizard writes `netstack_socks_port` (the first free port in 10800–10899)
  with `overlay_enabled`, since a per-user unit has no `CAP_NET_ADMIN` and
  joins nothing without it.
- **The per-user unit's folders exist before it starts.** The packaged unit
  lists `~/.config/roomler` and `~/.local/share/roomler` in `ReadWritePaths=`
  without `-`, and wherever the user manager applies that sandbox (Fedora's
  does; Ubuntu 24.04's skips its mounts) a missing one stops the unit with
  226/NAMESPACE, every 5 s. On the terminal path `roomlerd enroll` makes both;
  the wizard enrolls in its own process, so it makes them itself, from the same
  resolution as the config path (a pre-rename host keeps its legacy tree).
- Install trace: `install.method = wizard`, `scope = per-user` or `system`.

### Where a root daemon's config lives (rc.435)

A **root** daemon on Linux resolves `/etc/roomler/config.toml` — the path the
packaged `roomlerd.service` has always passed as `--config`. Non-root Linux
installs are untouched.

`appdirs::migrate_system_config()` moves a legacy
`/root/.config/roomler/config.toml` there once at startup, under the same rules
as the tree migration: **dest-absent only**, `rename`, **never deletes**, notes
logged at WARN after `logging::init`. The `.prev` sibling travels with it so no
credential-bearing copy is stranded.

`default_config_path()` resolves **`/etc` → profile → `/etc`**, so a host whose
migration has not run (or could not) keeps its identity instead of losing it.

⚠️ **This closes a real crash-loop class.** Hosts enrolled before the convention
ran on an orphan `roomlerd run` using the profile path, and died `no config
found` the first time systemd started them — `Restart=always` then looped. Hit on
buildhost, fleet-host-2 and the WSL sibling, the last from nothing but a
`dpkg -i`.

⚠️ **`systemctl is-active` reads `inactive` while such a host is perfectly
healthy** — the live daemon is an unmanaged orphan. Check `pgrep -x roomlerd` and
`roomler peers`, and never "restart to fix" on that basis.

⚠️ The per-host `roomlerd.service.d/config-path.conf` drop-ins used as the stopgap
are unnecessary from rc.435 and should be removed.

### The desktop user and a root daemon (FR-27 P11)

A root daemon's own socket, `/var/run/roomler/roomler.sock`, is root-only. So
`sudo roomler …` is how you administer it, and before P11 a plain `roomler …` as the
desktop user failed with `Permission denied (os error 13)`.

From P11 the daemon also gives the person at the seat a **person socket** in their
runtime dir: `/run/user/<uid>/roomler.sock`, 0600 and theirs. Their companion uses
it, which is how a system install gets its "Being viewed by …" banner, its
Disconnect and its consent prompt. As that user:
- `roomler status` answers. Its `mode` line names the account the daemon runs as:
  `service (root)` here, `service (per-user)` for a per-user install
  (`service (SYSTEM)` on Windows). `status --json` carries the same fact as
  `"privileged"`. An older daemon reports no account: a new CLI then prints a
  bare `service`, an older one `service (SYSTEM)` for every install;
- `roomler devices` answers too (FR-97 P2g): the devices this machine's private
  network reaches, as the companion's Devices page shows them. So does `roomler
  peers` (P2h), the links to them, without any endpoint (`sudo roomler peers` has those);
- `roomler record start|stop|status|ls|rm` answers (FR-85 P2e), and so does the
  companion's Recordings view. The recorder runs as that user, into their folder.
  Choosing the folder stays `sudo roomler config set`, pending a check of the folder
  each time a recording starts;
- `roomler config ls` answers too (#2871, design A): every key, the ones the daemon
  will not set over this socket marked `(an administrator's)`; and `roomler config set`
  changes exactly the keys that are the person at the device's own call — where
  incoming files land, whether a controller may record, what a remote session may use,
  privacy mode, lock on end, display match, the browser check, external access
  (`localapi::CONSOLE_PERSON_KEYS`, `crates/localapi/src/lib.rs:3683`). The
  device-owned switches — `exec_enabled`, `ssh_enabled`, `remote_config_enabled` — the
  overlay, SSH, the updater and the recordings folder are refused by name: `sudo
  roomler config set <key> <value>`. The companion's Device configuration page shows
  the same rows, the refused ones read-only;
- the companion's Overview shows what the device can encode (#3831): the probe's cached
  matrix, read-only. A daemon up to 0.4.222 refuses it on this socket, and a newer companion
  then says the encoders are shown to the device's administrator;
- anything else administrative (`flows`, routes, `rc password`, …) is refused with a
  pointer to `sudo roomler …`.

The socket follows the person signed in at the machine's own screen (logind's `seat0`),
so there is none over SSH or a remote desktop, or at the login screen. The daemon's log
says when it comes up and goes down, at INFO under every shipped `RUST_LOG` (#1928):
`localapi: person-at-the-device socket up (FR-27 P11)`, with its path and the
person's uid, and `localapi: person-at-the-device socket down`. Turn it off with
`ROOMLERD_PERSON_SOCKET=0` in a `roomlerd.service` drop-in. Details: [`desktop-companion.md`](desktop-companion.md) §12 and the
[security baseline](security-baseline.md) §4.

**Which socket a `roomler` command reaches (#3736).** Its own account's per-user socket
first, only when it has a runtime dir private to it (`$XDG_RUNTIME_DIR`, which a login
session sets), then the system socket. Each is kept only when its own account or root
serves it. So `sudo roomler …`, a cron job and a system service, which have no runtime
dir, go straight to `/var/run/roomler/roomler.sock`. On a **per-user** install the
daemon's socket is that runtime dir's, and a command run without one (cron, `su`)
answers `roomler daemon not running` with a note naming `XDG_RUNTIME_DIR`: run it with
`XDG_RUNTIME_DIR=/run/user/$(id -u)`. Root's line names what it tried instead (#3937,
`not_running_words_for`, `crates/localapi/src/lib.rs:5213`): `sudo roomler status` on
such a host answers that there is no socket at `/var/run/roomler/roomler.sock`, the
system daemon's, and that a per-user daemon answers only its own account, without
`sudo`. It names the account `sudo` ran for when `SUDO_USER` holds a portable user
name, and no longer asks whether the service is started: on a per-user install the
system unit is disabled and has no config. A per-user daemon started without a private
runtime dir serves no LocalAPI at all and logs `localapi: not served: …` with the
reason.

### The companion's Device configuration on a system install (#2891, #2871)

The companion reaches the root daemon over that same person socket. Before #2871's
design A it served no configuration, so the Settings → Device configuration card
could neither list nor change the daemon's settings; #2891 made the card **say
so**, naming the daemon, its file (`/etc/roomler/config.toml`) and the
administrator's commands, where before it had taken the refusal for a daemon that
was down, fallen back to the per-user config path a system install does not have,
and shown "Could not load the configuration" with a Retry that never helped — and,
with a stale per-user file left by an earlier per-user install, would have read and
written a file no daemon reads. Since design A the socket serves the listing, and
the card shows the daemon's own rows: the ones that are the person at the
device's call — where incoming files land, whether a controller may record, what a
remote session may use, privacy mode, lock on end, display match, the browser check,
external access (`localapi::CONSOLE_PERSON_KEYS`) — are editable here, and the rest —
the device-owned gates (`exec_enabled`, `ssh_enabled`, `remote_config_enabled`), the
overlay, SSH, the updater, the recordings folder — show the daemon's value read-only, marked
"administrator's", with `sudo roomler config set <key> <value>`
([desktop-companion.md](desktop-companion.md) §5). Nothing on the person socket
sets those gates on a system install, as on a root-mode Mac ("Two configurations",
below). A daemon older than design A still refuses the listing, and the card still
shows the administrator's path in place of rows. A Linux **per-user** install and a
Windows machine-wide install are unaffected: there the daemon's socket admits the
signed-in user to those verbs, and the card edits as before.

## macOS

> **Requires macOS 15 (Sequoia) or later, on Apple silicon (arm64).** The
> `.pkg` enforces this itself. Below the floor, the installer refuses the
> package rather than install a daemon that cannot start. On a Mac that already
> runs Roomler, the root update helper's install fails, the Mac stays on the
> version it has, and the helper raises its usual notice ("Self-update to … failed
> … this Mac is still on …", with `/var/log/install.log` naming the OS
> requirement). The last release that installs on macOS 14 is **0.4.115**.
>
> Why 15: the `.pkg` bundles dylibs (Homebrew's libvpx and the vendored FFmpeg),
> and each carries its own minimum macOS. Homebrew no longer publishes a macOS 14
> build of libvpx, and GitHub retires its macOS 14 build runners in November
> 2026. The release job derives the installer gate, both bundles'
> `LSMinimumSystemVersion` and a build-time check of every shipped binary from
> one value, `MACOS_FLOOR` in `release-agent.yml`. A future runner move that
> raises a dylib's minimum fails the release instead of shipping a daemon that
> cannot start.

**The wizard on macOS (FR-129 B1)** installs the per-user half — the
LaunchAgent, screen sharing — through the same embedded `install.sh` halves as
on Linux, under one `osascript … with administrator privileges` dialog. The
AppleScript is a constant that takes the half's argv as *its* arguments and
quotes each with `quoted form of`, so nothing from the device name or the
server URL is ever interpolated into script source; a dismissed dialog
(`User canceled. (-128)`) reads as "cancelled", a failed shell command as its
own exit code. `do shell script` hands back nothing until the command has
finished, so the root shell writes its output to files the wizard tails as
they grow, and its exit status to a third. A cancel closes the dialog while it
is up; once the password is accepted, killing `osascript` would no longer stop
the root shell — `installer -pkg` would run on — so the wizard waits it out
and says so instead. The card appears only when the server's `wizard_macos_daemon`
switch is on (`ROOMLER__SETUP__WIZARD_MACOS_DAEMON`, or the legacy
`wizard_unix_daemon` for both OSes), independently of the Linux cards' switch.

**The root half from the wizard (FR-129 B2).** With "Join the overlay network"
ticked, which is the macOS default, the wizard adds the root half beside the
person's: the root LaunchDaemon that owns the overlay's utun, enrolled as a
device of its own named `<name>-daemon`. One approval delivers both tokens (the
pairing's `halves: 2`). On the paste path the box asks for a second token, and
each half counts as a device on the plan. The root half enrolls in the wizard's
process, before the one administrator dialog, into a 0600 file. `--config-from`
hands that file to the privileged half, which places it at
`/etc/roomler/config.toml`, or folds it into the config already there through
`roomlerd adopt-enrollment`. Its machine id comes from the hardware: the
platform UUID, and on a virtual Mac its `en0` address too, since a cloned VM
keeps the original's UUID. So a reinstall finds its row however the network has
renamed the Mac. Unticked, the wizard installs the per-user half alone. The
two privacy grants below remain the person's; the Done page says so. So the
wizard's Mac is two rows, where the one-liner's default is one (below); the
wizard's one-row form follows in FR-43's next phase.

**A Mac that is one row already gets nothing from the wizard (FR-141 P3).** Before
it offers the device install, the wizard asks the root daemon over the person
socket it serves the console user (`/var/run/roomler-person/<uid>.sock`), which
answers `status` (`crates/localapi/src/lib.rs:3895-3897`) with
`gui_worker.one_row` in it (`:553-578`). When the root daemon says one row, the
Welcome page says "This Mac is one device already", Continue stays off for every
device card, and pairing start and the install's preflight refuse with the same
words, so no token is asked for (`agents/roomler-setup/src/reinstall_guard.rs`).
Before the guard, a wizard run over a Mac the terminal had made one row left three
rows: the root half enrolled again under the hardware id, where the script had
used a derived one, and the person's half made a row that never came online
(FR-141 P0, cell M5). Only a socket root serves is believed, and the read is
bounded to 3 s. A Mac whose root daemon does not answer reads as before: unknown
is never one row. The tunnel client can still be installed. The server's
`wizard_reinstall_guard` turns the guard off; it is on by default, and the wizard
reads anything but a JSON `false` as on (`agents/roomler-setup/src/features.rs`).

The stop also says how to go on, in Terminal, naming only what works on that Mac:

| The Mac | The stop offers | Why |
|---|---|---|
| any one-row Mac | remove Roomler with `curl -fsSL <the chosen server>/api/setup/install.sh \| sh -s -- --uninstall` ([Uninstall](#uninstall-every-platform)), then start Setup again | the road to a fresh enrollment, for example after the row was deleted (launchd starts the daemon again after its exit 7, so the stop can still show); it names no layout, since what Setup installs then is its own form's choice |
| a Mac `sudo roomlerd one-row` made one row, while root's copy from before (`/etc/roomler/config.toml.pre-one-row`) is there | also `sudo roomlerd one-row --revert`, which puts back the rows it had, except one deleted since | only that command writes the copy, and a finished revert removes it (`agents/roomlerd/src/one_row.rs:128-146`, `:4639-4651`); with no copy the revert says only "nothing to revert" (`:4739-4744`), so it is not offered there |

A wizard started as root (`sudo` from Terminal, the only root road: it never
elevates itself on a Mac, and the administrator prompt runs `install.sh`'s
privileged half, not the wizard) has no person socket, so it asks the system
socket, `/var/run/roomler/roomler.sock`, the root daemon's own, with the same
root-only connect, the same bound and the same reading. A person with no person
socket asks nothing; it never falls back to the system socket.

**The two-row half never folds into a one-row root config.** The guard believes only a
root daemon that answers, so three Macs read as unknown to it: a one-row attempt the
wizard left half-placed (its package run failed, then the window was closed), a one-row
Mac removed with `--uninstall --keep-config`, and a live one-row Mac whose daemon did not
answer within the 3 s. B2's two-row install used to run over each: its marker and package
run started root as the Mac's one row and removed the per-user LaunchAgent the second row
needs, its fold kept both switches, and the Done page said two devices. Now the two-row
half (`--privileged-steps --config-from`) reads root's config as root before its marker
and its package run, and when both switches are on it stops with nothing changed, naming
the two roads (`scripts/install.sh:898-909`):

| To | Run in Terminal |
|---|---|
| finish the Mac as one row | `curl -fsSL <the chosen server>/api/setup/install.sh \| sh -s -- --role daemon --one-row`: with no token it installs the package only, and the package's guard starts root's service |
| remove it | `curl -fsSL <the chosen server>/api/setup/install.sh \| sh -s -- --uninstall` ([Uninstall](#uninstall-every-platform)), then start Setup again |

The wizard says a Retry will not help, keeps nothing, and names the `<name>-daemon` device
the enrollment before the steps made, to delete if it stays offline once the Mac is
finished or removed. The terminal's two-row install (`--daemon-token`) and the wizard's
screen-only install do not have this check yet (FR-141's open notes).

**One device from the wizard (FR-141 P2, behind a switch).** With the server's
`wizard_macos_one_row` on (`ROOMLER__SETUP__WIZARD_MACOS_ONE_ROW`, default off; the
wizard reads only a JSON `true` as on), the daemon card with "Join the overlay network"
ticked makes a Mac that is not enrolled yet ONE device row, as `install.sh --one-row`
does from a terminal: root's daemon, which owns the overlay and supervises the person's
screen worker. The wizard runs as the person, so it decides from four facts it can read
as the person (`agents/roomler-setup/src/one_row_form.rs:139`), on the Welcome page, at
pairing start and again in the install's preflight, before any token is spent:

| Fact | Open when |
|---|---|
| The server's switch | `wizard_macos_one_row` is a JSON `true` |
| Root's config | there is no `/etc/roomler/config.toml`, unless this run's own earlier attempt placed it (a Retry) |
| The person's config | neither config tree names a device, and none is unreadable |
| The release | the macOS `.pkg` the install takes is `agent-v0.4.201` or later, the first that knows `enroll --one-row` (an older one would stop after the token is spent) |

Open, the card says one device. The pairing asks for one token (`halves: 1`), and the
paste box has one field. The approval card and the Done page name one device. The token
enrolls root's config in the wizard's process, under the device's own name, with the
overlay on and both FR-43 switches. Before that, the wizard makes the person's app
folders as the person and stops, with nothing enrolled, if one is not theirs to write
(FR-147: nothing as root makes a folder in a home). The one administrator dialog then
runs `install.sh --privileged-steps --one-row --config-from FILE`. That places root's
config before the one package run, whose guard removes the LaunchAgent and starts root's
service (`install_macos_one_row_half`). No person's enrollment and no user half run, so
nothing starts a LaunchAgent beside the worker (#4092). The token is spent at that enroll,
before the dialog. A cancel at the dialog, or a failure of the steps it runs, keeps the
enrollment for a Retry in the same window, which never posts the token twice, and the page
says so: closing the window drops it, and the next install needs a new token. A Cancel
while the steps run cannot stop them, and they are the whole install, so the run ends as
done, with a warning that says so. When the half refuses (root's config is another
enrollment's one row, or a row of its own), it changes nothing and nothing is kept: the
page says a Retry will not help, names the device that enrollment made, to delete, and
gives the road. Unticked, the card installs the per-user half alone, as before.

Closed, the ticked box makes B2's two rows, as before. While the switch is on, the page
says why under the card:

| Closed because | What the page says to do |
|---|---|
| Root's service is enrolled already (two rows, or a supervised worker) | Keep its two devices; to make it one, `sudo roomlerd one-row` five minutes after this install |
| The person's screen sharing is enrolled already | The private network joins as a second device; for one device, the install script's `--one-row` with a new token, then delete the old row |
| The release is older than 0.4.201, or unknown | The box makes two devices |

The wizard never converts an enrolled Mac: a layout changes by its person's own command
(the operator's ruling on #971, 2026-11-02).

Same `install.sh` one-liner, but macOS is the one platform that needs **two
processes**, and it is worth knowing why before you install:

<!-- RETIRED-NAME-ANCHOR(1): /etc/roomler-agent is now the LEGACY macOS daemon
     config dir, named only because the .pkg postinstall still reads it to
     MIGRATE off it (`migrate_legacy_dir /etc/roomler-agent /etc/roomler`,
     and it still honours a legacy `enable-daemon` marker there), so the
     path remains an input to code on user machines. FR-21 D5.
     ⚠️ This anchor's previous reason was FALSE and had been for some time:
     it claimed com.roomler.daemon.plist passes /etc/roomler-agent as its
     config. It does not — it passes /etc/roomler/config.toml. An anchor's
     stated reason is a CLAIM and ages like any other; re-read the code it
     names before trusting it (FR-46). -->
| Half | Runs as | Does | Why it cannot do the other's job |
|------|---------|------|----------------------------------|
| LaunchAgent `com.roomler.agent` | you, inside your GUI login session | screen capture, input, clipboard | a root LaunchDaemon in session 0 has no WindowServer — capture and `CGEvent` injection do not work there |
| LaunchDaemon `com.roomler.daemon` | root, from boot | overlay mesh, tunnels | creating a `utun` and installing routes require root |
| LaunchDaemon `com.roomler.update` | root, on a 6 h timer + on demand | self-update: check, verify, `installer -pkg … -target /` | `installer -target /` needs root, and neither agent half should ever exec its own replacement (the exit-to-update dance is what used to knock Macs offline). Installed by DEFAULT; opt out with `sudo touch /etc/roomler/disable-auto-update` + re-run the installer |

⚠️ The jobs a person waits on run as `ProcessType = Interactive`: the agent, the desktop companion
and, since FR-119 P2b-9, the daemon. Without the key, launchd throttles a job's CPU and I/O. Since
FR-43, the worker that runs every session is spawned inside the daemon's job. So on a MacBook every
thread of both halves scheduled in the utility band, under WindowServer and the apps, and a 120 fps
stream bunched ([FR-119 §4.11](fr/FR-119-high-refresh-streaming.md)).
`sudo launchctl print system/com.roomler.daemon` reads `spawn type = interactive (4)` on a fixed
install, and `daemon (3)` on an older one. The update helper keeps the default: it is background work.

Two processes that each hold an enrollment cannot share one: the hub keys
sessions on `agent_id`, so a second control-WS connection displaces the first.
On **two rows** each half is its own enrollment, so the Mac appears as two
devices, the second named `<name>-daemon`: `--daemon-token` installs that
layout, and so does the wizard until its one-row form. Two processes are forced
by macOS; two rows are not. Since the operator's flip on 2026-11-19
([FR-43](fr/FR-43-macos-single-enrollment.md)), the one-liner installs a Mac
that is not enrolled yet as **one row**: the root half holds the only
enrollment and serves the screen through a worker that holds none ("One token,
one row" below). A Mac enrolled already keeps its layout.

With `macos_supervise_gui_worker = true` in the daemon's config, the daemon's row
serves remote desktop as well:

```mermaid
flowchart TB
    subgraph server["roomler.ai"]
        U["row: name"]
        D["row: name-daemon"]
    end
    subgraph mac["The Mac"]
        subgraph root["root, from boot"]
            DAEMON["com.roomler.daemon: overlay, SSH, exec"]
        end
        subgraph gui["the console user's session"]
            WORKER["roomlerd run --supervised: capture, input, clipboard"]
        end
        DAEMON -- "spawns: launchctl asuser, sudo -u" --> WORKER
        DAEMON <-- "rc messages and caps: /var/run/roomler-delegate" --> WORKER
    end
    D -- "control WS" --- DAEMON
    U -- "control WS" --- WORKER
```

| | Switch off, the default | Switch on |
|---|---|---|
| Who owns the GUI half | launchd, `com.roomler.agent` | the root daemon, `macos_supervisor.rs` |
| A session on `<name>-daemon` | no pixels: the agent logs `no_display` | delegated to the worker: pixels and input |
| What `<name>-daemon` reports | `no-gui-session`. Since FR-157 P1 it also says the screen-worker word `unsupervised`, and so does `<name>`, the person's row | the worker's permissions: in the hello when the worker has already told the daemon (on a reconnect, and on a restart of the daemon when the worker speaks first), else at once when it speaks, since its word wakes the heartbeat; `no-gui-session` again at once when the worker leaves. Since FR-157 P1 the row also says `attached`, or `not-attached` with why (`no-console-user`, `launchd-owns`, `starting`, `gave-up`), at once on each change ([`remote-control.md`](remote-control.md) §5.1b). `<name>`, the worker's own row, says no word |
| What `roomler status --json` shows under `gui_worker` | `"attached": false` and, since FR-157 P1, `"state": "unsupervised"`: the healthy default, not a fault. Each half says it of itself | `attached`, `permissions` and `one_row` as before (`sudo roomler status --json` asks the root half), and since FR-157 P1 the same `state` and `reason` as the row, from the same read |
| A package update | keeps the LaunchAgent | removes it and keeps the worker (`postinstall`) |
| The GUI half killed | launchd restarts it | the supervisor respawns it within about 6 s; the control WS stays up |
| Nobody logged in | `<name>` offline, `<name>-daemon` online on the mesh | the same |

⚠️ **On a supervised Mac, don't delete the `<name>` row as a duplicate.** The worker
runs on that enrollment, so it is what the daemon's row streams through until P3.
Measured on 0.4.191: with `<name>` deleted, the worker exits 7 at every spawn, the
supervisor backs off and stops, and `<name>-daemon` reads `no-gui-session`. A Mac
enrolled with one root token and no per-user enrollment has no worker at all.

**One row, behind a switch (FR-43 P3a).** With `macos_one_row = true` beside
`macos_supervise_gui_worker = true` in the root's config, read when the daemon starts,
the worker runs `run --supervised --unenrolled`. It holds no enrollment, dials no
server, and takes its sessions from the daemon's delegation channel alone. A person's
enrollment on that Mac stays in their file and is ignored, and a person with none gets
a worker anyway. As the console user, `roomler status`, the device list and the
companion show the root half's row, and a verb that needs the server (`forward`,
`exec`, `ssh`, a rename) says to run it with `sudo`. The worker's log lines go up on
the root half's row, each marked `process: gui-worker`.

```mermaid
flowchart TB
    subgraph server["roomler.ai"]
        D["row: name-daemon, and the root's row in each other org"]
    end
    subgraph mac["The Mac"]
        subgraph root["root, from boot"]
            DAEMON["com.roomler.daemon: every enrollment, overlay, SSH, exec, consent"]
        end
        subgraph gui["the console user's session"]
            WORKER["roomlerd run --supervised --unenrolled: capture, input, clipboard; no enrollment, no WS"]
        end
        DAEMON -- "spawns: launchctl asuser, sudo -u" --> WORKER
        DAEMON <-- "every org's rc messages, the worker's caps and logs: /var/run/roomler-delegate" --> WORKER
    end
    D -- "control WS, one per org" --- DAEMON
```

A secondary org's session goes to the worker too (FR-43 P3b). Its prompt names the org
that asks, each reply goes back on that org's connection, and no org reaches a session
another org opened. A person's own `auto_grant_session = false` and their `rc_*` keys
still bind every session on that Mac: the worker hands them to the daemon, which takes
the stricter of the person's and its own.

Each org's row says what the worker has told the daemon from the connection's first
message on (#3992). The hello and the heartbeat announce one snapshot: the worker's
permissions, what it can record, its Remote Apps words and its audio, and the stricter
`rc_*` floor ([`signaling.rs:9084`](../agents/roomlerd/src/signaling.rs#L9084)), built
into the caps by one function ([`:9151`](../agents/roomlerd/src/signaling.rs#L9151)).
So a worker that has spoken before the hello, as it had 0.1 to 0.4 s before it on both
restarts of the daemon measured in #3992, is on the row at once, rather than the root's
own `no-gui-session` for the 30 s until the first heartbeat. A word the worker says after
the hello, or changes later, wakes the heartbeat of each org's connection at once
([`delegate.rs:1751`](../agents/roomlerd/src/delegate.rs#L1751)): its caps, the person's
floor and its leaving reach the row then, not up to 30 s later at the next one. Since
FR-157 P1 every org's row also carries the host's screen-worker word, `attached` or
`not-attached` with why. The worker's attach, its channel's end and each new decision of
the supervisor wake the same heartbeats ([`remote-control.md`](remote-control.md) §5.1b).

The switch is off in a config that does not name it, and an update never turns it on.
What flipped, on the operator's word on 2026-11-19, is the install script's default: it
writes both switches with a Mac's first enrollment ("One token, one row" below). The
switch's field proof ran on released 0.4.200 on 2026-11-05
([field log](fr/FR-43-macos-single-enrollment.md#2026-11-05--p3a-to-p3c-on-released-04200-one-row-end-to-end)).
It doesn't give one row alone: the switch leaves a person's enrollment in their file, so
their row stays.

On a supervised Mac with a person signed in, the package's lines in `/var/log/install.log`
say the way back. On two rows that is the per-user LaunchAgent: set
`macos_supervise_gui_worker` false and run the installer again. A one-row Mac holds no
per-user enrollment, so there that road would leave nothing serving the screen, and the
package names the real way out instead (FR-141 P2's follow-up,
`agents/roomlerd/packaging/macos/postinstall:412-432`):
`sudo roomlerd one-row --revert` on a Mac that command made one row (its copy
`/etc/roomler/config.toml.pre-one-row` is there), and otherwise the uninstall,
`curl -fsSL <server>/api/setup/install.sh | sh -s -- --uninstall`, with the server from
root's config when it is a plain URL and `<your server>` when it is not.

**The migration (FR-43 P3c).** `sudo roomlerd one-row` makes a two-row Mac one row. It
says its plan first and asks: `--dry-run` stops after the plan, and `--yes` goes ahead
where no terminal can ask, as under `roomler exec`. Each enrollment in a person's file
comes out of it. One the root half already holds, the same server and tenant, is
**retired**: its row reads offline until a person deletes it from the device list. One
the root doesn't hold is **moved** into the root's `[[orgs]]` with its token and
WireGuard key, so its row stays, with its overlay off until `roomlerd org overlay` turns
it on. Then the LaunchAgent goes, the root's file gets both switches, and the daemon
restarts, which ends live sessions.

⚠️ On 0.4.228, a run begun within five minutes of the person's own agent starting, as
right after an update, a login or an install, stops with "this Mac changed after the
plan was said" and leaves the Mac as it was. Run it again five minutes later (#4097).

**Root changes nothing in a home (FR-147).** From the release that carries FR-147's
root side, the command running as root lists `/Users`, `stat`s each entry and reads
the account database, and every other read or write inside a person's home is done by
that person's own process: `roomlerd one-row-home <verb>`, the package's binary
(`/Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd`), which root starts with the
person's uid, primary gid and no other group, an empty environment and `/` as its folder,
one per account in uid order, 30 s each, and which checks its own identity before it
touches anything (`agents/roomlerd/src/one_row.rs:5136`,
`agents/roomlerd/src/one_row_home.rs:3-70`). Root keeps its own copies and records in
its own tree: `/etc/roomler/config.toml.pre-one-row` and `/etc/roomler/one-row/`
(root:wheel 700, files 600: `root.json` and one folder per uid, its `record.json`
written last), each a temporary file, `fsync`, then a link that fails where its name is
there; they go only after a restart answers. A home a root step changed before
(#3763, #3802), or a config its person cannot read, is refused before anything changes,
with an administrator's line where the package's rule fits and otherwise words that
name the section below; such a Mac keeps working two-row
([FR-147](fr/FR-147-root-out-of-homes-macos.md), "Refusals at Read").

**What the person's folder keeps (#4184).** `convert` writes the new config, which
holds no enrollment, twice, each a temporary file renamed in the folder: first as
`config.toml.prev`, then as `config.toml`. No copy of the outgoing config stays in the
home, since `config::load` restores the `.prev` of a config that is missing or does not
load; the enrollments that leave it are in root's records alone, which the undo and
`--revert` give back. A `.prev` the person's process cannot replace (a folder at that
name, a file locked by a flag, a full disk) stops their `convert` with exit 1, after the
plist went and before the config: the undo puts both files back, and that process's
line in the output names the file and says to remove what is there or free disk space,
then run `sudo roomlerd one-row` again.

**A `.prev` an earlier release left (#4379).** A Mac an earlier release converted kept
the outgoing config as that `.prev`. The root daemon replaces it: once it has run five
minutes, and only while root's tree holds a conversion's records (root's kept copy,
`root.json` or a uid's folder in `/etc/roomler/one-row`), it asks each person's own
process, in uid order and whether or not they are logged in, with the verb `blank-prev`
and the server and tenant of each enrollment root's file holds on its stdin. A `.prev`
that holds one of them becomes the person's `config.toml`, byte for byte, or, beside a
`config.toml` that is missing or does not load, its own settings with no enrollment; it
is written as `convert` writes it, 0600, and the config is never written. A `.prev` that
holds none, or does not parse, is left as it is. A person whose `config.toml` itself holds such an enrollment is left
too, and their line names both files. That file is kept (#4417): no sweep writes a person's live config; while one
row is on, the screen worker ignores the enrollments in it; `--revert` writes the kept copy from root's records over
it, and converting again clears it. One line per person goes to `/var/log/roomler/one-row.log`; a child that fails is
its line, and the daemon's next start asks again. A Mac with no records looks for those three and starts nothing.

**What a conversion does to credentials (FR-155).** Each enrollment the conversion moves gets new credentials from its
own server, once the conversion has committed: an agent token of the row's next generation and a new WireGuard key, for
the same row, which keeps its overlay node and its address. The token the person's file held stops working
([device-credentials.md §5](device-credentials.md#5-a-one-row-conversion-gives-each-moved-enrollment-new-credentials-fr-155)).
A retired enrollment gets nothing, and root's own enrollments keep theirs. Before it writes root's file, the conversion
records one `pending` entry for each moved enrollment in `/etc/roomler/one-row/rekey.json`
(`agents/roomlerd/src/one_row.rs:2732`). Root's daemon asks the server for them once the conversion has let go of the
one-row lock after its report, and once no live work holds the Mac: a remote-control session, an SSH connection, a
tunnel flow, an exec run or a transfer. The conversion waits for that 90 s at most (`REKEY_WITHIN`,
`agents/roomlerd/src/one_row.rs:171`), reading each moved label's `credentials` in `roomler status` (`settle`,
`agents/roomlerd/src/one_row.rs:3462`), then ends with one line per label (`standing`,
`agents/roomlerd/src/one_row.rs:3524-3549`):

| The label's last line, after `` `<label>`: `` | What is true |
|---|---|
| `new credentials, in place` | root's file holds the token of the next generation; `rekey.json` reads `done` |
| ``new credentials pending: root's daemon finishes them once the server gives them, and where live work on this Mac holds them, once that work ends; the row keeps working meanwhile`` | **pending**: the server did not answer within the wait (unreachable, or answering 404, 429 or 400), or live work holds the re-key. The row keeps working with the credentials it has, root's daemon looks again after its retry period (1 h; 12 h after a 404) and asks a request that got no answer again before each connection, and `roomler status` reads `rekey_pending` for the label until the new ones are in place, then `current` |
| ``new credentials pending: root's daemon has not reported on them, so `roomler status` shows where they stand; the row keeps working meanwhile`` | pending, and root's daemon gave no word for the label within the wait |
| ``the server refused new credentials (`roomler status` reads `rekey_refused`); the remedy is an administrator's: remove the row and enroll root's half again`` | the server answered 401; the enrollment goes on with its current token |
| ``/etc/roomler/one-row/rekey.json does not show new credentials for it; `roomler status` shows where they stand`` | no entry for the label, or the record is gone |

Whatever the lines say, the conversion stands and exits with success: a pending re-key never undoes it. With
`ROOMLERD_CREDENTIAL_ROTATION=0` in its environment the conversion writes no `rekey.json` and converts as before
FR-155, and root's daemon records the moved enrollments itself at a later start with its own switch on, as below.

**New credentials for what an earlier release moved (FR-155 P4).** At the same start, once it has run five minutes
and before that sweep, root's daemon records new credentials for each enrollment an earlier release's conversion
moved: where root's tree holds a conversion's records and no `/etc/roomler/one-row/rekey.json`, it writes one, once
and under the one-row lock, with a `pending` entry for each moved enrollment root's records name: those a person's
kept config (`/etc/roomler/one-row/<uid>/config.toml`) holds, or, with no such file, the `[[orgs]]` entries root's
kept file does not hold. Never root's primary enrollment, nor one root's kept file held. Root's daemon then asks its
server for them as it does after a conversion, once no live work holds them. A `rekey.json` that is there, in any
state, is left as it is. With neither kept file, a `--revert` begun, a file it cannot read, a lock file it cannot use
or `ROOMLERD_CREDENTIAL_ROTATION=0`, nothing is recorded and the next start looks again;
`ROOMLERD_ONE_ROW_REKEY_EXISTING=0` turns it off. One line per entry, or one that says why nothing was recorded,
goes to `/var/log/roomler/one-row.log`. `roomler status` shows an entry at its label's next look, up to a minute after
the record: until then the label still reads `current` (#4876).

```mermaid
sequenceDiagram
    participant R as root, sudo roomlerd one-row
    participant C as the person's own process, one-row-home
    participant D as launchd
    R->>C: read, one per account, in uid order
    C-->>R: owners, modes and kinds, the config's and the plist's bytes
    Note over R: the plan and the refusals, nothing changed yet
    R->>R: keep - root's copy, root.json, one folder per uid
    R->>D: bootout gui/uid/com.roomler.agent
    R->>R: root's file - both switches, the moved enrollments
    R->>C: convert, over the bytes root kept
    C-->>R: the new config's sha256 (kept as its .prev too), the plist removed
    R->>R: kickstart -k, then within 60 s connected, worker attached, screen-capture
    alt a step or the verify fails
        R->>R: root's file back
        R->>C: put-back, for every person started
        R->>R: the restart, if the conversion restarted, until it answers
        R->>D: once the old screen worker is gone, bootstrap gui/uid unless it is loaded, then kickstart without -k
        R->>R: then the records go
    end
```

Once it goes ahead it can't be stopped halfway: a detached copy of it applies the plan,
so it outlives the restart of the daemon that carried a `roomler exec`, and a Ctrl-C
ends only the command that waits for it. Its account also goes to
`/var/log/roomler/one-row.log`. A second `sudo roomlerd one-row` or `--revert` started
while one applies its plan changes nothing meanwhile: the run that applies holds the
one-row lock, `/etc/roomler/one-row.lock` (root's, mode 600), from before its read to its
end, or for a conversion to its report, after which it only reads (FR-155 P3-4).
Another waits for it 60 s at most and then stops, with nothing changed; one that
gets it reads the Mac again, and stops with nothing changed where the plan it said no
longer holds. A `--dry-run` takes no lock. `sudo roomlerd one-row --revert` puts back
every copy and the plist, and restarts: two rows again, until a person deletes a retired
row, whose token then cannot come back. The LaunchAgent comes last, as in the undo: only
once the restart has answered and the one-row screen worker, which holds the person's
single-instance lock, has stopped is it bootstrapped and then kickstarted (#4092). A job that is
loaded by then, after a run that stopped before it booted the agent out or after a login, is not
bootstrapped again: the command says `gui/<uid>/com.roomler.agent: already loaded, so it is not
bootstrapped again`, and only kickstarts it (#4227). Root's file goes back first;
then each person in uid order, by that person's own process: `put-back` from root's
records, or `put-back-legacy`, which renames back the copies an older release kept in
the person's folder. A person who fails is named and keeps their record, the others go
on, and the command exits 1; the next `--revert` finishes them. When nobody's `read`
answers and nothing else is left, it exits 1 before it asks and restarts nothing. The
one-token install, the default since the flip, is P3d ("One token, one row" below).

**What `--revert` gives back (FR-155 P2, P2b, P3).** Each person's half comes back with root's current credentials, not
the ones kept at the conversion: before root's file goes back, each kept config takes the token, the WireGuard key and
its epoch that root's file holds for the same enrollment, the same server, tenant and agent id (`splice_current`,
`agents/roomlerd/src/one_row.rs:851`). A half whose enrollment was re-keyed so comes back on the same row at its new
generation, and the revert changes no generation; the undo gives the same. Before its first effect, under the one-row
lock, the revert turns every `pending` entry of `rekey.json` `moot`, so root's daemon asks for nothing once a revert
has begun, and it removes `rekey.json` last, after root's other records. A revert stopped in its step 2 leaves each
person's spliced config whole in `/etc/roomler/one-row/<uid>/next.json`, which a run again puts in place first. It is
refused before anything changes:

| When | The line says |
|---|---|
| a `rekey.json` entry is `requested` and root's file still holds its enrollment: the re-key is in flight (`rekey_in_flight`, `agents/roomlerd/src/one_row.rs:4839`) | run it again once `roomler status` reads `current` for the label, or update roomlerd to its latest release, which finishes the re-key |
| `rekey.json` is a file this release cannot read: it does not parse, or is of another format (`rekey_of`, `agents/roomlerd/src/one_row.rs:3730`) | a later release wrote it? It stays with root's other records |
| `ROOMLERD_ONE_ROW_SPLICE=0` is in its environment and a half would take other credentials than the ones kept (`splice_off_refusal`, `agents/roomlerd/src/one_row.rs:4870`) | run it again without the switch: it gives each half root's current credentials |

Root's daemon and root's own verbs take the same lock (FR-155 P3b). Every write root's
daemon makes to its config takes it first, so a change that arrives while a run applies
its plan lands after that run: a key order and a pushed setting wait for it, a renewal's
save and the start's saves are tried again every 5 s, and `roomler config set` or a
setting saved in the companion waits 10 s, then stops with nothing changed, names the lock
and what takes it, and says to run it again once it is free.
`sudo roomlerd --config /etc/roomler/config.toml`, or any path to that file, with `org`,
`enroll`, `re-enroll` or `adopt-enrollment` waits for it 60 s at most, as a second
`one-row` does. Such a verb that takes the label of an enrollment whose new credentials
are not in place yet (`org rm`, `org set-primary`, or an `enroll` that replaces that
enrollment or gives the label another row) closes that entry of `rekey.json` (`moot`) and
says so. While that re-key is in flight and the write would keep the enrollment on the Mac
under another name, the verb is refused with nothing changed on the Mac until
`roomler status` reads `current` for the label; an `enroll` or a `re-enroll` refused that
way has used its token, and the next run needs a new one. `--revert` waits only for a
re-key whose enrollment root's file still holds, so after `org rm` of an org whose server
no longer answers, the revert runs.

⚠️ On 0.4.200 the command stops before it changes anything on a Mac where an entry
under `/Users` links to another account's folder, as a tart image's `/Users/runner`
does: it plans that person's file twice, and the second copy fails with `File exists`.
#3498 has it read each folder once.

```bash
# The default: screen sharing, input AND the overlay mesh on ONE device row, from
# one token (FR-43, a Mac not enrolled yet; a Mac enrolled already keeps its layout):
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --token <token> --server https://roomler.ai --name "$(hostname)"

# The same, by name: where it cannot give one row it stops rather than keep a layout:
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --token <token> --one-row \
  --server https://roomler.ai --name "$(hostname)"

# Screen sharing alone, with no root service and no overlay mesh (the per-user half):
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --token <token> --per-user \
  --server https://roomler.ai --name "$(hostname)"

# TWO device rows, the per-user half and the root half: mint a SECOND enrollment token:
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --token <token> --daemon-token <second-token> \
  --server https://roomler.ai --name "$(hostname)"

# Or pair in the browser instead of pasting a token (FR-129 A4): one approval, one row …
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
  --role daemon --pair --server https://roomler.ai --name "$(hostname)"
# … or pair the per-user half alone (--pair --per-user), then, for the overlay, pair
# the root half as root, its own approval and its own row:
sudo /Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd --config /etc/roomler/config.toml \
  enroll --pair --server https://roomler.ai --name "$(hostname)-daemon" --overlay
sudo roomlerd service install --as-service
```

A root half always enrolls with the overlay on (`enroll --overlay`), on one row and
with `--daemon-token` alike: installing a root daemon is itself the opt-in, and the
overlay is a reason that half exists. A Mac with the per-user half alone never sends
`rc:overlay.join`, so it is **absent from `roomler peers` entirely** rather than
showing as offline.

Running the one-liner under `sudo` is fine: the script resolves the console user
itself, reads that person's config as them to tell whether the Mac is enrolled, and
enrolls a per-user half as them. One row's enrollment is root's.

The root half can also be added after the fact, as a row of its own (FR-97 P6c). Enroll it with
`sudo /Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd --config /etc/roomler/config.toml enroll … --overlay`,
then `sudo roomlerd service install --as-service` writes the enable marker and
the LaunchDaemon and bootstraps it. `service stop --as-service` is a SIGTERM
that stays down until the next boot or `service start --as-service`: the plist
restarts only a failed exit, and the clean stop exits 0 (measured). The
per-user `roomlerd service stop` works the same way.

**One token, one row: the default (FR-43 P3d; the default since the operator's flip,
2026-11-19).** The one-liner installs a Mac that is not enrolled yet as one row, from
one token or one `--pair` approval, and `--one-row` asks for the same by name. It runs
the package as a per-user install runs it, then writes the marker and enrolls the root
half with the overlay on and both switches (`roomlerd enroll --one-row`), then runs the
package again. On that second run the package's guard reads the switch, removes the
per-user LaunchAgent and its plist, and starts the root half, which starts the person's
worker. The guard decides it here as it does at every update after.

A Mac changes layout only by its person's own command (the operator's ruling on #971,
2026-11-02), so a Mac that is enrolled already keeps its layout. The script reads it
before it changes anything. With no layout flag, an enrolled Mac gets what the
one-liner gave it before the flip, call for call; `--one-row` stops instead, or goes
ahead where only the person's half was enrolled.

| The Mac | The one-liner, no layout flag | With `--one-row` |
|---|---|---|
| Not enrolled yet, given `--token` or `--pair` | The three steps above: one row | The same |
| Not enrolled yet, nothing to enroll with | The package and the per-user half, not enrolled; the NOTE says a token or `--pair` gives one row | Stops before the package: it needs `--token` or `--pair` |
| One row already | Updates the package and keeps the enrollment; no token needed | The same |
| Its root half is a row of its own: two rows, or P2's supervised worker | Keeps its layout. The NOTE names the migration: wait five minutes after the install, then `sudo roomlerd one-row` (#4097) | Stops before changing anything and names `sudo roomlerd one-row`, the migration above |
| Its person's half enrolled, the root half not | Keeps its layout. The NOTE says: for one row, `--one-row` with a new token, then delete the old row | Goes ahead, and says the old row now stays offline, to be deleted in the device list |
| The agent release predates P3d | The package and the per-user half, as before the flip, with a WARNING | Installs the package, then stops before the marker: nothing enrolled, the token not spent |

What "enrolled" reads, each file as its owner: root's `/etc/roomler/config.toml` as
root, where both switches on are one row and any other root config is a row of its own,
as the package's guard reads it; and the person's own config, in both trees
(`live.roomler.roomler`, and `live.roomler.roomler-agent` from before the rename), as <!-- RETIRED-NAME-ANCHOR: the pre-rename tree, which the daemon still resolves (appdirs.rs OLD_APP), so the script reads it too. -->
that person, never with root's rights (FR-147). The person is the console user, and the
caller too when the script runs as another person. A home the account database does not
name, a sudo that cannot run as that person (asked once, first; it warns), or a config
there its own person cannot read counts as enrolled: the safe side keeps the layout.

**`--per-user`** is the per-user half alone: screen sharing and input, with no root
service and no overlay mesh. It is what the one-liner gave a Mac before the flip, call
for call, and it is for a person who wants no root daemon on their Mac. The package
still needs sudo. It is refused off macOS, with `--role tunnel`, beside `--one-row` or
`--daemon-token`, and with `--privileged-steps` or `--user-steps`. `--one-row` is
refused, with a message that names the flag, off macOS, with `--role tunnel`, beside
`--daemon-token`, with `--user-steps`, with `--privileged-steps` unless `--config-from`
names the root config to place (the setup wizard's half, above), and with `--no-enroll`.
`--download-only` reads nothing on the Mac, so given a token or `--pair` it plans the
one-row steps, and says that a Mac enrolled already keeps its layout.

Which route gives which layout:

| Route | A Mac not enrolled yet becomes |
|---|---|
| The one-liner, the dashboard's command (its note names the other two flags), `--one-row`, `--pair` | One row |
| The wizard with "Join the overlay network" ticked, where the server's `wizard_macos_one_row` is on (FR-141 P2, the macOS wizard above) | One row |
| `--daemon-token <second-token>`, or `--pair --per-user` then the root half's own pairing | Two rows |
| The wizard with "Join the overlay network" ticked (B2 above), where the server's `wizard_macos_one_row` is off, the default | Two rows |
| `--per-user`, or the wizard with it unticked | The per-user half alone |

The script a server hands out changes with that server's roll.

**Without admin rights.** The package needs an administrator whatever the layout:
`installer -pkg` runs as root, and so do the root half's enrollment and service. An
administrator installs it (the `.pkg`, or the one-liner with `--no-enroll`). The person
then enrolls the per-user half in their own login, with no sudo: the dashboard's
"Already installed? Enroll manually" command, then
`launchctl kickstart -k gui/$(id -u)/com.roomler.agent`, the two steps the script's
per-user route runs. That gives screen sharing alone; the overlay and one row need root.

Read on released 0.4.201, a fresh Mac and the script roomler.ai serves: one row at the
first start, then, once both permissions were on and the root half had restarted as the
notice says, a remote-desktop session that streamed and took input, and `roomler ssh`, on
that row ([field log](fr/FR-43-macos-single-enrollment.md#2026-11-05--p3d-on-released-04201-one-token-one-row)).
The install leaves the device's own `ssh_enabled` off, so `roomler ssh` waits until
someone at the Mac turns it on.

By hand, add `--one-row` to the root enroll above. It writes both switches with the
enrollment, so the daemon's first start is one row, and it is refused off macOS and
without root before the token is spent. Then the package has to run again, so that its
guard removes the LaunchAgent, and `service install --as-service` starts the root half.

### Grant the two permissions — nothing works until you do

macOS gates capture and input, and **it never reports an error when a grant is
missing**: the screen streams as wallpaper only, and injected keys and clicks
are silently dropped.

<!-- RETIRED-NAME-ANCHOR-BEGIN
     The whole macOS layout is FROZEN by FR-21 D5. The .app bundle name and
     path key the Screen Recording and Accessibility TCC grants; renaming
     either silently voids them, and the failure is a black screen with no
     error. The published .deb asset name is matched by the updater.
     Everything below names something a user can see today.
     ⚠️ This preamble also used to claim /etc/roomler-agent is what the
     LaunchDaemon plist passes as its config. It is not — the plist passes
     /etc/roomler/config.toml, and the old dir survives only as a migration
     source in the .pkg postinstall. Corrected 2026-09-02. -->
- System Settings → Privacy & Security → **Screen & System Audio Recording** → turn on **roomlerd**
- System Settings → Privacy & Security → **Accessibility** → turn on **roomlerd**

The panes list the agent by its bundle's file name, **`roomlerd`** (with a
generic icon), and its prompts say "“roomlerd” would like to…" — not its
`CFBundleName`, "Roomler Daemon", which this page named until #3164. An entry
called **Roomler** (the brand icon) is the menu-bar app; turning it on changes
nothing.

If a stale **Roomler Agent** entry is still listed from a pre-rename install,
remove it — macOS does not carry a grant across a bundle rename, and the `.pkg`
postinstall prints the same instruction when it detects one.
<!-- RETIRED-NAME-ANCHOR-END -->

You do not have to hunt for this: the **Roomler menu-bar app** names whichever
grant the agent is missing, as the agent itself reports it, and gives you a
button per permission that opens the right pane. The agent also probes both at
startup, says what is missing in its log, and reports the state to the server —
so the device list shows "No screen access" / "No input access" instead of
letting you discover it by connecting to a black screen.

**Screen Recording needs a restart; Accessibility does not.** macOS applies a
Screen Recording grant only to a freshly started process, so a session after the
grant still reports `permission` until the agent restarts (#3164, field-measured
on macOS 15.7). Restart it in any of three ways:

| how | what happens |
|---|---|
| **Quit & Reopen** — the button macOS offers when you turn the toggle on | System Settings sends the agent a Quit AppleEvent (with a log-out's reason, `'rlgo'`); the agent tells it from a real log-out by its sender (only `loginwindow` quits a session that is ending), leaves with its restart code, and launchd relaunches it within milliseconds. Finder may still say "The application “roomlerd” is not open anymore": its *Reopen* looks for the process that quit, while launchd has already brought the agent back. ⚠️ Agents up to 0.4.189 exited 0 instead, which launchd does not relaunch: the device stayed **offline** until a `kickstart`. Fixed in 0.4.190 (2026-10-31), field-verified on that release |
| **Restart roomlerd** in the menu-bar app's permission card | the LocalAPI `RestartDaemon` verb (the same as Settings' *Apply now*) |
| `launchctl kickstart -k gui/$(id -u)/com.roomler.agent` in Terminal | the restart that works on every version |

A one-row Mac has no LaunchAgent to kickstart. There `sudo launchctl kickstart -k
system/com.roomler.daemon` restarts the root half, and since a worker never outlives its
daemon, the worker it starts next holds the grant. That is the line a one-row install
prints, by default or with `--one-row`.

Accessibility is read live: input works from the next remote event, with no
restart (up to 0.4.189 the first session's failed input backend was kept until
the agent restarted, so typed input was dropped while the viewer no longer
warned).

A log-out, restart or shut-down still ends the agent with exit 0 (those quits
come from `loginwindow`), so nothing relaunches it into a session that is going
away; `RunAtLoad` starts it again at the next login.

Activity Monitor's **Quit** is a stop, and that is deliberate (#3195). It sends a
signal rather than a Quit AppleEvent, so `roomlerd` exits 0 and stays down, and the
device stays offline, until the next login, a reboot, or opening `roomlerd.app`.
That leaves a person at the Mac a plain way to stop it.

**Two more prompts, and what to answer:**

- **"Allow “roomlerd” to find devices on local networks?"** — at the first
  remote-control session (macOS 15's Local Network privacy, raised as the
  session gathers its network paths). Allow it: it is the agent's own request,
  and macOS limits what the agent may reach on the local network until it is
  answered.
- **"“roomlerd” is requesting to bypass the system private window picker and
  directly access your screen and audio"** — macOS 15 asks this again every 30
  days (`kScreenCapturePrivacyHintPolicy`). Capture keeps flowing while it waits,
  so a session is not interrupted; answer **Allow** when you are at the Mac.

<!-- RETIRED-NAME-ANCHOR-BEGIN — the layout below is still FR-21 D5's frozen one. -->

⚠️ Grants are keyed to the bundle's code signature. A release's Developer ID
signature keeps them across updates; a re-signed or locally built agent gets
entries of its own, to grant again.

### What the package installs

| | |
|---|---|
| `/Applications/Roomler.app` | the **menu-bar companion** — status, routes, and the permissions panel. `LSUIElement`, so no Dock tile. The only Roomler icon you should see |
| `/Library/Roomler/roomlerd.app` | the daemon. A background service with nothing to launch, so it is deliberately NOT in `/Applications`; still a bundle, because TCC attributes the two permissions to a bundle identity |
| `/usr/local/bin/roomler` | the CLI (a small shim onto the daemon's own command surface) |
| `/usr/local/bin/roomlerd` | the daemon on PATH, for `roomlerd enroll` / `--version` — a symlink into the bundle, not a second copy |

Same three commands as Windows and Linux.

`roomler peers` / `status` reach the **per-user** half; `sudo roomler …` reaches
the **root** half, because the two listen on different LocalAPI sockets
(`$TMPDIR/roomler/roomler.sock`, in the person's own `/var/folders/…/T`, vs
`/var/run/roomler/roomler.sock`). A command keeps a socket only when its own account
or root serves it, and root never looks in a per-user temp folder (#3736). If a
command reports "daemon not running", you are probably asking the wrong half. Under
`sudo` the line says so itself (#3937): it names the socket it tried, the root half's,
and says that a per-user daemon answers only its own account, without `sudo`.

`roomler status` as the signed-in user carries the **root** half's overlay
address, exit node and MagicDNS (FR-97 P2h lends them to the per-user half, which
runs no overlay of its own) and, since #2892, says so: the address lines read
`(the root daemon's)` and a `network` line names that daemon. The per-user
half's own enrollments stay "overlay OFF" — they are off the mesh by design, and
the line under them says that instead of prescribing netstack.

### Which account each step of the package's script writes as (#3702)

The package's post-install script runs as root, at an install by hand and at
every self-update through the update helper. Root writes only in system
folders: `/Applications`, `/Library`, `/etc` and `/var/log`. What belongs to the person at the console, the two
login items in `~/Library/LaunchAgents`, is made, written and removed by that
person's own account, so the system applies that account's rights and nothing
more. With nobody signed in at the console, the three rows that act for the
console user are skipped and every root row runs as on any install
(`agents/roomlerd/packaging/macos/postinstall:576-587`, #3783; see
[an update with nobody signed in](#macos-an-update-with-nobody-signed-in-3783)).

| Step | Writes as | Where | Anchor |
|---|---|---|---|
| Sweep the bundles of earlier layouts | root | `/Applications`, `/Library/Roomler` | `agents/roomlerd/packaging/macos/postinstall:38-41`, `:56-66` |
| Move or copy the system config and log folders | root | `/etc`, `/var/log` | `agents/roomlerd/packaging/macos/postinstall:84-113` |
| Make `~/Library/LaunchAgents`, write `com.roomler.agent.plist` and `com.roomler.desktop.plist` | **the console user** (`sudo -n -u '#<uid>'`) | the person's home | `agents/roomlerd/packaging/macos/postinstall:262-378`, `:433`, `:523` |
| Remove the agent's login item on a Mac whose root daemon runs the GUI worker | **the console user** | the person's home | `agents/roomlerd/packaging/macos/postinstall:391` |
| Load the login items into `gui/<uid>` | root, through `launchctl` (no file written) | launchd | `agents/roomlerd/packaging/macos/postinstall:157` |
| Write, load or remove the root daemon's and the update helper's plists | root | `/Library/LaunchDaemons`, `/etc/roomler`, `/var/log/roomler` | `agents/roomlerd/packaging/macos/postinstall:627-630`, `:635`, `:735-738`, `:756`, `:764`, `:777`, `:656`, `:791` |
| The enrollment a one-row install runs under `sudo` (`install.sh`'s default, or `--one-row`), and any other root `roomlerd` command: its log | root | root's own tree, `/var/root/Library/Application Support/live.roomler.roomler/logs`, never the person's home | `crates/agent-core/src/appdirs.rs:347` |
| `sudo roomlerd one-row`, its undo and `--revert`: the person's config and `com.roomler.agent.plist` | **that person** (`roomlerd one-row-home <verb>`, started by root with the person's uid and gid alone, FR-147) | the person's home | `agents/roomlerd/src/one_row.rs:5136`, `agents/roomlerd/src/one_row_home.rs:3-70` |
| `sudo roomlerd one-row`: root's copy of its config, its records, its lock and its log | root | `/etc/roomler/config.toml.pre-one-row`, `/etc/roomler/one-row/`, `/etc/roomler/one-row.lock`, `/var/log/roomler/one-row.log` | `agents/roomlerd/src/one_row.rs:284`, `:164` |

- **`sudo roomlerd one-row` writes nothing in a home as root (FR-147).** A home whose
  `~/Library/LaunchAgents` or roomler folder a root step made, or whose config its person
  cannot read, is refused before anything changes, with an administrator's command only
  where the rule below fits, else words that name this section. Whether such a folder
  ever comes back without an administrator's command is FR-147's D8, still open.
- **No root command writes in the person's folder (#3802).** macOS `sudo` keeps
  the caller's `HOME`, so on macOS the agent's folders hang off the home that the
  account database names for the account a process runs as, never `HOME`
  (`crates/agent-core/src/appdirs.rs:347`). The person's `live.roomler.roomler`
  is made by the person's own processes. On a Mac where an earlier root step made
  it, the screen worker's config write fails with an error that names the folder,
  its owner and its mode (`agents/roomlerd/src/app.rs:4072`, `:4273`). The
  macOS release build (`viewer-indicator-macos`,
  `.github/workflows/release-agent.yml:2915`) runs the AppKit `main`
  (`agents/roomlerd/src/app.rs:1320`), which cannot return the error for std
  to print: its daemon thread exits 1 itself (`:1352-1354`). That thread
  writes the error on stderr as std prints it for the other `main`, `Error:`
  and then every cause, before it logs it through tracing
  (`agents/roomlerd/src/daemon_error.rs:26`, `:34`). A failed write is
  ignored, so the exit always follows. Tracing's own file is in the folder the
  worker cannot write, and its console copy goes to stdout, which the root
  daemon's plist sends to `/dev/null`
  (`agents/roomlerd/packaging/macos/com.roomler.daemon.plist:72-73`). The
  supervisor sets only the worker's stdin
  (`agents/roomlerd/src/macos_supervisor.rs:1521`), so the worker's stderr is
  the one the root daemon hands to `launchctl asuser` and `sudo`, and that
  plist sends the root daemon's stderr to `/var/log/roomler/daemon.log`
  (`agents/roomlerd/packaging/macos/com.roomler.daemon.plist:74-75`). That the worker's line lands in that file is not established
  yet: no Mac has been read with it, and the release lab's cell for #3802
  reads it. The other record of the cause is the supervisor's give-up line in
  the root daemon's own log, in root's tree:
  `/var/root/Library/Application Support/live.roomler.roomler/logs` (the table
  above).
  The give-up line names the same folder, owner and mode
  (`agents/roomlerd/src/macos_supervisor.rs:667`, read by `:1212` and `:1319`),
  and says in words that only an administrator of the Mac can move it aside:
  macOS renames a folder only for an account that may write in it, so the
  person's own `mv` answers `Permission denied` and moves nothing, in any
  parent folder. The line prints a command (`:757`) only under the package's
  rule (see "A command is printed only for an administrator's own home"
  below), read once per give-up, off the supervisor's thread and within 5 s
  (`:1375`, `:896`): the person at the console is a member of `admin`
  (`dseditgroup -o checkmember`, `:1425`); their home is an absolute path to a
  folder, not a link; its `Library` and `Library/Application Support` are
  folders of the person's own, not links, and the folder is one name inside
  the last (`:1068`); the folder is a real folder of root's that holds no
  entry named `config.toml`, and its path holds no `"`, `$`, backtick, `\`,
  `!`, control character, nor a Unicode format character that changes how a
  line displays (U+200B to U+200F, U+202A to U+202E, U+2060 to U+2069, U+FEFF)
  (`:987`); and the account name is plain, `[A-Za-z0-9._-]`
  (`:1055`). The command then follows `<name> is an administrator of this Mac
  and can run this:`. Every path in it is quoted for a POSIX shell (`:1100`),
  with those characters left out it survives `sh -c "…"` too (`:1027`), and it
  reads as it runs (`:1013`).
  `<aside>` is `<folder>.made-by-root-<stamp>`, where `<stamp>` is the UTC
  second of the give-up, so no name it makes is a leftover of an earlier
  round. Each command starts with one test, before anything runs
  (`:849-852`): `sudo test ! -h '<folder>' -a -d '<folder>' -a -O '<folder>'
  -a ! -e '<aside>' &&`, written `<test> &&` below. Under `sudo`, `-O` means
  owned by root. The log holds one line per give-up, each with its own
  stamp, and the person is told to log out and back in, so an older line can
  be run after a later one, or a hand, gave the folder back: run once the
  folder is no longer a real folder of root's (the person's again, a link,
  gone), a line changes nothing, where it would otherwise move the person's
  live folder aside. The line says so in words. A second run of the same line
  does nothing either: its `<aside>` is there by then (BSD `mv` would move the
  live folder into it):
  - When the folder holds neither copy that `sudo roomlerd one-row --revert`
    reads back from it: `<test> && sudo mv '<folder>' '<aside>'`
    (`macos_supervisor.rs:861-866`). If the move fails, nothing moved. The
    worker makes the folder again, as the person, at its next start.
  - When it holds `com.roomler.agent.plist.pre-one-row` or
    `config.toml.pre-one-row`, which the revert reads there and nowhere else
    (the person's own `put-back-legacy`, `agents/roomlerd/src/one_row_home.rs:1581-1623`,
    started by `--revert` where that person's `read` reports them,
    `agents/roomlerd/src/one_row.rs:3763`), the command stages first and
    moves last: `<test> && sudo -u '#<uid>' mkdir '<folder>.new-<stamp>' &&
    sudo -u '#<uid>' cp '<folder>/<copy>' … '<folder>.new-<stamp>/' && sudo mv
    '<folder>' '<aside>' && { sudo mv '<folder>.new-<stamp>' '<folder>' || {
    sudo mv '<aside>' '<folder>'; false; }; }`
    (`macos_supervisor.rs:867-885`). The new folder and the copies in it are
    made as the person, never by root, so the line does the same in the
    administrator's own shell and as root. Nothing moves until the copies are
    made: a `cp` that fails (a folder the person cannot enter, say) stops the
    command with every file where the revert reads it. If the last move fails,
    the one before it is undone, the folder is back in its place, and the
    command still ends non-zero, so a script or `roomler exec` reads no
    success.
  - What stays behind when that command stops. A `cp` or a move that fails
    leaves `<folder>.new-<stamp>`, the person's, beside the folder (the
    undo, too, puts back only the folder), and the same printed line can never
    finish after that: its
    `mkdir` stops at `File exists`, with nothing moved. Once the cause is
    fixed, remove that folder as the person
    (`sudo -u '#<uid>' rm -r '<folder>.new-<stamp>'`) before running the line
    again, or use the next give-up line, whose names carry a new stamp. If the
    last move and its undo both fail, `<folder>` is missing, the old folder is
    at `<aside>` and the copies are in `<folder>.new-<stamp>`, where the revert
    does not read them, and the command ends non-zero: an administrator finds
    why the moves failed before moving anything again.
  - Both end with the restart, an administrator's command too:
    `sudo launchctl kickstart -k system/com.roomler.daemon`, or the person
    logs out and back in.
  - When the account reads say no, or do not answer within 5 s, or the path
    holds one of those characters, the line gives no command: it says that an
    administrator of this Mac has to move the folder aside (and copy the files
    it names back into a new folder that the person's account makes) and names
    this section (`macos_supervisor.rs:891`).
  - When the folder holds an entry named `config.toml` (a file, a link, a
    folder), or a read of that name fails for any reason but "not there"
    (`macos_supervisor.rs:1237-1240`), the line says the folder holds an entry
    of that name, still names the copies the revert reads there, and gives no
    command: a move would set that entry aside with the folder, and with
    `macos_one_row` off a file of that name is this person's enrollment. The
    product's own states never put one in a folder of root's.
  - When `lstat` says the person cannot read a copy (a conversion by a release
    before FR-147's root side kept a config's copy mode 600 and owned as the
    original, so the copy of a file of root's), the line names it and says that a later
    revert would not restore it if the folder were moved, and gives no command.
    Nor does it give one for a folder that is not a directory, or for a folder
    of another account than root: the line says it is that account's folder.
  - Whenever the line gives no command, the supervisor logs one line after it
    that says why, the read that refused it or the 5 s that ran out:
    `macOS supervisor: the give-up line gives no administrator's command:
    <why>` (`agents/roomlerd/src/macos_supervisor.rs:1984`, its words `:939`).
- **`sudo -u`, not `launchctl asuser`.** `sudo -u` changes the uid, gid and
  groups; `launchctl asuser` changes only the bootstrap context. `-n` because
  root needs no password and a run by the update helper has no terminal.
- **A login item is placed only as launchd loads it**: a regular file, not a
  link, with one name, owned by the console user, mode 644. A link or a file of
  another owner at its path is removed by the person's account first, so
  nothing is written through it; a folder there, or anything that account
  cannot remove, leaves the item SKIPPED. An item the person already owns is
  rewritten in place, which also works in a `~/Library/LaunchAgents` that is
  not the person's own folder.
- **An item that cannot be placed is reported, not fatal.** The script prints
  `SKIPPED the login item …` with the reason, does not load that item (nor stop a
  running companion), and the install still succeeds. Root changes nothing in
  `~/Library/LaunchAgents` itself: when that folder is the reason (a link, not a
  folder, missing and the person's account could not make it, or another
  account's), the message says which
  (`agents/roomlerd/packaging/macos/postinstall:302-335`). A home that `dscl`
  did not give as an absolute path is named as the reason instead, never the
  folder its path would land on.
- **A command is printed only for an administrator's own home.** The script
  prints a `sudo` line for a folder only when root's tests and reads find all of
  this (`agents/roomlerd/packaging/macos/postinstall:285-291`): the person at the
  console is a member of `admin` (`dseditgroup -o checkmember`), so that person
  runs it for themselves; the home is an absolute path to a real folder, not a
  link; and its `Library` is a real folder of the person's own, not a link. The
  line is then, for a missing folder,
  `sudo mkdir -p "<folder>" && sudo chown <name> "<folder>"`, and for a real
  folder of root's (root's only, never another person's),
  `sudo chown <name> "<folder>"`, to run before installing again.
  Otherwise no command is printed: the message says the folder has to be the
  person's own before the next install, and names this section.
- **When no command is printed**, an administrator of the Mac checks with
  `ls -ld` that the home, its `Library` and `Library/LaunchAgents` are folders,
  not links, and that `Library` is the person's own; only then makes the folder
  the person's (`sudo chown`, after `sudo mkdir` where it is missing), and the
  package is installed again.
- **When the give-up line gives no command (#3802)** (on a Mac whose person
  is not one of its administrators, say), an administrator of the Mac runs
  `ls -ld '<home>' '<home>/Library' '<home>/Library/Application Support'
  '<folder>'`, each path quoted: `Application Support` holds a space, and
  unquoted it splits in two. Go on only when
  each of the first three shows a real folder of the person's own (the mode
  starts with `d`, not `l`, and the owner is the person) and the last a real
  folder of `root`; otherwise stop, with nothing moved. A folder that holds an
  entry named `config.toml`, or a copy the line says the person cannot read,
  stops it too: a move would set it aside where nothing reads it. The person's
  uid is
  what `id -u <name>` prints. Each new name beside the folder has to be one
  that does not exist yet, so that `ls -ld` of it answers
  `No such file or directory` (a date and time in it, as the line's `<stamp>`,
  does that). Then, in the line's own order, staged first and moved last:
  1. Only where the line names copies that the revert reads, the person's
     account makes a new folder and copies them into it:
     `sudo -u '#<uid>' mkdir '<folder>.new-<stamp>' && sudo -u '#<uid>' cp
     '<folder>/<copy>' … '<folder>.new-<stamp>/'`. The `cp` reads the folder
     as the person, so the person has to be able to enter it (root's folder at
     mode 755 lets them). If a step fails, nothing has moved yet: stop there.
     A `<folder>.new-<stamp>` it made stays; remove it as the person
     (`sudo -u '#<uid>' rm -r '<folder>.new-<stamp>'`) before trying again.
  2. `sudo test ! -h '<folder>' -a -d '<folder>' -a -O '<folder>' -a ! -e
     '<folder>.made-by-root-<stamp>' && sudo mv '<folder>'
     '<folder>.made-by-root-<stamp>'`, the same test the line starts with, so
     the move happens only while the folder is still a real folder of root's;
     then, where step 1 made a new folder,
     `sudo mv '<folder>.new-<stamp>' '<folder>'`. If that last move fails,
     `sudo mv '<folder>.made-by-root-<stamp>' '<folder>'` puts the folder back.
     If both fail, `<folder>` is missing, the old folder is at
     `<folder>.made-by-root-<stamp>` and the copies are in
     `<folder>.new-<stamp>`: find why the moves failed before moving anything
     again.
  3. The daemon is restarted with
     `sudo launchctl kickstart -k system/com.roomler.daemon`, or the person
     logs out and back in.
- **A rewrite that fails over the person's own item keeps it.** The item already
  there stays placed and is loaded, a `WARNING` carries the copy's error, and
  the last line does not say "installed and started". The person's account
  compares the item with the package's (`cmp -s`): where they are not equal (a
  copy that stopped part way, or an older item), the `WARNING` says the item may
  be incomplete instead of that it stays in place.
- **On a Mac whose root daemon runs the GUI worker**, an agent item the person's
  account cannot remove is a `WARNING` with the same folder message. Under the
  same conditions, and where `~/Library/LaunchAgents` is a real folder, it also
  prints `sudo rm -f "<item>"`, which removes only that item; otherwise it names
  this section, and an administrator removes that one item by hand after the
  same `ls -ld` checks.
- **No scratch file.** `launchctl bootstrap`'s error text is kept in a shell
  variable (`BOOTSTRAP_ERR`, `UPDATE_ERR`, `:157`, `:756`, `:764`), so the script
  writes nothing to `/tmp`.

`installer-smoke`'s macOS job holds this on a real install: the runner's own
companion item starts as a link to a root-owned file, and after the install that
file is unchanged while both items are regular files of the console user with
mode 644. A later install over an agent item the person made immutable logs the
`WARNING`, which says the item stays in place (it is equal to the package's),
not "installed and started", and the agent is still loaded. A last step fails if
the script is missing or any command in it names a path in `/tmp`. No step of
the job prints or checks a `sudo` line.

### Two configurations — which one the app and the CLI edit (#2871)

The two halves are **two enrollments with two configuration files**, and that
stays true with the FR-43 supervisor on (`macos_supervise_gui_worker = true`):
the root daemon spawns the GUI worker as the console user, but the worker still
runs on *that person's* enrollment and file (with `macos_one_row` off; a one-row
Mac, P3 above and the one-liner's default since the flip, is the exception at the
end of this section). So a supervised Mac has:

| Half | Config file | Edited by | Owns |
|---|---|---|---|
| per-user — the GUI worker, `roomlerd run --supervised` | `~/Library/Application Support/live.roomler.roomler/config.toml` | the companion's Settings → Device configuration (the **session** rows); `roomler config …` as the signed-in user (every key of this file) | the session it serves: remote desktop, capture and input, video, files — `rc_*`, `privacy_mode_allowed`, `lock_on_end`, `display_match`, `peer_auth`, `keep_busy_enabled`, `record_*`, `files_dir`, the encoder keys |
| root — `com.roomler.daemon` | `/etc/roomler/config.toml` | the companion's Settings → Device configuration (the **machine** rows, over the root half's person socket: editable for the keys that are the person's own call, `external_*`; read-only otherwise); an administrator: `sudo roomler config ls` · `sudo roomler config set <key> <value>` | the overlay, Roomler SSH, remote commands, access and consent, the updater, the supervisor: `overlay_enabled`, `ssh_enabled`, `exec_enabled`, `remote_config_enabled`, `auto_grant_session`, `external_*`, … |

⚠️ **The root half is the device `roomler ssh` and `roomler exec` reach**, and
its switches are read from *its* file. Before #2871 a switch flipped in the app
changed the per-user half's file and nothing the mesh node reads — measured on
0.4.169: the app showed `ssh_enabled = off` while the root half served SSH.
Since #2871 (design A) the app shows the Mac as one device: each row comes from,
and a change goes to, the half that reads the key, by the key's group
(`config_surface::Owner`, `crates/agent-core/src/config_surface.rs:212`; the
table in [desktop-companion.md](desktop-companion.md) §5), and its banner names
both files. `roomler config ls` / `config set` as the signed-in user still reach
the per-user half, every key of its file, and print the "a second roomler daemon
is running" note that `status` and `peers` already printed — a note that had
gone silent for the console user, because the root socket's `0700` directory
refuses their `stat`; the root half's person socket is the evidence now
(`crates/localapi/src/lib.rs:5967`).

On a **one-row Mac** (FR-43 P3a, above) there is no per-user half. What answers
the console user's `roomler …` is the screen worker the root daemon starts for
them, which holds no enrollment and runs on that person's own file, and since
#3898 the note says so. After `roomler config set rc_clipboard on` it reads:

```text
note: this answer is from the screen worker of this one-row Mac.
      Its root daemon (/var/run/roomler/roomler.sock) starts it for the person at the console.
      What the worker lists and sets is your own file: your session settings.
      The device's keys (the overlay, SSH, exec) are the root daemon's:
      `sudo roomler config ls` / `sudo roomler config set <key> <value>`.
```

`config ls` ends the same way. `status` ends with "The device's own status is the
root daemon's: `sudo roomler status`.", and `peers` and `why` with "The overlay is
the root daemon's: `sudo roomler …` asks it directly." The worker cannot tell the
CLI which layout this is, because its status is the device's. So the CLI asks the
root daemon for its own status on the person socket above and reads
`gui_worker.one_row` (`agents/roomler-cli/src/localclient.rs:80-93`; the words are
in `agents/roomler-cli/src/other_daemon.rs`). When that daemon refuses, predates
the field or takes 300 ms to answer, the note keeps the two-row words, and the
command waits no longer than that. A two-row Mac prints them as before.

The root half's device-owned switches are **root's to set by design**, not by
omission: its LocalAPI is `/var/run/roomler` (`0700` / `0600`), and the person
socket it serves the console user admits, besides the safety surface, exactly
the configuration keys that are the person's own call
(`localapi::CONSOLE_PERSON_KEYS`, `crates/localapi/src/lib.rs:3683`) — never
`exec_enabled`, `ssh_enabled` or `remote_config_enabled`, which it serves
read-only and refuses to set by name (`localapi::person_may`, `:3895`). Whether
the console user should flip those from the app is the decision left open on
#2871; until it is taken, they stay with `sudo`.

The Overview's **Service** line reads the root daemon too (`System daemon
(root) · running`). Before #2871 the companion understood only Windows' answers,
and a supervised Mac — whose LaunchAgent FR-43 P2d boots out by design — read
"not installed".

### The GUI worker never outlives its daemon (#2987)

The supervisor starts the GUI worker as `launchctl asuser <uid> sudo -u '#<uid>'
… roomlerd run --supervised`, in a process group of its own, so that it can stop
the whole chain at once (`agents/roomlerd/src/macos_supervisor.rs:1469`). The same
group is why launchd's teardown of the daemon never reaches the worker. Before
#2987, a daemon that ended any way other than its clean shutdown (the watchdog's
`exit(2)` after a stall, a crash, a `kill -9`) left its worker running. That
worker stayed on the old release, its delegation was refused (`secret
mismatch`), and it held the person's single-instance lock. Each worker the next
daemon spawned then exited 0 within seconds, and after five the supervisor gave
up. Measured on the operator's MacBook on 2026-10-26: a 0.4.174 worker outlived
the 0.4.175 and 0.4.177 updates.

```mermaid
sequenceDiagram
  participant L as launchd
  participant D as root daemon
  participant W as GUI worker (the person)
  D->>W: spawn - stdin carries the secret, then roomler-lifeline/1
  Note over D,W: the daemon keeps its end of the pipe open for the worker's life
  D->>D: dies without its clean shutdown - exit(2), a crash, kill -9
  Note over W: the pipe closes - end-of-file on stdin
  W->>W: internal shutdown - a stop that completes is marked clean
  L->>D: KeepAlive starts a new daemon
  D->>D: reap - stop any worker still running run --supervised
  D->>W: spawn a fresh worker on the current release
```

| Mechanism | How | Catches |
|---|---|---|
| **Lifeline** | After the secret, the daemon writes `roomler-lifeline/1` and keeps its end of the worker's stdin open, holding it for the daemon process's whole life (`macos_supervisor.rs:1537`, `:1283`). The worker reads stdin on a thread of its own. At end-of-file it leaves through the internal shutdown an update uses, with a 15 s backstop (`agents/roomlerd/src/delegate_worker.rs:698`, `:746`). | A worker of this release, however its daemon ended |
| **Reap** | A daemon that holds no worker of its own stops every process running exactly `<exe> run --supervised` as a person (`macos_supervisor.rs:1706`, `:633`). It sends SIGTERM, waits up to 20 s, then sends SIGKILL. 20 s is longer than the worker's own 15 s backstop, so a worker still in its clean stop is never cut short. The reap runs at start, and again after a worker exits 0 within 30 s. That exit still counts towards giving up. If the LaunchAgent is loaded, a reap that stopped anything also kickstarts launchd's worker. | Workers that older releases left behind, including the ones already stranded in the field, and a lifeline a concurrent spawn leaked |
| **Diagnosis** | The give-up names its cause from how the last worker ended: 0 means another roomlerd holds the lock (found with `pgrep -lU <uid> roomlerd`, then `sudo launchctl kickstart -k system/com.roomler.daemon`), 78 means for certain that the console user has no enrollment on this Mac, or (#4379) that their config does not load and the worker no longer restores its last good copy, the worker's own line in its log saying which (#4071: a worker that finds no config exits 78, and the supervisor records no crash for it), anything else most likely means no per-user enrollment (checked with `sudo launchctl asuser <uid> sudo -u '#<uid>' roomlerd caps`; `macos_supervisor.rs:667`). A person's folder that another account owns comes first, whatever the end, with the administrator's command that gives it back, or the reason it gives none (#3802, `:761`) | A lock holder neither mechanism can identify, such as a hand-run `roomlerd run` |

⚠️ **Mixed versions are safe in both directions.** The offer is a line of its
own after the secret. A worker from before #2987 reads one line, as it always
did, and never sees the offer. A new worker under an older daemon reads
end-of-file where the offer would be, arms nothing and behaves as before. Which
release is on disk is never known at spawn time, because an update replaces the
binary under a running daemon.

⚠️ **The worker leaves as an update would, not as an OS stop.** A stop that
completes marks the run clean, so the crash-and-rollback counter never counts
it. An ephemeral device does not unenroll, and the next daemon's worker comes
up on the same enrollment. The 15 s backstop's exit is unclean on purpose: it
fires only when that stop wedged.

⚠️ The reap matches the whole command line, and nothing else: `--supervised` is
on no command line but the one `spawn_worker` builds. A hand-run `roomlerd run`,
launchd's own worker (`… run`) and the daemon (`… --config … run`) never match,
and neither does a root process.

**If a Mac is stuck anyway**, the daemon's log ends with `the GUI worker died
on arrival too many times — NOT retrying: each worker exited 0 at once: another
roomlerd holds this person's single-instance lock`. The holder is then not a
supervised worker: `pgrep -lU <uid> roomlerd` names it. Stop it, then run
`sudo launchctl kickstart -k system/com.roomler.daemon`.

**Field-verified on 0.4.181** (the operator's MacBook, 2026-10-28, both halves on
0.4.181). Before the fix, the same Mac lost its worker on 2026-10-26, as
described above.

| Test | Result |
|---|---|
| `kill -9` of the root daemon | The worker logged `delegation: our daemon is gone` 5.7 ms after the kill and recorded a clean stop 9 ms later. launchd started a new daemon at once, and its worker attached **472 ms** after the kill. Nothing was left with ppid 1, and the reap found nothing to stop |
| A worker the lifeline cannot reach. The stand-in was a process run as the person, with its argv set to exactly `<exe> run --supervised`, followed by `launchctl kickstart -k system/com.roomler.daemon` | The new daemon logged `stopping a GUI worker a previous daemon left behind … pid=<stand-in>`, and spawned its own worker 107 ms later |

⚠️ **A stopped (`SIGSTOP`) worker cannot stand in for an old one.** When its
daemon dies, the worker's process group becomes orphaned with a stopped member,
so the kernel sends the whole group SIGHUP and then SIGCONT (POSIX). roomlerd
handles SIGTERM and SIGINT, not SIGHUP (`agents/roomlerd/src/app.rs:3870`), so
the worker is gone before the next daemon's reap looks. That exit is abrupt, and
the next worker counts it as a crash (`crash_count=1`). This is harmless while
`last_known_good_version` is the running release: `should_rollback` never rolls
back to the version that is running (`crates/agent-core/src/config.rs:2826`).

### No pipe can stall the supervisor (#3080)

macOS has no `pipe2`, so Rust's std makes a pipe there with `pipe()` and marks
each end close-on-exec in two later calls. A child that another thread spawns
inside that window inherits both ends without the flag. A short-lived child
closes them when it exits. A long-lived one holds the write end for as long as
it lives, and the pipe's reader waits for an end-of-file that does not come.
Linux is not exposed: its `pipe2(O_CLOEXEC)` is atomic.

On 2026-10-29, at the 0.4.184 install on the operator's MacBook, netstate's
`route -n monitor` was spawned inside the window of the reap's `/bin/ps`: their
pids are consecutive. `ps` exited and `route` kept the pipe's write end. The
reap's `Command::output()` waited on a runtime worker, before the supervisor's
first poll, so the Mac got no GUI worker: no capture and no input until a
restart. The reap has run at every start since 0.4.181 (#3014). The hang
showed once in two starts.

```mermaid
sequenceDiagram
  participant S as supervisor - the reap
  participant N as netstate - another thread
  participant P as /bin/ps
  participant R as route -n monitor
  S->>S: pipe() for the stdout of ps - not yet close-on-exec
  N->>R: spawn - R inherits both ends of that pipe
  S->>S: mark both ends close-on-exec - too late for R
  S->>P: spawn with the pipe as stdout
  P-->>S: the rows, then exit
  Note over S,R: R still holds the write end - end-of-file never comes
  Note over S: before the fix - output() blocks for good
  Note over S: since the fix - ps has exited, so the reap drains what is buffered and goes on
```

| Side of the race | Since #3080 | Where |
|---|---|---|
| **The reader** | The reap reads `ps` until `ps` **exits**, never until end-of-file, within 10 s, on the blocking pool. The child is reaped either way. A `ps` that fails or runs out of time only skips the reap, which leaves things as they were before #2987 | `agents/roomlerd/src/macos_supervisor.rs:1764`, `:1713`; `crates/tunnel-core/src/child.rs:86` |
| **The holders** | The two long-lived children spawned at start, `route -n monitor` and the worker chain, mark every descriptor above stderr close-on-exec between `fork` and `exec`. Neither keeps a pipe but its own stdio | `crates/tunnel-core/src/child.rs:450`, `crates/tunnel-core/src/overlay/netstate.rs:1701`, `macos_supervisor.rs:1504` |
| **A second reader** | netstate's `route -n get` is read the same bounded way, within 5 s | `crates/tunnel-core/src/overlay/netstate.rs:1411` |

⚠️ **Restoring a Mac on a release without the fix.** Kill the daemon's own
`route -n monitor` child by its PID, after checking that its parent PID is the
daemon's, never by pattern. The supervisor carries on within milliseconds, and
netstate respawns its monitor by itself (#1867). Restarting the daemon
(`sudo launchctl kickstart -k system/com.roomler.daemon`) works too, but it
rolls the race again: check that `state action=` follows `supervisor ON` in the
log.

⚠️ **The sweep is for long-lived children only.** It costs a `fork` where std
would use `posix_spawn`, and up to 65,536 `fcntl` calls in the child. The other
long-lived macOS children, such as the recorder's own `posix_spawn`, SSH shells
and long `exec` sessions, are not swept yet (#3082). Until they are, one narrow
window stays open: the `fork` path waits on an exec-error pipe of its own, made
the same non-atomic way, so an unswept long-lived child spawned inside that
window would hold the swept spawn until it exits.

### Paths, logs, limits

| | Path |
|---|---|
| App bundle | `/Library/Roomler/roomlerd.app` (executable `roomlerd`). ⚠️ Renaming the bundle voids the TCC grants — FR-46 P5b did rename it, which is why the `.pkg` postinstall tells you to re-approve **Roomler Daemon** and delete a stale **Roomler Agent** entry |
| Per-user config | `~/Library/Application Support/live.roomler.roomler/config.toml` |
| Root config | `/etc/roomler/config.toml` |
| Per-user log | `/tmp/roomlerd.err.log` |
| Root log | `/var/log/roomler/daemon.log` |

Video encodes in hardware through VideoToolbox, H.264 and HEVC: the FFmpeg
cascades carry `h264_videotoolbox` and `hevc_videotoolbox`
(`agents/roomlerd/src/encode/ffmpeg/encoder.rs:115`, `:179`), and the macOS
release builds `ffmpeg-encoder`; a MacBook's probe advertises both cells
([encoders.md](encoders.md)). Software H.264 (openh264) and VP9-4:4:4 (libvpx)
are offered too. There is no AV1 encode: Apple ships AV1 decode only. Remote
audio capture is unavailable on macOS today (FR-97 P2a). A second organization
gets a utun of its own, as on the other two platforms (run on macOS 15, FR-97
P1d).

### Uninstall

```bash
curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- --uninstall
```

The same command as on Linux — [Uninstall: every platform](#uninstall-every-platform)
has what it removes and in which order. On a Mac it boots both halves out
through launchd before a single file goes, for every account that has the
per-user half, and it resets the two privacy grants while the bundle that names
them still exists, so a fresh install asks again instead of showing a toggle
that is ON for a binary that is gone.

Remove the device row(s) in the admin UI too: a Mac that ran the root half as a
row of its own is two rows, a one-row Mac is one, and deleting them releases the
overlay lease.

## After install: the companion opens, and starts at login (FR-84 D6)

Every install path ends with the daemon starting, so the **daemon** opens the
companion — once — with the **Welcome tour**: this device, the private network
(what it is, what it changes, an **Enable** button), who may view this screen,
where received files land, start at login. The tour shows at every start until
the person finishes or skips it (per-user state), and is reachable again from
the tray (**Welcome tour…**) and Settings.

| Install path | Who opens it after install | Login start |
|---|---|---|
| Windows perMachine — wizard, `install.ps1`, MSI | the **SCM service host** (LocalSystem), into the console session with the console user's own **non-elevated** token (`WTSQueryUserToken` + `CreateProcessAsUserW`, no inherited handles) | `HKLM\Software\Microsoft\Windows\CurrentVersion\Run\Roomler Desktop` = `"<install dir>\roomler-desktop.exe" --autostart` — written by the elevated `service install --as-service` (MSI custom action), self-healed at every service start, removed by `service uninstall --as-service` |
| Windows perUser — wizard, `install.ps1 -Role daemon-user` | the **worker** (the Scheduled Task, as the user) — `CreateProcessW` with `bInheritHandles = FALSE` | `HKCU\…\Run\Roomler Desktop` — written by the per-user `service install`, the worker at each start and the companion's first run; removed by `service uninstall` |
| Ubuntu / Debian — `install.sh` (user or `--system`) | the **daemon**, via `systemd-run` as its own transient unit (never in the daemon's cgroup) into the active `Class=user` graphical session — it waits for the companion `.deb`, which `install.sh` installs after the daemon's | the package's `/etc/xdg/autostart/roomler-desktop.desktop` (`--autostart`) |
| Fedora / RHEL family / openSUSE — `install.sh` (FR-93 P6d) | the same: the daemon from the tarball, then the companion **`.rpm`**, which `install.sh` installs with `dnf` (`zypper`, `yum`) so its libraries come from the distro's own repositories | the same autostart file, from the `.rpm` |
| macOS — `.pkg` | the package's postinstall (the `com.roomler.desktop` LaunchAgent) — unchanged | the same LaunchAgent (`RunAtLoad`) |

```mermaid
flowchart TD
  S[daemon starts] --> M{marker exists?}
  M -- yes --> X[done: never again for this install]
  M -- no --> O{companion_autostart on?}
  O -- no --> N[nothing, no marker]
  O -- yes --> E{enrolled?}
  E -- no --> W[wait: re-check every 3 s for 10 min]
  E -- yes --> F{fresh install?<br/>last_known_good_version unset}
  F -- "no (an upgrade)" --> A[marker: adopted, launch nothing]
  F -- yes --> C{companion installed<br/>and a user signed in?}
  C -- no --> W
  C -- yes --> R{already running?}
  R -- yes --> K[marker: already_running]
  R -- no --> L[write marker FIRST, then launch --first-run]
```

The rules that matter (`agents/roomlerd/src/companion/launch_once.rs`, `decide`):

- ⚠️ **One launch per install, never a resurrection.** The marker
  (`companion-first-launch.json`: `%PROGRAMDATA%\roomler\roomler\` for the SCM
  host, else next to the daemon's `config.toml`) is written as a new file
  BEFORE the spawn: the first writer wins, and a failed write launches nothing.
  The one in the machine folder is made by handle below that folder, with
  SYSTEM and Administrators alone (FR-145 P3a,
  `agents/roomlerd/src/companion/launch_once.rs:181`); one anywhere else with
  `create_new`. A companion the person quit stays quit across daemon restarts.
- ⚠️ **An upgrade is not an install.** `last_known_good_version` is unset until a
  daemon has run healthily for five minutes, so a host upgrading into D6 is
  *adopted* (marker written, nothing opened by the launcher). Its people meet the
  tour the next time their companion starts — at login, or straight after the
  update where the service's version refresh restarts a running companion.
- **Nobody signed in** (an RMM install, a headless box): no marker; the login start
  covers the first person to sign in.
- **Pre-enrollment starts wait**: the wizard's MSI starts the service before it
  enrolls and places the companion, so the launcher re-checks for ten minutes.
  The wizard also starts a **per-user** daemon right away now (its Scheduled
  Task used to wait for the next logon), as `install.ps1` always has.
- The marker records what happened (`launched`, `adopted`, `already_running`),
  and the daemon log says it: `companion launch-once …`. The companion logs its
  own `startup … action=Show("welcome")` in its `desktop.log`.

**Opting out.** A person: the companion's **Start at login** toggle (Settings, or
the tour) — per-user Windows deletes the `HKCU` value; per-machine Windows records
the choice and an `--autostart` launch exits at once; Linux writes
`~/.config/autostart/roomler-desktop.desktop` with `Hidden=true`; macOS points at
**System Settings → General → Login Items**. The whole device:
**`companion_autostart = false`** (Settings → Device configuration, or `roomler
config set companion_autostart false`) — no post-install launch, the Windows Run
value removed at the next service start, and any `--autostart` launch leaves.
⚠️ The machine-wide Run value starts a companion in **every** interactive session,
RDP ones included: on a multi-user server, this switch is the one to turn off.
The consent prompt does not depend on it — a prompt still starts the companion
when one is needed (FR-27).

## Keeping it updated

| Component | Mechanism |
|---|---|
| `roomlerd` (daemon hosts) | Self-updater polls `/api/agent/latest-release` (4 h timer + startup cooldown; a check that fails on the NETWORK — DNS, connect, timeout — rechecks after 5, 15, then 60 min instead of the full interval, #1755, while a verdict such as a 403 rate limit keeps the interval), verifies SHA-256, hands off to MSI / `dpkg` / `installer` and restarts, but not over live work: a remote-control session, an SSH connection, an exec run, a transfer or a recording defers the periodic check by the hour, seven times at most ([below](#an-update-waits-for-live-work-3429)). A per-user Linux daemon cannot write `/usr`: there a root update helper (`roomler-update.service`) installs, and the daemon restarts onto the new binary once nothing it serves would be cut (FR-96). Admins can force it fleet-wide or per device (`POST …/agent/update`), since FR-156 P2a with a deadline for the device's live work, which a Windows device and a Linux system install wait for since FR-156 P2b ([below](#an-operators-push-and-its-deadline-fr-156-p2a)); ⚠️ `delivered: true` means only that the push reached the device's live socket — a device with `auto_update = false` ignores it and logs `update trigger dropped — auto-update is off on this device` (#1689). Crash-looping updates roll back to the last known-good version. On a Windows service install the post-install watcher's last act is to **settle** the `Roomler` service: it waits out a stop still in flight, starts the service when it reads STOPPED, and trusts RUNNING only after 15 s unbroken. Windows Installer's Restart Manager can stop the freshly installed service *after* the install has finished, and a single `sc start` answers 1056 ("already running") for a service that is still stopping (#2711). `last-install.json` records what it saw (`service Roomler: running (1 start; seen StopPending→Stopped→Running)`). The watcher writes its verdict without `println!` (#2934, #2935): an update driven by `roomler exec … self-update` leaves it the exec's stdout, whose reader is gone by then, and the panic that followed was filed as an agent crash |
| `roomler` CLI (tunnel-only hosts) | `roomler self-update` (same proxy origin): since FR-97 P6b the release's `.asc` is checked against the pinned key on every OS, and Linux and macOS install too, the tarball or (where dpkg owns the binary) the `.deb` ([`tunnel-install.md` §10](tunnel-install.md)). On daemon hosts the MSI/.deb owns the binaries — the shim's `self-update` refuses by design |
| `roomler-desktop` | Not in either MSI: the daemon refreshes it itself at start when the companion's recorded version differs from its own — looks its own release up in the update feed on roomler.ai, never at GitHub's API (#3818, [above](#enrollment--what-every-path-does)), downloads the signed asset, stages it beside the old EXE, stops the running companion **by PID** (found by the path it was started from, never by image name), promotes the new file and starts it again in the same session (`agents/roomlerd/src/companion.rs`, `swap`). ⚠️ **One refresher per install**: on a Windows service install that is the service host — the worker it spawns skips, because two refreshers raced and left the old companion running, holding the single-instance lock (#1686). A refresh that fails is retried every 4 h, and within minutes while the tray is too old to connect ([below](#a-tray-older-than-its-daemon-windows-3781)) |
| wizard | Fetch-latest by nature; `setup-v<V>` is cut with every `agent-v<V>` (the lockstep job in `release-agent.yml`) |

### An update waits for live work (#3429)

An install restarts the daemon, and the restart ends what it serves: a
remote-control session, an SSH connection, a tunnel flow, a Fleet RPC `exec`
run, a file transfer, a recording. So the periodic check defers while any of them is live,
on the budget transfers always had, and so does the check a daemon runs early
when its control socket comes back after an hour or more down (#4245). It
reads one model, `Busy` (`agents/roomlerd/src/busy.rs:32`), the same one the
per-user Linux daemon's restart onto a replaced binary reads
([linux-self-update.md](linux-self-update.md#the-per-user-daemon-onto-the-new-binary-p2b)).

```mermaid
flowchart TD
    C["the periodic check is due"] --> B{"Busy, read now"}
    O["the control socket is back<br/>after 1 h or more down"] --> B
    B -- "nothing live" --> I["check, and install a newer release"]
    B -- "live work, a move of the control path<br/>in the last 10 min, or an install in flight" --> D{"7 defers in a row already?"}
    D -- "yes: live work alone" --> F["install anyway,<br/>with a warning that names the work"]
    D -- "yes: a move, or an install in flight" --> BS{"a day of them, and the<br/>control path still for 2 min?"}
    BS -- "yes: D6's backstop" --> F
    BS -- no --> M
    D -- "no: live work" --> R{"the recheck after the outage,<br/>the control path moved too,<br/>and no hold just before?"}
    R -- no --> H["defer, check again in 1 h"]
    R -- yes --> HO["hold once, uncounted:<br/>read again in 10 min"]
    D -- "no: only a move, or an install in flight" --> M["defer, check again in 2 min (R5b)"]
    H --> B
    HO --> B
    M --> B
```

| What is live | What the periodic check does | Where |
|---|---|---|
| nothing | checks, and installs a newer release | `periodic_gate_with`, `agents/roomlerd/src/updater.rs:4207` |
| a remote-control session, an SSH connection, a tunnel flow, a Fleet RPC run, a transfer or a recording | defers, and checks again in 1 h | `TRANSFER_DEFER_RECHECK`, `agents/roomlerd/src/updater.rs:77` |
| only a move of the control path in the last 10 min ([what counts](#what-counts-as-a-network-move-fr-156-d6)), or an install of the daemon's own in flight (FR-156 P2b) | defers, and checks again in 2 min (R5b) | `NET_DEFER_RECHECK`, `agents/roomlerd/src/updater.rs:98` |
| live work alone, after 7 defers in a row | installs anyway, and warns what it cuts: a device that is never idle still takes a release about 7 h after it was due | `MAX_CONSECUTIVE_DEFERS`, `agents/roomlerd/src/updater.rs:84` |
| a move of the control path or an install in flight, after 7 defers in a row | defers again, and checks again in 2 min, live work counted or not; after a day of them, installs at the first look whose control path has been still for 2 min, with the warning (FR-156 P2b, D6's backstop, [below](#the-devices-half-a-push-waits-for-live-work-fr-156-p2b)) | `decide_defer`, `agents/roomlerd/src/updater.rs:187`; `WedgeClock::due`, `:4673` |
| live work beside a move of the control path, at the recheck after a long outage, under the cap | holds once, counts no defer, and reads again in 10 min (#4407, below) | `OUTAGE_RECHECK_HOLD`, `agents/roomlerd/src/updater.rs:4261` |

- **What counts.** A session in the daemon's registry. An SSH connection the
  daemon serves, or carries to the Windows service on port 2223 (FR-105,
  `agents/roomlerd/src/ssh_service.rs:914`), while its client was heard within
  the last 90 s (FR-156 P1): the server asks a quiet client every 30 s, and
  any packet back is heard, so an idle session whose client answers counts, and
  one whose client stopped answering stops counting 90 s after its last packet,
  though it stays open until its own timeouts end it
  ([roomler-ssh.md](roomler-ssh.md)). A tunnel flow that moved bytes, either
  way, within the same 90 s: a forward's, a SOCKS5 listener's, the exit side's
  for another device, and a CONNECT through the netstack's SOCKS5 front
  ([tunnels.md](tunnels.md#an-update-waits-for-a-flow-that-moves-bytes-fr-156-p1)).
  The 90 s are read on a clock that counts the time the host slept (Linux
  `CLOCK_BOOTTIME`, macOS `CLOCK_MONOTONIC`, Windows `QueryPerformanceCounter`),
  so a laptop that slept an hour does not read its last packet as recent.
  `ROOMLERD_LIVE_WORK_PROOF=0` counts as before FR-156: every open SSH
  connection, and no flow. Each process reads the switch from its own
  environment. On Linux it goes in `/etc/default/roomlerd`, the system unit's
  `EnvironmentFile` (`agents/roomlerd/packaging/linux/roomlerd.service:47`),
  or in a drop-in of the per-user `roomler.service`. On the default two-row
  Mac, whose person's half is the LaunchAgent, it goes in each half's own
  launchd plist, under `EnvironmentVariables`, since each half reads its own:
  the root daemon's
  (`agents/roomlerd/packaging/macos/com.roomler.daemon.plist:77`) and the
  person's LaunchAgent's
  (`agents/roomlerd/packaging/macos/com.roomler.agent.plist:53`). On a
  supervised Mac (`macos_supervise_gui_worker = true`: a one-row Mac, and a
  supervised two-row Mac, whose package removes the LaunchAgent,
  `agents/roomlerd/packaging/macos/postinstall:390-391`) the root daemon's
  plist is enough: its worker starts through `sudo`, which drops the root's
  environment, so the supervisor hands the switch the root reads to that
  worker ([FR-156 P1d](fr/FR-156-update-never-cuts-live-work-by-surprise.md#kill-switches),
  `worker_env_args`, `agents/roomlerd/src/macos_supervisor.rs:478`). A
  package update writes the plists anew
  (`agents/roomlerd/packaging/macos/postinstall:433`,
  `agents/roomlerd/packaging/macos/postinstall:628`), so set it again
  after one. On Windows `roomlerd set-service-env-var` and `restart-service`
  set it for the `Roomler` service and for its worker: a SystemContext worker
  inherits the service's environment, and one started as the person is handed
  the switch ([FR-156 P1c](fr/FR-156-update-never-cuts-live-work-by-surprise.md#kill-switches),
  `worker_switches`, `crates/tunnel-core/src/env.rs:361`), so the 2223 server
  and the worker's count agree. If the worker cannot be started with it, it
  is started without it, and the service's log says so in a WARN that names
  FR-156 P1c. A machine-wide value reaches the service and a SystemContext
  worker only after a reboot; the person's worker reads one at its next start
  where the service reads none, since a value the service reads is the one
  handed on. A Fleet RPC command for as long as
  it runs, 5 min at most, counted by the exec engine for each run
  (`agents/roomlerd/src/exec.rs:2400`); a command an SSH session runs
  belongs to that connection and is not counted twice. On a Windows device
  anchored for SYSTEM exec (FR-94), a command the `Roomler` service runs for
  the worker, from its claim until its result is posted, which the worker asks
  the service for at each decision ([below](#a-command-the-system-service-runs-4244)).
  A transfer or a recording, as since rc.19 and FR-85 ([recording.md](recording.md)).
- **An operator's push waits for live work until its deadline (FR-156 P2b).**
  `POST …/agent/update` (`rc:agent.update`) carries a deadline since FR-156
  P2a, 15 min unless the operator picks another. A Windows daemon and a Linux
  system install advertise `update-wait` and let their live work end first,
  for up to that long; they wait out a network move or an install in flight
  whatever the deadline, and at the deadline they install over what is still
  live and say what they cut, in the daemon's log:
  `forced update proceeding despite: 1 remote-control session(s)`
  ([below](#the-devices-half-a-push-waits-for-live-work-fr-156-p2b)). A daemon
  older than P2b, and one with `ROOMLERD_UPDATE_DEADLINE=0`, install a push at
  once, as before: they skip the gate and keep only the 5-min install-storm
  cooldown. On a Mac and on a per-user Linux install, the root update helper
  takes a push as before P2b, until P2c and P2b2 bring its wait.
- **The recheck after a long control-socket outage waits too (#4245).** A
  daemon whose control socket comes back after an hour or more down checks for
  an update at once, for a push it may have missed while the socket was down
  (`UPDATE_RECHECK_AFTER_DOWN`, `agents/roomlerd/src/signaling.rs:679`). That
  check is the periodic one run early: the same gate, the same cooldown, and
  the same seven defers, so a recheck that defers spends one, and one at the
  cap installs anyway as the timer's would. Until #4245 it took the push's way
  and installed over whatever was live. No session of that organization
  outlives an hour without its socket (FR-138 keeps one for 120 s at most), but
  an SSH session on the mesh does, and so does a session another enrollment of
  the daemon serves; and a long outage often ends on a network that just moved.
  Each ask names who asked (`UpdateAsk`, `agents/roomlerd/src/updater.rs:3275`),
  and one function picks the cycle's way (`cycle_arm_with`,
  `agents/roomlerd/src/updater.rs:4344`).
- **A recheck that finds live work beside a network move holds once (#4407).**
  The move can end an SSH session on the mesh that the daemon still counts.
  The daemon hears the end only once the mesh carries it: within about a
  minute when the session had output in flight, and at the SSH server's
  10-minute inactivity timeout for a quiet one
  (`agents/roomlerd/src/ssh.rs:689`). Since FR-156 P1 a quiet one stops
  counting sooner, 90 s after its client's last packet, so a recheck later
  than that does not hold for it. So a recheck that the gate would defer
  for live work beside a move in the last 10 min holds instead. It runs no
  check, counts no defer, and reads `Busy` again after `OUTAGE_RECHECK_HOLD`,
  the move's own 10 min (`agents/roomlerd/src/updater.rs:4261`; the hold,
  `:4367-4387`; the loop's arm, `:3817-3832`). The move came before the
  recheck, so that read is the first check after R5b's window. A session the
  move ended is gone by then, and the check installs. A session still live
  defers by the hour and counts, as the recheck did before, so a device that
  is never idle is forced 10 min later than before, never sooner. There is
  one hold per recheck: the read after it is the timer's cycle, which never
  holds, and a recheck right after a hold takes the rule above (`after_hold`,
  `:3614`). At the cap the recheck takes the timer's rule and never holds:
  live work alone forces, as before, and since FR-156 P2b a move defers
  again, rechecked in 2 min. The timer's cycle, a
  push and the boot path are unchanged. A Mac is not on this path: its helper
  reads the recheck as a plain wake (FR-151), under its own rule.
- **Only the process that installs is asked**, and it counts only what it
  serves itself:

| Install | Who decides to install | What it waits for |
|---|---|---|
| Windows, per-user (the Scheduled Task) | the daemon | all of it |
| Windows, machine: attended or SystemContext (the `Roomler` service) | the worker the service runs | all of it: the SSH sessions it carries to the service, and since #4244 the Fleet RPC commands the service runs itself for an anchored device (FR-94), which the worker asks the service for at each decision ([below](#a-command-the-system-service-runs-4244)) |
| Linux, system (`roomlerd.service`, root) | the daemon | all of it |
| Linux, per-user, with the root update helper | the helper, which asks nothing | nothing has to: the install replaces the binary under a daemon that runs on, and the daemon restarts onto it once `Busy` reads idle, or at its 24 h ceiling |
| Linux, per-user, without the helper | the daemon, where it can install at all | all of it |
| macOS, either half or both (FR-151) | the root update helper (`com.roomler.update`), which reads both halves the package's post-install restarts: the root daemon over its system socket, and the console person's daemon through a child it starts as that person | all of it, in both halves, on the same budget. A half it cannot read counts as live work; a half that is not running, or nobody at the console, as none. R5b reads the root half's network alone |

On a Mac the helper decides between two readings of `live_work`, a read-only
LocalAPI verb (`helper_gate`, `agents/roomlerd/src/helper_gate.rs`;
[FR-151](fr/FR-151-mac-update-waits-for-live-work.md); the cycle, each Mac and
each log line are in [the helper's gate](#macos-the-root-update-helpers-gate-fr-151)):

| | The helper on a Mac |
|---|---|
| reads | the root half over `/var/run/roomler/roomler.sock`, kept only when root serves it; the console person's half through `roomlerd one-row-home live-work`, started as that person (FR-147's child: its check of itself first, no file read or written, one bounded line back) |
| keeps | the budget in `update-defers.json` beside `update-attempt` in root's log folder (`{"v":1,"defers":3,"next_due":…}`, 0600, read strictly), so a reboot keeps the count. Only a due cycle counts: a wake inside a chain never does |
| waits | in place after a defer: it reads again when `next_due` comes, or at a wake at most once a minute, and exits on the opt-out, a manual install, SIGTERM, or after 8 h awake. SIGTERM also ends a check or a download in progress, without installing |
| skips the wait | an operator's push to the root half's row: over everything. A push to the person's row, or their "Apply update" (a `roomlerd self-update` as that person, which records the ask in the daemon behind their own socket): over their own sessions and the root half's remote-control sessions, never over its SSH connections, tunnel flows, runs, transfers or recording, its network transition, or a root half it could not read. An ask the root half held lapses after 10 minutes, and the update then waits for both halves. What the command prints is in [the helper's gate](#macos-the-root-update-helpers-gate-fr-151) |
| kill switch | `sudo touch /etc/roomler/install-over-live-work`: it installs with no reading, as before FR-151 |

- **What the log says.** Each defer: `auto-updater: deferring — live work a
  restart would cut, or the network just moved busy=1 remote-control session(s)
  consecutive_defers=1 next_check_secs=3600 cycle=periodic`, and
  `cycle=outage_recheck` on a recheck after a long outage. Once the budget is
  spent: `auto-updater: forcing update after 7 consecutive defers`, with the
  same `busy=` and `cycle=`. The recheck starts with `control WS recovered
  after a long outage — requesting the update recheck down_mins=61
  update_check_fired=true`. A recheck that holds once (#4407) logs
  `auto-updater: deferring once, uncounted — the network just moved, and the
  live work counted may have ended with it busy=1 SSH connection(s), the
  network moved in the last 10 min consecutive_defers=0 next_check_secs=600
  cycle=outage_recheck`. The read 10 min later is the timer's, with
  `cycle=periodic`. A recheck inside the cooldown logs `auto-updater:
  recheck suppressed by recent-install cooldown; the timer checks next
  cycle=outage_recheck`. On a Mac the helper writes its own lines, to
  `/var/log/roomler/update.log`: each one, and what it means, is in
  [the helper's gate](#macos-the-root-update-helpers-gate-fr-151) below.

#### What counts as a network move (FR-156 D6)

R5b defers an update for 10 min after the network moves, because on a
corporate path a restart beside a VPN's transition can lock the machine out
until the next transition. Since FR-156 D6 the move it waits out is a move of
the **control path**, the way the daemon reaches its server. netstate stamps
such a move apart from its Major, from the same change
(`last_control_path_move_within`,
`crates/tunnel-core/src/overlay/netstate.rs:571`), and
`net_transition_recent` reads that stamp (`agents/roomlerd/src/updater.rs:232`;
`gate_moved`, `:6277`). `busy::now` fills `Busy`'s move from it
(`agents/roomlerd/src/busy.rs:139`), so every gate that reads `Busy` waits out
the same move: the periodic check and its cap, the recheck's hold after a long
outage, the warning an operator's push logs, the per-user Linux daemon's
restart onto a replaced binary, and a Mac's update helper, through
`live_work`. Every other reader of netstate keeps its Major.

| What changed | netstate's Major | A move for the update gate |
|---|---|---|
| the far lookup moved: onto another interface or gateway, or a full-tunnel VPN that connects, reroutes or drops, or this device's own exit coming or going | yes | yes |
| the uplink beneath an active exit moved | yes | yes |
| the route to the server moved: the lookup toward the address the control connection is connected to took another interface or gateway, or newly fails or newly answers, as when a split-tunnel VPN starts or stops routing the server's own address (FR-156 P2b1b) | no, on its own | yes |
| an address was lost on the interface the lookup, the uplink or the route to the server leaves by, before or after the change: a lease renumbered, an IPv6 temporary address that expired, a full-tunnel VPN's adapter at its disconnect, or a split tunnel's that routes the server | yes | yes |
| an interface that none of them leaves by ended, or lost an address: a container's, a pod's or a WSL adapter's | yes | no |
| an address or an interface came, every lookup stayed, and nothing was lost | no | no |

- **Why.** Before D6, R5b waited out any Major, and an address lost on any
  interface is one, a link-local IPv6 address too, since the sample skips
  only loopback. A Docker host or a CI runner, where a stopped container takes
  its host-side interface with it, a cluster node whose pods come and go, and
  a Windows host whose WSL or Hyper-V adapter comes and goes read a move
  often, and an update there could wait out the cap. Those interfaces carry
  neither the lookup nor the uplink, so their end no longer holds an update. A
  corporate full-tunnel VPN that reroutes still does: it moves the lookup.
- **The rule** (`lost_on_control_path`, `netstate.rs:446`). The
  interfaces are the lookup's, the uplink's and each route to the server's, for
  both address families, before and after the change, named the way the lookup
  names them: by the interface index on Windows, by the device's name on Linux
  and macOS, where an alias's address (`eth0:1`) counts for its device. An
  interface that ended lost every address it held. A split-tunnel VPN moves
  neither the lookup nor the uplink. When it routes the server's own address,
  it moves the route to the server, so its connect and its disconnect each hold
  an update
  ([FR-156's Decision 16](fr/FR-156-update-never-cuts-live-work-by-surprise.md#decisions),
  built in P2b1b); one that routes only other addresses holds none.
- **The route to the server** (FR-156 P2b1b). Its address is the TCP peer of
  each control socket, noted at the connect (`note_control_peer`,
  `agents/roomlerd/src/ws_connect.rs:421`): the last one per server (a redial
  goes where the last connect went), each address once, for at most 8 servers
  (`CONTROL_PEERS_CAP`, `netstate.rs:588`), and never a loopback peer.
  The control socket dials no HTTP proxy, so the peer is the server's own
  address. netstate looks up the route toward each at every
  sample (`sample_server_routes`, `netstate.rs:663`), with the lookup it
  already runs toward a far address: `GetBestRoute2` in-process on Windows,
  one `ip route get` on Linux and one `route -n get` on macOS. A move is an
  address both samples hold whose lookup took another interface or gateway,
  or newly fails or newly answers (`diff`, `netstate.rs:326-330`). An address
  in one sample only (a first connect's, or a new server's) is a baseline and
  no move: a connect to an address new to netstate pokes it, and it looks the
  address up as a baseline (`with_baselines`, `netstate.rs:687`), never in
  place of a route it already holds. A sample runs when netstate starts and
  after each burst of the OS's own route and address notifications (750 ms
  quiet, at most every 3 s in a storm), never on a timer, so the lookups add
  no wake-up of their own.
- **Not a Major.** P2b1's causes are each a Major too. A move of the route to
  the server alone is not: it moves no socket the other lanes reconcile, so
  netstate publishes it as the same immaterial wake-up that burst always was,
  with the control path's flag set, and every other reader of netstate reads
  it as before. A split tunnel's disconnect is a Major all the same when its
  adapter's address is lost.
- **Not damped.** netstate's flap cooldown demotes a Major to a Minor, to
  spare the lanes a Major fires: a move of the control path within 2 min of
  the last such move, and any other Major (a container's end, or this device's
  own exit coming or going) within 2 min of any Major (FR-165 P1). The control
  path's stamp fires nothing, and the cooldown would hide the second of two
  moves of the lookup inside 2 min, so every move of the control path
  stamps, a move of the route to the server that changed nothing else too
  (`netstate.rs:1021`). The monitor writes the stamp itself,
  before it tells any subscriber, so the gate cannot miss a move to a lag.
- **The cap never forces over a move (FR-156 P2b).** A move defers by 2 min,
  as before. At the cap, after 7 defers in a row, a move defers again, 2 min at
  a time, while live work alone is still forced over, with the warning. After
  a day of moves, the cap and a push install at the first look whose control
  path has been still for 2 min, with the warning: D6's backstop
  ([below](#the-devices-half-a-push-waits-for-live-work-fr-156-p2b)). With
  `ROOMLERD_UPDATE_DEADLINE=0` the cap forces after 7 defers in a row, about
  14 min, as before P2b.
- **The switches.** `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` waits out any Major,
  as before D6, whatever the next switch says. `ROOMLERD_UPDATE_SERVER_ROUTE=0`
  keeps no control socket's address and looks up no route toward the server,
  so the control path is the lookup and the uplink alone, as before P2b1b
  (`server_route_enabled`, `netstate.rs:581`). Each is set where
  `ROOMLERD_LIVE_WORK_PROOF` is
  ([above](#an-update-waits-for-live-work-3429)), and so is FR-165's
  `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN` (below). A Windows service and a
  supervised Mac's root daemon hand all three on to their worker the same way
  (`LIVE_WORK_SWITCHES`, `crates/tunnel-core/src/env.rs:341`). On
  Windows the worker runs the update gate and dials the control socket. A
  Mac's helper reads the root half's move alone
  (`agents/roomlerd/src/helper_gate.rs:240`), so there the root daemon's own
  values decide.
- **The log.** netstate's line says which a change was:
  `netstate: network changed severity=Major control_path=false real_move=false
  server_route=false absorbed=0 sample_ms=2 delta.summary=default_moved=false …`
  for a container's interface, and `control_path=true real_move=true` for a
  move of the lookup. `real_move` is the window the change spends under the
  flap cooldown (FR-165 P1): `true` for a real move, which a published Major
  spent and a demoted one was damped by, and `false` for this device's own
  exit coming or going and for an interface off the control path, which any
  recent Major damps. A Minor spends no window, and the field names its class
  alone. So a line demoted with `control_path=true real_move=false` is this
  device's own exit after another Major, and every demoted line that says
  `real_move=true` has a published `real_move=true` Major in the 2 min before
  it. With `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0` it reads the split from
  before P1: every Major but the device's own exit is a real move. A change
  that lost an address ends its summary naming the interfaces that lost one,
  two at most and then how many more: `lost=veth1a2b`, or
  `lost=vEthernet (WSL),veth1a2b,+2` (FR-165 P0). A move of the route to the
  server that changed nothing else logs
  `netstate: the route to the server moved severity=Minor control_path=true
  real_move=true server_route=true …`, its summary ending
  `server=<address> via <interface>`, so every `network changed` line stays a
  material change.

#### An operator's push and its deadline (FR-156 P2a)

An operator's push (`POST …/agent/{agent_id}/update` for one device,
`POST …/agent/update` for many) used to say only "install now". Since FR-156
P2a it also says how long the device may wait for its live work to end first:
the push's **deadline**. The server resolves it and always sends a number,
and gives each push an id that the device's report names. P2a is the server
and the devices page. The daemon's half is FR-156 P2b
([below](#the-devices-half-a-push-waits-for-live-work-fr-156-p2b)): a Windows
daemon and a Linux system install advertise `update-wait` and wait. Every other
daemon still installs at once, and the page says so for each target.

```mermaid
sequenceDiagram
    autonumber
    participant P as the devices page
    participant S as the server (fleet module)
    participant D as the device's daemon
    P->>S: POST …/update, deadline_secs 900 (none from a script or a release)
    S->>S: refuse a stale pin, a secondary enrollment, auto-update off (FR-2, FR-67 P7)
    S->>S: push_deadline: 900 when none, at most 25200, 0 with rc.update_wait off
    S->>D: rc:agent.update, deadline_secs 900, push_id p
    S-->>P: each target: delivered, waits, push_id p, deadline_secs 900
    Note over P: the row reads update sent, no answer yet, until a word names p
    Note over D: a daemon older than P2b ignores both fields and installs at once
    D->>S: from P2b, the next beat's caps: update_wait, push_id p, its state
    S->>S: the caps replace the row's, as every beat's do
    P->>S: the list again, every 30 s while the push is open
    S-->>P: the row, with its word
```

The deadline the frame carries (`push_deadline`,
`crates/modules/fleet/src/agent.rs:2424`):

| The body's `deadline_secs` | `rc.update_wait` | The frame's `deadline_secs` |
|---|---|---|
| absent: a script, a release's push, a page older than P2a | on | 900, 15 min (`PUSH_DEADLINE_DEFAULT_SECS`, `:2413`) |
| `0` | on | 0: install at once, over live work; a daemon from P2b still waits out a network move or an install in flight (W4) |
| 1 to 25200 | on | as asked |
| over 25200 | on | 25200, 7 h (`PUSH_DEADLINE_MAX_SECS`, `:2418`): the periodic budget, seven defers of an hour. Whichever budget ends first installs, so a longer deadline buys nothing |
| anything | off | 0: every push at once, as before P2a |

Each target's result (`TriggerUpdateResult`,
`crates/modules/fleet/src/agent.rs:2345`; `Push::to`, `:2464`), and the line
the page shows for it (`pushLine`, `ui/src/utils/updateWait.ts:125`):

| `delivered` | `waits` | `push_id`, `deadline_secs` | The page's line |
|---|---|---|---|
| `false`, with `refused` and `refused_code` | `false` | absent | not updated from here: the refusal's short reason |
| `false` | `false` | absent | offline: it updates on its next periodic check |
| `true` | `false` | set | installs at once: its roomlerd does not wait for live work |
| `true` | `true` | set, deadline 0 | installs now |
| `true` | `true` | set | waits up to 15 min for its live work to end, then installs |

The device's word for the push (`UpdateWaitWord`,
`crates/remote_control/src/models.rs:2348`, on `AgentCaps::update_wait`,
`:508`), and the row's chip for it (`pushChip`,
`ui/src/utils/updateWait.ts:182`):

| `state` | Means | The row's chip |
|---|---|---|
| `waiting` | live work holds the install: `waits_for` names it in `Busy`'s words, `until_unix` is when the deadline passes | `update waits until 14:05`, the work in its tooltip |
| `installing` | the device downloads, verifies and installs it, and restarts when it is done; a session that starts during the download sends it back to `waiting` | `installing 0.4.243` |
| `up_to_date` | the device already runs the release | `up to date (0.4.243)`, for a push this page sent |
| `done` | the device installed it | `updated to 0.4.243`, for a push this page sent |
| `dropped` | the device will not act on it: auto-update is off on it, or the check, download or install start it asked for failed | `update dropped` |
| any other | a newer daemon's state, such as P3's | `update: <state>`, for a push this page sent |

| What | Where |
|---|---|
| the routes | `trigger_agent_update`, `crates/modules/fleet/src/agent.rs:2491`; `trigger_agents_update`, `:2585` |
| one push: the pin, the deadline and its id, the same for every target | `Push`, `crates/modules/fleet/src/agent.rs:2435` |
| the frame | `ServerMsg::UpdateNow`, `crates/remote_control/src/signaling.rs:2870` |
| the verb | `RpcCap::UpdateWait`, `update-wait`, `crates/remote_control/src/models.rs:1291`, matched by equality (`has_rpc`, `:1496`) |
| the switch | `RcSettings::update_wait`, `crates/config/src/settings.rs:1242` |
| what the page reads before it offers a deadline | `features.update_wait`, `crates/api/src/routes/capabilities.rs:46` |
| the page | the dialogs, each push's result and the row's chip, `ui/src/components/admin/AgentsSection.vue`; the pushes it sent, `sentPushes`, `ui/src/stores/agents.ts:1344` |

- **`waits` is not waiting.** It says that the push reached a live socket of
  the device's and that the device advertises `update-wait`, so it will wait
  if it has live work. Only the device's word says that it does. From the push
  until a word that names its `push_id` arrives, the row reads `update sent,
  no answer yet`. A control socket that reads green while the device is
  offline, such as a half-open one behind a TLS-inspecting middlebox, counts
  as `delivered`, and its row keeps that line: nothing claims a wait that
  never started.
- **One id per request.** The server mints it once per call (an ObjectId's
  hex), so every target of a bulk push carries the same one, and the device's
  word only repeats it. A word that names another push is never read as this
  one's answer.
- **Only the primary's row.** A secondary enrollment never acts on a push,
  and the server refuses one to it (`primary_org`, FR-67 P7), so the word
  rides only the primary enrollment's caps. The server keeps it as it keeps
  the rest of the caps: a hello's and every beat's caps replace the row's. It
  adds no field, writer or filter of its own, and no wire tag, so the
  composition baseline is unchanged.
- **The page follows its own pushes.** It keeps each delivered push's id and
  reads the list again every 30 s while one is open: for a device that waits,
  until its word reaches up to date, done or dropped, or 15 min past the
  deadline; for one that installs at once, for 10 min (`pushFollowed`,
  `ui/src/utils/updateWait.ts:150`). A hidden tab skips its turn. A push from
  a script or another page shows only the device's own word: waiting,
  installing or dropped.
- **Older ends.**
  - A daemon older than P2b ignores `deadline_secs` and `push_id`, since
    `ServerMsg` has no `deny_unknown_fields`, and installs at once. It
    advertises no `update-wait`, so its result reads `waits: false`, and its
    line says it installs at once.
  - A daemon from P2b behind a server older than P2a, or one rolled back to
    it, gets a frame with no number and reads it as 900 s (Decision 12): a
    push that page calls immediate waits up to 15 min on a busy device.
  - An older server drops the body's `deadline_secs` and the caps'
    `update_wait`, since neither type has `deny_unknown_fields`. The page
    ships with its server, so it never meets one.
  - A page that has not read `features.update_wait: true` offers no deadline,
    says each push installs at once, and sends `deadline_secs: 0`.
- **What the log says.** One device: `operator-triggered agent self-update
  admin=… agent=… pin=None delivered=true deadline_secs=900 push_id=…
  waits=false`. Many: `operator-triggered bulk agent self-update admin=…
  tenant=… requested=12 delivered=10 refused=1 pin=None waits=0
  deadline_secs=900 push_id=…`.
- **The kill switch.** `ROOMLER__RC__UPDATE_WAIT=false`: every push goes out
  with `deadline_secs: 0`, as before P2a, and `/api/capabilities` reads
  `features.update_wait: false`, so the page offers no deadline and says each
  push installs at once. A daemon that waits then installs at once over work
  a restart would cut, and still waits out a network move.

#### The device's half: a push waits for live work (FR-156 P2b)

From FR-156 P2b a daemon that installs its own updates, on Windows and in a
Linux system install, keeps an operator's push and installs it only when no
live work would be cut, or once its deadline has passed. A Mac's daemon and a
per-user Linux daemon under its root update helper still forward a push to
that helper, which takes it as before (P2c and P2b2 bring their wait).

```mermaid
flowchart TD
    A[rc:agent.update: pin, deadline_secs, push_id] --> K{ROOMLERD_UPDATE_DEADLINE=0?}
    K -- yes --> F[install at once, as before P2b]
    K -- no --> P[the pending push; a later push replaces it]
    P --> R{its first look}
    R -- a pin --> S
    R -- the feed: up to date --> U([up_to_date: the push ends])
    R -- the feed: the check failed --> X([dropped: the push ends])
    R -- the feed: a newer release --> S{what the gate reads}
    S -- a wedge --> W1[waiting, no deadline: look again in 60 s]
    S -- live work, before the deadline --> W2[waiting until the deadline: look again in 60 s]
    S -- nothing a restart would cut --> D
    S -- live work, at the deadline --> D
    S -- a wedge for a day, the path still for 2 min --> D
    W1 --> S
    W2 --> S
    D[installing: download and verify] --> G{the gate again}
    G -- a session started, before the deadline --> W2
    G -- the network moved --> W1
    G -- install --> I([the record kept, the installer runs])
```

What one look does (`push_step`, `agents/roomlerd/src/updater.rs:4580`), on
what `Busy` reads at that look:

| `Busy` reads | Before the deadline | At or past the deadline |
|---|---|---|
| a wedge: a move of the control path in the last 10 min, or an install of the daemon's own in flight | waits; the word names the wedge and has no `until_unix` | waits the same: the deadline never ends a wedge |
| a wedge read at every look for a day, at a look whose control path has been still for 2 min | installs, with the warning (D6's backstop) | the same |
| nothing a restart would cut | installs | installs |
| live work only | waits; the word names it, with `until_unix` | installs over it, with the warning |

| What | Where |
|---|---|
| the frame read into a push | the `UpdateNow` arm, `agents/roomlerd/src/signaling.rs:6916`; `Push`, `agents/roomlerd/src/updater.rs:4440`, `from_frame_at`, `:4470` |
| the push's arm, chosen per cycle | `cycle_arm_with`, `agents/roomlerd/src/updater.rs:4344` |
| one look, the download, the gate again, the install | `look_at_push`, `:3953`; `push_ends`, `:4093`; `keep_waiting`, `:4117` |
| the periodic gate and its cap | `periodic_gate_with`, `:4207`; `decide_defer`, `:187` |
| D6's backstop | `WedgeClock::due`, `:4673`; the quiet control path, `moved_within`, `:6296` |
| the report | `report`, `:4702`; `update_wait_word`, `:4709`; on the caps, `agents/roomlerd/src/signaling.rs:9290` |
| the record behind `done` | `record_push`, `agents/roomlerd/src/updater.rs:4809`; `done_word`, `:4865` |
| the verb | `update_wait_verb`, `:4901`; `advertises_update_wait`, `:4924`; on the caps, `agents/roomlerd/src/signaling.rs:9276` |
| the switch | `UPDATE_DEADLINE`, `crates/tunnel-core/src/env.rs:305`; handed on with `LIVE_WORK_SWITCHES`, `:341` |

- **The push.** A frame with no number reads as 900 s (Decision 12:
  `PUSH_DEADLINE_DEFAULT`, `agents/roomlerd/src/updater.rs:4408`), and a number
  over 25200 s as 7 h (`PUSH_DEADLINE_MAX`, `:4413`). The deadline runs on the
  host clock (`PUSH_CLOCK`, `:4435`), which counts the time the host slept, so a
  laptop that slept past its deadline installs at its next look. The daemon
  keeps the push's id only if it is 1 to 64 letters, digits, `-` and `_`, as
  the server mints it; a push with no such id gets no word.
- **One pending push** (`take_push`, `:4642`). A later push replaces the one
  that waits, its deadline and its pin with it, and its first look reads the
  feed again.
- **The first look.** A pin names what it installs. Otherwise the daemon reads
  the feed: a device already up to date answers `up_to_date`, and a check that
  fails answers `dropped`. Either ends the push. A check that failed on the
  network brings the timer's next check forward, as after any check (#1755).
- **The looks.** Every 60 s (`PUSH_LOOK`, `:4417`), beside the timer's own
  cycle. A push's looks leave the timer's next check and its defer count as
  they were, so neither budget spends the other's (W6). An install by either
  ends both: the timer's install records the waiting push too, unless it pins
  another version (`record_the_waiting_push`, `:4150`).
- **The gate again** (W15). An install first downloads and verifies, then
  reads `Busy` again: a session that started during the download, before the
  deadline, or a move sends the push back to waiting, and the download is
  discarded.
- **The cooldown** (W8). A push in the 5 min after an install attempt is no
  longer dropped. That install is in flight for 10 min after its marker, a
  wedge, so the push waits it out and then runs.
- **The cap never forces over a wedge** (W7). At the cap a move, or an install
  in flight, defers again, rechecked in 2 min, live work counted or not.
  Live work alone is still forced over at the cap, with the warning. Since an
  install in flight is a wedge, it now holds the periodic check too.
- **D6's backstop.** Each look notes whether it read a wedge, and a look that
  reads none starts the day again. After 24 h (`WEDGE_BACKSTOP`, `:4421`), the
  push and the cap install at the first look whose control path has not moved
  for 2 min (`BACKSTOP_QUIET`, `:4425`), with the warning. The log names the
  backstop. The word says `installing`, as for any install.
- **The report.** The word for the push rides every announcement of the
  primary enrollment's caps, the hello's and each beat's (W17), so a new state
  reaches the row within a beat, 30 s. A word that ends its push (`up_to_date`,
  `done`, `dropped`) leaves the caps an hour after it was said
  (`ENDED_WORD_KEPT`, `:4430`).
- **`done`.** Before the installer starts, the daemon writes `update-push`
  beside the `update-attempt` marker: the push's id and the version it
  installs. The next start says `done` for that push when it runs that version
  and the record is less than an hour old.
- **`dropped` at once** (W19). On the primary enrollment, a push the updater
  does not take, with auto-update off or its queue of four full, is answered
  `dropped`. A secondary enrollment drops a push with a log line and says
  nothing, as before; the server refuses one to it anyway (FR-67 P7).
- **The verb** (W16). `update-wait` is stamped beside `update_mode` at every
  announcement, never in the probe's memoized answer: on the primary
  enrollment, with auto-update on and the switch on, where this daemon
  installs itself. That is Windows, and on Linux what the daemon decided at
  its start (`linux_owner`, `:5172`): a root daemon, or a per-user daemon that
  installs in-process (the helper's kill switch is set, or there is no helper
  and the daemon can elevate). A per-user daemon under its helper, or one that
  waits for a helper, says no `update-wait`, and neither does a Mac.
- **The switch.** `ROOMLERD_UPDATE_DEADLINE=0` keeps the rule before P2b: a
  push installs at once, or is dropped inside the cooldown; the cap forces
  over a move after 7 defers; an install in flight is no input to the periodic
  gate; and the daemon says no `update-wait`, so the server reads
  `waits: false`. It is set where `ROOMLERD_LIVE_WORK_PROOF` is
  ([above](#an-update-waits-for-live-work-3429)), and a Windows service hands it
  to its worker, with a WARN that names the switch if it cannot.
- **What the log says.** `auto-updater: the operator's push waits — for live
  work a restart would cut, until its deadline` (or `— out a network move or an
  install in flight`), with `push_id`, `busy` and `until_unix`, once for each
  change of what it waits for; at the deadline, `forced update proceeding
  despite: 1 remote-control session(s)`; at the backstop, `a network move or an
  install in flight has held the operator's push for a day — installing over
  it at FR-156 D6's backstop` (the cap's says `has held updates for a day`);
  `a later operator's push replaces the one
  waiting`; and at the next start, `the operator's push the last process
  installed for is done`.

#### macOS: the root update helper's gate (FR-151)

A daemon on a Mac installs nothing. It forwards an operator's push and its
outage recheck to the helper's wake file (`run_periodic`,
`agents/roomlerd/src/updater.rs:3547-3548`; `forward_triggers_to`, `:5278`),
and the root LaunchDaemon `com.roomler.update` runs `roomlerd update-helper`,
which checks the feed, downloads, verifies and runs `installer -pkg … -target /`
(`mac_gate::run`, `:5613`). From 0.4.235 the helper first reads what each half
that the install restarts is serving, and waits while either serves live work.
Its cycle:

```mermaid
flowchart TD
    WK["launchd starts the helper: a boot, StartInterval (6 h),<br/>or a write to the wake file (a push, the person's ask, an outage recheck)"] --> PR{"the release feed"}
    PR -- "up to date" --> UP["the budget resets, and the run ends"]
    PR -- "the probe failed" --> SK["check skipped: the budget is kept,<br/>and the run ends"]
    PR -- "a newer release" --> KS{"the kill switch?"}
    KS -- "yes" --> IN["download, verify, installer -pkg"]
    KS -- "no" --> RD["read live_work from both halves"]
    RD --> AR{"the arm"}
    AR -- "a fresh ask it may honour,<br/>or a due cycle after 7 counted defers" --> FO["forced: download, verify, installer -pkg,<br/>with a warning that names the work"]
    AR -- "nothing live" --> DL["download, verify, read both halves again"]
    DL -- "still nothing live" --> IN
    DL -- "work came" --> DF
    AR -- "live work, a half it could not read,<br/>or the root half's network moved" --> DF["defer: on a due cycle the count goes up,<br/>and the next one is due in 1 h, or 2 min for the network.<br/>A wake keeps both"]
    DF --> WT{"wait in place, a look every 5 s"}
    WT -- "the due time, the kill switch,<br/>or a wake 60 s after the last cycle" --> PR
    WT -- "SIGTERM, the opt-out, its program replaced,<br/>or 8 h awake" --> EX["exit without installing,<br/>the budget kept for the next run"]
```

| Step | What the helper does | Where |
|---|---|---|
| the wake file | first, before every gate: the helper keeps its own file at the wake path (root's, mode 0666, one link) and takes its stamp (device, inode, size, modify and change times) as the wait's baseline. Where nothing is, it makes that file; anything else at the path is replaced once. It never removes the file and never reads it, so its own run changes nothing launchd watches, and one wake is one run (#4372). Making or replacing the file is a change at the path too, so that run may be followed by one more | `settle`, `agents/roomlerd/src/helper_gate.rs:751`; its call, `updater.rs:5457-5463` |
| start | holds `update-helper.lock` (`flock`) beside the budget, so one helper runs at a time. The opt-out and the 5-min install-storm cooldown end the run before the feed is asked | `mac_gate::run`, `updater.rs:5613-5627`; `take_lock`, `:5893`; `cycle`, `:5682-5697` |
| the probe | asks the release feed before it reads a half. Up to date resets the budget, and a failed probe keeps it; either ends the run | `updater.rs:5701-5724`; `budget_after_probe`, `agents/roomlerd/src/helper_gate.rs:367` |
| the readings | `live_work` from the root half, over `/var/run/roomler/roomler.sock` and kept only when root serves it, then from the console person's half, through FR-147's child `roomlerd one-row-home live-work`, which asks the daemon behind that person's own socket. Each answer is bounded at 5 s, and the child at 30 s | `read_halves`, `updater.rs:5830`; `read_root_half`, `:5840`; `read_persons_half`, `:5858`; `ASK_TIMEOUT`, `helper_gate.rs:50`; the child's verb, `agents/roomlerd/src/one_row_home.rs:21`; `CHILD_DEADLINE`, `agents/roomlerd/src/one_row.rs:1718` |
| the arm | a fresh ask recorded by the root half (a push to its row) forces over both halves. One recorded by the person's half (a push to their row, or their "Apply update") forces over everything their half serves and the root half's remote-control sessions, never over the root half's SSH connections, tunnel flows, runs, transfers, recording or network transition, or a root half it could not read. A wake inside a chain installs only when nothing is live, and never counts. A due cycle takes #3429's rule, with each half it could not read as one unit of live work. An ask the root half held lapses: it is fresh for 10 minutes, and the recheck after a defer for live work comes an hour later, so that cycle and the ones after it are a plain wake's, the person's own work included (#4423) | `helper_arm`, `helper_gate.rs:206`; `ASK_FRESH` (10 min), `:48`; `Budget::due`, `:179`; `periodic_gate_with`, `updater.rs:4207`; `TRANSFER_DEFER_RECHECK` (1 h), `:77` |
| the second reading | after the download, unless the arm was forced: work that came meanwhile drops the download, on the same budget | `second_arm`, `helper_gate.rs:288`; `updater.rs:5782-5808` |
| the budget | `update-defers.json` in root's log folder: 0600, at most 4 KiB, parsed strictly, written as a new file and renamed over. It resets just before `installer(8)` runs | `read_budget`, `updater.rs:5915`; `write_budget`, `:5945`; `Budget::parse`, `helper_gate.rs:153`; `budget_for`, `:462` |
| the wait | after a defer, a look every 5 s, in this order: SIGTERM, the opt-out, the kill switch, its own program, 8 h awake, the due time, a wake at least 60 s after the last cycle. A wake is a change to what is at the wake path since the look that decided the last cycle, its removal included; the file stays as it is, so a write during a cycle is the next look's wake | the loop, `updater.rs:5634-5677`; `next_step`, `helper_gate.rs:432`; `TICK`, `:52`; `AWAKE_CEILING`, `:56`; `woke`, `:650`; `Watch::cycled`, `:687`; `UPDATE_HELPER_MIN_GAP`, `updater.rs:326` |
| the install | `installer -pkg … -target /`, as before FR-151 | `install_from_helper`, `updater.rs:5987` |

**The Macs it covers.** The field cells are FR-151's, read on 0.4.235 on lab
Macs on 2026-11-24 ([field log](fr/FR-151-mac-update-waits-for-live-work.md#field-log)):

| A Mac with | The helper reads | It installs | Read in the field |
|---|---|---|---|
| the per-user half only (the default) | the person's half. The root socket is absent: `root=not_running` | once the person's half is idle; at once on a push to that row or the person's "Apply update" | yes: F1, F2 (at a wake, and at the recheck with no wake), F3, F6, F7 |
| the per-user half only, nobody at the console | nothing: `root=not_running person=not_running` | at once, as before FR-151 (#3783's road) | yes: F10 |
| the root daemon only (headless, or nobody signed in) | the root half | once it is idle, and R5b on its network; at once on its push | no cell |
| two rows | both halves | once both are idle; at once on the root half's push; on the person's push or click only while the root half serves no SSH connection, run, transfer or recording and its network has not moved | yes: F4, F5 |
| two rows, supervised (FR-43 P2) | both. The root daemon's registry holds its own row's sessions (`agents/roomlerd/src/rc_sessions.rs:10-13`) | as two rows. A worker's own transfer or recording outside a session is not read | no cell named it |
| one row (FR-43 P3, FR-141) | the root half, and the person's own socket, which the root daemon's GUI worker serves (`agents/roomlerd/src/consent_relay.rs:6-11`) | once both are idle; at once on a push, which only the root half takes; on the person's click, over their own desktop's sessions, as on two rows | yes: F1b, F2 at the recheck, F6 |
| auto-update off (`/etc/roomler/disable-auto-update`) | nothing | never: postinstall removes the helper (`agents/roomlerd/packaging/macos/postinstall:789-833`), and a waiting one exits within 5 s of the marker | F7 started a run with it: the run exited |

**What `roomlerd self-update` says (#4423).** The person's ask is a `roomlerd
self-update` run as the console person. The companion's "Install update" runs it
and shows what it prints in the Updates card (`cmd_apply_update`,
`agents/roomler-desktop/src/commands.rs:2549`). Once it has woken the helper, it
prints one line about what the helper does with the ask, and that depends on
whether the Mac has a root half. The helper's own reading of that half is out of
a person's reach: `/var/run/roomler` is root's alone, and the person socket never
serves `live_work`. So the command looks where a person may. It connects to the
person socket root serves them (`/var/run/roomler-person/<uid>.sock`, FR-97 P2g),
keeps the connection only when root serves it, sends nothing, and gives up after
500 ms: the evidence of a root half that `roomler status` reads
(`macos_root_half_serves_me`, `crates/localapi/src/lib.rs:6024-6037`). The look is
`root_half_seen` (`agents/roomlerd/src/helper_gate.rs:503-519`), the call is in
`self_update_cmd` (`agents/roomlerd/src/app.rs:6872-6893`), and the lines are
`ask_recorded_says` and `NO_ASK_SAYS` (`helper_gate.rs:530-558`):

| The ask | What the look finds | The line | Why it holds |
|---|---|---|---|
| recorded | root serves the person socket: two rows, or one row | `Your ask is recorded: the update installs now over every remote-control session, and over every SSH connection, run, transfer and recording your own roomlerd serves, unless this Mac's root daemon serves an SSH connection, a run, a transfer or a recording, does not answer, or saw its network move in the last 10 minutes. In that case it installs when nothing on this Mac is in use, or within about seven hours if something still is.` | the ask skips the wait only when the root half answers, serves nothing beyond remote-control sessions, and saw no network move. Otherwise the ask lapses after 10 minutes, and the update waits as on a plain wake, the person's own work included, until the force after 7 counted defers. The line names what the root half serves, so it holds whatever the helper then reads of it |
| recorded | no socket, or one nobody serves: a per-user Mac | `Your ask is recorded: the update installs now over every remote-control session, and over every SSH connection, run, transfer and recording your own roomlerd serves.` | the helper reads the root half `not_running`, so the ask forces at once, over the SSH session the command was typed in too. A wake is read within 60 s, while the ask is fresh |
| recorded | anything else: a server that is not root, another error, or no answer within 500 ms | the per-user line | the narrower promise: it names no wait the helper may not keep |
| not recorded: nobody serves the person's own socket, or its daemon is older than FR-151 | no look | `The update installs when nothing on this Mac is in use, or within about seven hours if something still is.` | a plain wake: #3429's rule on both halves, on every Mac, until the force |

A root half that runs but serves this person no socket (`ROOMLERD_PERSON_SOCKET=0`,
or a person who is not at the console) reads as none. The line then says the
update installs now while the helper waits: it can be wrong toward an install
that comes later, never toward a wait the helper does not keep.

**Its log lines**, in `/var/log/roomler/update.log`:

| Line | What it means | Where |
|---|---|---|
| `update-helper: deferring the install: busy=1 remote-control session(s) consecutive_defers=1 next_check_secs=3600 cycle=due root=not_running person=answered` | live work in a half, or a half it could not read: no install now. `busy=` names the work, and an unread half as `the root half, unread (no_answer)`. `cycle=due` counts, and `consecutive_defers` is the count so far; `cycle=wake` is a wake inside a chain, which keeps the count and the due time. `next_check_secs` is the time to the next counted cycle. Each half reads `answered`, `not_running` (no socket, a refused one, or nobody at the console), `older` (a daemon from before FR-151) or `no_answer` (no answer within the bound, an error, or a child that failed) | `defer_line`, `helper_gate.rs:338`; `updater.rs:5737-5740` |
| `update-helper: deferring the install after the download: …` | the same, from the second reading: work came during the download, which is dropped | `updater.rs:5798-5804` |
| `update-helper: the install goes ahead root="not_running" person="answered"` | the first reading lets the install go: nothing live, a fresh ask it may honour, or the cap | `updater.rs:5744-5748` |
| `update-helper: forced update proceeding despite: 1 remote-control session(s)` | a forced install, and what it cuts: the root half's push, the person's ask, or the cap after 7 counted defers. A forced install that cuts nothing logs no warning | `forced_warning`, `helper_gate.rs:332`; `updater.rs:5809-5815` |
| `update-helper: installing (installer -pkg … -target /)`, then `update-helper: installer(8) exited 0; …` | the install, as before FR-151. The budget reset just before it | `updater.rs:5823-5825`; `install_from_helper`, `:5987` |
| `update-helper: installing over live work with no reading (the kill switch)` | `/etc/roomler/install-over-live-work` is there: no reading, as before FR-151. A waiting helper takes it up within 5 s | `updater.rs:5751-5754` |
| `update-helper: stops waiting without installing; the budget stays for the next run why=Stopped consecutive_defers=1` | a waiting helper exits: `Stopped` (SIGTERM: a bootout, `install.sh --uninstall`, a shutdown), `OptedOut`, `Replaced` (an install replaced its program) or `Ceiling` (8 h awake) | `updater.rs:5652-5660`; `ExitWhy`, `helper_gate.rs:409` |
| `update-helper: check skipped` | the feed could not be read, or gave no answer it could use: the run ends with the budget kept. At a waiting helper's due minute, the next counted cycle then waits for launchd (below) | `updater.rs:5719-5721` |
| `update-helper: up to date` | this Mac runs the newest release: the budget resets, and the run ends | `updater.rs:5713-5718` |
| `update-helper: download skipped` | the download, or its verification, failed: the run ends with the budget kept | `updater.rs:5776-5778` |
| `update-helper: SIGTERM while checking; exiting without installing`, and the same `while reading`, `while downloading` and `before installing` | SIGTERM ended a cycle: nothing installs | `updater.rs:5705`, `:5728`, `:5764`, `:5787`, `:5819` |
| `update-helper: made its own wake file step=Create` | the run's start found nothing at the wake path, as on the first run after an install, and made the helper's own file. `step=Replace` or `step=MoveAside`: something else was there, and the helper's file took its place | `settle`, `helper_gate.rs:761` |
| `update-helper: its own wake file could not be made; a wake is a change to what is there`, `update-helper: what was moved aside from the wake path could not be removed` | the start could not put its file at the wake path, or could not remove what it moved away. The run goes on, and the wait reads a change to whatever is there | `helper_gate.rs:765`, `:830` |
| `update-helper: another update helper runs; exiting` | another helper holds the lock | `updater.rs:5619` |
| `update-helper: suppressed by recent-install cooldown` | an install was tried in the last 5 min: the run ends | `updater.rs:5550-5556`, `:5691-5696` |
| `auto-update opted out — exiting` | the opt-out marker is there | `updater.rs:5687-5689` |
| `update-helper: who is at the console could not be read`, `… the console's account could not be read`, `… the person's live-work child did not run`, `… the person's live-work reply was not read` | the person's half reads `no_answer`, which counts as live work | `read_persons_half`, `updater.rs:5858-5889` |
| `update-helper: the defer budget could not be read; no chain is pending`, `… is not one root wrote; no chain is pending`, `… was not written; it counts in memory for this run` | the budget file is unreadable, or not root's own: the run starts with no chain. A failed write keeps the count for this run only | `updater.rs:5924`, `:5938`, `:5969` |

- **`check skipped` at a due minute.** When a waiting helper's due time comes,
  it runs a whole cycle, and the cycle asks the release feed before it reads a
  half (`cycle`, `updater.rs:5682`; the probe, `:5701-5724`). If that probe
  fails, during a server roll or a network drop, the helper logs
  `update-helper: check skipped`, and the run ends with the budget kept
  (`:5719-5721`). The next run is launchd's: the plist's `StartInterval` of
  21600 s (`agents/roomlerd/packaging/macos/com.roomler.update.plist:66-67`),
  unless a push, the person's ask, a boot or a daemon's outage recheck writes
  the wake file first. A daemon's own timer never wakes the helper on a Mac:
  it forwards only pushes and the outage recheck (`forward_triggers`,
  `updater.rs:5260`). So a counted cycle that meets a failed probe can come up
  to 6 h later instead of within the hour. The count is kept, the next run is a
  counted cycle, and nothing installs over live work in between. This is a
  reading of the code: the lab lane that read the recheck kept server rolls
  away from its due minutes.
- **An install during a chain that the helper did not start** (`install.sh`,
  `sudo installer -pkg …`, a double-click, MDM; FR-151 D1). postinstall finds
  the waiting helper `state = running` and leaves it alone, as it leaves the
  helper whose own `installer` child runs it (`postinstall:750-753`;
  `install.log` says `roomler update helper is running (this very install)`
  for both). The helper took its program's device and inode when it started
  (`program_id`, `updater.rs:5973-5976`, taken at `:5632`) and compares them
  at each look (`program_replaced`, `:5645-5646`). Once the install has
  replaced the program, it logs `… why=Replaced` and exits without installing,
  with the budget kept (`next_step`, `helper_gate.rs:442-443`;
  `updater.rs:5652-5660`). So leaving it alone costs one 5 s look at most, and
  the next run is the new program's. No field cell has run such an install
  during a chain: this is the code's reading, and the unit cell C16
  (`next_wake_spaces_wakes_and_exits_on_markers`, `helper_gate.rs:1445`) holds
  the step.

#### A command the SYSTEM service runs (#4244)

On a Windows device anchored for SYSTEM exec (FR-94), the worker hands a Fleet
RPC command to the `Roomler` service by its request id and never hears its
end: the service claims the command from the server, runs it in session 0 and
posts the result there itself ([fleet-rpc.md](fleet-rpc.md#the-system-path)).
The worker's own `Busy` holds no such run, so until #4244 a periodic update
could stop the service under a running command, and its caller got no answer.
The gate now asks the service, on the doorbell's health exchange, and counts
what it holds as exec runs.

```mermaid
sequenceDiagram
  participant G as update gate (the worker)
  participant V as service (session 0, SYSTEM)
  participant S as server
  Note over V: a ring: the run is held from its claim
  V->>S: claim the command, run it, post its result
  Note over V: held until its result is posted, 8 min at most
  G->>V: doorbell: health
  V-->>G: health {…, exec_runs: 1}
  G->>G: its own Busy plus 1 exec run: defer, check again in 1 h
```

| The service's health answer | What the gate counts for the service | Where |
|---|---|---|
| a count, `exec_runs` (a service with #4244) | that count: each run from its claim until its result is posted, and never past 8 min after its claim | `HeldRuns`, `agents/roomlerd/src/exec_service.rs:730`; `HELD_AT_MOST`, `agents/roomlerd/src/exec_service.rs:719` |
| no count: a service older than #4244 (`older`) | the runs this worker handed the service in the last 8 min, each a ring the service answered `claimed: true` | `ServiceRuns::of`, `agents/roomlerd/src/exec_service.rs:844` |
| no answer within 5 s: no service on the machine, a busy or refused doorbell, a lost pipe (`no_answer`) | the same | `service_runs`, `agents/roomlerd/src/exec_service.rs:891` |

- **Read at the decision.** The gate reads it once a cycle, with the rest of
  `Busy` (`busy::gate_now`, `agents/roomlerd/src/busy.rs:170`, read at
  `agents/roomlerd/src/updater.rs:3700`): one health exchange, bounded at 5 s
  (`RUNS_ASK_TIMEOUT`, `agents/roomlerd/src/exec_service.rs:886`). The
  service's answer stands over the worker's record: a service started again
  since a run was handed to it holds nothing and says 0, and nothing is
  counted twice.
- **Held from the claim until the result is posted.** The service takes the
  hold before it claims (`agents/roomlerd/src/exec_service.rs:2058`) and lets
  it go once the result is posted, or given up on
  (`agents/roomlerd/src/exec_service.rs:2184`): an update between the
  command's end and the post would leave the caller without its answer too. A
  ring for a command the server never queued is counted only while its claim
  is in flight, and the server refuses it there.
- **Never past 8 min a run.** `HELD_AT_MOST` is the claim (20 s), a command at
  the Fleet RPC ceiling (5 min) and its tree kill, and three tries to post the
  result (30 s each, 7 s apart), with about a minute to spare
  (`held_at_most_covers_a_whole_run`). It ends the count of a run whose end
  never comes, such as a command whose output a process it started still
  holds. The counts live in memory: a service that crashes or restarts holds
  none, and a worker that restarts has handed none.
- **The same budget.** The service's runs are exec runs: they defer the check
  by the hour, the seventh defer installs anyway, and an operator's push waits
  for them until its deadline (FR-156 P2b), then installs and names them
  (`forced update proceeding despite: 1 exec run(s)`). A service that does not say counts only what the worker handed it,
  never a unit of its own as an unread half of a Mac does (FR-151): the worker
  knows what it handed, and a service that cannot answer is what the update
  replaces.
- **Mixed versions.** The worker and the service are one `roomlerd.exe`, but an
  update can leave them apart for a while: a service host that outlives the
  installer's stop keeps running the old code, and starts the new worker. A
  newer worker reads that service as `older`. An older worker reads no count
  and waits only for its own work, as before #4244.
- **Work that starts after the decision.** As for every other kind of work
  since #3429, the gate reads once, and nothing refuses or reads again work
  that starts after it: a command rung between the decision and the install's
  stop of the service is cut, as a session opened in that gap is.
- **Nothing more on the pipe.** The count rides the health answer the pipe
  already gives every caller it admits (SYSTEM, Administrators and interactive
  users): a number, never which commands or whose.
- **What the log says.** When the service did not say and the worker handed it
  a run: `exec-service: the SYSTEM service did not say what it runs; the update
  gate counts the runs this worker handed it read=older handed=1`. The defer
  line is the usual one, with `busy=1 exec run(s)`.

### macOS: an update with nobody signed in (#3783)

The update helper (`com.roomler.update`, a root LaunchDaemon) runs
`installer -pkg … -target /` at load and on its timer, so it often installs
while the Mac sits at the login window: a server, a lab Mac, a laptop after a
restart. The package's post-install script then takes one of two roads, chosen
once by the owner of `/dev/console`
(`agents/roomlerd/packaging/macos/postinstall:576-587`). Only the person's half
differs. The root daemon and the update helper go through the same lines on both
roads. Until #3783 the road with nobody signed in ended the script at that
point, so each such update put the new version on disk while the root daemon
kept running the old one until a reboot.

```mermaid
flowchart TD
    H["update helper (root)<br/>installer -pkg … -target /"] --> P["postinstall"]
    P --> C{"a person at the console?"}
    C -- yes --> S["the person's half<br/>login items written as that person,<br/>loaded in gui/&lt;uid&gt;, menu-bar app restarted"]
    C -- "no: login window, root or nobody" --> N["skipped, and said in install.log:<br/>NO GUI session is logged in"]
    S --> D["root daemon, where enable-daemon is set:<br/>bootout, a wait of up to 30 s for it to go,<br/>then bootstrap on the new plist"]
    N --> D
    D --> U{"the update helper's state, read once"}
    U -- "not loaded" --> B["bootstrap"]
    U -- "loaded, idle" --> R["bootout, then bootstrap:<br/>update helper re-cycled"]
    U -- "running: this very install, or one that waits (FR-151)" --> L["left alone; its plist applies at its next load"]
    U -- "unread: launchctl failed otherwise" --> X["bootstrap, no bootout:<br/>loads a helper that was not loaded,<br/>refused for one that is"]
```

| | A person signed in | Nobody signed in |
|---|---|---|
| The person's login items and menu-bar app | written as that person and reloaded (`postinstall:248-552`) | not touched. The items an earlier install placed in `~/Library/LaunchAgents` load at the next sign-in (`RunAtLoad`: `com.roomler.agent.plist:31-32`, `com.roomler.desktop.plist:32-33`) and start the bundle on disk, this version, with the plists that earlier install wrote |
| The root daemon (opt-in, `/etc/roomler/enable-daemon`) | reloaded: a new pid on the new version (`postinstall:623-666`) | the same lines |
| The update helper (default on; `/etc/roomler/disable-auto-update` opts out) | re-armed by its state (`postinstall:731-788`), or removed when opted out and idle (`postinstall:789-833`) | the same lines |
| `install.log` says | `roomlerd installed and started for <person>` | `NO GUI session is logged in`, what was not touched, and what waits for a sign-in |

The root daemon is replaced by `replace_launchd_service`
(`postinstall:145-164`): a bootout, a wait for the old daemon to leave its
domain, then up to five bootstraps 2 s apart. The wait ends as soon as the old
daemon is gone, so the usual update is no slower, and gives up after 30 s
(`DRAIN_WAIT_MAX`, `postinstall:143`). That outlasts launchd's exit timeout,
after which launchd kills a job that ignores the bootout's SIGTERM: 20 s by
default, and no roomler plist sets `ExitTimeOut` (the check below fails if one
does). Before #3783's review the wait gave up at 15 s, so a daemon that hung on
shutdown was still leaving when the bootstraps ran out, and stayed unloaded.

The update helper's state is read once, by `read_update_helper`
(`postinstall:708-725`), and only one reading lets the script boot it out:

| Reading | launchctl answered | The helper wanted (the default) | Opted out |
|---|---|---|---|
| `running` | the job, `state = running`: this install's own ancestor, or a helper that waits for live work (FR-151, below) | left alone; its plist applies at its next load | left loaded after up to 10 s of reads; with its plist gone, it does not load at the next boot |
| `idle` | the job, not running | bootout, then bootstrap: re-cycled, which also clears a latched failed init | bootout |
| `not-loaded` | exit 113, or `Could not find service` | bootstrap | nothing to boot out |
| `unread` | any other failure | bootstrap and no bootout: it loads a helper that was not loaded, and launchd refuses it for one that is, which keeps its job | not booted out, and the log says so |

A running helper is the install's own ancestor, and a bootout ends its process
group, `installer` included. launchctl's whole answer is read first, then
matched on `state = running`. Until #3783 that answer was piped into `grep -q`
under `pipefail`: a launchctl still writing when `grep -q` exits can die of
SIGPIPE, and the failed pipe read as "idle", as did a print that failed.
`scripts/macos-postinstall-check.sh` runs the real script on both roads in a
container: a case for each reading, one where launchctl writes its answer in
pieces, and a daemon that hangs on shutdown. CI's "macOS post-install roads"
job runs it under the container's bash and again under bash 3.2, the version
macOS ships (`--bash 3.2`, `.github/workflows/ci.yml:3316-3317`), and "macOS overlay
compile check" parses the script with a Mac's own `/bin/bash` (`bash -n`,
`:1560-1566`).

**A helper that waits for live work reads `running` too** (FR-151). An install
the helper did not start finds it so during a chain, and leaves it alone. The
helper exits by itself within 5 s, once it sees its program replaced, and keeps
the budget for the next run ([the helper's gate](#macos-the-root-update-helpers-gate-fr-151), D1).

**An install started over a session that the root daemon serves ends that
session.** `roomler ssh` and `roomler exec` reach such a Mac through the root
daemon, which holds the SSH server and the exec channel, and the script reloads
it. On the signed-in road it always did; on the login-window road it does since
#3783. To update a Mac from afar, send the fleet's update order, which has the
agent touch the helper's trigger file (`agents/roomlerd/src/updater.rs:4958`,
`WatchPaths` in `com.roomler.update.plist:69-72`) so that the update helper runs
the install, or install over macOS Remote Login. The lab drives its macOS cells
that way. Since FR-151 the helper reads such work first: an order to the root
daemon's row installs over it at once, which ends it, while an order to a
per-user half's row does not skip the wait for the root daemon's SSH
connections and exec runs ([the helper's gate](#macos-the-root-update-helpers-gate-fr-151)).

Two things #3783 did not change:

- **A person in a background session (fast user switching)** keeps the per-user
  agent they had, the old version, until that session's agent restarts (a
  log-out, then a sign-in), and its menu-bar app stays on the old version too,
  while the root daemon moves on. The script cannot see that session: the
  console reads root.
- **A daemon bootstrap that fails five times** leaves the daemon unloaded, on
  both roads. `install.log` says `WARNING: daemon bootstrap failed after retries`
  with launchd's error and the command that starts it by hand
  (`postinstall:636-637`). An old daemon that was still leaving after the wait
  is gone by the next boot, and launchd loads the plist then (`RunAtLoad`,
  `com.roomler.daemon.plist:42-43`). A service or plist that launchd refuses is
  refused at boot too, so a boot does not cure it: the owner reads the error in
  `/var/log/install.log`, clears its cause (a service disabled with
  `launchctl disable` needs `sudo launchctl enable system/com.roomler.daemon`),
  runs that command, and installs the package again if launchd still refuses
  it.

### A tray older than its daemon (Windows, #3781)

From `agent-v0.4.217` the LocalAPI pipe gives a person's session only the exact open a tray makes
from `agent-v0.4.216` on (#3742, #3760). A tray from before 0.4.216 asks for more, so a daemon that
runs elevated or as SYSTEM refuses every connect it makes, and none of its pages reach the daemon
until the daemon replaces it. That is a machine-wide install, unless its worker runs as a person
without administrator rights. A daemon that runs as the person owns its pipe, and that person's
old tray still connects there.

The daemon's refresh replaces the tray within seconds of an update. When it cannot, for example
because endpoint protection blocks the swap, it retries soon. The retry is keyed on the tray's
version marker (`roomler-desktop.exe.version`, beside the daemon). While the marker is older than
0.4.216, missing, or names no version, the waits are 2, 5, 10 and 15 minutes, then 15 to the end
of the first hour after the service (or the per-user daemon) starts, then every 4 hours. Each wait
logs one line: `desktop companion is too old to connect to this daemon; its refresh is retried`,
with `installed`, `needs` and `next_try_in_min`.

`roomler status` says so, under `version` and `last update`:

```
  tray        OUT OF DATE: 0.4.212 cannot connect to this daemon, which needs 0.4.216 or later
              Roomler replaces it by itself, retrying every few minutes for an hour after a start, then every 4 h
              To retry now: Restart-Service Roomler (as an administrator)
              Why it failed: roomler logs --source service --grep "desktop companion"
```

A tray with no marker reads `version UNKNOWN (no version marker)` instead. Restarting the service
retries at once. The log the last line names is the service's own (`roomlerd-service.log`), where
the refresh writes. When it shows the swap refused (`desktop companion refresh skipped`, with
access denied or a file in use), allowing Roomler to replace `roomler-desktop.exe` in its install
folder ends it. The tray keeps running meanwhile: the refresh stops it only once the new EXE is in
place, and brings back a tray whose start it saw fail (#3824, [`desktop-companion.md`
§13.3](desktop-companion.md#133-the-tray-is-stopped-last-and-a-tray-the-refresh-lost-comes-back-windows-3824)).
`ROOMLERD_COMPANION_SYNC=0` turns the retry off, the faster one with it, and the
second line then reads `Roomler replaces it only at a start: its automatic retry is off
(ROOMLERD_COMPANION_SYNC=0)`. The refresh at a start stays on. The mechanics:
[`desktop-companion.md` §13.2](desktop-companion.md#132-a-tray-too-old-for-its-daemon-windows-3781).

## Verifying what you install

Every release asset ships with a `.sha256` sidecar, a detached **GPG signature**
(`.asc`, key published as `roomler-release-pubkey.asc`), and **SLSA build
provenance**:

```bash
gh attestation verify roomlerd-<v>-x86_64-unknown-linux-gnu.deb --repo gjovanov/roomler-ai
```
<!-- RETIRED-NAME-ANCHOR-END -->

Windows binaries are Authenticode-signed; macOS artifacts are Developer-ID signed
and notarized where the format allows. [code-signing.md](code-signing.md) covers
the whole chain — who the publisher is, how CI signs without holding any key
material, and how to verify an artifact by hand. The installer proxies exist
precisely so corporate networks can allow-list `roomler.ai` instead of
`github.com`.

## Uninstall: every platform

- **Windows**: uninstall **Roomler** (per-user) or **Roomler (per-Machine)** from
  Apps (the names [above](#windows)), or run
  `install.ps1 -Uninstall`; `roomlerd sweep-old-versions` removes older
  same-flavour MSIs when run (nothing runs it after an upgrade). `roomlerd service uninstall` removes a
  manually-installed service/task.
  From a PowerShell started as administrator, `install.ps1 -Uninstall` removes
  either flavour and the companion it placed in `C:\Program Files\Roomler`
  (`roomler-desktop.exe` with its `.old` and `.version`). A run that is not
  elevated removes this account's install only, and names what it left with
  the way on (`scripts/install.ps1:550-562`, #3247). Either way the settings in
  `C:\ProgramData\roomler` stay, and so does an anchored device's SYSTEM
  service anchor, the registry key `HKLM\SOFTWARE\Roomler\ExecService` (#3737):
  no installer touches `HKLM\SOFTWARE\Roomler`, so an upgrade keeps it too.
  `roomlerd anchor remove` (elevated) before the uninstall takes the anchor out
  ([`fleet-rpc.md`](fleet-rpc.md#where-the-anchor-lives-3737)).
  `install.ps1 -Uninstall` also removes the tunnel client's folder under
  `%LOCALAPPDATA%\roomler`, except its `config` folder, which holds the
  client's enrollment: its config and its own id (FR-159). A reinstall is then
  the same client; deleting that folder removes the enrollment from the machine
  ([tunnel-install.md](tunnel-install.md#the-clients-own-id-fr-159)).
- **Linux and macOS** (FR-97 P6d): one command, whatever put Roomler there —
  this script, the `.deb`, the companion's `.rpm`, the tarball, the `.pkg`, the
  tunnel CLI. Every step acts only on what is present, so it also works on a
  partial install and when run twice.

  ```bash
  curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- --uninstall [--keep-config]
  ```

  It takes no `--role` and refuses one: it removes every Roomler part on the
  machine, and a role would read as "only this part".
- Server side, delete the device (**Devices → remove**): this revokes its
  credential and releases its overlay address back to the pool.

### The order is the design

`scripts/install.sh:1688` (the section) — `uninstall_linux` at `:2132`,
`uninstall_macos` at `:2209`, `uninstall_stop_macos` at `:2169`.

```mermaid
flowchart TD
    S["1 · stop every service THROUGH ITS MANAGER, files still on disk<br/>systemd: update timer + path, a helper run in flight finishes,<br/>roomlerd.service, each account's roomler.service<br/>launchd: com.roomler.update (never mid-install),<br/>every gui/&lt;uid&gt; agent + companion, com.roomler.daemon"]
    L["1b · whatever still runs (an orphan, a hand-started daemon):<br/>SIGTERM; a daemon still there 30 s later is REPORTED,<br/>never SIGKILLed (the companion, a UI, is killed)"]
    P["2 · the packages · the tarball's files no package owns ·<br/>every account's login registrations"]
    K{"--keep-config?"}
    C["3 · the config trees — /etc/roomler, the caller's and root's;<br/>another account's are LISTED, not removed"]
    D["4 · 'done.' only if every step held —<br/>else each failure named, exit 1"]
    S --> L --> P --> K
    K -- no --> C --> D
    K -- yes --> D
```

| Step | Linux | macOS |
|---|---|---|
| 1 · stop | `roomler-update.timer` + `.path`, a `roomler-update.service` run still in `SubState=start` waited out, then `roomlerd.service`, then each account's `roomler.service` on its user bus (`stop_unit`, `:1969`) | `com.roomler.update` at once, or, while the process launchd runs for it has an `installer` child, once that child is gone (300 s at most; FR-151 P2), every account's `gui/<uid>/com.roomler.{desktop,agent}`, then `com.roomler.daemon` (`uninstall_stop_macos`, `:2169`) |
| 1b · sweep | `roomlerd` and `roomler-desktop` by exact name — `pgrep -x`, or `/proc/*/comm` where procps is absent (`stop_leftovers`, `:1898`) | the same; it also reaches a companion opened from Finder, which runs under LaunchServices, out of any bootout's reach |
| 2 · programs | `dpkg --purge` of the companion, the daemon, the tunnel CLI and the two names the daemon's `.deb` replaced (dependent first, one call); `rpm -e roomler-desktop`; the tarball payload of `scripts/stage-linux-tarball.sh` and the tunnel CLI's `/usr/local/bin` (`remove_tarball_linux`, `:2068`); every account's `roomler.service` enable links and the companion's own autostart entry (`X-Roomler-Managed`) | the two privacy grants, the two LaunchDaemons, every account's LaunchAgents, `/Library/Roomler`, `/Applications/Roomler.app`, `/usr/local/bin/roomler{,d}`, the `com.roomler.*` package receipts |
| 3 · config | `/etc/roomler`, `/etc/default/roomlerd`, `roomlerd.service.d/`; for the caller (the account behind `sudo`) and root: `~/.config/roomler`, `~/.local/share/roomler`, `~/.local/state/roomler`, the tunnel CLI's tree, the pre-rename trees | `/etc/roomler`, `/var/log/roomler`, the `/tmp` logs; for the caller, the console user and root: `~/Library/Application Support/live.roomler.roomler`, the tunnel CLI's tree, the pre-rename trees |

⚠️ **Stop through the manager before any file goes.** The stop is a SIGTERM,
the daemon's clean stop: it takes back the exit routes and the DNS steer it put
in the host (FR-97 P0e's `purge_after_daemon`, `agents/roomlerd/src/app.rs:2333`),
and an ephemeral device unenrolls itself. Delete the files first and the host
keeps pins and a steer that nothing installed will ever heal.

⚠️ **Never SIGKILL the daemon.** A daemon that ignores the SIGTERM for 30 s is
reported, and the exit is 1: a SIGKILL would skip exactly the cleanup this
order is for. The companion is a UI with nothing to clean up, so one that
outlives its SIGTERM is killed, as the `.pkg` postinstall does.

⚠️ **The sweep's grace differs by manager.** systemd's stop has already waited
for its unit, so on Linux the sweep signals at once. `launchctl bootout`
returns while the job is still draining, so on a Mac it first waits up to
20 s.

⚠️ **An update in flight finishes first.** Stopping `roomler-update.service`
mid-install would hand step 2 a half-installed package; on a Mac, booting
`com.roomler.update` out mid-install kills its whole process group,
`installer` included (the `.pkg` postinstall's own warning).

⚠️ **The config is the credential.** `config.toml` holds the agent token (and
the SSH host key). Removing the program and leaving the token on disk is not an
uninstall; `--keep-config` is the explicit exception, for a reinstall that
should come back as the same device. Every removal runs as root, in one
privileged call per list: an install done under `sudo` before rc.454 left the
per-user config owned by root, which a plain `rm` cannot remove.

⚠️ **Registrations go for every account; config only for the caller's and
root's.** A LaunchAgent left in another account's `~/Library/LaunchAgents` is
respawned against a missing binary at each of that account's logins, so those
go. Another account's config is that account's own device credential: it is
listed, never removed.

⚠️ **A path a package owns is that package's.** The tarball sweep removes a
file only when neither `dpkg -S` nor `rpm -qf` names an owner.

⚠️ **It cannot revoke the device.** A permanent device may not remove itself
from the server — `self_unenroll` answers 403, so a compromised host cannot
erase its own fleet record — and the last line it prints points at
**Devices → remove**.

The agent's `config.toml` (server URL, tokens, per-node settings like
`encoder_preference`, `overlay_*`, `tunnel_routes`) lives under
`%APPDATA%\roomler\roomler\` / `%PROGRAMDATA%\roomler\roomler\`
(machine-global) / `/etc/roomler/` (root) or `~/.config/roomler/` — remove it to fully forget an
enrollment.

## Console lines: colour only on a terminal (#3938)

Every Roomler binary that logs to a console colours its lines only when the stream it
writes is a terminal and `NO_COLOR` is unset or empty. Each asks its own stream once, at
start, with `std::io::IsTerminal`, and gives the answer to its console layer's
`with_ansi`. Left to itself the log library colours whatever the stream is (it reads
`NO_COLOR` and nothing else), so a pipe, a file, the journal and every script's capture
stored `\x1b[2m`, `\x1b[32m` and `\x1b[3m` around the timestamp, the level and each field
name. A stream that is not a terminal now gets plain text, with the same words, levels,
targets, fields and timestamps; which lines reach a console is unchanged. The server
follows the same rule: its note is in
[real-time.md](real-time.md#how-an-agent-socket-ended-3517) and
[deployment.md](deployment.md#a-log-pipe-that-stops-draining-must-not-stop-the-server-1731).

| Binary | Stream | Asked at | The rule |
|---|---|---|---|
| `roomlerd`, every verb | stdout | `crates/agent-core/src/logging.rs:224`, given to the console layer in both branches of `init` (`console_layer`, `:1331`) | `roomler_node_core::logging::colour` (`crates/agent-core/src/logging.rs:1310`) |
| the companion | stderr | `agents/roomler-desktop/src/desktop_log.rs:143` | the same function |
| the Setup wizard | stderr | `agents/roomler-setup/src/main.rs:77` | the same function, as `roomlerd::logging::colour` |
| the CLI: `roomler`, and `roomlerd cli` behind the `roomler` shim | stdout | `agents/roomler-cli/src/cli.rs:1109` | a copy (`agents/roomler-cli/src/cli.rs:1644`) |
| the DERP relay | stdout | `crates/derp-relay/src/main.rs:925` | a copy (`crates/derp-relay/src/main.rs:1650`) |
| the server | stdout | `crates/api/src/main.rs:27` | `crates/api/src/logging.rs:58` |

The rule has four homes, word for word, each with the same table test
(`colour_only_on_a_terminal_and_never_under_no_color`). No crate that a console rule
belongs in is shared by all of them: the relay's one Roomler dependency is the wire
crate, and the CLI does not depend on `roomler-node-core`. Each home's doc comment names
the others, so `git grep -n NO_COLOR -- '*.rs'` lists all four. `roomlerd cli`
dispatches before the daemon's `logging::init` (`agents/roomlerd/src/app.rs:1542`, on a
Mac `:1327`; `logging::init` is at `:1662`), so it logs, and colours, as the CLI does.

A new console cannot skip the rule unseen. The root `clippy.toml` lists every
tracing-subscriber constructor that starts a fmt layer or subscriber under
`disallowed-methods` (`clippy.toml:68`), and CI's clippy lanes deny warnings. Each of
the 50 places that start one today carries
`#[expect(clippy::disallowed_methods, reason = "…")]` saying which it is: one of the six
consoles above, taking its colour from its home; a file or a buffer, never coloured (the
daemon's and the companion's log files, the buffer that keeps the daemon's first lines);
code that never ships (the integration tests' log, a developer's example); or a test's
own capture. Another console built without an `#[expect]` fails clippy, and one built
with an `#[expect]` has to say in its reason how it takes colour. Two ways around the
list remain. The `Default` impls of `fmt::Layer`, `fmt::Subscriber` and
`fmt::SubscriberBuilder` cannot be listed, because a path can name only the trait's
`default`, which would forbid every type's. And code that only macOS compiles is linted
by no CI lane; none of the 50 is.

What a console stream is, by the way a binary runs:

| Run as | Its console stream | Lines |
|---|---|---|
| a person in a terminal: a console window, Windows Terminal, Git Bash, a `roomler ssh` session, a container started with `-t` | a terminal | coloured, as before |
| `install.sh` with its output in a file or `tee`, the Setup wizard's install steps, CI | a file or a pipe | plain |
| `install.ps1` in a console window | the console: PowerShell hands it to a native command whose output nothing captures | coloured, as before |
| `install.ps1` with its output captured (`*>` a file, an assignment, an automation host) | a pipe | plain |
| a Linux unit: `roomler.service`, `roomlerd.service`, `roomler-update.service` | the journal | plain |
| macOS: the update helper; the companion | `/var/log/roomler/update.log`; `/tmp/roomler-desktop.err.log` | plain |
| macOS: the daemon's LaunchAgent and LaunchDaemon | `/dev/null` (`agents/roomlerd/packaging/macos/com.roomler.agent.plist:49`, `com.roomler.daemon.plist:73`) | not read |
| Windows: the per-user daemon | `NUL` ([above](#what-the-per-user-scheduled-task-runs-3292)) | not read |
| Windows: the SystemContext worker | a console with no window | no console layer at all ([#3438](#what-the-system-workers-console-carries-3438)), unchanged |
| Windows: the service host; the companion and the wizard started from Explorer or at sign-in | no console | nothing is written |
| a command run by Fleet RPC (`roomler exec`) | a pipe (`agents/roomlerd/src/exec.rs:2447`) | plain |
| the DERP relay at a PoP (`docker compose`, no `tty:`) or in a pod | a pipe | plain |
| any of these with `NO_COLOR` set to a value | | plain |

On Windows the answer is `std::io::IsTerminal`'s: a console handle is a terminal, and so
is an MSYS or Cygwin pseudo-terminal, which Git Bash's mintty gives its programs (a pipe
whose name starts `msys-` or `cygwin-` and holds `-pty`); a file, any other pipe, `NUL`
and a missing handle are not. A console that does not interpret VT sequences shows the
codes as text, as it always did: it is a terminal, and no Roomler binary turns VT
processing on.

The readers. The Setup wizard shows the install script's lines as text and strips
nothing (`agents/roomler-setup/src/front/app.js:1802`, written with `textContent` at
`:1916`), so a daemon's enrollment lines there read `[2m…[0m` before this change; it
keeps them in memory only. The scripts that strip the codes with `sed`
(`scripts/e2e-nightly.sh:258`, `scripts/fr139-restart-cell.sh:126`,
`scripts/aws-testbox/guest-roomlerd.sh:31`) change nothing on plain text, and the PoP
README's grep of the relay's log (`scripts/relay-pop/README.md:285`) matches message
text, which was never coloured. `scripts/install-sh-output-check.sh` counts every
control byte but newline and tab in the script's output
(`scripts/install-sh-output-check.sh:475`) against a stand-in daemon (`:315`), so it
never saw the real daemon's codes.

Each place has a test that writes one event with a field through the function its
start-up uses, into a buffer, under a scoped subscriber, and finds no ESC with colour off
and the codes with colour on: the daemon's compact layer on stdout and through the
log-file branch's filtered writer, #3230 (`crates/agent-core/src/logging.rs:2706`,
`:2711`, `:2717`), the companion (`agents/roomler-desktop/src/desktop_log.rs:333`), the
CLI (`agents/roomler-cli/src/cli.rs:2499`) and the relay
(`crates/derp-relay/src/main.rs:2732`). The wizard's binary has no tests (`test = false`,
the UAC naming rule), so its chain is read, not run.
