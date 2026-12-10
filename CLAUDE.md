# Roomler — the mission, and the model tier this work requires

**Read this block first, on every task. It is prefixed to every prompt on purpose.** This is its short form; [`docs/mission.md`](docs/mission.md) holds it in full.

**§1 What Roomler is.** One open-source product that replaces three (Tailscale, TeamViewer and Microsoft Teams) on one daemon and one web app: remote desktop and control from any browser, with nothing to install on the controlling side; a WireGuard private network between your machines, whose server coordinates and **never carries plaintext**; and team collaboration (video, chat, rooms, files) on top.

**§2 The acceptance bar is "it just works"**, on the hosts, networks, platforms and sessions people actually have (a GPO-locked corporate desktop, CGNAT, symmetric NAT, an enterprise full-tunnel VPN, a headless cluster node, a locked screen, nobody logged in), not on a lab network. **CI green ≠ done**: networking and remote-desktop changes are proven on the real fleet (`roomler exec`, `roomler ssh`) after every roll.

**§3 Model tier.** Any task touching remote desktop or control, the WireGuard overlay (NAT traversal, relays, DERP, tunnels) or WebRTC video conferencing is top-tier work: **Opus 5.5 (`opus`) at maximum effort**, never a weaker model and never a quietly smaller effort budget, whether a router, a subagent spawn or a cost heuristic picks the tier. The reason is the shape of the bugs here: the cause sits layers below the symptom, one change spans every layer, each invariant was paid for in the field, most of the surface is out of reach of tests, and the blast radius is a fleet.

# CLAUDE.md

Guidance for Claude Code working in this repository. **This file is the always-loaded tier: every session and every subagent pays for it.** It holds what must be true before you open anything — the mission, the daily commands, what to read first for each area of the code, the rules that bind every change — plus pointers. Each pillar's invariants are a path-scoped rule in **`.claude/rules/`** that loads itself when you touch that code; depth lives in **[`docs/README.md`](docs/README.md)** (the index of every engineering doc) and in the skills **`encoder-cells`** and **`ship-it`**.

<!--
Maintainer note. Block HTML comments are stripped before the model sees this file, so this note costs no context; whoever opens the file to edit it still reads it.
What belongs here: a fact a session needs BEFORE it reads any code. That means commands, orientation, the rules that bind every change (security, tenancy, the FR process), and the ops signatures a fleet-debugging session needs without opening code. Everything else goes elsewhere: a path-scoped rule in .claude/rules/, a doc that the table below reaches, or a skill, as docs/development.md ("The instruction files") sets out with what loads a rule and when. A block comment like this one is stripped; an inline comment and one inside a code fence reach the model.
Budget: about 60 lines, 100 at most by `wc -l`, and one line per rule: the rule, its reason in a clause, a pointer to its full text. It had grown to 58 KB by 2026-10-28, carrying stale counts, a fixed issue and an FR's field log. An FR's field results belong in its spec and issue, never here. Counts that drift (tests, docs, routes) don't belong here either. §1–§3 above are mirrored in docs/mission.md (in full) and in the operator's user-level CLAUDE.md, so edit them together.
-->

## Rules that bind every change

- **An FR comes first.** A feature or program bigger than a one-PR fix gets a Functional Requirement as a step of the plan. Open its issue before you implement, since that is the only collision guard across parallel sessions; claim N by adding your row to `docs/fr/README.md` in the same commit, never by scanning the folder, and on a collision the lower issue number keeps FR-N. [The workflow](docs/fr/README.md).
- **An FR closes only when its acceptance criteria are field-verified**, with its boxes ticked in the same breath and its docs written, because CI green is not a result: a field result shows the test failing on the current deploy first. A regression reopens it. [The workflow](docs/fr/README.md).
- **One daemon per enrolled machine.** `roomlerd` is the remote-desktop target, the tunnel exit and client, the overlay node and the SSH server, so "just add another install" is almost always wrong: much of its state is host-global. [Project Overview](docs/development.md#project-overview), `docs/multi-org.md`.
- **The server coordinates but never carries plaintext.** Pixels, keystrokes, SSH bytes and tunnel payloads go P2P or through a relay that only sees ciphertext, so a design that makes the control plane a data path is wrong on those grounds alone. [Project Overview](docs/development.md#project-overview).
- **`is_member(tid)` is not authorization for anything keyed by id**: resolve the object within the tenant, so that a foreign id 404s. The whole Security baseline with its reasons: `.claude/rules/security.md`, which loads with server and UI code, and [`docs/security-baseline.md`](docs/security-baseline.md).
- **Publishing identity is an allowlist**, because the repository is public and an author email or a GitHub login leaks who. `gh auth switch` is global, so scope `gh` with `scripts/gh-scoped-config.sh`. [Security Baseline](docs/development.md#security-baseline).
- **A retired name is never brought back** (FR-21, FR-46), and `scripts/name-audit.sh` refuses one in CI. Server crates are `roomler-ai-*`, modules `roomler-ai-mod-<name>`, the core `roomler-core`, the daemon's shared crate `roomler-node-core`. [The retired names](docs/retired-names.md).
- **The UAC rule.** Windows UAC auto-elevates any EXE whose name holds "install", "setup", "update" or "patch", and cargo names test binaries after the lib crate, so a lib target dodges those substrings (`wizard_app`) and a user-facing bin that keeps one sets `[[bin]] test = false`. `.claude/rules/installers.md`.
- **Build ≠ deploy.** A merge only builds `ghcr.io/roomler/roomler-ai:hosted-<YYYYMMDD>-<sha7>`, and nothing rolls until `gh workflow run promote.yml -f tag=…`, because a roll replaces a pod and re-homes every long-lived socket on it; every roll is then field-verified from the fleet. [Deployment](docs/development.md#deployment), the `ship-it` skill.

These bind with no code open, fleet debugging included ([in full](docs/development.md#pillar-invariants--clauderules), and in `.claude/rules/networking.md`):

- **A WebRTC peer MUST be `close()`d; dropping it frees nothing**, because tasks the ICE agent spawned own its UDP sockets. A leak once ate the ephemeral port range and took host DNS down while `ping 1.1.1.1` stayed at 3 ms: names unresolvable with IPs fine is socket exhaustion, not a DNS-server problem.
- **`roomler exec` re-splits argv**: a Windows target needs ONE quoted argument, and `;` never `&&`. A host that restarts its own service answers "no answer from the device" (after 45 s by default), but the command ran.
- **A Linux root daemon resolves `/etc/roomler/config.toml`**, and `systemctl is-active` reads *inactive* while such a host is healthy, since the live daemon is an unmanaged orphan: check `pgrep -x roomlerd` and `roomler peers`, and never "restart to fix" on that basis.

## Daily commands

- What CI runs: `cargo fmt --all -- --check`, `cargo clippy --workspace -- -D warnings`, `bash scripts/clippy-audited-crates.sh`, and `cd ui && bun run build`, which includes `vue-tsc --noEmit`.
- ⚠️ Workspace clippy compiles the feature union and none of the test modules of `crates/tests`: `--features full` is its own CI step, and `cargo check -p roomler-ai-tunnel-core --features overlay-l3,overlay-netstack --all-targets` runs in WSL before a push.
- Run the most specific test first ([which one](docs/development.md#post-implementation-testing)). `cargo test -p roomler-ai-tests` needs `docker compose up -d` (MongoDB `:27019`, Redis `:6379`) and `RUST_MIN_STACK=8388608`.
- Every other command, the daemon's builds and its encoder order: [Commands](docs/development.md#commands).

## Before you start, read

A rule in `.claude/rules/` loads when a session reads or edits a file its `paths:` match, and a search (Grep, Glob) loads none. A file outside the folder the session started in loads no rule either, so a session in another worktree, or one that plans from search output, opens the rule file itself before it designs a change.

| Before you | Read |
|---|---|
| touch remote desktop (pillar 1): capture, encode, input, consent, the `rc:*` wire | `.claude/rules/remote-desktop.md`, `docs/remote-control.md`; the `encoder-cells` skill before `agents/roomlerd/src/encode/` |
| touch networking (pillar 2): the overlay, tunnels, DERP, roomler SSH, fleet RPC, remote config | `.claude/rules/networking.md` (pillar 2's design goal and six commitments), `docs/overlay-communication.md`, `docs/tunnels.md` |
| touch collaboration (pillar 3): chat, conferencing, files, rooms | `docs/real-time.md`, `docs/ui.md`; `.claude/rules/deployment.md` for the conference media path |
| change core, a module, `api` or the composition baseline | `.claude/rules/modular-monolith.md`, `docs/modular-monolith.md` |
| change tenancy, auth, a route or a DB model (the tombstone rule) | `.claude/rules/server-patterns.md`, `.claude/rules/security.md`, `docs/api.md`, `docs/data-model.md` |
| change the web UI | `.claude/rules/frontend.md`, `.claude/rules/security.md`, `docs/ui.md` |
| write or run a test | `.claude/rules/testing.md`, `docs/testing.md`, [Test Setup](docs/development.md#test-setup) |
| change the wizard, an installer or packaging (the UAC rule) | `.claude/rules/installers.md`, `docs/installation.md`, `docs/code-signing.md` |
| open, claim or close an FR | [`docs/fr/README.md`](docs/fr/README.md), the workflow and the registry; `.claude/rules/fr-workflow.md` |
| release, promote or deploy | the `ship-it` skill, `.claude/rules/deployment.md`, `docs/deployment.md` |
| debug the fleet, or meet a symptom that may be known | [Known issues](docs/known-issues.md), [Deployment](docs/development.md#deployment) (the per-node media path, tenant affinity), and the no-code-open lines above |
| need the code layout, the stack, the environment or why one daemon per machine | [`docs/development.md`](docs/development.md) |
