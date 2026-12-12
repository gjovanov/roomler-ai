# FR-162: An identity holds a bounded number of sockets on a pod, and its newest one is always let in

**Issue:** [#4686](https://github.com/gjovanov/roomler-ai/issues/4686) · **Status:** P0 is built and on master (2026-11-29,
#4693), at level `shadow`: it counts, and ends no socket. P1 is built (2026-11-30): a build can run at `act`, where a
device's oldest waiting socket over its number is ended (#4713). Production stayed at `shadow` until AC1's day for
devices was read, on 2026-12-01. No budget acts on a role before that role's counts are read. P2 and P3 are built too (2026-11-30), ahead of P0's
week (decided 2026-11-30): a person's seats with their marks (#4716, #4717, #4728), and the waiting step and the
wait of a tunnel client's and a relay's socket (#4731). The budget of each of their roles stays unset until that
week is read. All of it ran on production at `shadow` from 2026-11-30 (the field log has each roll), and P4's docs are
written. AC3, AC4, AC5 and AC8 are met. AC1's day for devices is read (2026-12-01): no device socket would have
ended, and D1 gives a device the floor of 4. Devices have run at `act` since 2026-12-02 21:16Z, by a deploy change
whose merge was the roll. After that roll and the two promotes that followed it, every device came back and the
budget ended no socket, and FR-22's hand-over still passes in the lab at `act` (AC5, 2026-12-03). The same held
through the fourth and fifth rolls at `act` (2026-12-04 and 2026-12-05). The other roles have no number set, so the
budget ends none of their sockets. Their week was read on 2026-12-06, over 166 hours. No socket of any role would
have ended. A person held at most 6 sockets and 6 seats, a tunnel client 1, and the relay 4, with at most 1 that
had no work yet. On 2026-12-07 the operator ruled that those 166 hours are the week, so AC1 and AC2 are met, and
set the other roles' numbers from those peaks by D1's rule: a person 12 seats, a tunnel client 8, the relay's
waiting sockets 4, and a wait of 30 s for each of the last two (D1, D3, D6, D7). A tunnel client's and the relay's
settings go on production after AC7's lab read, and a person's ahead of AC6's day at `act`.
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

Goals 2 and 3 hold as written for a device, a tunnel client and the relay. For a person, work is a call or a
remote-control session on a page, and the two goals meet at the ceiling of pages: when every page that person has
open carries one, either the newest is answered and stays out, or a page that carries work ends. D3 says which. A
socket that names no page is answered at the ceiling too, so that a page which cannot be told is never the reason
another page ends.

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
| A tunnel client | One for each `roomler forward` or `roomler socks5` process, and one for each device a mesh process reaches. This row read "One" until the code read of 2026-11-30 | `ws_upgrade_tunnel_client`, `crates/modules/network/src/tunnel.rs:2753` |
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

**A person, a tunnel client, the relay.** This spec first fixed one rule for them: a socket the budget ends is told
why with a close its client does not dial again on by itself. The code reads of 2026-11-30 found that no released
client of these three roles has an answer for such a close: none reads a close code, and each dials again by itself.
So none can keep that rule. It is replaced by the rule a device's sockets already follow: **the budget ends a socket
that nobody is using.** For a tunnel client and the relay that is the whole rule. A person has one case more, a page
over the ceiling, and D3 rules it. What nobody is using is for each role, and what P2 and P3 build, is in
[What the code reads found](#what-the-code-reads-found-and-what-p2-and-p3-build).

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

### What the code reads found, and what P2 and P3 build

Read on 2026-11-30 at master `4bba0bf74`, before any of P2 or P3 is built, and then checked against the code by a
second reader. As above, this section names each item and its file, with no line numbers.

**No released client of these roles has an answer for a socket the budget ended.** None reads a close code, and each
one dials again by itself.

| Client | After its socket ends | Where |
|---|---|---|
| The page | It dials again 3 s later, each time, whatever ended the socket. Its close handler takes no event, so it reads no close code. A line sent ahead of the close reaches its message handler, which has no case for one | `socket.onclose` and `socket.onmessage`, `ui/src/stores/ws.ts` |
| `roomler`, the tunnel client | It dials again 1 s later when its data plane had come up. In every other case its wait doubles from 1 s to 30 s. It reads the server's typed answers ahead of a close: the ones that cannot heal end the process, and every other one leaves it dialing | `reconnect`, `agents/roomler-cli/src/forward.rs`; `refused_for_good`, `crates/tunnel-core/src/refusal.rs` |
| A daemon, on the relay | It dials again about 1 s after any socket that was accepted. Its wait grows only while dials fail, to 10 s. A daemon that carries #4802 dials again 1 s after a socket that lived 10 s, and after one that ended sooner its wait climbs as after a failed dial. It reads no text on this socket | `DERP_BACKOFF_MAX` and `run`, `agents/roomlerd/src/derp.rs` |

So a close that tells a client to stay away reaches no client that would. The rule for these roles is the one a
device's sockets follow: the budget ends a socket that nobody is using. What that is differs for each role, and a
person has one case more, at the ceiling.

**A person (P2).**

- **What a person holds.** One socket for each page, and for a moment two. The page's store holds one socket at a
  time (`connect`, `ui/src/stores/ws.ts`). When a page dials again, after a network change or when it moves its
  socket for a remote-control session (`forceRedial`, the same file), the pod still holds the older socket until it
  reads that one's end. A call, the remote-control viewer and the notifications all ride the page's one socket. The
  companion shows the same page, which is one more. Pages do not know of each other.
- **What rides on it.** When a person's socket ends, the server ends the remote-control sessions that page controls
  and closes that page's place in a call (`unregister_controller` and `ws_closed`, both called in
  `crates/api/src/ws/handler.rs`). A session that FR-138's hold keeps for its viewer is the exception
  (`viewer_gone`, `crates/modules/fleet/src/hub/hold.rs`): its page takes it back on its next socket (`rejoin`, the
  same file).
- **A call is tied to the connection that joined it.** When a place in a call closes and it was that person's last
  one, the call is settled, and it ends when nobody is left in it (`finalize_call_leave_db`,
  `crates/modules/conference/src/call.rs`). A page whose join went into a dead socket joins again on its next one
  (`joinRoom`, `ui/src/stores/conference.ts`), and it counts on the older socket's place still being open until
  then. A call its person started alone would end otherwise.
- **What nobody is using.** A socket its page replaced 90 s ago, or the oldest of seventeen it has replaced. Its page
  gave it up, as a daemon gives up an attempt, and by then the page has taken over what it carried, or that has ended
  with it. The pod cannot tell such a socket from any other, because nothing says which page a socket belongs to.
- **Silence is no sign.** The server pings a person's socket every 30 s, and a ping that falls due during a write
  goes out after it. A healthy socket can be quiet for a period and a write, which is 60 s
  (`USER_SOCKET_PING_EVERY`, `USER_SOCKET_SEND_DEADLINE`, `crates/core/src/ws/writer.rs`). That is why the pod ends
  a socket only at 90 s of silence (`USER_SOCKET_SILENT_PERIODS`). The budget adds no rule about silence.
- **What P2 builds: a seat for each page.**
  - **A page names itself.** It makes a random id when it loads, long enough that no two pages share one, keeps it
    in memory, and sends it with every dial. The pod matches it within one person. Storage is the wrong place for
    it: a duplicated tab copies the page's session storage.
  - **A page has one seat.** Its newest socket takes the seat, at any count, so a page's own replacement is always
    let in. The sockets it replaced share the seat and are not counted again. Each is left to end as it does today:
    its page may be taking a call or a session over from it, and the pod that holds it cannot always know, since a
    call's join can be answered by another pod. The budget ends a replaced socket in two cases only, with nothing
    written to it: when 90 s have passed since it was replaced, and when its seat keeps sixteen replaced sockets
    and its page replaces one more, which ends the oldest of them. Sixteen is past what a page does in the time a
    join needs. A join that went into a dead socket is made again about 18 s later, after 10 s for its answer and
    8 s for the new socket. In that time a page dials six or seven times at 3 s apart, and it dials at once only to
    move its socket for a remote-control session, seven times in a row at most: once at the session's start and
    six times when the server moves it (`RC_REHOME_MAX_REDIALS`, `ui/src/composables/useRemoteControl.ts`).
  - **The seat is a pod's own.** A dial that lands on another pod is a new seat there. A page that moves its socket
    to a device's organization for a remote-control session can land on another pod.
  - **A person's number counts seats.** It is a ceiling, set well above the largest count a real person shows in
    P0's week.
  - **One page more than the ceiling is let in, and one seat is ended** (D3, answered): the seat open longest
    that carries no call and no remote-control session. Its page is told, with a line and a close code of its own,
    and waits for its person. When every seat carries one, the newest page is told instead, and nothing live is cut.
  - **A socket that names no page is a seat of its own.** It is a page loaded earlier than the page's part, or a
    client that is no page. It can be the seat ended at the ceiling, and it is never the reason another seat ends:
    at the ceiling its dial is answered before the upgrade completes.
- **How the pod knows what a seat carries.** P0 counts a person's socket as carrying work from its first frame.
  Under P2 a seat carries work while a call or a remote-control session runs on its page, and that is read only
  when a seat has to end at the ceiling. The module that owns the call or session marks the connection through the
  core while it runs, and the core asks no module, as [FR-69](FR-69-modular-monolith.md) has it. A seat carries
  work while any of its sockets carries a mark, the replaced ones included: a page that has dialed again has its
  call or session on the older socket until it takes it over. A call's join can be answered by another pod, so the
  conference module carries the mark to the pod that holds the connection, and the join is answered only once the
  mark is set there. The mark is set under the table's lock, where `Permit::working` decides: a seat the table has
  already chosen to end takes no mark, and the call or session that asked for it is refused on that socket.
- **The page's part.** It names itself. It takes itself for connected at the server's `connected` frame, where today
  it does at the socket's open, so a dial that is told sets nothing off on the page. It reads the line and the close
  code, and for that code alone no path of the page dials by itself: it says that the account has more pages open
  than a pod keeps connected, and it dials when the page comes into view again or its person presses the notice's
  button. Every other end is answered as today. This part ships ahead of the server's.
- **A page loaded earlier** cannot read the line. Ended at the ceiling, it dials again every 3 s, and while its
  person stays at the ceiling each dial is answered before the upgrade completes. The page takes no such dial for a
  connection, so it refetches nothing, and no seat ends for it. Its own banner says that it is reconnecting. It is
  let in when a seat is free, and a reload by its person gives it the page's part. The same holds for such a page
  whose own socket drops while its person is at the ceiling: it is out at least until the pod reads the older
  socket's end, which takes up to 90 s, and a call it was joining fails.

**A tunnel client (P3).**

- **What it holds.** One socket for each `roomler forward` or `roomler socks5` process, and one for each device a
  mesh process reaches (`get_or_spawn_proxy`, `agents/roomler-cli/src/mesh.rs`). The server seats them side by
  side (the seats a client's presence takes, `crates/modules/fleet/src/agent.rs`).
- **When it carries work.** From the moment its session is in the pod's table (`tunnel_clients_by_session`,
  `crates/modules/network/src/tunnel.rs`), or from the moment its client joins the overlay over it. The server
  takes an overlay join on this socket (`relay_overlay_msg_from_node`, `crates/modules/network/src/overlay.rs`),
  and no client in today's tree sends one there. A released client asks for its session as soon as it is connected,
  and gives the attempt up after 15 s with no answer (`TUNNEL_OPEN_TIMEOUT`, `crates/tunnel-core/src/driver.rs`).
- **What rides on it.** Its session, and with it every forward of that process. A tunnel client's session ends with
  its socket.
- **What a socket holds ahead of its session.** A presence seat for its client, and the entry that routes overlay
  messages to its client (`PresenceRecord::open` and `overlay_nodes_by_id`, in the server's file). That entry is
  keyed by the client, and the end of any of its sockets removes it.
- **What nobody is using.** A socket with no session and no overlay join: an attempt in flight, or one its client
  gave up.
- **What P3 builds.** The device's shape. A tunnel client's socket waits until it carries work, and only a waiting
  one can be ended. One that holds a session never is. The step that turns a socket to carrying work is the one that
  decides, so a socket the budget ended opens no session. It is dropped, and a released client answers that by its
  growing wait, because its data plane had not come up. It is never sent one of the answers that end a client for
  good (`refused_for_good`). An ended socket gives back its own presence seat. P3 also makes the overlay entry, its
  removal and the overlay leave (`handle_overlay_leave`) act for their own socket alone, so an ended socket takes
  nothing of another socket of its client with it.
- **The number.** After a roll every process of one client dials in the same second, so the number is at least the
  largest count of sockets one client shows in P0's week. A wait for the session bounds a waiting socket in time, as
  `HELLO_WAIT` does for a device. D6 asks whether that wait is enough by itself.

**A device on the relay (P3).**

- **What it holds.** One socket for each organization's network. A daemon dials one and holds one at a time (`run`,
  `agents/roomlerd/src/derp.rs`).
- **When it carries work.** Once its registration frame is read and admitted
  (`handle_derp_socket`, `crates/modules/network/src/derp.rs`). A daemon sends that frame as soon as it is connected.
- **What a newer socket does to an older one.** The newer registration takes the inbound routing, since the older
  socket may be one a middlebox holds open with nothing behind it (the note on a re-registration, in the same
  function). The older socket is not closed by that. It goes on as a sender until its own end is read, and a move to
  another pod reaches the newer one alone, whose cancel took the older one's place.
- **What rides on it.** The relayed path of every pair that cannot reach each other directly, and the tunnel legs
  that run over the relay. The budget never ends the registration in place: its daemon would dial again about 1 s
  later, each time.
- **What nobody is using.** A socket that has sent no registration frame.
- **What P3 builds.** A relay socket waits until its registration is admitted, and over the number the oldest waiting
  one is dropped. The step that turns it to carrying work comes ahead of the write of its registration, so a socket
  the budget ended writes none and replaces none. A wait for the registration frame bounds a waiting socket in time
  (D7).
- **A socket whose registration a newer one replaced** is left to D7. One daemon never drives two sockets, so the
  replaced one is usually dead. Two live copies of one identity are the other case: each holds its socket today,
  and if the replaced one were ended they would take the registration from each other about once a second.
- **The relay's own ends keep their meaning.** A move to another pod and the rotation of a device's credential end
  sockets through the relay's own record. The budget counts neither as its own and ends no socket they are moving.

### What P2 built

P2 went out in three parts: the page's part (#4716), the seats (#4717) and the marks. As above, this section names
each item and its file, and the line numbers are in
[real-time.md](../real-time.md#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2).

- **A page names itself in every dial** (`PAGE_ID` and `connect`, `ui/src/stores/ws.ts`). The id is random, made
  when the page loads and kept in memory, and it rides the dial as `page=`. The dial's address carries no
  credential.
- **A page whose seat ended waits for its person** (`park`, the same file). It reads the line `socket:seat_ended`
  and the close code 4030, and from there no path of the page dials. It dials once when it comes into view again or
  when its person presses the notice's button (`AppLayout.vue`). Every other end is answered by the page's own
  redial, 3 s later. A test on the server holds the page's line and close code to the server's constants.
- **A pod counts a person's sockets as the seats of their pages** (`admit_person`, `crates/core/src/ws/budget.rs`).
  A page's newest socket takes the page's seat at any count. The sockets it replaced share the seat and are not
  counted again. A socket that names no page is a seat of its own.
- **The ceiling is `ROOMLER__WS__SOCKET_BUDGET_PERSON`**, unset by default and never under 8
  (`person_seats_at_most`, `crates/config/src/settings.rs`). With no number a person's seats are counted at every
  level and none ends.
- **At the ceiling, at `act`,** one page more is let in, and the seat open longest that carries no mark is told:
  the line, then the close frame. The pod closes the socket itself when the page has not within 5 s (`TOLD_WITHIN`,
  `crates/api/src/ws/handler.rs`). When every seat carries a mark the newest page is told and no seat ends. A dial
  that names no page is answered 429 at the ceiling, ahead of the upgrade.
- **A replaced socket ends in two cases**, with nothing written to it: when 90 s have passed since it was replaced
  (`REPLACED_FOR`), and when its page replaces one more than the sixteen its seat keeps (`REPLACED_KEPT`). Its time
  does not end a socket that carries a mark, and does not count it: its task asks again once the mark has gone
  (`ReplacedLong`, `Permit::unmarked`). The count takes the oldest that carries no mark, and the oldest of them all
  when each carries one. So a seat keeps no more than sixteen replaced sockets whatever runs on them, and what one
  person holds on a pod has a bound for any page.
- **A seat that carries a call or a remote-control session carries a mark** (`SocketBudget::mark`, the same file).
  The mark is taken under the table's lock, where `Permit::working` decides for a device, and the answer is one of
  three. The connection carries the mark from there to the mark's drop. Or the table chose that connection to end
  first: nothing the frame asks is done and nothing is answered, since its socket is closing. Or this pod's table
  holds no such connection, as when the budget is off: the frame goes on with no mark.
- **The module that owns the work sets the mark, and the core asks no module** ([FR-69](FR-69-modular-monolith.md)).

  | Work on the seat | Its mark is set | Kept by | It goes |
  |---|---|---|---|
  | a call | at `media:join`, on the pod that holds the connection, ahead of the join's placement (`crates/modules/conference/src/ws_media.rs`) | the conference module, for the connection, once the join took | at that room's `media:leave`, at the socket's end, or when a later join's mark takes its place |
  | a remote-control session this pod's hub holds | at `rc:session.request`, `rc:session.rejoin` and `rc:extauth.session`, ahead of anything the frame does (`crates/modules/remote/src/seat.rs`) | the hub, with the session (`Hub::keep_mark`, `crates/modules/fleet/src/hub.rs`) | at the session's end, at the connection's end, or when a rejoin keeps another connection's |
  | a session a hub on another pod holds | at the same frames | the remote module, for the connection, beside the connection's sender (`RelayMarks`) | at the connection's end, and at any connection's end once that sender has closed |
  | a session held for its viewer, whose rejoin is answered with a time to wait | at `rc:session.rejoin` | the remote module, for the connection | at the connection's end |

- **Set early and cleared late.** A mark kept a little longer only keeps a seat busy, while a seat with live work
  and no mark could be the one told. So where a choice was open the mark is kept. A relayed session's mark stays
  with its connection until the connection ends, also once that session has ended on its owner's pod. So does the
  mark of a rejoin that is answered with a time to wait. A session kept for its device's claim keeps its mark until
  its viewer's connection ends or asks to replace it. A request holds one mark from its first step to its last,
  through the probe for the device's pod and the relay to it, and keeps it for the connection when the relay got
  no answer, since the owner may have made the session.
- **One seat is unmarked for a moment.** When a viewer's connection ends and its page dials again, the new
  connection carries the mark from its rejoin frame on. Until that frame it is its person's newest seat, and the
  newest seat is told only when every other seat carries a mark.
- **The table's own level decides what a person's seats do.** #4717's build held them at `shadow` whatever the
  setting, until the marks were in. That hold is gone (`socket_budget`, `crates/api/src/state.rs`), and with it the
  status's `person_level`: `level` says it for every role.
- **Two sentences of the design above are inexact.** A call's mark is set on the pod that holds the connection, by
  that pod's own handling of `media:join`, whichever pod answers the join: nothing is carried between pods. And a
  frame on a connection the table ended first is not refused with a frame of its own: nothing it asks is done.
- **The status and the hour's record carry the seats** (`local.sockets.person_seats`, `roles.person.seats`): the
  most seats one person held, the replaced sockets, the sockets that named no page, and what was told and ended at
  the ceiling. The record's version is unchanged, and a pod that counts no seats writes none.
- **Production's level and number are not P2's to change.** The setting stays `shadow` and the number unset until
  a week of a person's counts is read (AC1), and AC6's day at `act` follows that.

### What P3 built

As above, this section names each item and its file, and the line numbers are in
[real-time.md](../real-time.md#the-sockets-an-identity-holds-on-a-pod-fr-162).

- **A tunnel client's socket and a device's relay socket are let in waiting**, as a device's is
  (`SocketBudget::admit`), and each turns to carrying work at one step (`SocketWait::working`,
  `crates/modules/network/src/socket_wait.rs`, over `Permit::working`). That step decides, as the read of a device's
  hello does: a socket the budget ended first does none of the work the step stands in front of.
- **A tunnel client's socket carries work once its session is in the pod's table** (`enter_session`,
  `crates/modules/network/src/tunnel/budget.rs`), with nothing awaited between the step and that write, **or once
  the overlay admits its client's join over it** (`after_join`, the same file). A join the overlay refuses is no
  work: that socket still waits, and its number ends it as it ends any other. A join admitted on a socket the budget
  ended while the join ran is no work either: the socket is dropped, and its end leaves the node.
- **A relay socket carries work once its registration frame is read and admitted**, at the step ahead of the write
  of its registration (`registers`, `crates/modules/network/src/derp_budget.rs`). The step is no await, so nothing
  is awaited between the read of a device's generation and the write of its registration, which is
  [FR-155](FR-155-one-row-new-credentials.md)'s rule. A socket the budget ended writes no registration and
  replaces none. The registration in place, and a socket whose registration a newer one replaced, carry work, and
  the budget ends neither.
- **Each of the two roles has a number and a wait, and all four are unset by default**
  (`crates/config/src/settings.rs`).

  | Setting | What it is | Never under |
  |---|---|---|
  | `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT` | the number a tunnel client's sockets that hold no session and no admitted join are counted against on a pod | 8 |
  | `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS` | how long such a socket may wait for its work | 15 s |
  | `ROOMLER__WS__SOCKET_BUDGET_RELAY` | the number a device's relay sockets that have sent no registration frame are counted against on a pod | 4 |
  | `ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS` | how long such a socket may wait for its registration frame | 15 s |

  With a number, `act` ends the oldest socket of the identity that still waits, once the identity holds more of
  them than the number, and the newest is let in. With no number the role's sockets are counted against none.
- **A wait is 30 s where its setting is unset, and then it only counts**, at every level (`TUNNEL_CLIENT_WAIT`,
  `RELAY_WAIT`). Set, a socket whose wait runs out is ended at `act`. At `shadow` it is taken out of its number's
  count, so the number goes on counting the sockets that still wait within their time. A tunnel client's 15 s is
  the time a released client gives its open (`TUNNEL_OPEN_TIMEOUT`, `crates/tunnel-core/src/driver.rs`).
- **A socket the number or the wait ended is dropped with nothing written to it**: no close frame, and no typed
  answer. Its client reads a lost link and dials again by its own growing wait. The budget's end never takes the
  form of an answer that ends a client for good. An answer the server gives for a reason of its own is still sent:
  the upgrade's goodbye to a client that was removed or replaced, the refusal of an open by the open's own checks, and the overlay's
  answer to a join.
- **An ended socket gives back what it took, and nothing of another socket.** Its task hears the end in its loop,
  at the read of each frame, and ahead of each wait of its start, where it asks and cuts no wait already begun.
  Each of those gives back the socket's permit and, once it has one, its own presence seat.
- **A tunnel client's overlay entry is the entry of the socket that joined** (`overlay_step`, `after_join` and
  `release_entry`, in the tunnel client's file above). A join takes the entry for its socket, since the join's
  answers reach the socket through it. A join the overlay refuses gives it back: the entry goes back to the socket
  that held it while that socket is open, and when that socket has ended in the meantime, the socket of the
  refused join leaves the node in its place. A socket says its own end to its queue as its loop leaves
  (`OriginQueue::close`, `crates/modules/network/src/tunnel/queue.rs`), so its queue reads as ended from that step
  on. A socket's end removes the entry and leaves the node only while the entry is its own, and a leave from a
  socket that does not hold the entry is ignored. So the node of a client that joined stays in its peers' maps
  when another socket of that client ends.
- **The wait has counts of its own in the status and in the hour's record**, apart from the number's:
  `waited_out`, the sockets that still waited when their wait ran out, `waited_out_ended`, the ones it ended, and
  `waited_out_then_worked`, the ones work reached after (`crates/core/src/ws/budget_record.rs`). The record's
  version is unchanged, and its reader prints them as one line for each role (`scripts/socket-budget-read.cjs`).
  `waited_out_then_worked` above 0 says the wait is shorter than a real client's start, as `would_end_then_worked`
  says it of a number.
- **D6 and D7 are built as recommended, and both stay open.** A tunnel client has a number and a wait, and the
  relay has a wait for the registration frame and a number on its waiting sockets only. A socket whose registration
  a newer one replaced is not ended by the budget.
- **What the cells hold of AC7, and what is left for the lab.** Five cells go through the real server at `act`
  (`crates/tests/src/socket_budget_tests.rs`): over its number a tunnel client's oldest socket with no work is
  dropped and its newest opens its session, a socket that holds a session stays, the node of a client that joined
  stays in its peers' maps while its other sockets come and go, a socket whose join was refused is the one its
  number ends, and on the relay the registration in place stays while sockets that send no frame come and go. One
  of them dials with the released client's own dial (`roomler_cli::forward::dial`) and reads the drop as a lost
  link with nothing written. Unit tests on loopback sockets hold a socket's task between its frame's read and the
  deciding step: a socket ended there enters no session, and on the relay it writes no registration. No cell runs
  the released client's own loop through a drop, as that loop lives in the client's binary and ends its process on
  an answer that ends it for good. That clause of AC7, the client that dials again, gets its session and does not
  exit, is read in the lab with the released client at `act`, ahead of any number or wait on production.
- **Production's settings are not P3's to change.** All four stay unset until a week of each role's counts is read
  (AC1), so a pod counts both roles and ends no socket of either, and AC7's day at `act` follows that read.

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
| A person with many pages open | Each page has a seat, and the ceiling is set well above the largest real count |
| A page that dials again after a network change | Its newest socket takes its seat at any count on the pod that holds its older socket, and no other page ends for it there |
| A page that moves its socket to a device's organization for a remote-control session | On the same pod its seat moves with it. On another pod it is a new seat, by that pod's count |
| A call or a remote-control session on a page | A seat that carries one is never the seat ended at the ceiling. When every seat carries one, the newest page is told and nothing is cut |
| A call whose page changed sockets while it was joining | The socket it replaced shares its seat and is left to end as today, so the page's new join comes first |
| A remote-control session whose page changed sockets | The socket it replaced is left to end as today. One its viewer may hold comes back by FR-138's hold and the page's rejoin |
| A page loaded earlier than P2's page part | It is a seat of its own. Ended at the ceiling, it dials every 3 s and is answered before the upgrade completes, so it refetches nothing and no seat ends for it. A reload by its person brings it back |
| A page loaded earlier whose own socket drops while its person is at the ceiling | It is out at least until the pod reads its older socket's end, which takes up to 90 s, and a call it was joining fails. A page with the page's part is let in at once |
| An office behind one address with one person at the ceiling | A dial answered before the upgrade completes sets off none of the page's requests, so it spends none of that address's request limit |
| A tunnel client with many forwards | A socket that holds a session is never ended. The number is at least the count that dials at once after a roll |
| A tunnel client's socket that joined the overlay | It carries work from that join, with a session or with none |
| The other sockets of one tunnel client | An ended socket gives back its own presence seat and takes nothing of theirs |
| A daemon's relay socket in use | The registration in place is never ended by the budget, and a socket the budget ended writes no registration |
| FR-155's rule that nothing is awaited between the read of a device's generation and the write of its registration | The step that decides is no await |
| Two live copies of one identity on the relay | Each holds its socket as today (D7) |

### Kill switches

| Phase | Switch | What it restores |
|---|---|---|
| P0 | level `off` | Today's code path: no permit and no table |
| P1 | level `shadow`, or the device budget unset | Counting only |
| P2 | a person's number unset | Counting only, for a person's seats |
| P3 | the role's number and its wait unset | Counting only, for that role |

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
- **P2, through the real server and in the page's unit tests.** A page at the ceiling dials again with its own id: it
  is let in, and no other page's socket ends. The socket it replaced stays, and the budget ends it when 90 s have
  passed, or when its seat keeps sixteen and its page replaces one more. One page more than the ceiling: it is let
  in, and the seat open longest with no call and no session reads the line and the close code. A socket that names no
  page, at the ceiling: its upgrade is answered, and no seat ends. A page that reads the line and the code makes no
  dial, by any of its paths, until it comes into view again or its person presses the notice's button. RED before P2:
  no socket names a page, and no socket is told anything.
- **P3, through the real server.** A tunnel client over its number with no session on any socket: the oldest is
  dropped, and the newest gets its session. One that holds a session stays, however many newer sockets its client
  opens, and the node of one that joined the overlay stays in its peers' maps when another socket of its client
  ends. A test that holds a socket's task between its frame's read and the deciding step, as P1's does for a hello,
  shows the order: a socket the budget ended opens no session, and on the relay it writes no registration. Through
  the released client: the process whose socket was dropped dials again by its growing wait, gets its session and
  does not exit. On the relay, a socket that has sent no registration frame ends at its wait, and the registration
  in place stays.

## Phases

| Phase | What | Where | Back out |
|---|---|---|---|
| **P0** | The table and the permit, at level `shadow`. The gauges, the hourly record and its reader. AC1's reads on production | the core (`crates/core/src/ws/`), each role's upgrade, the settings, the reader beside the other production reads | level `off` |
| **P1** | Devices at `act`: the budget on `waiting` sockets | fleet's socket | level `shadow` |
| **P2** | Persons: a seat for each page, and a ceiling of seats. A page's newest socket takes its seat, and D3 rules the page over the ceiling. The page's part ships first | the page's socket store, the host's user socket, the core's table with its hourly record and the record's reader, and a mark each module sets for a call or a session | the budget unset |
| **P3** | Tunnel clients and the relay: a waiting step for each, as a device has, and a wait that bounds it. Built 2026-11-30 | network, the core's table with its hourly record and the record's reader, the settings | the role's number and its wait unset |
| **P4** | Docs: the budget in `docs/real-time.md`, the setting in `docs/deployment.md`, the record's read in `docs/production-mongo-reads.md`, a row in `docs/README.md`. Written 2026-11-30: each phase wrote its part in its own PR, and the index rows came with P3 | docs | |

## Acceptance criteria

- [x] **AC1 (P0).** Production counts are in the field log. For each role: how many identities peaked at each
  count, and the largest peak. For devices, the same for `waiting` sockets. How long a role is counted:
  - **Devices: a day.** It holds a weekday's working hours, which is when the corporate laptops behind a
    full-tunnel VPN are online, and at least one roll, and `would_end_then_worked` reads 0 in it. The field log
    names the most device identities seen in one hour against the devices enrolled. A device's `waiting` sockets
    come from what a daemon does (D1 names them), not from what a person does, and a roll is the moment every
    device reconnects at once. So a day with a roll in it shows a device's peak. *(Met 2026-12-01 by the day from
    2026-11-30 15:00Z to 2026-12-01 16:00Z: a weekday's working hours and four rolls, `would_end_then_worked` 0,
    and at most 31 device identities in one hour against 122 enrolled devices. The field log has the counts.)*
  - **Persons, tunnel clients and the relay: a week** that spans at least one roll. Their peaks follow what
    people do in a week, and no budget acts on them before P2. *(Read 2026-12-06 over the 166 hours from
    2026-11-29 23:00Z to 2026-12-06 21:00Z. That is every day of a week, and every roll since P0's. The last two
    hours of the 168 had not been written when the read ran. The field log has the counts. Met 2026-12-07: the
    operator ruled that these 166 hours are the week.)*
- [x] **AC2 (P0).** At `off` an upgrade takes no permit, and at `shadow` no socket is ended. Both hold in tests, and
  AC1's reads show no socket ended by the budget. *(Met 2026-12-07. The cells, `ok` on master `b4b103eda`: in
  `crates/core/src/ws/budget.rs`, `at_off_no_permit_exists_and_nothing_is_counted`,
  `at_off_a_person_is_let_in_with_no_permit` and
  `at_shadow_nothing_is_ended_and_the_count_says_what_act_would_have_done` (CI run 47931642701); through the real
  server, `with_the_budget_off_a_real_socket_takes_no_permit` and
  `with_the_budget_off_no_socket_is_counted_and_nothing_is_written` (integration run 47931642671). AC1's two reads,
  the devices' day and the other roles' week, count 0 ended for every role.)*
- [x] **AC3 (P1).** Through the real server, a device identity over its budget holds the budget at most, its newest
  socket is one that stays, and a hello on it registers. The test is RED before P1. *(The cell
  `at_act_a_device_over_its_number_holds_the_number_and_its_newest_socket_registers`: RED on master with P1's
  cells and none of its server code, run 46393759597. `ok` on P1's head, run 46406860369, and on its merge commit,
  run 46410939654.)*
- [x] **AC4 (P1).** The lab cell reads RED on the lab server before P1 and GREEN at `act`. *(2026-11-30, one lab
  server with a database and a cache of its own. RED on `hosted-20261130-857ec91`, GREEN on
  `hosted-20261130-4bba0bf` at `act`: the field log has the counts.)*
- [x] **AC5 (P1).** After a roll of production at `act`, every device that was online before it is online again,
  with the denominator taken from the server. Every socket the budget ended was older than a newer socket of the same
  device. FR-22's hand-over cells still pass at `act` in the lab. *(The last clause is held in CI since #4738, by two
  cells with the real daemon and a server at `act`: `under_the_socket_budget_at_act_a_hand_over_ends_no_socket` and
  `under_the_socket_budget_at_act_a_hand_over_past_the_number_ends_the_oldest_attempt`, run 46542819020. Met
  2026-12-03. After roll 2 (2026-12-02 21:16Z) and the two promotes that followed it, every device that was online
  before each one was back, counted against the server's own list, and the budget ended no socket in any of them.
  The lab read with a released client, `0.4.243` against production at `act`, passed both of its cells. The field
  log has the counts.)*
- [ ] **AC6 (P2).** Written for D3's answer, (a). Its number is written with P0's numbers. Through the real server at
  `act`, on one pod: a page that dials again is let in at any count, and no other page's socket ends. The socket it
  replaced shares its seat and is not counted again. The budget ends it only when 90 s have passed since it was
  replaced, or when its seat keeps sixteen replaced sockets and its page replaces one more. A seat with a call or a
  session on a socket it replaced is not the one ended at the ceiling. A replaced socket that carries one is not
  ended by its time, and that count takes it only when each of its seat's replaced sockets carries one. One page
  more than the ceiling is let in, and
  the seat that ends is the one open longest that carries no call and no remote-control session. Its page reads the
  line and the close code, and makes no dial by any of its paths until it comes into view again or its person presses
  the notice's button, so two pages do not end each other in turn. When every seat carries a call or a session the
  newest page is told and no seat ends, and a socket that names no page is answered at the ceiling and ends none.
  With two servers, a dial that lands on the other pod is a new seat there. At `shadow` nothing is ended, and the
  hour's record counts each of these cases. Then production runs at `act` for a day that spans a roll. The field log
  has, by count alone, the largest number of seats one person held, the seats ended at the ceiling and the newest
  sockets answered there. A count above zero in the last two is read before P2 is called done: the number is raised
  and the day is run again, or the field log says why the ceiling was right.
- [ ] **AC7 (P3).** Written after the code read of 2026-11-30. Through the real server at `act`: a tunnel client's
  socket that holds a session is never ended, however many newer sockets its client opens. Neither is one that joined
  the overlay, and its node stays in its peers' maps when another socket of its client ends. Over the number the
  oldest socket that carries no work is dropped, and the newest gets its session. The released client whose socket
  was dropped dials again by its growing wait, gets its session and does not exit. On the relay the registration in
  place is never ended, and it stays in place while a second socket of the same identity that sends no registration
  frame comes and goes. Over the number the oldest relay socket that has sent no registration frame is dropped. A
  test that holds a socket's task between its frame's read and the deciding step shows that a socket the budget ended
  opens no session and writes no registration. The cells of the relay's move to another pod and of the rotation of a
  device's credential pass at `act`. Then production runs at `act` for a day that spans a roll. Every device that is
  online after the roll and was registered on the relay ahead of it is registered again. For each of the two roles
  the hours' records show how many sockets the budget ended, and how many of those had sent their open or their
  registration. The second count is a sign that the number is too low: it reads 0, or the number is raised and the
  day is run again.
- [x] **AC8 (P4). Docs.** The docs of P4 are in, in house style, with a `docs/README.md` row. *(Each phase wrote its
  part in its own PR: `docs/real-time.md`, `docs/deployment.md` and `docs/production-mongo-reads.md` §11. The two
  `docs/README.md` rows came with #4731.)*

## Open decisions

- **D1: the budgets.** From P0's numbers. Recommended for devices: twice the largest peak of `waiting` sockets a
  real device shows in AC1's day, and never under 4. Four is one reconnect in flight, FR-22's replacement, and two
  attempts the daemon gave up that the server still holds. **Answered for devices on 2026-12-01: 4.** In AC1's day
  the largest `waiting` peak of a device was 1, and twice that is under the floor. The operator's go of 2026-12-01
  covers this rule. **Answered for the other roles on 2026-12-07**, by the operator, by the same rule over their
  week (AC1): a person's seats 12, twice the most seen (6), above the code's floor of 8; a tunnel client 8, since
  twice its most (1) is under the floor of 4, and the code reads any number under 8 as 8
  (`WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR`); the relay's waiting sockets 4, since twice their most (1) is under
  the floor.
- **D2: where P0's hourly record is kept.** Recommended: a small collection of its own with an expiry, written
  once an hour the way the relay's usage is flushed (`spawn_derp_usage_flush`,
  `crates/modules/network/src/derp.rs:187`), and read through the bounded reader
  ([production-mongo-reads.md](../production-mongo-reads.md)). The other choice is the pods' logs alone, read daily
  and before every roll. **P0 built the recommended choice, and the decision stays open.** One thing differs from
  the first draft: the records are kept 90 days, the term of the other hourly stats, where the draft said 30. A
  ruling for the logs alone takes the collection, the write and the reader out again, and the count itself stays.
- **D3: a person over the ceiling. Answered 2026-11-30: (a)**, the recommended choice, on the operator's go. The
  base is the same under every choice: a page names itself and has one seat, so its own replacement is always let
  in. The choice was what happens when one page more than the ceiling dials.
  - **(a) Chosen. Recommended on 2026-11-30, after the code read and its reviews: the newest page is let in, and
    the seat open longest that carries no call and no remote-control session is told and waits for its person.** The
    title's rule then holds for a person in every case but two: every seat carries a call or a session, or the
    newest socket names no page. In both the newest is the one answered, and no seat ends. It costs an idle page
    its live updates until its person comes back to it. Its events still reach that person's other pages, and most
    do not come as a push, since the server holds a push back from a person who has a page connected. A page
    between two sessions carries no mark, so it can be the one told.
  - **(b) The newest page is told and stays out, and it offers to take a seat.** Nothing ends until the person
    asks. It costs a step on the page the person has just opened, and it builds all of (a) and that step.
  - **(c) The oldest seat ends, whatever it carries.** It is the simplest rule in the server, and it can end a call
    or a remote-control session.

  Ending the page that has been out of view the longest needs every page to tell the server what is in view. It
  can be added to (a) if the field shows a page in view being the one told. The ceiling's number is 12, answered
  on 2026-12-07 with the other roles' numbers (D1).
- **D4: who builds it. Answered 2026-11-29** by the lane whose queue holds the sockets' files: the lane that claimed
  this FR builds P0 and P1. P0 merges after #4672 and the fix for #4675 are on master, and P1 after the fix for
  #4685 is. Each of those changes the socket code a permit goes into, so one hand works there at a time.
- **D5: the level's default after P0.** Recommended: `shadow`.
- **D6: a tunnel client's number, or its wait alone.** A wait for the session ends a waiting socket in time. A number
  ends the oldest waiting one sooner, and it must be at least the count of one client's processes, which only P0's
  week can say. Recommended: build both, and leave the number unset until that count is read. The wait ends no
  socket that joined the overlay, which carries work with no session. **Answered 2026-12-07 by the operator, as
  recommended:** both are set, the number at 8 (D1) and the wait at 30 s. Unset, the wait counts at 30 s, and over
  the week no socket waited that long (AC1), so 30 s would have ended none. The floor is 15 s.
- **D7: the relay's waiting socket, and its replaced one.** Recommended: a wait for the registration frame, as a
  device's hello has one, and the budget on waiting sockets only. A released daemon sends its registration at once,
  so its socket waits only for the pod's own reads: the wait does most of the work, and the number bounds what is
  left. A socket whose registration was replaced is not ended by the budget. Whether the relay ends one that has
  also stopped answering is a rule of the relay's own. It has to hold for a daemon older than
  `agent-v0.3.0-rc.293` (2026-08-02), which sends the relay no ping of its own and only answers the relay's.
  **Answered 2026-12-07 by the operator, as recommended:** the wait at 30 s, which the week shows would have ended
  no socket (AC1), and the number on waiting sockets at 4 (D1).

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
| 2026-11-29 | production | **P0 on production** (#4693): `hosted-20261129-0159f84` on both pods since 23:03Z, at `shadow` |
| 2026-11-30 | production | **The first read of the hour's record**, at 00:02Z, of the one hour each pod had written (23:00Z, which holds the roll's own reconnects): 2 records from 2 pods, none missing. Device: 22 identity-hours, the most sockets one identity held 1. Person: 2 and 3. Relay: 19 and 1. No tunnel client. 0 would end and 0 ended in every role. The read's plan uses the index `ts_1`, with no sort stage and no collection scan. No criterion is ticked on one hour |
| 2026-11-30 | CI | **AC3.** The cell is RED on master with P1's cells and none of its server code (run 46393759597: `the oldest socket was not closed within 10 s: every socket stays`), and `ok` on P1's head (run 46406860369) and on its merge commit (run 46410939654) |
| 2026-11-30 | lab | **AC4.** One lab device opens eight control sockets, oldest first, says no hello on any and holds them 40 s. On `hosted-20261130-857ec91`, the build ahead of P1, asked for `act` and running at `shadow`: all eight stay open, and the pod counts sockets 8, waiting 8, would_end 4, ended 0. On `hosted-20261130-4bba0bf`, P1, at `act`: the four oldest are dropped with nothing written to them and the four newest stay open, and the pod counts sockets 4, waiting 4, ended 4, ended_then_worked 0. RED ran first. The device's number is the default, 4 |
| 2026-11-30 | production | **P1 on production** (#4713) at `shadow` since 14:36Z (`hosted-20261130-7057f25`). It ends no socket. One count changed its measure at that roll, so the hours on each side of it are two reads and the roll's own hour is in neither |
| 2026-11-30 | production | **P2, the page's part** (#4716) since 15:47Z (`hosted-20261130-fa35c37`). The socket store's script that the site serves holds the seat-ended line, the close code and the page's name in the dial, where at 15:18Z it held none of them. 22 of 22 devices with an open control socket ahead of the roll had one again a minute after it |
| 2026-11-30 | production | **P2, the server's part** (#4717) since 16:44Z (`hosted-20261130-11c88c2`). A pod's own table, read through `/api/cluster/status`: no key for a person's seats at 15:57Z, and at 16:44Z `person_seats` with 5 seats for 5 sockets of 2 persons, 0 sockets that named no page, 0 told and 0 ended. 21 of 21 devices back |
| 2026-11-30 | production | **P2, the marks** (#4728) since 20:35Z (`hosted-20261130-f73e01c`). The table held `person_level` at 19:28Z and holds none at 20:38Z: a person's seats run at the table's one level. 24 of 24 devices back. In the new pods' first three minutes: 15 forwards allowed and relayed, 21 relay registrations, 0 refused, 0 error lines |
| 2026-11-30 | production | **P3** (#4731) since 22:31Z (`hosted-20261130-a2d66b3`, the image of master `a2d66b3f3`: on the image's paths it differs from P3's commit in test modules only). Each role's gauge in the table holds the wait's three counts, each 0, where at 21:51Z it held none of them. The relay read 14 sockets of 14 devices on a pod, none waiting. 22 of 24 devices were back: the two others are the rows of one development machine whose virtual machine was off. In the new pods' first five minutes: 33 forwards allowed and relayed, 23 relay registrations, 0 refused, 0 error lines. No tunnel client's socket was open on production, so that role's step is shown by its cells: the 23 socket-budget cells read `ok` in master's integration run 46511922883 on that commit |
| 2026-12-01 | production | **Twenty hours of the hour's record, in four parts**, read between 00:00Z and 00:35Z: P0's code (11-29 23:00Z to 11-30 14:00Z, 34 records), P1's with a person's seats (17:00Z to 20:00Z, 6), P2 complete (21:00Z, 2) and P3 (23:00Z, 2). Every hour of both pods is there, and every record is at `shadow`. Device: 434, 72, 25 and 24 identity-hours; the most sockets one device held 2; the most it held waiting 1, in each part. Person: 36, 9, 3 and 3 identity-hours; the most sockets 4 and the most seats 4; no socket that named no page, none held past its time or its count, nobody told and nobody answered at the ceiling. Relay: 375, 61, 21 and 21; the most 2; in P3's hour the most waiting 1. No tunnel client. Every would-end and ended count is 0 in all 44 records, and so is each of the wait's three counts in P3's hour. The five roll hours of 2026-11-30 (14:00Z, 15:00Z, 16:00Z, 20:00Z and 22:00Z) are in none of the four parts. Each read's plan uses `ts_1`, with no sort stage and no collection scan. No criterion is ticked on them: a device's day is read after 16:00Z, and the other roles want the week ([the read](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7296562591)) |
| 2026-12-01 | CI | **A hand-over under the budget at `act`** (#4738, tests and docs). Two cells run the real daemon in the same process against a server whose budget is at `act`. Under a device's number a hand-over ends no socket, and its record reads `acted=true wrong=false exit=handover`. With as many attempts as the number already waiting, the replacement is one over it: the oldest attempt is dropped with nothing written to it, the others still wait, and the daemon takes its replacement with no dial of its own. Both read `ok` by name in run 46542819020, on the tree of the merge commit `bd9d44580`. It holds AC5's last clause in CI; the lab read stays owed |
| 2026-12-01 | production | **The devices' day** (AC1), read at 16:07Z and 16:09Z: 2026-11-30 15:00Z to 2026-12-01 16:00Z, 25 hours with a weekday's working hours and four rolls (15:00Z, 16:00Z, 20:00Z and 22:00Z on 11-30). 58 records from 2 pods and 10 processes; every hour of both pods is there, and every record is at `shadow`. Device: 737 identity-hours, the most sockets one device held 1 in 708 of them and 2 in 29; its waiting sockets 208 identity-hours, the most 1 in all of them. Would end 0, so would end then worked 0; ended 0; the wait's three counts are 0 in the 36 records that carry them. The most device identities in one hour is at most 31, both pods added (12-01 10:00Z and 12:00Z), against the 122 enrolled devices counted on 2026-11-30. In each roll hour a pod wrote one record per process, so a device that came back on the new process counts twice there, and those hours add up to 46 to 50. Person: 84 identity-hours, the most sockets 4 and the most seats 4; one socket named no page; none held past its time or its count, nobody told and nobody answered at the ceiling. Relay: 637 identity-hours, the most 3, the most waiting 1. No tunnel client. The read's plan uses `ts_1`, with no sort stage and no collection scan. AC1's device part is met, and D1 gives a device 4: its largest waiting peak was 1 ([the read](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7324907338)) |
| 2026-12-02 | production | **Devices at `act`** since 21:16:01Z. A deploy change (config-rev `fr162-act-1`) set the server's level to `act` on the image that was live, `hosted-20261202-d5ac808`, so the level was the roll's only change. A device's number is its floor, 4 (D1); the other roles have no number set, so a pod counts their sockets and ends none of them. Ahead of it, each pod's own totals since its start at 12:22Z, read at 19:30Z and again at 21:14Z: device would end 0, ended 0, and the most waiting sockets of one device 0. After it, at 21:21Z: 22 online devices before and 22 after, 5 and 17 per pod as before, and in the operator's org 12 of 12 back by id. Each new pod reads device ended 0 and would end 0, no device holds more than one socket, no disconnect since the roll has the budget's cause, and the logs hold 0 budget lines, 0 errors and 0 panics. AC5's first two clauses hold for this roll; its lab clause stays owed ([the read](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7359230623)) |
| 2026-12-02 | production | **The first two rolls that start at `act`**: the promotes of `hosted-20261202-c37af5b` (pods ready 22:12:54Z) and `hosted-20261202-c72b92c` (22:53:33Z). Each edited only the image tags, and the level read `act` in both app containers after each. The device list was read from the pods' whole logs before each: 22 devices with an open control socket at 21:48Z and 22 at 22:37Z. After the first, 21 of the 22 were back: the other one had gone offline 23 minutes before the roll, at 21:49:35Z by its own last-seen time. After the second, 22 of 22 were back. Each pod's own totals after each roll: device would end 0, ended 0, waited out 0, and no device holds more than one socket; the other roles would end 0 and ended 0. The logs since each roll hold 0 budget lines, 0 errors and 0 panics. Two rows of one daemon whose host stops it every few minutes reconnected 12 times each between the two rolls, and the budget ended none of those sockets ([the read](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7361513889)) |
| 2026-12-03 | lab | **AC5's lab clause: FR-22's hand-over against production at `act`, with a released client.** One Linux lab guest on the agent the served script installs (0.4.243), with its own hand-over key at `act`. Its way out was moved and moved back 130 s apart, and what the old socket sent after each move was dropped with no reset. Both cells are GREEN: each new socket's hello came 2002 ms after the daemon saw the change, the record reads `does=act handover=true acted=true wrong=false exit=handover`, and the pod ended each old socket `by=replaced` at that hello. The budget ended no socket. Each pod's totals after the cells equal those before them (device would end 0, ended 0, waited out 0, the most sockets one device holds 1), and the logs hold 0 budget lines, 0 errors and 0 panics. With roll 2 and the two promotes, all three of AC5's clauses hold ([the read](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7376551317)) |
| 2026-12-04, 2026-12-05 | production | **The fourth and fifth rolls at `act`, and `0.4.245`'s agent push.** The promotes of `hosted-20261204-12242e2` (pods new at 18:06:14Z and 18:06:26Z on 2026-12-04) and `hosted-20261205-43debf4` (22:01:37Z and 22:01:50Z on 2026-12-05). Each pod's own totals were read before and after each roll, and three more times around the agent push of 2026-12-05 (20:54Z to 21:16Z). Every would-end, ended and waited-out total was 0 in every read, for every role, and after each roll both pods were new processes, at `act`. Device sockets were 23 before and after the fourth roll. Around the push they were 22, 23 and 23, and 24 and 23 ahead of the fifth roll, and 22 after it. The one fewer is a device that came back on the new pods at 22:01:39Z and went to sleep at 22:04:03Z, by its own last-seen time (the reads: [the fourth roll](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7465760122), [the push and the fifth roll](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7465704274)) |
| 2026-12-06 | production | **The week of persons, tunnel clients and the relay** (AC1), read at 21:50Z. It covers the 166 hours from 2026-11-29 23:00Z, P0's first hour, to 2026-12-06 21:00Z: every day of a week, and every roll since P0's. 358 records from 2 pods and 29 processes, with 166 of 166 hours on each pod and none missing. 158 records are at `shadow`, and 200 at `act` for devices. No other role has a number in force. Identity-hours by the most sockets held at once (1, 2, 3 to 4, 5 to 8, 9 to 16, over 16): device 4,701 (4,458, 240, 3, 0, 0, 0), the most 3; with no work yet the most 2, in 3 identity-hours. Person 416 (229, 19, 147, 21, 0, 0), the most 6; a person's sockets carry work from their first frame. Tunnel client 4 (4, 0, 0, 0, 0, 0), the most 1, and 1 with no work yet. Relay 3,771 (3,677, 87, 7, 0, 0, 0), the most 4; with no work yet the most 1, in 671 identity-hours. A person's seats were counted in 198 of 220 records: 206, 16, 130 and 16 person-hours in the first four buckets, the most 6, and 16 person-hours over a ceiling of 4 seats and none over 8. One socket named no page. None was held past its time or its count, nobody was told and nobody was answered at the ceiling. Would end 0 and ended 0 for every role, and the wait's three counts are 0 in every record that carries them ([the read](https://github.com/gjovanov/roomler-ai/issues/4686#issuecomment-7465704274)) |
| 2026-12-07 | the operator's ruling on the week of 2026-12-06; CI | **AC1 and AC2 are met, and every role has its number.** The operator ruled that the 166 hours read on 2026-12-06 are the other roles' week, and set their numbers by D1's rule: a person's seats 12, a tunnel client 8 (the code's floor, above twice its most), the relay's waiting sockets 4, and a wait of 30 s for a tunnel client's socket and for a relay socket (D1, D3, D6, D7). AC2's cells read `ok` on master `b4b103eda` (CI run 47931642701, integration run 47931642671). Production is unchanged: devices at `act` with their number, and the other roles still counted only until their settings are rolled |
