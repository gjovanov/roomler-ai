# Development — the engineering quick reference

How the product is laid out, how to build, test and run it, and the rules of each area in a line each. These sections stood in `CLAUDE.md` until 2026-12-10; `CLAUDE.md` now keeps a line for each rule that binds every change and points here from its table. The invariants of each area in full are the path-scoped rules in `.claude/rules/`, and every engineering doc is indexed in [`docs/README.md`](README.md).

## Project Overview

| # | Pillar | What it is | Start here |
|---|---|---|---|
| 1 | **Remote desktop** | TeamViewer-class remote control, in Rust | `docs/remote-control.md` |
| 2 | **Networking** | a WireGuard overlay mesh (Tailscale-class) **+** userspace tunnels (ngrok-class), DERP relays, roomler SSH | `docs/overlay-communication.md`, `docs/tunnels.md` |
| 3 | **Collaboration** | chat · video conferencing · file sharing · rooms | `docs/real-time.md`, `docs/ui.md` |

Two invariants, load-bearing in both directions:

- **One daemon per enrolled machine.** `roomlerd` *is* the remote-desktop target,
  the tunnel exit, the tunnel client, the overlay node and the SSH server — not
  four cooperating services. This is why "just add another install" is almost
  always wrong (fixed TUN name + GUID, a singleton LocalAPI pipe, host-global
  exit/DNS/WFP state, one updater — `docs/multi-org.md`).
- **The server coordinates but never carries plaintext.** Pixels, keystrokes, SSH
  bytes and tunnel payloads travel P2P or over a relay that only ever sees
  ciphertext. Any design that would make the control plane a data path is wrong on
  those grounds alone, not merely on performance grounds.

Stack: Rust (Axum) + MongoDB + Vue 3/Vuetify 3 + Pinia + Mediasoup (WebRTC SFU) +
webrtc-rs (P2P remote-control) + WireGuard/smoltcp (overlay). The agent ships as a
separate native binary (`roomlerd`) that runs on controlled hosts.

**Pillar 2's design goal** (a private network that "just works", at maximum
performance and lowest latency, on real-world networks) and its six commitments are in
`.claude/rules/networking.md`. Read it before touching networking code.

## Commands

```bash
# Development
cargo run --bin roomler-ai-api         # backend (port 3000)
cd ui && bun run dev                   # Vite dev server (port 5000, proxies to 5001)
cd ui && bun run build                 # production UI build (includes vue-tsc --noEmit)

# Agent (native binary — runs on the controlled host)
cargo build -p roomlerd --release --features full      # capture + encode + input (SW encoder)
cargo build -p roomlerd --release --features full-hw   # + Windows MF encoder, WGC capture, viewer indicator
cargo build -p roomlerd --release                      # signalling-only (no media, no input)
./target/release/roomlerd enroll --server <url> --token <enrollment-jwt> --name <label>
./target/release/roomlerd run [--encoder software|hardware]
./target/release/roomlerd encoder-smoke --encoder hardware   # offline open; passes only on a hardware encoder
./scripts/dev-xvfb.sh                  # capture smoke test via a virtual framebuffer

# Testing
cargo test -p roomler-ai-tests         # integration (MongoDB + Redis; see Test Setup)
cd ui && bun run test:unit             # Vitest
cd ui && bun run e2e                   # Playwright

# Static analysis — what CI runs
cargo fmt --all -- --check
cargo clippy --workspace -- -D warnings
bash scripts/clippy-audited-crates.sh  # --all-targets: api, services, tests, core, log-capture, cli, derp-relay, node-core, localapi + every roomler-ai-mod-* crate
cd ui && vue-tsc --noEmit

# Dependency audit
cargo audit / cargo outdated ;  cd ui && bun audit / bun outdated

# Infrastructure
docker compose up -d                   # MongoDB (27019), Redis (6379), MinIO (9000), coturn
```

⚠️ **`cargo clippy --workspace` compiles the feature UNION and can never see a
profile or a feature-gated backend.** `--features full` is a *separate* CI clippy
step — the only one that compiles the capture backend. Run
`cargo check -p roomler-ai-tunnel-core --features overlay-l3,overlay-netstack --all-targets`
in WSL before pushing; a `#[cfg(windows)]` helper needs the same gate on its test.

⚠️ `--workspace` clippy compiles only `pub mod fixtures` from `crates/tests` (every
test module is `#[cfg(test)]`-gated), so `Checking roomler-ai-tests` in a build log
is **not** evidence the tests build.

**Agent build deps**: on Linux, `--features full` (its `media` = `scrap-capture` +
`openh264-encoder`, plus `enigo-input`) needs
`sudo apt install -y libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev`. OpenH264 compiles
from C source on the first build. The no-feature build compiles on any `rust:bookworm`
image. It gives a signalling-only agent for CI that is **not usable in production** (no
capture, no input).

**Encoders**: preference resolves **CLI `--encoder` > env `ROOMLERD_ENCODER` >
`encoder_preference` in config TOML > `Auto`**. Everything else is in the
**`encoder-cells` skill** + `docs/encoders.md`: the child-process capability probe, the
cell matrix, the denylist, the per-backend FFmpeg traps. Load the skill before touching
`agents/roomlerd/src/encode/`.

## Architecture

```
crates/
  config/             → Settings (env vars via ROOMLER__ prefix)
  db/                 → MongoDB models + indexes (native driver, no ORM)
  services/           → auth, DAOs, export, background tasks, OAuth, push, email, Giphy, Claude AI
  remote_control/     → the wire: signalling, consent, audit, TURN creds, ACL rule shapes
                        (agent-side users set default-features = false)
  localapi/           → LocalAPI protocol leaf crate (re-exported as tunnel_core::localapi)
  agent-core/         → roomler-node-core: daemon-free agent building blocks (the companion deps THIS)
  tunnel-core/        → tunnels + the overlay data plane, shared by the CLI and the agent
  derp-relay/         → the standalone regional DERP relay
  tcp-turn-conn/      → TURNS-over-TLS-over-TCP for UDP-blocked networks
  roomler-setup-core/ → shared install-wizard machinery
  vendored/           → patched forks (scrap, webrtc*, rtp, wintun-bindings)
  core/               → roomler-core (AGPL, server only): Module trait, hooks, jobs, the module
                        DAG, composition, Core (/ws registry, Redis fan-out, storage, rate limits)
  modules/<name>/     → roomler-ai-mod-<name>: chat · conference (the only mediasoup crate) ·
                        fleet (devices, agent Hub, releases, consent, remote config, fleet RPC) ·
                        remote + network (both on fleet) · saas (an add-on)
  api/                → Axum HTTP/WS server; compose.rs is the host composition
  tests/              → integration tests (real servers; drive the agent in-process)
agents/
  roomlerd/           → the native agent: WebRTC peer, capture, encode, input, overlay, tunnels, SSH
  roomler-cli/        → tunnel client, bin `roomler` (the command surface lives in the LIB)
  roomler-cli-shim/   → installed by the MSI/.deb as `roomler`; re-execs `roomlerd cli`
  roomlerdw/          → what the per-user Scheduled Task runs: starts the daemon with no window
  roomler-desktop/    → the tray companion (devices, tunnels, settings, consent)
  roomler-setup/      → Tauri 2 unified install wizard (lib `wizard_app`)
ui/src/               → api/ · components/ · composables/ · stores/ · views/ · plugins/ (docs/ui.md)
scripts/              → dev-xvfb.sh · e2e-*.sh · name-audit.sh · says-roomlerd.cjs · fr-*.sh · anchor-*.sh · signing/
```

**Crate dependency flow**: `config` ← `db` ← `remote_control` ← `services` ← `api`;
`tests` depends on `api` + `config` + `db` + `roomlerd`.

**Modular monolith (FR-69).** The server is `roomler-core` plus modules, composed in
`crates/api/src/compose.rs`.
- Core never calls a module. The inverse flows are hooks.
- The composition is gated by a byte-identical baseline
  (`crates/tests/fixtures/composition.baseline.json`): every route, the index plan,
  every wire name. Re-record it only with `COMPOSITION_UPDATE=1` and a commit message
  that says why.
- An unmounted module answers 503, never a boot refusal.
- Handlers take `State<Core>`.

The eight rules and the module map are in `.claude/rules/modular-monolith.md` +
`docs/modular-monolith.md`.

**Naming**: server crates `roomler-ai-*`, modules `roomler-ai-mod-<name>`, the core
`roomler-core` (`crates/core`), the daemon's shared crate `roomler-node-core`
(`crates/agent-core`). A retired name is never brought back (FR-21, FR-46).

## Test Setup

Suites and harnesses: **`docs/testing.md`**. The lane's assertions and the E2E rig:
`.claude/rules/testing.md`.

- **Integration** (`crates/tests/`): a database per test, real servers on random
  ports; needs MongoDB `:27019` + Redis `:6379`. Run with **`RUST_MIN_STACK=8388608`**:
  some tests build seven servers, and without it a green suite dies with
  `has overflowed its stack`. Add `RUST_LOG` + `--nocapture`, or refusals are silent.
  CI runs this lane on master pushes touching `crates/**` or `agents/roomlerd/**`, on
  PRs touching its `pull_request.paths`, and on dispatch. It does not run on every PR.
- **E2E** (`ui/e2e/`, Playwright): set `E2E_API_URL` (default `:5001`); Mailpit specs
  need `E2E_MAILPIT_URL`. Against a deployment the browser is the **`pwrunner` sidecar
  in the app pod**, and `ROOMLER__APP__FRONTEND_URL` must equal its origin (port
  included) or `/ws` is refused 403.
- **Unit**: Vitest (`ui/src/`), plus in-crate tests in `remote_control`, `roomlerd`
  (CLI tests under `--lib` as `app::tests`) and `services::auth`.

## Environment

`.env` for development (gitignored). Config via `ROOMLER__`-prefixed env vars
(double-underscore separator). `docker-compose.yml` runs MongoDB 7, Redis 7, MinIO
and coturn locally; default DB URL `mongodb://localhost:27019` (tests use no auth).

## Deployment

**Production** is `https://roomler.ai/`, the enrollment `--server` and the controller
origin. Topology and media-path rules: **`docs/deployment.md`** +
`docs/multi-pod-scale-out.md`, in full in `.claude/rules/deployment.md`. Release,
signing and promote: the **`ship-it` skill**.

- **Build ≠ deploy.** Merges build `ghcr.io/roomler/roomler-ai:hosted-<YYYYMMDD>-<sha7>`.
  Nothing rolls until `gh workflow run promote.yml -f tag=…`; ArgoCD then rolls it in
  ~5 s. The lane never writes `latest`, which is the self-host `full` image.
- **Pods**: namespace `roomler-ai`, deployment **`roomler2`**, 2 replicas, hostNetwork,
  maxSurge 0.
- ⚠️ **"Video works for org A but not org B" is a per-NODE media path**, not an app
  bug: the host lacks its RTC-range (40000–49999) DNAT/SNAT/TTL rules. They come from
  the Ansible host vars, so never hand-fix a host. Tell:
  `media transport has no DTLS 15s after connect_transport`.
- ⚠️ **Tenant affinity pins long-lived sockets to one pod.** After an upstream flip,
  also `kubectl rollout restart deploy/roomler2`. A half-open control WS behind a
  TLS-inspecting middlebox shows GREEN but is `agent_offline`.
- **After every roll, field-verify from the fleet**: pods on the new image, the
  online-agent count, an RC session, an overlay pair, a tunnel forward. An exec sweep
  is a biased sample, so take the denominator from the server.

## Post-Implementation Testing

Run the **most specific** command first; if a backend change also affects the
frontend, run both.

| Change type | Command |
|---|---|
| Backend (models, services, routes) | `cargo test -p roomler-ai-tests` |
| Remote-control crate (signalling, wire format) | `cargo test -p roomler-ai-remote-control --lib` |
| Agent library | `cargo test -p roomlerd --lib` |
| Agent with media / input backends | `cargo test -p roomlerd --lib --features full` |
| Agent capture, headless | `./scripts/dev-xvfb.sh` |
| Frontend | `cd ui && bun run build` |
| Frontend unit | `cd ui && bun run test:unit` |
| Full flow | `cd ui && bun run e2e` |

⚠️ The agent builds and unit-tests **natively on Windows**
(`cargo test -p roomlerd --lib`) — the WSL lane is not the only option.

## Pillar invariants — `.claude/rules/`

Each pillar's invariants are a **path-scoped rule** that loads automatically when you
read or edit a file its `paths:` match. ⚠️ **A search loads none, and neither does a
file outside the folder the session started in**: a session that plans from `grep`
output, or works in another worktree, has no rule in context and opens the rule file
itself. **Read the matching rule before designing a change**; a plan made from the docs
alone has missed these before.

| Rule | Loads with | Covers |
|---|---|---|
| `networking.md` | agent, tunnel/DERP crates, network + fleet modules | pillar 2's six commitments, leases, exit nodes, multi-org, peer relays, SSH, fleet RPC, remote config |
| `remote-desktop.md` | agent, companion, remote_control, remote module, RC UI | the `rc:*` wire, `RpcCap` verbs, encoders, consent |
| `modular-monolith.md` | core, modules, api, composition baseline | the module DAG, hooks, composition gate, profiles, `State<Core>` |
| `security.md` | server + UI code, the CSP and the nginx configs | the baseline below, with the reasoning |
| `testing.md` | `crates/tests`, `ui/e2e` | the lane's assertions and skips, the E2E rig |
| `fr-workflow.md` | `docs/fr/` | the FR protocol with its measurements |
| `installers.md` | wizard, packaging | installer proxies, UAC, retired wizards |
| `deployment.md` | promote/image workflows, conference module | pods, media-path DNAT, tenant affinity |
| `server-patterns.md` | api, core, modules, services, db, config | tenancy, auth and the `/ws` roles, the route pattern, DB models and the tombstone rule |
| `frontend.md` | `ui/src`, the Vite config | the plugin order, the API client, the capabilities gate |

These bind with no code open, fleet debugging included:

- ⚠️ **A WebRTC peer MUST be `close()`d. Dropping it frees NOTHING.** Its UDP sockets
  are owned by tasks the ICE agent spawned, so an `Arc` drop leaves every one of them
  live. This once consumed the entire ephemeral port range and **took host DNS down**
  while `ping 1.1.1.1` stayed at 3 ms. That signature (names unresolvable, IPs fine)
  is socket exhaustion, **not** a DNS-server problem (`docs/tunnels.md`).
- ⚠️ **`roomler exec` re-splits argv.** A Windows target needs ONE quoted argument,
  and `;` never `&&`. On a host that restarts its own service it answers "no answer
  from the device within 45s" (the timeout, 30 s by default, plus 15 s of grace; 80s
  where the device's exec consent mode is not `auto`, which adds 35 s), but the
  command ran.
- ⚠️ **Linux root daemons resolve `/etc/roomler/config.toml`**, and `systemctl
  is-active` reads *inactive* while such a host is perfectly healthy (the live daemon
  is an unmanaged orphan). Check `pgrep -x roomlerd` and `roomler peers`, and never
  "restart to fix" on that basis.

## Installation and packaging

`docs/installation.md` · `docs/code-signing.md` · the **`ship-it` skill**, with detail
in `.claude/rules/installers.md`. ONE unified wizard (`agents/roomler-setup`, Tauri 2)
covers every role. Installer bytes stream through `roomler.ai` (`/api/setup/*`,
`/api/agent/installer/*`), **not** `github.com`, so corporate ESET/Defender
allow-lists trust the download.
⚠️ **UAC naming rule**: Windows UAC auto-elevates any EXE whose filename contains
"install", "setup", "update" or "patch", and cargo names test binaries after the
**lib** crate. So a lib target must dodge those substrings (`wizard_app`,
`wizard_shared`), and a user-facing bin that keeps one sets `[[bin]] test = false`.

## Security Baseline

The rules that bind new code. The reasoning behind each is in
**[`docs/security-baseline.md`](security-baseline.md)** and in
`.claude/rules/security.md`, which loads by itself when a session reads or edits server
or UI code, the CSP or an nginx config inside the folder it started in
([The instruction files](#the-instruction-files)). Permission bits:
`docs/permissions.md`.

- **`is_member(tid)` is NOT authorization for anything keyed by id.** Resolve the
  object *within* the tenant (`guards::require_room_in_tenant` /
  `require_message_in_room` / `require_file`; a `message_id` handler uses the message guard), so a
  foreign id 404s.
- **A 403 is an answer, not an expired credential.** It never ends a session. The only
  403 that navigates is `not_a_member`, matched on a server-sent code.
- **Managed roles reconcile additively** (`stored | definition`). ⚠️⚠️
  `EXEC_DEVICE`/`SSH_DEVICE` stay out of every row below `ADMINISTRATOR`.
- **`users.email` holds an address only if that account PROVED it.** It is a unique
  reservation that account-linking keys off; Microsoft is always unverified.
- **Agent tokens are status-checked on every use** (`AuthAgent`). A lookup failure is
  **500, not 401**, and deletion wins over status.
- **A WG public key can't be claimed by two live nodes** in a network
  (`wg_key_taken_by_other`, fail-closed).
- **Push endpoints are SSRF-validated** at subscribe time. **Uploads are sniffed**,
  never trusted. The **message-HTML allowlist** (`useMarkdown.ts`) is the only XSS
  boundary for message content.
- **The CSP lists each loopback origin the RC viewer probes**, port by port
  (`http://127.0.0.1:<port>`, `http://localhost:<port>`), never `:*`, which a test in
  `agents/roomlerd/src/rc_local_turn.rs` refuses. Exercise the remote-control page when
  touching CSP.
- **Publishing identity is an allowlist.** The repo is public, so an author email or a
  GitHub login leaks *who*. `gh auth switch` is global; use `scripts/gh-scoped-config.sh`.
- Prod refuses the default JWT secret, cookies are `Secure`, CORS defaults to the
  frontend origin, and requests are capped at 60/min per IP, with per-(caller, device)
  exec/SSH ceilings after the identity gates.

## The instruction files

`CLAUDE.md` is read by every session and every subagent, so it keeps the mission in short, the rules that bind every change, the daily commands and what to read first, and its maintainer note sets its budget. Everything else goes elsewhere:

- **`.claude/rules/<topic>.md`** invariants tied to code paths. The `paths:` frontmatter makes the rule load on Read/Edit of a matching file. Keep each under 40,000 chars. A rule whose YAML does not parse silently loads on EVERY prompt. Measured 2026-12-10 on Claude Code 2.1.332: a rule loads on a Read, a Write or a one-file `cat` of a matching file, and on an Edit made without a Read only after that edit. It does not load on a Grep or a Glob, and not for a file outside the folder the session started in (a sibling worktree). A 1M-window session is handed only the first 150,000 chars of a rule; the documented cut on a 200k window is 40,000. A block comment, such as the maintainer note in `CLAUDE.md`, is stripped; an inline comment and one inside a code fence reach the model.
- **`docs/*.md`** mechanics, history, field logs.
- **a skill** procedures (release, encoder cells, fleet tests).

### Finding a section of a doc

The docs are a field record and are long on purpose: 276 Markdown files and 15.8 MB under `docs/`, `.claude/` and the root on 2026-12-12, two of them near 900 KB each. A session that reads one whole has spent its context before it has changed a line. `docs/tools/docs-find.cjs` prints the few sections that match a question best, each as `path:first-last` with its size and the headings above it, and the session reads that range. It needs Node 18 or later, and it lists the files through git where there is one. It keeps no index and no cache, so nothing is stale after a pull and nothing is left in a worktree. Its header says how a search ranks.

| Call | Prints |
|---|---|
| `node docs/tools/docs-find.cjs <words of the question>` | the six sections that match best. `--in <path prefix>` narrows the corpus or names another one, `--top N` changes the count, from 1 to 20 |
| `--outline <doc>` | the doc's headings, each with its first line and the size under it. `--under <words>` keeps one branch, `--depth N` cuts the levels |
| `--fr <N>` | the FR's registry row in short, and the outline of its spec. `--fr <words>` searches the specs |
| `--rules <path>` | the rules under `.claude/rules/` whose `paths:` match the file, or any file under the folder, for a session that the rule does not load for by itself |
| `--root <checkout>` | the same from another checkout's docs, as for a worktree whose branch has no copy of the script yet |

**What holds the ranking to account.** `--bench` asks the questions of `docs/tools/docs-find-cases.tsv` and counts how often the wanted section is the first result, among the first three and among the first five. A change to the ranking is tuned on that file and judged on `docs/tools/docs-find-heldout.tsv`: eighty questions in everyday words, ten a topic, written from the docs by sessions that had never seen the script. Forty-eight of them had been read once before the last two changes to the ranking, and the other 32 never before they were counted. A heading that was renamed shows as GONE, a line that lost its TABs as BAD, and the bench then ends with a fault, so the line is corrected. `--selftest` checks the parts with no doc open. No CI lane runs either yet.

Measured 2026-12-12 at `9456a9db7`, the wanted section's place among the results:

| Questions | First | In the first 3 | In the first 5 |
|---|---|---|---|
| the 36 the ranking was tuned on | 23 | 30 | 31 |
| the 80 held out | 33 | 45 | 53 |
| of those, the 32 never read before | 10 | 14 | 18 |

Of the held-out ten a topic, among the first five: encoders 6, keys 9, clipboard 7, network 6, conference 6, install 5, deploy 8, FRs 6. A result counts when any heading above it is the wanted one. A call with its six results prints about 1.5 KB and takes about a third of a second, the start of Node included. The wanted section is the first result four times in ten, so the results are read as candidates: a miss is most often a question asked in words the docs do not use: search again in other words, or outline the doc the first results name.

A full-text index was held against the same eighty questions: SQLite FTS5 over chunks of the docs and the code, built by a script that is not kept here, in 17 s, 51 MB a checkout, built again whenever `HEAD` moves. On the ranking of that day it placed 22 first, 27 in the first three and 30 in the first five. An index also has to be built in each of a hundred worktrees and can be stale, which the search without one cannot.

What it saves a session was measured the same day, once, on 24 of the held-out questions: the first three of each topic. Each was put to a headless session (Sonnet, medium effort, at most 30 turns) in two checkouts of the same commit, one with the script and its paragraph in `CLAUDE.md` and one without, and the session had to name the doc and the line of the heading that answers the question, after reading the section. A script judged the answer: the wanted doc, and a line inside the wanted section. The run tells the script and the paragraph apart from nothing else, and not from each other. Both found the right section 24 times of 24. With the script a session sent 369,000 input tokens on average against 530,000, counted over all its requests with what the cache served (the median 286,000 against 460,000), in 10.2 turns against 14.0, for $0.28 against $0.34. It sent less on 18 of the 24 questions, more on 3, and within a twentieth of the same on 3.

### What a first request holds

Every session pays for its first request before it has read the question, and every subagent pays for most of it again. Measured 2026-12-12 on Claude Code 2.1.332, at master, on one maintainer's setup, as `claude -p --model haiku --max-turns 1 --output-format json --no-session-persistence` with a one-line prompt, the sum of the three input counts of `usage`. A part's weight is the difference between two such runs, one with it and one without:

| Part | Tokens |
|---|---|
| Claude Code itself, with every customisation off (`--safe-mode`) | 24,300 |
| `CLAUDE.md` (14.7 KB reached a session that day) | 5,600 |
| the index of the project's memory, `MEMORY.md` (19.9 KB) | 9,200 |
| the MCP servers (`--strict-mcp-config` takes them out) | 8,500 |
| the listing of the skills (`--disable-slash-commands` takes it out) | 3,900 |
| the rest: the user-level `CLAUDE.md`, the git status, the agents | 3,100 |
| the whole first request | 54,600 |

Three things follow from it. `CLAUDE.md` is a tenth of the request, and a byte of it costs every session, so its budget is held (its maintainer note). The memory index costs more than `CLAUDE.md` does, at about 2.1 bytes a token since it is dense with numbers and names: a line of status belongs in its note, and the index keeps the line that says when to open the note. An MCP server costs a name for each of its tools even when no tool is called: one server with 229 tools was 5,700 of the 8,500, measured alone, and the connectors of a claude.ai account 2,500. A server that one kind of session uses is registered for that kind of session and not for the project.

The 24,300 of Claude Code itself are mostly the definitions of its built-in tools. Taking one tool out of a request (`--disallowedTools <name>`) took off, the same day: `Skill` 3,900 (it carries the listing above), `Agent` 2,900, `Workflow` 2,100, `Bash` 1,900, `ScheduleWakeup` 1,700, `Grep` 1,300, `ReportFindings` 900, `Read` 700, `ListAgents` 600, and under 400 each for the rest. The deferred loading of tools is what keeps the request this small: with `ToolSearch` taken out, every deferred tool arrives in full and the request grew by 21,000. The git instructions with the status snapshot were 900 (`includeGitInstructions`).

The probe is a headless session, and an interactive session starts heavier. Measured the same day in the checkout that sessions start in, with the switches of the next part set: the probe's request was 32,397 tokens, and the first request of an interactive session was 48,086. That session was started with the same one-line prompt as its argument and on the same model, and the sum is of the same three counts, read from the `usage` of the first assistant record in its transcript. The difference is built-in tools, which an interactive session carries in full where a headless one defers them: `/context` counted 21.7k of system tools loaded and 31.8k deferred in the interactive session, against 4.7k and 17.7k in the headless one. The `Artifact` tool alone is 10,279 of it. With `"enableArtifact": false` the interactive request was 37,807, and the probe's stayed at 32,397 with the switch and without it. No documented setting defers more of the built-in tools: `ENABLE_TOOL_SEARCH` governs the tools of MCP servers. So the figures of this part and of the next are a headless session's. They rank the parts and judge a switch, and what an interactive session starts at is measured in an interactive session.

### Taking weight off a first request

What a project's sessions never use can be kept out of their first request, and most of it is a line of settings. Which tools and skills are unused is counted, not guessed: the `tool_use` names in the transcripts of three weeks (1,615 transcripts on 2026-12-12) showed no call of three built-in tools, two calls of an account connector, and no invocation of most listed skills. The switches below were then set for this project, each measured as above, alone or as the next step after the ones before it:

| Switch | Where it is set | Took off | What it costs |
|---|---|---|---|
| An MCP server that another kind of work uses is registered for that work's folders, not for this project (`claude mcp remove`, then `claude mcp add -s local` there) | the user's local MCP registrations | 5,700 | nothing here |
| `"permissions": { "deny": ["Workflow", "ScheduleWakeup", "ReportFindings"] }` | `.claude/settings.json` | 4,700 | workflows, a self-paced `/loop`, and the report tool of the review skill |
| `"disableClaudeAiConnectors": true` | `.claude/settings.json` | 2,500 | the account's connectors (mail, documents) in this project |
| `"syncClaudeAiSkills": false` | `.claude/settings.local.json` (the documentation says a `false` in `.claude/settings.json` is ignored) | 3,200 | the account's skills (office formats, research) |
| `"skillOverrides": { "<name>": "user-invocable-only" }` for 13 built-in skills, and for 7 user skills and old commands | `.claude/settings.json` for the 13, `.claude/settings.local.json` for the 7 | 2,300 and 300 | Claude no longer offers them by itself; `/<name>` still runs each |
| `"enabledPlugins": { "<plugin>@<marketplace>": false }` for five plugins | `.claude/settings.local.json` | 1,200 | those plugins in this project |
| The memory index keeps one line that names every open lane, and the lines themselves stand in a sub-index | the project's memory | 2,100 | a session opens the sub-index before it touches a lane |
| `"enableArtifact": false` | `.claude/settings.local.json` | 10,300 of an interactive session's request, and nothing of the probe's | no session of this project publishes an artifact; the tool had 18 calls in 2 of 1,609 transcripts of three weeks |

With every switch set, the same probe in a clean worktree went from 54,600 tokens to 31,900. In the checkout that sessions start in it is 33,300, and 32,500 on Opus, where a worktree was 53,900 that morning; the six real sessions started there last before the switches had a median of 55,700, and the six newest subagent runs one of 56,500, since a subagent begins with the same request. That checkout was 2,200 heavier than a worktree, by a git status of 950 lines and by its local, untracked skills, and is 1,400 heavier with the status clean: measure where the sessions start. These are the probe's figures. An interactive session in that checkout starts at 48,100 tokens with the switches above the last row, and at 37,800 with the last row too ([what a first request holds](#what-a-first-request-holds)).

The weights do not add up to the difference, and one part moved the other way. The listing of the skills weighed 3,900 in the worktree with everything on, and 8,900 there once the three tools, the plugins and the connectors were off; the two switches for skills then took it to 2,900. Why it grew was not found. So a set of switches is judged by the request measured with all of them set, and not by the sum of their lines.

Two switches did not do what one would expect. A `permissions.deny` rule `Skill(<name>)` stops the invocation and leaves the skill in the listing. `ENABLE_CLAUDEAI_MCP_SERVERS=false` takes the connectors out when it is in the environment of the process, and did nothing as an `env` entry of the settings file. The switches are in two files. The three that take away nothing a session of this project has used are in the tracked `.claude/settings.json`, so every worktree has them: with them alone the first request of a fresh worktree went from 46,700 tokens to 37,200, and to 36,400 on Opus. A denied tool comes back when its name leaves that list, and a hidden skill is run by its slash command. `"syncClaudeAiSkills": false` was tried there too and did nothing, as the documentation says. The rest is in the untracked `.claude/settings.local.json` of the checkout that sessions start in, and is one machine's choice.

How a file is worded does not change the weight. On 2026-12-12 `CLAUDE.md`, the rule files, the worker's agent file and the skills were re-worded into one rule a bullet. A script held each new file against the old one (every number, path, name and code span of the old text stands in the new), and a session that had not written the new text then read it against the old, rule by rule, and put back what was lost: seven details in sixteen files. The files kept 97 to 103 per cent of their bytes in about a third fewer lines. They held no filler to cut, and a bullet or a table row costs a few tokens more than the dense line it replaces, so `CLAUDE.md` reaches a session about 250 tokens heavier than before. What the re-wording buys is a rule that is found and read by itself. The length of a skill's description does not count either: in another repository, measured the same day, a first request weighed the same with the descriptions a third shorter, and a listed skill cost about 66 tokens whatever its description held. Why was not found. So a first request gets lighter by what is listed and loaded, and not by how it is worded.

A worktree gets the tracked switches when its branch takes master in, and it never gets the local file of the checkout that sessions start in. The switches of that file can stand in a worktree's own untracked `.claude/settings.local.json` and move no branch: a worktree whose branch did not hold the tracked switches yet started at 45,500 tokens and, with them, at 31,100.
