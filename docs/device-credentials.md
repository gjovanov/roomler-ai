# Device credentials — enrollment, renewal, removal

Every enrolled device and every `roomler` tunnel client holds a long-lived credential the server issued. This page is what each one is, how it stays alive without hands on the machine (FR-103), and how it ends.

> **The short version.** A device's agent token lives a year. The device renews it itself, 180 days early. A device that was off across its expiry renews within a 90-day grace when it comes back. Removing a device ends every token it was ever given, even if the same machine enrolls again and revives the row, and the revived row starts from a new device's settings (#3627). A device connected at its removal is told at once and stops (#2267), and the server ends its control socket within 5 s (#4670). A one-row conversion on a Mac gives each enrollment it moves a token of the row's next generation, and the earlier generation stops working ([§5](#5-a-one-row-conversion-gives-each-moved-enrollment-new-credentials-fr-155)).

## 1. The credentials

| Credential | Issued by | Lives | Renewed by | Ends when | Where it is kept |
|---|---|---|---|---|---|
| **Enrollment token** | an admin (`POST /api/tenant/{tid}/agent/enroll-token`) | 10 min, **single use** | — | used, or 10 min pass; refused, unspent, while its admin may not enroll devices in the org | pasted once; never stored |
| **Ephemeral enrollment key** (FR-51) | an admin (`POST /api/tenant/{tid}/agent/enroll-key`) | 30 days by default, at most 90; 100 uses by default, at most 10 000 | — | revoked, expired or used up, or its admin leaves the org; refused while they may not enroll devices there | a CI secret store; shown once, never stored by the server ([`ephemeral-nodes.md`](ephemeral-nodes.md#ephemeral-enrollment-keys)) |
| **Tunnel enrollment token** | a member (`POST /api/tenant/{tid}/tunnel-client/enroll-token`) | 10 min, **single use** (#3328) | — | used, or 10 min pass; refused, unspent, once its member has left the org | pasted once into `roomler enroll`; never stored |
| **Agent token** (`aud = agent`) | `POST /api/agent/enroll` | 365 days (`rc.agent_token_ttl_secs`) | **the device** (`POST /api/agent/self/renew`) | the device is removed (generation), a one-row conversion's re-key rotates it (generation, [§5](#5-a-one-row-conversion-gives-each-moved-enrollment-new-credentials-fr-155)), or it lapses past the grace | the daemon's `config.toml` (`agent_token`, or `[[orgs]].agent_token`) |
| **Tunnel-client token** (`aud = tunnel-client`) | `POST /api/tunnel-client/enroll` | 365 days | **the `roomler` CLI** (`POST /api/tunnel-client/renew`) | the client is removed (generation), or it lapses past the grace | the CLI's `config.toml`, `0600` |
| **Service credential** (`AgentService`, FR-94) | `POST /api/agent/anchor`, elevated | 365 days | the SYSTEM service (`POST /api/agent/service/renew`) | the device is un-anchored, re-anchored or removed | the registry key `HKLM\SOFTWARE\Roomler\ExecService`, value `Anchor`: SYSTEM + Administrators only, nobody else may read it (#3737, [`fleet-rpc.md`](fleet-rpc.md#where-the-anchor-lives-3737)) |

FR-104 adds one variation on the first row: an enrollment token minted with `anchor: true` may also anchor the device it enrolled, once ([`fleet-rpc.md`](fleet-rpc.md) § Anchoring).

Both enrollment tokens are spent on the `used_tokens` ledger by the route that redeems them, and the mints that turn one into the long-lived credential take only the spent token ([`security-baseline.md`](security-baseline.md#an-enrollment-token-is-spent-once-through-one-owner-3328), #3328). An enrollment token and an ephemeral key act for the admin who minted them: once that person has left the org or no longer manages its devices, `POST /api/agent/enroll` refuses either one, and `POST /api/agent/anchor` a token, with 403 before anything is spent, and a removal revokes the person's live keys ([`security-baseline.md`](security-baseline.md#an-enrollment-credential-ends-with-its-issuers-right-to-enroll-devices)). A tunnel enrollment token acts for the member who minted it: it enrolls nothing once that member has left the org, and it re-enrolls a known machine id only for that client's owner while the client is live, or for a holder of `MANAGE_AGENTS`.

## 2. The lifecycle of an agent token

```mermaid
stateDiagram-v2
  [*] --> Live: enroll (gen = row.token_gen)
  Live --> Live: renewed when due (same gen; the old token stays valid)
  Live --> Expired: exp passes while the device is off
  Expired --> Live: renewed within 90 days (the grace)
  Expired --> Dead: more than 90 days past exp
  Live --> Dead: the device is removed (token_gen + 1)
  Live --> Dead: a one-row conversion's re-key rotates it (token_gen + 1, the next generation's token given in the same answer)
  Dead --> Live: re-enrollment mints at the new generation
```

**When it is "due"** (one rule, shared by the daemon and the CLI: `roomler_cli::credential::renew_at`):

| Token | Due at |
|---|---|
| a year-long token | **180 days before expiry**, i.e. at 185 days old |
| a short-lived token (a server minting with a short `rc.agent_token_ttl_secs`) | **half its lifetime**, whichever of the two comes first |
| with `ROOMLERD_TOKEN_RENEW_BEFORE_DAYS=N` | exactly *N* days before expiry: the field-test override, which can make a fresh token due at once |

## 3. Renewal

```mermaid
sequenceDiagram
  participant L as signalling loop (one per enrollment)
  participant R as renewal task
  participant S as server
  participant F as config.toml
  L->>S: connect (token from the slot)
  S-->>L: accepted
  L-->>R: "connected" (the first look waits for this)
  R->>R: due? (a local read of exp)
  R->>S: POST /api/agent/self/renew (bearer = the current token)
  S-->>R: { agent_token, expires_at }
  R->>F: compare-and-swap under the config lock (on a one-row Mac's root daemon, the one-row lock first)
  R->>L: the slot now holds the new token
  Note over L: the next connect, DERP dial, device-list request<br/>and log/crash upload carry it
```

- **Idempotent, no rotation.** The server mints a fresh token for the same device and generation; the old one stays valid until its own `exp`. A lost answer costs nothing, and a copy that missed the renewal keeps working.
- **One live slot per enrollment** (`TokenSlot`, `crates/agent-core/src/token_slot.rs:21`). Every consumer reads it at the moment of use rather than keeping a startup copy:
  - the control socket, per connect;
  - the DERP dialer, per dial: the overlay runtime outlives the connection that built it;
  - the device-list HTTP identity and the LocalAPI status row, per request;
  - for the primary, the log and crash uploaders.
- **When it looks** (`agents/roomlerd/src/token_renewal.rs`, `run`):
  - after every connect the server accepted, and on the schedule that look returns (at most 12 h, at least 1 min);
  - never before the first connect, so a device that cannot reach its server asks it nothing;
  - a random 0–60 s delay spreads a fleet that reconnected at once;
  - after a failure that may pass, it waits a full hour, and reconnects meanwhile do not trigger another try.
- **Saving** (`RemoteConfigServices::persist_agent_token`, `agents/roomlerd/src/remote_config.rs:843`). A compare-and-swap under the daemon's config lock, finding the enrollment by `(server_url, tenant_id)` wherever it now lives (scalar or `[[orgs]]`).
  - A file holding a *different* token was re-enrolled meanwhile, and that token wins.
  - A file naming another device for the enrollment is refused, with nothing written.
  - A save that fails still puts the renewed token in use: the file's token stays valid, so nothing is lost.
  - On a one-row Mac, root's daemon takes the one-row lock first (FR-155 P3b, `agents/roomlerd/src/token_renewal.rs:347-359`). While a conversion or a `--revert` holds it, the renewed token waits unsaved and the slot keeps the token in use; the save is tried again every 5 s, asking the server nothing, and once it lands the slot takes the renewed token, or the newer one a re-enrollment wrote meanwhile. After a refused token (below), the renewed token is used at once and saved the same way.
- **The tunnel CLI** has no daemon, so it renews when it is used: before `roomler forward` and `roomler socks5` dial. Its save is the same compare-and-swap, through an owner-only temp file renamed over the target.

### On a 401: recover before backing off

When the server refuses the token at the socket (`agents/roomlerd/src/signaling.rs:1751`), the loop tries two things before its back-off ladder:

1. **A newer token in the config file**, matched by server, tenant *and* device id. `roomlerd re-enroll` (or the companion's Re-enroll) wrote it while the daemon ran. Before FR-103 the daemon ignored it until a restart.
2. **A renewal**, which the server grants up to **90 days past `exp`** (`RENEWAL_GRACE_SECS`, `crates/services/src/auth/mod.rs:116`). On the renew routes only; every other route enforces `exp` as before.

Either earns one prompt retry. A refusal straight after a recovery waits out the normal ladder, so a server that renews a token its socket then refuses cannot spin the loop.

> ⚠️ The grace is what makes an anniversary survivable for a device that was off. The release routes are unauthenticated, so such a device first updates (if it was too old to renew), then renews, then reconnects. It needs no hands on the machine as long as it comes back within 90 days of its token's expiry.

## 4. A removal ends every earlier token

Enrollment **revives** a removed row in place for the same `(tenant_id, machine_id)`, so a revived row used to accept every token it had ever issued (#2133's shape). A removed tunnel client is revived only by an enrollment token minted for a holder of `MANAGE_AGENTS` (#3328), and comes back as that holder's: its new token acts for them.

- **`token_gen`** is the fix. Each token carries the row's generation (`gen`), and removing a device increments it in the same atomic update that tombstones the row (`soft_delete`, `crates/services/src/dao/agent.rs:1489`; tunnel clients `crates/services/src/dao/tunnel_client.rs:497`). From then on only tokens minted after the removal are accepted.
- **Where it is checked**, at all five sites, each of which already loads the row, and at two more while the token rotation is on (the agent socket's registration, FR-155 P1c, and DERP's, P1d):

| Site | Where |
|---|---|
| `AuthAgent` (every agent HTTP route) | `generation_refusal`, `crates/modules/fleet/src/auth_agent.rs:103` |
| the agent socket, decided before the upgrade (answers 401) | `ws_upgrade_agent`, `crates/modules/fleet/src/socket.rs:1991` |
| the agent socket's registration, after the hello, while the token rotation is on: a refusal registers nothing and writes nothing on the row, a row that is gone hears `rc:goodbye AgentDeleted` and the close frame, and a removed or quarantined row is the removal's to answer. Every registration then reads the row once more after its admit ([below](#a-registration-reads-the-row-after-its-admit-4685)) | `registration_generation`, on its own read of the row on the primary, `crates/modules/fleet/src/socket.rs:1605` |
| DERP, decided before the upgrade (answers 401) | `crates/modules/network/src/derp.rs:447` |
| DERP's registration, after the registration frame, while the token rotation is on: a refusal writes nothing, and the row is judged in the upgrade's order (removed or quarantined first, then the generation), so a row that cannot be read refuses, as at the upgrade | `registration_generation`, on its own read of the row on the primary, `crates/modules/network/src/derp.rs:560` |
| the tunnel-client socket: its upgrade, its 60 s check and each `rc:tunnel.open`, each asking the tunnel-client admission rule ([tunnels.md](tunnels.md#one-rule-admits-a-tunnel-client-4574)) | `tunnel_admission::refusal`, `crates/modules/network/src/tunnel_admission.rs:126`, through the rule's `admission` (`:91`), asked at `crates/modules/network/src/tunnel.rs:3526` (the upgrade), `:2839` (the 60 s check) and `:2565` (`open_refusal`) |
| the tunnel-client HTTP routes, the renewal and the agent roster, asking the same rule | `accepted_tunnel_client`, `crates/modules/network/src/routes/tunnel.rs:582` |

- **The order at each site:** the deleted/quarantined check runs first, so a removed device still gets its typed `Goodbye AgentDeleted` and exits 7. The generation is compared only on a live row.
- **The service credential** has no generation: a removal clears `exec_anchor` (#2133), which ends it.

> ⚠️ Rows removed before FR-103 P1 reached the server keep generation 0, so their old tokens can still revive. That is accepted (the spec's decision 3): such rows are few, and only an old removal is affected.

### A revived device starts from a new device's settings (#3627)

The row comes back, but not what the removed device was allowed. Before #3627 a revive cleared `deleted_at` and nothing else, so the row came back with its SSH, exec and access policies, the org-relay and External access approvals, its connect code, approved routes, owner and labels, a pending config (pushed to the machine again on its first connect) and a standing key-rotation order, and the org's tunnel policies that named it applied to it again.

`POST /api/agent/enroll` now decides by what the row **is** when its write lands (`enroll_row`, `crates/modules/fleet/src/agent.rs:586`):

| The row for `(tenant_id, machine_id)` | What the enrollment does |
|---|---|
| none | a new device (`AgentDao::create`), after the plan cap |
| live: a device nobody removed (a lost token, a reinstall, `roomlerd re-enroll`) | refreshes it (`AgentDao::rehydrate`): os, version, the name unless an admin renamed it, the install method if the request says. **Everything it was allowed stays** |
| removed | the holders drop what names the removed device, then the row comes back as a **new device** (`AgentDao::revive`, `crates/services/src/dao/agent.rs:388`) |

What a revive keeps, and nothing else:

| Kept | Why |
|---|---|
| `_id`, `tenant_id`, `machine_id` | the row's identity: sessions, audits, logs, crash reports and External access history hang off the id |
| `created_at`, `enrolled_by` | when and by whom the row was first enrolled |
| `token_gen` | the removal advanced it, so every token from before the removal stays refused ([above](#4-a-removal-ends-every-earlier-token)) |
| `desired_config.revision` | a counter, so the next config saved for the device is one above every revision the row has used. The config itself is gone: nothing is requested |
| a `Quarantined` status | a restriction, not a grant: enrolling the machine again must not be the way to lift a quarantine (nothing in the product sets one on a device; an operator does, in the database). A connected device whose row is quarantined has its control socket ended within one round of its pod ([below](#each-pods-round-ends-the-socket-of-a-removed-or-quarantined-row-4704)) |

Everything else is what a new enrollment writes: every policy and approval at its closed default, no connect code, no approved routes, no key-rotation order, the machine's own name with no admin label or tag, and as owner the person whose enrollment token revived it. The device's own reports (capabilities, host key, device key, power, keep busy) wait for its first hello, as a new device's do. This holds by construction: the revive **replaces** the document with the one `AgentDao::new_row` builds for a new enrollment, so a field added later resets too.

Before the row comes back, `HookRegistry::agent_revived` asks each holder to drop what it holds about the removed device (`network`, `crates/modules/network/src/hooks.rs:122`):

- **its place in the org's tunnel policies**: its id leaves every live policy's subjects and targets (`TunnelPolicyDao::forget_agent`). A policy that named only this device is left naming nobody and grants nothing; it stays in the list to edit or delete;
- **a lease its removal left behind**, normally none. A removal releases the device's overlay lease before the row goes; if that release did not happen, the leftover node goes through the same release (tombstone, then the pool, then the peers' `removes`). The device's first join then takes a fresh lease, as any device does ([overlay-communication.md](overlay-communication.md#address-leases--allocation-and-release)).

A holder that cannot do its part stops the enrollment with a 503 and the row stays removed. The token is spent by then, so the retry needs a new one.

**The races.** The revive is a compare-and-swap on the removal it read: the filter names the row's exact `deleted_at`, so a concurrent revive (the row is live) or a revive and a second removal (a new removal time, a higher `token_gen`) make it match nothing, and the route reads the row again. A stale read can never write an older generation back. The live refresh matches only a live row (`deleted_at: null`), so a removal that lands between the route's read and its write becomes a revive instead of being undone. After three rounds of such changes the enrollment answers 409.

> ⚠️ A device removed by mistake therefore comes back blank: its policies, approvals, owner, name and tags are set again by hand. Removing a device is the way to end what it was allowed, and enrolling its machine again does not undo that. A device that was never removed keeps all of it.

The server logs each revive: `enroll: a removed device enrolled again and starts from a new device's settings`, with the previous owner and the names (never the values) of the grants the removed device still held.

### A connected device is told at once, and its socket ends within 5 s (#2267, #4670)

A removal ends with a **kick**, run on the pod the request landed on and, through the control channel, on the pod that holds the device's socket (`kick`, `crates/modules/fleet/src/removal.rs:121`). It takes the device out of the hub and queues `rc:goodbye AgentDeleted` on its socket (`Hub::kick_removed_agent`, `crates/modules/fleet/src/hub.rs:1394`). The daemon stops on it exactly as it does when a connection is refused: it closes its peers, closes its control socket with a close frame (#4774, `end_on_goodbye`, `agents/roomlerd/src/signaling.rs:10098`), raises the needs-attention sentinel, drops any exit-node routes and exits 7 (`agents/roomlerd/src/signaling.rs:1873`).

Before #2267 the kick took the device out of the hub, with no goodbye.

Told or not, the server ends the device's control socket within 5 s of the kick, on the pod that holds it (#4670). The kick arms that connection's own cancel to fire 5 s on (`REMOVED_CLOSE_WITHIN`, `crates/modules/fleet/src/hub.rs:442`). In that time the pump delivers what the connection had queued and then the goodbye. When the cancel fires, the read loop leaves with `cause=cancelled by=removed` ([`real-time.md`](real-time.md#how-an-agent-socket-ended-3517)) and the socket's teardown runs, as at any other end of the socket. A daemon that stops on the goodbye has closed the socket by then, and the cancel finds a connection that has already ended. Its close frame ends the read loop first, with `cause=close_no_frame`; before #4774 its socket ended with no close frame, and the line read `cause=error kind=eof`.

The teardown ends the device's tunnel sessions (network's `closing`, `crates/modules/network/src/agent_socket.rs:347`). Each session the device opened ends at once, and its exit is told to close the QUIC connection ([`tunnels.md`](tunnels.md#a-session-the-server-ends-itself-closes-its-quic-connection-at-the-exit-4542)). Each session that targets the device ends as well, and its client is told: at once, or after `rc.tunnel_grace_secs` when that is set (`terminate_sessions_targeting_agent`, `crates/modules/network/src/tunnel.rs:3329`). The kick took the hub entry out, so the teardown writes no `Offline`, releases no presence and runs no overlay leave, as for every connection whose entry another took out: the row and the overlay lease went with the removal. The timer holds that one connection's cancel, so a connection the device opens later, after a re-enrollment, is never its to end.

```mermaid
sequenceDiagram
    participant A as admin
    participant P as pod that takes the request
    participant Q as pod that holds the socket
    participant D as device
    A->>P: DELETE …/agent/{id}
    P->>P: the holders (the overlay lease), then the row
    P->>P: the holders once more: the machine's overlay node again, normally none (#35;4674)
    P->>P: kick: out of this pod's hub
    P->>Q: control channel: kick {agent_id, goodbye}
    Q->>Q: kick: out of the hub, the connection's end set 5 s on
    Q->>D: rc:goodbye AgentDeleted, behind what was queued before
    D->>D: peers closed
    D->>Q: close frame (#35;4774)
    D->>D: sentinel, exit-node routes dropped, exit 7
    Q--xD: within 5 s of the kick, the socket ends
    Q->>Q: teardown: the device's tunnel sessions end, their other sides told
```

| Removal | Is the device told? | Why |
|---|---|---|
| the admin's `DELETE …/agent/{id}` | yes | |
| the ephemeral reaper | yes | |
| an organization's archive | yes | before #2267 the archive did not even take the device out of the hub (`crates/modules/fleet/src/tenant_hooks.rs:50`) |
| an ephemeral device's own unenroll | **no** | it is already shutting down, and a goodbye racing that clean stop would turn it into exit 7 (`tells_the_device`, `crates/modules/fleet/src/removal.rs:136`) |

Whichever the removal, the device's socket ends within 5 s of the kick. Each pod's own round ends it too, once it reads the row removed ([below](#each-pods-round-ends-the-socket-of-a-removed-or-quarantined-row-4704)).

The cells. On paused time: `a_kick_ends_the_removed_connection_once_its_bound_passes` (`crates/modules/fleet/src/hub.rs:8242`, for each kick outcome that finds a connection), `a_kick_that_finds_no_connection_ends_nothing` (`:8266`), `the_goodbye_is_queued_before_the_removed_connection_ends` (`:8281`), `a_kick_ends_only_the_connection_it_removed` (`:8300`) and `the_kick_control_event_ends_the_removed_connection_once_its_bound_passes` (`:8318`). On real servers: one cell for each row of the table and for the switch, the goodbye heard first where the device is told and then the socket's end within the bound (`crates/tests/src/agent_removal_tests.rs:122`, `:150`, `:179`, `:212`, `:238`), and `a_re_enrolled_devices_new_connection_is_served_past_the_removals_bound` (`:284`). Then `a_removal_ends_the_devices_tunnel_sessions_within_its_bound` (`crates/tests/src/tunnel_tests.rs:2117`): the sessions the device opened end, and each exit is told to close its QUIC connection.

What happens after exit 7 depends on how the daemon is installed. The device stays down until it is re-enrolled, and on some installs it needs a hand to start again. `roomlerd re-enroll` ends by naming the right step for the install it runs on, and so does the removal's needs-attention sentinel (`Install`, `agents/roomlerd/src/service.rs`; #2293):

| Install | After exit 7 | After `roomlerd re-enroll` |
|---|---|---|
| Windows, the `Roomler` service (machine installs, attended or not) | its supervisor starts the worker again with a backoff of up to 60 s, for good; each start is refused and exits 7 (`decide_exit_reaction`, `agents/roomlerd/src/win_service/supervisor.rs:1123`) | the next start connects with the new token, with no hand |
| Windows, the per-user Scheduled Task | stays down until the next sign-in: `<RestartOnFailure>` restarts no exit, measured (#3292), and the launcher, which starts a crashed daemon again since FR-150 P2, leaves on exit 7 (`agents/roomlerdw/src/ends.rs:65-79`) | `roomlerd service start` |
| macOS (launchd, `KeepAlive` on a failed exit) | relaunched at most every 10 s | the next relaunch, with no hand |
| Linux, the system unit `roomlerd` | stays stopped: `RestartPreventExitStatus=7 8`, because restarting only hammers a server that already said no (`agents/roomlerd/packaging/linux/roomlerd.service:72`) | `sudo systemctl start roomlerd` |
| Linux, the per-user unit `roomler` | stays stopped, by the same rule | `roomlerd service start` |

A secondary organization's goodbye ends only that organization's loop, and nothing starts the loop again: after re-enrolling it, restart the daemon (`roomler restart`, or `sudo systemctl restart roomlerd` for the Linux system unit).

> ⚠️ Never answer a removal with `roomlerd run` on a host whose daemon a service manager owns. By hand it starts an unmanaged orphan beside the unit, the task or launchd. `re-enroll` suggested exactly that until #2293.

A first `roomlerd enroll` ends the same way, by naming the step that connects the new enrollment on its install (`Install::after_enroll`, #2371). A fresh primary may land on a daemon that is stopped, crash-looping on its missing config, or running, so each step works in all three states:

| Install | After `roomlerd enroll` |
|---|---|
| Linux, the system unit | `sudo systemctl restart roomlerd` |
| Linux, the user unit | `roomlerd service start` (`roomlerd service install` also starts it at every login), or `roomler restart` if it is running |
| Windows, the `Roomler` service | the supervisor picks the config up within a minute, or `roomler restart` |
| Windows, the per-user task | `roomlerd service start` (`roomlerd service install` first if there is no task), or `roomler restart` |
| macOS | launchd picks it up within seconds, or `roomler restart` |
| an added organization (`[[orgs]]`), any install | a daemon restart, since only a restart starts its loop |

`roomlerd run` is named last, for a host without the package.

> ⚠️ On Linux a remove → `re-enroll` sequence needs a start, as the table of what follows exit 7 says: the removal ends the daemon with exit 7, and neither unit starts it again.

> ⚠️ A device is told only on a socket it holds. One that is offline at its removal hears it at its next connection, as before.

### A registration reads the row after its admit (#4685)

A registration after the kick reads the row and ends as a kicked connection does. In any order of a device's removal and the registration of one of its control sockets, the two end in the same state: the device holds no entry in the hub, and its socket hears `rc:goodbye AgentDeleted`, then the close frame 4003 `agent_deleted`, and closes. This holds for a permanent device, whose row is tombstoned, and for a temporary one, whose row is deleted, with the token rotation off and on.

Two orders, each written once, make it so:

| Sequence | Its order |
|---|---|
| the removal, `remove_agent_device` (`crates/modules/fleet/src/removal.rs:52`) | the holders (`agent_removed`, `:64-68`); the row (`hard_delete_ephemeral`, `:70-74`, or `soft_delete`, `:88`); the holders once more (`agent_row_removed`, `:96-105`); then the kick, on this pod and, through the control channel, on every pod (`:108-113`) |
| the registration, `handle_agent_socket` (`crates/modules/fleet/src/socket.rs:48`) | the hub's admit (`register_agent_resuming`, `:260`); the row, read on the primary (`registration_row`, `:1672`, at `:352`); then the announcement: the ONLINE transition, the presence claim and the holders' `hello` ([real-time.md](real-time.md#how-an-agent-socket-ended-3517), **At the registration**) |

So a registration is in the hub when its pod's kick runs, and the kick takes it ([above](#a-connected-device-is-told-at-once-and-its-socket-ends-within-5-s-2267-4670)), or it is admitted after that kick, hence after the row, and its read on the primary sees the row as the removal left it.

**What the read decides.** It judges the row as the upgrade does (`refusal_reason`, `crates/modules/fleet/src/auth_agent.rs:60`): a removed row refuses whatever its status, a quarantined row refuses, and so does a row that is gone. A row the upgrade admits is admitted here too, and its connection goes on to the announcement. A read that fails admits, as the rotation's read does, so a database error never reads as a removed row.

**What the hello writes.** The hello's write of the row comes before the admit (`crates/modules/fleet/src/socket.rs:189-206`), and it matches only a row that is live and not quarantined (`AgentDao::update_hello`, `crates/services/src/dao/agent.rs:716`, with its filter, `AgentDao::admitted`, at `:1782`). On a removed or quarantined row it writes nothing, its `Online` and its connection's id included, so the read finds such a row as it was.

**A refused connection** ends as a kicked one does, through the socket's one teardown:

1. Only its own entry leaves the hub, by its channel, and the device's sessions end, none detached for a resume (`Hub::end_refused_registration`, `crates/modules/fleet/src/hub.rs:1444`). A newer connection of the device is never taken out by it. An entry the kick took is not there to take, and the line `refusing agent WS with rc:goodbye` then says `own_entry=false`.
2. The goodbye and the close frame go on the connection's writer: the upgrade's answer to a removed row (`queue_refusal`, `socket.rs:1732`). The pump never starts, so nothing the hub queued for the connection reaches the device, and the device hears the goodbye once.
3. The teardown runs, with `cause=refused` on the disconnect line. It ends the device's tunnel sessions, and since the entry was not its own to remove, it writes no `Offline`, releases no presence and runs no overlay leave. Nothing on this path writes the row.

With the token rotation on, the registration also reads the row before its admit (`registration_generation`, `socket.rs:1605`). A registration whose row is gone there is answered with the same goodbye and close frame, written straight onto the socket within 1 s, since no writer runs yet (`socket.rs:152`; `write_refusal`, `:1743`).

The cells. Unit: `the_registrations_read_admits_only_a_row_the_upgrade_admits` (`crates/modules/fleet/src/socket.rs:2924`), `a_refused_registration_hears_the_goodbye_then_the_close_through_its_writer` (`:2992`), `a_refusal_before_the_writer_runs_writes_the_same_two_frames` (`:3009`), `a_refusal_before_the_writer_runs_gives_up_at_its_bound` (`:3020`, on paused time), `a_refused_registration_takes_only_its_own_entry` (`crates/modules/fleet/src/hub.rs:8370`) and `a_refused_registration_finds_nothing_once_the_kick_took_its_entry` (`:8400`). On real servers (`crates/tests/src/agent_registration_tests.rs`), each with the token rotation off and on: `a_registration_whose_row_is_removed_by_its_check_is_answered_with_the_goodbye` (`:162`, a tombstoned row and a deleted one), `a_registration_whose_row_is_quarantined_by_its_check_is_answered_with_the_goodbye` (`:217`), `a_registration_whose_row_is_live_registers_as_before` (`:261`) and `a_registered_connection_is_taken_by_its_devices_removal` (`:297`); and through the other pod, with the rotation off, `a_registered_connection_is_taken_by_its_devices_removal_on_another_pod` (`:326`). They change the row at a pause after the admit that only a test sets (`rc.registration_row_check_pause`, `crates/config/src/settings.rs:1236`): it is `serde(skip)`, so no environment variable or config file reaches it. A connection that the read admitted and that the removal kicks afterwards is `crates/tests/src/agent_removal_tests.rs:122`, and `:179` through another pod. The hello's write is `a_hello_writes_only_on_a_row_a_registration_admits` (`crates/tests/src/agent_registration_tests.rs:358`), at the DAO: on a live row, on a quarantined one, on a removed one and on a row that is gone.

### Each pod's round ends the socket of a removed or quarantined row (#4704)

Once a period of `rc.presence_sweep_secs` (30 s by default, never under 5 s), each pod reads the rows of the device control sockets it holds, on the primary, in one query with a projection (`AgentDao::row_liveness_on_the_primary`, `crates/services/src/dao/agent.rs:1734`), and acts on what it read (`after_read`, `crates/modules/fleet/src/generation_check.rs:277`). This part of the round runs whatever the token rotation says; the part that compares generations (FR-155 P1c) runs only while the rotation is on. The pod starts the round while either part runs (`spawn`, `:70`).

| The row the round reads | The connection |
|---|---|
| removed | the removal's `rc:goodbye AgentDeleted` is queued on it, unless `rc.removal_goodbye` is off, and it ends 5 s on with `by=removed`, through the step the removal's kick runs (`Hub::end_for_its_row`, `crates/modules/fleet/src/hub/row_check.rs:81`) |
| quarantined | the upgrade's `rc:goodbye AgentDeleted` is queued on it, and it ends 5 s on with `by=quarantined`; its teardown closes the socket with the upgrade's close frame 4003 `agent_deleted` (`close_queue`, `crates/modules/fleet/src/socket.rs:2251`) |
| not returned (a temporary device's deleted row) | the first read that misses it logs `agent row check: no row read` at info; the second in a row, on the same connection, ends it as a removed row's. A read that returns the row clears the count |
| of another tenant than the entry | left as it is, with a warning |
| live, at a generation above the entry's, with the rotation on | the rotation's end, `by=rotated` (`Hub::end_below_generation`) |
| live | left as it is |

So a quarantine reaches a connected device within one period and 5 s, as a removal does: the daemon stops on the goodbye as it does at a refused connection, and its next connection is refused at the upgrade. Removed comes before quarantined, and both before the generation, as in `refusal_reason` (`verdict`, `crates/modules/fleet/src/generation_check.rs:232`), and `the_round_ends_exactly_the_rows_a_registration_refuses` holds the round to the registration's rule. Only a read that answered ends anything: a failed read ends nothing and logs once, and the next round reads again. Each end takes the entry out of the hub only while it holds the connection the round read, checked under the entry's lock by its channel, so a connection registered after the read is left alone.

**The presence writes leave the `status` of a refused row.** Every write that sets a device's `status` takes the hello's filter, a row that is live and not quarantined (`AgentDao::admitted`, `crates/services/src/dao/agent.rs:1782`): the hello's (`update_hello`), the teardown's `Offline` (`mark_offline_if_conn`, `:809`), one device's (`mark_status`, `:823`) and a pod's shutdown (`mark_status_many`, `:971`). The heartbeat sets `online` only on such a row, in its one `find_one_and_update`; on a removed or a quarantined row a second one writes the beat's other fields, and either hands back the row as it was (`touch_heartbeat`, `:858`). So a quarantined row reads quarantined, and a removed row reads the status its removal left, whatever the device's socket does.

The cells. Unit (`crates/modules/fleet/src/generation_check.rs`, on paused time where a bound passes): `a_live_rows_connection_is_never_ended_by_a_round`, `a_removed_rows_connection_ends_with_the_removals_goodbye_once_the_bound_passes`, `a_quarantined_rows_connection_ends_with_the_upgrades_goodbye_as_quarantined`, `with_the_removal_goodbye_off_a_removed_rows_connection_ends_untold`, `a_row_not_returned_ends_its_connection_at_the_second_read_not_the_first`, `a_failed_read_ends_nothing`, `an_entry_replaced_after_the_read_is_left_alone`, `with_the_rotation_on_an_entry_below_its_rows_generation_ends_as_rotated`, `a_row_of_another_tenant_keeps_its_connection` and `the_round_is_spawned_while_either_of_its_parts_runs`, beside the verdict's own cells. On real servers (`crates/tests/src/agent_row_round_tests.rs`), with a round of 5 s: `a_removed_rows_socket_ends_within_one_round_and_the_removals_bound` and `a_quarantined_rows_socket_ends_with_the_upgrades_goodbye_and_close`, each with the token rotation off and on; `a_row_not_returned_ends_its_socket_at_the_second_round_not_the_first`; `a_live_rows_socket_stays_served_through_the_rounds`; `an_entry_below_its_rows_generation_ends_as_the_rotations_with_the_row_check_off_or_on`; and at the DAO, `a_heartbeat_sets_a_live_offline_row_online_and_hands_back_the_row_as_it_was` and `a_quarantined_or_removed_row_keeps_its_status_through_the_four_presence_writes`.

## 5. A one-row conversion gives each moved enrollment new credentials (FR-155)

`sudo roomlerd one-row` moves each enrollment of a person's file into root's `[[orgs]]` on a Mac ([installation.md](installation.md#macos), "What a conversion does to credentials"). Each moved enrollment then gets new credentials from its own server: an agent token of the row's next generation, for the same row, and a new WireGuard key through FR-40's order. The row, its overlay node and its overlay address stay the same, and root's own enrollments keep theirs. So the token the person's file held stops working: from the commit on, a token of an earlier generation is refused wherever an agent token is checked ([§4](#4-a-removal-ends-every-earlier-token)), and every connection admitted under one ends. Root's daemon carries the re-key, after the conversion has committed.

```mermaid
sequenceDiagram
    participant D as root's daemon, the moved enrollment's loop
    participant P as pod that takes the request
    participant Q as every other pod
    participant N as network module, the hook
    participant R as regional DERP relays
    D->>D: no live work, the one-row lock taken, the entry requested with a new rotation key, on disk first
    D->>P: POST /api/agent/self/rotate (the token at G, the rotation key)
    P->>P: one conditional update - token_gen G to G+1, token_rotation recorded
    Note over P: the work runs in a task of its own, to its end
    P->>P: the device's control sockets below G+1 end (by=rotated, no goodbye), a floor kept
    P->>Q: control event end_below_generation (the agent, G+1)
    Q->>Q: control sockets and DERP registrations below G+1 end, a floor kept
    P->>P: audit row first
    P->>N: hook agent_credentials_rotated
    N->>N: overlay node Offline, DERP registrations below G+1 end on this pod
    N->>R: a floor at G+1 for the node's keys, pushed before the answer
    N->>N: key order queued (trigger credential_rotation)
    P->>P: the row's mark (token_rotation.settled_at)
    P-->>D: 200, the agent token at G+1
    D->>D: saved (generations compared), the entry done, the slot, the lock let go
    D->>P: connect at G+1
    P-->>D: rc:agent.key_rotate, the queued order
    D->>D: new WireGuard key and epoch saved, reported, reconnect
```

### The route: `POST /api/agent/self/rotate`

The device trades its agent token for one of the row's next generation (`self_rotate`, `crates/modules/fleet/src/agent.rs:1063`, routed at `crates/modules/fleet/src/lib.rs:624`). Its body is `{"rotation_key": "<base64 of 32 random bytes>"}`, of which the server keeps only the sha256. Admission is a path of its own (`authenticate_for_rotation`, `crates/modules/fleet/src/auth_agent.rs:154`): the agent audience and the signature, `exp` with no grace (an expired token renews first), a live row that is not quarantined, then the call's kind (`rotation_admission`, `:231`):

| The call | What the server does | Answer |
|---|---|---|
| a **first call**: the token's generation is the row's `token_gen` | one conditional update moves the row from G to G+1 and records `token_rotation` (the generation, the key's sha256, the time), only while the row's last rotation is more than an hour old (`AgentDao::rotate_token`, `crates/services/src/dao/agent.rs:1529`). One rotation per generation | **200** `{agent_token, expires_at}` at G+1, the renewal's shape, once the work below has ended (`crates/modules/fleet/src/agent.rs:1206-1242`) |
| a first call within the hour of the row's last rotation | nothing: the row stays as it is (`ROTATION_INTERVAL_MS`, `crates/modules/fleet/src/agent.rs:976`; the read again, `:1284-1298`) | **429** `rate_limited` |
| **asked again**: the token one generation below the row's, with the key of the rotation that made the row's generation | nothing: the answer to a rotation whose answer was lost, minted at the row's generation, after the work of its commit has ended, waited for at most 10 s (`answer_again`, `crates/modules/fleet/src/agent.rs:1316`). The hour does not apply | **200** at the row's generation |
| anything else: an expired token, another generation, another key, a removed or quarantined row; a key that is not the base64 of 32 bytes | nothing | **401**; **400** for the key |
| a first call while `rc.agent_token_rotation` is off; any call while `rc.token_generation_check` is off | nothing: a rotation that retires nothing must never read as done on a device | **404** |

Every decision is a `token_rotation_audit` row with the caller's address and the generations (`first`, `replay`, `refused` with its reason, `rate_limited`, `unsupported`, `hook_failed`). Every answer is in [api.md](api.md). A token of a generation a rotation retired is refused with the rotation's own words, distinct from a removal's (`generation_refusal`, `crates/modules/fleet/src/auth_agent.rs:103`), so a field read does not look for a removal that never happened.

### What the commit ends

The work a commit starts runs in a task of its own, to its end, whatever becomes of the request, and the route answers once it has ended (`rotation_work::run`, `crates/modules/fleet/src/rotation_work.rs:144-230`): this pod's end, the control event for every other pod, the `first` row, the hook, and last the row's mark. An answer asked again waits for that work, on the pod that committed by the task's end and on any other by the mark, at most `REPLAY_WAIT_SECS` (`:73`, 10 s, under the device's 20 s request limit).

| A connection admitted below G+1 | On the pod that commits | On every other pod | A late one |
|---|---|---|---|
| the control socket | it leaves the hub and its cancel fires `by=rotated`, with no goodbye, since `AgentDeleted` would stop the daemon (`Hub::end_below_generation`, `crates/modules/fleet/src/hub/rotation.rs:184`) | the control event `end_below_generation` carries the agent and G+1, and each pod ends the same (`crates/modules/fleet/src/ctrl.rs:284`) | each pod keeps a floor for 600 s that refuses a registration below it (`ROTATION_FLOOR_SECS`, `crates/modules/fleet/src/hub/rotation.rs:88`); the registration reads the row and each pod's round ends an entry below its row's generation ([§4](#4-a-removal-ends-every-earlier-token)) |
| a DERP registration on an app pod | the hook's second step (`DerpGenerations::end_below_generation`, `crates/modules/network/src/derp_rotation.rs:240`) | the same control event (`apply_rc_ctrl_on`, `crates/modules/fleet/src/ctrl.rs:324`), through the sync hook `end_below_generation` (`crates/core/src/hooks.rs:225`) | a floor, the registration's read ([§4](#4-a-removal-ends-every-earlier-token)) and each pod's check (`spawn_check`, `crates/modules/network/src/derp_rotation.rs:342`) |
| a registration on a regional DERP relay | the hook's third step: a floor at G+1 for each key a ticket below it can name, stored where every pod reads it and pushed to every relay that takes floors, 3 s at most, before the route answers (`FLOOR_PUSH_SECS`, `crates/core/src/relay_floors.rs:48`) | — | every poll pushes the live floors again; a relay refuses a ticket below its key's floor, ends a connection below one that arrives, and keeps its floors in a file across a restart |

All of it runs only while `rc.agent_token_rotation` is on ([§6](#6-kill-switches-and-knobs)).

### The hook and the overlay key order

Fleet calls the core hook `agent_credentials_rotated` once, on the pod that commits (`crates/core/src/hooks.rs:208`). The network module answers it in four steps (`run`, `crates/modules/network/src/credential_rotation.rs:95`):

1. the overlay node goes Offline, as at a leave, and its peers drop it;
2. its DERP registrations below G+1 end on this pod;
3. the regional relays' floor at G+1 (the table above);
4. an FR-40 key order with the trigger `credential_rotation`, queued for the device's next connection, which is at G+1. One the per-device limiter refuses is placed once more after 61 s (`ORDER_AGAIN_AFTER_SECS`, `crates/modules/network/src/credential_rotation.rs:51`).

A module that fails is logged, counted (`credential_rotation_hook_failed_total` in `GET /api/cluster/status`) and audited (`hook_failed`), and the new token is answered all the same: it is the row's only working credential. The connect-time reconcile delivers the order; the device mints the key, saves it and its epoch first, reports and reconnects, and the join under the new key writes the old key to the network's ledger with the reason `rotate`. The node keeps its id and its address. A moved entry's overlay starts off, so that join waits until `roomlerd org overlay` turns it on; on such an entry the order itself waits while the Mac holds live work ([overlay-key-rotation.md](overlay-key-rotation.md)).

### The device: root's daemon carries the re-key

**The record** is `/etc/roomler/one-row/rekey.json`, one of root's one-row records, mode 600 and replaced whole at each write, under the one-row lock (`RekeyEntry`, `agents/roomlerd/src/one_row.rs:358`). The conversion writes it before root's file, one `pending` entry per moved enrollment whose token's generation reads; root's daemon's start writes it for a Mac an earlier release converted ([installation.md](installation.md#macos), "New credentials for what an earlier release moved"). What `--revert` gives back is there too.

| `state` (`RekeyState`, `agents/roomlerd/src/one_row.rs:379`) | Means | `credentials` in `Status` |
|---|---|---|
| `pending` | recorded; not asked for | `rekey_pending` |
| `requested` | asked for with the entry's rotation key, which is on disk before the request goes; no answer saved yet | `rekey_pending` |
| `done` | root's file holds a token above the entry's `from_gen` | `current` |
| `refused` | the server answered 401; the enrollment goes on with its current token | `rekey_refused` |
| `moot` | root's file no longer holds the enrollment, or a `--revert` began while the entry was `pending` | `current` |

**When it asks.** Each `[[orgs]]` loop of root's daemon on a Mac looks at its own entry (`agents/roomlerd/src/credential_rotation.rs`):

- before each connect attempt that dials (`before_connect`, `agents/roomlerd/src/credential_rotation.rs:529`): a `pending` entry whose look is due, or a `requested` one, with the one-row lock tried once, never waited for;
- while connected, on a poll every 10 s while the loop's own last look read `rekey_pending` and every 60 s otherwise (`POLL_WAITING`, `agents/roomlerd/src/credential_rotation.rs:44`, `POLL_IDLE`, `:47`, `poll_every`, `:1168-1173`): once a look is due and the lock is free, the loop ends its own connection on purpose and the look runs before the next one (`reconnect_due`, `:844`). An entry another writer records while the loop is connected is first looked at on that loop's next idle poll, up to 60 s later; `Status` shows it at once (below).

**Live work waits.** A first request is made only while the Mac holds no live work as FR-156 counts it (remote-control sessions, with those the loop's own table holds, SSH connections, tunnel flows, exec runs and transfers), with the switch on, its look due, and a token that is not due for renewal: the renewal goes first (`may_ask`, `agents/roomlerd/src/credential_rotation.rs:466-472`). There is no budget: a re-key never cuts live work, and the planned reconnect waits until it has ended. A `requested` entry is asked again with its own key before every connect attempt with no live work, and with live work once the server has refused the token in use. Each request carries root's file's token of `from_gen` and the entry's key, follows no redirect, and gets 20 s (`REQUEST_TIMEOUT`, `:56`), which bounds the look's hold of the lock.

| The answer (`agents/roomlerd/src/credential_rotation.rs:701-814`) | The entry | The next look |
|---|---|---|
| 200 with a token above `from_gen` | the token saved, comparing generations and never bytes, since a renewal changes the bytes at the same generation (`persist_rotated_token`, `agents/roomlerd/src/remote_config.rs:976`); then `done`, and the slot takes it | — |
| 401 | `refused` | — |
| 404 to a first request | back to `pending`, the key dropped | after the renewal's interval, 12 h, as the renewal reads its own 404 (`agents/roomlerd/src/token_renewal.rs:57`) |
| 429 or 400 to a first request | back to `pending`, the key dropped | after the retry period, 1 h (`agents/roomlerd/src/token_renewal.rs:60`) |
| 404, 429 or 400 to a request asked again | `requested`, with its key | after the retry period |
| no answer, a 5xx, a 403, a 2xx that carries no later generation | `requested`, with its key: the server may have committed | after the retry period; the next connect attempt sends the same key |

**What `Status` says.** `credentials` (`OrgStatus.credentials`, `crates/localapi/src/lib.rs:803-809`) is read from `rekey.json` itself each time `Status` is asked. An entry therefore reads `rekey_pending` from the moment it is recorded, whoever writes it and whenever (#4876). That covers the conversion before it restarts root's daemon, and root's daemon's start past its five-minute gate while the loops are connected. A root verb's `moot` reads `current` at once. `Status` reads the record once per call, for every row whose loop carries the re-key. It takes no lock and waits for no look (`DaemonState::status`, `agents/roomlerd/src/localapi_state.rs:968-976`). Each row's word is its entry's, by the table above, from the same parse a look makes (`StatusCell::word`, `agents/roomlerd/src/credential_rotation.rs:241-261`; `word_of`, `:452-459`). A record that does not read, or is of a later format, is not reported, never `current`. With nothing recorded for the label, the word is `current` once the loop has looked, and not reported before its first look. The cell each loop writes at each look keeps what that look read, and it also sets the poll's pace above (`StatusCell`, `:189-262`). `roomler status` prints the word ([§7](#7-seeing-it)). Only `[[orgs]]` loops carry the re-key: the primary's `credentials` is not reported, and no other daemon reads the record.

**The switches.** `rc.agent_token_rotation` on the server, and `ROOMLERD_CREDENTIAL_ROTATION` and `ROOMLERD_ONE_ROW_REKEY_EXISTING` on the device ([§6](#6-kill-switches-and-knobs)).

Read in the field on the published 0.4.244, on lab Mac guests converted fresh, with one person and with two: each moved row online at the next generation, root's own rows at theirs, the server unreachable and back, the switch both ways, and a re-key that waited for an open SSH connection ([FR-155's field log](fr/FR-155-one-row-new-credentials.md#field-log)).

## 6. Kill switches and knobs

| Where | Switch | Default | Off means |
|---|---|---|---|
| server | `rc.token_renewal` (`ROOMLER__RC__TOKEN_RENEWAL`) | on | both renew routes answer 404; devices keep the token they have |
| server | `rc.token_generation_check` | on | the generation is not compared; removal no longer ends earlier tokens |
| server | `rc.agent_token_rotation` (`ROOMLER__RC__AGENT_TOKEN_ROTATION`) | on (since FR-155 P1f) | a first call to `POST /api/agent/self/rotate` is answered 404 again, fleet-wide, and the control socket's registration, the relay and its tickets compare no generation beyond the upgrade's check (FR-155 P1c to P1e); an answer asked again is still given. It runs only while `rc.token_generation_check` is on too |
| server | `rc.agent_token_ttl_secs` | one year | test knob: the TTL tokens are minted with. Prod is never shortened |
| server | `rc.removal_goodbye` (`ROOMLER__RC__REMOVAL_GOODBYE`) | on | the device is not told at the kick, nor by a pod's round that reads its row removed. Its socket still ends within 5 s of the kick, and the device hears of its removal at its next connection, which is refused |
| server | `rc.row_liveness_check` (`ROOMLER__RC__ROW_LIVENESS_CHECK`) | on | the pods' round reads no row's removal or quarantine: it is FR-155 P1c's check alone, started only while the token rotation is on, and it reads only the live rows' generation (#4704) |
| device | `ROOMLERD_TOKEN_RENEWAL=0` | on | no renewal and no adopting a token from the file: the token it started with, as before FR-103 |
| device | `ROOMLERD_TOKEN_RENEW_BEFORE_DAYS=N` | unset | renew exactly *N* days before expiry (testing) |
| device | `ROOMLERD_CREDENTIAL_ROTATION=0` | on | root's daemon on a one-row Mac makes no first request for a moved enrollment's new credentials: its `rekey.json` entry stays `pending` and visible, and one already `requested` is asked again with its key (FR-155 P3); and its start records none for a Mac an earlier release converted, until a start with it on (FR-155 P4) |
| device | `ROOMLERD_ONE_ROW_REKEY_EXISTING=0` | on | root's daemon on a one-row Mac an earlier release converted reads and records nothing at its start, so no `rekey.json` is written and its moved enrollments keep the credentials they have (FR-155 P4) |
| device | `ROOMLERD_ONE_ROW_SPLICE=0` | on | in the environment of `sudo roomlerd one-row --revert`: a revert that would give a person's half root's current credentials is refused before anything changes, and its line says to run it again without the switch. It fails closed: no half gets back credentials the server may no longer admit (FR-155 P2) |
| device | `ROOMLERD_ONE_ROW_WRITE_LOCK=0` | on | root's daemon on a Mac writes its config under its own config write lock alone, as before FR-155 P3b, and a root verb closes no `rekey.json` entry |

> ⚠️ On an attended Windows install the signalling loop runs in the per-user **worker**, which does not inherit a service's environment. To set a device knob there, set a machine-wide environment variable and restart the machine.

## 7. Seeing it

- **`roomler status`** prints `credential  expires in N days` for the primary enrollment, and one line per enrollment on a multi-org device. It is read from the token in use, so it moves the moment a renewal lands. An expired token says how much grace is left.
- **`roomler status`** also prints `credentials <word>` under each `[[orgs]]` enrollment of root's daemon on a one-row Mac, in the words `Status` carries: `current` (nothing pending), `rekey_pending` (root's daemon asks for the moved enrollment's new credentials once no live work holds the device and the server answers) or `rekey_refused` (the server refused them; the enrollment goes on with its current token). A word this release does not know prints as `?`. Every other daemon reports none, and none is printed (FR-155 P3-2, `agents/roomlerd/src/credential_rotation.rs`; each word against its `rekey.json` entry: [§5](#the-device-roots-daemon-carries-the-re-key)).
- **The dashboard** stays quiet for a healthy device. A device within 60 days of expiry gets an amber "credential expires in N d" chip in its Status cell (it is not renewing: an agent too old, or a refused renewal). An expired one gets a red chip that says whether the grace still covers it.
- **The device row** records the `exp` of the newest token the device holds (`token_exp`), and the API returns it as `token_expires_at`. A renewal records it at once: the device keeps its socket and presents the new token only when it reconnects, which can be weeks away. Every connect then records the token actually presented, so a device that lost a renewal's answer is corrected at its next connect (`agent.rs` `self_renew`, `socket.rs` at the upgrade).

## 8. Related

- [`fleet-rpc.md`](fleet-rpc.md) — the anchor and the service credential.
- [`ephemeral-nodes.md`](ephemeral-nodes.md) — the FR-51 ephemeral enrollment key.
- [`security-baseline.md`](security-baseline.md) — the device plane.
- [`multi-org.md`](multi-org.md) — one token per enrollment.
- `docs/fr/FR-103-device-credentials-renew-themselves.md` — the spec, decisions and field log.
- `docs/fr/FR-155-one-row-new-credentials.md` — a one-row conversion's new credentials ([§5](#5-a-one-row-conversion-gives-each-moved-enrollment-new-credentials-fr-155)): the rotate route and what its commit ends (P1), `--revert`'s splice (P2), root's daemon carries the re-key (P3), and a Mac an earlier release converted gets its record at root's daemon's start (P4); the spec, its decisions and its field log.
