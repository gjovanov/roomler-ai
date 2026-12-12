# Roomler — the mission, and the model tier this work requires

**Read this block first, on every task. It is prefixed to every prompt on purpose.** This is its short form; [`docs/mission.md`](docs/mission.md) holds it in full.

**§1 What Roomler is.** One open-source product that replaces three (Tailscale, TeamViewer and Microsoft Teams) on one daemon and one web app:
- **Remote desktop and control** from any browser, to any of your machines anywhere, with nothing to install on the controlling side.
- **A secure private WireGuard network** between those machines: the mesh that the remote desktop, SSH and tunnels all ride on. It is end-to-end encrypted, and its server coordinates and **never carries plaintext**.
- **Team collaboration** on top: video conferencing, chat, rooms, files.

Three products, one binary, one identity, one install: that packaging is the product thesis, not an implementation detail.

**§2 The acceptance bar is "it just works"**, not on a clean lab network but on the networks people actually have. Every cell is a shipped, field-verified configuration, not an aspiration:

| | Every one of these |
|---|---|
| Hosts | unmanaged personal laptop · GPO-locked corporate desktop with no admin rights, EDR and a TLS-inspecting middlebox · bare server · VM |
| Networks | home NAT · CGNAT · symmetric-NAT corporate LAN · consumer VPN · enterprise full-tunnel VPN that reroutes and reaps routes underneath us |
| Platforms | Windows, Linux and macOS: desktop, headless, containers, WSL, and k8s / OpenShift cluster nodes with no session at all |
| Sessions | attended desktop · locked screen · SYSTEM / root service · nobody logged in |

- A change that works on the dev box and breaks a corporate laptop behind a full-tunnel VPN **has not worked**.
- **CI green ≠ done**: networking and remote-desktop changes are proven on the real fleet (`roomler exec`, `roomler ssh`) across those topologies after every roll.

**§3 Model tier.** Any task touching remote desktop or control, the WireGuard overlay (NAT traversal, relays, DERP, tunnels) or WebRTC video conferencing is top-tier work: **Opus 5.5 (`opus`) at maximum effort**. Never a weaker model and never a quietly smaller effort budget, whether a router, a subagent spawn or a cost heuristic picks the tier. The reason is the shape of the bugs here:
- The cause sits three layers below the symptom.
- One change spans every layer and is wrong in exactly one of them.
- The invariants are non-obvious and each was paid for in the field. Each of these reads as a harmless simplification to a model that is pattern-matching instead of reasoning, and each was a live production incident:
  - `Some([])` means *deny* while `None` means *no policy compiled*.
  - Pooling an overlay address before the tombstone locks the next joiner out permanently.
  - `ssh` is a prefix of `ssh-consent` and the two mean different things, so the match must stay equality.
- Most of the surface is out of reach of tests.
- The blast radius is a fleet: the daemon runs as SYSTEM/root on every enrolled machine and updates itself.

# Working in this repository

<!-- Maintainer note. Block HTML comments are stripped before the model sees this file, so this note costs no context; whoever opens the file to edit it still reads it.
What belongs here: a fact a session needs BEFORE it reads any code. That means commands, orientation, the rules that bind every change (security, tenancy, the FR process), and the ops signatures a fleet-debugging session needs without opening code. Everything else goes elsewhere: a path-scoped rule in .claude/rules/, a doc that the table below reaches, or a skill, as docs/development.md ("The instruction files") sets out with what loads a rule and when. A block comment like this one is stripped; an inline comment and one inside a code fence reach the model.
This file is the always-loaded tier: every session and every subagent pays for it. Its budget is bytes, not lines: keep what reaches a session under 15.5 KB (measured 2026-12-12 after the re-wording: about 15.3 KB in 131 lines, against 14.9 KB in 60 lines before it, since the bullets and tables cost about 250 tokens more than the dense lines did; this note is stripped). Form: one bullet per rule, with the rule in bold, then its reason, what to do, and a pointer to its full text, each in a short sentence or a sub-bullet. No rule file loads for a session that works in another worktree, so a rule such a session must meet keeps its bullet here, or a row below whose condition names its situation; a rule shortened into words that read the same and bind less is a loss, not a saving. What else a session's first request holds, and what each part weighs, is measured in `docs/development.md` ("The instruction files"). The file had grown to 58 KB by 2026-10-28, carrying stale counts, a fixed issue and an FR's field log. An FR's field results belong in its spec and issue, never here. Counts that drift (tests, docs, routes) don't belong here either. §1–§3 above are mirrored in docs/mission.md (in full) and in the operator's user-level files, so edit them together. -->

## Rules that bind every change
- **An FR comes first.** Every substantial feature or multi-step program gets a Functional Requirement tracked in GitHub: a new capability, a performance arc, a protocol change, anything bigger than a one-PR fix. Creating it is a step of the plan, not a write-up filed afterwards.
  - Before you implement: re-fetch master, list the open FR issues, then open its issue. That is the only collision guard that works across parallel sessions.
  - Claim N by adding your row to `docs/fr/README.md` in the same commit as the spec, never by scanning the directory. On a collision the lower issue number keeps FR-N. [The workflow](docs/fr/README.md).
- **An FR closes only when its acceptance criteria are field-verified**, because CI green is not a result.
  - Show the field test FAILING on the current deploy first.
  - Before the close, write the docs for what it built, in house style: mermaid, tables, `file:line` anchors, a `docs/README.md` row.
  - While it is open, each merged PR adds a `## Step log` row to its issue.
  - Tick its boxes in the same breath as the close (`scripts/fr-verification-debt.sh` checks daily). The close comes with `## Result — field-verified on <version>`.
  - A regression reopens it. [The workflow](docs/fr/README.md).
- **One daemon per enrolled machine.** `roomlerd` is the remote-desktop target, the tunnel exit and client, the overlay node and the SSH server, so "just add another install" is almost always wrong:
  - its TUN adapter has a fixed name and GUID;
  - its LocalAPI pipe is a singleton;
  - its exit, DNS and WFP state is host-global;
  - the updater is per machine. [Project Overview](docs/development.md#project-overview), `docs/multi-org.md`.
- **The server coordinates but never carries plaintext.** Pixels, keystrokes, SSH bytes and tunnel payloads go P2P or through a relay that only sees ciphertext. A design that makes the control plane a data path is wrong on those grounds alone. [Project Overview](docs/development.md#project-overview).
- **`is_member(tid)` is NOT authorization for anything keyed by id.**
  - Resolve the object within the tenant, so that a foreign id 404s: `guards::require_room_in_tenant`, `require_message_in_room`, `require_file`. A `message_id` handler uses the message guard.
  - The whole Security baseline with its reasons is `.claude/rules/security.md`. Open it before you change server or UI code: it loads by itself only for such a file inside the folder the session started in. [`docs/security-baseline.md`](docs/security-baseline.md).
- **`EXEC_DEVICE`, `SSH_DEVICE` and `RECORD_REMOTE_SCREEN` stay out of every managed role below `ADMINISTRATOR`.**
  - Why: exec and SSH run as SYSTEM/root with nobody watching, and a recording outlives the session.
  - Trap: managed roles reconcile additively at boot (`stored | definition`, never a replace). A one-token edit such as `DEFAULT_ADMIN |= EXEC_DEVICE` reads as tidying, and opens exec as SYSTEM across the deployment at the next boot, with no migration to review and no admin action to audit. Taking the bit out of the definition again revokes nothing. `.claude/rules/security.md`, [`docs/permissions.md`](docs/permissions.md) §2–§3.
- **Publishing identity is an allowlist**, because the repository is public and an author email or a GitHub login leaks who. `gh auth switch` is global, so scope `gh` with `scripts/gh-scoped-config.sh`. [Security Baseline](docs/development.md#security-baseline).
- **A retired name is never brought back** (FR-21, FR-46), and `scripts/name-audit.sh` refuses one in CI. The names in use:
  - server crates `roomler-ai-*`, modules `roomler-ai-mod-<name>`;
  - the core `roomler-core` (`crates/core`);
  - the daemon's shared crate `roomler-node-core` (`crates/agent-core`). [The retired names](docs/retired-names.md).
- **The UAC rule.** Windows UAC auto-elevates any EXE whose name holds "install", "setup", "update" or "patch", and cargo names test binaries after the lib crate. So:
  - a lib target dodges those substrings (`wizard_app`, `wizard_shared`);
  - a user-facing bin that keeps one sets `[[bin]] test = false`. `.claude/rules/installers.md`.
- **Build ≠ deploy.**
  - A merge to master builds `ghcr.io/roomler/roomler-ai:hosted-<YYYYMMDD>-<sha7>` when it can change the image, and deploys nothing.
  - Nothing rolls until `gh workflow run promote.yml -f tag=…`, because a roll replaces a pod and re-homes every long-lived socket on it.
  - Every roll is then field-verified from the fleet: pods on the new image, the online-agent count, an RC session, an overlay pair, a tunnel forward. Take the denominator from the server, since an exec sweep is a biased sample. [Deployment](docs/development.md#deployment), the `ship-it` skill.

These bind with no code open, fleet debugging included ([in full](docs/development.md#pillar-invariants--clauderules), and in `.claude/rules/networking.md` and `.claude/rules/deployment.md`):
- **A WebRTC peer MUST be `close()`d; dropping it frees nothing**, because tasks the ICE agent spawned own its UDP sockets.
  - A leak once ate the ephemeral port range and took host DNS down while `ping 1.1.1.1` stayed at 3 ms.
  - Tell: names unresolvable with IPs fine is socket exhaustion, not a DNS-server problem. The one-liner that checks it: `docs/tunnels.md`.
- **`roomler exec` re-splits argv.**
  - A Windows target needs ONE quoted argument, and `;` never `&&`.
  - On a host that restarts its own service it answers "no answer from the device within 45s", but the command ran. The 45s is the timeout, 30 s by default, plus 15 s of grace; it is 80s where the device's exec consent mode is not `auto`, which adds 35 s.
- **A Linux root daemon resolves `/etc/roomler/config.toml`**, and `systemctl is-active` reads *inactive* while such a host is healthy, since the live daemon is an unmanaged orphan. Check `pgrep -x roomlerd` and `roomler peers`, and never "restart to fix" on that basis.
- **"Video works for org A but not org B" is a per-NODE media path**, not an app bug: the host lacks its RTC-range (40000–49999) DNAT/SNAT/TTL rules.
  - They come from the Ansible host vars, so never hand-fix a host.
  - Tell: `media transport has no DTLS 15s after connect_transport`.
- **Tenant affinity pins long-lived sockets to one pod.**
  - After an upstream flip, also `kubectl rollout restart deploy/roomler2`.
  - A half-open control WS behind a TLS-inspecting middlebox shows GREEN but is `agent_offline`.

## Daily commands
- **The static checks CI runs:** `cargo fmt --all -- --check`, `cargo clippy --workspace -- -D warnings`, `bash scripts/clippy-audited-crates.sh`, and `cd ui && bun run build`, which includes `vue-tsc --noEmit`.
- ⚠️ **Workspace clippy compiles the feature union**, so it never sees a profile or a feature-gated backend. Of `crates/tests` it compiles only `pub mod fixtures`, so `Checking roomler-ai-tests` is no evidence the tests build.
  - `--features full` and `cargo check -p roomler-ai-tests --all-targets` are CI steps of their own.
  - A `#[cfg(windows)]` helper needs the same gate on its test.
  - Before a push, run `cargo check -p roomler-ai-tunnel-core --features overlay-l3,overlay-netstack --all-targets` in WSL.
- **Run the most specific test first** ([which one](docs/development.md#post-implementation-testing)). `cargo test -p roomler-ai-tests` needs:
  - `docker compose up -d` (MongoDB `:27019`, Redis `:6379`);
  - `RUST_MIN_STACK=8388608` (some tests build seven servers);
  - `RUST_LOG` with `--nocapture`, or refusals are silent.
  - CI runs that lane only on the paths it watches (master pushes touching `crates/**` or `agents/roomlerd/**`, PRs touching its `pull_request.paths`, dispatch), not on every PR.
- Every other command, the daemon's builds (one with no features is signalling-only, not usable in production) and its encoder order: [Commands](docs/development.md#commands).

## Before you start, read
**When a rule loads.** A rule in `.claude/rules/` loads when a session reads or edits a file its `paths:` match inside the folder the session started in. A search (Grep, Glob) loads none, and neither does a file in another worktree. So a session that works in another worktree, or plans from search output, opens each rule whose `paths:` match the files it will change, from the checkout it works in, before it designs a change. The last table below is the short form; a plan made from the docs alone has missed these before.

**The docs are too long to read whole**: `docs/remote-control.md` and `docs/rate-control.md` are about 900 KB each, a row of the FR registry is up to 12 KB on one line, and [`docs/README.md`](docs/README.md), the index of every engineering doc, is 74 KB. Find the section instead:

| Call | Prints |
|---|---|
| `node docs/tools/docs-find.cjs <words of the question>` | the sections that match it best, each as `path:first-last` with its size and the headings above it |
| `--outline <doc>` | a doc's headings with their lines |
| `--fr <N>` | an FR's registry row in short and the outline of its spec |
| `--rules <path>` | the rules whose `paths:` match a file |

Read the range it prints, and search again in other words before you read a doc from its top. It reads the checkout the shell stands in and keeps no index; `--root <checkout>` names another, as for a worktree whose branch has no copy yet. For an exact name, grep. Procedures are the skills **`encoder-cells`** and **`ship-it`**.

| Before you | Read |
|---|---|
| touch remote desktop (pillar 1): capture, encode, input, consent, the `rc:*` wire, or an agent capability verb (`RpcCap`) | `.claude/rules/remote-desktop.md`, `docs/remote-control.md`; the `encoder-cells` skill before `agents/roomlerd/src/encode/` |
| touch networking (pillar 2): the overlay and its address leases, ACL and exit nodes, multi-org, peer relays, tunnels, DERP, roomler SSH, fleet RPC, remote config | `.claude/rules/networking.md` (pillar 2's design goal and six commitments), `docs/overlay-communication.md`, `docs/tunnels.md` |
| touch collaboration (pillar 3): chat, conferencing, files, rooms | `docs/real-time.md`, `docs/ui.md`; `.claude/rules/deployment.md` for the conference media path |
| change core, a module, `api` or the composition baseline | `.claude/rules/modular-monolith.md`, `docs/modular-monolith.md` |
| change tenancy, auth, a role or a permission bit, a route or a DB model (the tombstone rule) | `.claude/rules/server-patterns.md`, `.claude/rules/security.md`, `docs/api.md`, `docs/data-model.md`, `docs/permissions.md`; user sessions are irrevocable ([Known issues](docs/known-issues.md)) |
| change the web UI, or the CSP and headers it is served with (`files/security-headers.conf`) | `.claude/rules/frontend.md`, `.claude/rules/security.md`, `docs/ui.md`; after a CSP change, exercise the remote-control page |
| write or run a test | `.claude/rules/testing.md`, `docs/testing.md`, [Test Setup](docs/development.md#test-setup) |
| change the wizard, an installer, packaging or the daemon's updater (the UAC rule; installer bytes stream through `roomler.ai`, not `github.com`, so corporate allow-lists trust the download) | `.claude/rules/installers.md`, `docs/installation.md`, `docs/code-signing.md`; the updater's manifest is unsigned ([Known issues](docs/known-issues.md)) |
| open, claim or close an FR | [`docs/fr/README.md`](docs/fr/README.md): the workflow, `## Claiming a number` and `## Closing an FR` all come before its `## Registry`, and the file is too long to read whole; `.claude/rules/fr-workflow.md` |
| release, promote or deploy, or change an image workflow, a Dockerfile or a compose file | the `ship-it` skill, `.claude/rules/deployment.md`, `docs/deployment.md` |
| debug the fleet, read production data, or meet a field failure you cannot yet explain | [Known issues](docs/known-issues.md), `.claude/rules/deployment.md` (the per-node media path, tenant affinity, reading production Mongo), and the no-code-open lines above |
| need the code layout, the stack, the environment or why one daemon per machine | [`docs/development.md`](docs/development.md) |
