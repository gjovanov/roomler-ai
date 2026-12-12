---
paths:
  - "agents/roomlerd/src/**"
  - "agents/roomler-cli/**"
  - "agents/roomler-cli-shim/**"
  - "agents/roomler-desktop/src/**"
  - "crates/tunnel-core/**"
  - "crates/derp-relay/**"
  - "crates/tcp-turn-conn/**"
  - "crates/localapi/**"
  - "crates/agent-core/**"
  - "crates/modules/network/**"
  - "crates/modules/fleet/**"
  - "crates/remote_control/src/models.rs"
---

# Networking — pillar 2 invariants

<!-- Moved from CLAUDE.md on 2026-10-28 (verbatim then; re-worded on 2026-12-12 into one rule a bullet, no rule changed), when that file had grown to 58 KB and was
     loaded on every prompt and into every subagent. CLAUDE.md keeps a one-line pointer per topic plus the cross-pillar invariants. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules). Keep it under 40,000
     characters: from Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like
     this one are stripped before the model sees the file. -->

Read this before designing or changing anything in the overlay, tunnels, DERP, relays, roomler SSH, fleet RPC, multi-org or remote configuration. Mechanics and history: `docs/overlay-communication.md` and the docs it links.

### Pillar 2 design goal — read before touching networking code

> **A resilient, secure private network that "just works" — at maximum performance and lowest achievable latency — across varied and complex real-world network infrastructures.**

Six commitments, all load-bearing in the code today; don't regress them. Mechanics: `docs/overlay-nat-traversal.md`, `docs/overlay-communication.md`.

1. **Best carrier that works, always measured, never assumed.** LAN → direct-public → srflx hole-punch → single-relay (TURN) → org relay (FR-19) → DERP over WSS :443, chosen by a server verdict over measured `CapVector`s.
   - Heuristics may detect; they never decide.
   - **Never ratchet**: a node that fell to relay keeps re-attempting direct (make-before-break, then relentless re-upgrade).
2. **A floor that always connects.** With every UDP path blocked, DERP over TLS :443 still carries the mesh (`derp_floor`). Connectivity is never all-or-nothing.
3. **Never self-wedge.** A mesh feature must never cost the operator their own remote access to the box. Route/exit/firewall changes pin carrier + control-plane exemptions FIRST, and withhold the change if they can't. Route guards re-assert; boot reconcilers heal stale state after a hard exit.
4. **No OS privileges required as a fallback.** Where a TUN or routing table is unavailable or owned by someone else, `overlay-netstack` gives the same mesh through a userspace stack + loopback SOCKS5 front, with zero routing changes.
5. **Default-deny, tenant-scoped, end-to-end encrypted**: overlay ACLs, tunnel ACLs, and an agent-local gate that survives a compromised server. Every decision audited.
6. **Field-validated, not CI-validated.** Proven on the real fleet across the topologies of the acceptance bar (`CLAUDE.md` §2) via `roomler exec` after every roll. CI green ≠ done.

### Networking

Start at `docs/overlay-communication.md`. Sub-topics: `overlay-nat-traversal.md`, `overlay-exit-nodes.md`, `overlay-wfp.md`, `multi-org.md`, `magicdns.md`, `tunnels.md`, `tunnel-install.md`, `roomler-ssh.md`, `fleet-rpc.md`, `remote-config.md`, `ephemeral-nodes.md`, `device-naming.md`, `peer-relays.md`.

#### Overlay address leases (`docs/overlay-communication.md` §1)

- **The release order is load-bearing:** read peers while live → CAS-tombstone → pool the host → fan `netmap_delta{removes}`.
  - Winning the CAS is the release token, so two concurrent removals can't pool one host twice. This order only ever leaks a host.
- ⚠️ **Pooling before the tombstone** would hand the address out while the old row still held it, and the unique index would lock that joiner out permanently.
- ⚠️ Rows are tombstoned, not deleted, and lookups are live-scoped ⇒ **removal is final**: a re-enrolled machine gets a fresh lease, never the revived tombstone.
  - Its agent row comes back as a new device (#3627). Before the row is live, `agent_revived` releases a lease the removal left, through `release_overlay_node` (the same order), and takes the device out of the tunnel policies. Evict = "force a new lease", not a ban.
- ⚠️ Client-side teardown is keyed by pubkey, never by IP.

#### Overlay exit nodes (`docs/overlay-exit-nodes.md`, default-OFF)

- **An admin approval writes `is_exit_node` and adds `/0` to `approved_routes`.** The route list is the data-plane signal, not the flag alone.
- **Core invariant = never self-wedge**: pin `/32`/`/128` carrier + control exemptions first, then install the split-default, else WITHHOLD.
- ⚠️ An exit reroutes the host's own inbound-reply traffic, so it breaks un-exempted SSH. Never run the exit field-test on a prod cluster node.

#### Multi-org (`docs/multi-org.md`)

- **ONE multi-tenant daemon**, never N side-by-side installs.
- **The config's scalar identity stays the PRIMARY enrollment** (rollback-safe). Secondaries live in `[[orgs]]` with their own freshly-minted WG key, never a copy (cross-org pubkey correlation).
- **`rc:agent.update` is honoured only from the primary.**
- ⚠️ **Every legacy tenant shares `100.64.0.0/10`**: tenant A's and tenant B's `100.64.0.7` are the same address.
  - Carved blocks are disjoint by construction (uniquely-indexed `slot`, buddy-aligned starts; the index arbitrates concurrent claims, no lock).
  - Freed blocks are quarantined, never re-issued: a device that missed the migration still believes it holds an address there.
- ⚠️ **Joining a secondary org does not start its WS loop**: the daemon must be restarted. Signature: `last_seen_at == created_at` forever.
- ⚠️ **One daemon per machine is enforced at `run`'s gate** (`start_gate`, #4280, `docs/multi-org.md` §2).
  - The machine's guard is taken before the start's purge of the overlay's routes, the LocalAPI pipe and the first connect.
  - A run that finds it held leaves with 8 (0 on macOS), having marked, saved and counted nothing.
  - New host-global work at start goes AFTER the gate, never ahead of it.

#### Peer relays (FR-19)

- **A tenant-owned `roomlerd` forwards ciphertext between two nodes of the same tenant over UDP 3478**, the one port the symmetric-NAT corp population was measured to reach (41641 and the coturn band are dead for it).
- Four default-deny gates, each owned by a different party; every decision audited in `peer_relay_audit`.
- ⚠️ **It is a third `RelayKind` behind the existing `RelayConn` seam, not a new tier**: `is_direct()` reads any new tier variant as DIRECT, silently.
- ⚠️ **Serving and use are primary-org only**: a UDP listener is host-global, and a secondary org's admin must not mint onto the device owner's listener.
- ⚠️ **`static_endpoints` are public `ip:port` literals only**, checked at the route and at mint time: a server-pushed probe target is a port scanner run by every device in the tenant as SYSTEM/root.
- ⚠️ **Org relay engages on a ladder climb, not the mode flip**: a pair on a healthy DERP floor won't re-request until it churns.

#### Roomler SSH (`docs/roomler-ssh.md`)

- **SSH into any node by overlay address with no `sshd`, no bound port, no firewall rule**: `SplitTun` intercepts packets below the OS.
  - Not an elegance choice: binding `overlay:22` fails EADDRINUSE wherever sshd covers `0.0.0.0:22`, and a corp-managed laptop cannot have sshd at all. Interception also leaves nothing for an EDR agent to terminate.
- **Four default-deny gates; `ssh_enabled` alone grants nothing.** A session needs a server grant (`roomler ssh`) or a key in `ssh_authorized_keys`, the break-glass route, empty by default (#4325).
- ⚠️ **`-R` is deliberately not implemented**: it would make the device bind a listening socket, the one thing this design exists to avoid.
- ⚠️ **`direct-tcpip` reads `forward_acl` default-DENY, the opposite sense to the tunnel path that shares the struct.** A tunnel flow was already authorized by the server, but an SSH channel has no server in the path at all, so empty must mean nowhere or every session is a silent open pivot.
- ⚠️ **A key-list session with an unset `ssh_account_mode` authenticates and then runs nothing**, rather than quietly taking SYSTEM/root. An unparseable mode is a refusal, never a fallback.
- ⚠️ **On Windows a session's command runs in a kill-on-close job, and a Fleet RPC command never does** (`ExecRequest::session_owned`, #3303).
  - A lost session ends what it started, with no code running, because the kernel closes the handle as the daemon goes.
  - A Fleet RPC command may stop that daemon (`roomler exec … self-update`) and has to outlive it, so a job there would kill its own updater.
  - A one-shot that ends by itself has its job let go, or `ssh node 'Start-Process msiexec …'` would kill the installer's client a moment after it started, and a client gone that early rolls the install back (1603).
  - Neither is a simplification to make: `docs/roomler-ssh.md` § What outlives a session.
- ⚠️ **An interactive pump can't hear its client go**: a shell at a prompt writes nothing that could fail.
  - So `channel_close` and `Handler::drop` fire an abort for a shell as they do for a command, and on it the pump returns without `wait`, which drops the pty. Awaiting `wait` there keeps the shell alive for as long as the daemon lives (#3303).
- ⚠️ **Session CONTENT is never recorded**: recording a terminal means shipping whatever the operator typed (passwords into `sudo`, `mysql -p`) off the host, which is the exact property this pillar exists to provide.
- ⚠️ **`ssh_audit` is the server's own decision (authoritative); `ssh_activity` is a claim by a host that may be compromised.** Two collections on purpose; join on `grant_id`.
  - **An empty activity result is not evidence of inactivity**: the device-owned `ssh_activity_log` defaults to off.

#### The socket budget (`docs/real-time.md`, "The sockets an identity holds on a pod"; FR-162)

- **A pod counts every socket by identity.** At `act` it ends a device's oldest control socket that has said no hello, once the device holds more of them than its number.
- **The newest is never refused and never the one ended.**
- **The key is the identity, never the address**: a whole office reconnects from one address after a roll.
- ⚠️ **A device's socket turns to working when its hello is READ**, in the one step `Permit::working()` takes under the table's lock, before anything registers. After the registration, a socket the budget had ended could first replace the device's live connection in the Hub.
- ⚠️ **The budget's end is heard at every wait between a device's refusal check and its hello**: the upgrade's database write (`unless_budget_ended`) and the hello wait.
  - A new wait there that does not hear it holds an ended socket open for the whole wait, and a slow database is when a daemon gives an attempt up and dials again.
  - The write itself is never dropped half done: it goes on to its answer on its own task.
  - Only the hello wait ENDS a socket on the budget's word (`hello_under_budget`). It reads a hello that has already arrived first, so a socket ended with its hello read is counted.
  - The row's read that decides a refusal comes first and does NOT hear the budget's end: the typed goodbye is what stops a refused device's dialing.
- ⚠️ **A socket the budget ended is DROPPED, and NOTHING is written to it**: no close frame, and no typed `rc:goodbye`.
  - A daemon reads a close frame as a CLEAN end: its backoff goes back to 1 s and it dials again with no wait, so a device whose sockets a pod keeps ending would dial that pod without a pause.
  - A dropped connection is a failed attempt to a daemon of every version, and its reconnect ladder paces the next dial (a wait of 1 s or more, doubling to 60 s).
  - A goodbye is wrong for a second reason: every one a daemon knows ends its sessions' peers, two of the three make it exit, and one of a new kind is a frame an older daemon cannot decode.
- ⚠️ **`ended_then_worked` is a sign, not a measure**: it holds attempts given up after their hello was sent, and it does not hold a hello still on its way. The gate for turning a number on is `would_end_then_worked` at `shadow`, which counts a marked socket whose hello is read at any later time.

#### Fleet RPC (`docs/fleet-rpc.md`)

- **`roomler exec` runs over the agent's existing control WS, deliberately not the overlay**: the diagnostics this exists for are most needed when the mesh is broken.
- Four independent default-deny gates. The last (`exec_enabled` on the device) is the only refusal that survives a compromised server.
- ⚠️ **Who runs a command**: root under systemd. On Windows, SYSTEM in session 0 through the device's service once an administrator anchored it (FR-94: `roomlerd anchor create`, elevated); otherwise the process that holds the agent socket, the console-session worker, which is the signed-in user on an attended install and SYSTEM in SystemContext mode.
- ⚠️⚠️ **On the SYSTEM path the service takes nothing but a request id from the worker** (the user's process): the command is claimed from the server with the anchor's own credential, and the result goes back to the server, never to a local pipe. Nothing the signed-in user can write may decide what SYSTEM runs; `docs/fleet-rpc.md` § Privilege.
- ⚠️ **A caller awaits this frame, so unlike `Goodbye`/`UpdateNow` it must gate on `AgentCaps.rpc` containing `exec`** (412 otherwise): pushing to a pre-feature agent would hang the caller until its deadline.
- ⚠️ **`roomler exec` re-splits argv**: Windows targets need ONE quoted argument, and `;` never `&&`.
  - On a host that restarts its own service it answers "no answer from the device within 45s": the command ran. 45s = the timeout (30 s by default) + 15 s of grace (`RESULT_GRACE`); 80s where the device's exec consent mode is not `auto`, which adds `CONSENT_GRACE`'s 35 s (`crates/modules/fleet/src/agent_exec.rs`).

#### Remote configuration (`docs/remote-config.md`)

- **Design constraint: make the device remotely configurable without making it server-configurable.** Resolution: a device-owned `remote_config_enabled`, default OFF, structurally absent from `DesiredConfig` (a test asserts it never appears in a serialised request).
- **A device converges on connect**, so an offline device takes the same code path as an online one. A save also nudges a connected device with the same frame, best effort (FR-132 P1b).
- ⚠️ **The device has no revision check**: `apply` writes whatever frame arrived last, in every released agent.
  - So every `rc:agent.config` goes through `Hub::push_desired_config`, which never sends a connection a revision at or below one it already carried. Never `try_send` this frame directly: a stale connect-path read would put the device back on a config the operator replaced.
- ⚠️ **The device REPORTS BACK.** Without it, *applied / applied-pending-restart / refused-not-opted-in / refused-secondary-org / never-arrived* are ONE state on screen, and each has a different fix. **Compare revisions, not just outcomes.**
- ⚠️ **Local edits are live too** (`adopt_local`): making a server push live while the owner's own edit waited for a restart inverts the very property gate 4 exists for.
- ⚠️ **Remote configuration never restarts a daemon**: exiting an orphan `roomlerd run` host takes it permanently offline. The one restart path is LOCAL (LocalAPI `RestartDaemon`: "Apply now", `roomler restart`, FR-84 D3), and it refuses unless it can PROVE a supervisor (`agents/roomlerd/src/supervision.rs`).

#### Linux root daemons resolve `/etc/roomler/config.toml` (rc.435, `docs/installation.md`)

- ⚠️ **`systemctl is-active` reads inactive while such a host is perfectly healthy** (the live daemon is an unmanaged orphan). Check `pgrep -x roomlerd` and `roomler peers`, and never "restart to fix" on that basis.

#### Declared tunnel routes

`roomlerd` supervises forwards/SOCKS5 listeners declared as `[[tunnel_routes]]` in its config, reconciled into hub flows on every start (`docs/tunnel-install.md` §6).

#### WebRTC peers

⚠️ **A WebRTC peer MUST be `close()`d: dropping it frees NOTHING.** Its UDP sockets are owned by tasks the ICE agent spawned, not by the struct, so an `Arc` drop leaves every one of them live.

- This once consumed the entire ephemeral port range and took host DNS down while `ping 1.1.1.1` stayed at 3 ms. That signature (names unresolvable, IPs fine) is socket exhaustion, not a DNS-server problem.
- Full note and diagnostic one-liner: `docs/tunnels.md`.

#### Overlay ACL (the open Known Issue in `docs/known-issues.md`, with its invariant)

- **[LOW]** [2026-08-03] Overlay ACL is feature-complete but not field-proven under `enforce`.
  - ⚠️ **`ingress_rules` is `Option`; never collapse `None` and `Some([])`.** `None` = no ACL compiled (fall back to the coarse scope). `Some([])` = deny.
  - Rules ship ONLY under `enforce`, so `warn` can never cause a node to drop. Flip a tenant to `warn` first and read `rx_denied` before cutting over.

#### Tunnel CLI `self-update`

- **Requires the artifact's `.asc` against the pinned key on every OS** (`pgp_verify`, in `crates/tunnel-core`; FR-97 P6b, shipped in `tunnel-v0.4.149`).
- ⚠️ **It shares the PGP check, NOT `code_signature.rs`**: WinTrust stays in `roomlerd` (tunnel-core is on `windows-sys` 0.61, the agent on 0.59), and no OS needed it, because Windows takes the same `.asc` check.

#### The Windows machine folder, by handle (FR-145)

- **SYSTEM, or an elevated process, acts below the machine's `%ProgramData%\roomler` only through `machine_tree::HeldPath`:**
  - each folder opened below the handle above it, never through a link, its final path checked;
  - what it makes sealed when made;
  - a write is a fresh file renamed in by handle;
  - a removal deletes what the same walk opened.
- ⚠️ Never check a path, then act on it.
- ⚠️ **`machine_folder_gate` (a test in `crates/agent-core`) fails on a new write by path in the machine folder.** One that must stay by path gets a `BY_PATH` row naming its file, its function, its writes and its reason, never a folder or a module (FR-145 D8).
- The walk, the seals, the leaf policy and the gate: `docs/security-baseline.md`.

#### Request bounds

⚠️ **Every request the daemon's crate and the tunnel CLI send has a bound, and the one builder sets it (#4865, #4869).**

- `roomler_node_core::http::builder` takes a `Bound` (the whole request, and its connect phase). It is the only place `crates/agent-core` or `agents/roomler-cli` builds a reqwest client or sets a timeout: `request_gate.rs` parses both trees and fails on either anywhere else.
- A new request states its own bound in a `const` beside it; there is no unbounded `Bound`.
- The enrollment's client had none: on a network that accepted the connection and never answered, `roomlerd enroll`, a re-enroll, a pushed join and the companion's enroll waited forever; so did `roomler enroll`, `roomler self-update` and the mesh's roster fetch, which the mesh's start waited for (it now runs beside the accept loop).
- A caller passes a failed enrollment through `enrollment::explained` with where it was asked (`Asked`), and `roomler enroll` through its own `late_enrollment`.
  - One that ran out after its request was sent (`!reqwest::Error::is_connect()`) may have spent its single-use token, and its words say so; one that ran out connecting sent nothing (`docs/installation.md`, #4865; `docs/tunnels.md`, #4869).
