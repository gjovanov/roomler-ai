# FR-159: A tunnel client's identity comes from the machine it runs on, not from `$HOSTNAME`

**Issue:** [#4511](https://github.com/gjovanov/roomler-ai/issues/4511) · **Status:** claimed 2026-11-27, from
[#4479](https://github.com/gjovanov/roomler-ai/issues/4479). P1, the server, is built
([#4522](https://github.com/gjovanov/roomler-ai/pull/4522)) and live in production since 2026-11-27; its switch is
on. P2, the clients, merged on 2026-12-04 ([#4838](https://github.com/gjovanov/roomler-ai/pull/4838)) and shipped on
2026-12-05 in 0.4.245 of all three lanes, from one commit: the setup wizard at 13:30Z, the agent at 13:58Z and the
tunnel client at 22:44Z. A wizard run on Windows in the hours between installs a tunnel client that does not find
the config it wrote ([#4884](https://github.com/gjovanov/roomler-ai/issues/4884), read from the code; § Phases).
P3, the field reads, is started: its plan was ruled on 2026-12-05, and none of its cells has been read on P2's
clients yet. P0's reads are done; P4 is not started. D1–D5 were ruled on #4511 on 2026-11-27, as recommended, and D6
on 2026-12-03 (§ Where the id is kept).
**Builds on:** [#3328](https://github.com/gjovanov/roomler-ai/issues/3328) (a known machine id re-enrolls only for its
owner or for a device manager), [FR-103](FR-103-device-credentials-renew-themselves.md) (the token generation a
removal advances)
**Related:** [#3934](https://github.com/gjovanov/roomler-ai/issues/3934) (the sibling: a host name read from the
environment, fixed in #4480), [FR-129](FR-129-guided-cross-platform-installer.md) B2 (the macOS root half's machine id,
from the hardware)

**Anchors:** read on master `21f0923b0` (2026-11-27), in the tree. The ones P2 moved or added were read again on its
pull request, [#4838](https://github.com/gjovanov/roomler-ai/pull/4838), on 2026-12-03: the facts, D6, One function,
the kill switches and P2's tests.

## Goal

1. Two machines never share a tunnel client unless someone means them to.
2. A machine that enrolls again gets its own client back: no second row, and no row lost.
3. Every client enrolled before this FR keeps its row. Its first enrollment with an FR-159 client revives that row.
4. Old and new mix. An older client against a newer server, and a newer client against an older server, behave as
   they do today.

The owner scope of #3328 stands throughout: nothing here lets anyone revive a row they cannot revive today. Nor does
anything here put the server in a data path: it reads one more field at enrollment, and a tunnel's bytes travel as
they do today.

## Evidence

From #4479, every anchor read again on master `21f0923b0`.

- **What the client sends.** `roomler enroll` sends `derive_machine_id(&machine_name)`
  ([`agents/roomler-cli/src/cli.rs:1189`](../../agents/roomler-cli/src/cli.rs#L1189)). The derivation hashes the
  typed name, `hostname_lossy()`, the OS and the architecture (`cli.rs:1228-1243`). `hostname_lossy` reads the
  `HOSTNAME` variable on Unix and `COMPUTERNAME` on Windows, and falls back to `unknown` (`cli.rs:1245-1258`).
  `--name` is required (`cli.rs:84-93`), so the name is whatever the person typed.
- **The wizard's copy.** `crates/roomler-setup-core/src/tunnel_enroll.rs:106` sends the same derivation, copied byte
  for byte (`tunnel_enroll.rs:151-165`, the variable at `:167-180`). The wizard fills the name with the OS host name
  (`agents/roomler-setup/src/commands.rs:539-547`), so on that road a collision needs two machines with one host name.
- **Why the variable is often `unknown`.** bash sets `HOSTNAME` as a shell variable and exports it only when a startup
  file does; zsh, the macOS shell, does not set it; `sudo` resets the environment; an app started from a desktop
  session does not get it.
- **What the server does with the id.** It looks the row up by `(tenant_id, machine_id)`
  (`crates/modules/network/src/routes/tunnel.rs:177-180`), live or removed, because the unique index covers removed
  rows (`crates/modules/network/src/lib.rs:727`, `crates/services/src/dao/tunnel_client.rs:70-73`). A row it finds is
  revived (`routes/tunnel.rs:215-229`) within `revive_scope` (`routes/tunnel.rs:313-343`), and the token is minted at
  the row's `token_gen` (`routes/tunnel.rs:283-288`), which `rehydrate` leaves alone (`tunnel_client.rs:94-95`). Only
  a removal advances it (`tunnel_client.rs:369-379`).
- **The three cases of #4479,** when a second machine sends an id the organization already has:
  1. the same person, the first client live: one row and two valid tokens; the list shows one client, the cap counts
     one, and removing the row ends both;
  2. another person: 409 `SOMEONE_ELSES_TUNNEL_CLIENT` (`routes/tunnel.rs:101-104`), although it is another machine;
  3. a holder of `MANAGE_AGENTS`: as case 1, and the row keeps its owner.
- **One more consequence, from the code.** The hub keeps one socket entry per row for the overlay broker
  (`crates/modules/network/src/tunnel.rs:96-102`). Of two machines on one row, the one that connected last holds it.
- **The client keeps no id today.** `TunnelConfig` holds the server, the token, the name and the plaintext flag
  (`agents/roomler-cli/src/config.rs:15-40`). Both writers build it fresh and replace the file
  (`cli.rs:1214-1220`, `agents/roomler-setup/src/orchestrator_tunnel.rs:378-388`), and the renewal parses the file and
  saves it again (`config.rs:208-228`), which drops any key the binary does not know.
- **The comparison.** The daemon's own id hashes `gethostname(3)`, the OS, the architecture and the config path
  (`crates/agent-core/src/machine.rs:33-44`, the host name at `:49-70`; on Windows that is the variable again,
  `:64-69`). The macOS root half takes its id from the hardware (`machine.rs:100-156`), and states the rule this FR
  follows (`machine.rs:169-174`): two machines on one row is the failure that must not happen; a fresh row after a
  reinstall is the one that may.
- **What is not known** (#4479): how many rows were derived from `unknown`, and whether any organization has two
  machines on one row today. The id does not say it, but the server can compute the `unknown` derivation from a row's
  own name and OS and compare: that is P0's read R3.

## Design

### Where the id comes from (D1)

| case | (a) derived from the machine, as the daemon's | (b) kept: random, made once | (c) kept, seeded from the machine |
|---|---|---|---|
| two machines, one name, no variable (#4479) | holds, unless they share a host name | holds | holds, unless they share every fact |
| clones of one template, not renamed, enrolled after the clone | **one row** | holds | **one row**: they share the facts |
| a clone of an enrolled machine, renamed, enrolls again | holds | holds, through the binding below | holds |
| the same machine, its config folder lost | holds | **a new row**; the old one stays, offline | holds |
| a machine renamed (Linux, Windows) | **a new id**: the host name enters it | **a new id** at its next enrollment: the host name is in the binding. The old row stays, offline, and the line at enrollment names it | **a new id**: the host name is one of the facts |
| a Mac on another network | **a new id**: the host name follows the network (`machine.rs:20-23`) | holds | holds, with the hardware UUID |
| two people on one machine | holds (the config path) | holds | holds |
| a container created again | a new id each time, as today | a new id, unless a volume keeps the file and the host name is fixed (a set `--hostname`, a StatefulSet's stable pod name) | a new id each time |

**Recommended: (b), with (c)'s read of the machine used as a binding, not as the seed.** At its first enrollment a
client makes a random 128-bit `instance_id` (32 lowercase hex, the shape today's id has) from the OS's random source,
and keeps it. (a) and (c) both put clones on one row, the failure that must not happen, and (a) also makes a new id
when a Mac changes networks. (b) fails only where a new row may happen: after the folder was lost, or after the
machine was renamed, which the person sees and removes.

**The binding.** Beside the id the file keeps a hash of facts about the machine it was made on. An enrollment that
finds a file whose hash names another machine (a copied or restored profile, a renamed clone) makes a new id. The
facts, read from the OS and never from the environment:

| OS | the facts, as P2 reads them (`machine_facts`, `agents/roomler-cli/src/identity.rs:281`) |
|---|---|
| Linux | `gethostname(3)` (`roomler_node_core::machine::hostname`), and `/etc/machine-id` (else `/var/lib/dbus/machine-id`) when it can be read |
| macOS | the `IOPlatformUUID`, and on a virtual Mac the permanent `en0` address: the root half's facts (`read_mac_hardware`, `crates/agent-core/src/machine.rs:403`). Never the host name, which follows the network |
| Windows | the computer name the OS gives, `GetComputerNameExW(ComputerNamePhysicalDnsHostname)`: the type the `gethostname` crate reads, so the name the wizard pre-fills (`cmd_default_device_name`, `agents/roomler-setup/src/commands.rs:537-541`). And the `MachineGuid`, through the 64-bit registry view. Both from `read_windows_facts` (`machine.rs:102`), new in P2; nothing from a variable |

The facts are hashed with a fixed tag (`roomler/tunnel-client-instance/v1`; `fact_hash`, `identity.rs:261`), as
`machine-id(5)` asks of any use of the machine id, and the hash stays on the machine: the server never sees it. A fact
the host does not have hashes as empty, so a host that never had one keeps its id. Both roads, `roomler enroll` and the
wizard, run the same code on all three OSes (below).

**A fact that could not be read** (P2's review, finding 2). Each fact is hashed apart, with the tag and its name, and
the file keeps one hash per fact. The readers tell a fact the host does not have
from one whose read failed this time: on Linux a missing machine-id file is none and any other error could not read
(`machine_id_from`, `identity.rs:313`); on Windows a `MachineGuid` value that is not there is none and any other status could not
read (`guid_read`, `crates/agent-core/src/machine.rs:175`); on macOS a `read_mac_hardware` error could not read either
fact, and a virtual Mac's `en0` address that was not found could not be read (`mac_facts`, `identity.rs:330`); a host name the OS
does not give could not be read. An enrollment compares only the facts it read: a read fact that differs makes a new
id, and one that could not be read is skipped. After a failed read nothing is written: with no well-formed file, with
a file from another machine, or with a file and not one fact read, the request carries no `instance_id` that time, and
one line says why. The next enrollment that reads every fact makes the id.

### Cloned VMs

- **Cloned before enrollment** (a template). Each clone makes its own id at its first enrollment, so two clones are two
  rows whatever they share. That includes the computer name two Windows clones share today, which with the wizard's
  default name gives them one row on master.
- **Cloned after enrollment.** The clone carries the original's config folder: its token and its id file. Until the
  clone enrolls again the two are one client, because they hold one credential, and no id changes that (out of
  scope). When the clone enrolls again, its binding no longer matches if it was renamed or got its own machine id, so
  it makes a new id and gets its own row.
- **A clone that keeps every fact** is the same machine from inside, as `machine.rs:122-125` says of a Mac. Renaming
  it, or deleting its id file, makes it a machine of its own.

### Where the id is kept (D6)

**Ruled on #4511 on 2026-12-03:** in a file of its own beside `config.toml`, and on Windows both files live in the
local, non-roaming app-data folder (`%LOCALAPPDATA%`). A client that finds its config in the old place moves it to the
new place once, before it first reads or writes the id, and leaves no copy behind. Linux and macOS keep their paths.
An id bound to the machine it was made on must not follow a roaming profile to other machines, and the config moves
with it so that the two files stay together.

The file is `<config file name>.instance-id` beside the config, or beside the given path for `--config <path>`
(`id_file_path`, `agents/roomler-cli/src/identity.rs:73`), owner-only and replaced atomically, as the config is
(`write_private_atomic`, `agents/roomler-cli/src/config.rs:633`). Not inside `config.toml`: every released writer of
that file either replaces it whole (`roomler enroll` and the wizard before P2) or parses and saves it again (the
renewal, `save_renewed_token`, `config.rs:609`), so an older binary's next token renewal would drop the id, and the
next enrollment would make a new one and a new row. A file none of them knows survives all of them.

- Two config files on one machine are two clients, with two ids.
- A client configured from the environment (`ROOMLER_TUNNEL_SERVER` and `ROOMLER_TUNNEL_TOKEN`, `from_environment`,
  `config.rs:579`) never enrolls, so it keeps no id.
- When a client makes a new id while its config already holds a token for another row, it says so and names that
  row (`left_behind`, `identity.rs:379`), so the person can remove it if no other machine uses it. The row is read from
  the old token's `sub` without verifying it, only to name it (`unverified_subject`,
  `agents/roomler-cli/src/credential.rs:74`). The line says the client enrolled with an id of its own only when the
  answer's `keyed_by` is `instance_id`; keyed the old way, it names the row all the same (P2's review, finding 7).

**The paths.** On Windows the config is `config.toml` in `ProjectDirs::config_local_dir()` (`default_config_path`,
`config.rs:102-116`); before P2 it was the same file in `config_dir()`, the roaming folder (`roaming_config_path`,
`:130`). Both come from the OS's known folders, never from the environment. The full paths are in
[tunnel-install.md](../tunnel-install.md#4-enroll-the-tunnel-client).

**The move** runs on Windows once per start, before anything reads or writes the config or the id (`settled_config`,
`config.rs:157`; `settle`, `:242`), unless `ROOMLER_TUNNEL_CONFIG_MOVE=0` turns it off (§ Kill switches). The new
place always wins, and modification times decide nothing. Before anything in the old place is moved, copied, removed or
said not to be used, the two places are compared (`one_place`, `:279`):

| the old place | the new place | the result |
|---|---|---|
| nothing | anything | the new place |
| the new place's file under another name: one path, or folders that resolve to one (a link, or the two app-data folders set to one) | the same file | the new place, with nothing moved or removed. When a folder cannot be resolved, nothing is touched either: the new place is used if it holds a config, else the old, and one line says why (`uncompared`, `:293`) |
| a config | nothing | moved: renamed, else copied owner-only and atomically and then removed (`move_config`, `:335`). When neither can be made (a locked file, no rights, a disk error), the old place is used for this run, one line says why, and the next start tries again. No config is lost, and none is enrolled twice. When the copy is made but the old file cannot be removed, the copy's hash is kept beside the new config, in `config.toml.old-copy` (`copy_marker`, `:470`; `remove_copy`, `:445`) |
| a config | a config | the new place. The old file is removed only when it is a copy: the bytes a failed removal marked, unchanged, so that a token renewed meanwhile changes nothing; or, with no mark, a token byte-equal to the new file's. A marked file whose bytes changed (a writer from before P2) is not a copy, and its mark goes. Otherwise both are left, and one line says once per start that the old one is not used, and which of the two to delete (`both_places`, `:388`). A token that cannot be read, or is empty, counts as another client's |
| a link or a folder | nothing | used where it is, never moved or removed, and said |
| a link or a folder | a config | the new place; the old one is left, and said not to be used |

- **Why the token, and not the row.** Two configs that name one row can still be two enrollments, because a revived
  row keeps its id: only a byte-equal token makes the old file a copy.
- **Probes move nothing.** The wizard's Welcome probe and its preflight row find a config with `found_config_path`
  (`config.rs:200`): the new place, else the old.
- **Writers from before P2.** The setup lane ships on its own tags, so for a while a wizard from before P2 can still
  write the old place after a P2 client has moved the config; and a `roomler` from before P2 looks only in the old
  place. A rollback of the agent or tunnel lane past P2 does this to every moved client: a release from before P2 finds
  no config for it until the roll-forward, or until it is enrolled again. No copy is kept for their sake. Their fresh
  enrollment in the old place meets the config in the new one: the new place wins, and the line says that the old one
  is not used.
- **A roaming profile used on several machines.** The first machine whose client moves the config keeps it. Once the
  profile has synced, its other machines find no config, and each one enrolled there is a client of its own.
- **The wizard, elevated or not.** Its tunnel role is closed when it runs elevated as another account
  (`role_open_here`, `agents/roomler-setup/src/role.rs:279-285`), so an elevated tunnel run is the person's own, and
  its known folders are that person's.
- **The uninstall** (`install.ps1 -Uninstall`) keeps the client's `config` folder and removes the rest of its install
  folder, so a reinstall is the same client (`scripts/install.ps1:595-603`). The served script must be live no later
  than the agent release that carries P2's client.

### One function, both roads (P2)

`roomler-cli` owns the identity: one function returns the request's two ids, today's `machine_id` and the
`instance_id` (`enroll_ids`, `agents/roomler-cli/src/identity.rs:90`). `roomler enroll` (`enroll_cmd`,
`agents/roomler-cli/src/cli.rs:1414`) calls it. The wizard's orchestrator calls it too
(`agents/roomler-setup/src/orchestrator_tunnel.rs:330`) and passes both ids to `tunnel_enroll::enroll`
(`crates/roomler-setup-core/src/tunnel_enroll.rs:101`), so `roomler-setup-core` stays free of the tunnel crate
(`tunnel_enroll.rs:11-13`). The wizard's copy of the derivation went in P2, and so did the file's pointers to code that
had moved. Its two environment reads went with the copy, and the wizard's test that lists every variable the wizard
reads (`every_override_the_wizard_reads_is_refused_when_elevated`, `agents/roomler-setup/src/launch.rs:777-796`) lost
its exemption for them; it scans the CLI's `identity.rs` and `config.rs` now, the tunnel role's own code.

Today's derivation stays, byte for byte, as the legacy value (`legacy_machine_id`, `cli.rs:1533`): the lowercase hex
of the first 16 bytes of SHA-256(name, 0, the variable or `unknown`, 0, OS, 0, architecture). It is how a row enrolled
before this FR is found. Its two environment reads stay in `cli.rs` (`hostname_lossy`, `:1552`), by design: they are
part of the hash, and the wizard's test does not scan that file. No new binary or library target comes with it, and
the new module's name, `identity`, carries none of the substrings Windows elevates (`.claude/rules/installers.md`).

- **`roomler enroll`** checks the server URL before it reads or makes an id, so a request that cannot be sent makes
  no file (`cli.rs:1426`).
- **The id file is written before the request**, so a request whose answer was lost sends the same id when it is
  tried again.
- **The answer's `keyed_by`** (AC5's client half, `keyed_note`, `identity.rs:351`): absent, from an older server, or
  `machine_id`, from a server whose switch is off, says the row was keyed the old way. The client says so and keeps its
  id; its next enrollment against a server that reads it claims the row.

### One organization per config

A tunnel config holds one server and one token (`config.rs:15-40`), so it is one organization's client. A person in
two organizations keeps two configs (`--config <path>`), and so two ids. A config enrolled into a second organization
carries its id there, as it carries today's hash. The daemon's own organizations (`[[orgs]]`, `docs/multi-org.md`)
are device rows, out of scope.

### The request and the answer

| field | today | an FR-159 client |
|---|---|---|
| `machine_id` | today's hash | today's hash, unchanged: every server keys by it |
| `instance_id` | absent | the kept id, 32 lowercase hex |

- An older server ignores `instance_id`: `TunnelEnrollRequest` (`routes/tunnel.rs:83-90`) does not refuse unknown
  fields, so it keys the row by today's hash, as it always has.
- A newer server refuses an `instance_id` that is not 32 lowercase hex characters: 400, before the spend.
- The answer to a request that carries an `instance_id` gains `keyed_by`: `instance_id`, or `machine_id` while the P1
  switch is off. A request without one is answered exactly as today. The clients' answer types ignore fields they do
  not know (`cli.rs:1209-1211`, `tunnel_enroll.rs:58-63`), and an older server never sends it, which tells a newer
  client it was keyed the old way.

### What the server stores (P1)

- `TunnelClient` (`crates/remote_control/src/models.rs:3545-3577`) gains `instance_id: Option<String>`, skipped when
  `None` and read as `None` when absent. Absent on a row means no FR-159 client has claimed it.
- `machine_id` keeps its meaning and is never written after the insert. A row enrolled before this FR keeps today's
  hash. A row an FR-159 client creates takes its `instance_id` as its `machine_id` too: unique under the existing index
  (`lib.rs:727`), and a value no older client can send.
- A new index in network's `index_plan` (`lib.rs:719-731`), never in `crates/db/src/indexes.rs`:
  `{tenant_id: 1, instance_id: 1}`, unique, partial on `{instance_id: {$type: "string"}}`. Like the `machine_id` index
  it covers removed rows (`tunnel_client.rs:70-73`): a removed client is revived in place, never inserted again, so
  the `deleted_at` partial of the overlay indexes does not apply here.

### How the server reads an enrollment (P1)

```mermaid
flowchart TD
    R["POST /api/tunnel-client/enroll"] --> I{"instance_id in the request?"}
    I -- "no: an older client" --> T["the path of today: the row by machine_id, revive_scope, the cap on a create"]
    I -- "yes" --> A{"a row holds this instance_id?"}
    A -- "yes, live or removed" --> V["revive within revive_scope, or 409"]
    A -- "no" --> L{"a row has the machine_id of the request?"}
    L -- "no" --> C["a row of its own: the cap, the spend, the insert"]
    L -- "yes, claimed by another install" --> C
    L -- "yes, unclaimed" --> Q{"revive_scope"}
    Q -- "in scope" --> K["claim: the revival and the instance_id in one update"]
    Q -- "live, owned by someone else" --> C
    Q -- "removed, out of scope" --> X["409 REMOVED, as today"]
    K -- "matched nothing: a concurrent claim won" --> C
```

| request | the row found | outcome |
|---|---|---|
| no `instance_id` | by `machine_id`, or none | exactly today's path, and no `instance_id` is written |
| `instance_id` | a row holds it, live or removed | revived within `revive_scope`, or its 409 |
| `instance_id` | none holds it; a row has the request's `machine_id` and no `instance_id`, in scope | **claimed**: today's revival, and the row gets the `instance_id` in the same update, which matches only while the row has none |
| `instance_id` | that row is live and someone else's | a row of its own (D4) |
| `instance_id` | that row is removed, and outside scope | 409 `REMOVED_TUNNEL_CLIENT` (`routes/tunnel.rs:109-111`), as today (D4) |
| `instance_id` | that row holds another `instance_id` | a row of its own |
| `instance_id` | no row at all | a row of its own |

- **A row of its own** is a create: the cap (`routes/tunnel.rs:186-204`), then the spend, then the insert.
- **#3328's order holds:** every refusal comes before the spend (`routes/tunnel.rs:210-213`), and the token is spent
  once on every path.
- **A claim that loses a race** (its update matches nothing because another claim won) becomes a create. The cap for
  it is read before the spend, so a claim path reads the cap too. The DAO tells a lost claim from a lost scope by
  reading the row again; a lost scope is refused 409 as today. A row read again that holds this request's own
  `instance_id` (one config enrolling twice at once, with two tokens) is a revival of it, not a create: the unique index
  on `instance_id` would refuse that insert.
- **The decision is one pure function** of the request, the row found by each id, the scope's answer and the cap's
  answer, so the table above is its test.

A row two machines share today splits over two enrollments:

```mermaid
sequenceDiagram
    participant X as machine X, FR-159 client
    participant S as server
    participant Y as machine Y, FR-159 client
    Note over X,Y: before - both send machine_id L, and both hold tokens for row R
    X->>S: enroll with machine_id L and instance_id Nx
    S->>S: no row holds Nx, R has L and no instance_id, in scope
    S-->>X: R revived and now holding Nx, the token at the generation of R
    Note over Y: Y keeps working on R with its old token (D3)
    Y->>S: enroll with machine_id L and instance_id Ny
    S->>S: no row holds Ny, R has L but holds Nx
    S-->>Y: a new row keyed by Ny, which the cap counts
```

### The migration: the two roads of #4479 (D2)

| | road 1: the client sends again the id it enrolled with | road 2: the client sends the old id beside the new, and the server revives by either |
|---|---|---|
| what a client enrolled today sends | today's hash, computed again and then kept, because its config holds no id (`config.rs:15-40`) | today's hash in `machine_id`, and its own `instance_id` |
| a row two machines share today | stays shared for good: both machines compute one hash and keep it | splits over two enrollments: the first to enroll claims it, the second gets a row of its own (the diagram above) |
| the plan's cap | unchanged: no row is added | a claim takes no slot; a split takes one, and at the cap it is refused 403 before the spend |
| the owner scope | unchanged: today's lookup | every revival, by either id, goes through `revive_scope`; D4 for a legacy row of someone else |
| `token_gen` | unchanged | unchanged: a claim mints no new generation (D3) |
| the server | no change | P1 |
| an older server | works | works: it reads only `machine_id` |

Recommended: road 2, without an end date (D5). Road 1 alone keeps every collision that exists today, because the id it
keeps is the colliding one.

### The owner scope (#3328)

Every revival, by either id, runs `revive_scope` on the row found, and the write holds the same scope
(`ReviveScope`, `tunnel_client.rs:18-27`). A new id never revives another person's row.

What D4 changes: a client that brings its own `instance_id` and meets someone else's live legacy row is no longer
refused. The legacy match is only a guess that the row is the client's own, and refusing it is case 2 of #4479. A row
of its own grants nothing a new name does not grant today: any member may mint a tunnel enrollment token
(`routes/tunnel.rs:58-81`, the gate at `:66`), and a new name makes a new row. A row's restrictions, its removal and its
quarantine, bind the row, as they do today. A machine with a new identity is a new client.

The 409 sentences: `SOMEONE_ELSES_TUNNEL_CLIENT` (`routes/tunnel.rs:101-104`) advises enrolling under a different
name. For a row found by its `instance_id` another name changes nothing, so that path gets its own sentence: enroll
from another config, or ask the client's owner or an administrator. A legacy match keeps today's sentences, and there a
different name still works, because the name is in the hash. The doc comment that a client-side rename enrolls a new
row (`routes/tunnel.rs:602-604`) is true only of an older client: for an FR-159 client, enrolling again under another
name renames its row, unless an administrator set the name.

### The plan's cap

A claim revives a row and takes no slot. A split, the second machine of a shared row getting its own, is a create and
takes one (`routes/tunnel.rs:186-204`): an organization at its cap is answered 403 before the spend, with today's
sentence. That is the honest count, because two machines are two clients. The plan compliance report counts live rows
the same way (`crates/modules/saas/src/plan_compliance.rs:126`).

### `token_gen` (D3)

A claim mints no new generation. Its token is minted at the row's generation (`routes/tunnel.rs:283-288`), as on every
re-enrollment today (`tunnel_client.rs:94-95`).

**What the other machine on a shared row sees: nothing.** Its token keeps working on the row, its sessions stay up,
and it moves to a row of its own at its own next enrollment with an FR-159 client. Until then it shares the row as it
does today: the list shows the row with whichever machine enrolled last, and removing the row ends both.

The alternative, a claim that advances the generation, refuses the other machine at its next connect
(`rc:tunnel.revoked`, close 4003, `crates/modules/network/src/tunnel.rs:2161-2176`) or its next renewal
(`routes/tunnel.rs:442-449`). It is not cut mid-session, because the 60 s re-check reads only `deleted_at` and the
status (`tunnel.rs:1640-1645`). It must then enroll again, and if it runs an older client it finds the row by
today's hash and lands on it again. That is an outage that fixes nothing, so it is not recommended.

### Old and new together

| | an older server | a newer server |
|---|---|---|
| **an older client** | today | today: the row by `machine_id`, and no `instance_id` written. It can revive a claimed row, as the same machine with an older binary or a machine still sharing the row would today |
| **a newer client** | today: `instance_id` ignored, the row keyed by today's hash. The client keeps its id file, and its first enrollment after the server is updated claims the row | this FR |

The server is the arbiter. An absent `instance_id` in a request is an older client. An absent `instance_id` on a row
is a row nobody has claimed. A newer server answers `keyed_by` to every request that carries an `instance_id`, and an
older one never does. Self-hosters run older servers, so a newer client must work against one: it does, as today's
client.

### The overlay node and the row's `machine_id`

A tunnel client's overlay node is keyed by its row's `machine_id`. The join reads it from the row
(`crates/modules/network/src/overlay.rs:302-307`), names the node from it (`overlay.rs:335`), checks the WireGuard key
against it (`overlay.rs:362`, `crates/services/src/dao/overlay_node.rs:121-137`), and a removal releases the node by it
(`overlay.rs:1917-1943`, through `end_tunnel_client` at `routes/tunnel.rs:708-733`). Writing a new `machine_id` on a
row would leave its node under the old one: no removal would release it, and the client's next join would be refused
`wg_key_taken_by_other`. So a claim writes `instance_id` and never touches `machine_id`. On master no `WgKeypair` is
made under `agents/roomler-cli/src`, so the CLI built from master joins no overlay of its own; the rule holds for any
row that has a node.

### The composition baseline

P1 adds an index to `tunnel_clients`, so the index plan for both `multi_block` values moves
(`crates/tests/fixtures/composition.baseline.json:2912` and `:4915`). P1 re-records the baseline with
`COMPOSITION_UPDATE=1` and a commit message that names the index. No route, method or wire name moves: `instance_id`
is a field of an HTTP body and `keyed_by` a field of its answer. P2 does not move the baseline.

### Kill switches

| phase | switch | off means |
|---|---|---|
| P1 | `ROOMLER__RC__TUNNEL_INSTANCE_ID` (`RcSettings`, `crates/config/src/settings.rs:967`), default on | the server looks every request up as an older client's, by `machine_id` alone, writes no `instance_id`, and answers `keyed_by: machine_id` to a request that carried one. A row keyed by an instance id is then not found by today's hash, so its client gets a new row at its next enrollment: the switch is for a P1 fault, not a setting to leave off. On by default is safe, because nothing sends the field before P2 |
| P2 | `ROOMLER_TUNNEL_INSTANCE_ID=0` on the client (`agents/roomler-cli/src/identity.rs:93`) | no id file is read or made, and the request carries no `instance_id`. The wizard takes it only when not elevated: it is one more `ROOMLER*` variable `distrusted_variable` refuses (`agents/roomler-setup/src/launch.rs:254`), and the wizard's test finds it in `identity.rs` (`launch.rs:777-796`) |
| P2 | fail-open, always | a client that cannot read or write its id file enrolls as an older client does, and says why |
| P2 (D6) | fail-open, always | a Windows config that cannot be moved is used where it is for that run, one line says why, and the next start tries again |
| P2 (D6) | `ROOMLER_TUNNEL_CONFIG_MOVE=0` on the client (`settled_config`, `agents/roomler-cli/src/config.rs:163`) | no config is moved, copied or removed: the client uses the config in the new place when there is one, else the old place, where a client from before P2 looks (`settle_unless_off`, `:220`). The wizard takes it only when not elevated, as it takes the id's switch, and the same test finds it in `config.rs` |

P0 and P3 read and change nothing. P4 is docs.

### Tests, RED first

**P1, integration**, in `crates/tests/src/tunnel_enroll_tests.rs` beside #3328's tests (its `enroll` helper at `:64`
gains the instance id):

| test | RED on master because |
|---|---|
| two installs with one legacy hash get two rows | master revives the first one's row: one row |
| an install revives its own row, whatever its legacy hash says | master keys by the hash: two rows |
| an unclaimed legacy row is claimed once, by the first install that brings it | master writes no `instance_id` |
| someone else's live legacy row: a new install gets a row of its own, and that row is left as it was | master answers 409 (D4) |
| a split meets the cap, 403 before the spend | master revives, so there is no 403 |
| two concurrent claims leave one claim and one new row, and no row with two ids | master: one row |
| an `instance_id` that is not 32 lowercase hex: 400, and the token unspent | master ignores the field: 200 |

Guards, green on master and after: a request without `instance_id` is answered as today (#3328's tests, unchanged); a
removed legacy row stays 409 `REMOVED_TUNNEL_CLIENT` for its owner without the permission; the switch off answers as
today. The decision function gets a table test in the network module, one case per row of the outcome table.

**P2, unit**, in `roomler-cli`. The seam's first commit returns today's request (today's hash, no `instance_id`, the
config where it is), so each test is RED on master's behaviour, on an assertion of its own, and GREEN on P2:

| test (`identity::tests`, unless named) | what it holds |
|---|---|
| `the_id_does_not_follow_the_host_variable` | one config folder, the variable set and then not set: one id (master's changes) |
| `two_config_files_on_one_machine_are_two_clients` | one name and one environment, two config files: two ids (master's are equal) |
| `the_typed_name_does_not_enter_the_id` | master's changes with it |
| `a_file_bound_to_another_machine_is_replaced_and_one_bound_here_is_kept` | the binding |
| `an_id_file_that_cannot_be_read_or_written_means_no_id_and_says_why` | fail-open: no `instance_id`, and the enrollment goes on |
| `the_id_file_is_replaced_atomically_and_its_unix_mode_is_owner_only` | the file: no temp file left, and on Unix mode `0600` |
| `the_switch_off_sends_no_id_and_makes_no_file` | `ROOMLER_TUNNEL_INSTANCE_ID=0` |
| `an_answer_without_keyed_by_was_keyed_the_old_way` | AC5's client half |
| `a_new_id_names_the_client_it_leaves_behind` | the left row, named by the old token's `sub` |
| `the_line_credits_the_clients_own_id_only_when_the_server_keyed_by_it` | that line, for each `keyed_by` an answer can carry |
| `a_failed_read_with_a_file_keeps_the_id_and_the_file` | a fact that could not be read, with a file: the id and the file's bytes are kept; with not one fact read, no id |
| `a_failed_read_with_no_file_sends_no_id_and_writes_no_file` | a fact that could not be read, with no file: no id and no file; the next full read makes them |
| `a_file_from_another_machine_is_caught_with_one_fact_unread` | the binding, with one of two facts unread |
| `an_absent_fact_hashes_as_empty` | a fact the host does not have, and each fact hashed under its name |
| `the_readers_tell_a_fact_not_there_from_one_not_read` | Linux's machine id and the macOS facts: none here, or could not read |
| `cli::tests::the_enroll_request_carries_the_instance_id_when_there_is_one` | the request |
| `credential::tests::a_subject_is_read_without_verifying` | the row a token names |
| `config::tests::the_windows_config_is_kept_in_the_local_app_data_folder` (Windows) | D6's path |
| `config::tests::a_config_only_in_the_old_place_moves_and_leaves_no_copy` | the move |
| `config::tests::a_config_already_in_the_new_place_is_left_as_it_is` | the move |
| `config::tests::a_move_that_fails_keeps_the_old_config_in_use_and_says_why` | the move's fail-open path |
| `config::tests::both_places_with_one_token_remove_the_old_copy` | both places: a copy |
| `config::tests::both_places_with_another_client_leave_both_and_say_so` | both places: another client |
| `config::tests::both_places_with_one_row_and_a_fresh_token_leave_both` | both places: one row, two enrollments |
| `config::tests::an_old_file_newer_than_the_new_one_changes_neither_answer` | modification times decide nothing |
| `config::tests::an_old_config_that_cannot_be_read_counts_as_another_clients` | an unreadable token |
| `config::tests::what_is_not_a_regular_file_is_never_moved_or_removed` | a folder, and on Unix a link |
| `config::tests::one_path_for_both_places_keeps_the_config` | one place under one path: nothing touched (P2's review, finding 1) |
| `config::tests::an_old_folder_that_links_to_the_new_one_keeps_the_config` (Unix) | one place under two names |
| `config::tests::places_that_cannot_be_compared_are_left_as_they_are` | folders that cannot be resolved: nothing touched |
| `config::tests::the_move_switched_off_moves_copies_and_removes_nothing` | `ROOMLER_TUNNEL_CONFIG_MOVE=0` |
| `config::tests::a_refused_rename_is_made_as_a_copy_and_the_old_file_removed` | the copy, when the rename is refused (finding 5) |
| `config::tests::a_refused_removal_is_said_and_the_next_start_removes_the_copy` | a removal refused: said, marked, and done at the next start |
| `config::tests::a_copy_left_behind_is_removed_after_a_renewal` | the mark outlives a renewal (finding 8) |
| `config::tests::a_marked_copy_whose_bytes_changed_is_left_alone` | a marked file another writer changed: not a copy |

The move's tests run on every OS, each in a test's own folders: no test reads the real app-data folders. Guards,
green on the seam and after: `cli::tests::the_legacy_machine_id_is_masters_byte_for_byte`, which pins the legacy hash
to values computed from master's derivation (the claim depends on it), and every existing test. In
`roomler-node-core`, `a_windows_machine_names_itself_from_the_os` reads the Windows facts' shapes, never their values,
and `a_windows_machine_tells_a_missing_guid_from_an_unread_one` maps the `MachineGuid` read's statuses; both run in
CI's Windows recorder job, whose filter names them (`.github/workflows/ci.yml:2350`).
In the wizard's mechanics crate, `the_request_carries_the_instance_id_only_when_there_is_one` and
`keyed_by_is_read_when_the_answer_has_it`; in the wizard, `the_id_binds_the_computer_name_this_wizard_prefills`
(Windows).

**The wizard's test** (`launch.rs:777-796`): with its exemption deleted it is RED on the seam, on `HOSTNAME`, which
the wizard's copy of the hash read, and GREEN on P2.

### Field cells (vmtest)

On the vmtest org. Each cell marked RED is read on the current release and the current server first (P0), and GREEN on
P1's server with P2's clients (P3). Rows are counted from the org's tunnel-client list (`GET
/api/tenant/{tenant_id}/tunnel-client`, as the org's admin), never from the database.

| cell | what | RED, current release | GREEN |
|---|---|---|---|
| F1 | two Linux guests in one org, one person's tokens, the same `--name`, `HOSTNAME` not set (`env -u HOSTNAME`) | one row, and the tunnels of both guests work on it | two rows |
| F2 | one Linux guest, enrolled with `HOSTNAME` set, then again with it not set | two rows | one row |
| F3 | a client enrolled on the current release, updated, then enrolled again in the same environment: Linux, macOS (zsh never sets the variable) and Windows (through the wizard) | a guard, not RED | the same row id, `keyed_by: instance_id`, no new row |
| F4 | F1's pair, carried over the update, both enrolling again | F1's one row | two rows, and the first to enroll keeps the original row id |
| F5 | Windows unchanged: two guests under distinct names, then one enrolled again | two rows, then two | the same |

### P0: the coordinator's read

Workers never read production, so this read is the coordinator's. It is bounded, counts only, run from outside the
database pod, and nothing it reads by name leaves the reading process.

- **R0.** `db.tunnel_clients.estimatedDocumentCount()`, first.
- **R1, rows per OS, live and removed:**
  `db.tunnel_clients.aggregate([{ $group: { _id: { os: "$os", removed: { $ne: [{ $ifNull: ["$deleted_at", null] }, null] } }, n: { $sum: 1 } } }])`,
  six groups at most.
- **R2, names on more than one live row of an organization,** counted per OS:
  `db.tunnel_clients.aggregate([{ $match: { deleted_at: null } }, { $group: { _id: { t: "$tenant_id", name: "$name", os: "$os" }, n: { $sum: 1 } } }, { $match: { n: { $gt: 1 } } }, { $group: { _id: "$_id.os", names: { $sum: 1 }, rows: { $sum: "$n" } } }])`.
  The row stores no architecture (`models.rs:3545-3577`), so the group is `(tenant, name, os)`. This is not a count of
  collisions. Rows that share a name are machines, or environments, that got different ids; a collision leaves one
  row, and no count of rows shows it. R2 counts name reuse: the machines a missing variable would have put on one row.
- **R3, rows derived from `unknown`,** counted per OS. For each live row, the `unknown` derivation of its own name and
  OS is computed for each architecture the CLI ships for and compared with its `machine_id`. A row whose name an
  administrator set (`name_admin_set`) cannot be tested and is counted apart. In mongosh:

  ```js
  const c = require('crypto');
  const id = (n, os, a) => c.createHash('sha256')
    .update(Buffer.concat([Buffer.from(n), Buffer.from([0]), Buffer.from('unknown'), Buffer.from([0]),
      Buffer.from(os), Buffer.from([0]), Buffer.from(a)]))
    .digest('hex').slice(0, 32);
  const out = {};
  db.tunnel_clients.find({ deleted_at: null }, { name: 1, os: 1, machine_id: 1, name_admin_set: 1 })
    .limit(R0_COUNT + 100) // R0_COUNT: the count R0 read
    .forEach(r => {
      const k = r.os + (r.name_admin_set ? ' renamed'
        : ['x86_64', 'aarch64'].some(a => id(r.name, r.os, a) === r.machine_id) ? ' unknown' : ' other');
      out[k] = (out[k] || 0) + 1;
    });
  printjson(out);
  ```

R3 is the size of the problem: each `unknown` row is one that any second machine of its organization under its name,
OS and architecture would have joined. R1 and R3 together say how many rows the claim will meet, and R3 read again
later decides D5.

## Phases

Ship order: P0, then P1 (a server that reads an absent field as today can go before any client sends one), then P2 in
the agent, tunnel and setup lanes, then P3 and P4. Each code PR carries its own docs; P4 checks that they are whole.
P2's setup wizard must be live no later than the first agent or tunnel release that carries P2's client: a wizard from
before P2 that enrolls after the move writes the old place, where the moved client does not use it. The converse holds
too (anchors at `519edf436`, the commit of the three 0.4.245 tags, unless another tag is named): the tunnel lane must
carry P2 no later than the wizard, because the wizard installs the newest tunnel release, whatever its own version.
Its tunnel role asks the server for the asset `latest` (`agents/roomler-setup/src/orchestrator_tunnel.rs:150-153`),
and the server answers with the newest stable `tunnel-v*` release (`pick_release`,
`crates/modules/fleet/src/tunnel_release.rs:204-213`). So the wizard and the tunnel client ship together, from one
commit. What a person gets while one of the two lanes is behind:

| the lane behind | Windows | Linux and macOS |
|---|---|---|
| setup: a wizard from before P2, beside P2's client | the wizard writes the roaming folder. On a new install the client moves that config at its first start and uses it; over a config the client has moved, the wizard's fresh enrollment lands where the client does not use it (§ Where the id is kept, writers from before P2) | the two read one config file, so the client uses what the wizard wrote. The wizard sends no `instance_id` (below) |
| tunnel: P2's wizard installs a client from before P2 | the wizard writes the config in the local folder and moves a roaming one there (`settled_config`, `orchestrator_tunnel.rs:318`; `default_config_path`, `agents/roomler-cli/src/config.rs:102-116`), and the client reads only the roaming folder (`config.rs:83-91` at `tunnel-v0.4.215`): it finds no config at all | the two read one config file: `config_dir()` on macOS in both versions, and on Linux a person's own config folder, so the client works. Its own `roomler enroll` sends no `instance_id` (below) |

**Through the id, on every OS.** An enrollment without an `instance_id`, from an older wizard or from an older
`roomler enroll`, is read as an older client's (§ Old and new together). A row the newer side claimed keeps today's
hash and is found by it as before; a row the newer side made has the id as its `machine_id` (§ What the server
stores), which no older binary sends, so that enrollment makes a second row for the machine. The id file outlives it,
since no older binary knows the file (§ Where the id is kept): the next enrollment with P2 goes back to the id's row,
and the second row stays in the organization's list, offline, until someone removes it.

**When the two did not ship together:** `setup-v0.4.245` was published on 2026-12-05 at 13:30Z and `tunnel-v0.4.245`
at 22:44Z, both from `519edf436`; until then the newest tunnel release was `tunnel-v0.4.215`. A wizard 0.4.245 run on
Windows in those hours installs 0.4.215, the second row of the table:
[#4884](https://github.com/gjovanov/roomler-ai/issues/4884), read from the code at the tags.

| phase | what | kill switch | status |
|---|---|---|---|
| P0 | the RED reads of F1 and F2 on the current release and server, F4's pair left enrolled; the coordinator's R0–R3 | none: it reads and changes nothing | done: R0–R3 (AC1), F2 and F1 (AC2) read on 2026-11-27 (the field log); F1's pair is kept for F4 |
| P1 | the server: `instance_id` on the request and the row, the order of the lookups, the claim, the index, `keyed_by`, the 400, the 409 sentence for an instance match; the baseline re-recorded | `ROOMLER__RC__TUNNEL_INSTANCE_ID`, default on | done: built in #4522 (AC3, AC4, AC6), live in production since 2026-11-27 (the field log); AC5's client half is P2's |
| P2 | the clients: the identity function in `roomler-cli`, the id file and its binding, `roomler enroll` and the wizard on that one function, the wizard's copy gone; D6: on Windows the config and the id in the local app-data folder, a config in the old place moved there once, and an uninstall that keeps them | `ROOMLER_TUNNEL_INSTANCE_ID=0`; `ROOMLER_TUNNEL_CONFIG_MOVE=0`, which turns the move off; and fail-open (a config that cannot be moved is used where it is) | shipped: merged on 2026-12-04 as `9387079d3` ([#4838](https://github.com/gjovanov/roomler-ai/pull/4838)), CI green on its last head (run 47254228189), with AC5's client half and AC7 in its unit tests. Released on 2026-12-05 in [`setup-v0.4.245`](https://github.com/gjovanov/roomler-ai/releases/tag/setup-v0.4.245) (13:30Z), [`agent-v0.4.245`](https://github.com/gjovanov/roomler-ai/releases/tag/agent-v0.4.245) (13:58Z) and [`tunnel-v0.4.245`](https://github.com/gjovanov/roomler-ai/releases/tag/tunnel-v0.4.245) (22:44Z), all three from `519edf436`; the hours between are [#4884](https://github.com/gjovanov/roomler-ai/issues/4884) (the ship order above). Its field reads are P3's |
| P3 | the field reads F1–F5 on P1's server and P2's clients | P1's switch | in progress: its plan was ruled on 2026-12-05; no cell has been read on P2's clients yet. Its Windows cell F5 also reads #4884's fix: after the wizard's tunnel role, the installed client finds its config and reaches the server |
| P4 | the docs: tunnel-client enrollment in `docs/tunnels.md` (the id, its file, the claim and the split, the 409s, with a diagram), the field and the index in `docs/data-model.md`, and the `docs/README.md` rows | none: docs | not started |

## Acceptance criteria

- [x] **AC1** (P0): R0–R3 read by the coordinator, counts only, and recorded in the field log.
- [x] **AC2** (P0, RED): F1 and F2 read RED on the current release and server, and F4's pair is left enrolled for P3.
- [x] **AC3** (P1): the integration tests above, each shown RED on master first, and #3328's tests unchanged and green.
- [x] **AC4** (P1): the decision function's table test covers every row of the outcome table, and the owner scope, the
  cap before the spend and the token's single use hold on every path.
- [x] **AC5** (old and new together; P1 for the server, P2 for the client unit test): a request without `instance_id` is answered exactly as today; a newer client
  reads an answer without `keyed_by` as keyed the old way (a client unit test).
- [x] **AC6** (P1): the index is in network's `index_plan`; the composition baseline is re-recorded in P1's PR with a
  message that names the index; no route, method or wire name moves.
- [ ] **AC7** (P2): the unit tests above, each RED first; the legacy hash matches the values pinned from master; the
  wizard's test holds with its exemption gone, after reading RED on master with the exemption deleted.
- [ ] **AC8** (field, read RED first): F1, two rows.
- [ ] **AC9** (field, read RED first): F2, one row.
- [ ] **AC10** (field): F3 on Linux, macOS and Windows (through the wizard), the same row id and no new row; and F4,
  two rows, the first to enroll keeping the original.
- [ ] **AC11** (field): F5, Windows unchanged.
- [ ] **AC12** (docs): Docs updated with diagrams, linked from `docs/README.md`: tunnel-client enrollment in
  `docs/tunnels.md`, and the `tunnel_clients` collection with its new field and index in `docs/data-model.md`.

## Open decisions

- **D1, where does the id come from: derived from the machine, kept by the client, or both?** Ruled as recommended on #4511 (2026-11-27): kept, made
  once at random, and bound to the machine it was made on (§ Where the id comes from). A derived or seeded id collides
  wherever two machines share what it is derived from: two Windows clones that nobody renamed share their computer
  name, and the wizard gives both the same default name. A random id never does. Its one failure, a new row after the
  folder is lost, is the one the root half's rule allows (`machine.rs:169-174`). P2's review found a second, by
  design: the host name in the binding gives a machine renamed on Linux or Windows a new id and a new row at its next
  enrollment, since it is what makes a renamed clone a machine of its own (§ Cloned VMs); it is documented, and the
  binding is unchanged.
- **D2, the migration: does the client send again the id it enrolled with, or send the old one beside the new?**
  Ruled as recommended on #4511 (2026-11-27): the old beside the new, with the row's `machine_id` never rewritten. A client enrolled today keeps no id
  it could send again (`config.rs:15-40`), so sending today's hash again is the only way such a client can be found,
  and it must be today's hash, computed as today. The claim then moves each legacy row to its install once.
- **D3, does a claim mint a new token generation?** Ruled as recommended on #4511 (2026-11-27): no, as no re-enrollment does today
  (`tunnel_client.rs:94-95`). With one, the other machine on a shared row is refused at its next connect
  (`crates/modules/network/src/tunnel.rs:2161-2176`) and must enroll again, and an older client there finds the same
  row again.
- **D4, a legacy row outside the enroller's scope?** Ruled as recommended on #4511 (2026-11-27): a live row of someone else gets the enroller a row of
  their own, which is case 2 of #4479 fixed; a removed row stays 409 `REMOVED_TUNNEL_CLIENT`, as today, so a removal is
  still undone only by a device manager. The alternative, 409 for both, keeps case 2 for every client whose legacy hash
  collides.
- **D5, how long does the server read the legacy hash?** Ruled as recommended on #4511 (2026-11-27): no end date in this FR. Enrolling again is done
  by hand and rarely, so a window of one release would miss most clients, and each one it missed would get a second
  row. The P1 switch turns the reading off, and R3, read again later, decides whether a later FR ends it.
- **D6, where is the id kept?** Ruled on #4511 (2026-12-03): in a file of its own beside `config.toml`, and on Windows
  both files in the local, non-roaming app-data folder, a config in the old place moved there once (§ Where the id is
  kept). The alternative, a key in `config.toml` that writers keep from now on, is lost to the first older binary that
  renews the token.

## Out of scope

- The daemon's own machine id (`crates/agent-core/src/machine.rs:33-44`) and device rows (`agents`).
- #3934, the crash recorder's host name, fixed in #4480.
- The tunnel transport.
- Telling, on a live socket, which install holds a row's token: the second machine of a shared row is found only when
  it enrolls again.
- Merging the rows a split or a lost folder leaves: an administrator removes a stale row, as today.
- The id in the organization's list: its members see `machine_id` today (`routes/tunnel.rs:537`, the gate at `:574`),
  and a row an FR-159 client creates shows its `instance_id` there. It is no secret: the owner scope, not the id,
  decides who may revive a row. One config enrolled into two organizations shows one id in both lists, as today's
  hash does; only someone who can read both lists can compare them.
- Later work, from P2's review: every start still checks the old place after the move, so an old place on a share out
  of reach waits for its timeout, as master's load did.
- Later work, from P2's review: the wizard keeps the move's result for its run (the `OnceLock` in `settled_config`,
  § Where the id is kept (D6)). When its own move could not be made and another process moves the config during the
  wizard's enrollment round trip, the wizard's fresh config lands in the old place, where it is not used.
- Later work, from P2's pull request (#4838): on a physical Mac whose two `sysctl` reads both fail, the hardware read
  counts the Mac as virtual (`unwrap_or(true)` in `read_mac_hardware`,
  `crates/agent-core/src/machine.rs:421` on master `c663575dc`), so that enrollment hashes its `en0` address and
  makes a new id, and the next normal read makes another. The line came with FR-129 B2 (#3077), before FR-159, and
  the setup wizard's macOS root half takes its id from the same read, so P2 left it as it is. No test reaches it: it
  needs `ioreg` to answer while both `sysctl` reads fail.

## Field log

| date | what | result |
|---|---|---|
| 2026-11-27 12:41Z | P0: R0–R3 on production's `tunnel_clients`, read by the coordinator: bounded, counts only, from outside the database pod. R1 groups by the type of `deleted_at`, so it also shows rows that lack the field. | R0: 29 rows. R1: Linux 6 live and 15 removed, Windows 7 live, macOS 1 removed, and no row lacks `deleted_at`. R2: no name is on two live rows of one organization. R3: **every live Linux row (6 of 6) is derived from `unknown`**; Windows 0 of 7 (7 `other`); none named by an administrator. Each of those six rows is one that a second machine of its organization, with the same name, OS and architecture, would have joined. The database pod's restart count and memory were the same before and after. 🟢 **AC1.** |
| 2026-11-27 18:59Z | P1: #4522 merged as `0c3d45211`. Its tests, read by the coordinator in CI's logs. | AC3: against a stub that answers every request as master does (integration run 46013405259), the nine new tests each failed on an assertion of their own, while the three guards and #3328's six tests passed. #3328's tests are byte-identical, and their helper sends the same request. All 18 pass on master after the merge (run 46053479790). AC4: the table test `every_row_of_the_outcome_table` has a case for each of the outcome table's seven rows, green on the PR's final head (CI run 46046243571). The route reads the scope and the cap before the token's one spend, which every path takes once, and every refusal the decision makes returns before it; what is refused after it is a row that changed between the read and the write, a race. AC6: the index is in network's `index_plan`; the baseline moved by that one index in both `multi_block` values and by nothing else, and the merge's message names it. 🟢 **AC3, AC4, AC6.** |
| 2026-11-27 19:40Z | P0: F2 on a fresh Linux lab guest, in a throwaway organization, with the tunnel client a person installs today (`tunnel-v0.4.215`, the newest tunnel release, whose enroll path is byte-identical to `agent-v0.4.239`'s), on the server before P1 (`hosted-20261127-07485f5`). | Enrolled with `HOSTNAME` set, then again with it not set, each time with a new token: **two rows**, the first derived from the host name and the second from `unknown`. 🔴 RED, as the spec says. The organization was archived after the read. |
| 2026-11-27 19:55Z | P1 live: `hosted-20261127-0c3d452` (master `0c3d45211`) on both app pods since 19:49Z. The coordinator's read: index specs and counts only, from outside the database pod. | `tunnel_clients` holds `{tenant_id: 1, instance_id: 1}`, unique, partial on `{instance_id: {$type: "string"}}`, so the boot built it, and 0 rows hold an `instance_id`, as expected before P2. The database pod's restart count and memory were the same before and after. |
| 2026-11-27 22:37Z | P0: F1 on two fresh Linux lab guests, each with its own host name, in a throwaway organization, with `tunnel-v0.4.215`, on P1's server (`hosted-20261127-0c3d452`). | Both enrolled under one name with `HOSTNAME` not set, each with a new token from the same person: **one row**, keyed by the hash of `unknown`, and both guests' tokens name it. The server accepts both: each guest's roster read answered 200, and the first guest's token still worked after the second had enrolled. That route applies the check the tunnel socket applies at connect; no forward was opened, since the organization has no device. As a negative control, the first guest's token from F2's organization, archived by then, was refused 401. 🔴 RED, as the spec says. Both guests are shut down with their disks, and the organization is kept with its one row, for F4 in P3. 🟢 **AC2**, with F2. |
| 2026-12-05 22:44Z | P2 shipped: [#4838](https://github.com/gjovanov/roomler-ai/pull/4838), merged on 2026-12-04 at 03:25Z as `9387079d3`, is in [`setup-v0.4.245`](https://github.com/gjovanov/roomler-ai/releases/tag/setup-v0.4.245) (published 13:30Z), [`agent-v0.4.245`](https://github.com/gjovanov/roomler-ai/releases/tag/agent-v0.4.245) (13:58Z) and [`tunnel-v0.4.245`](https://github.com/gjovanov/roomler-ai/releases/tag/tunnel-v0.4.245) (22:44Z), all three tags on `519edf436`. Read from the releases' publish times and the tags' commits; no earlier release of any lane carries the merge. | Until 22:44Z the newest tunnel release was `tunnel-v0.4.215`, from before P2, so a wizard 0.4.245 run on Windows in those hours installs a client that does not find the config the wizard wrote: [#4884](https://github.com/gjovanov/roomler-ai/issues/4884), read from the code at the tags, not seen on a machine. From then on the wizard installs 0.4.245: every platform's installer health named it by 22:47Z ([#4884's comment](https://github.com/gjovanov/roomler-ai/issues/4884#issuecomment-7447057373)). No field cell has been read on these releases: F1–F5 are P3's. |
