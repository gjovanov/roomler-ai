# FR-155: A one-row conversion gives each enrollment it moves new credentials

**Issue:** [#4467](https://github.com/gjovanov/roomler-ai/issues/4467) · **Status:** claimed 2026-11-25; P1a merged
(#4470), P1b merged (#4517), P1c merged (#4530), P1d merged (#4557), P1e-1 merged (#4565, the work a commit
starts), P1e-2 merged (#4568, the regional relays), P1f merged (#4748, the switch on by default, D5), P2 merged
(#4618), ahead of P1f, P2b merged (#4655), P3 in four PRs: P3-1 merged (#4660: `rekey.json`'s reader and the
one-row lock), P3-2 merged (#4691: root's daemon carries the re-key), P3-3 merged (#4708: a key order waits for live
work on an entry whose overlay is off) and P3-4 merged (#4724: the conversion writes `rekey.json` and says what is
true); P3b merged (#4735: root's daemon and root's verbs write root's file under the one-row lock, and a verb that
takes a label `rekey.json` names closes its entry); P4 merged (#4744: a Mac converted by an earlier release gets
its `rekey.json` at root's daemon's start); and P5 merged (#4875: the docs, and the field reads of 2026-12-05).
D1–D3, D5 and D6 were decided on 2026-11-25, with two requirements added (Q1, Q2), and P3's split and the rules of
its PRs on 2026-11-29, and P4's rules on 2026-11-30; D4 was decided on 2026-12-04, after the count of 2026-12-02:
nothing to build. AC3's wording was settled on 2026-12-05, from F3's measured window.

**Owed field reads,** before FR-155 can close. They are planned as one field pass on a lab Mac guest, at a rotation
committed for it, read while the app pods' logs still hold that commit:

- **AC7:** F8's remote-control half.
- **AC24:** F11.
- **AC9 and AC13 to AC19:** the server's side of that commit, as each criterion's line names it.

**Builds on:** [FR-43](FR-43-macos-single-enrollment.md) P3c (`sudo roomlerd one-row`),
[FR-147](FR-147-root-out-of-homes-macos.md) (root's records, the person's child),
[FR-103](FR-103-device-credentials-renew-themselves.md) (the token generation),
[FR-40](FR-40-overlay-key-rotation.md) (the overlay key order)
**Related:** [FR-141](FR-141-one-run-one-row.md) (the wizard's one-row road, which enrolls root with its own token),
[FR-138](FR-138-the-session-outlives-its-control-socket.md) (a session kept across a dropped control socket)

**Anchors:** read on master `079a171a0` (2026-11-25), in the tree.

## Goal

`sudo roomlerd one-row` makes a Mac's root daemon the Mac's one row. It moves each person's enrollments into root's
file (FR-43 P3c), and since FR-147 it changes a person's files only through that person's own process. After this FR:

- **A one-row conversion gives each enrollment it moves new credentials:** an agent token of the row's next
  generation (FR-103), issued by the server for the same row, and a new WireGuard key through FR-40's order. The
  row, its overlay node and its overlay address stay the same.
- **The row keeps a working credential at every step:** with the server unreachable, in a conversion that stops
  part-way, in a re-run, in the undo and in `--revert`.
- **`--revert` and the undo give the restored half root's current credentials.**
- **A Mac converted by an earlier release gets the same, once,** at its root daemon's first clean start on a release
  that carries this FR.
- **A re-key never ends a live remote-control session or SSH connection** (Q1).
- **Each side says where a moved enrollment stands:** the device in `Status` and in the conversion's report, the
  server in a refusal reason of its own for a generation a rotation retired (Q2).

## What there is to build on

| Piece | What it gives | Where |
|---|---|---|
| the conversion | builds root's `[[orgs]]` entry for each moved enrollment, with its overlay off; then restarts root's daemon and checks that each moved label connects within `VERIFY_WITHIN` (60 s), or undoes the whole conversion | `moved_primary` `agents/roomlerd/src/one_row.rs:530-547`, `moved_org` `:551-559`; the steps `:1981-2143`, root's file `:2084-2088`, verify `:2141-2142`; `VERIFY_WITHIN` `:83`; `missing` `:878-918` |
| root's records | `/etc/roomler/one-row/`: root's kept file and `root.json`, and per person the kept config and `record.json`. One `RootFile` variant per file, one function that names its path | `RootFile` `one_row.rs:114-125`, `root_path` `:156-164`, `converted_root` `:1473` |
| the undo and `--revert` | the undo puts back each started person's kept bytes. `--revert` writes root's kept file first, then gives each person their half back through their own child: `put-back`, or `put-back-legacy` for a conversion made before root kept the bytes | `undo` `one_row.rs:2308-2467`; `revert` `:3098-3231`, root's kept file `:3113-3125`; `give_back` `:2978-3089`; `rekeep` `:2249`; the child's verbs `agents/roomlerd/src/one_row_home.rs:15-23`, `put_back` `:1442`, `put_back_legacy` `:1496` |
| a start hook after a clean run | the root daemon's sweep at start, after `CLEAN_RUN_THRESHOLD_SECS`, on a converted Mac only | `sweep_at_start` `one_row.rs:3711-3731` |
| the token generation (FR-103) | a token is admitted only while its `gen` claim equals the row's `token_gen`. A removal advances it; enrollment and renewal mint at the current value | `generation_refusal` `crates/modules/fleet/src/auth_agent.rs:96-99`, called for HTTP and renewal at `:306-314`, for the agent socket at `crates/modules/fleet/src/socket.rs:1501-1514`, for DERP at `crates/modules/network/src/derp.rs:404-415`; `soft_delete` `crates/services/src/dao/agent.rs:1321-1337`; the field `crates/remote_control/src/models.rs:2377-2385`; the claim `crates/services/src/auth/mod.rs:112-113` |
| renewal (FR-103) | `POST /api/agent/self/renew` mints at the row's generation and is idempotent. The device saves a token by compare-and-swap and uses it everywhere through one slot per enrollment | `self_renew` `crates/modules/fleet/src/agent.rs:841-881`, its answer `:820-826`, its route `crates/modules/fleet/src/lib.rs:562`; FR-103 §3c (`FR-103-device-credentials-renew-themselves.md:75-82`) and §6.1 (`:143`); the device's request `agents/roomlerd/src/token_renewal.rs:175-206`; `persist_agent_token` `agents/roomlerd/src/remote_config.rs:690-743` |
| FR-40's key order | the server writes the desired state on the row, then pushes `rc:agent.key_rotate`, or queues it for the connect-time reconcile. Its trigger is a string. The device mints, saves the key and its epoch first, reports and reconnects, with no overlay-mode gate. The join under the new key writes the old one to the network's ledger | `place_order` `crates/modules/network/src/routes/overlay_key.rs:156-249`, `OrderedBy` `:112-138`, the trigger `crates/remote_control/src/models.rs:3345`; the reconcile `crates/modules/fleet/src/socket.rs:317-334`, `:394-410`; the device `agents/roomlerd/src/signaling.rs:6337-6479`, `rotate_overlay_key` `remote_config.rs:647-688`; the ledger at the join `crates/modules/network/src/overlay.rs:439-454`, its reason `:834-866` |
| one node per machine | the overlay node is the tenant and the row's `machine_id`, so a join under a new key keeps the node and its address | `crates/modules/network/src/overlay.rs:302-311`, `:425-485` |
| the Hub's ends | each trigger names why it cancelled a connection; a removal's kick and its cross-pod `kick` envelope | `CancelReason` `crates/modules/fleet/src/hub.rs:163-203`; `kick_removed_agent` `:1275-1298`; `crates/modules/fleet/src/ctrl.rs:75-91` |
| core hooks | the inverse edges: fleet tells the modules that hold state about an agent, in `HOOK_ORDER` | `crates/core/src/hooks.rs:37`, `agent_removed` `:98` |

## Design

```mermaid
sequenceDiagram
    participant C as sudo roomlerd one-row
    participant D as root's daemon
    participant S as server (fleet)
    participant N as network module
    participant R as regional DERP relays
    C->>C: rekey.json, one pending entry per moved label, before root's file
    C->>D: restart, verify each moved label connected
    D->>D: one-row lock free, no live session on the entry
    D->>D: entry requested, with a new rotation key
    D->>S: POST /api/agent/self/rotate (token at G, rotation key)
    S->>S: conditional update token_gen G to G+1
    S->>S: end the agent's connections below G+1 on every pod
    S->>N: hook agent_credentials_rotated
    N->>N: node offline, DERP below G+1 ended
    N->>R: a floor at G+1 for the node's keys (P1e)
    N->>N: key order queued
    S->>S: mark the work's end on the row (P1e)
    S-->>D: 200 token at G+1
    D->>D: save the token, entry done
    D->>S: connect at G+1
    S-->>D: rc:agent.key_rotate (the queued order)
    D->>D: new WireGuard key and epoch saved, reconnect
```

### The server: `POST /api/agent/self/rotate` (P1a)

Beside `self_renew` (`crates/modules/fleet/src/agent.rs:841`, route `crates/modules/fleet/src/lib.rs:562`).

- **The body** is `{"rotation_key": "<base64 of 32 random bytes>"}`. The server keeps only its sha256.
- **Admission** is its own path, `authenticate_for_rotation`, beside `authenticate_for_renewal`
  (`auth_agent.rs:166`): the agent audience and the signature; `exp` with no extension (an expired token renews
  first); a live row that is not quarantined (`refusal_reason`, `auth_agent.rs:60`); and one of
  - the token's generation equals the row's `token_gen`: a first call;
  - the token's generation is one below the row's, the row's last rotation made the row's generation, and
    `sha256(rotation_key)` equals that rotation's: a replay of an answer that was lost.

  Nothing else is admitted.
- **The commit** is one conditional update. Filter: `{_id, tenant_id, token_gen: G, deleted_at: null,
  status: {$ne: "quarantined"}}`, and `token_rotation.at` absent or more than an hour old. `deleted_at: null` is the
  repository's live predicate, which matches a live row with or without the field (`.claude/rules/security.md`);
  `$type` is for partial unique indexes. At G = 0 the filter's generation is `{$in: [0, null]}`: a row enrolled
  before FR-103 has no `token_gen` field, and reads as 0 (`crates/remote_control/src/models.rs:2384-2385`). Update:
  `{$inc: {token_gen: 1}, $set: {token_rotation: {gen: G+1, key_sha256, at}, token_exp}}`. One rotation per
  generation: a request the update does not match is read again against the replay rule. One that fails it is
  answered 429 when the row read again meets every condition of the filter but the hour, and is refused otherwise.
- **A device rotates at most once an hour.** A first call while the row's last rotation is less than an hour old is
  answered 429, and the row stays as it is. The ceiling is the filter's last condition, so it needs no state of its
  own. A replay is exempt.
- **After a first commit, and only then:** the connections of earlier generations end (P1b, P1c), the hook runs (P1d),
  and the server mints at G+1 as renewal mints (`renew_agent_token`, `crates/services/src/auth/mod.rs:543-574`) and
  answers 200 in the renewal's shape, `{agent_token, expires_at}` (`agent.rs:820-826`).
- **A replay** mints at the row's generation and changes nothing else.
- **404** for a first call while `rc.agent_token_rotation` is off, and for every call while
  `rc.token_generation_check` is off: a rotation that retires nothing must never let a device record it as done.
  The device reads 404 as "unsupported", as renewal does (`agents/roomlerd/src/token_renewal.rs:202`). A replay is
  answered while `rc.agent_token_rotation` is off, so switching it off never leaves a device without the answer to
  a rotation the server has already made.
- **The audit:** one row per decision (`first`, `replay`, `refused` with its reason, `rate_limited`,
  `unsupported`), each with the caller's IP and the generation from and to, in a new collection
  `token_rotation_audit`. Its index set goes in fleet's plan (`crates/modules/fleet/src/lib.rs:678`), beside
  `config_audit` (`:858-867`), with the same 90-day TTL.
- **The switch** `rc.agent_token_rotation` (`ROOMLER__RC__AGENT_TOKEN_ROTATION`) sits beside
  `token_generation_check` (`crates/config/src/settings.rs:1062-1068`). It was off by default until P1f turned it
  on (D5); from then on it is the fleet-wide kill switch.
- **The composition baseline** gains the route beside `/api/agent/self/renew`
  (`crates/tests/fixtures/composition.baseline.json:236`) and the index set, re-recorded with `COMPOSITION_UPDATE=1`
  and a commit message that says why.
- **Docs in the same PR:** the route in `docs/api.md`.

### A refusal names its cause (Q2, P1a)

`generation_refusal` has one text, the removal's (`auth_agent.rs:96-99`). A token below the row's generation is
refused with a text of its own when the row's current generation came from a rotation (`token_rotation.gen ==
token_gen`), and with the removal's text otherwise. The function gains that one input. The agent callers
(`auth_agent.rs:306-314`, `socket.rs:1501-1514`, `derp.rs:404-415`) pass it from the row. The tunnel-client callers
(`crates/modules/network/src/tunnel.rs:2164-2175`, `crates/modules/network/src/routes/tunnel.rs:442-448`) pass "no
rotation", since a tunnel client does not rotate. The server's log lines carry the reason, so a field read does not
look for a removal that never happened.

### What the commit ends (P1b, P1c, P1d)

Each live connection records the generation it was admitted under:

- the Hub entry, from the claim the agent socket checks before the upgrade (`socket.rs:1501-1514`), passed into
  `register_agent_resuming` (`hub.rs:966`);
- the DERP registration, from the check at `derp.rs:404-415`, passed into `handle_derp_socket` (`:476`) and kept
  beside its cancel handle (`:564-566`), in the pod's record of its DERP connections (P1d, `DerpGenerations`,
  below).

The commit then ends the agent's connections admitted below G+1:

- **The control socket (P1b, fleet).** On this pod the entry leaves the Hub and its cancel fires, with a new
  `CancelReason::Rotated` (`hub.rs:163-203`), so the disconnect line reads `by=rotated`. There is no goodbye:
  `AgentDeleted` would stop the daemon. Every other pod does the same on a ctrl envelope `end_below_generation`,
  which carries the agent and G+1 (beside `kick`, `ctrl.rs:75-91`). The generation in the envelope keeps a late
  envelope from ending a connection already admitted at G+1. Ending the socket ends what it carried, as any
  disconnect does (`crates/modules/network/src/agent_socket.rs:246-267`).
- **A floor on every pod (P1b).** A connection whose upgrade was checked before the commit can reach the Hub after
  the sweep. So each pod keeps, per agent and for a bounded time, the generation the sweep named, and the Hub
  refuses a registration below it. The sweep stores the floor before it scans the entries, and a registration
  stores its entry before it reads the floor, so one of the two always sees the other.
- **Only the device's current generation holds its Hub entry (P1c).** Three parts, described below: the
  registration reads the row, the entry of a higher generation stays, and every pod checks its own entries.
- **DERP (P1d, network):** the agent's registrations admitted below G+1 end by their cancel (`derp.rs:564-565`, as
  `local_rehome_close` does, `crates/modules/network/src/derp_cluster.rs:213-229`): on the pod that commits in the
  hook, and on every other pod when it applies the same control event, `end_below_generation`. Each pod keeps a
  floor, and only the device's current generation holds its DERP registration (below).
- **The cross-pod end is P1b's event (P1d).** DERP has no envelope of its own. Fleet's applier of
  `end_below_generation` (`apply_rc_ctrl_on`, `crates/modules/fleet/src/ctrl.rs`) ends the Hub's entry, then calls
  `FleetLifecycle::end_below_generation`, a sync hook that network implements, with the same checks of the agent,
  the tenant and the generation. One event so carries the generation to both halves, and no wire name changes: the
  composition baseline stays as it is. A second envelope would be a second message for every pod to apply in step
  with the first, for the same agent and generation. The pod that commits skips its own envelope (the Redis
  forwarder's self-echo guard), so there the DERP end is step 2 of the hook.
- **Every regional relay (P1e).** The hook commits a floor at G+1 for the node's keys, and every regional DERP relay
  the API reaches holds it: the relay admits a registration of those keys only at G+1 or above, and a floor that
  arrives ends each connection below it. The commit pushes the floor to every relay that takes floors before the
  route answers, and every poll pushes it again (below).

The commit takes the agent's entry out of this pod's Hub before the hook runs. FR-40's order then reads the device
as offline (`overlay_key.rs:165`) and is queued for the next connection (`:217-221`): it is never pushed to a
connection that is ending.

### Only the device's current generation holds its Hub entry (P1c)

P1c makes two properties hold whatever the timing, while the switch is on:

- **A. A registration admits only the device's current generation.**
- **B. Every pod ends a registered entry below its row's current `token_gen` within N**, also a pod that the
  commit's control event does not reach. N is one period of `rc.presence_sweep_secs` (30 s by default, never
  under 5 s) plus the time of one read.

| Part | Where | What it does |
|---|---|---|
| **The registration's read** (A) | the agent socket, after the hello and before anything is written (`registration_generation` in `crates/modules/fleet/src/socket.rs`) | reads the row on the primary (`AgentDao::find_any_in_tenant_on_the_primary`) and judges the connection's generation with FR-103's rule, in the upgrade's order: `refusal_reason` first, then `generation_refusal`. A row of another generation is refused with the upgrade's line, `refusing agent WS: token of another generation`, and `at=registration`; a row gone is refused as the upgrade refuses it; a removed or quarantined row is the removal's to answer; a failed read admits, as the upgrade's pre-read does |
| **The entry of a higher generation stays** (A) | `Hub::admit_agent` (`crates/modules/fleet/src/hub/rotation.rs`), in the entry's lock | a registration below the generation of the entry it would replace is refused as one below the floor is (`BelowFloor`), and the entry and its socket stay as they were |
| **Every pod checks its own entries** (B) | `crates/modules/fleet/src/generation_check.rs`, a loop on every pod, as the resume scope's reconciler runs (`resume_scope::spawn_reconciler`) | each period it collects the pod's entries (`Hub::agent_generations`), reads the live rows' `token_gen` on the primary in one query with a projection (`AgentDao::live_generations_on_the_primary`), and ends each entry below its row's generation through `Hub::end_below_generation`, so the disconnect line (`by=rotated`), the floor and the sessions are as at P1b's sweep. It reads Mongo only. It is not the presence sweep, which runs on one pod a cycle, through a Redis claim |

**Why the read and the floor together admit no registration below a commit.** Take a connection that the upgrade
admitted at G, and a commit to G+1. A commit before the registration's read is seen by the read, which refuses.
After the read, the pod's sweep runs after the commit too: on the pod that commits before the route answers, on
another when the control event arrives. A sweep before the admit has stored the floor, which the admit reads under
the entry's lock and refuses; a sweep after the admit finds the entry and ends it. The floor stands at the admit,
since `ROTATION_FLOOR_SECS` (600 s) covers the time from the read to the admit: the hello's write and at most one
read of the resume scope. Every pod's check then makes B hold whatever the order of events.

A refused registration registers nothing and writes nothing, so it writes no Offline (P1b's decision). The three
parts run only while `rc.agent_token_rotation` and `rc.token_generation_check` are both on, since a rotation
commits only then (`Hub::set_token_rotation`, set once at startup). With either off, nothing of P1c runs: no read at
the registration, no check, and a registration replaces the entry as it always has
(`replaced_by_newer_connection`). T18 shows it.

### Only the device's current generation holds its DERP registration (P1d)

P1d makes P1c's two properties hold for DERP, whatever the timing, while the switch is on:

- **A. A DERP registration admits only the device's current generation.**
- **B. Every pod ends a DERP registration below its row's current `token_gen` within N**, also a pod that the
  commit's control event does not reach. N is P1c's: one period of `rc.presence_sweep_secs` (30 s by default, never
  under 5 s) plus the time of one read.

Each pod keeps a record of its DERP connections (`DerpGenerations`, `crates/modules/network/src/derp_rotation.rs`,
a field of the network module's state): per tenant and agent, each connection with the generation its upgrade
admitted it under, its sender and its cancel, and the floor of the agent's last rotation on this pod.

| Part | Where | What it does |
|---|---|---|
| **The end** | `DerpGenerations::end_below_generation`: on the pod that commits from the hook (`crates/modules/network/src/credential_rotation.rs`), on every other from the control event through `FleetLifecycle::end_below_generation` (`crates/modules/network/src/hooks.rs`) | keeps the floor, G+1 for fleet's `ROTATION_FLOOR_SECS` (600 s), and fires the cancel of each of the agent's connections admitted below G+1, whichever of them the registry routes the key to. The socket's teardown removes its registration only while it is the one in place, and its close line reads `derp: closing: a token rotation ended this connection (by=rotated)`. A connection at G+1 or above stays |
| **The registration's read** (A) | `handle_derp_socket`, after the registration frame and the retired-key checks, before anything is written (`registration_generation` in `crates/modules/network/src/derp.rs`) | reads the row on the primary (`AgentDao::find_any_in_tenant_on_the_primary`), within 10 s (`REGISTRATION_READ_SECS`), and judges it as the upgrade does, in the upgrade's order: `refusal_reason` first, then `generation_refusal`. A refusal writes nothing and logs `derp: REFUSED at registration` with the upgrade's `reason`, `row_gen` and `at=registration`. A row that cannot be read refuses as DERP's upgrade does: `derp: REFUSED — agent row unavailable`, `at=registration` |
| **The floor, and the registration of a higher generation** (A) | `DerpGenerations::admit`, in the agent's lock, which writes the registry and the cancel | a registration below a live floor is refused (`BelowGeneration`), and while the switch is on, so is one below the generation of the registration in place for its key, which stays, its cancel unfired. A refusal writes nothing and logs `derp: registration REFUSED — below the generation this pod admits for the device; closing` with `floor`. An equal or a higher generation replaces the registration in place, as a reconnect always has |
| **Every pod checks its own connections** (B) | `derp_rotation::spawn_check`, a loop on every pod, on the period of fleet's check (`rc.presence_sweep_secs`, never under 5 s) | each period it collects the pod's connections (`DerpGenerations::generations`), reads the live rows' `token_gen` on the primary in one query (`AgentDao::live_generations_on_the_primary`, P1c's), and ends each connection below its row's generation through `DerpGenerations::end_below_generation`: the cancel, the teardown and the floor, as at a commit. It reads Mongo only |

**Why the read and the floor together admit no DERP registration below a commit.** P1c's argument, for DERP. Take a
connection that its upgrade admitted at G, and a commit to G+1. A commit before the registration's read is seen by
the read, which refuses. After the read, the pod's end runs after the commit too: on the pod that commits in the
hook, before the route answers; on another when the control event arrives. An end before the admit has stored the
floor, which the admit reads under the agent's lock and refuses; an end after the admit finds the connection in the
record and closes it. The floor stands at the admit: nothing is awaited from the read to the admit, and the read is
bounded at 10 s, far inside `ROTATION_FLOOR_SECS`. Every pod's check then makes B hold whatever the order of events.

**One lock.** The admit (the floor; while the switch is on, the registration in place; the registry's and the
cancels' writes; the record) and the end (the floor; the cancels) each run inside the exclusive lock of the record's
shard that holds the agent's (tenant, agent) key. Two critical sections of one lock are totally ordered, as the Hub's
entry lock orders P1b's sweep and a registration. The locks are taken the record first, then the registry, then the
cancels, and nothing inside them awaits. A connection leaves the record only after its registration left the
registry, so while a registration is in place, its connection is in the record. The module doc of `derp_rotation.rs`
carries the argument in full.

The read, the rule of the higher generation and the check run only while `rc.agent_token_rotation` and
`rc.token_generation_check` are both on (`Hub::set_token_rotation`). With either off, nothing of them runs: no read
at the registration, no check, and last-writer-wins as before. The
end and its floor run when a rotation commits, and none commits while the switch is off. T22 shows it.

### Every regional relay holds A and B for the device's generation (P1e)

*Read on master `590f7e9ba` (2026-11-28).* P1e-2 makes P1d's two properties hold at every regional DERP relay
(`crates/derp-relay`), whatever the timing, while the switch is on:

- **A. A regional relay admits a registration only at the device's current generation.**
- **B. Every regional relay the API reaches ends a registration below the device's current generation within N.** N
  is one period of `relay.stats_poll_secs` (30 s by default) plus the time of that poll's reads of the relays'
  `/stats` and the push's bound (4 s). A relay holds a floor from when it arrives: before the route answers at every
  relay the commit's push reaches, and within N at every other relay the API reaches.

A relay holds no database and learns no new identifier. It reads the generation from the ticket, and the API tells it
the floors, keyed by the registry's own key, the overlay network and the WireGuard key, never by the agent.

| Part | Where | What it does |
|---|---|---|
| **The ticket's generation** | the claim `gen` (`DerpTicketClaims::generation`, `crates/remote_control/src/derp_ticket.rs`), minted by `DerpTicketSigner::mint_at` in the ticket arm (`handle_derp_ticket_request`, `crates/modules/network/src/agent_arms.rs`) | a ticket carries the generation of the control socket that asked for it (`AgentCtx::generation`, its Hub entry's), never the row's. While the switch is on, the arm mints only to a socket the row admits, read on the primary as the DERP registration reads it (`registration_generation`, within 10 s), and that read is the last await before the mint. A relay before P1e ignores the claim, as serde ignores a field it does not know |
| **The floors** (B) | the hook's step 3 (`hold_relays_below`, `crates/modules/network/src/credential_rotation.rs`) and `RelayFloors::commit` (`crates/core/src/relay_floors.rs`) | at the commit, a floor at G+1 for each key a ticket below G+1 can name: the node's key, and each key it retired within `DERP_TICKET_TTL`, `DERP_TICKET_LEEWAY_SECS` and `FLOOR_MARGIN_SECS` (`floors_for`; the margin covers here what it covers at the floor's end, below). Each lasts until `floor_until` (below). It is stored in a Redis hash that every pod reads (`roomler:relay_floors:<db>`, merged by a script by the higher generation and the later `until`), and in the pod's own map, so a pod without Redis pushes what it committed. A node that cannot be read is the hook's error, as a floor the store refuses is |
| **The push at the commit** (B) | `RelayFloors::push`, from the commit | signs the live floors as one set (`FloorSetClaims`, audience `derp-floors`, with the ticket key) and posts it to `/stats/floors` on every relay that takes floors, all at once: 3 s each (`FLOOR_PUSH_SECS`), 4 s for all. It runs in the hook, before the route answers. A relay the push does not reach has the floor on the next poll |
| **Every poll** (B) | `spawn_poller` (`crates/core/src/relay_load.rs`) | after each poll's reads of the relays' `/stats`, pushes every live floor again, as one set, to every relay whose last answered `GET /stats` reports `floors` (`takes_floor_push`), also when there is none. A relay counts a set live for its `ttl`, three polls |
| **The relay's floors** (A) | `Floors`, `derp_upgrade` and `admit` (`crates/derp-relay/src/main.rs`) | merges each set that verifies entry by entry, by the higher generation and the later `until`, so an older, repeated or partial set lowers no floor and ends none sooner. A ticket below its key's floor is refused at the upgrade, with the 401 of a ticket that does not verify, and at the registration, under the key's registry entry; a refusal writes nothing, and the registration in place stays and keeps relaying. A floor holds while `now <= until` on the relay's clock. A ticket without the generation ranks below every generation |
| **The registration of the higher generation stays** (A) | `admit` | while a set is live (one arrived within its `ttl`), a registration below the generation of the one in place for its key is refused, and the one in place stays and keeps relaying. An equal or a higher one replaces it, as a reconnect always has. With no live set, a re-registration is last-writer-wins, as before |
| **A floor that arrives ends each connection below it** (B) | `floors_push` and `end_below` | each connection is listed from before its admission reads the floors until it closes, also one whose registration a newer one replaced. A set that raises a floor ends each listed connection below it through the socket's own close, so the removal that only the registered sender makes never removes a newer registration |
| **A restart** (A) | `DERP_FLOORS_FILE`, `/var/lib/derp-relay/floors.json` on the volume `/opt/relay-pop/state` (`scripts/relay-pop/docker-compose.pop.yml`) | every change is written to a temporary file that is renamed over it, and the file is read at the start, so a relay that restarts holds its floors before any push. A file that cannot be read or parsed is logged, and the relay holds none until the API's next push. With the variable unset the floors are kept in memory only, which the start logs |
| **What a relay reports** | `GET /stats`, `floors` | `held`, `newest_iat`, `set_live`, `kept` (`file` or `memory`), `refused_total` and `ended_total`: counts and a time, never a key. Its presence is how the API knows a relay takes floors |

**Why a floor lasts until `floor_until`.** A relay verifies a ticket while `now <= exp + DERP_TICKET_LEEWAY_SECS`
(`derp_ticket::verify`). A ticket below G+1 is minted before the commit, or on a read of the row that began before it
and returned within 10 s, with nothing awaited from that read to the mint, so its `exp` is at most the commit's time
plus 10 s plus `DERP_TICKET_TTL`. A floor's `until` is the hook's time, after the commit, plus `DERP_TICKET_TTL`,
`DERP_TICKET_LEEWAY_SECS` and `FLOOR_MARGIN_SECS` (3600 s), so it is at least 3590 s past `exp +
DERP_TICKET_LEEWAY_SECS` of every ticket below G+1: a relay keeps each floor at least as long as a ticket below it
lives. The relay judges `exp` and `until` on its one clock, so its own skew cancels, and at `now == until` the floor
still holds. The margin covers the 10 s and the pods' clocks differing. `a_floor_outlasts_every_ticket_minted_below_it`
(`relay_floors.rs`) pins the sum.

**Why the list and the registry entry admit nothing below a floor.** A connection is listed before its admission
reads the floors, and the admission reads them under the key's registry entry, where it writes. A floor merged before
that read refuses the registration, which writes nothing. A floor merged after it is followed by the end, which finds
the connection in the list and closes it. Floors only rise, so a floor once read is never lower at a later read. Two
registrations of one key are ordered by the entry: the later one is refused while it is below the one in place and a
set is live, and replaces it otherwise.

**Why a file keeps the floors across a restart.** The other way, admitting only tickets minted after the relay started
until its first push, would refuse nearly every node until the API's next push, and for as long as the API stayed out
of reach: a node keeps one ticket for its process (`agents/roomlerd/src/signaling.rs:1131-1137`) and asks for the next
on its own timer (`:5254-5273`). A relay that cannot hear the API never fails closed for everyone: it admits every
ticket at or above its key's floor, and every ticket for a key with none.

**The roll.** Every regional relay rolls first, then the pods (`scripts/relay-pop/README.md`). A relay before P1e
verifies a ticket that carries the generation (T30), and a P1e relay admits a ticket without it for a key with no floor
(T26), so pods and relays of either release work together while the switch is off. Before P1f, every regional relay
runs P1e's relay (Phases).

With the switch off, `Core::relay_floors` is `None`: it is built only while `rc.agent_token_rotation` and
`rc.token_generation_check` are both on and a ticket key is configured. No floor is stored or pushed, so no relay holds
a live set: no relay is told a floor, and a re-registration is last-writer-wins, as before. A ticket carries its
generation either way, and the ticket arm reads the row only while the switch is on. A floor a relay already holds
lasts to its `until`. T32 shows it.

### The hook `agent_credentials_rotated` (P1d)

A new `FleetLifecycle` hook in `crates/core/src/hooks.rs`, beside `agent_removed` (`:98`), with a default no-op:
fleet cannot call network, and a hook is the inverse edge. It carries the tenant, the agent and the new generation.
Fleet calls it once, on the pod that commits, after the sweep, the control event and the `first` audit row, and
before it mints the answer: since P1e in the work the commit starts (`rotation_work::run`,
`crates/modules/fleet/src/rotation_work.rs`), which `self_rotate` awaits (below). The device connects at G+1 only
once it has the token, so the hook's effects come before any connection at G+1. `HookRegistry::agent_credentials_rotated`
runs every module's hook, also after one fails, and names each that failed. The network module implements it
(`crates/modules/network/src/credential_rotation.rs`, `run`, over an `Effects` trait that T10's stand-in replaces):

1. **The node goes offline.** `handle_overlay_leave` (`crates/modules/network/src/overlay.rs:1078-1106`) marks it
   Offline, and peers drop it. A connection the sweep took out of the Hub runs no leave in its own teardown
   (`agent_socket.rs:269-278`), so the hook runs it.
2. **Its DERP registrations admitted below the new generation end** on this pod
   (`DerpGenerations::end_below_generation`, above); every other pod ends its own when it applies the control event.
3. **Every regional relay holds a floor at G+1** for the node's keys (P1e, `hold_relays_below`; "Every regional relay
   holds A and B for the device's generation", above): stored where every pod reads it, and pushed to every relay
   that takes floors before the route answers. A relay the push does not reach has it on the next poll. A node that
   cannot be read is the hook's error, as a floor the store refuses is, after the order ran
   (`a_node_that_cannot_be_read_is_the_hooks_error`).
4. **An FR-40 order** with the trigger `credential_rotation`, a new constant beside `key_retired`
   (`crates/remote_control/src/models.rs:3345`; `KEY_ROTATION_TRIGGER_CREDENTIAL_ROTATION`): `place_order(..,
   OrderedBy::Server(..), public_key_before = the node's key, else the key of the row's `overlay_identity`)`
   (`overlay_key.rs:156-249`). It is queued, and the connect-time reconcile delivers it when the device
   connects at G+1 (`crates/modules/fleet/src/socket.rs:317-334`, `:394-410`). The device's handler mints, saves the
   key and its epoch first, reports and reconnects (`agents/roomlerd/src/signaling.rs:6337-6479`,
   `agents/roomlerd/src/remote_config.rs:647-688`). The node keeps its id and address (`overlay.rs:302-311`,
   `:425-485`), and the join under the new key writes the old one to the ledger with the reason `rotate`
   (`:439-454`, `:834-866`). A moved entry's overlay starts off (`one_row.rs:539`, `:554`), so that join waits
   until root's owner turns the overlay on. A device whose `overlay_key_rotation` is off refuses the order and says
   so (`signaling.rs:6340-6355`); its token rotates all the same.

A hook failure is logged, one warn line for each module that failed (`fr-155: a module could not apply the token
rotation; the new token is answered`), counted once (`credential_rotation_hook_failed_total` in
`GET /api/cluster/status`) and audited (a `token_rotation_audit` row `hook_failed`, the modules as its reason). It
never withholds the new token: the answer carries the row's only working credential. An order the per-device rate
limit refuses (`overlay_key.rs:94-110`) is placed again once, after the limiter's window (61 s,
`ORDER_AGAIN_AFTER_SECS`). A second refusal is audited in `key_rotation_audit` and logged, and the device keeps its
overlay key until an operator orders a rotation (`POST …/agent/{aid}/overlay-key/rotate`, `docs/api.md`).

### The work a commit starts runs to its end, and an answer asked again waits for it (P1e)

*Read on master `fa16d895a` (2026-11-28).* P1e makes two properties hold while the switch is on:

- **The work a rotation's commit starts runs to its end**, whatever becomes of the request that committed.
- **An answer asked again waits for that work**, on the pod that committed and on any other, at most 10 s.

| Part | Where | What it does |
|---|---|---|
| **The work, in a task of its own** | `self_rotate` (`crates/modules/fleet/src/agent.rs`) and `rotation_work::run` (`crates/modules/fleet/src/rotation_work.rs`) | once `AgentDao::rotate_token` commits G+1, the route records the work on this pod (`InFlight::start`), spawns it, and awaits its handle before it mints the answer. The work is P1b's sweep, the control event `end_below_generation`, the `first` row and the hook with its failure path, in that order, and last the row's mark. A spawned task runs to its end whatever becomes of the request, and the route answers only after it. A work that ends in an error is logged (`fr-155: the work of a rotation's commit ended in an error; the new token is answered`), and the token is answered |
| **The mark** | `AgentDao::mark_rotation_settled` (`crates/services/src/dao/agent.rs`) | writes `token_rotation.settled_at` only while the row's rotation is the work's: its generation and its key's hash. `rotate_token` writes each rotation's record anew, without it |
| **An answer asked again waits** | `answer_again` (`agent.rs`) and `rotation_work::wait_for_the_work` | a rotation that carries the mark is answered at once. Otherwise, on the pod that runs the work, the answer waits for the task's end; on any other, it reads the row on the primary every 250 ms (`REPLAY_POLL_MS`, `marked_by`) until the mark appears or the row records another rotation. Both waits end at `REPLAY_WAIT_SECS`, 10 s |
| **The bound** | `wait_for_the_work` | past 10 s the answer is given, with the warning `fr-155: an answer asked again is given before the work of its commit marked its end, after the bound` and `credential_rotation_replay_unsettled_total` in `GET /api/cluster/status`. 10 s is under the agent's request timeout (20 s, `agents/roomlerd/src/token_renewal.rs:65`), so the device reads the answer of the request that waited |

**Why an answer asked again waits on every pod (the choice for another pod).** Two of the work's effects are not
judged by generation: the overlay node's Offline mark with its fan-out (`handle_overlay_leave`), and the key order's
push, which reaches only a connection on the pod that places the order (`overlay_key.rs:165`). Each comes before the
device's first connection at G+1 only if every answer that carries G+1 comes after the work. The route's own answer
does. An answer asked again does too: on the pod that committed by the task's end, and on any other pod by the mark,
which the work writes last. The other choice, making those two effects safe by the generation, would give the overlay
node the generation it joined under and a conditional leave: network code and a schema field, in a phase that is
fleet's. The work's other effects are judged by generation already: an end at G+1 leaves a connection at G+1 alone,
on every pod.

**Why each wait is bounded.** Once the row is at G+1, the token an answer carries is the device's only credential the
server admits, so no wait keeps it from the device for long. A pod built before P1e writes no mark, so an answer asked
again for its rotation waits the bound once. Whatever the timing, every pod's own check ends a connection below its
row's generation within N (P1c, P1d).

With the rotation off (`Hub::token_rotation`), nothing of this runs: no rotation commits, so no work starts, and an
answer asked again reads nothing new and is given at once, as before. T24 and T25 show the two properties.

### The device: root's daemon carries the re-key (P3)

**Root's daemon, after the conversion has committed.** The conversion process talks to the daemon only through the
LocalAPI's `Status` (`one_row.rs:3959`) and has no HTTP client of its own. The daemon has the server's HTTP path,
the token slot and the compare-and-swap save (`token_renewal.rs:238`, `remote_config.rs:690-743`). And because the
re-key runs after the conversion commits, the undo never meets a credential the server has stopped admitting.

**The record** `/etc/roomler/one-row/rekey.json` is a new `RootFile` variant (`one_row.rs:114-125`, its path in
`root_path` `:156-164`), so the records' stray check knows it. It has `deny_unknown_fields` and `v: 1`, mode 0600,
and is written atomically, as the other records are. One entry per moved enrollment: `label`, `server_url`,
`tenant_id`, `agent_id`, `from_gen` (the generation the conversion moved), `state` (`pending` | `requested` |
`done` | `refused` | `moot`), `rotation_key` (only while `requested`), `release` and `at`.

**The one-row lock** is `flock(LOCK_EX)` on `/etc/roomler/one-row.lock`, outside the records folder, with
`instance_lock.rs`'s hardening (`agents/roomlerd/src/instance_lock.rs:26`): a FIFO or a folder at the path is
refused. The file is made mode 600 where nothing is there, and one found with another mode is made 600 once the
lock is taken, so only root opens it. `--revert` holds it from before its read to its end, and the conversion from
before its read to its report (P3-4), after which it only reads. Each holds it in the process that applies the plan:
the detached run takes it, and the process that says the plan and waits for that run takes none. A run that finds
the lock held tries again every 500 ms for 60 s, then is refused with nothing changed; a `--dry-run` takes none and
never waits. The daemon's re-key takes it with `LOCK_NB`. The kernel releases it when a process dies.

**Root's daemon writes under it too (P3b, D2; as built 2026-12-01, #4735).** On a Mac, root's daemon takes the
one-row lock for every write it makes to `/etc/roomler/config.toml`, then the daemon's config write lock, and lets go
of them in the other order. It never waits for the one-row lock while it holds the write lock, so a conversion, a
`--revert` and the daemon never wait on each other in a circle, however long a hold lasts. One gate a run decides it
(`agents/roomlerd/src/one_row/write.rs:94-125`, made at `agents/roomlerd/src/app.rs:4228-4236`): the lock is tried
for root's daemon on a Mac, never for a GUI worker it starts, with `ROOMLERD_ONE_ROW_WRITE_LOCK` not `0`, the switch
read once as the gate is made. A take gives a permit (`agents/roomlerd/src/one_row.rs:187`) that only a writer's
entry point takes; the writer hands it to its save and never takes again, since `flock` belongs to an open file
description and a second take in the same process is refused like another run's (M42). The re-key's look hands its
save of the rotated token the look's own permit. Any failure to open the lock file, as opposed to finding it held,
fails open: the run's writes take the config write lock alone, with one warning a run
(`agents/roomlerd/src/one_row/write.rs:133-154`), since no conversion or revert can take that file either.

From P3b, three kinds of work take the lock: a `roomlerd one-row` run or its `--revert`, a root `roomlerd` verb
(below), and a write of root's daemon. Each refusal for the lock names all three in these words, and says that nothing
has changed and to run it again once the lock is free: a conversion's or a `--revert`'s
(`agents/roomlerd/src/one_row.rs:2429-2434`), a root verb's (`agents/roomlerd/src/one_row/root_verb.rs:112-117`) and a
local change's (`agents/roomlerd/src/one_row/write.rs:258-265`), which first says what did not happen. The start's
line for its SSH host key names the first two, since the daemon's own writes begin after it
(`agents/roomlerd/src/one_row/write/start.rs:99-102`).

A read of the config writes nothing (`crates/agent-core/src/config.rs:5371-5401`): where the file does not parse,
the read takes its values from the previous good file, `config.toml.prev`, with that file's run marks cleared, and
leaves both files as they are; the next write restores the file. Every read that is not a writer's own load reads
this way, on every platform: `roomlerd org ls`, and the token reads of the recovery and of the re-key's look among
them (M41 lists each site).

| Write | While another run holds the lock |
|---|---|
| a key order (`agents/roomlerd/src/signaling.rs:4585-4603`) | tried after P3-3's wait for live work and before the device's 60 s ceiling. Nothing is minted, saved or reported, the ceiling is not used, and the connection stays: the order's id is kept on the loop, the newest in place of an older one, and the loop hands it to the order's arm again every 5 s (`:3214-3251`), which carries it out once the lock is free. A daemon that stops first leaves the order unanswered, and the server delivers it again at the first connect 120 s or more after its delivery (`crates/remote_control/src/models.rs:11491-11503`) |
| a pushed setting (`agents/roomlerd/src/signaling.rs:4347-4431`) | a push that needs no write to the file is answered at once. One that needs a write writes nothing and is not answered yet: the newest such push is kept, and one task tries the lock every 5 s, then writes it and answers it on the connection it came on; an older one is never written. A kept push whose connection has closed is dropped, and the server pushes again at the next connect |
| a renewal's save (`agents/roomlerd/src/token_renewal.rs:347-359`, `:474-500`, the retry `:572-578`) | the renewal's save takes the one-row lock (P3b); held, the renewed token waits unsaved and the slot keeps the token in use, which stays valid to its own `exp`. The save is tried every 5 s, asking the server nothing, and once it lands the slot takes the renewed token, or the one a re-enrollment wrote meanwhile. After a refused token (FR-103's recovery, `:451-466`), the renewed token is used at once and saved the same way |
| a join (`agents/roomlerd/src/org_join.rs:127-171`) | waits for the lock before its exchange, trying every second for 5 min at most, then is refused with its token unused; on a Mac, with the gate on, the exchange is bounded at 30 s, since it runs inside the hold |
| the start's saves: the migration, the minted keys, the ports, the run marks (`agents/roomlerd/src/app.rs:4262-4426`, `agents/roomlerd/src/one_row/write/start.rs:58-104`) | nothing is written, and the daemon connects. Its settle tries every 5 s and, once the lock is free, writes the start's config where the file is as the start loaded it, and otherwise each change again on the file as it is, a key or a port only where the file has none (`agents/roomlerd/src/one_row/write/start.rs:200-286`). A minted SSH host key is not saved, so it serves nothing that run. A file that does not load is not restored: the start runs on the previous good file's values (`agents/roomlerd/src/app/config_at_start.rs:129-150`) |
| the crash bookkeeping (`agents/roomlerd/src/app.rs:4544-4594`, `agents/roomlerd/src/one_row/write/start.rs:159-176`) | a run that did not mark itself clean reads as ended by its host (`EndedByItsHost`): no crash is counted and no rollback runs at that start, since each process that holds the lock across a daemon start restarts the daemon (the conversion, `--revert`) or holds it for seconds (a root verb). A real crash during a hold goes uncounted, and a crash loop is counted again from the first start that finds the lock free. A start that finds the lock free and rolls back after repeated crashes keeps the run's permit through the rollback's download, so a conversion, a root verb or a local change made then is refused, each with its own line |
| the clean-run promotion (`agents/roomlerd/src/app.rs:5941-5986`) | after the start's settle has ended, tried every 5 s until saved |
| a local change: the device's name, `ConfigSet`, the external-access password's set and clear, each route verb (`agents/roomlerd/src/localapi_state.rs:879-890`, `agents/roomlerd/src/tunnel/route_reconciler.rs:1007-1016`) | waits 10 s, then is refused with a line that says what did not happen, names the lock and the three kinds of work that take it, and says that nothing has changed and that it can be run again once the lock is free (`agents/roomlerd/src/one_row/write.rs:258-265`). A route verb takes the lock before its change in memory, and a removal or an enable whose save fails is undone there, as an add and a replace are |
| the stop's mark and a deliberate end's (`agents/roomlerd/src/app.rs:6163-6177`, `agents/roomlerd/src/run_end.rs:211-241`) | waited for within the end's 2 s budget, then left out with a line, and the stop reads the file without writing it. The next start reads that run as ended by its host while the lock is still held, and counts it once the lock is free |

No wait holds up the daemon's stop, and none ends a connection or a session: the start's settle and the clean-run
promotion end with the stop, a loop's retries end with its loop, and a join or a local change waits in a task of its
own. The CLI's and the companion's calls wait for the daemon's answer, which comes within 10 s for these writes: the
CLI without a bound (`crates/localapi/src/lib.rs:6342`), and the companion's write to the root half up to 20 s
(`agents/roomler-desktop/src/commands.rs:923-929`), so the refusal's line reaches the person. Off root's daemon on a
Mac nothing takes the lock, and every writer writes as before P3b.

**Root's verbs take it too, and close a re-key entry whose label they take (P3b; as built 2026-12-01, #4735).**
`roomlerd enroll`, `adopt-enrollment`, `re-enroll` and `org`, run as root on a Mac with a `--config` that names root's
file, `/etc/roomler/config.toml`, the file root's daemon is given, take the one-row lock before they read that file
and hold it to their end, as a conversion and its `--revert` take it: tried every 500 ms for 60 s, then refused with
nothing changed (`agents/roomlerd/src/one_row/root_verb.rs:70-123`; `agents/roomlerd/src/app.rs:2904`, `:3241`,
`:3413`, `:3542`). A `--config` path names root's file as written, as the same file (the same device and inode, so
`/private/etc/roomler/config.toml`, where the `/etc` link leads, and a path through `..` name it), or, before the file
is made, as `config.toml` in the folder that root's file's folder resolves to
(`agents/roomlerd/src/one_row/root_verb.rs:238-259`). `org ls` writes nothing and takes no lock. Elsewhere, and with
`ROOMLERD_ONE_ROW_WRITE_LOCK=0`, read once a verb, a verb takes no lock and marks nothing. A verb's write that takes
an `[[orgs]]` enrollment away from the label a `rekey.json` entry names (the label removed, promoted, given to another
enrollment, or refreshed to another row) marks that entry in the same write path, under the same lock
(`agents/roomlerd/src/one_row/root_verb.rs:129-186`, `:290-357`). An entry is taken when the file the verb read holds
its label with its identity (server, tenant, `agent_id`) and the file it writes does not. Where the written file keeps
that enrollment decides:

| The entry | The written file keeps its enrollment, as the primary or under another label | The written file holds it nowhere |
|---|---|---|
| `pending` | `moot`, and a line: its re-key was not asked, and where the enrollment now is it is not asked, so its credentials stay as the conversion moved them | `moot`, with no line: the enrollment left with the verb's own words |
| `requested` | the write is refused, and nothing changes on the device; the line names the label and `roomler status`, and asks for the verb again once that reads `current` for it. `enroll` and `re-enroll` use their enrollment token at the server before their write, so under them the line also says that the token is used and that the next run needs a new one | `moot`, and a line: the re-key was in flight, and ends with the enrollment's removal from this device |
| `refused` | `moot`, and a line: the server had refused the re-key, as `roomler status` said, and the record is closed | the same |
| `done`, `moot` | as it is | as it is |

A changed entry loses its rotation key and is stamped with the release and the time; every other entry stays as it
was. Root's file is written first, then `rekey.json`, in one replace made durable. A `rekey.json` write that fails
after root's file is saved leaves that file as written, ends in success, and its line names the file and the label. A
write that takes no enrollment reads no `rekey.json`; an absent one is not made, and one that cannot be read refuses
only a write that takes an enrollment. Since a stop between the two writes can leave a `requested` entry whose
enrollment root's file holds nowhere, which nothing can finish, `--revert` waits only for a `requested` entry whose
enrollment root's file still holds, under any label or as the primary, and for every one when root's file cannot be
read (`agents/roomlerd/src/one_row.rs:4839-4864`). So an `org rm` of an org whose re-key is in flight, and whose
server no longer answers, lets a revert run.

A pushed join that refreshes a label to another row is not a root verb: it is left to the look, whose step 1.1 writes
`moot` for a `pending` or `requested` entry whose identity root's file no longer holds
(`agents/roomlerd/src/credential_rotation.rs:503-515`). The look reaches a `pending` entry only while
`ROOMLERD_CREDENTIAL_ROTATION` is on (`may_ask`, `:361-367`), so with that switch at `0` such an entry reads
`rekey_pending` until the switch is on.

**Each moved enrollment, in root's daemon:**

1. **Before a connect attempt**, while its entry is `pending` and a look is due, or `requested`, and the lock is
   free:
   1. Take the lock. Check that root's file holds the entry (its label and identity). If it does not, the record
      says `moot`.
   2. Read the generation of the token root's file holds for it: the `gen` claim, read without verifying, as
      `jwt_introspect` reads `exp` (`agents/roomlerd/src/jwt_introspect.rs:26-42`, `:63`). Above `from_gen`, the
      record says `done`. **Never by the token's bytes:** a renewal, and a re-enrollment of a live row, change them
      at the same generation (`agent.rs:838-840`, `crates/services/src/dao/agent.rs:1321-1325`).
   3. `pending`, and the token not due for renewal: generate the rotation key, write `requested` with it and fsync,
      before asking. While the token is due, the renewal runs first, and a look after it asks.
   4. Call `POST /api/agent/self/rotate` with the token and the key. A `requested` entry always sends the same key,
      whatever life its token has left, so an answer that was lost is recovered by the replay.
   5. 200: save the token, write `done` and drop the key, put the token in the slot and register it with the
      redactor, release the lock, and connect with it. The save compares generations, not bytes:
      `persist_agent_token` (`agents/roomlerd/src/remote_config.rs:705-743`) compares bytes, and a renewal saved
      in the meantime changes them at the moved generation.
   6. 401: write `refused`, log it, show it in `Status`. The loop goes on as FR-103's refusal path does. The route
      never answers 403 itself, so a 403 is read as no answer: the entry stays `requested` with its key.
   7. A 404, a 429 or a 400 commits nothing. Then release the lock and connect with the current token; step 2
      plans no reconnect before the entry's next look is due.
      - **A 404 to a first request** (the request of the look that minted its key): back to `pending`, the key
        dropped, since no request with it can have committed. The next look is due after the renewal's interval
        (12 h, `agents/roomlerd/src/token_renewal.rs:57`): the device reads the route's 404 as "unsupported", as
        the renewal reads its own (`:202`), and the renewal looks again after its interval (`:401`)
        (`agents/roomlerd/src/credential_rotation.rs:664-691`, `Settings::interval` `:70-74`).
      - **A 429 or a 400 to a first request:** back to `pending`, the key dropped. The next look is due after the
        renewal's retry period (`token_renewal.rs:58-60`, 1 h).
      - **A 404 to a replay** (a `requested` entry's request with a key an earlier look sent), and a 429 or a 400
        to one: the entry stays `requested` with its key, since an earlier request with it may have committed,
        and the retry period applies. A 404 to a first request whose write back to `pending` fails still waits
        the renewal's interval for its next look: the entry stays `requested` with its key, so the next connect
        attempt with no live work replays it, and that replay keeps the retry period.

      No answer (a timeout, a reset), a 5xx (a proxy's 502 or 504 among them) or a 2xx whose body does not
      parse, to any request with this key: the entry stays `requested` with its key, the next try sends it
      again, and the next look is due after the retry period. A `requested` entry is also asked again, with the
      same key, before its next connect attempt, so an answer that was lost costs one reconnect.
2. **While connected**, with an entry `pending` or `requested`: once the lock is free and a look is due (at once
   after a conversion, otherwise after each connect and every 12 h, the renewal's schedule), the loop ends its own
   connection on purpose and runs step 1, the way the key order's reconnect does. Root's own socket is closed
   before the commit.
3. After the reconnect at G+1, the reconcile delivers the FR-40 order, and the existing handler changes the key.

**As built (2026-11-29, P3-2, #4691).** Step 1 is `before_connect`
(`agents/roomlerd/src/credential_rotation.rs:401`), run at the top of each `[[orgs]]` loop of root's daemon on a Mac,
before each connect attempt that dials, with what the last connection kept served meanwhile
(`agents/roomlerd/src/signaling.rs:1414-1434`). An attempt that starts on a hand-over's socket (FR-22 P5b) takes no
look, so that it starts at once and on the token its upgrade carried: a look that asks can take up to its request's
limit (20 s, below), and one that is answered changes the loop's token to a later generation's. Step 2 is
`reconnect_due` (`agents/roomlerd/src/credential_rotation.rs:704`),
polled while connected every 10 s while the loop's entry is `pending` or `requested`, and every 60 s otherwise
(`agents/roomlerd/src/signaling.rs:2992`). When it is due it takes the one-row lock and hands it to the look that
follows, so no other loop and no run takes it between the two, and the connection ends as `ConnExit::Rekey`
(`agents/roomlerd/src/session_table.rs:186`): a transient exit, which keeps what the connection held as a lost path
does, after Q1 found no live work. A take of the lock gives a `WritePermit` (`agents/roomlerd/src/one_row.rs:154`):
every write the look makes takes it, to `rekey.json` and to root's file, and its drop lets go of the lock. The request
carries the token root's file holds, of `from_gen`, and the entry's key, and follows no redirect. Its limit, 20 s
(`agents/roomlerd/src/credential_rotation.rs:53`), bounds the look's hold of the lock, well inside the 60 s a
conversion or a revert waits for it. The save (`RemoteConfigServices::persist_rotated_token`,
`agents/roomlerd/src/remote_config.rs:889`) finds the enrollment by its identity and device wherever root's file holds
it, and keeps a token there of the rotated generation or a later one. Q1 reads FR-156's process-wide count
(`busy::now`): a session's `org` is a display name, not the enrollment's label, so the count is not narrowed per
enrollment. A `pending` entry whose token is due for renewal is looked at again 60 s later, and a reconnect step 2
planned whose look asked nothing plans none again before the retry period. Each write of `rekey.json` is one replace
of the record (a temporary file of mode 600, `fsync`, `rename`, the folder's `fsync`), stamped with the release and
the time. The tokens and the key are registered with the redactor before any use. Only `[[orgs]]` loops carry the
re-key; the primary's `credentials` is not reported.

**Q1: a re-key never ends live work.** The re-key runs only while the entry holds no live work, as the daemon
counts it for FR-156 (`agents/roomlerd/src/busy.rs:111-120`), with no defer budget: no remote-control session, per
enrollment where a session names its org (`agents/roomlerd/src/rc_sessions.rs:87-106`), and no SSH connection,
tunnel flow, exec run or transfer, the process's counts where they name no org (SSH,
`agents/roomlerd/src/ssh.rs:3135-3146`). A session kept across a dropped socket (FR-138) counts. So:

- the planned reconnect (step 2) waits while the entry holds live work;
- a natural reconnect (a daemon start, a dropped socket) re-keys before it connects when the entry holds none, and
  otherwise connects with its current token and leaves the re-key to step 2;
- a conversion restarts the daemon, which ends the sessions it served; the re-key runs at step 2's first poll
  once the conversion has let go of the lock after its report (P3-4), and waits, as the first point says, for
  live work that began since.

An entry whose answer was lost (`requested`) and that holds live work connects with its current token first. If the
server refuses that token, the daemon asks again with the same key before its next attempt, which recovers the
answer when the rotation was made.

The key order counts as part of the re-key. Its reconnect closes every session the connection holds, kept ones
included (`ConnExit::KeyRotated` is terminal, `agents/roomlerd/src/session_table.rs:216-222`). It is delivered as the
first connection at the new generation opens. If it finds the entry holding live work, root's daemon carries it out,
while its overlay is off, when that work ends; with the overlay on, at once. With the switch off (below), it runs at
once.

**As built (2026-11-29, P3-3, #4708).** `agents/roomlerd/src/key_order.rs` gives each `[[orgs]]` loop of root's daemon on a
Mac an active handle while the switch is on: P3-2's gate, `carries_rekey`, and P3-2's switch, read once
(`agents/roomlerd/src/app.rs:4720-4721`, `:4729-4735`), at both places a loop's context is made (`:4749`, `:5600`).
The handler (`agents/roomlerd/src/signaling.rs:4098-4284`) reads it after its `disabled` check and before its
ceiling, which stamps when it passes:

- the entry's overlay off (`overlay_enabled`, the value `overlay::maybe_start` reads) and live work: the order's id is
  kept, in place of any kept one, and nothing is minted, saved or reported
  (`agents/roomlerd/src/signaling.rs:4160-4171`, `agents/roomlerd/src/key_order.rs:155-207`);
- the connection's look (`LOOK_EVERY`, 10 s, the first 10 s after the connection opens,
  `agents/roomlerd/src/signaling.rs:2999-3042`) hands the kept id to the same handler, which carries it out on
  FR-40's path once no live work is left;
- the kept id stays across a disconnect (the handle is the loop's);
- an order the loop carried out, delivered again, gets the same `rotated` report again, and the key is not rotated a
  second time (`agents/roomlerd/src/signaling.rs:4140-4159`).

Live work is one reading in both phases: FR-156's counts, process-wide, with the remote-control sessions raised to
what the loop's session table holds (`SessionTable::len`, `agents/roomlerd/src/key_order.rs:66-74`). On a one-row
Mac the GUI worker serves those sessions, and root's registry holds none of them, while the key order's terminal
exit closes every record the table holds, and P3-2's transient exit closes them when no window keeps them (FR-138).
P3-2's steps 1 and 2 read it (`agents/roomlerd/src/credential_rotation.rs:988`, `:1014`), with the table's count
handed over at `agents/roomlerd/src/signaling.rs:1446` and `:3063`, and so does the key order (`:6993-6994`).

The kept id lives in the loop's memory. A stop or a re-spawn leaves the order on the row, delivered and unanswered.
The reconcile delivers it again at the first connect 120 s or more after its last delivery. A restart inside those
120 s defers it to a later connect. While the entry's overlay stays off, its key is in no runtime and no join.

The control connection of an overlay-off entry carries no WireGuard key. The reconnect is FR-40's
adopt-at-reconnect, the path the field has proven.

The read-then-act window (the save and FR-40's 300 ms sleep) has the same bound as FR-156's update gate.

Every other loop, and every loop with the switch at 0, runs FR-40's handler as before.

**`Status`** gains one field per enrollment, `credentials`: `current`, `rekey_pending` or `rekey_refused`. It is an
additive default in `OrgStatus` (`crates/localapi/src/lib.rs:735-774`), and absent means "not reported". It feeds
the conversion's report, `roomler status` and the companion.

**The conversion**, holding the lock from before Read to its report:

1. K1, K2, the bootout and the second read run as they do now.
2. `rekey.json` is written, one `pending` entry per moved label, before root's file (`one_row.rs:2084-2088`).
3. Root's file, the convert, the restart and the verify run as they do now.
4. The report is written, and the lock released.
5. It waits, bounded at 90 s (D6), on `Status` until each moved label reads `current`.
6. The last line names each label: "new credentials", or "new credentials pending: root's daemon finishes them once
   the server gives them; the row keeps working meanwhile". Where live work holds the re-key after the wait, it says
   they come once that work ends, and never that they are in place. The description before the confirm and the
   report say the same (`describe` `one_row.rs:760`, `report` `:2628`).

A pending re-key never undoes a conversion, and the exit code is success either way.

**As built (2026-11-30, P3-4, #4724).** The plan holds the entries (`Plan.rekey`,
`agents/roomlerd/src/one_row.rs:650-667`, built at `:1130-1149`): one per moved label whose token's generation
reads (`jwt_introspect::generation`), named as root's `[[orgs]]` entry names it after the move, with that
generation as `from_gen`. A token whose generation does not read gets no entry: no token the server mints is one,
root's daemon would never ask for it, and it would still reconnect for it once each retry period
(`agents/roomlerd/src/credential_rotation.rs:451-456`, `:523-530`). The switch is read once, right after the plan
(`Host::rekey_on`, `one_row.rs:2419-2424`): at 0 the plan holds no entry, and the conversion's calls, files and
lines are those of a conversion before P3 (M39). The plan's digest covers the entries (`:2512-2514`), so the
detached run applies only those that were said.

| Step | As built |
|---|---|
| 2 | after the second read, before root's file (`steps` `:2695-2707`): one replace of the full record through `Host::replace_root`, the writer of `--revert`'s `moot` and of root's daemon's looks, every entry `pending` with no rotation key, stamped with the release and the time (`rekey_record` `:2336-2358`); then `written: /etc/roomler/one-row/rekey.json: new credentials pending for …` |
| 4 | `apply` lets go of the lock right after the report (`:2563-2571`). Until then the run holds every write it makes, the restart, the verify and the report, so root's daemon makes no request while the undo can still put a person's file back. The restarted daemon's loops find the lock held before their first connect and connect with the token they hold; step 2 runs the re-key at its first poll once the lock is free, 10 s at most later |
| 5 | `settle` (`:3415-3481`): `Status` every 500 ms, from the verify's own reading, until each label reads `current` or `rekey_refused`, for 90 s at most (`REKEY_WITHIN`, `:158-161`): no read starts with less of the 90 s left than a read's own bound (`STATUS_WITHIN`, 5 s, `:162-165`, the bound the Mac's host gives each read), so none carries the wait past them (`:3458-3466`). A read that does not answer leaves each label's last word as it was. It changes nothing and fails nothing. Then `rekey.json` is read once |
| 6 | one line per label (`standing`, `:3483-3513`), from its entry in `rekey.json` and the last `credentials` `Status` gave, below |

| `rekey.json`'s entry | `Status`'s last word | The line, after `` `<label>`: `` |
|---|---|---|
| `done` | any | `new credentials, in place` |
| `refused` | any | ``the server refused new credentials (`roomler status` reads `rekey_refused`); the remedy is an administrator's: remove the row and enroll root's half again`` |
| `pending` or `requested` | `rekey_pending` | `new credentials pending: root's daemon finishes them once the server gives them, and where live work on this Mac holds them, once that work ends; the row keeps working meanwhile` |
| `pending` or `requested` | not reported: no field, a word this release does not know, the label missing, `current` or `rekey_refused` before the record says so, or no answer since the verify | ``new credentials pending: root's daemon has not reported on them, so `roomler status` shows where they stand; the row keeps working meanwhile`` |
| `moot`, no entry, or the record gone or unreadable | any | ``/etc/roomler/one-row/rekey.json does not show new credentials for it; `roomler status` shows where they stand`` |

"In place" is said only from `done`, which root's daemon writes once root's file holds the next generation:
`Status` reads `current` for `moot` too, as after a `--revert` begun during the wait. `Status` carries no word for
live work, so the pending line names both things root's daemon waits for: the server, which may have answered 404
(step 1.7), and live work. The description adds, after each
recorded label's moved line, ``    then new credentials: root's daemon asks its server for them once the conversion is done, and the row keeps working meanwhile``
(`describe` `:1268-1277`), and the report adds
`new credentials pending for …: root's daemon asks for them from here on, and this run waits 90 s at most to say where they stand`
(`report` `:3384-3392`). A moved label with no entry keeps the words from before P3 (M57).

The undo removes `rekey.json` first, before root's file goes back, where the run wrote it (`undo` `:2988-3004`),
so every road out of the undo leaves none, its early ends included. The run holds the lock through its undo, so
each entry is still `pending` as written, with no key. A removal that fails is one of the undo's problems, with the
path. Where the Mac then stays one row, P4 records its moved enrollments again once root's daemon has run
`CLEAN_RUN_THRESHOLD_SECS` on the one-row file, and `--revert` splices root's current credentials into each
person's half (P2).

**The row keeps a working credential at every step:**

| Where it stops | What the row has | What finishes it |
|---|---|---|
| before root's file | the person's own file, which the undo puts back | nothing to do |
| after `rekey.json`, before root's file (a stop) | the person's own file; root's daemon serves none of the labels `rekey.json` names, so nothing reads their entries | `--revert`, which makes each entry `moot` and removes `rekey.json` last; a conversion run again names it among the leftovers |
| after root's file, before the verify succeeds | root's entry at G; the lock is held, so nothing rotates | the undo puts the person's file back |
| the conversion process dies after root's file | root's entry at G; the kernel has released the lock | the daemon re-keys from `rekey.json` |
| the server unreachable after the verify | root's entry at G | a look at each connect and after each retry period; `requested` replays with its key |
| the commit happened, and the answer was lost | the server at G+1; root holds G and the saved rotation key | the replay answers with G+1, asked before the next connect attempt |
| the token saved, `done` not yet written | root's file at G+1 | the next look reads the generation and writes `done` |
| a `--revert` while an answer is awaited | root's entry at G, and the saved rotation key | the revert stops before it changes anything; root's daemon finishes the request, and the revert runs again |

A refusal (401) is recorded as `refused` and shown in `Status`, in the report and in the log. Its remedy is an
administrator's: remove the row and enroll root's half again.

**A re-run** is refused while root's records of a conversion remain (`one_row.rs:1843-1856`). After a revert, a
conversion moves the spliced credentials, and the daemon re-keys them to the next generation.

**The kill switch** `ROOMLERD_CREDENTIAL_ROTATION=0` is read as `ROOMLERD_TOKEN_RENEWAL` is
(`token_renewal.rs:40`, `:95-108`): no first request, and the entries stay recorded and visible. An entry already
`requested` is asked again with its key, since only that ask fetches the answer to a rotation the server may have
made. A key order runs at once, as before P3, and a conversion run with the switch at 0 writes no `rekey.json`, so
it converts as before P3.

**P3's release notes** say that a `--revert` after a re-key needs a release that carries P2.

### `--revert` and the undo (P2)

`splice_current(kept, root_now)` is a pure function. For each enrollment of `kept` (its primary when it is not
blank, and each `[[orgs]]` entry) whose identity matches one of `root_now`'s `[[orgs]]` (the server host as
`host_of` compares it, `one_row.rs:516-523`, the tenant and the agent id), it takes `agent_token`,
`overlay_wg_secret_key` and `overlay_wg_key_epoch` from root's entry. Everything else in `kept` stays as it is. The
primary counts when it holds an enrollment, as the conversion moves it, and the first match in root's `[[orgs]]`
order gives the credentials. A kept file the splice does not change goes back byte for byte; one it changes is
written again by `config::serialise_over`, which keeps the keys this build does not know where it can, and the
revert's lines name any it could not keep.

**`--revert`** took no lock in P2: neither the conversion nor `--revert` had one. P3-1 adds the one-row lock, which
`--revert` holds from before its read to its end, and the conversion from before its read to its report (P3-4; the
lock paragraph above).

1. It reads root's current config before anything changes: root's file as bytes, parsed by load's rules
   (`config::parse_text`), never through `load_root` (`one_row.rs:3848`), which may repair the file. The plan does
   it (`revert_plan`), so the plan's lines and `--dry-run` say what each half takes, and the digest of the detached
   run covers it. With a kept config to splice and root's file missing or not parsing, the revert is refused before
   anything changes.
2. For each person, it makes the spliced half durable:
   - a conversion with root's records: when the splice differs, root keeps the person's config again in `rekeep`'s
     order (`one_row.rs:2249`, now through `keep_again`): it removes `record.json`, writes the spliced config, and
     writes `record.json` last with its new sha, so the check in `give_back` holds for the spliced bytes. The new
     `record.json` keeps every field but the config's sha256 and length, and the release and time, which name this
     run. Since P2b root writes the spliced config and that `record.json` in full to `next.json` first, and removes
     it last ("A `--revert` that stops in its step 2 (P2b)", below). The records of a person whose own process gives
     no answer are spliced too: they are root's;
   - a conversion by an earlier release (`config.toml.pre-one-row` in the person's folder): the person's `read`
     gives that file's bytes too, and a new child verb, `refresh-legacy`, in the verb table
     (`one_row_home.rs:15-23`), takes root's current credentials for the enrollments whose credentials differ, on
     stdin, never in argv, and writes the credential fields of the matching enrollments into that file as the
     person (FR-147: a root step writes nothing in a home). It writes nothing when nothing changes. A file there
     that the person's own process cannot read refuses the revert before anything changes, with the remedy; one
     that does not parse goes back as it is.
3. Then the order it has now: root's kept file over root's config (`one_row.rs:3113-3125`), `give_back` for each
   person (`:2978-3089`), the restart, the bootstrap, and the records removed (from P3 on, `rekey.json` with them).

Step 2 is durable before step 3, so a revert that stops between them resumes with the spliced records. A failure or
a stop in step 2 stops the revert there, before root's kept file goes back, and a run again goes on from what is
kept: since P2b each `next.json` is put in place first, then the splice is planned from root's file as that run reads
it. One stop was not covered by P2: `keep_again` removes `record.json` before it writes the spliced config and the
new `record.json`, so a revert that stopped between those writes left a uid folder without `record.json`, and a run
again removed it as an unfinished Keep although that person's files were converted. P2b closed that before P3
("A `--revert` that stops in its step 2 (P2b)", below).

**A re-key in flight (P3).** A revert that finds an entry `requested` stops before step 1, names the label, and asks
to be run again once `Status` reads `current` for it, or after an update to roomlerd's latest release, which finishes
the request: the splice must carry credentials the server admits, and only root's daemon can finish that request.
The revert holds the one-row lock, so no request starts while it runs. Since P3-1 the revert reads `rekey.json` in
its plan: a file this release cannot read (not JSON, a later `v`, an unknown field or state) refuses the revert the
same way, before anything changes, and stays. The refusal for an entry `requested` is the first after the plan's
lines. The revert removes `rekey.json` last, after the uid folders, `root.json` and root's kept file, where its plan
read it and only when nobody failed, so at a stop anywhere there `rekey.json` is there while any of root's other
records is. A conversion run again names it among the leftovers, and the records listing takes it for a record,
never a stray. From P3-2 on, before its first effect and under the lock, a revert makes every `pending` entry one
that root's daemon never starts, so a revert that stopped is followed by no request. As built (2026-11-29, #4691):
it is `revert`'s first effect (`agents/roomlerd/src/one_row.rs:4139`), `rekey_moot` (`:4486`), which writes each
`pending` entry as `moot` in one write made durable, under the one-row lock the run holds. It reads no switch. A
revert with no `rekey.json`, or with no entry `pending`, writes nothing there.
From P3b on, a `requested` entry whose enrollment root's file holds nowhere refuses no revert ("Root's verbs take it
too", under "The one-row lock" above).

**The undo** applies the same splice, from root's config as the undo reads it before root's file goes back. A
conversion retires nothing before it commits, so the splice changes nothing there; it is there so that the undo's
correctness never rests on the order of steps.

**Why not re-key again at a revert:** a revert works offline, and a second rotation would make it depend on the
server. Root's current credentials are, by construction, the working ones.

**The kill switch** `ROOMLERD_ONE_ROW_SPLICE=0` **fails closed.** When a person's kept credentials differ from
root's current ones, the revert is refused before anything changes, and never puts the kept ones back. Its line
names each such person with the label, and the administrator's remedy: the revert again, without the switch. It
refuses the whole revert, not that person alone: once root's kept file goes back, root's file no longer holds that
half's current credentials, and no later revert could give them. The switch is read as `ROOMLERD_TOKEN_RENEWAL` is
(`tunnel_core::env::flag`), and it governs `--revert` alone: the undo always splices. A switch that put the kept
credentials back would undo what P2 builds.

### A `--revert` that stops in its step 2 (P2b)

*This section reads its anchors at `02c4def4a` (P2b's fix, 2026-11-29), in `agents/roomlerd/src/one_row.rs` unless
named.*

**Goal.** A stop or an error at any point of `--revert`'s step 2, for any person and for either kind of splice,
leaves a state from which `sudo roomlerd one-row --revert` again gives every person their half with root's current
credentials, the same as a run that never stopped gives it, and removes nothing a converted person needs.

**What P2 left.** P2 kept a spliced config in `rekeep`'s order: `record.json` removed, then the config, the spliced
config written, and `record.json` written last. A stop after the first removal and before the last write left the
person's folder without a `record.json` that parses, and a run again removed it as a Keep that never finished,
though that person was converted: their home held the blank file, and root's kept file holds none of their
enrollments.

**A keep in two phases.** At revert time root writes what it keeps next in full before it changes the person's
folder, and removes it once the folder holds it (`keep_spliced` `:2559-2579`):

| Step | Effect | The folder holds |
|---|---|---|
| 1 | `write_root(RootFile::Next { uid })`, create-only: `/etc/roomler/one-row/<uid>/next.json`, the spliced config's text and its new `record.json` (`NextRecord` `:291-303`) | `record.json`, `config.toml`, `next.json` |
| 2 to 5 | `keep_again` as P2 has it (`:2539-2557`): `record.json` removed, `config.toml` removed, the spliced `config.toml` written, the new `record.json` written | a complete `next.json` throughout |
| 6 | `remove_root(RootFile::Next { uid })` (`put_next` `:2581-2587`) | the new `record.json` and `config.toml` |

So every point of a keep leaves a `record.json` that parses or a complete `next.json`.

**A run again.** `revert_plan` reads `next.json` first (`:3236-3258`, `next_of` `:3179-3208`). One whose record
names the folder's uid and whose config has the sha256 and length that record names is a keep an earlier step 2
began: that person's record is its record, their stored config is its config (`splice_plan` `:3443-3449`), and
step 2 puts it in place before anything else (`revert` `:3882-3897`), whatever `record.json` says. The splice is
then planned as P2 plans it, from root's file as the run reads it then: before step 3 root's file still holds every
moved enrollment, so a credential renewed since the stop is the one given back, and a `next.json` whose credentials
root's file holds gives no new splice. After step 3 no `next.json` is there, and a run again resumes with what step 2
made durable, as P2 has it (M3).

A `next.json` that does not parse, is of another format, names another uid, or does not hold the config its record
names refuses the revert before anything changes, as a `root.json` that does not parse does: it may hold that
person's config in full, so it stays. Its line asks whether a later release wrote it only where this release cannot
read it: for the first two. A folder with neither a `record.json` that parses nor a `next.json` is a Keep that never
finished, removed as before, with #4122's `unfinished_agent`. A conversion never writes `next.json`, so `rekeep` and
a conversion's unfinished Keep are unchanged.

**Its line** (`step_2_unfinished` `:3849-3860`), for a keep or a put-in-place that does not finish:

> keeping casey's config with root's current credentials did not finish (`<why>`): root holds it complete in
> /etc/roomler/one-row/501, in config.toml with its record.json or in next.json, and /etc/roomler/config.toml and the
> config.toml in each person's home are as they were. `sudo roomlerd one-row --revert` again puts next.json in place
> where it is there, gives each half root's credentials as /etc/roomler/config.toml holds them then, and goes on

A put-in-place's line begins `putting casey's config in place from /etc/roomler/one-row/501/next.json did not
finish`. Before P2b the keep's line and the `refresh-legacy` line each said that nothing more had changed, which was
not so once a keep's first removal, or a refresh's write, had run.

**The legacy path** keeps its order. `refresh-legacy` writes `config.toml.pre-one-row` in the person's own process
through `Fs::write`: a temporary file of its own, `fsync`, `rename`, then an `fsync` of the folder
(`one_row_home.rs:2065-2089`, `write_temp` `:1939-1952`). A stop leaves that file with the credentials it held or
with root's current ones, and its line says so (`revert` `:3935-3946`): `casey's config.toml.pre-one-row did not take
root's current credentials (<why>): their own process writes that file in full or not at all, so it holds the
credentials it held or root's current ones`, then the same files as they were and the same run again.

**The switch.** `ROOMLERD_ONE_ROW_SPLICE=0` is read in `revert_main` (`:4174-4176`), before `revert` changes anything,
so a revert that would splice is still refused in full, before anything is put in place. A `next.json` whose
credentials root's file holds changes no credential, and the switch lets that revert through; a credential root
renewed since is a splice, and is refused.

**What the plan says.** `--dry-run` and the plan name each `next.json` that goes in place first (`describe_revert`
`:3658-3665`), and `revert_digest` covers its bytes (`:2206-2209`), so a detached run whose plan reads another
`next.json` changes nothing and says that the Mac changed after the plan was said. The undo is unchanged.

**The Mac host.** `write_root` (`:4652-4689`, the arm `:4656`) takes `Next { uid }` through the arm that checks
`/etc/roomler/one-row` and the uid's folder before the write; its temporary file, `fsync` and link are unchanged.
`remove_records_of` (`:4713-4722`) removes the folder with all it holds, `next.json` included.

**Kill switch:** none of its own. P2's `ROOMLERD_ONE_ROW_SPLICE=0` governs the splice, and P2b changes only the
order in which root writes the records of a splice it makes. Back-out: the PR reverted.

**Cells:** M22 to M28 below.

### Macs converted by an earlier release (P4)

**Root's daemon gives such a Mac its `rekey.json` at its start (P4; as built 2026-12-01, #4744).** In the task
of #4379's sweep and before it, once the daemon has run `CLEAN_RUN_THRESHOLD_SECS` (300 s, `sweep_at_start`,
`agents/roomlerd/src/one_row.rs:5304-5338`), a Mac whose root records show a conversion (`converted_root`,
`:1986-1999`: root's kept file, `root.json` or a uid folder) and that has **no** `rekey.json` gets one
(`existing::at_start`, `agents/roomlerd/src/one_row/existing.rs:67-96`): a `pending` entry with no rotation key for
each moved enrollment that root's records name, by the first rule whose record is there (`named_moved`, `:231-259`):

1. a person's kept config (`/etc/roomler/one-row/<uid>/config.toml`) is there: each of root's `[[orgs]]` entries
   whose enrollment one of them holds, as its primary or in its `[[orgs]]` (the server's host, the tenant and the
   agent id, `same_enrollment`);
2. no person's kept config, and root's kept file is there: each of root's `[[orgs]]` entries that root's kept file
   does not hold, by the server and tenant as the conversion tells it (`held_by`) or by the same enrollment. Root's
   records cannot tell an entry enrolled later from a moved one, and its re-key is one rotation more, with a
   working credential at every step;
3. neither is there: nothing is recorded, and one line says why. Such a Mac is D4's.

Each check below only removes entries (`look`, `existing.rs:115-188`), and each named entry it leaves out gets a line:

- never an entry that is root's primary enrollment, by its server and tenant or by the same enrollment: its re-key
  would retire the token root's primary holds for the same row;
- never one that root's kept file held before the conversion, which a conversion never moves;
- as a conversion records (P3-4), an enrollment whose token's generation does not read gets no entry, and the
  entry's `from_gen` is the generation of the token root's file holds at that start;
- nothing while a `--revert` has begun (a `next.json` in a uid folder, `read_kept`, `existing.rs:200-224`);
- the first rule whose record is there decides, and a later rule is not read.

A `rekey.json` that is there, in any state or form, means the decision was made, so this runs once: every later start
finds it and records nothing, whatever its entries' states. A file it cannot read, a read that fails or a file that
does not parse records nothing, and the line names it; the next start looks again. With
`ROOMLERD_CREDENTIAL_ROTATION=0`, as root's daemon's loops read it once at its start (`app.rs:4836`, passed at
`:5525`), nothing is recorded, and the first start with it on records. That covers a conversion run while it was 0,
which wrote no `rekey.json`.

The record is written under the one-row lock, taken through P3b's seam (`write::Lock`, `OneRowFlock`; `take`,
`existing.rs:312-337`), never through its `Gate` or its switch. While another run holds the lock, the start says so
once and tries again every 5 s; a lock file it cannot use records nothing, with a line, as root's daemon's looks stop
on it too. With the lock held, root's tree is read again, and the write is create-only (`Host::write_root`, which
never goes over a name that is there): a conversion that wrote `rekey.json`, or a `--revert` that ended, while the
start waited leaves nothing to record. A stop of the daemon ends the start at any await, and its one write has none.
From there P3's path takes over: each loop finds its `pending` entry at its next look, within its idle poll (60 s),
and asks once no live work holds it (Q1).

| Root's tree at the gate | What the start records |
|---|---|
| no record of a conversion | nothing, and it says nothing |
| `rekey.json`, in any state or form | nothing: the decision was made |
| a person's kept config | rule 1 |
| root's kept file, and no person's kept config | rule 2 |
| neither | nothing (rule 3): D4 |
| a `next.json`, a file it cannot read, a lock file it cannot use, or `ROOMLERD_CREDENTIAL_ROTATION=0` | nothing; one line says why, and the next start looks again |

The lines go to `/var/log/roomler/one-row.log`, which is opened at the first: one per entry recorded,
`` `<label>`: new credentials pending, recorded in /etc/roomler/one-row/rekey.json at root's daemon's start, as
root's records name it moved: <why> ``, one per named entry left out, and one when nothing is recorded, with why.

An undo removes the `rekey.json` its run wrote (P3-4). Where the undo leaves the Mac one row, the start records its
moved enrollments at the gate of root's daemon's start on the one-row file (M95); where root's file goes back,
root's records name none of root's `[[orgs]]` entries, and nothing is recorded (M96).

It is a start hook rather than a verb because a verb holds only where someone runs it, and the clean-run gate keeps
it off a daemon that is crash-looping. It runs before the sweep, one after the other so their lines do not mix: it
reads only root's own tree and asks the account database nothing, so a sweep that waits for that database never
holds it up.

**The kill switch** `ROOMLERD_ONE_ROW_REKEY_EXISTING=0`, read once at root's daemon's start: nothing is read,
recorded or said, and the daemon's log says once that it is 0.

A Mac whose root records are all gone does not read as converted (`converted_root` is false). One whose records hold
neither root's kept file nor a person's kept config records nothing (rule 3). Both are D4.

### Kill switches

| Phase | Switch | Off means |
|---|---|---|
| P1 | `rc.agent_token_rotation` (`ROOMLER__RC__AGENT_TOKEN_ROTATION`); the route also answers 404 while `rc.token_generation_check` is off | 404 for a first call: devices keep their credentials, keep working, show `rekey_pending` and look again after 12 h; a replay is answered. Nothing of P1c runs: no read at the registration, no check. Nothing of P1d's DERP half runs: no read at a DERP registration, no DERP check, and last-writer-wins as before; with no commit, the hook never runs. Nothing of P1e runs: no work starts, and a replay is answered at once, as before; no floor is stored or pushed, so no regional relay holds a live set, and a re-registration there is last-writer-wins, as before (a floor a relay already holds lasts to its `until`). On by default since P1f: `ROOMLER__RC__AGENT_TOKEN_ROTATION=false` in the deployment is the fleet-wide kill switch (D5) |
| P2 | `ROOMLERD_ONE_ROW_SPLICE=0` | a revert refuses a person whose credentials differ, and never puts the kept ones back (fails closed) |
| P3 | `ROOMLERD_CREDENTIAL_ROTATION=0`, read once at root's daemon's start | no first request; the entries stay recorded and visible (`Status` reads `rekey_pending`), and a `requested` one is asked again with its key; a key order runs at once; a conversion writes no `rekey.json`; a start records none (P4); the first start with it on records what a conversion made while it was 0 moved. `--revert`'s `moot` write reads no switch |
| P3b | `ROOMLERD_ONE_ROW_WRITE_LOCK=0`, read once at root's daemon's start and once a root verb | root's daemon writes its config under its own write lock alone, as before P3b, and a root verb takes no lock and marks nothing in `rekey.json`; a read of the config still writes nothing |
| P4 | `ROOMLERD_ONE_ROW_REKEY_EXISTING=0`, read once at root's daemon's start | nothing is read, recorded or said at start; the daemon's log says once that it is 0 |

### Tests

Each cell fails on master before its PR and passes on it, except M6, M16, M26 and M59, which pass on master too: M6,
M16 and M26 pin what the design rests on, and M59 is M58's control (P3-4), failing a change that gives every 404 the
renewal's interval. T1's P1b half, T14, T18, T22, T32 and T36 pass on master too. FR-103's check already answers
401 to a token of G once the row is at G+1 (run [46001191285](https://github.com/gjovanov/roomler-ai/actions/runs/46001191285),
at P1b's cells), and T14 and T18 pin that with the switch off nothing changes. T15, T16 and T17 fail on P1b's code,
before P1c's change (runs [46069840160](https://github.com/gjovanov/roomler-ai/actions/runs/46069840160) and
[46069840296](https://github.com/gjovanov/roomler-ai/actions/runs/46069840296), at P1c's cells). T4's DERP half, T5,
T19 and T21 fail on P1c's code, before P1d's change (run
[46099851938](https://github.com/gjovanov/roomler-ai/actions/runs/46099851938), at P1d's cells), and so do T10, T20
and T23 (run [46099851946](https://github.com/gjovanov/roomler-ai/actions/runs/46099851946)); T22 passes there, and
pins that with the switch off nothing of P1d's DERP half runs. T24 and T25 fail on P1d's code, before P1e-1's change
(run [46121321620](https://github.com/gjovanov/roomler-ai/actions/runs/46121321620), at P1e-1's cells), and T6's
P1e part pins that with the switch off an answer asked again is given at once. T26 to T29 fail on the relay's code,
before P1e-2 changes it (run [46134786508](https://github.com/gjovanov/roomler-ai/actions/runs/46134786508), at
P1e-2's first commit, the ticket's claim), and so do T30 (run
[46126563806](https://github.com/gjovanov/roomler-ai/actions/runs/46126563806)) and T31 (run
[46126563740](https://github.com/gjovanov/roomler-ai/actions/runs/46126563740)), at P1e-2's cells; T32 passes there,
and pins that with the switch off no relay is told a floor. T33 to T35 fail on master before P1f's change, by their
assertion, `(false, true)` against `(true, true)` (natively, at P1f's cells), and T36, their control, passes there:
the variable set to `false` turns the rotation off. The names state the property.

**Server (P1).** The integration cells run in `.github/workflows/integration-tests.yml`, job `integration`, step
"Run the suite" (`:288`). A PR fires that lane only through its path filter (`:44-59`), which lists
`crates/tests/**` and neither `crates/modules/**` nor `crates/core/**`, so each P1 PR carries its cells in
`crates/tests`. Each cell starts its servers with the switch on, except a server that shows the switch off (T6,
T14, T18, T22, T32).

| # | Cell | Phase | Asserts |
|---|---|---|---|
| T1 | `a_rotation_issues_the_next_generation` | P1a, P1b | rotate: the new token's `gen` claim and the row are at G+1, and an HTTP route answers 401 to a token of G (P1a). The agent socket's upgrade and a DERP dial admit the new token and answer 401 to one of G, and a renewal with the token of G after the commit is refused (P1b; FR-103's assertions, `crates/tests/src/token_renewal_tests.rs:239-250`) |
| T2 | `a_lost_answer_is_recovered_with_the_rotation_key` | P1a | rotate, then ask again with the same token and key: 200 at G+1, and nothing else changes. With another key: 401 |
| T3 | `one_rotation_per_generation` | P1a | one rotation per generation: the conditional update commits once at G, and the row ends at G+1 |
| T4 | `a_rotation_ends_the_connections_of_earlier_generations`, and its DERP half `a_rotation_ends_the_derp_registrations_of_earlier_generations` | P1b, P1d | an agent socket (P1b) and a DERP registration (P1d) open at G, then rotate: each ends within 5 s. With two servers, a socket or a registration on B ends when A rotates. A socket or a registration opened at G+1 survives a late event |
| T5 | `a_rotation_takes_the_node_offline_and_orders_a_key` | P1d | a joined node, then rotate: the node is Offline, a peer's netmap marks it unreachable, and the row carries the server's `credential_rotation` order (the zero `requested_by`), naming the key the device held, queued (no `delivered_at`), and handed to the device's connection at G+1 with its `request_id` |
| T6 | `rotation_is_unsupported_while_switched_off` | P1a | `rc.agent_token_rotation=false`: a first call is answered 404 and the audit row says `unsupported`, while a replay of a rotation made before is answered 200, at once also when its record carries no mark of its work's end (P1e); `rc.token_generation_check=false`: 404 |
| T7 | `a_removed_or_quarantined_row_does_not_rotate` | P1a | a tombstoned row: 401; a quarantined row: 401; the generation unchanged |
| T8 | `the_composition_includes_the_rotate_route` | P1a | the composition gate (`crates/tests/fixtures/composition.baseline.json`) |
| T13 | `a_second_rotation_within_the_hour_waits` | P1a | rotate, then a first call with the new token within the hour: 429, the audit row says `rate_limited`, and the generation is unchanged; a replay of the first rotation is answered 200; with the row's `token_rotation.at` set back by more than an hour, the second rotation commits |
| T14 | `a_rotation_switched_off_ends_no_connection` | P1b | `rc.agent_token_rotation=false`: a first call's 404 ends nothing, on the pod it reached or on another, and keeps no floor (a second socket of the same generation registers) |
| T15 | `a_registration_admits_only_the_current_generation` | P1c | two sockets upgraded at G, then a rotation to G+1 on a pod without Redis, and a floor of 1 s on the sockets' pod (`Hub::end_below_generation_for`) that ends before their hellos. A socket of G+1 registers. The first G socket's hello is then refused: it closes with no goodbye, and the socket of G+1 stays served and hears nothing. With the G+1 socket closed, the second G socket's hello is refused too, and no entry is left |
| T17 | `every_pod_ends_an_entry_below_its_rows_generation` | P1c | a socket registered at G on a pod whose check runs every 5 s, then a rotation to G+1 on a pod without Redis, so the control event reaches no other pod: the socket closes with no goodbye within 10 s. A socket of G+1 then stays served through two periods |
| T18 | `a_pod_switched_off_ends_and_refuses_nothing_new` | P1c | T14's extension: on a pod with `rc.agent_token_rotation=false`, beside a rotation committed on a pod with it on, nothing of P1c runs. In T15's and T17's setups the pod refuses nothing new and ends nothing new through two periods, and a registration replaces the entry as it always has (`replaced_by_newer_connection`) |
| T19 | `a_derp_registration_admits_only_the_current_generation` | P1d | T15 for DERP: two DERP sockets upgraded at G, then a rotation to G+1 on a pod without Redis, and a floor of 1 s on the sockets' pod (`DerpGenerations::end_below_generation_for`), so the registration's read decides. A registration of G+1 is made and relays. The first G socket's registration frame is refused: it closes, and the registration of G+1 stays in place and relays both ways. With it closed, the second G socket's frame is refused too, and the key stays unregistered |
| T21 | `every_pod_ends_a_derp_registration_below_its_rows_generation` | P1d | T17 for DERP: a registration at G on a pod whose check runs every 5 s, then a rotation to G+1 on a pod without Redis: the socket closes within 10 s and the key is unregistered. A registration of G+1 then stays through two periods |
| T22 | `a_pod_switched_off_ends_and_refuses_no_derp_registration` | P1d | T18 for DERP: on a pod with `rc.agent_token_rotation=false`, beside rotations committed on a pod with it on, nothing of P1d's DERP half runs. In T19's setup the pod refuses no registration, and last-writer-wins as before; in T21's setup the pod ends no registration through two periods |
| T24 | `the_work_a_commit_starts_runs_to_its_end_when_the_request_drops` | P1e | two servers; the device's socket and its overlay join on the second (on the first without Redis). The seam (`rotation_work::CommitSeam`) holds the work right after the commit, the client closes its connection, and the seam lets the work go on: the `first` row, the node Offline, the `credential_rotation` order queued, and the device's socket on the second server ended by the control event |
| T25 | `an_answer_asked_again_waits_for_the_work_of_its_commit` | P1e | with the work held at the seam, an answer asked again with the same token and key waits, on the pod that committed and on another server, and is given at G+1 once the work has run, after the `first` row. With the work held past `REPLAY_WAIT_SECS`, an answer asked again on either pod is given at G+1 within the bound |
| T31 | `the_commit_pushes_the_floor_to_every_relay_before_it_answers` | P1e | a stand-in regional relay whose `/stats` reports `floors`, polled once a minute: when the route's answer arrives, the relay has been pushed a set that verifies with the ticket key's public half and names the device's key at G+1, until at least the request's time plus `DERP_TICKET_TTL` and `DERP_TICKET_LEEWAY_SECS`. A ticket minted to the device's control socket at G+1 carries G+1 |
| T32 | `with_the_switch_off_no_relay_is_told_a_floor` | P1e | the control: a server with `rc.agent_token_rotation=false` and a ticket key, and a stand-in relay whose `/stats` reports `floors`, polled every second: the relay is pushed no floor set through three polls |

| # | Cell | Phase | Asserts | Lane, step |
|---|---|---|---|---|
| T9 | `rotation_admission` | P1a | the admission's truth table: the claim's generation against the row's, the last rotation's generation and key hash, and `exp` | `ci.yml` job `rust-unit`, "Run fleet module unit tests" (`:542-543`) |
| T10 | `credential_rotation_hook_runs_leave_then_order` | P1d, P1e | the hook's effects in order, against a stand-in state: the node offline, the DERP end at the new generation, the regional relays' floor at it (P1e), the order; a rate-limited order is placed once more later and is not the hook's error; an order that cannot be written is, after the other effects ran | `rust-unit`, "Run the remaining crates' unit tests" (`:568-577`, `-p roomler-ai-mod-network`) |
| T20 | `the_derp_registry_keeps_the_registration_of_the_higher_generation` | P1d | T16 for DERP (`DerpGenerations::admit`): with the rotation on, a registration below the one in place for its key is refused (`BelowGeneration`) and the one in place stays, its cancel unfired; an equal and a higher generation replace it; two registrations of two generations at once leave the higher one in place, 500 times; with the rotation off, last-writer-wins as before | "Run the remaining crates' unit tests" |
| T23 | `the_derp_registry_admits_nothing_below_an_ended_generation` | P1d | T12 for DERP: after an end, a registration below its generation is refused and writes nothing; before it, the end closes it by its cancel, also once a newer registration took its key; a registration at the end's generation is admitted either way and the end leaves it alone; the end is the agent's and the tenant's | "Run the remaining crates' unit tests" |
| T11 | `a_rotated_generation_is_refused_with_its_own_reason` | P1a | `generation_refusal`: below a generation a rotation made, the rotation's text; below one a removal made, the removal's; equal, none; the switch off, none | "Run fleet module unit tests" |
| T12 | `the_hub_admits_no_connection_below_a_rotated_generation` | P1b | a registration below the pod's floor is refused, and the sweep ends the entries below the floor and keeps one at it, in either order of sweep and registration | "Run fleet module unit tests" |
| T16 | `the_hub_keeps_the_entry_of_the_higher_generation` | P1c | with the rotation on, a registration below the entry it would replace is refused (`BelowFloor`) and the entry stays, its cancel unfired; a higher generation replaces a lower one; a registration of each of two generations at once leaves the higher one's entry, 500 times; with the rotation off, a registration is admitted as before P1c | "Run fleet module unit tests" |
| T26 | `a_relay_refuses_a_ticket_below_its_floor` | P1e | a ticket below its key's floor is refused and writes nothing: the registration in place stays and keeps relaying. A ticket at or above the floor is admitted. A ticket without the generation is admitted for a key with no floor, and refused for a key with one | `rust-unit`, "Run the PoP relay's tests" (`:598-599`, `-p derp-relay --bins`) |
| T27 | `a_relay_ends_a_registration_below_a_floor_that_arrives` | P1e | a floor that arrives ends each live connection below it through the socket's own close: the registration in place, and a connection whose registration a newer one replaced; the ended registration leaves the registry. The registration at the floor stays and relays, and a new one at the floor is admitted | "Run the PoP relay's tests" |
| T28 | `a_relay_keeps_the_registration_of_the_higher_generation` | P1e | T20 for a regional relay: while it holds a floor set, two registrations of one key at two generations at once leave the higher one in place, 500 times; once it hears a probe, every later probe reaches it and none reaches the lower one | "Run the PoP relay's tests" |
| T29 | `a_relays_floors_only_rise_and_last_until_their_tickets_end` | P1e | an older set with a lower floor, the same set again and a set without the key lower no floor; a floor holds to its `until` and is dropped past it; a relay that restarts holds its floors from `DERP_FLOORS_FILE` before any push, and admits a ticket at the floor | "Run the PoP relay's tests" |
| T30 | `a_ticket_carries_its_generation_and_an_old_relay_still_verifies_it` | P1e | a ticket minted at a generation carries it as the claim `gen`, and it round-trips; the claims as a relay before P1e decodes them, without the field, decode such a ticket; a ticket minted without the generation decodes with none | "Run the remaining crates' unit tests" (`-p roomler-ai-remote-control`) |
| T33 | `the_rotation_is_on_in_the_struct_default` | P1f | `RcSettings::default()`: `agent_token_rotation` and `token_generation_check` are both on | "Run the remaining crates' unit tests" (`-p roomler-ai-config`) |
| T34 | `the_loader_with_no_source_turns_the_rotation_on` | P1f | the loader's own defaults, with no file and no variable: both on | "Run the remaining crates' unit tests" |
| T35 | `a_section_that_omits_the_rotation_turns_it_on` | P1f | an `[rc]` section that names only the keys with no serde default, and so omits the switch: both on, by the field's own default | "Run the remaining crates' unit tests" |
| T36 | `the_variable_set_to_false_turns_the_rotation_off` | P1f | the control and the kill switch: the loader's defaults with `ROOMLER__RC__AGENT_TOKEN_ROTATION=false` from the environment turn the rotation off and leave the generation check on | "Run the remaining crates' unit tests" |

**Device (P2 to P4).** These cells use the conversion's `Host` trait and its fake (`one_row.rs:1695-1756`, the fake
at `:4465`) and record the order of the effects. They compile on every platform, and they hand in keys rather than
depend on the key mint, which a build without an overlay feature does not have
(`agents/roomlerd/src/key_rotation.rs:19-29`).

The lanes: `one_row::` and `one_row_home::` run on macOS in `macos-overlay-check`, step "cargo check + test the
agent's Mac-only units" (`.github/workflows/ci.yml:1686-1689`, whose filter lists both), on Linux in `rust-agent`,
step "Test agent under vp9-444" (`:682`), and on Windows in `windows-agent-sessions`, step "Agent unit tests on
Windows (the whole --lib suite)" (`:2160-2164`). A new module (`credential_rotation::`) runs in the whole-`--lib`
steps on Linux and Windows, and joins the macOS step's filter (`:1689`) in the same PR. P3-3's `key_order::` does
the same, with `signaling::key_order_tests::` and M16's `remote_config::tests::a_key_order_changes_an_overlay_off_orgs_entry`.

P3b's cells run in the full `--lib` steps on Linux and Windows. On macOS the step's filter already lists the modules
of most of them: `one_row::` (the gate, the start's writes, the root verbs and the revert's count),
`app::config_at_start::` (the start's restore) and `signaling::key_order_tests::` (M62). The others (the push, the
renewal, the join, the local changes, the reads, the marks) run on Linux and Windows only, each through the lock's
stand-in (`one_row::write::testing`), and M68's agent-core half runs in `rust-unit`, "Run the remaining crates' unit
tests" (`:568-577`, `-p roomler-node-core`). One cell takes a Mac's real `flock` and runs on macOS only: M42's
`on_a_mac_a_take_holds_the_lock_until_its_permit_drops`. M81's four cells make files and a link in a temp folder
and are `cfg(unix)`: they run on Linux and macOS, and not on Windows.

P4's cells are in `one_row::`'s tests and run in all three lanes: on macOS in the step whose filter already lists
`one_row::`, and in the full `--lib` steps on Linux and Windows.

M1 to M5, and M4's part in the child, fail at P2's cells, before its change, by their assertions in all three lanes
(run [46181048983](https://github.com/gjovanov/roomler-ai/actions/runs/46181048983): Linux
[job 141100519778](https://github.com/gjovanov/roomler-ai/actions/runs/46181048983/job/141100519778), macOS
[job 141100519744](https://github.com/gjovanov/roomler-ai/actions/runs/46181048983/job/141100519744), Windows
[job 141100519895](https://github.com/gjovanov/roomler-ai/actions/runs/46181048983/job/141100519895)); M6 passes
there, as on master.

M22 to M25 fail at P2b's cells, before its change, by their assertions in all three lanes (run
[46233476232](https://github.com/gjovanov/roomler-ai/actions/runs/46233476232): Linux
[job 141255595868](https://github.com/gjovanov/roomler-ai/actions/runs/46233476232/job/141255595868), macOS
[job 141255595863](https://github.com/gjovanov/roomler-ai/actions/runs/46233476232/job/141255595863), Windows
[job 141255595872](https://github.com/gjovanov/roomler-ai/actions/runs/46233476232/job/141255595872)); M26 passes
there, as on P2's code. M27 and M28 come with the change, since `RootFile::Next` is new in it. These cells stop or
fail the run at its n-th effect that may change something, through a fault knob in the fake (`Fake::fault_at`).

M19 and M29 to M34 fail at P3-1's cells, before its change, by their assertions in all three lanes (run
[46242756362](https://github.com/gjovanov/roomler-ai/actions/runs/46242756362): Linux
[job 141286667044](https://github.com/gjovanov/roomler-ai/actions/runs/46242756362/job/141286667044), macOS
[job 141286667082](https://github.com/gjovanov/roomler-ai/actions/runs/46242756362/job/141286667082), Windows
[job 141286667079](https://github.com/gjovanov/roomler-ai/actions/runs/46242756362/job/141286667079)). M35 comes
with the change, since `InstanceLock::keep_mode` is new in it, and runs on macOS only, in `instance_lock.rs`'s tests.
The change also extends `root_path_maps_into_root_trees_only` to `rekey.json`. A row marked P3-1 to P3-4 names the
PR of P3 that brings its cell.

M9 to M13, M17, M18's P3-2 part, M36 to M38 and M40 fail at P3-2's cells, before its change, by their assertions in
all three lanes (run [46292844588](https://github.com/gjovanov/roomler-ai/actions/runs/46292844588): Linux
[job 141441088147](https://github.com/gjovanov/roomler-ai/actions/runs/46292844588/job/141441088147), macOS
[job 141441088136](https://github.com/gjovanov/roomler-ai/actions/runs/46292844588/job/141441088136), Windows
[job 141441088154](https://github.com/gjovanov/roomler-ai/actions/runs/46292844588/job/141441088154)). M15 comes with the
change, since `OrgStatus.credentials` is new in it. These cells stop or fail a look at its n-th effect that may change
something (a write of `rekey.json`, the request, the save) through a fault knob of the same kind
(`credential_rotation::testing::Log::fault_at`); time runs on tokio's paused clock, and the server is a stand-in for
the HTTP client.

M7, M8, M14, M39, M50 to M57 and M58 fail at P3-4's cells, before its change, by their assertions in all three lanes
(run [46469262199](https://github.com/gjovanov/roomler-ai/actions/runs/46469262199): Linux
[job 142026993214](https://github.com/gjovanov/roomler-ai/actions/runs/46469262199/job/142026993214), macOS
[job 142026993319](https://github.com/gjovanov/roomler-ai/actions/runs/46469262199/job/142026993319), Windows
[job 142026993392](https://github.com/gjovanov/roomler-ai/actions/runs/46469262199/job/142026993392)). They run the conversion as
the command does, the one-row lock included (`convert_main`), on the stand-in Mac of `one_row.rs`'s tests: a stop
or an error at each effect through its fault knob (`fault_at`), the wait on its clock, and, once the run has let
go of the lock, root's daemon's looks and `Status`'s `credentials` through knobs of their own. M56 runs P3-2's own
look (`credential_rotation::before_connect`) on the record the conversion wrote, with
`credential_rotation::testing`'s stand-in server. M58 and M59 run P3-2's look on that stand-in server with the
clock paused, as P3-2's cells do; M59 and M13 pass at P3-4's cells and on its change, as M58's controls.

M41, M42 and M60 to M83 fail at P3b's cells, before its change, by their assertions, each in the lanes that run it,
M81's control aside (run [46532945881](https://github.com/gjovanov/roomler-ai/actions/runs/46532945881): Linux
[job 142251509200](https://github.com/gjovanov/roomler-ai/actions/runs/46532945881/job/142251509200), macOS
[job 142251509042](https://github.com/gjovanov/roomler-ai/actions/runs/46532945881/job/142251509042), Windows
[job 142251509415](https://github.com/gjovanov/roomler-ai/actions/runs/46532945881/job/142251509415), Rust unit tests
[job 142251508928](https://github.com/gjovanov/roomler-ai/actions/runs/46532945881/job/142251508928)). The cells bring
P3b's interfaces with each one still doing what the base does, so they compile before the change. M81's control,
`another_file_in_roots_folder_does_not_name_it`, passes at the cells as on the change: there root's file is named
only as written, as the base's take names it. M42 pins what the
design rests on: the look's save took no lock of its own before P3b either, and at the cells M42 fails only because
their gate takes nothing. The daemon's cells run its writers against a stand-in of the lock that counts its opens and
can be held by another run or be unusable (`one_row::write::testing`), on tokio's paused clock where a wait is timed;
the root verbs' cells run a verb's one write with a stand-in `rekey.json`.

M20, M21 and M84 to M96 fail at P4's cells, before its change, by their assertions in all three lanes (run
[46580093202](https://github.com/gjovanov/roomler-ai/actions/runs/46580093202): Linux
[job 142412182400](https://github.com/gjovanov/roomler-ai/actions/runs/46580093202/job/142412182400), macOS
[job 142412182320](https://github.com/gjovanov/roomler-ai/actions/runs/46580093202/job/142412182320), Windows
[job 142412182325](https://github.com/gjovanov/roomler-ai/actions/runs/46580093202/job/142412182325)). The cells bring
`one_row::existing` with a start that records nothing, so they compile before the change. They run the start on the
stand-in Mac of `one_row.rs`'s tests, with the lock's stand-in (`one_row::write::testing`) and on tokio's paused
clock; the stand-in Mac counts its reads, can fail a read or the listing of the uid folders, and can change root's
tree as another run would while that run holds the lock. M90 runs P3-2's own look
(`credential_rotation::before_connect`) on the record the start wrote, with `credential_rotation::testing`'s stand-in
server. M95 and M96 run the conversion as the command does, the one-row lock included (`convert_main`), up to its
undo, then the start.

| # | Cell | Phase | Asserts |
|---|---|---|---|
| M1 | `splice_gives_the_restored_half_roots_current_credentials` | P2 | a primary and two `[[orgs]]` entries, one of them not root's (left alone); every other field byte-identical |
| M2 | `a_revert_gives_each_person_roots_current_credentials` | P2 | root's moved entry differs from the kept one: after the revert, the person's file holds root's credentials, and `rekeep` (`record.json` last) comes before root's kept file is written |
| M3 | `a_revert_that_stops_after_the_splice_resumes_with_it` | P2 | a failure after `rekeep`, then a second revert: the person gets the spliced credentials |
| M4 | `a_legacy_revert_refreshes_the_kept_file_before_roots_kept_goes_back` | P2 | a conversion by an earlier release: `refresh-legacy`, with its map on stdin, comes before root's kept file; the child changes only the credential fields of matching identities (its own cell in `one_row_home.rs`'s tests, `refresh_legacy_changes_only_the_credentials_of_the_enrollments_named`) |
| M5 | `the_splice_switch_off_refuses_rather_than_restores_other_credentials` | P2 | the switch off with differing credentials: the revert is refused before anything changes, its line names the person, the label and the remedy, and nothing is written; with the switch on, the same Mac reverts with root's credentials |
| M6 | `the_undo_restores_the_credentials_root_holds` | P2 | the verify fails and the undo runs: the person gets the splice of root's file as the undo read it, which is the kept bytes (green on master; it pins the order) |
| M7 | `a_conversion_records_each_moved_enrollment_before_roots_file` | P3-4 | two people, each with a primary and an `[[orgs]]` entry: `rekey.json` lists the four moved labels as `pending`, each named as root's file names it after the move (a moved primary after its server), with its token's generation and no rotation key, written before `save_root`; root's own enrollments are never in it |
| M8 | `an_undone_conversion_leaves_nothing_to_rekey` | P3-4 | the verify fails and the undo runs: no `rekey.json` remains, though the run wrote one |
| M9 | `the_rekey_waits_for_the_one_row_lock` | P3-2 | the lock held: no request; free: one request (a stand-in for the HTTP client, as `token_renewal.rs`'s tests make one) |
| M10 | `the_rotation_key_is_kept_before_the_request` | P3-2 | `requested` with its key, then the request, then the save, then `done` with the key dropped, then the slot |
| M11 | `a_lost_answer_is_asked_again_with_the_same_key` | P3-2 | the first request fails after the commit; the next look sends the same key, gets G+1 and saves it |
| M12 | `a_refused_rotation_is_recorded_and_the_enrollment_keeps_running` | P3-2 | 401: `refused`, `Status` reads `rekey_refused`, and the loop goes on |
| M13 | `a_server_that_does_not_rotate_now_leaves_the_rekey_pending` | P3-2 | a 429 or a 400 to the first request with a new key: the entry goes back to `pending`, its key dropped, and `Status` reads `rekey_pending`; neither a reconnect nor a request before the retry period, and the reconnect after it. P3-4: a 404 is M58's, and this is its control, the retry period standing for these two |
| M14 | `the_report_names_new_credentials` | P3-4 | the description and the report name new credentials for each moved label; after the wait, in place once root's daemon has them, and where they are pending (live work holds the re-key, or the server has not given them, a 404 among its answers), that they come once the server gives them and once that work ends, never that they are in place |
| M15 | `status_carries_each_enrollments_credentials_state` | P3-2 | `crates/localapi`: the field round-trips, and an older peer's answer reads "not reported" (lanes: `rust-unit` "Run the remaining crates' unit tests", `-p roomler-localapi`; macOS "cargo test the LocalAPI on a real Mac (#3736)", `ci.yml:1720-1721`) |
| M16 | `a_key_order_changes_an_overlay_off_orgs_entry` | P3-3 | `rotate_overlay_key` on an `[[orgs]]` entry whose overlay is off, the secret handed in: the epoch +1, saved; the primary and the other entry as they were (`remote_config::tests::`). It pins what P3 rests on |
| M17 | `a_renewed_token_of_the_same_generation_leaves_the_rekey_pending` | P3-2 | root's file holds a renewed token at `from_gen`: the entry stays `pending`. A token above `from_gen`: `done`. A renewal saved between the request and the save does not keep the new generation's token out of the file |
| M18 | `a_rekey_waits_while_the_entry_holds_a_session` | P3-2, P3-3 | live work on the entry as FR-156 counts it (a remote-control session, an SSH connection, a tunnel flow, an exec run or a transfer): no planned reconnect and no request. A natural reconnect with a session kept connects with the current token. With none, the re-key runs. A `requested` entry with live work asks again only after its token is refused. A key order that finds live work is carried out, while the entry's overlay is off, when that work ends; with the overlay on, at once (P3-3, `signaling::key_order_tests::`: with the overlay off, each of the five kinds keeps the order, nothing sent and nothing saved, and with none left it is carried out). The two cells read the same five kinds (`credential_rotation::testing::each_kind_of_live_work`) |
| M19 | `a_revert_waits_for_a_rekey_in_flight` | P3-1 | an entry `requested`, alone or beside a `done` one: the revert writes nothing, names that label and no other with `roomler status`, and exits with an error. `pending`, `done`, `refused` or `moot`: the revert runs, and `rekey.json` goes with root's records |
| M20 | `a_mac_converted_earlier_records_its_moved_enrollments_once` | P4 | records exist and `rekey.json` does not: at the clean-run gate, one `pending` entry for each moved label, with no rotation key, from the generation root's file holds, by rule 1 (a person's kept config) and by rule 2 (root's kept file alone; rule 3 records nothing, M87), never root's primary nor an `[[orgs]]` entry of root's own; one write, under the one-row lock; one line per label. A second start changes nothing, and neither does one after the entries are `done` or `moot` |
| M21 | `the_existing_mac_switch_off_records_nothing` | P4 | `ROOMLERD_ONE_ROW_REKEY_EXISTING=0`: nothing is read, no lock is opened, nothing is said or waited for, and no `rekey.json`; with the switch on, the same Mac records |
| M22 | `a_revert_stopped_at_any_point_of_its_step_2_is_finished_by_a_run_again` | P2b | two people whose moved enrollments root renewed; a stop, then an error, at each effect of the run in turn, up to the first give-back: the plan read after it removes no folder of theirs and its `--dry-run` writes nothing, and the run again gives each person root's current credentials and the rest of their config as kept, and leaves every file as a run that never stopped leaves it |
| M23 | `a_run_again_before_roots_kept_file_goes_back_gives_the_credentials_root_holds_then` | P2b | a stop at each effect up to root's kept file, then a newer credential in root's file: the run again gives the newer one |
| M24 | `the_line_of_a_step_2_that_does_not_finish_says_what_is_left` | P2b | an error at each effect of step 2, in a first run and in a run again after a stop at each effect of the first, and a `refresh-legacy` that refuses, fails after it wrote, or does not start: the line says where root holds the person's config, that root's file and the `config.toml` in each person's home are as they were, and what a run again does; never "nothing more has changed" |
| M25 | `the_splice_switch_off_after_a_stop_refuses_a_new_splice_and_lets_through_what_was_kept` | P2b | after a stop at each effect, the switch off: a credential root renewed since is refused before anything changes, the line naming the person, the label and the remedy, and the switch on gives it; with root's file as the stop left it, a run that splices nothing goes through and gives root's current credentials |
| M26 | `a_legacy_revert_stopped_at_any_point_of_its_step_2_is_finished_by_a_run_again` | P2b | a conversion by an earlier release: a stop and an error at each effect up to the first give-back, and a `refresh-legacy` that stops or fails after it wrote: the run again gives root's current credentials and every file as a run that never stopped leaves it (green on P2's code: it pins the order P2b rests on) |
| M27 | `the_plan_says_the_next_json_it_puts_in_place_first` | P2b | after a stop inside a keep: the plan names the `next.json` that goes in place first, before root's kept file, and the run says it put it in place |
| M28 | `a_next_json_that_does_not_hold_its_config_refuses_the_revert_and_stays` | P2b | a `next.json` that does not parse, is of another format, names another uid, or does not hold the config its record names, with `record.json` beside it or not: the revert is refused before anything changes, the line names the file, asks whether a later release wrote it only for the first two, and the file stays |
| M29 | `a_revert_refuses_a_rekey_record_it_cannot_read` | P3-1 | not JSON, a later `v`, an unknown field, an unknown state: the revert is refused, its line naming the file and that nothing has changed; it writes nothing, and every file is as it was |
| M30 | `a_revert_removes_the_rekey_record_after_roots_other_records` | P3-1 | a stop at each removal at the revert's end: while `root.json`, root's kept file or a uid folder is there, `rekey.json` is there; the run after removes them all, and `rekey.json` is the last removal. A person not given back keeps `root.json` and `rekey.json` |
| M31 | `a_run_again_names_the_rekey_record_among_the_leftovers` | P3-1 | `rekey.json` alone, or beside root's records: the conversion is refused naming it and writes nothing; alone, `--revert` removes it |
| M32 | `the_conversion_and_the_revert_hold_the_one_row_lock` | P3-1 | taken before the first effect and let go after the last; held elsewhere for 10 s, the conversion waits and goes on; held past `LOCK_WITHIN` (60 s), the conversion and the revert are refused naming the lock, with nothing written; a `--dry-run` takes none and never waits |
| M33 | `the_records_listing_takes_rekey_json_for_a_record` | P3-1 | `rekey.json` and `root.json` are records; `.rekey.json.tmp`, a file named like a uid and a folder `0501` are strays; a folder `501` is a uid |
| M34 | `a_rotation_key_never_shows_in_debug` | P3-1 | no `Debug` of the record, of an entry or of the key shows the key |
| M35 | `a_lock_file_found_with_another_mode_is_made_600` | P3-1 | `instance_lock.rs`'s tests, on macOS only: a lock file of this uid found at mode 644 is taken as it is, then made 600 through the descriptor the lock checked, and stays 600 |
| M36 | `a_first_request_waits_for_the_renewal_and_a_replay_does_not` | P3-2 | a `pending` entry whose token is due for renewal: no request while it is due, and the look after the renewal asks with a new key and the renewed token. A `requested` entry whose token is past the renewal point asks again with its own key, and no new key is minted |
| M37 | `an_answer_that_may_have_committed_keeps_the_entry_requested` | P3-2 | no answer (a timeout, a reset), a 5xx, a 403, a proxy's 502 or 504, a 2xx whose body does not parse, or a 2xx whose token is not of a later generation: the entry stays `requested` with its key. A 429 to a request after an unanswered one with the same key: `requested`, with that key. A connect attempt before the retry period asks again with the same key |
| M38 | `a_revert_begun_is_followed_by_no_request` | P3-2 | a revert stopped right after its first effect (each `pending` entry `moot`), then root's daemon's look, with the switch off and on: no request; stopped at each later point: no request; stopped before that first effect: nothing changed, and the look asks. The revert reads no switch: with no `rekey.json`, as a conversion run with the switch off leaves none, it writes none |
| M39 | `a_conversion_with_the_switch_off_writes_no_rekey_record` | P3-4 | `ROOMLERD_CREDENTIAL_ROTATION=0`: no `rekey.json`, and the conversion's calls, files and lines are those of the same conversion with the switch on, less the record and its write, the wait's reads and the lines of new credentials |
| M40 | `with_the_switch_off_no_first_request_is_made_and_a_requested_entry_is_asked` | P3-2 | `ROOMLERD_CREDENTIAL_ROTATION=0`: a `pending` entry makes no request and plans no reconnect, stays recorded and `Status` reads `rekey_pending`; a `requested` one is asked again with its key, and finishes |
| M41 | `every_root_config_write_takes_the_one_row_lock` | P3b | a source scan of `agents/roomlerd/src` outside its tests: every save and every load of the config is a listed site, each with how it takes its permit or why it needs none: the daemon's writers (`remote_config.rs`, `localapi_state.rs`, the routes, the join, the start and its settle, the clean run, the stop, a deliberate end) under a permit from their entry point, the root verbs under theirs, every read through the load that writes nothing. A call added, moved or removed turns it red until it is listed |
| M42 | `a_save_inside_the_look_takes_no_second_lock`, with `one_row::write::tests::a_take_holds_the_lock_until_its_permit_drops` and, on macOS only, `on_a_mac_a_take_holds_the_lock_until_its_permit_drops` | P3b | the look's save of the rotated token, inside the look's hold: the lock is taken once and let go once, and the save lands under the config write lock alone. A take holds the lock until its permit drops, and a second take in the same process is refused meanwhile, as another run's is; on a Mac, through the real `flock` on a file of the test's |
| M43 | `a_key_order_runs_at_once_with_the_switch_off` | P3-3 | with the switch off, or on a loop P3-3 does not cover, under live work with the overlay off: the order runs at once. The same entry with the switch on waits. The gate (`key_order::tests::a_key_order_waits_only_on_the_orgs_entries_of_roots_daemon_on_a_mac`): only root's daemon on a Mac with the switch on keeps an order (P3-2's `carries_rekey` and `Settings.enabled`), and each loop's handle is its own |
| M44 | `a_kept_key_order_is_saved_before_it_is_reported` | P3-3 | a kept order carried out: when its `rotated` report is read, the file holds the new key and epoch. A kept order whose save fails: one `failed` report, the file as it was, nothing kept and nothing answered again |
| M45 | `a_second_key_order_replaces_the_kept_one` | P3-3 | X kept, then Y under live work: Y is kept and nothing is sent; with no work left, the look carries out Y alone. Y arriving once the work has ended runs at once, and nothing stays kept |
| M46 | `a_kept_key_order_is_carried_out_on_a_later_connection` | P3-3 | X kept on one connection; on the next (a new outbound), a delivery of X under live work stays kept, and the look with no work left carries X out there. A new loop's handle keeps nothing. The look (`key_order::tests::a_kept_key_order_is_looked_at_every_ten_seconds`, on tokio's paused clock): first at 10 s, then every 10 s |
| M47 | `a_kept_key_order_stays_on_the_row` | P3-3 | while kept, the device has sent no report, so the server's `should_redeliver` delivers the order again 120 s after its delivery and not before, `order_in_flight` reads false, and nothing is saved |
| M48 | `a_carried_out_key_order_delivered_again_is_answered_again` | P3-3 | X carried out; X delivered again on a new connection under live work: the same `rotated` report (the same keys and epoch), no second save, nothing kept |
| M49 | `live_work_counts_the_sessions_the_loops_table_holds` | P3-2, P3-3 | in both phases, the remote-control sessions the loop's table holds count as live work: the larger of the table's count and the registry's. `key_order::tests::`: one session in the table and none in the registry keeps a key order while the overlay is off; with none in either, or with the overlay on, it runs. `credential_rotation::tests::`: a record in the table that root's registry does not count gives no planned reconnect (step 2) and no first request (step 1); with the record gone, the re-key runs. Each cell also reads the source: the key order's arm and P3-2's two steps hand over the table's count |
| M50 | `an_undo_at_any_point_of_the_conversion_leaves_no_rekey_record` | P3-4 | an error at each effect of a conversion that re-keys: wherever the undo runs, no `rekey.json` remains, errors at its write, at root's file and at the restart among them |
| M51 | `a_conversion_stopped_at_any_point_leaves_the_rekey_record_only_past_its_write` | P3-4 | a stop at each effect: before the record's write, no `rekey.json`; past it, every planned label `pending` with no rotation key; `--revert` after the stop runs to its end and leaves none |
| M52 | `a_pending_rekey_never_undoes_a_conversion` | P3-4 | root's daemon not finishing the re-key, and `Status` not answering once the report is said: the conversion succeeds, root's file and records stay converted, `rekey.json` stays `pending`, and each line after the wait says pending, never in place |
| M53 | `the_one_row_lock_is_let_go_after_the_report_and_before_the_wait` | P3-4 | the lock is taken once, before Read, and let go once, after the report's line of new credentials; only the wait's `Status` reads and its lines follow, and root's daemon's look takes the lock during the wait |
| M54 | `the_wait_ends_once_each_label_reads_current_and_lasts_90_s_at_most` | P3-4 | `Status` every 500 ms from the let-go: the wait ends at the read on which each label reads `current` or `rekey_refused`; with one that stays `rekey_pending`, it lasts 90 s at most and starts no read that its own bound (5 s) could carry past them, ending no sooner than that makes it, also where each read takes its full 5 s on the host's clock |
| M55 | `the_last_line_names_what_is_true_for_each_label` | P3-4 | one line per label from `rekey.json` and `Status`'s last word: `done` in place, `refused` the server's refusal, pending carried by root's daemon, pending and not reported (a loop silent on it, a daemon before P3-2), `Status` not answering, an entry made `moot` meanwhile though `Status` reads `current`; "in place" only for `done` |
| M56 | `root_daemons_look_finishes_what_the_conversion_recorded` | P3-4 | P3-2's own look (`before_connect`) on the record the conversion wrote, with no live work and a stand-in server that answers: one request with root's file's token, the next generation's token saved, the entry `done`, the other entry as it was |
| M57 | `a_moved_token_whose_generation_does_not_read_gets_no_entry` | P3-4 | of two moved labels, the one whose token carries no generation this release reads gets no entry and the words before P3; the other is recorded and named |
| M58 | `a_404_to_a_first_request_looks_again_after_the_renewals_interval` | P3-4 | a 404 to the first request with a new key: the entry goes back to `pending`, its key dropped, and `Status` reads `rekey_pending`; no reconnect planned at the retry period's end, nor up to 1 s before the renewal's interval ends, and a look on a reconnect meanwhile asks nothing; after the interval, the reconnect, and the look asks |
| M59 | `a_404_to_a_replay_keeps_the_key_and_the_retry_period` | P3-4 | a `requested` entry's replay answered 404: the entry stays `requested` with the same key, `Status` reads `rekey_pending`, and step 2 plans its reconnect after the retry period, as before P3-4. A control, green before P3-4's change too: it fails a change that gives every 404 the renewal's interval |
| M60 | `the_one_row_lock_comes_before_the_config_lock` | P3b | a pushed setting's write with the daemon's config write lock held elsewhere: the one-row lock is already held while the write waits for the config lock, and let go after the save, which lands. Every other writer takes its permit at its entry point, before the config lock (M41) |
| M61 | `a_renewed_token_is_saved_once_the_lock_is_free` | P3b | a renewal with the lock held: the renewed token waits unsaved, the token in use stays, and the file is unchanged; once the lock is free the save lands and the slot takes the renewed token, with no second request to the server. A file re-enrolled meanwhile keeps its token, and the slot takes that one. After a refused token (the recovery), the renewed token is used at once and saved later |
| M62 | `a_key_order_waits_for_the_lock` | P3b | a key order with the lock held: nothing minted, saved or reported, the device's 60 s ceiling not spent, and the order kept on the loop, whatever the loop's key-order handle; once the lock is free, the loop's retry carries it out once: one key change, one `rotated`, and nothing kept after it |
| M63 | `a_push_that_matches_is_answered_while_the_lock_is_held` | P3b | a push with the lock held: one that matches the file is answered `noop` at once; one that differs writes nothing and is not answered, and once the lock is free the newest such push is written and answered `applied`, an older one never |
| M64 | `a_start_with_the_lock_held_writes_once_it_is_free`, with `app::config_at_start::tests::a_start_with_the_lock_held_restores_nothing` | P3b | a start that finds the lock held writes nothing while it is held; once it is free the start's config is written where the file is as the start loaded it, and otherwise the run marks again and a key only where the file has none, the newer file's values kept. A start whose file does not load runs on the previous good file's values, its run marks cleared, and restores nothing, both files as they were; with the lock free, it restores, as before |
| M65 | `a_start_that_finds_the_lock_held_counts_no_crash` | P3b | a run that did not mark itself clean, and the lock held at the next start: `EndedByItsHost`, no crash counted, no rollback at that start; with the lock free, as before P3b |
| M66 | `a_local_change_with_the_lock_held_is_refused_and_changes_nothing` (`localapi_state.rs` and `tunnel/route_reconciler.rs`), with `a_route_change_whose_save_fails_leaves_the_routes_as_they_were` | P3b | the device's name, `ConfigSet`, the external-access password's set and clear, and each route verb, the lock held past their 10 s: each refused with a line that names the lock and says what did not happen; root's file, the daemon's name and the routes in memory as before. Free, each lands. A route removal or enable whose save fails is undone in memory, as an add and a replace are |
| M67 | `a_join_waits_for_the_lock_before_it_uses_its_token` | P3b | a pushed join with the lock held: the server is asked nothing and the file is not written, and at 5 min the join is refused with its token unused; a join whose wait sees the lock let go exchanges its token then, and writes the org |
| M68 | `a_read_of_roots_file_writes_nothing` (`remote_config.rs`, and agent-core's `config::tests::`) | P3b | a config that is missing or does not parse, beside a previous good file that does: the token reads of the recovery and of the re-key's look, and agent-core's load that writes nothing, answer from the previous good file, its run marks cleared, and neither file is written |
| M69 | `every_wait_for_the_lock_ends_with_the_daemon`, with `the_starts_wait_ends_with_the_daemon` and `a_blocking_wait_is_refused_at_its_bound` | P3b | a wait tries at its interval up to its bound, takes the lock as soon as it is free, is refused at its bound, and ends within one try of the daemon's stop while the lock stays held; the start's settle ends with the stop, writing nothing; the blocking wait (`run_end`'s) is refused at the same bound |
| M70 | `off_a_macs_root_daemon_no_write_takes_the_lock` | P3b | off root's daemon on a Mac, or with the switch at `0`, a take opens nothing and gives a permit at once; on it, the lock is tried |
| M71 | `a_deliberate_end_with_the_lock_held_ends_within_its_budget`, with `a_stop_with_the_lock_held_ends_within_its_budget` | P3b | a deliberate end with the lock held ends within `MARK_BUDGET` (2 s), says why, and leaves the file as it was; once the lock is free, the same end marks the run clean and lets go of it. The stop's take gives up at `MARK_BUDGET`, and takes the lock at once when it is free |
| M72 | `the_switch_off_writes_under_the_config_lock_alone` | P3b | `ROOMLERD_ONE_ROW_WRITE_LOCK`, read once as the run's gate is made, and only on root's daemon on a Mac: at `0`, a take gives its permit at once while another run holds the lock, so the write goes on under the config write lock alone, as before P3b; at `1`, the same take finds the lock held |
| M73 | `a_write_that_takes_a_label_turns_its_pending_entry_moot`, with `the_marks_stamp_each_changed_entry` | P3b | `org rm`, `org set-primary` (with the default label for the old primary, and with another) and a refresh to another row: the `pending` entry of the label taken turns `moot`, with no key, stamped with the release and the time, every other entry as it was; kept as the primary, a line says why it is not asked. A write that takes no enrollment reads no `rekey.json` |
| M74 | `a_write_that_would_take_a_requested_entry_is_refused_with_nothing_changed` | P3b | a `requested` entry, by where its enrollment ends up: kept (as the primary), the write is refused with nothing changed, the line naming the label and `roomler status`; gone, the entry turns `moot`, root's file is written, and a line says the re-key ends with the enrollment's removal |
| M75 | `a_refused_entry_turns_moot_and_a_done_one_stays` | P3b | a taken `refused` entry turns `moot`, with its line; `done` and `moot` entries stay, and with nothing changed `rekey.json` is not written |
| M76 | `roots_file_is_written_before_its_rekey_entry_turns_moot` | P3b | root's file first, then `rekey.json`; a `rekey.json` write that fails after root's file is saved leaves that file as written, ends in success, and its line names the file and the label |
| M77 | `an_unreadable_rekey_record_refuses_only_a_write_that_takes_a_label` | P3b | a `rekey.json` that cannot be read refuses a write that takes an enrollment, with nothing changed and the file named; a write that takes none goes on; an absent one is not made |
| M78 | `the_moot_mark_is_written_under_the_one_row_lock` | P3b | the verb takes the one-row lock before it reads root's file and lets go after both writes; held by another run past its wait, the verb is refused naming the lock, with nothing written |
| M79 | `a_requested_entry_root_holds_nowhere_does_not_hold_the_revert` | P3b | a `requested` entry whose enrollment root's file holds nowhere (a root verb took it, and stopped before its `rekey.json` write) does not refuse `--revert`: nothing can finish it. M19 keeps the entry that root's file still holds |
| M80 | `an_unusable_lock_file_fails_open_with_one_warning_a_run` | P3b | a lock file that cannot be used: every take gives a permit without the lock, the run's one warning is said once, and the gate keeps trying the lock |
| M81 | `a_path_through_a_linked_folder_names_roots_file`, `a_path_through_dot_dot_names_roots_file` and `roots_file_not_made_yet_is_named_through_a_linked_folder`, with `another_file_in_roots_folder_does_not_name_it` | P3b | in a temp folder laid out as a Mac's (`etc` a link to `private/etc`, root's file spelled through the link): root's file spelled through the folder the link leads to, or through `..`, names it, and so does `config.toml` in that folder before the file is made; another file in root's folder does not, however it is spelled. `cfg(unix)`: Linux and macOS |
| M82 | `a_run_refused_for_the_lock_names_every_kind_of_run_that_takes_it`, `a_verb_refused_for_the_lock_names_every_kind_of_run_that_takes_it` and `a_local_change_refused_for_the_lock_names_every_kind_of_run_that_takes_it` | P3b | a conversion and a `--revert`, a root verb, and a local change (the external-access password's clear), each refused for the lock: the line names the lock and the three kinds of work that take it, says that nothing has changed, and to run it again once the lock is free; the local change's line starts with what did not happen |
| M83 | `under_enroll_a_refused_write_says_its_token_is_used` | P3b | a write refused because it would keep a `requested` entry's enrollment on the device: under `enroll` and `re-enroll` the line names the label, says that nothing has changed on this device and that the token is used, so the next run needs a new one; under `org` and `adopt-enrollment` it names no token |
| M84 | `a_stop_before_the_clean_run_gate_records_nothing` | P4 | a stop at 299 s: nothing read, taken, said or recorded; a start that runs records at 300 s |
| M85 | `a_rekey_record_in_any_form_is_left_as_it_is` | P4 | a `rekey.json` in each state, with no entry, of a later format, not JSON, or empty: left byte for byte, no lock taken, one line; one that cannot be read gives nothing and a line naming it |
| M86 | `the_first_rule_whose_record_is_there_decides` | P4 | an entry enrolled after the conversion is not named under rule 1 and is named under rule 2; under rule 1 with the moved entries gone, nothing is recorded |
| M87 | `with_neither_kept_file_a_start_records_nothing_and_says_why` | P4 | rule 3: root's records with neither root's kept file nor a person's kept config record nothing, and the line says why |
| M88 | `a_record_a_start_cannot_read_records_nothing_and_says_which` | P4 | root's file, root's kept file, a person's kept config, a `next.json` or the uid listing that cannot be read, and a file that does not parse: nothing recorded, no lock opened, one line naming the file, and the next start looks again |
| M89 | `the_record_is_written_under_the_one_row_lock_and_decided_again_once_taken` | P4 | held by another run, the start says so once and tries every 5 s, takes the lock once it is free, writes and lets go; a stop while it is held leaves root's tree as it was; a lock file it cannot use records nothing, with a line; a `rekey.json` another run wrote, or a `--revert` that ended, while it waited leaves nothing to record; a write that fails records nothing, with a line, and a later start records |
| M90 | `root_daemons_look_finishes_what_the_start_recorded` | P4 | P3-2's own look on the start's record, with no live work and a server that answers: one request with the token root's file holds, the next generation saved, the entry `done`; the other entry stays `pending` |
| M91 | `a_token_whose_generation_does_not_read_gets_no_entry_at_start` | P4 | a moved entry whose token carries no generation this release reads gets no entry, with a line; the other is recorded |
| M92 | `with_the_rotation_switch_off_a_start_records_nothing` | P4 | `ROOMLERD_CREDENTIAL_ROTATION=0`: nothing recorded, with a line; the next start with it on records |
| M93 | `never_an_entry_of_roots_primary_or_one_its_kept_file_held` | P4 | a named entry that is root's primary enrollment, or that root's kept file held, gets no entry, each with its line |
| M94 | `a_revert_begun_records_nothing` | P4 | a `next.json` in a uid folder: nothing recorded, and the line says to finish the `--revert` |
| M95 | `an_undo_that_leaves_the_mac_one_row_is_recorded_again_at_the_gate` | P4 | an undo whose root's file did not go back after the conversion's restart leaves the Mac one row with no `rekey.json`, and its line, exactly as the undo says it with the gate's seconds from `CLEAN_RUN_THRESHOLD_SECS`, says the start records again; at the gate each moved enrollment is recorded by rule 1 |
| M96 | `an_undo_that_puts_roots_file_back_leaves_nothing_to_record_at_the_gate` | P4 | an undo that puts root's file back while a person's records stay says the same line, exactly; at the gate nothing is recorded, no lock is opened, and the line says root's records name none of root's `[[orgs]]` entries |

### Lab cells

On a lab Mac guest (FR-147's lab), with the candidate build and a dedicated lab tenant. Each cell is read first on
the release before the phase it proves, where it does not meet its expectation, and then on the candidate. The cells
read state and digests only.

Every read on the host goes through one root script. It parses root's file and root's kept records, hashes the named
fields in memory, and prints only `equal`, `different`, `higher` or `lower`, never a value. The server's side is read
through the admin API or a bounded database read: the row's generation, the FR-40 order, the node's status and the
ledger's key digests.

| # | Steps | Expect |
|---|---|---|
| F1 | two people, one with a primary and an `[[orgs]]` entry; `sudo roomlerd one-row` | each moved row online. On the host, for each moved identity, root's token against the kept record's: `different`; the key epoch: `higher`; the WireGuard secret: `different`. On the server, the generation one above its value before the conversion, the `credential_rotation` order reported, and the node Offline with the same id and address; the conversion's line after the wait, for each moved label: `new credentials, in place` |
| F2 | after F1, the lab operator turns the moved org's overlay on | the same node id and address; the ledger holds the digest of the key the kept record names, with the reason `rotate`; a peer pings the address |
| F3 | the server unreachable from the guest right after the verify (a firewall rule on the guest), then reachable again | the row online throughout; `Status` reads `rekey_pending`, then `current`; the generation moves only after the server is back; the conversion's line after the wait, for each moved label: the pending one |
| F4 | `sudo roomlerd one-row --revert` after F1 | the person's half online on the same row; the restored token against root's token before the revert: `equal`, against the kept record: `different`; the revert changes no generation |
| F5 | a guest converted by 0.4.241, a release before P3-4, or by a later release with `ROOMLERD_CREDENTIAL_ROTATION=0`, removed at the update; then updated to the candidate; then root's daemon started again | after the clean-run threshold, `/var/log/roomler/one-row.log` holds one recorded line per moved label, and `Status` reads `rekey_pending` for each (read before P1f); once P1f is on, the generation +1 for each moved row, and root's token against the kept record `different`. The second start, past the gate, says that `rekey.json` is there, records nothing, and moves no generation |
| F6 | F1 with `ROOMLERD_CREDENTIAL_ROTATION=0` in root's daemon's environment; then the variable removed and the daemon restarted | with it: the conversion reports pending, the row is online, the generation unchanged. Without it: +1 at the restart |
| F7 | a conversion where one of the person's orgs is already root's (the "retired" fate), beside a moved one | root's own row in that org keeps its generation; the moved row's is +1 |
| F8 | F5, with a remote-control session and an SSH connection on a moved row opened within the clean-run threshold and held past it | `Status` reads `rekey_pending` while either is live, neither is cut, and the re-key completes after both end |
| F9 | the lab Mac converted as in F1, against a server whose rotate route answers 404 | root's daemon's log, for each moved label: one request answered 404 and `credential rotation: the server rotates nothing now; the next look is after the renewal's interval, 12 h`, then no `re-key: ending this connection` line for that label for 12 h; `Status` reads `rekey_pending`, and the row stays online. Read from the log: no access is minted on any device for it |
| F10 | `sudo roomlerd one-row` on the lab Mac; between its confirm and its report, the lab operator saves a remote-config change for root's row | after the report: each moved enrollment in root's file, the pushed key's value against the saved one `equal`, and the device's answer `applied` for that revision, given after the conversion let go of the lock |
| F11 | `sudo roomlerd one-row --revert` on a converted lab Mac; while it runs, `roomler config set` of a key root's daemon writes | refused within 10 s with a line naming the one-row lock, and the key's value against the one before `equal`; run again once the revert has ended, it is applied, and root's file holds the revert's result and the new value |

P1 changes nothing on a device: no release calls the route before P3. Its cells are T1 to T36, and its effects are
read in the field with P3's cells.

## Phases

Ship order: P1a, P1b, P1c, P1d, P1e, P1f, then P2, P2b, P3, P3b, P4 and P5. P2 lands before P3 because a revert must splice
before any rotation exists; without P3 the splice changes nothing, so P2 is safe alone. P2 ships ahead of P1f
(2026-11-28, #4618) because it is safe alone, and P1f waited on deployment time: every app pod on P1e for longer than
a ticket's window, and every regional relay on P1e's relay. P2 still lands before P3. P2b lands before P3 too: from P3
on, every revert after a re-key splices, so a stop in its step 2 must leave what a run again gives back.
P3-4 ships ahead of P1f, as P2 and P3-1 to P3-3 do, because a 404 costs a moved enrollment at most one reconnect
every 12 h, with no live work (step 1.7).

P1c was added on 2026-11-27, between P1b and the hook's phase, which is now P1d. D5, the issue's body and P1a's PR
call the hook's phase P1c.

P1e was added on 2026-11-28: P1d ships the hook and DERP's half of P1c's properties with the switch still off, and
the switch turns on by default in a phase of its own. Later the same day a new P1e was inserted before the switch's
phase, which is now P1f: P1e-1 makes the work a commit starts run to its end and an answer asked again wait for it,
and P1e-2 makes every regional DERP relay hold A and B for the device's generation. D5's text below stands as
decided; the PR it names, the one that completes P1 and turns the switch on, is P1f's.

P3 was split on 2026-11-29 into four PRs, in this order. The record's reader and the one-row lock come first (P3-1),
so the release that writes `rekey.json` (P3-4) lands on devices whose `--revert` knows it, and a rollback of one
release from the writer lands on one too. Root's daemon re-keys only the entries `rekey.json` holds (P3-2), and no
release writes one before P3-4. FR-40's handler changes in a PR of its own (P3-3).

P1f's precondition, decided with P1e-2: every app pod runs P1e, and has for longer than `DERP_TICKET_TTL` plus
`DERP_TICKET_LEEWAY_SECS` (24 h 5 min), so every ticket that verifies carries its generation; and every regional relay
runs P1e's relay. From then on no relay admits a ticket without the generation while the switch is on: none verifies
any more (the wait), and for a key with a floor a relay ranks such a ticket below every generation (its rule). That
strands no node. A node does not ask for another ticket when a relay refuses one: it asks on its own timer, at 90 % of
the ticket's `exp` (`agents/roomlerd/src/signaling.rs:5254-5273`, master `590f7e9ba`). After the wait, though, every
ticket that verifies carries its generation, so turning the switch on refuses no node's ticket for lacking one.

Before any agent rotates (P3), a daemon's first connection at its new generation holds a ticket of that generation
(#4569).

| Phase | What | Kill switch, or back-out | Status |
|---|---|---|---|
| P1a | Server: the route, its admission and replay, the conditional update with its once-an-hour ceiling (429, T13), `token_rotation` on the row, the audit with the caller's IP and its index set, the refusal reason for a generation a rotation retired (Q2), the composition baseline; the route in `docs/api.md` | `rc.agent_token_rotation`, off by default until P1f | MERGED (#4470) |
| P1b | Server: each control socket records its generation; the commit ends the agent's sockets below the new generation on every pod (`end_below_generation`), and each pod keeps a floor at registration; T1's second half (the agent socket's upgrade and a DERP dial admit G+1 and refuse G, and a renewal with the token of G after the commit is refused) | the same switch, off by default until P1f | MERGED (#4517) |
| P1c | Server: only the device's current generation holds its Hub entry, on every pod. The registration reads the row after the hello and judges the generation by FR-103's rule; the entry of a higher generation stays; every pod's check ends an entry below its row's generation within N, one period of `rc.presence_sweep_secs`; T15 to T18 | the same switch, off by default until P1f: with it off, nothing of P1c runs | MERGED (#4530) |
| P1d | Server: the core hook `agent_credentials_rotated`, called once after a commit; the network module takes the node offline, ends its DERP registrations below the new generation and queues an FR-40 order (`credential_rotation`, placed once more after a rate-limit refusal); a failure logged, counted (`credential_rotation_hook_failed_total`) and audited (`hook_failed`). Only the device's current generation holds its DERP registration, on every pod: the end through P1b's event and the sync hook `end_below_generation`, the floor, the read at the registration, the registration of a higher generation stays, every pod's check; T4's DERP half, T5, T10, T19 to T23 | the same switch, off by default until P1f: with it off, nothing of P1d's DERP half runs, and no commit calls the hook | MERGED (#4557) |
| P1e | Server, in two PRs. **P1e-1:** the work a commit starts runs in a task of its own to its end, and the route answers after it; an answer asked again waits for that work on every pod, by the task's end or the row's mark (`token_rotation.settled_at`), at most 10 s (`credential_rotation_replay_unsettled_total` past it); T24, T25. **P1e-2:** a DERP ticket carries the generation of the control socket it was minted to; every regional DERP relay admits a registration only at the device's current generation, and ends one below it within one poll plus the push's bound: the commit stores a floor per key where every pod reads it and pushes it to every relay that takes floors before the route answers, every poll pushes the live floors again, a relay merges them by the higher generation and keeps them in a file across a restart, and while a set is live the registration of the higher generation stays; T26 to T32 | the same switch, off by default until P1f: with it off, no work starts and a replay is answered at once, and no floor is stored or pushed | P1e-1 MERGED (#4565); P1e-2 MERGED (#4568) |
| P1f | Server: **the switch on by default** (D5), `rc.agent_token_rotation`. Before it: every app pod runs P1e, and has for longer than `DERP_TICKET_TTL` plus `DERP_TICKET_LEEWAY_SECS`, and every regional relay runs P1e's relay (the note above); T33 to T36 | `rc.agent_token_rotation` off (`ROOMLER__RC__AGENT_TOKEN_ROTATION=false`): 404 to a first call again, fleet-wide | MERGED (#4748) |
| P2 | Device: `splice_current` in the undo and `--revert`; the child verb `refresh-legacy` | `ROOMLERD_ONE_ROW_SPLICE=0`, which fails closed | MERGED (#4618) |
| P2b | Device: a `--revert` that stops in its step 2 leaves what a run again gives back: `next.json` written in full before a person's records change and removed after them, read first by the plan; step 2's lines say what is left | none of its own: P2's `ROOMLERD_ONE_ROW_SPLICE=0` governs the splice; back-out, the PR reverted | MERGED (#4655) |
| P3-1 | Device: `rekey.json` is one of root's records: `--revert` reads it in its plan, is refused before anything changes while an entry is `requested` or the file is one it cannot read, and removes it last; a conversion run again names it among the leftovers. The one-row lock, held by the conversion and `--revert` from before their read to their end, waited for 60 s at most | none of its own: no release writes `rekey.json` yet, and the lock orders only one-row runs; back-out, the PR reverted | MERGED (#4660) |
| P3-2 | Device: root's daemon carries the re-key in each moved enrollment's loop (Q1): the `gen` claim, the rotate request, the save that compares generations, `Status`'s `credentials`. A first request only while the token is not due for renewal; an entry back to `pending` only when no request with its key can have committed; no first request once a revert has begun. Before any agent rotates, a daemon's first connection at its new generation holds a ticket of that generation (#4569) | `ROOMLERD_CREDENTIAL_ROTATION=0` | MERGED (#4691) |
| P3-3 | Device: a key order that finds live work on an entry whose overlay is off is carried out when that work ends; with the overlay on, at once. The loop keeps the order's id, the connection's look carries it out, a second order replaces it, and an order carried out and delivered again is answered again. Live work counts the sessions the loop's table holds, in P3-2's two steps too (M16, M18's P3-3 part, M43 to M49) | `ROOMLERD_CREDENTIAL_ROTATION=0`: a key order runs at once | MERGED (#4708) |
| P3-4 | Device: the conversion writes `rekey.json` before root's file, one `pending` entry per moved label whose token's generation reads; holds the lock to its report, waits 90 s at most (D6) and names what is true after the wait, label by label; the undo removes `rekey.json` first; root's daemon looks again after the renewal's interval (12 h), not the retry period, once a first request is answered 404 (step 1.7); the release notes' line on `--revert` | `ROOMLERD_CREDENTIAL_ROTATION=0`: a conversion writes no `rekey.json` | MERGED (#4724) |
| P3b | Device: every write root's daemon makes to its config takes the one-row lock first, then its config write lock (D2). While another run holds it: a key order or a pushed setting waits and is carried out once it is free; a renewal's save, the start's saves and the clean-run promotion are tried again every 5 s; a join waits 5 min at most before it uses its token; a local change waits 10 s, then is refused with nothing changed, and each refusal for the lock names the three kinds of work that take it; a stop's mark waits within its 2 s budget, then is left out, and a start that finds the lock held counts no crash. A read of the config writes nothing. The root verbs (`enroll`, `adopt-enrollment`, `re-enroll`, `org`) on root's file, by any path that names it, take the lock as a conversion does; a verb's write that takes the label a `rekey.json` entry names marks that entry `moot` in the same write path, under the lock, or is refused with nothing changed on the device while that entry is `requested` and the write keeps its enrollment there, which under `enroll` and `re-enroll` says the token is used; `--revert` waits only for a `requested` entry whose enrollment root's file still holds | `ROOMLERD_ONE_ROW_WRITE_LOCK=0`: every write takes the config write lock alone, as before P3b, and a root verb marks nothing; back-out, the PR reverted | MERGED (#4735) |
| P4 | Device: a Mac converted by an earlier release gets its `rekey.json` at root's daemon's start, past #4379's clean-run gate and before its sweep: one `pending` entry for each moved enrollment root's records name (a person's kept config, else what root's kept file does not hold; neither: nothing, D4), never root's primary, one root's kept file held or one whose token's generation does not read; once, under the one-row lock, read again under it and written create-only; nothing while a `--revert` has begun, on a file it cannot read, with the lock file unusable or with `ROOMLERD_CREDENTIAL_ROTATION=0`, and the next start looks again. The undo's line says that a Mac it leaves one row is recorded again. D4's count is the operator's | `ROOMLERD_ONE_ROW_REKEY_EXISTING=0`: a start reads and records nothing | MERGED (#4744) |
| P5 | Docs: `docs/device-credentials.md` (a rotation section, the commit's sequence as a mermaid diagram), `docs/installation.md` (the one-row Mac: what a conversion does to credentials, and `--revert`), `docs/api.md`'s route, `docs/README.md`'s rows, and this spec's field log | none | MERGED (#4875) |

## Acceptance criteria

The test record the criteria below cite: on master `84d564d3e` (2026-12-05), every cell of the Tests section passes
in the lane it names, in CI run [47475736435](https://github.com/gjovanov/roomler-ai/actions/runs/47475736435)
(`rust-unit`, `rust-agent`, `macos-overlay-check` and `windows-agent-sessions`) and integration-tests run
[47475736460](https://github.com/gjovanov/roomler-ai/actions/runs/47475736460) (its four shards). Each cell's read
before its change is its phase's, as the Tests section gives it. The field reads are the field log's rows of
2026-12-05, on the published 0.4.244, unless a line names another.

- [x] **AC1** (P3, F1): after a conversion, each moved row is online at the next token generation, and root's file
  holds for it a token, a key epoch and a WireGuard secret that differ from root's kept record of the person's
  file, compared as digests on the host.
  Read by F1 with one person and with two: each moved row online at the next generation; on the host, for each
  moved identity, the token `different` and its generation `higher (+1)`, the key epoch `higher (+1)`, and the
  WireGuard secret `different` for each of the two whose kept record held one.
- [x] **AC2** (P1d, P3, F1, F2): each moved row keeps its overlay node id and address, and its `credential_rotation`
  order reads reported. After the first join with the overlay on, the network's ledger holds the key root's kept
  record names, with the reason `rotate`.
  Read by F1 and F2: the same node id and address after the conversion and after the first join, which a peer's
  ping to that address crossed (5 of 5); the order reported `rotated`; and after the join, one retired key in the
  ledger, with the reason `rotate`, equal to the key the order named before the conversion. The server's read after
  F8 found each moved row's last order `rotated`, and the newest retired key's reason `rotate`.
- [x] **AC3** (P3, F3): with the server unreachable after a conversion, the row reaches the next generation within
  one retry period of the server's return, with one planned reconnect: the commit ends the connection below the new
  generation (P1b), and the row is online at the next generation from then on (Decisions, 2026-12-05).
  Read by F3: no offline sample in the 85 s the server was unreachable; the new credentials 4.6 s after its
  return; one offline sample 5.5 s after it, the planned reconnect; online at the next generation 11.6 s after it
  and at every sample from then on.
- [x] **AC4** (P2, F4): `--revert` after a re-key brings the person's half online on the same row with root's current
  credentials, and changes no generation.
  Read by F4: the person's half online on the same row; its restored token `equal` to root's before the revert and
  `different` from the kept record; the moved row's generation still 1. The splice's key and epoch by M1 and M2.
- [x] **AC5** (P4, F5): a Mac converted by an earlier release reaches the next generation once for each moved row
  that its root records name (rules 1 and 2; D4 decides the rest), after its first clean run. A second start changes
  no generation.
- [x] **AC6** (P3, F1, F7): every moved row of every person gets its own next generation, and root's own rows keep
  theirs.
  Read by F1 with one person and with two, F7, and the server's read after F8: on the host, each moved identity's
  generation `higher (+1)` at its re-key; on the server, each moved row of both people at 2 after F1's re-key and
  F8's, and root's own rows at 0 (F7, and the read after F8).
- [ ] **AC7** (Q1, P3, F8): a re-key never ends a live remote-control session or SSH connection. It waits while the
  moved row holds one, and completes after it ends.
  The SSH half read by F8: a roomler SSH connection on the moved row, opened within the clean-run threshold and held
  past it, was not cut; `roomler status` read `rekey_pending` while it lived, and the re-key began 1.6 s after its
  session closed. The remote-control half is owed (the header's list).
- [x] **AC8** (P1, T1 to T8, T12, T13): one rotation per generation, and at most one first rotation an hour per
  device (429 above it, a replay exempt); a lost answer is recovered with its rotation key; the connections of
  earlier generations end on every pod, and none registers after the rotation; the node goes offline, and a
  `credential_rotation` order is queued and delivered at the next connect; every decision is audited with the
  caller's IP.
  Tests green on master `84d564d3e`: T1 to T8, T12, T13. In the field: the ceiling, by F8 (a first rotation asked
  41 min after the row's last one was answered 429, and the next look, an hour later, had the new credentials);
  the node not online after the commit, and the order delivered at the next connect and reported `rotated`, by F1,
  F2 and the server's read after F8.
- [ ] **AC9** (Q2, P1a, T11): a token of a generation a rotation retired is refused with its own reason, distinct
  from a removal's.
  Tests green on master `84d564d3e`: T11, T1. The field has shown nothing of it yet: the passes read no request
  with a retired generation's token. The reading owed: a pod's refusal of such a token (`refusing agent WS: token of
  another generation`, or `refusing agent-authed request: token of another generation` on an HTTP route), with its
  reason.
- [x] **AC10**: each phase's switch is proven both ways: P1's by T6 (P1c's parts by T15 to T17 on, and T18 off;
  P1d's DERP half by T19 to T21 on, and T22 off; P1e-1 by T24 and T25 on, and T6's replay off; P1e-2 by T26 to T31
  on, and T32 off), P2's by M5, P3's by F6 and M40, P3b's by M72, P4's by M21.
  F6 read both ways: with `ROOMLERD_CREDENTIAL_ROTATION=0` in root's daemon's environment the conversion's line read
  pending and root's daemon asked nothing; without it, root's daemon asked once at its reload and had the new
  credentials. The cells green on master `84d564d3e`.
- [x] **AC11**: the test cells above, M6, M16, M26, M59, T14, T18, T22, T32, T36 and T1's P1b half aside, fail on
  master before their PR, and every cell passes in the lane named. M27 and M28 come with P2b's change, since
  `RootFile::Next` is new in it, M35 with P3-1's, since `InstanceLock::keep_mode` is new in it, and M15 with P3-2's,
  since `OrgStatus.credentials` is new in it.
  Every cell passes in its lane on master `84d564d3e` (the record above), and each phase's PR reads its cells
  failing before its change (the Tests section). M59 and T36 are among the cells aside, as the Tests section names
  them: each is a control that passes before its change.
- [x] **AC12** — Docs updated in house style (tables, the commit's sequence as a mermaid diagram, `file:line`
  anchors): `docs/device-credentials.md`'s rotation section, `docs/installation.md`'s one-row Mac (what a
  conversion does to credentials, and `--revert`), `docs/api.md`'s route, this spec's field log, and a row in
  `docs/README.md`'s index.
  P5: [device-credentials.md §5](../device-credentials.md#5-a-one-row-conversion-gives-each-moved-enrollment-new-credentials-fr-155),
  [installation.md's one-row Mac](../installation.md#macos) (what a conversion does to credentials, and what
  `--revert` gives back), [api.md's route](../api.md) (`POST /api/agent/self/rotate`), the field log below, and the
  rows in [docs/README.md](../README.md).
- [ ] **AC13** (P1c, A, T15, T16, T18): while the switch is on, a registration admits only the device's current
  generation, whatever the timing: a socket of an earlier generation is refused at its hello and writes nothing,
  no Offline included, and when a registration below the entry it would replace is refused, the entry stays and
  hears nothing. With the switch off, a registration is admitted as before.
  Tests green on master `84d564d3e`: T15, T16, T18. The field has shown the admitted path only: each moved row
  registered at its next generation after each commit. The reading owed: a pod's refusal at the hello below the
  generation it admits (`refusing agent WS: below the generation this pod admits for the device`), with the entry
  in place staying.
- [ ] **AC14** (P1c, B, T17, T18): while the switch is on, every pod ends a registered entry below its row's current
  `token_gen` within N, one period of `rc.presence_sweep_secs` (30 s by default) plus one read, also a pod that the
  commit's control event does not reach. With the switch off, no check runs.
  Tests green on master `84d564d3e`: T17, T18. The field has shown nothing of it as such. The reading owed: on each
  pod, the end of an entry below the row's generation within N of the commit, by its `by=rotated` disconnect line
  or by the round's `agent generation check: entries below their row's generation ended`.
- [ ] **AC15** (P1d, A for DERP, T19, T20, T22, T23): while the switch is on, a DERP registration admits only the
  device's current generation, whatever the timing: a socket of an earlier generation is refused at its
  registration frame and writes nothing, and when a registration below the one in place for its key is refused,
  the one in place stays and keeps relaying. With the switch off, a registration is admitted as before.
  Tests green on master `84d564d3e`: T19, T20, T22, T23. The field has shown nothing of it: no pass read the moved
  row's DERP registrations. The reading owed: a pod's `derp: registration REFUSED` line below the generation it
  admits, with the registration in place still relaying.
- [ ] **AC16** (P1d, B for DERP, T4's DERP half, T21, T22): while the switch is on, every pod ends a DERP
  registration below its row's current `token_gen` within N, one period of `rc.presence_sweep_secs` (30 s by
  default) plus one read, also a pod that the commit's control event does not reach; the pod that commits, and a
  pod the event reaches, end it within 5 s. With the switch off, no check runs.
  Tests green on master `84d564d3e`: T4's DERP half, T21, T22. The field has shown nothing of it. The reading owed:
  on each pod, the end of the moved row's DERP registration below its generation at the commit, within 5 s, or by
  the round's `derp generation check: connections below their row's generation ended` within N.
- [ ] **AC17** (P1e-2, A at the relays, T26, T28, T29, T30, T32): while the switch is on, a regional relay admits a
  registration only at the device's current generation, whatever the timing: a ticket below its key's floor is
  refused at the upgrade and at the registration and writes nothing, so the registration in place stays and keeps
  relaying; while the relay holds a live set, a registration below the one in place for its key is refused; and a
  relay that restarts holds its floors before any push. A relay before P1e verifies a ticket that carries the
  generation. With the switch off, no relay is told a floor.
  Tests green on master `84d564d3e`: T26, T28, T29, T30, T32. The field has shown each regional relay reporting
  `floors`, kept in a file (the 2026-12-01 relays row), before any rotation. The reading owed: each regional relay's
  `GET /stats` holding the moved row's key at its new generation after the commit.
- [ ] **AC18** (P1e-2, B at the relays, T27, T31, T32): while the switch is on, every regional relay the API reaches
  ends a registration below the device's current generation within N, one period of `relay.stats_poll_secs` (30 s
  by default) plus the poll's reads of the relays' `/stats` and the push's bound (4 s); a relay the commit's push
  reaches holds the floor before the route answers. A relay keeps each floor at least as long as a ticket below it
  lives. With the switch off, no relay is told a floor.
  Tests green on master `84d564d3e`: T27, T31, T32. The field has shown nothing of it. The reading owed: the API's
  `fr-155: the regional relays are told the device's generation floor` before the route's answer, and each relay's
  `floors` holding it within N of the commit.
- [ ] **AC19** (P1e-1, T24, T25): while the switch is on, the work a rotation's commit starts runs to its end, also
  when the request that committed drops: the `first` row, the node Offline, the `credential_rotation` order queued
  and the control event's end on every other pod. An answer asked again, on the pod that committed or on any other,
  is given once that work has ended, and at the latest after 10 s. With the switch off, a replay is answered at once.
  Tests green on master `84d564d3e`: T24, T25. The field has shown the normal path only: at each commit, the node
  not online and the order queued, delivered and reported `rotated`. The reading owed: the row's
  `token_rotation.settled_at` after the commit, and `credential_rotation_replay_unsettled_total` in
  `GET /api/cluster/status`.
- [x] **AC20** (P2b, M22 to M28): a stop or an error at any point of `--revert`'s step 2, for any person and either
  kind of splice, leaves a state from which `--revert` again gives every person their half with root's current
  credentials, the same as a run that never stopped; no record of a converted person is removed; the line says what
  is left and what a run again does; and `ROOMLERD_ONE_ROW_SPLICE=0` still refuses a revert that would splice, before
  anything changes.
  A stop or an error in the middle of step 2 is reached only by a fault a test injects, so this criterion is ticked
  on its cells: M22 to M28, green on master `84d564d3e`. `--revert`'s normal path ran in the field in F4, and before
  F8's second conversion.
- [x] **AC21** (P3-1, M19, M29 to M35): `--revert` is refused before anything changes while an entry of `rekey.json`
  is `requested`, or while the file is one this release cannot read, and it removes `rekey.json` after root's other
  records; a conversion run again names `rekey.json` among the leftovers. The conversion and `--revert` never apply
  at the same time: `--revert` holds the one-row lock from before its read to its end, and the conversion from
  before its read to its report (P3-4), and one that finds it held for 60 s is refused with nothing changed. The
  lock file is root's, mode 600. A rotation key never shows in a `Debug` of the record.
  A `requested` entry met by `--revert`, a file this release cannot read, the lock held for 60 s and a record's
  `Debug` are reached only by a test, so this criterion is ticked on its cells: M19 and M29 to M35, green on master
  `84d564d3e`. `--revert`'s normal path ran in the field in F4, and before F8's second conversion.
- [x] **AC22** (P3-4, M7, M8, M14, M39, M50 to M57, F1, F3, F6): a conversion writes `rekey.json` before root's
  file, one `pending` entry for each moved enrollment, and none with `ROOMLERD_CREDENTIAL_ROTATION=0`, where it
  converts as before P3; no undo leaves one; it lets go of the one-row lock once its report is said and waits
  90 s at most; its last lines name each moved label, "in place" only once root's daemon has written `done`, and
  otherwise pending, refused, or that `roomler status` shows it; whatever the wait reads, the conversion stands
  and exits with success.
  Read by F1 (`new credentials, in place` for each moved label), F3 (pending while the server was away, and success),
  F6 (pending while root's daemon held the switch), F10 (the lock let go after the report) and F8 (a conversion
  with the switch in its own environment left the record to root's daemon's start past its gate, P4). The other
  clauses by M7, M8, M14, M39 and M50 to M57, green on master `84d564d3e`.
- [x] **AC23** (P3-4, M13, M58, M59, F9): a 404 to a first request leaves the entry `pending`, with its next look
  12 h away: the renewal's interval, as the renewal reads its own 404. A 429 or a 400, and a 404 to a replay, look
  again after the retry period.
  Read in the field: a 404 to a first request by the 2026-12-02 F5 row before P1f (F9's lines on 0.4.242: each start
  asked once, was answered 404 and logged its next look after the renewal's interval, 12 h, with no re-key line
  after either 404 in the 59 and 47 min read after them); a 429 by F8 (the next look after the retry period, an
  hour, which had the new credentials). A 400 and a 404 to a replay are reached only by a test, so those clauses are
  ticked on M13 and M59, green on master `84d564d3e`, as is M58.
- [ ] **AC24** (P3b, M41, M42, M60 to M83, F10, F11): on a Mac, each write root's daemon makes to its config takes the
  one-row lock before its config write lock. While another run holds it, nothing reaches root's file, every write the
  daemon defers lands once the lock is free, a local change is refused with nothing changed, and a start that finds it
  held counts no crash. Each refusal for the lock names the three kinds of work that take it. A read of the config
  writes nothing. A root verb on root's file, by any path that names it, waits for the lock 60 s at most; its write
  that takes a label `rekey.json` names marks that entry `moot` after root's file is written, or is refused with
  nothing changed on the device while the entry is `requested` and the write keeps its enrollment there, and under
  `enroll` and `re-enroll` that refusal says the token is used.
  F10 read: a remote-config save that came while a conversion held the lock was parked and written once the lock was
  free, after the report. F11 (a local change refused while another run holds the lock) is owed (the header's list);
  the other clauses' cells are green on master `84d564d3e`.
- [x] **AC25** (P4, M20, M21, M84 to M96, F5): at root's daemon's start on a converted Mac with no `rekey.json`, once
  the daemon has run `CLEAN_RUN_THRESHOLD_SECS`, one `pending` entry is written for each moved enrollment its root
  records name, by the first rule whose record is there, under the one-row lock and never over a `rekey.json` that
  is there; never one for root's primary, one root's kept file held, or one whose token's generation does not read.
  A file it cannot read, a `--revert` begun, a lock file it cannot use or `ROOMLERD_CREDENTIAL_ROTATION=0` records
  nothing, with a line, and the next start looks again; `ROOMLERD_ONE_ROW_REKEY_EXISTING=0` reads nothing. An undo
  that leaves the Mac one row is recorded at the gate, and one that puts root's file back is not.
  Read 2026-12-02 on the published 0.4.242: F5 (the field log's 2026-12-02 row), on a lab Mac converted by 0.4.241.
  Past the 300 s gate, root's daemon's start found the one-row lock held and recorded under it 5 s later, by rule 1:
  one `pending` entry for the one moved label, none for root's primary. The second start, past its gate, found
  `rekey.json` there and recorded nothing; the other clauses by M20, M21 and M84 to M96, green in the three lanes
  on run [46587813278](https://github.com/gjovanov/roomler-ai/actions/runs/46587813278).

## Decisions

Decided by the coordinator on 2026-11-25, before this spec was written:

- **D1, the route and its body:** `POST /api/agent/self/rotate` with a 32-byte rotation key, as described above.
- **D2, every root-daemon config write under the one-row lock:** yes, in its own PR after P3 (P3b).
- **D3, FR-40's ledger at a `credential_rotation` report:** no. The ledger is written at the join, as FR-40 writes
  it: the join is the proof.
- **D5, the server switch's default:** `rc.agent_token_rotation` is off until the PR that completes P1 (P1c), which
  turns it on. From then on it is the fleet-wide kill switch. A per-tenant first step would need a per-tenant scope
  that this setting does not have. The agent release lane stages the device side: the lab's cells read P3 and P4
  before the fleet's push.
- **D6, the conversion's bounded wait:** 90 s.
- **Q1, added:** a re-key's planned reconnect never ends a live remote-control or SSH session; it waits while the
  entry holds one. A natural reconnect re-keys before it connects. A conversion restarts the daemon, so there the
  re-key runs at once. The design above adds what keeps this true for a session kept across a dropped socket, and
  for the key order's own reconnect.
- **Q2, added:** if it stays small, a generation that a rotation retired gets a refusal text of its own, distinct
  from a removal's. It does stay small: one input to `generation_refusal` (P1a).

Decided by the coordinator on 2026-11-29, for P3:

- **P3 in four PRs, in this order:** P3-1 `rekey.json`'s reader and the one-row lock; P3-2 root's daemon carries the
  re-key; P3-3 a key order's reconnect waits for live work on an entry whose overlay is off; P3-4 the conversion
  writes `rekey.json`. The reader comes before the writer, so a rollback of one release from the writer lands on a
  `--revert` that knows the record.
- **A first request, and a replay:** a first rotation request is made only while the token is not due for renewal
  (`token_renewal::due` reads `Later`): a device whose token is due renews first, then rotates on the renewed token.
  An entry `requested` asks again with its own key, whatever life its token has left, until a definitive answer.
  The rotate route is unchanged.
- **An entry goes back to `pending`, its key dropped, only when no request sent with its key can have committed:**
  every such request got a 404, 429 or 400. No answer (a timeout, a reset), a 5xx, a proxy's 502 or 504, or a 2xx
  whose body does not parse, to any of them, keeps the entry `requested` with its key, and the next try sends the
  same key; so a 429 after an unanswered try keeps it `requested`.
- **What a re-key waits for:** Q1 waits on all of FR-156's counts (remote-control sessions, SSH connections, tunnel
  flows, exec runs and transfers), with no defer budget, so a re-key never cuts live work. The conversion's report
  says what is true after its bounded wait: where live work holds the re-key, that the new credentials come when
  that work ends, never that they are in place.
- **The switch off:** with `ROOMLERD_CREDENTIAL_ROTATION=0` a key order runs at once, as FR-40 ran it before P3, and
  a conversion writes no `rekey.json`, so it converts as before P3.
- **No first request once a revert has begun:** before its first effect, and under the one-row lock, a revert makes
  every `pending` entry one that root's daemon never starts. Root's daemon makes a first request only for a `pending`
  entry, and a revert is refused while an entry is `requested`, so a revert that stopped is followed by no request,
  and a run again of that revert goes on as P2b has it. It is P3-2's: in P3-1's release nothing starts a request.
- **(P3-2's ruling) A 403 to the rotate request** is read as no answer, not as a refusal: the route never sends one,
  and the key is kept for any request that may have committed.
- **(P3-4's ruling) A 404 to a first request** waits the renewal's interval (12 h) before root's daemon looks
  again, not the retry period: the renewal reads the same answer from the same server as "unsupported" and looks
  again after its interval (`agents/roomlerd/src/token_renewal.rs:202`, `:401`).

Decided by the coordinator on 2026-11-29, for P3b:

- **The order:** the one-row lock, then the daemon's config write lock, let go in the other order. No writer waits for
  the one-row lock while it holds the write lock, so no two waits close a circle, however long a hold lasts.
- **One permit a take:** a take gives a permit with no public constructor, which only the writers' entry points take;
  every function that writes is handed it and never takes again, since a second take in the same process is refused
  like another run's.
- **The root verbs** (`enroll`, `adopt-enrollment`, `re-enroll`, `org`) take the lock in P3b, on a Mac, as root, on
  root's file only, with the conversion's tries every 500 ms for 60 s and its "nothing has changed" refusal. No verb
  runs inside another's hold.
- **The kill switch** `ROOMLERD_ONE_ROW_WRITE_LOCK=0`, read once at start, as P3's switches are.
- **A local change waits 10 s, then is refused,** the external-access password's clear included: its line says what
  did not happen and that it can be run again once the one-row run ends. Every client of these verbs waits longer
  than that for the answer.
- **A lock file that cannot be used fails open,** with one warning a run: no conversion or revert can take it either.
- **The start rule:** a start that finds the lock held counts no crash and runs no rollback. It costs counting a real
  crash during a hold; a crash loop is counted again from the first start that finds the lock free.
- **A key order across a daemon's stop** is finished by the server's delivery again, FR-40's own path, with no server
  change.
- **The reads write nothing,** through a load in agent-core that restores nothing.
- **The routes' `remove` and `set_enabled`** take the lock before their change in memory, and undo it on a failed
  save, as `add` and `replace` do.
- **A join's exchange** runs under a 30 s bound while the lock is on.

Decided by the coordinator on 2026-11-30, for P3b's `moot` item:

- **The writers are the root verbs,** on root's file. A pushed join is left to the look, which writes `moot` for an
  entry whose enrollment root's file no longer holds.
- **An entry is taken** when the config the verb read holds its label with its identity and the config it writes
  does not.
- **A `requested` entry refuses the write only when the written config keeps its enrollment,** as the primary or under
  any label: there no loop of its label sends the key again, and a committed rotation would leave it a token the
  server refuses. Held nowhere, the entry turns `moot` and the write goes on. So an entry `requested` for an org whose
  server no longer answers has a way out: `org rm`, after which `--revert` runs.
- **`--revert` waits only for a `requested` entry whose enrollment root's file still holds,** since root's file is
  written first and a stop between the two writes can leave one that nothing can finish.
- **No taken entry is closed without a word:** each one that is not `done` or `moot` gets a line, except a `pending`
  one whose enrollment left with the verb's own words.
- **Root's file first, then `rekey.json`:** a `rekey.json` write that fails after root's file is saved ends in
  success, with a line.

Decided by the coordinator on 2026-11-30, for P3b's refusals and root's file:

- **A root verb knows root's file by what it is,** not by how its path is spelled: as written, as the same file
  (device and inode), or, before the file is made, as `config.toml` in the folder that root's file's folder resolves
  to. So `/private/etc/roomler/config.toml` takes the lock too.
- **Every refusal for the lock names the three kinds of work that take it, in the same words:** a `roomlerd one-row`
  run or its `--revert`, a root `roomlerd` verb, and a write of root's daemon. Each keeps what did not happen and its
  advice, to run it again once the lock is free; the start's line for its SSH host key names the first two.
- **Under `enroll` and `re-enroll`, a refused write says that the token is used:** the server's exchange spends it
  before the write, and the check stays after the exchange, where the server's answer names the row. The line says
  that nothing has changed on this device and that the next run needs a new token. The verbs are matched by their
  full name.

Decided by the coordinator on 2026-11-30, for P4:

- **Rule 3 records nothing,** with a line, and such a Mac is D4's. A record is final and a rotation cannot be taken
  back, while recording nothing can be undone; and every `[[orgs]]` entry would include root's own rows from before
  the conversion. Rule 2 stays as written: root's records cannot tell an entry enrolled later from a moved one, and
  its re-key is one rotation more, with a working credential at every step.
- **Where an undo leaves the Mac one row, P4 records its moved enrollments,** and the undo's line says so. Where
  root's file goes back, root's records name none of root's `[[orgs]]` entries, so nothing is recorded there.
- **With `ROOMLERD_CREDENTIAL_ROTATION=0` a start records nothing,** with a line, and the first start with it on
  records, which covers a conversion made while it was 0. The value is the loops' own, read once at the start.
- **The lock:** P4 takes the one-row lock through P3b's seam, tried every 5 s while another run holds it, and a lock
  file it cannot use records nothing. Nothing depends on `ROOMLERD_ONE_ROW_WRITE_LOCK`: P3b's fail-open is for
  writes that cannot wait, P4's can wait for the next start, and the looks that take up its entries stop on the same
  file. Root's tree is read again under the lock, and the write is create-only.
- **Only checks that remove entries are added:** never root's primary, by its server and tenant or by the same
  enrollment; never an entry root's kept file held; nothing while a `next.json` is there; the first rule whose
  record is there decides; and P3-4's generation rule.

Decided on 2026-12-04, after the count of 2026-12-02:

- **D4, nothing to build:** the count (the field log's "D4's count" row) was one bounded read of the server's device
  rows, with its client outside the database's pod. It matched every Mac row, not removed, whose daemon last reported
  the Mac as one row (FR-157's `gui_worker.one_row`): two rows, both offline and, by their names, both of the lab Mac
  guest that F5 reads, which P4 recorded by rule 1. No Mac outside the lab read as one row, so the count finds no Mac of
  D4's; with neither row online, no Mac was read on the host. The count sees only a daemon that reports `gui_worker`,
  which the server has stored since FR-157 P2 (2026-11-27): a Mac made one row whose daemon is too old to report it, or
  whose last report came before the server stored it, is not in it. For such a Mac P4 stays as built: at its root
  daemon's start on a release that carries P4, the moved enrollments root's records name are recorded (rules 1 and 2). A
  Mac of D4's records nothing, whether its records hold neither kept file (rule 3, with its line) or are all gone (it
  does not read as converted), and nothing re-keys its moved enrollments. A conversion by a release that carries P3-4
  writes its own `rekey.json` (with `ROOMLERD_CREDENTIAL_ROTATION=0`, P4 records it at the first start with it on), so
  such a Mac is never D4's.

Decided on 2026-12-05, from F3's read:

- **AC3 reads the planned reconnect at the next generation, as F3 measured it.** A commit ends the device's
  connections below the new generation (P1b), so after the server's return the row reconnects once, under its new
  credentials. F3 read no offline sample while the server was unreachable, one offline sample 5.5 s after its
  return, and the row online at the next generation 11.6 s after it and from then on. AC3 said "stays online",
  which one planned reconnect does not meet as written; it now says that property, and is ticked by F3.

## Open decisions

- **D4, Macs whose root records cannot show a conversion by an earlier release:** decided on 2026-12-04
  ("D4, nothing to build", in Decisions above).
- **For P3, a replay near the token's expiry:** decided on 2026-11-29 ("A first request, and a replay", in
  Decisions above).
- **For P3, every relay takes the live floor set at fleet scale:** a push sends the set as one signed body, which a
  PoP's nginx takes up to its default 1 MB (`scripts/relay-pop/nginx-pop.conf.tpl` sets no `client_max_body_size`),
  about 6800 floors, and the relay up to axum's default 2 MiB. Before rotation runs at fleet scale, the set goes in
  parts under both limits or both limits are raised, and a push a relay refuses is logged at `warn`.
- **A relay's `kept` follows its last write:** `/stats` reports `kept: file` whenever `DERP_FLOORS_FILE` is set, and
  the PoP roll's check reads it (`scripts/relay-pop/README.md`). It is to report the outcome of the relay's last
  write of its floors.
- **T25's promptness on another pod:** an answer asked again there is given once the work's mark is written, without
  waiting for the bound. T25's cross-pod case passes also when the mark is never written; a later PR pins it.

## Out of scope

- Periodic rotation of agent tokens (FR-103 §6.1).
- Enrollments a conversion does not move (the "retired" fate, kept for `--revert`).
- Proof of possession beyond the bearer token (FR-103 §7).
- Linux and Windows, which have no one-row conversion.
- The GUI worker's own count of live work, over the delegation channel, for the re-key and the key order (P3-3). With
  the loop's session table in both phases, each exit waits for every session it can end, and this loop's exit ends no
  session of another loop.
- A `Status` word for "the re-key waits for live work": the conversion's pending line names both things root's
  daemon waits for instead, the server and live work (P3-4).
- A check, after the one-row lock is taken, that its path still names the file locked, by comparing the descriptor's
  `fstat` with the path's (P3-1's take): `flock` holds an inode, so a lock file removed and made again during a hold
  would be a second lock. P3b leaves P3-1's take as it is.
- An upper bound on the CLI's and the companion's wait for the daemon's answer, which neither had before P3b.

## Field log

| date | what | result |
|---|---|---|
| 2026-11-29 | P3-2 (#4691): root's daemon carries the re-key | inert in the field until P3-4 and P1f: it acts only on entries a `rekey.json` holds, no release writes one before P3-4, and the route answers 404 until P1f |
| 2026-11-30 | P3-4 (#4724): the conversion writes `rekey.json` and says what is true | acts from the release that carries it, at each conversion: until P1f the rotate route answers 404, so each moved enrollment asks once and looks again after the renewal's interval (12 h). F9 is read on the lab Mac after that release, and F1, F3 and F6 once P1f is on |
| 2026-12-01 | P3b (#4735): root's daemon and root's verbs write root's file under the one-row lock, and a verb that takes a label `rekey.json` names closes its entry | acts from the release that carries it, on a Mac's root daemon: each write it makes to its config takes the one-row lock first. While a conversion or a `--revert` holds the lock, a key order and a pushed setting wait and are made once it is free, and a local change waits 10 s, then is refused with nothing changed; a root verb that takes a label `rekey.json` names closes its entry. F10 and F11 are read on the lab Mac after that release |
| 2026-12-01 | P4 (#4744): a Mac converted by an earlier release gets its `rekey.json` at root's daemon's start | acts from the release that carries it, on the root daemon of a converted Mac with no `rekey.json`: once the daemon has run 300 s, its start records one `pending` entry for each moved enrollment root's records name, once, under the one-row lock; a Mac whose records hold neither a person's kept config nor root's kept file records nothing, with a line (D4). Each moved enrollment asks once no live work holds it, and until P1f the rotate route answers 404, so it looks again after the renewal's interval (12 h). F5's lines and `rekey_pending` are read on a guest converted by 0.4.241 after that release, and F5's generations and F8 once P1f is on |
| 2026-12-01 | the four regional relays on P1e's relay (P1f's precondition) | ca-east's `derp-relay` re-created at 08:21:54Z, us-east's at 08:23:06Z and us-west's at 08:25:40Z. eu-north's was re-created at 08:28:06Z and rolled back at 08:32:07Z: three long-lived regional connections there belonged to devices whose ticket had already ended (#4569), and they could not come back on either relay. It was applied again at 08:41:39Z and served again at 08:41:52Z. From then on all four run P1e's relay, and each one's `GET /stats` reads `floors` with `"kept": "file"` |
| 2026-12-01 | P1f (#4748): the token rotation on by default (D5) | acts from the server image that carries it: the production deployment sets neither `ROOMLER__RC__AGENT_TOKEN_ROTATION` nor `ROOMLER__RC__TOKEN_GENERATION_CHECK`, so the code's default decides. Its precondition, read on 2026-12-01: every app pod has run images that carry P1e-1 and P1e-2 since 2026-11-29 12:37Z, longer than `DERP_TICKET_TTL` plus `DERP_TICKET_LEEWAY_SECS` (24 h 5 min), and every regional relay runs P1e's relay (the row above). The kill switch is `ROOMLER__RC__AGENT_TOKEN_ROTATION=false` in the deployment: a first call is answered 404 again, fleet-wide. F1, F3 and F6, F5's generations and F8 are read once it is on |
| 2026-12-02 | F5, read before P1f on the published 0.4.242, the first release that carries P4 (#4744) | a lab Mac guest converted by 0.4.241 took 0.4.242 through its own updater. Past the clean-run threshold, root's daemon's start found the one-row lock held, said so once and recorded 5 s later, by rule 1: one `pending` entry in `rekey.json` and one line in `one-row.log` for the one moved label, none for root's primary, and `Status` read `rekey_pending` for that label. At each of the two starts on 0.4.242 the label asked once, was answered 404 and logged that its next look is after the renewal's interval (12 h); its one `re-key: ending this connection` line came before the first request, and none followed either 404 in the 59 and 47 min read after them. The second start, past its gate, said that `rekey.json` is there and recorded nothing. Root's token against the kept record read `equal`, and its generation against the entry's `from_gen` `equal`. The moved row was online in 591 of 592 polls over an hour that held the update and the second start; the one offline poll was the update's restart. Not read: the row's generation on the server, which the admin API does not show; a bounded database read of it is owed. F5's generations and F8 are read once P1f is on |
| 2026-12-02 | P1f (#4748) on production | `hosted-20261202-c72b92c`, built from P1f's merge, served on every app pod from 22:53:33Z, when the second of the two was ready; the image it replaced predates P1f. The roll was dispatched at 22:51:32Z, after a read found no remote-control session in use or starting and no call in progress, and promote.yml's run ended in `success` at 23:03:28Z. Read after the roll: 24 agents online across the two new pods and none offline at 22:55:34Z, and 0 errors and 0 panics in their logs |
| 2026-12-02 | F5, read once P1f is on, on the published 0.4.242 (AC5) | the lab Mac guest of the F5 row before P1f, halted since that read, was booted once P1f served (the row above), and root's daemon started at 22:57:29Z. Its version read 0.4.242 at every read, and no update ran. At that start, before the moved row's first connect of the boot, root's daemon asked for new credentials for the one moved enrollment. The first ask got no answer, as its request could not be sent (the updater's check just before it had failed a DNS lookup), and the key stayed for the next look. The next ask, a second later, was answered: new credentials were in use at 22:57:34Z, with no 404, no refusal and no `re-key: ending this connection` line, and the key order that followed was reported `rotated`. On the host, root's token for that label against the kept record (the person's kept config, by rule 1) read `different` and its generation `higher` (+1), its key epoch `higher` and its WireGuard secret `different`; the `rekey.json` entry read `done` and `Status` read `current`. Root's primary asked nothing, and its token against root's kept file read `equal`. The moved row was online from the 22:57:40Z poll and at each of the 178 polls from it to 23:15:38Z. The second start, at 23:00:10Z, past its gate, logged that it recorded no new credentials, as `rekey.json` is there, so what each moved enrollment gets was decided before; it asked nothing, and root's token and generation for that label read `equal` against the boot's read. The bounded database read that the row before P1f owed, made once at 23:14:31Z with its client outside the database's pod, read the token generation 1 on the moved row and 0 on root's primary and on the person's retired primary; a database read before P1f, at 20:00:30Z, had read 0 on all three. The guest was then halted from inside and kept. Not read here: F8, a re-key held by a live session |
| 2026-12-02 | D4's count, read-only | one bounded read of the server's device rows at 20:00:30Z, in the same call as F5's database read before P1f, with its client outside the database's pod. It matched every Mac row, not removed, whose daemon last reported the Mac as one row (FR-157's `gui_worker.one_row`): two rows, both offline, both on 0.4.242 and, by their names, both of the lab Mac guest of the F5 rows, root's primary and the moved row. No Mac outside the lab read as one row. Neither row was online, so no Mac was read on the host. The count sees only a daemon that reports `gui_worker`, which the server has stored since FR-157 P2 (2026-11-27): a Mac made one row whose daemon is too old to report it, or whose last report came before the server stored it, is not in it |
| 2026-12-05 | F1, F7 and F10, read on the published 0.4.244 on a fresh conversion (AC1, AC2, AC6, AC22, AC24) | a lab Mac guest, enrolled fresh: root's daemon in a lab tenant, a person's primary in the same tenant, and the person's `[[orgs]]` entry in a second lab tenant with its overlay on. `sudo roomlerd one-row --yes` retired the primary and moved the `[[orgs]]` entry, and its last line for the moved label read `new credentials, in place`. On the host, root's entry against the kept record's: token `different`, token generation `higher (+1)`, key epoch `higher (+1)`, WireGuard secret `different`. The moved row was online at 01:21:14Z, and its overlay node read not online, with the same id and address. On the server, the moved row's generation read 1 (it was enrolled at 0), its `credential_rotation` order read reported `rotated`, and root's own row in the first tenant kept generation 0 (F7). F10: a remote-config save for root's row landed 0.75 s into the conversion. Root's daemon parked it (`another run holds the one-row lock and this push differs`) and wrote it once the lock was free (`the one-row lock is free: the parked push is written now`), after the report. Root's file then held the moved entry, and the pushed key read `equal` to the saved value. The device's answer read `applied` for that revision. |
| 2026-12-05 | F2, after F1: the moved org's overlay turned on by `roomlerd org overlay` and a daemon restart (AC2) | the same node id and address, online at 01:23:56Z. The network's ledger held one retired key with the reason `rotate`, equal to the key the order named before the conversion. A peer's ping was not read: no second overlay node was up in that tenant at the time. |
| 2026-12-05 | F4 and F11 on one `sudo roomlerd one-row --revert` after F1 (AC4, AC24) | the person's half came back online on the same row (read at 01:29:05Z). Its restored token against root's token before the revert read `equal`, and against the kept record `different`; the moved row's generation stayed 1. F11 was not read: the set, started 1.0 s into the revert, reached root's daemon while the revert was restarting it (no socket yet), so no refusal could name the lock; the daemon held the lock for about 0.5 s of the revert's 3.0 s. The key read absent in root's file after the revert, as before; set again after the revert, it was applied, and root's file held the revert's result and the new value. |
| 2026-12-05 | F3: the server unreachable from the guest right after the verify, by one firewall rule inside the guest, removed at the conversion's end (AC3, AC22) | the rule was in place 0.06 s after the report's first line, and the server's answer read unreachable. The conversion's last line for the moved label read pending (`root's daemon finishes them once the server gives them`), and it exited with success. Root's daemon asked three times while the rule held (20 s per request); the third was still in flight when the rule went at 02:29:17.2Z, and was answered: root's daemon had the new credentials at 02:29:21.8Z (4.6 s later), and `Status` read `current`. The server read the moved row online at every 6 s sample while the rule held (its last-seen time did not move: the server heard nothing from it for 85 s), offline at one sample 5.5 s after the rule went (the planned reconnect at the next generation), and online again 11.6 s after the server's return, at every sample from then to the read. The generation read 1 only after the server was back. |
| 2026-12-05 | F6: `ROOMLERD_CREDENTIAL_ROTATION=0` in root's daemon's environment (its LaunchDaemon plist, reloaded), then removed and the daemon reloaded again (AC10, AC22) | with it, the running daemon's environment held the switch (also after the conversion's own restart of the daemon), and the conversion's last line read pending. The row was online, `Status` read `rekey_pending`, root's daemon asked nothing, and on the host the token generation read `equal`. Without it, at the reload at 03:15:58.35Z, root's daemon asked once and had the new credentials at 03:15:58.99Z: the generation read `higher (+1)` on the host and 1 on the server. The plist read equal to the copy kept before the change. |
| 2026-12-05 | F1 with two people, read on the published 0.4.244 on a fresh conversion (AC1, AC6, AC22) | a lab Mac guest, enrolled fresh: root's daemon in a lab tenant; a first person with a primary in the same tenant and an `[[orgs]]` entry in a second lab tenant; a second person, signed in through the desktop, with a per-user primary in a third lab tenant, and signed out again before the conversion. `sudo roomlerd one-row --yes` retired the first person's primary and moved both other enrollments, the second person's primary under its server's label. Its last line for each moved label read `new credentials, in place`. On the host, for each moved identity, root's token against the kept record's read `different` and the token's generation `higher (+1)`; the first person's key epoch read `higher (+1)` and its WireGuard secret `different`, and the second person's key epoch `higher (+1)` (its kept record held no WireGuard secret to compare). Both moved rows were online at 04:45:33Z. |
| 2026-12-05 | F2's ping: after F1, the moved org's overlay turned on by `roomlerd org overlay` and a daemon restart, then a peer in the same tenant pings the moved row's address (AC2) | the peer was a second lab Mac guest, enrolled in the moved row's tenant with its overlay on (an OS tunnel). Its system `ping` got 5 of 5 echo requests answered (04:49Z). The moved entry's userspace stack answers echo itself, so each reply crossed the tunnel both ways. The moved row kept its node id and address. |
| 2026-12-05 | F8, its SSH half: F5's shape (a second conversion, after a `--revert`, with `ROOMLERD_CREDENTIAL_ROTATION=0` in the conversion's own environment only), and a roomler SSH connection from the peer to the first person's moved row, opened within the clean-run threshold and held past it (AC7) | the connection opened at 05:06:48Z, inside the clean-run threshold of root's daemon's start at 05:05:53Z. Past the threshold, `one-row.log` held one recorded line for each moved label (05:10:58Z). `roomler status` read `rekey_pending` for the moved label at every read from 05:11:55Z to 05:18:48Z, while the daemon's live work counted one SSH connection and the client was alive (05:12:42Z, 05:19:12Z). A first read at 05:11:31Z, 33 s after the record, still read `current`; the status showed the record by the next read, 56 s after it, so that first read is not counted. The connection was not cut: root's log had no re-key line for that label while it was open. The client was stopped at 05:19:39Z, and root's daemon closed the session at 05:21:42Z. 1.6 s later the re-key began (`re-key: ending this connection`, the label's own connection to the server) and asked for new credentials. The server answered 429: the first conversion had rotated this row 41 min earlier, and a device gets at most one first rotation an hour. The entry went back to `pending` for an hour, as the spec says. The next look, at 06:21:45Z, had them: the label's `credential rotation: new credentials in use` at 06:21:46Z, and `Status` then read `current`. Root's token against the kept record read `different`, its generation `higher (+1)`; the second person's moved label likewise, at 06:21:56Z. The remote-control half was not read in this run. |
| 2026-12-05 | the server's side of F1's second person and F8: one bounded database read after both guests ended (AC2, AC6, AC7) | every row was enrolled fresh at generation 0. Each moved row read 2 (F1's re-key and F8's), root's own row 0 and the peer's row 0. The last `credential_rotation` order of the moved row F8 drove read `rotated`, answering that order; the second person's moved row's order read `rotated` too. The first person's moved row's overlay node was found, and its ledger's newest retired key carried the reason `rotate`. |
| 2026-12-05 | a finding of F8's read: `Status`'s `credentials` after a record root's daemon writes while it runs (#4876) | the word is a value each moved enrollment's loop sets at a look: step 1 before the connect, and step 2's poll on the open connection, every 60 s while the word reads `current` and every 10 s while it reads `rekey_pending`. A conversion's own record is written before it restarts root's daemon, so the first look reads it. P4's record is written past the start's 300 s gate, while the loops are connected, so `Status` reads `current` until the loop's next poll, up to a minute after the record, although the entry is `pending` and the word's own definition gives `current` only when nothing is left to do. F8 read `current` 33 s after such a record and `rekey_pending` 56 s after it. Only the word lags: the re-key's own first look is that same poll, as the design has it. The fix (#4876): `Status` now reads each moved enrollment's word from `rekey.json` itself when it is asked (`StatusCell::word`, one read per call, with no lock taken), so an entry reads `rekey_pending` from the moment it is recorded, whoever records it. The loop's poll keeps its own pace, so the re-key's timing is as before. Not yet read in the field. |
