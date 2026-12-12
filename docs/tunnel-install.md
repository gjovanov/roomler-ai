# Roomler tunnels — install, setup, and test (corporate environment)

A Roomler tunnel connection has three sides:

| Side | What it does | Where it runs |
|---|---|---|
| **Tunnel-client** (`roomler`) | Listens on a local TCP port on the operator's machine. Each incoming connection rides a **QUIC** stream to the agent by default (transparently falling back to a WebRTC data channel if QUIC setup fails). | Operator's laptop (Win11 / Linux / macOS) |
| **Agent** (`roomlerd`) | Receives the forward request, dials the destination from inside the corp network, and pumps bytes back. | A host inside the corp network with route to the destination |
| **Server** (`roomler.ai`) | Issues JWTs, enforces the tenant ACL policy, relays SDP / ICE between the two peers (it never sees the payload). | Roomler-managed |

This guide walks through the Win11-on-both-sides flavour. Linux and macOS commands are inline where they diverge.

> **Enrolling one machine into several organisations** (a contractor's laptop, a
> shared jump host): a second `enroll` against a different tenant now APPENDS an
> org instead of rebinding the daemon. See [`multi-org.md`](./multi-org.md) §3
> for the `[[orgs]]` config and the `roomler org ls|rm|enable|disable|set-primary`
> verbs — and §4.4 for the one thing that is still primary-only: the overlay
> mesh.

---

## Transport: QUIC by default, WebRTC fallback

Since `roomler` / `roomlerd` **0.3.0-rc.118**, the data plane defaults to **QUIC** (`quic-v1`, via [quinn](https://github.com/quinn-rs/quinn)) and falls back to the original **WebRTC data channel** (`webrtc-dc-v1`) only if QUIC can't be set up. Tuned QUIC is faster than WebRTC on a relayed path and reaches the same hard networks. Choose explicitly with `--transport`:

| `--transport` | Behaviour |
|---|---|
| `auto` *(default)* | Try QUIC; transparently re-open over WebRTC if QUIC setup fails. |
| `quic` | Force QUIC; error out if it can't be established (no fallback). |
| `webrtc` | Force the proven WebRTC data-channel path. |

**Reaching hard networks** — QUIC has no ICE, so it walks its own connectivity tiers in priority order, reusing the same coturn cluster as WebRTC:

1. **Direct** — dial the agent's host / server-reflexive candidates (best latency, no relay).
2. **QUIC-over-TURN (UDP relay, "Tier 2")** — when direct fails but UDP egress to coturn works.
3. **QUIC-over-TURNS/TCP (TLS relay, "Tier 3")** — when UDP is fully blocked (corporate firewall). Same reach as WebRTC.

The forward logs which path it took (`tunnel established transport=quic-v1 path=relay|direct …`); the relay allocation logs the UDP-vs-TLS sub-tier.

**Mixed fleets** — the server negotiates `quic-v1` only when the target **agent's version supports it** (≥ rc.104); against an older agent it transparently uses `webrtc-dc-v1`, so `--transport auto` is always safe.

---

## 0. Prerequisites

- A Roomler tenant with an admin account
- Two Win11 machines:
  - **`AGENT-CORP`** — joined to the corp network, with TCP reachability to your DB / service
  - **`OPERATOR-LAPTOP`** — the operator's machine, where local clients (psql, ssh, RDP, …) will connect to `127.0.0.1`
- Outbound HTTPS to `roomler.ai` from both machines (port 443)
- Outbound UDP/3478, UDP/443 (or TCP/443 TURNS fallback) to the Roomler coturn cluster from both machines

The same machine can play both roles for smoke-testing — see §8.

---

## 1. Install the agent on `AGENT-CORP`

The agent is the existing `roomlerd` MSI. Download from your Roomler server (proxied through `roomler.ai` so corp AV trusts it — no `github.com` fetch in the user's network path):

**Win11 (PowerShell as Administrator only if you choose perMachine):**

```powershell
# perUser flavour — installs to %LOCALAPPDATA%, no UAC prompt
Invoke-WebRequest `
  "https://roomler.ai/api/agent/installer/peruser?version=latest" `
  -OutFile "$env:USERPROFILE\Downloads\roomlerd.msi"
msiexec /i "$env:USERPROFILE\Downloads\roomlerd.msi"
```

For unattended / fleet installs (boot-time, runs as `LocalSystem`):

```powershell
Invoke-WebRequest `
  "https://roomler.ai/api/agent/installer/permachine?version=latest" `
  -OutFile "$env:USERPROFILE\Downloads\roomlerd-permachine.msi"
# Run elevated:
msiexec /i "$env:USERPROFILE\Downloads\roomlerd-permachine.msi"
```

**Linux (.deb):**

```bash
curl -fsSL -o /tmp/roomlerd.deb \
  "https://roomler.ai/api/agent/installer/peruser?version=latest&os=linux"
sudo dpkg -i /tmp/roomlerd.deb
```

**macOS (.pkg):**

```bash
curl -fsSL -o /tmp/roomlerd.pkg \
  "https://roomler.ai/api/agent/installer/peruser?version=latest&os=macos"
sudo installer -pkg /tmp/roomlerd.pkg -target /
```

---

## 2. Enroll the agent

In the Roomler web app:

1. **Devices → Enroll → Device (remote desktop + mesh)**.
2. A 10-minute, single-use enrollment token appears, with a command per platform (the recommended one installs and enrolls in one step).
3. To enroll an installed `roomlerd` by hand, run this on `AGENT-CORP` with that token:

```powershell
roomlerd enroll `
  --server https://roomler.ai `
  --token <jwt-from-admin-ui> `
  --name "AGENT-CORP"
```

4. Start the agent. Either foreground for testing:

```powershell
roomlerd run
```

…or register as an auto-start service for production:

```powershell
roomlerd service install               # perUser scheduled task
# or:
roomlerd service install --as-service  # SCM service, runs as LocalSystem (requires the perMachine MSI)
```

Verify on the **Devices** page that the row turned green (`status: online`).

---

## 3. Install the tunnel-client on `OPERATOR-LAPTOP`

**Win11:**

```powershell
Invoke-WebRequest `
  "https://roomler.ai/api/tunnel/installer/windows-x86_64?version=latest" `
  -OutFile "$env:USERPROFILE\Downloads\roomler-cli.zip"
Expand-Archive "$env:USERPROFILE\Downloads\roomler-cli.zip" `
  -DestinationPath "$env:LOCALAPPDATA\roomler-cli"
# The zip has no directory inside: roomler.exe lands in roomler-cli itself.
# Optional — add to PATH:
[Environment]::SetEnvironmentVariable(
  "Path",
  "$env:Path;$env:LOCALAPPDATA\roomler-cli",
  "User"
)
```

**Linux (.deb):**

```bash
curl -fsSL -o /tmp/roomler-cli.deb \
  "https://roomler.ai/api/tunnel/installer/linux-deb?version=latest"
sudo dpkg -i /tmp/roomler-cli.deb
# `roomler` is now on $PATH at /usr/bin/roomler
```

> **On an arm64 host** (FR-97 P7b) the same two downloads are
> `linux-deb-aarch64` and `linux-aarch64`. A release built before P7b has no
> aarch64 CLI, and the proxy answers 404 for it rather than hand over the
> x86_64 one. `install.sh --role tunnel` picks the arch by itself
> (`scripts/install.sh:1455-1459`), and the aarch64 wizard asks for
> `linux-aarch64`. The arm64 build is made on Ubuntu 22.04, so it needs glibc
> 2.35 or later, as the x86_64 agent does.

> ⚠️ **On x86_64 Debian 12 and Ubuntu 22.04, tunnel-v0.4.149 does not start**
> (#3217). It was built on Ubuntu 24.04, so its binary needs glibc
> 2.39: the `.deb` installs, and `roomler` stops with `version 'GLIBC_2.39' not
> found`. Its tarball is the same binary, so neither it nor
> `install.sh --role tunnel`'s fallback helps. The arm64 build is not affected.
> From tunnel-v0.4.192 the x86_64 build is made on Ubuntu 22.04, as the arm64 one
> is. It needs glibc 2.34, which its package declares, and it starts on both.

> ⚠️ **On those two, `tunnel-v0.3.0-rc.266` cannot install at all** (#2472). It
> depends on `libssl3t64`, the name Debian 13 and Ubuntu 24.04 use; these two
> call it `libssl3`. `dpkg -i` leaves the package unconfigured, and
> `apt-get -f install` removes it again. The CLI has declared both names since
> tunnel-v0.4.149 (`agents/roomler-cli/Cargo.toml`).

**Linux (plain tarball):**

```bash
curl -fsSL -o /tmp/roomler-cli.tar.gz \
  "https://roomler.ai/api/tunnel/installer/linux-x86_64?version=latest"
# RETIRED-NAME-ANCHOR(2): the tarball's directory, as release-tunnel.yml
# names it until FR-46 P1c step 2.
mkdir -p ~/.local/opt && tar -C ~/.local/opt -xzf /tmp/roomler-cli.tar.gz
ln -sf ~/.local/opt/roomler-tunnel-*-x86_64-unknown-linux-gnu/roomler ~/.local/bin/
```

**macOS (universal tarball):**

```bash
curl -fsSL -o /tmp/roomler-cli.tar.gz \
  "https://roomler.ai/api/tunnel/installer/macos?version=latest"
# RETIRED-NAME-ANCHOR(2): the tarball's directory, as release-tunnel.yml
# names it until FR-46 P1c step 2.
mkdir -p ~/.local/opt && tar -C ~/.local/opt -xzf /tmp/roomler-cli.tar.gz
ln -sf ~/.local/opt/roomler-tunnel-*-universal-apple-darwin/roomler ~/.local/bin/
```

Verify:

```powershell
roomler --version   # → roomler 0.4.16
```

---

## 4. Enroll the tunnel-client

In the web app:

1. **Devices → Enroll → Tunnel client (CLI-only)**.
2. A 10-minute, single-use enrollment token appears, with a command per platform.
3. Paste-and-run on `OPERATOR-LAPTOP`:

```powershell
roomler enroll `
  --server https://roomler.ai `
  --token <jwt-from-admin-ui> `
  --name "Operator laptop"
```

<!-- RETIRED-NAME-ANCHOR(5): the CLI resolves its config through
     ProjectDirs::from("ai", "roomler", "roomler-tunnel") on Windows and macOS,
     and through the same segment of its own config folder on Linux. That
     segment is frozen: it holds the ENROLLED credential on tunnel only hosts,
     and renaming it strands every one of them. agents/roomler-cli/src/config.rs -->
This writes the long-lived `TunnelClient` JWT to:

- Windows: `%LOCALAPPDATA%\roomler\roomler-tunnel\config\config.toml`, in the local app-data folder (FR-159). A client from before FR-159 kept it in `%APPDATA%\roomler\roomler-tunnel\config\config.toml`, and a newer one moves it from there ([below](#the-clients-own-id-fr-159))
- Linux: `~/.config/roomler-tunnel/config.toml`, beneath `$XDG_CONFIG_HOME` where that names an absolute folder; a root command's is root's own, beneath `/root`, whatever `HOME` it was given (#3866)
- macOS: `~/Library/Application Support/ai.roomler.roomler-tunnel/config.toml`

Verify on the **Devices** page, with the kind filter on **Tunnels**, that the row appears.

### The client's own id (FR-159)

Beside the config, `config.toml.instance-id` keeps the client's own id (for `--config <path>`, the same name with
`.instance-id` added, beside that file): 32 hex characters made at random at the client's first enrollment, and a hash
of facts the OS gives about the machine it was made on (the host name and the machine id on Linux, the hardware on
macOS, the computer name and the `MachineGuid` on Windows). The hash never leaves the machine. Every enrollment sends the id beside today's `machine_id`, so the server finds this
client's row again whatever name or host variable it enrolls with
([tunnels.md](tunnels.md#a-tunnel-clients-own-id-fr-159)).

- **One id per config.** Two config files on one machine are two clients, with two ids.
- **A file made on another machine** (a copied or restored folder, a clone) is replaced by a new id at the next
  enrollment, and so is a missing file or one that holds no id. So is the file of a machine renamed on Linux or
  Windows, and that of a container created again unless a volume keeps the file and the host name is fixed (a set
  `--hostname`, a StatefulSet's stable pod name): the host name is one of the facts the id is bound to. If the config
  held another client's token, the enrollment then names that client: its row stays in the organization's list, so
  remove it there if no other machine uses it.
- **Off:** `ROOMLER_TUNNEL_INSTANCE_ID=0` reads and makes no id file, and the client enrolls as an older client does. An
  id file that is there but cannot be read, or that cannot be written, does the same, and the enrollment says why. The
  setup wizard takes the variable only when it is not elevated.
- **A fact the OS could not give this time** never changes the id: an id file whose other facts match is kept as it
  is, and otherwise the enrollment goes without an id this time, writes nothing, and says why.
- **An older server** ignores the id and keys the row by `machine_id`, as before. The enrollment says so, and the client
  keeps its id: its next enrollment against a newer server claims the row.

On Windows both files live in the local app-data folder: an id bound to the machine it was made on must not follow a
roaming profile to other machines, and the config moves with it so that the two files stay together.

- **The move.** The first command that uses the default config moves one it finds only in the old place, and leaves no
  copy there. If the move cannot be made (a locked file, no rights, a disk error), that run uses the config where it
  is, says why on one line, and the next start tries again. A link or a folder in the old place is never moved: the
  client uses it where it is and says so. A probe, such as the setup wizard's check for an existing install, moves
  nothing.
- **One folder under two names.** When the old and the new folder are one (a link, or the two app-data folders set to
  one), the config is used where it is, and nothing is moved or removed. When that cannot be told, nothing is moved or
  removed either: the client uses the new place if it holds a config, else the old one, and says why on one line.
- **Off:** `ROOMLER_TUNNEL_CONFIG_MOVE=0` turns the move off. Nothing is moved, copied or removed, and the client uses
  the config in the new place when there is one, else the old place. The setup wizard takes the variable only when it
  is not elevated.
- **A config in both places.** The new place wins, whichever file is newer. The old file is removed only when it holds
  the same token as the new one, as a copy of it. Otherwise both files stay as they are, and each start says on one
  line that the old one is not used: delete the old one to keep the new, or the new one to use the old instead.
- **A copy that could not be removed.** When the move copied the config but could not remove the old file, it says so,
  and keeps a mark of the copy beside the new config (`config.toml.old-copy`). Each start then removes the old file
  while it is unchanged, even after the token was renewed, and then the mark. If another client was enrolled in the old
  place meanwhile, the old file is not a copy any more: it is kept, said not to be used, and the mark goes.
- **A rollback.** A `roomler` from before FR-159, and a setup wizard from before it, know only the old place. After the
  move, the older `roomler` finds no config until it is enrolled again, and an older wizard's fresh enrollment lands
  in the old place, where a newer client then says it is not used, as above.
- **A roaming profile used on several machines.** The first machine whose client moves the config keeps it. Once the
  profile has synced, its other machines find no config, and each one enrolled there is a client of its own.
- **An uninstall** with `install.ps1 -Uninstall` keeps the client's `config` folder (the config and the id file), so a
  reinstall is the same client. Deleting that folder removes the enrollment from the machine; the client's row stays in
  the organization's list until it is removed there.

---

## 5. Create a tunnel ACL policy

Server-side ACL is **default-deny** — without a matching policy, every `TcpForwardRequest` is rejected with `acl_denied`. Define what each subject (user / role / specific tunnel-client) is allowed to reach via which agents.

**Network → ACL → Tunnel ACL → New policy.**

Tunnel policies are read and written by people with the **Manage devices** permission (`MANAGE_AGENTS`): the organization's owner and admins. Anyone else sees a note saying so instead of the editor, and the server refuses them on every tunnel-policy route, the list included ([security-baseline.md](security-baseline.md#a-tunnel-policy-is-a-grant-manage_agents-reads-included)). A policy is what lets a person reach a destination; nobody needs a permission of their own to use one.

For an "ops team reaches the prod Postgres" policy:

| Field | Value |
|---|---|
| Name | `ops-prod-postgres` |
| Subjects | `Role`, then your ops role from the picker; add a `User` row for someone outside the role. The pickers list the organization's members, roles, tunnel clients and devices by name |
| Targets | `Agent`, then the device that reaches the database (`AGENT-CORP` on **Devices**) from the picker |
| Allowlist | `Exact` `db.intranet.corp` ports `5432–5432`<br>(or `Wildcard` `*.intranet.corp` ports `5432–5432`<br>or `CIDR` `10.0.0.0/24` ports `1–65535`) |
| Max concurrent flows | leave blank, or `64` for tight JDBC-pool bounds |
| Max bytes / session | leave blank, or e.g. `10737418240` for 10 GiB cap |

A `Role` subject matches whoever holds that role in this organization when they open a forward. Give someone the role and their next forward is allowed; take it back, or remove them from the organization, and their next forward is refused with `acl_denied`, on a tunnel that is already open too. A forward from `roomler` matches the roles of its owner, the person whose enrollment token enrolled it; a device that opens forwards itself (§6's `forward --daemon` and declared routes) acts for its owner, so it matches the roles its owner holds. Details: [tunnels.md](tunnels.md#who-a-forward-is-matched-as-3635).

Click **Create policy**. The row appears in the table and goes live immediately — there's no policy cache in front of MongoDB; every `TcpForwardRequest` reads the live set. The table names every subject and target, and the pencil opens a policy with each picker on what it holds; an id the pickers do not list shows as its first six characters and `…`, and a save keeps it as it is.

For a tenant-wide catch-all (everyone → every agent → anywhere) **for testing only**:

| Field | Value |
|---|---|
| Subjects | `All users` |
| Targets | `All devices` |
| Allowlist | `Wildcard` `*` ports `1–65535` |

Do not ship that to production — it disables the policy gate.

---

## 6. Open a forward + test

In a regular (non-elevated) PowerShell on `OPERATOR-LAPTOP`:

```powershell
roomler forward `
  --agent <AGENT-CORP-hex from Devices> `
  --local 5432 `
  --remote db.intranet.corp:5432
```

Expected output:

```
INFO connecting websocket   ws_base=wss://roomler.ai/ws
INFO websocket connected
INFO rc:tunnel.opened   session_id=… transport=quic-v1 ice_servers=N quic=true
INFO QUIC: server provided TURN creds — establishing QUIC-over-TURN (relay)
INFO QUIC client: TURN relay allocated   relay_addr=…
INFO tunnel established   transport=quic-v1 path=relay remote=…
INFO listening for local TCP connections (quic-v1)   local=127.0.0.1:5432
```

(On a directly-reachable agent you'll see `path=direct` and no relay line. If the agent is older than rc.104 or QUIC setup fails, `--transport auto` falls back and you'll instead see `transport=webrtc-dc-v1`, `DC pool fully open (8 channels)`, and the WebRTC path.)

In a second shell, test with the real client:

```powershell
psql -h 127.0.0.1 -p 5432 -U <db-user> -d <db-name>
# Or any TCP service: curl http://127.0.0.1:8080/ , ssh -p 22 user@127.0.0.1 , etc.
```

The forward stays up until you press Ctrl-C. Each new `psql` connection opens a new flow to the agent — a fresh QUIC bidirectional stream (or, on the WebRTC fallback path, a `flow_id` over the existing DC pool) — with no per-connection ICE / relay setup.

### Declared routes (daemon-supervised — P6)

A foreground `forward` dies with its terminal, and even `forward --daemon`
(an ephemeral daemon flow) is gone when the device service restarts. A
**declared route** is persisted in the daemon's config
(`[[tunnel_routes]]`) and reconciled back into a live flow on every
daemon start — the set-and-forget form of the same forward:

```powershell
# Requires a local roomlerd (the device service) running on this host.
roomler route add --agent <AGENT-CORP-hex> --local 5432 --remote db.intranet.corp:5432
roomler route ls          # ID / KIND / NODE / LOCAL / REMOTE / TRANSPORT / STATE
roomler route disable pg  # keep it declared, stop the listener
roomler route enable pg   # also clears a terminal `failed` state
roomler route rm pg       # remove entirely
```

Omit `--remote` for a supervised SOCKS5 listener toward the node. The
`STATE` column tells the truth about the local port — `active` is a
**bound, serving listener** and nothing less (#1685):

| `route ls` shows | Meaning | Listener on `127.0.0.1:<local>` |
|---|---|---|
| `pending` | declared; the reconciler has not created its flow yet | no |
| `connecting (fl-N)` | the flow exists; its first tunnel session toward the node is being opened | no |
| `active (fl-N)` | the tunnel session is up and the listener is bound | **yes** |
| `retrying (fl-N, attempt K, next in Ss): <error>` | the session failed K times in a row — the node is offline, the daemon's control connection is down, or the transport setup failed; `<error>` is the last attempt's | no |
| `backoff Ss: <error>` | the flow itself could not be created — its local port is taken (`route still cannot bind its local port` in the log names the holder: another process, or one of this daemon's own flows with what it is to the routes, [#1035](tunnels.md#one-writer-owns-the-route-to-flow-map-1035)) | no |
| `FAILED: <reason>` | a refusal that cannot heal by retrying ([#4639](tunnels.md#a-refusal-that-cannot-heal-ends-the-client-4639)). A device in another org (`cross_tenant`) is terminal: fix the cause and `route enable`. A refusal of this device's own row (`origin_revoked`: [deleted or quarantined](tunnels.md#a-devices-own-open-is-answered-from-its-own-row-4639)) opens the route once more at the next control connection the server accepts. A connection of a row that is still refused is answered `rc:goodbye`: the daemon exits 7 on it, or, for a secondary org, ends that org's connection | no |
| `disabled` | declared, not supervised | no |

⚠️ Before #1685 `active` meant "a hub flow exists for this route", so a
route to a switched-off machine read `active (fl-N)` with **no** listener
and every connect refused, indistinguishable from a healthy one; its
daemon log looped `tunnel session failed; retrying flow=fl-N`. A
`roomler` or companion older than the fix reading a newer daemon shows such
a route as `pending` / `backoff Ss: <error>` — true, less specific — because
the wire keeps its state words and only adds fields. The desktop app's
**Routes** page shows and manages the same list, appending `· device
offline` when the Devices data already knows why.

Notes:
- The daemon writes the routes into its own `config.toml`; on
  perMachine/SYSTEM installs that file lives under `%PROGRAMDATA%`, and
  any *interactive* user of the host can manage routes through the
  LocalAPI (same trust boundary as the existing ephemeral
  `forward --daemon` / consent verbs — the logged-in user of an enrolled
  host is its operator).
- On Linux fleet hosts where `roomlerd` runs as a root systemd unit, the
  LocalAPI socket is root-owned — prefix the CLI with `sudo`
  (`sudo roomler route ls`).
- Routes do not survive a crash-loop auto-rollback to a pre-P6 daemon
  build (the older binary rewrites the config without the field).

---

## 6b. SOCKS5 — one proxy instead of N forwards

A forward maps one destination; a SOCKS5 proxy maps *everything the agent can
reach* (still policy-gated per destination, TCP **and** UDP):

```powershell
# Exit through one agent:
roomler socks5 --agent <AGENT-CORP-hex> --local 127.0.0.1:1080

# Mesh mode — omit --agent: one proxy for the whole tenant.
# Address an agent by NAME (or 24-hex id) as the SOCKS hostname,
# and LAN IPs route to whichever agent advertises that subnet:
roomler socks5 --local 127.0.0.1:1080
curl --socks5-hostname 127.0.0.1:1080 http://agent-corp:8080/
```

Point a browser, `curl --socks5-hostname`, or any SOCKS-capable app at it. Every
flow shows up in the same audit trail as forwards. Concepts (UDP ASSOCIATE,
longest-prefix LAN routing, transports): [tunnels.md](tunnels.md).

<!-- RETIRED-NAME-ANCHOR(4): this note EXISTS to explain the retired name, so
     the name has to appear in it. FR-21 D6. -->
> Naming note: the standalone binary is `roomler` (a `roomler-tunnel` alias is
> still shipped); on daemon hosts `roomler` is a shim into `roomlerd cli` —
> same commands either way.

---

## 7. Audit + diagnostics

Every decision is recorded in the `tunnel_audit` collection (kept 90 days): each `PeerOpen` / `TcpAccept` / `TcpReject` / `TcpDialFailed` / `TcpClosed`, with timestamps, bytes in/out, the destination and the reject reason. The web app has no page that lists them yet.

**Per-flow debug logs on the tunnel-client:**

```powershell
# RETIRED-NAME-ANCHOR: names the tracing target of pre-FR-21 builds. Renaming
# a lib renames its target, so an operator on an older CLI needs the old one.
$env:RUST_LOG = "roomler_cli=debug,tunnel_core=info"   # pre-FR-21 builds: roomler_tunnel=debug
roomler forward --agent … --local 5432 --remote db.intranet:5432
```

**Per-flow debug logs on the agent**: tail the existing log file:

- Windows: `%LOCALAPPDATA%\roomler\roomler\data\logs\roomlerd.log.<date>`
- Linux: `~/.local/share/roomler/logs/roomlerd.log.<date>` (root daemon: `/root/.local/share/roomler/logs/`; `journalctl -u roomler` works too)
- The agent's and the CLI's console lines are coloured only on a terminal (#3938), so the journal and a captured `roomler` call hold plain text ([installation.md](installation.md#console-lines-colour-only-on-a-terminal-3938)).

| Symptom | Likely cause | Fix |
|---|---|---|
| `forward request timed out` after 10 s | agent offline, or no matching ACL policy | Check **Devices** shows the device online; check **Network → ACL** has a matching policy |
| `acl_denied` from the server | policy gate rejected the (subject × target × destination) tuple | Edit the policy to include the destination, or add subject/target |
| `dial_failed` from the agent | destination unreachable from inside corp | Check from the agent host directly: `Test-NetConnection db.intranet -Port 5432` |
| `cross_tenant` | tunnel-client and agent belong to different tenants | Re-enroll one of them in the correct tenant |
| Never connects (no `tunnel established` / `DC pool fully open` line) | UDP blocked end-to-end **and** the TURNS/TCP (`:443`) relay also failing | Ensure outbound TCP/443 to the coturn cluster from both hosts; check `RUST_LOG=tunnel_core=debug,webrtc_ice=debug` |

---

## 8. Same-Win11-box smoke test (no corp network)

If you want to validate the wire end-to-end before involving the corp network:

```powershell
# Shell 1 — start a TCP listener on the local machine
python -m http.server 9999
# Shell 2 — agent (already installed + enrolled per §2)
roomlerd run
# Shell 3 — tunnel-client (already installed + enrolled per §4)
roomler forward --agent <same-machine agent hex> --local 8000 --remote 127.0.0.1:9999
# Shell 4 — test
curl.exe http://127.0.0.1:8000/
```

The HTTP listing from python's server should appear via the tunnel. Bytes flow: curl → 127.0.0.1:8000 (tunnel-client) → wss://roomler.ai (signalling only) → WebRTC DC → agent dial → 127.0.0.1:9999 (python).

---

## 9. Tear down / revoke

**Stop the forward**: Ctrl-C on `roomler forward`. The agent's side closes automatically; audit row recorded.

**Revoke a tunnel-client** (laptop lost, etc.): **Devices** (kind filter **Tunnels**) **→ the client's ⋮ menu → Delete tunnel client** (Manage devices permission). Its live connection is told `rc:tunnel.revoked` by the 60 s revocation sweep and closes, and its overlay node is released. A person removed from the org, or leaving it, loses the tunnel clients they own there the same way, with no one deleting them ([tunnels.md](tunnels.md#what-ends-a-tunnel-client)). Enrolling the same `machine_id` again brings it back only with a token minted by someone with the Manage devices permission, and as theirs ([tunnels.md](tunnels.md#cli)).

**Revoke an agent**: **Devices → the device's ⋮ menu → Delete device**. A connected device is told on its socket at once, and stops.

**Soft-delete a policy**: **Network → ACL → Tunnel ACL → delete on the row** (Manage devices permission). Live tunnel sessions keep working until they close naturally; new `TcpForwardRequest`s that relied on that policy alone start being rejected with `acl_denied` from the next request onward.

---

## 10. Keeping the CLI current

**Tunnel-only hosts** (installed just the `roomler` CLI — the tunnel-client role,
no daemon MSI) self-update in place:

```
roomler self-update            # download + verify + swap the running exe
roomler self-update --check    # report the latest version without installing
```

It polls `roomler.ai/api/tunnel/latest-release` and downloads the matching build
through the same corp-AV-friendly proxy. Before it swaps anything it checks two
things (FR-97 P6b):

- **The signature.** The artifact's detached `.asc` must verify against the
  release key **pinned in the binary** (tunnel-core's `pgp_verify`, the same check
  the agent's updater makes), on every OS. The manifest's SHA-256 is checked too,
  but it comes from the same server as the download, so it proves the transport,
  not the origin.
- **The version.** A Linux or macOS archive must name, inside its signed bytes,
  the version it was offered as: the tarball's top-level dir, the `.deb`'s control
  `Version`. So an older signed release cannot be passed off as the newest.

Then it installs by host:

| Host | Installs |
|---|---|
| Windows | the zip's `roomler.exe` replaces the running exe |
| macOS, and Linux where no package owns the binary | the tarball's `roomler`, written beside the running binary and renamed over it, so the swap is atomic |
| Linux where the binary came from the `.deb` (`install.sh --role tunnel` on Debian and Ubuntu) | `dpkg --force-confold -i` of the verified `.deb`, so dpkg's record names the version on disk |

dpkg asks nothing during that install, not even in your terminal: a configuration file you
edited stays as it is, with the package's version beside it as `<file>.dpkg-dist`
(`dpkg_install_args`, `agents/roomler-cli/src/update.rs:740`, #3932). The CLI's package ships
no such file today. The option is there because every package install of ours takes it
([linux-self-update.md](linux-self-update.md#every-package-install-keeps-an-edited-configuration-file-and-asks-nothing-3932)).

A binary in a root-owned directory needs root to replace, and `dpkg -i` always
does: run `sudo roomler self-update`. Under `sudo` it reads the server from your
own config, not root's (which has no enrollment), unless `--config` names one. The
Linux and macOS install works from tunnel-v0.4.149, the first tunnel release after
P6b (field-verified on it: a tarball, a `.deb` and a Mac); an older CLI there, such as
rc.266, points at the manual download.
This is the single updater for tunnel-only hosts.

**Daemon hosts** (installed a "be-accessed" role — the agent MSI) do NOT need
this: since the node-stack unification the daemon MSI *carries* `roomler.exe`, so
the daemon's own auto-update refreshes the CLI alongside `roomlerd` on every MSI
upgrade. `roomler self-update` there is refused, and names `roomlerd self-update`
instead: that `roomler` is a shim over the daemon, and the MSI is the source of
truth.
