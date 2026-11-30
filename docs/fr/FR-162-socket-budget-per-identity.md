# FR-162: An identity holds a bounded number of sockets on a pod, and its newest one is always let in

**Issue:** [#4686](https://github.com/gjovanov/roomler-ai/issues/4686) · **Status:** P0 is built and on master (2026-11-29,
#4693), at level `shadow`: it counts, and ends no socket. P1 is built (2026-11-30): a build can run at `act`, where a
device's oldest waiting socket over its number is ended. Production stays at `shadow` until AC1's day is read. No budget
acts on a role before that role's counts are read.
**Builds on:** [FR-69](FR-69-modular-monolith.md) (one mechanism in the core, a policy with each role's owner)
**Related:** [FR-22](FR-22-time-to-first-frame.md) Part 5 (a daemon's second socket at a network change),
[FR-138](FR-138-the-session-outlives-its-control-socket.md) (what a device's hello claims back),
[#4659](https://github.com/gjovanov/roomler-ai/pull/4659) (a person's socket has a bounded queue, a send deadline and
the server's ping)

**Anchors:** read on master `e1af06ec4` (2026-11-29), in the tree.

## Goal

1. A device, a signed-in person and a tunnel client each hold a bounded number of sockets on a pod. The number is set
   per role, from what real clients hold.
2. A new socket is never refused for being over its identity's budget. It is let in, and that identity's oldest socket
   that carries no work is ended.
3. A socket that carries work is never ended by the budget.
4. The numbers come from the field before any budget acts. The first phase only counts.

A pod is shared by every organization on it, and each socket costs it a task, a descriptor and memory. What one
identity holds there should be what a real client needs. Nothing here puts the server in a data path: the budget
counts sockets and reads no frame.

## Evidence

### What a real client holds

| Role | What it holds on a pod | Where that is decided |
|---|---|---|
| A device | One registered control connection. A newer registration replaces the older one. A machine enrolled in several organizations is one identity in each | `Hub::admit_agent`, called at `crates/modules/fleet/src/hub.rs:1127` |
| A device, for seconds | A second socket that has not said hello: a reconnect that overlaps the old socket's end, or the replacement a daemon dials at a network change | [real-time.md](../real-time.md#the-control-socket-at-a-network-change-fr-22-part-5) |
| A person | One socket for each tab and each app that is signed in | `ws_upgrade_user`, `crates/api/src/ws/handler.rs:120` |
| A tunnel client | One | `ws_upgrade_tunnel_client`, `crates/modules/network/src/tunnel.rs:2753` |
| A device, on the relay | One for each network key | `derp_upgrade`, `crates/modules/network/src/derp.rs:939` |

A device's socket waits for its hello for up to 120 s (`HELLO_WAIT`, `crates/modules/fleet/src/socket.rs:1735`, read
at `:63`). The wait is that long for a slow link, and it stays.

### What nobody has counted

- **How many sockets a device has before a hello at once.** A daemon behind a middlebox that answers the upgrade and
  then drops frames gives its attempt up and dials again, while the server still holds the earlier attempt. How many
  of those overlap on a real corporate network is not known.
- **How many sockets a person holds.** Tabs, a phone and a desktop together. A person's tabs are theirs to open.
- **What a tunnel client and a device on the relay hold** when a connection is replaced.

A budget chosen without these numbers can end a socket a real client needs. So P0 counts on production before any
budget acts: a day for devices, and a week for the roles whose peaks follow what people do (AC1 says why).

### Why the key is the identity

The identity is known before the upgrade on every path, because the token is verified first: a device's
(`crates/modules/fleet/src/socket.rs:1571`), a person's (`crates/api/src/ws/handler.rs:127`), a tunnel client's
(`crates/modules/network/src/tunnel.rs:2759`) and the relay's (`crates/modules/network/src/derp.rs:342`).

An address is the wrong key. A whole office reconnects from one address after a roll or a network change, and a
device that cannot reconnect is the outage this product must not cause.

## Design

### One route, three roles, and the relay

`/ws` is one route with a role gate (`ws_upgrade`, `crates/api/src/ws/handler.rs:25`, mounted at
`crates/api/src/lib.rs:429`). Each role's upgrade lives with its owner, and all of them share the core's upgrade
module (`crates/core/src/ws/upgrade.rs:3-10`). `/derp` is the relay's own route
(`crates/modules/network/src/lib.rs:1010`).

| Role | The upgrade | The socket's task | The identity |
|---|---|---|---|
| device | `ws_upgrade_agent` (`crates/modules/fleet/src/socket.rs:1565`) | `handle_agent_socket` (`crates/modules/fleet/src/socket.rs:42`) | the device's id, from its token |
| person | `ws_upgrade_user` (`crates/api/src/ws/handler.rs:120`) | the closure at `crates/api/src/ws/handler.rs:189` | the user's id |
| tunnel client | `ws_upgrade_tunnel_client` (`crates/modules/network/src/tunnel.rs:2753`) | `handle_tunnel_client_socket` (`crates/modules/network/src/tunnel.rs:141`) | the tunnel client's id |
| relay | `derp_upgrade` (`crates/modules/network/src/derp.rs:939`), its checks in `admit` (`crates/modules/network/src/derp.rs:327`) | `handle_derp_socket` (`crates/modules/network/src/derp.rs:550`) | the device's id |

### The permit

One mechanism, in the core beside what every upgrade already shares (`crates/core/src/ws/`): a table from a role and
an identity to that identity's sockets on this pod.

- **`admit(role, identity)` returns a permit.** The upgrade function takes it after the credential is checked and
  before `on_upgrade`, and moves it into the socket's task.
- **The permit's drop takes the socket out of the table.** Every way out of the task gives it back, and so does an
  upgrade that never completes. Nothing else lowers a count, so a count cannot leak.
- **The table sits behind a plain mutex that is never held across an await.** A lock held across an await has stalled
  a pod before.
- **A permit carries a signal.** The table raises it to end that socket, and the socket's task selects on it where it
  waits.
- **A permit is `waiting` or `working`.** A device's permit turns `working` when its hello is read (P0 turned it
  once the hello had registered). The budget never ends a `working` socket.

Each role's owner gives the mechanism its policy: what counts, how many, and what a socket does when its signal is
raised. The core decides none of that.

### Which socket ends

**A device.** When an identity's `waiting` sockets are more than its budget, the oldest `waiting` one is ended and the
new one is let in.

- **Why the oldest.** A daemon dials one socket at a time. A waiting socket that is older than a newer dial of the
  same device is an attempt the daemon gave up, so ending it costs the daemon nothing.
- **Why never a refusal.** A daemon whose earlier attempts are still held would be locked out for up to 120 s each
  time. Its newest attempt is the one it is waiting on.
- **The replacement of FR-22 Part 5** is a waiting socket for the probe's 10 s at most. The budget's floor leaves
  room for it beside the reconnects that can overlap it. If it is ended all the same, the hand-over's hello fails and
  the daemon reconnects as it does today.
- **How it is told.** The socket is dropped, and nothing is written to it: no close frame, and no new `rc:goodbye`
  reason. A daemon of every version reads a dropped connection as a failed attempt, and its reconnect ladder paces
  the next dial. The server's count of how sockets ended tells it apart by its cause, `budget`
  ([real-time.md](../real-time.md#how-an-agent-socket-ended-3517)). This spec first named a close frame with a
  reason of its own. P1's second review read the daemon and found that it takes a close frame for a clean end and
  dials again with no wait, so the frame was taken out before P1 merged (What P1 built, below).

**A person, a tunnel client, the relay.** P2 and P3 decide, with P0's numbers. One rule is fixed now: a socket the
budget ends is told why with a close its client does not dial again on by itself. Without that rule two tabs over a
budget would end each other for as long as both stay open.

### The three levels

One server setting with the three levels FR-22 Part 5 uses, and one number for each role:
`ROOMLER__WS__SOCKET_BUDGET` and, for devices, `ROOMLER__WS__SOCKET_BUDGET_DEVICE` (`WsSettings` in
`crates/config/src/settings.rs`), beside the settings FR-22 added (`rc.control_ws_handover`,
`crates/config/src/settings.rs:1170`). A word that names no level reads as `off`, with one warning in the log.

| Level | What the server does |
|---|---|
| `off` | No permit is taken. An upgrade runs the code it runs today |
| `shadow` | Permits are taken and counted. Nothing is ended. Where `act` would end a socket, one line says so |
| `act` | A role whose budget is set ends sockets by the rule above. A role with no budget set stays at `shadow` |

### What P0 records

- **Live.** Gauges on the pod's status snapshot (`snapshot`, `crates/api/src/cluster/metrics.rs:20`, served at
  `/api/cluster/status`, `crates/api/src/lib.rs:350`), computed from the table when asked, as its other gauges are.
  For each role: the sockets, the identities, and the most that one identity holds. For devices, the same for
  `waiting` sockets.
- **Kept.** One record for each pod and hour. For each role it holds how many identities peaked at 1, at 2, at 3 to
  4, at 5 to 8, at 9 to 16 and above that in the hour, and the largest peak. A record holds counts and no identity.
- **Where it is kept is D2.** A pod's log does not outlive a roll, and the week spans several rolls. P0 built the
  recommended choice, a collection of its own (`stats_sockets`), so that there is a week to read.
- **The identity that holds the most** is named in the pod's log only, in the line that says a budget would have
  acted.

### What P0 built

This document's anchors are read on the commit its header names, which is older than this code. So this section
names each item and its file, and the line numbers are in the docs that follow the tree:
[real-time.md](../real-time.md#the-sockets-an-identity-holds-on-a-pod-fr-162),
[production-mongo-reads.md](../production-mongo-reads.md#11-the-socket-hours-what-each-identity-held) and
[deployment.md](../deployment.md).

- **One table for every role, in the core** (`SocketBudget` in `crates/core/src/ws/budget.rs`). A role's owner
  hands its number in with each socket (`Policy`), so the core holds no role's rule. A socket is counted from its
  upgrade to the end of its task, by a permit whose drop takes the count back. A role whose sockets carry work from
  their first frame lets them in at work (`admit_working`): they are counted, they never wait, and no number is
  held against them.
- **Each socket role takes its permit in its own upgrade function.** A device's in `ws_upgrade_agent`
  (`crates/modules/fleet/src/socket.rs`), waiting until its hello registers: `handle_agent_socket` calls
  `Permit::working` there. A person's in `ws_upgrade_user` (`crates/api/src/ws/handler.rs`), a tunnel client's in
  `ws_upgrade_tunnel_client` (`crates/modules/network/src/tunnel.rs`) and a relay socket's in `admit`
  (`crates/modules/network/src/derp.rs`), each at work from its first frame. A permit is taken after the refusals
  that answer before the upgrade, and it moves into the upgrade's closure, so an upgrade that never completes gives
  its place back.
- **No socket is refused, and the one let in is never the one chosen** (`admit`). Over the number, the identity's
  oldest socket with no work yet is the one: ended at `act`, marked at `shadow`. A marked socket stays, and is not
  counted against the number again.
- **Two counts say whether a number is safe before it acts.** `would_end_then_worked` counts the marked sockets
  that went on to carry work (`Permit::working`): at `act` each of them would have been a connection cut before
  its work. `youngest_ms` is the age of the youngest socket the rule reached. A number is safe for a role where
  the first stays 0 through the role's read (AC1).
- **A build never runs above what its sockets do** (`from_setting`). P0's sockets only count, so a deployment
  that names `act` early still counts, with one warning at boot. A level the sockets could not act on would record
  sockets as ended that nothing closes. P1 raises it for devices.
- **The table's lock is never held across a wake or a log line.** `admit` collects what to end and what to say
  under the lock, and does both after it.
- **The hour is the clock's**, so the pods' records line up (`hour_is_over` in
  `crates/core/src/ws/budget_record.rs`), and a clock set back starts no new hour. The hour is taken whether or
  not it is written: the table keeps a peak for each identity, so an hour nobody takes would keep every identity
  the pod ever saw.
- **The record** is one `stats_sockets` document per pod, process and hour (`hour_document`), kept 90 days, as
  the other hourly stats are. Its `_id` names all three, so a second write of an hour replaces the first, and a
  restarted pod never writes over what the process before it left. Beside the counts it carries the number in
  force, so a read knows what the marks were measured against.
- **Its switches.** `stats.enabled = false` stops the write and nothing else. Level `off` stops the count and the
  write. A write has 5 s. A stopping pod's last, short hour has 2 s (`record_now`). A record that cannot be
  written is logged whole and let go, and the next hour is not held up for it.
- **Live**, the same table answers `/api/cluster/status` under `local.sockets` (`snapshot`).
- **The reader** is `scripts/socket-budget-read.cjs`. A test in the core holds it to the record
  (`the_reader_reads_the_record_the_pod_writes`). A number is read from `shadow` hours: at `act` the budget ends
  the socket over the number, so a peak there says nothing about a larger number.

### What P1 built

As above, this section names each item and its file, and the line numbers are in
[real-time.md](../real-time.md#the-sockets-an-identity-holds-on-a-pod-fr-162).

- **The build's ceiling is `act`** (`from_setting`, read in `crates/api/src/state.rs`). A device's waiting socket
  now hears its end and closes, so a level of `act` records no socket as ended that nothing closes. The other roles
  have no number yet, and at `act` they are counted as before.
- **A device's socket stops waiting when its hello is read, where P0 turned it once it had registered.** The hello
  wait calls `Permit::working` there (`hello_under_budget`, `crates/modules/fleet/src/socket.rs`), before anything
  registers. At `shadow` this is the one thing P1 moves: `would_end_then_worked` counts a marked socket whose hello
  was read.
- **A socket is ended or it carries work, and never both.** `Permit::working` decides in one step under the
  table's lock (`crates/core/src/ws/budget.rs`): a socket the budget ended first hears `false`, registers nothing
  and closes. So no connection the Hub holds is one the budget ended, and every socket the table counts as ended
  does close. The hello wait hears the end beside its read.
- **The end is heard at every wait between the refusal check and the hello.** Before the hello wait that is the
  upgrade's write of the credential's expiry (`stamp_unless_budget_ended` over `unless_budget_ended`,
  `crates/modules/fleet/src/socket.rs`). The upgrade's task waits there for as long as the database takes, and a
  slow database is when a daemon gives an attempt up and dials again. For a socket the budget ended that wait is
  over at once, and the socket's own task then hears the end in its hello wait. No other place ends a socket on the
  budget's word, and a hello that has reached it is counted there. The write is not cut off: it goes on to its
  answer on a task of its own, because a write dropped in the middle costs the pool its connection. A new wait there
  needs the same.
- **`ended_then_worked` counts an ended socket whose hello had already arrived.** The hello wait looks for the
  hello first, so that hello is read. The socket is counted, and it is dropped all the same. The count is a sign and
  no measure. It holds an attempt its daemon gave up after its hello was sent: a daemon gives a connection up after
  80 s with nothing received, and a pod that reads slowly reads the hello later than that. It does not hold a hello
  that was still on its way when the socket ended. So it is not `would_end_then_worked` under another name. That
  one counts, at `shadow`, a marked socket whose hello is read at any later time, and it is the gate for turning a
  number on (AC1). At `act` the first thing to read is `ended` itself, against the `shadow` hours of the same fleet.
- **A socket whose hello is read is at work from there, also while its registration waits on the database.** The
  budget does not take it back, so a live daemon is never cut during a slow registration.
- **A socket the budget ended is dropped, and nothing is written to it.** No close frame, and no typed goodbye. A
  daemon that still holds such a socket reads a lost connection. Every version counts that as a failed attempt and
  answers by its reconnect ladder: a wait of 1 s or more that doubles up to 60 s, until a connection lasts 30 s
  (`ladder_after_drop`, `agents/roomlerd/src/signaling.rs`). So a device whose sockets a pod keeps ending dials that
  pod more and more slowly, and no daemon changes. A close frame would undo that: a daemon reads one as a clean
  end, sets its wait back to 1 s and dials again at once. A typed goodbye is wrong for another reason: every one a
  daemon knows ends its sessions' peers, and one of a new kind is a frame an older daemon cannot decode. Both ways a
  daemon's connection can end keep its sessions.
- **Which sockets that reaches.** A daemon dials one socket at a time, so the socket it is waiting on is its
  newest, and the newest is never the one ended. A socket a daemon still holds is ended only where more daemons
  than the number dial as one device, as copies of one enrolled machine do, while a pod reads their hellos slowly.
  Those are the daemons the ladder then spaces out.
- **A device that is refused hears the refusal, whatever the budget did.** A removed or quarantined row gets
  `rc:goodbye AgentDeleted` and the close frame 4003 from its upgrade, which comes before every wait the budget's
  end is heard in. The read of the row that decides it does not hear the budget's end, by design: that goodbye is
  what stops the device's dialing.
- **Hours a build before P1 recorded measure `waiting` differently, and the record does not say which.** There a
  device's socket waited until it had registered. From P1 on it waits until its hello is read, so the same traffic
  reads lower peaks, and a number taken from the earlier hours is the larger one: the careful side.
  `would_end_then_worked` is not the same count on both sides either. From P1 on it also holds a marked socket
  whose registration is then refused, and it does not hold a socket marked while it registered, which is at work
  by then. So the two kinds of hours are read apart: the measure changes at the roll's hour, and a read can be made
  on each side of it
  ([production-mongo-reads.md](../production-mongo-reads.md#11-the-socket-hours-what-each-identity-held)).
- **The socket's own line is at debug** (`cause=budget`, `crates/modules/fleet/src/socket_end.rs`). The table's
  line, at a device's 1st, 2nd, 4th, 8th… time in an hour, is the one that says it.
- **Production's level is not P1's to change.** A build that can act runs at the setting, and the setting stays
  `shadow` until AC1's day is read and D1 gives the number.

### What must not break

| Case | Why it holds |
|---|---|
| An office behind one address reconnects after a roll | Nothing is keyed by address |
| A daemon behind a middlebox that drops frames after the upgrade | Its newest attempt is always let in |
| FR-22's replacement socket at a network change | The budget's floor leaves room for it. If it is ended, the daemon reconnects as it does today |
| A machine enrolled in several organizations | It is one identity in each, and each has its own budget |
| Two machines on one identity (a copied config) | The registration's rule decides, as today. The device budget counts `waiting` sockets only |
| A roll | The table is in memory, and a new pod starts at zero |
| Two pods | Each counts its own sockets. An identity can hold its budget on each, which is still a bound |
| A stalled pod | A plain mutex, never held across an await |
| A count that never comes down | The permit's drop is the only thing that lowers a count, and the socket's task owns the permit |

### Kill switches

| Phase | Switch | What it restores |
|---|---|---|
| P0 | level `off` | Today's code path: no permit and no table |
| P1 | level `shadow`, or the device budget unset | Counting only |
| P2, P3 | that role's budget unset | Counting only, for that role |

### Tests, RED first

- **The table, unit tests in the core.** A permit counts and its drop takes the count back. A permit dropped by an
  upgrade that never completed counts nothing. Over the budget the oldest `waiting` socket is signalled and a
  `working` one never is. At `shadow` nothing is signalled and the line says what would have been. At `off` no permit
  exists.
- **Through the real server, in the integration lane.** A device identity opens one socket more than its budget and
  says no hello. The oldest is dropped, the newest stays, and a hello on the newest registers. RED before P1: every
  one of them stays.
- **In the lab.** One lab device identity holds eight sockets with no hello for under two minutes, on the lab server
  only, and the lab pod's snapshot counts them. RED before P1: eight of eight are held. GREEN at `act`: the budget at
  most. This cell never runs against production.

## Phases

| Phase | What | Where | Back out |
|---|---|---|---|
| **P0** | The table and the permit, at level `shadow`. The gauges, the hourly record and its reader. AC1's reads on production | the core (`crates/core/src/ws/`), each role's upgrade, the settings, the reader beside the other production reads | level `off` |
| **P1** | Devices at `act`: the budget on `waiting` sockets | fleet's socket | level `shadow` |
| **P2** | Persons: the budget, the close, and the page's part | the host's user socket, the page's socket client | the budget unset |
| **P3** | Tunnel clients and the relay: the code read, then the budget | network | the budget unset |
| **P4** | Docs: the budget in `docs/real-time.md`, the setting in `docs/deployment.md`, the record's read in `docs/production-mongo-reads.md`, a row in `docs/README.md` | docs | |

## Acceptance criteria

- [ ] **AC1 (P0).** Production counts are in the field log. For each role: how many identities peaked at each
  count, and the largest peak. For devices, the same for `waiting` sockets. How long a role is counted:
  - **Devices: a day.** It holds a weekday's working hours, which is when the corporate laptops behind a
    full-tunnel VPN are online, and at least one roll, and `would_end_then_worked` reads 0 in it. The field log
    names the most device identities seen in one hour against the devices enrolled. A device's `waiting` sockets
    come from what a daemon does (D1 names them), not from what a person does, and a roll is the moment every
    device reconnects at once. So a day with a roll in it shows a device's peak.
  - **Persons, tunnel clients and the relay: a week** that spans at least one roll. Their peaks follow what
    people do in a week, and no budget acts on them before P2.
- [ ] **AC2 (P0).** At `off` an upgrade takes no permit, and at `shadow` no socket is ended. Both hold in tests, and
  AC1's reads show no socket ended by the budget.
- [ ] **AC3 (P1).** Through the real server, a device identity over its budget holds the budget at most, its newest
  socket is one that stays, and a hello on it registers. The test is RED before P1.
- [ ] **AC4 (P1).** The lab cell reads RED on the lab server before P1 and GREEN at `act`.
- [ ] **AC5 (P1).** After a roll of production at `act`, every device that was online before it is online again,
  with the denominator taken from the server. Every socket the budget ended was older than a newer socket of the same
  device. FR-22's hand-over cells still pass at `act` in the lab.
- [ ] **AC6 (P2).** Written with P0's numbers. It will hold this: two tabs over the budget do not end each other in
  turn.
- [ ] **AC7 (P3).** Written after the code read of the tunnel client's socket and the relay's.
- [ ] **AC8 (P4). Docs.** The docs of P4 are in, in house style, with a `docs/README.md` row.

## Open decisions

- **D1: the budgets.** From P0's numbers. Recommended for devices: twice the largest peak of `waiting` sockets a
  real device shows in AC1's day, and never under 4. Four is one reconnect in flight, FR-22's replacement, and two
  attempts the daemon gave up that the server still holds.
- **D2: where P0's hourly record is kept.** Recommended: a small collection of its own with an expiry, written
  once an hour the way the relay's usage is flushed (`spawn_derp_usage_flush`,
  `crates/modules/network/src/derp.rs:187`), and read through the bounded reader
  ([production-mongo-reads.md](../production-mongo-reads.md)). The other choice is the pods' logs alone, read daily
  and before every roll. **P0 built the recommended choice, and the decision stays open.** One thing differs from
  the first draft: the records are kept 90 days, the term of the other hourly stats, where the draft said 30. A
  ruling for the logs alone takes the collection, the write and the reader out again, and the count itself stays.
- **D3: a person over the budget.** Which socket ends (the oldest, or the one hidden longest) and what its page
  shows. After P0.
- **D4: who builds it. Answered 2026-11-29** by the lane whose queue holds the sockets' files: the lane that claimed
  this FR builds P0 and P1. P0 merges after #4672 and the fix for #4675 are on master, and P1 after the fix for
  #4685 is. Each of those changes the socket code a permit goes into, so one hand works there at a time.
- **D5: the level's default after P0.** Recommended: `shadow`.

## Out of scope

- **A budget keyed by address.** See [why the key is the identity](#why-the-key-is-the-identity).
- **The length of the hello wait.** 120 s stays.
- **Counting across pods.**
- **How much a socket may send.** A person's socket has its bounded queue and its send deadline (#4659), and
  `media:*` frames are limited ([real-time.md](../real-time.md#a-sockets-media-frames-are-limited)).
- **The standalone regional relay** (`crates/derp-relay`). P3 reads the server's own `/derp`.

## Field log

| Date | Where | What |
|---|---|---|
| 2026-11-29 | — | Claimed. Nothing is built and nothing is measured |
