# Real-Time Protocols

The server exposes two upgrade endpoints. `/ws` multiplexes three client roles over
one handshake; `/derp` is a purpose-built relay for overlay pairs whose UDP is
blocked in both directions. *As of 0.3.0-rc.381.*

```mermaid
flowchart TB
    subgraph endpoints["wss endpoints"]
        WS["/ws?role=…&tid=…"]
        DERP["/derp?role=agent&tid=…"]
    end

    U["Browser (user)"] -->|"no role / role=user<br/>Access JWT"| WS
    A["roomlerd (agent)"] -->|"role=agent<br/>Agent JWT"| WS
    T["roomler CLI"] -->|"role=tunnel-client<br/>TunnelClient JWT"| WS
    A2["roomlerd (UDP-blocked)"] -->|"Agent JWT"| DERP

    WS --> H["ws/handler.rs<br/>role → claim validator"]
    H --> UP["user plane<br/>chat · presence · media"]
    H --> RC["rc:* plane<br/>remote control · tunnels · overlay · rpc"]
    DERP --> DR["pubkey-addressed frame relay<br/>tenant-isolated, opaque WG bytes"]
```

Each role is validated against its own JWT audience — a user token cannot open an
agent socket and vice-versa. An optional `tid=<tenant-hex>` query parameter lets the
front load balancer hash tenant-affine connections onto one pod; tokens must match
the claimed tenant (membership-checked for users).

### Where a native client's credential travels (#3656)

The agent and tunnel-client roles and `/derp` take the device's JWT as
`Authorization: Bearer <jwt>`, as the daemon's HTTP routes always have: a request
line is what access logs and URL-logging proxies record, and a request header is
not. `role` and `tid` stay in the query, because the load balancer hashes on `tid`.
The daemon and the CLI move to the header in 0.4.210; every earlier one sends the
JWT in the query (`token=`), and that keeps working. The browser role reads no
header: it takes the session cookie, or a query token from an older bundle.

| Dial carries | Judged on |
|---|---|
| `Authorization: Bearer <jwt>` | the header |
| `?token=<jwt>` only | the query, as before |
| both | the header; the query is not read, so a refused header is not rescued by a good query |
| `Authorization` with another scheme (Basic, NTLM, Negotiate) | the query, as if no header came |
| neither | refused |

Every check after that is the same for both forms: the audience, the `tid` claim,
the device's row (`refusal_reason`, deletion first) and its token generation. A
refusal of these upgrades is a `401` with `WWW-Authenticate: Bearer
realm="roomler"`, and `error="invalid_token"` when a credential arrived in either
form. A client tries the query form only on a refusal without that `error`: one
from a server older than the header, or one whose header was dropped on the way.
The shared rules live in `crates/remote_control/src/upgrade_auth.rs`.

#### How the daemon and the CLI dial (#3656)

From 0.4.210 every native dial puts its credential in an `Authorization: Bearer`
header whose value is marked sensitive: the daemon's control socket
(`agents/roomlerd/src/signaling.rs:2376`), its central and regional DERP sockets
(`agents/roomlerd/src/derp.rs:427`) and the CLI's tunnel-client socket. The URL
names the role and the tenant only. The rule is one function in each client
(`agents/roomlerd/src/ws_connect.rs:224`, `agents/roomler-cli/src/forward.rs:526`):

| The header-only dial hears | The client |
|---|---|
| `101` | is connected |
| `401` with `error="invalid_token"` (a server that read the credential and refused it) | stops: the daemon's FR-103 recovery and auth ladder take it from there, the CLI reports it |
| a bare `401` (a server older than the header) or a bare `400` (a regional relay older than it) | dials ONCE more with the credential in the query: `token=`, or `ticket=` for a relay |
| `401` with a challenge and no `error` (our server saw no credential: the header was dropped on the way) | dials once more in the query, the same way |
| `403`, `5xx`, a timeout or anything else | handles it as before, with no second dial |

A redial that upgrades notes its endpoint (the URL before its `?`), and the
client's dials there take the query form for 6 h (`QUERY_FORM_FOR`,
`crates/remote_control/src/upgrade_auth.rs:158`): a server or relay older than the
header costs one refused dial per endpoint every six hours, and one updated
meanwhile hears the header again the same day. The note is in memory, per
process. A redial refused too notes nothing, so a refused credential is offered in
the header first again next time. Each dial has its own 30 s limit
(`WS_CONNECT_TIMEOUT`, `DERP_CONNECT_TIMEOUT`, and the CLI's `WS_DIAL_TIMEOUT`,
new: the CLI's dial had none), so a dial that falls back can take two.

tungstenite writes a client's whole upgrade request at TRACE, the `Authorization`
line included, and marking the value sensitive does not reach that line. The
daemon's and the CLI's subscribers drop those lines whatever `RUST_LOG` asks
(`upgrade_auth::may_log`, `crates/remote_control/src/upgrade_auth.rs:243`), with a
global `filter_fn` beside the `EnvFilter` (`crates/agent-core/src/logging.rs:464`,
`agents/roomler-cli/src/cli.rs:834`). Not a directive, on purpose: a fixed
`tungstenite=debug` would raise those crates above the default `warn`, and any
target directive loses to a span-scoped one such as `[org]=trace`, which
`EnvFilter` lets win.

Delivery across pods: WS sessions are pod-local; chat, presence, and notification
events fan out through Redis pub/sub so every pod pushes to its own sockets. Each pod's
subscriber probes its own connection, so one that a lost Redis left deaf is found and subscribes
again within a minute of Redis answering, losing the events in between (at-most-once)
([multi-pod-scale-out.md](multi-pod-scale-out.md#the-subscriptions-3952)). On the pod
that holds a user socket, a delivery puts its message on that connection's queue and
returns, and the connection's writer sends it (#4657, [below](#connection-hygiene)).

## User plane (browser)

JSON messages, `{"type": "...", ...}`.

**Client → server**

| Type | Purpose |
|---|---|
| `media:join` / `media:leave` | Enter/exit a room call (mediasoup). FR-127 P1: a join may carry `caps: ["view"]` — this client will report what it renders, [below](#a-meeting-receives-what-is-visible-fr-127-p1) |
| `media:produce` / `media:consume` | Publish / subscribe a track |
| `media:connect_transport` | DTLS-connect a transport |
| `media:producer_close` | Stop publishing |
| `media:producer_pause` | FR-30 — the OWNER paused or resumed one of their producers (camera off, mic muted); the room is told as `media:producer_paused` |
| `media:view` | FR-127 P1 — the viewer's WHOLE rendered set, `{ room_id, seq, video: [{ producer_id, w, h }] }`: the server resumes those video consumers and pauses the viewer's others; no reply |
| `media:play_audio` / `media:stop_audio` | Bot/audio playback control |
| `ping` | Keepalive |

**Server → client** (consumed by `ui/src/stores/ws.ts`)

| Event | Purpose |
|---|---|
| `message:create` / `update` / `delete` / `reaction` | Live chat |
| `call:message:create` | In-call chat |
| `room:call_started` / `call_ended` / `call_updated` | Call presence on the room list. A `call_ended` the plan's meeting-length cap caused carries `reason: "plan_limit"`, `max_minutes` and `plan`. One sent because a person's membership ended carries `reason: "not_a_member"` and goes to each of their connections whose seat closed; one sent because the room was deleted carries `reason: "room_deleted"` and goes to each connection seated in the call's media, since the room's member list went with it ([below](#a-room-deleted-mid-call-ends-its-call)) |
| `room:call_ending_soon` | FR-115 P5 — the plan's meeting-length cap (Free: 60 minutes) warns the room's members five minutes before it ends the meeting: `ends_at` (epoch ms), `max_minutes`, `plan`. Shown only to those in that call |
| `typing:start` | Typing indicators |
| `notification:new` / `notification:unread_count` | Notification bell |
| `task:update` | Background-task progress |

The mediasoup signalling (`media:*`) carries router RTP capabilities, transport
parameters, and producer/consumer ids — the SFU forwards RTP between participants
without decoding it.

The meeting-length cap is a **sweep, not a timer** (FR-115 P5): every pod reads
the calls in progress every 30 s and decides each against the org's plan, and the
two writes it can make — the warning and the end — are conditional on the call it
read, so two pods warn and end a meeting once
(`crates/modules/conference/src/meeting_cap.rs:100`). A timer would have lived in the
pod that started the call and died with it on a rolling deploy. The design, its guards
and its one known gap are in
[FR-115 *Meetings, as built*](fr/FR-115-pricing-reshape.md#meetings-as-built-p5).

### The call session: join, leave, socket close, sweep (#3416)

A call is kept in two places. The room holds `conference_status` and `participant_count`,
the number of **people** in the call. Each person's `room_members` row holds `sessions[]`,
one entry per join, open while its `left_at` is null. A session carries the
`connection_id` of the page's socket, so one person can be in a call from several devices
and one device's leave closes only its own session. The count rises when a person's first
open session opens, falls when their last one closes, and the call ends at 0.

```mermaid
sequenceDiagram
    participant P as Call page
    participant S as Server (conference module)
    participant M as room_members.sessions
    P->>S: WebSocket upgrade
    Note over P: Join clicked: callConnectionId() waits for the id, up to 10 s
    S-->>P: connected {connection_id: C}
    P->>S: POST call/start, then POST call/join {connection_id: C}
    S->>M: push {connection_id: C, left_at: null}, the person's first: count +1
    P->>S: media:join on socket C
    alt the person leaves
        P->>S: POST call/leave {connection_id: C}
    else the tab closes
        Note over S: on_closed(C): the room from C's media, else from M by C
    end
    S->>M: close C's open session, or, if C never held one, the person's sessions with no id
    S-->>P: room:call_updated, or room:call_ended when the count reaches 0
```

| Moment | Where | What happens |
|---|---|---|
| Join | `ConferenceView.vue:613`, `stores/rooms.ts:273` `callConnectionId`, `:279` `joinCall`; server `call.rs:152`, `dao/room.rs:749` `join_participant` | The page waits up to `CALL_SOCKET_WAIT_MS` (`rooms.ts:263`, 10 s) for its socket's id (`stores/ws.ts:536` `waitForConnectionId`; the id comes with the `connected` frame, `ws.ts:222`), then starts the call and joins naming it. Past the bound it starts and joins nothing, and says why: "Failed to join call: Not connected to the server…" (`ConferenceView.vue:644`). A join on a connection that already holds a session closes that one first |
| Leave | `rooms.ts:288` `leaveCall`, `call.rs:225`, `finalize_call_leave_db` (`call.rs:302`), `leave_participant` (`dao/room.rs:951`) | Names the socket's id at leave time and closes that connection's open session. With no body (older clients) it closes every open session of the person in the room |
| Socket close | `ws_media.rs:84` `on_closed` | The leave the page never sent. The room comes from the socket's media (`media:join`), else from Mongo by the connection id (`:137`), and the same leave runs naming the socket (`:144`) |
| A miss | `dao/room.rs:960`, the close itself `close_sessions` (`:1028`) | A leave or a socket close whose connection **never held** a session in that room closes the person's open sessions there that have no connection id: a page whose join went out before its socket had an id, or an older client's. A connection that holds its own session never touches them. Nor does one that held a session and closed it, because it is leaving twice: a repeated leave, a leave racing its socket's close, a leave after the call ended. A closed session keeps its `connection_id`, so the filter can tell (`$ne` on `sessions.connection_id`) |
| Sweep | `maintenance.rs:63` `close_orphaned_call_state`, every rollup cycle | Closes the open sessions in rooms that are **not** `in_progress`. A room in progress is skipped, so the sweep never reaches a session that keeps its call's count above 0 |
| Boot | `maintenance.rs:21` `stale_call_reset`, at startup under the lease (`crates/modules/conference/src/lib.rs:298`) | No call outlives a server start: every `in_progress` room is ended, then the sweep runs |
| Room deleted | `crates/modules/chat/src/room.rs:373`, `dao/room.rs:348` `cascade_delete` | The room's `room_members` rows go with its document, and their sessions with them. The call ends for everyone in it, on the pod serving it ([below](#a-room-deleted-mid-call-ends-its-call)) |

What a leave naming connection C may close:

| The open session | Closed? |
|---|---|
| the person's, connection C | yes |
| the person's, no connection id | only when C never held a session in that room |
| the person's, another connection | never: that is their other device |
| another person's | never: the update is keyed by the leaver's own `user_id` |

**Why a miss closes every session with no id, not only the oldest.** Such a session names
no device. On a miss the leaver's own session is among them, if it has one, and nothing
says which. Closing only the oldest would leave the leaver listed whenever an older dead
one sits beside it, which is the bug itself. Closing them all always takes the leaver out.

**What it does not heal.** Since #3416 the page never sends a join without the id, so
sessions with no id come only from older cached bundles, and these three cases last only
while those are in use:

1. A dead session with no id beside a later session of the same person that has one: that
   later session's leave closes only its own. The boot reset clears it at the next roll.
   An older bundle leaves exactly this when its first `media:join` finds the socket not
   open yet. The store's retry (`stores/conference.ts:172`) joins again on the open socket,
   this time with the id, so the person holds both sessions, and the page's leave closes
   the scoped one.
2. Two devices of one person that both joined without an id (both older bundles, both
   raced): a miss from one closes both, so the other drops off the list while still in the
   call, and a call the person was alone in ends.
3. A page whose socket redialled mid-call holds nothing under its new id, because the old
   socket's close took its session. Its Leave is a miss, and closes the person's sessions
   with no id in that room: an older bundle's, on another of their devices.

The disconnect cleanup reaches a session only through the socket's media or its own id,
so a socket that was never in the call, such as another tab of the same person, closes
nothing.

**Tests.** The #3416 block in `crates/tests/src/conference_tests.rs:2084`: a join with no
body, then a leave or a socket close; two devices; another person's session; a device that
already left, leaving again; a repeated leave; a socket never in the call. `ui/src/__tests__/stores/rooms.spec.ts:296`: the wait
and the refusal. `ui/e2e/conference-fast-join.spec.ts` holds back the socket's frames until after
the click, against a real API, and reads the outcome from the server's participant list.

### Who may use `media:*`: the participants of the call

The socket path admits only someone the REST path admitted. A connection may send a
`media:*` command for a room only while it is a participant of that room's call, and the
participation gate (`crates/modules/conference/src/media_gate.rs`) decides before any
handler runs.

```mermaid
flowchart LR
    F["media:* frame naming a room"] --> K{"which command"}
    K -->|media:join| J["admit_join: the room's tenant, its visibility, a call session for this socket"]
    J -->|admitted| P["placement: this pod, or forward to the owner"]
    P --> O["the owner admits again and seats the connection"]
    K -->|any other| S["placement"]
    S --> T["seat check on the pod that holds the seats"]
    J -->|refused| X["media:error Not a participant of this call"]
    T -->|no seat| X
```

| Command | Requires | Checked |
|---|---|---|
| `media:join` | What `call/join` checks: a member of the **room's** tenant (read from the room, never from the frame), the room's visibility, and an open call session for **this** connection, or one with no connection id (an older client). A session opened for another socket of the same person does not count | `media_gate.rs:114` `admit_join`, the session by `dao/room.rs:1108` `has_open_call_session`. Before placement (`ws_media.rs:169`), so a refused join claims no room and builds no router, and again on the pod that seats the connection, the owner of a forwarded join (`media_cluster.rs:982`) |
| every other `media:*` | This connection's seat in the room's media, as this user: a participant entry that only an admitted join creates | `media_gate.rs:151` `seat`, by `room_manager.rs:1086` `holds_seat`, in `dispatch_media_local` (`ws_media.rs:281`) on the pod that runs the command, so a forwarded command is checked at the owner, where the seats are |

- The handlers take the gate's proof, a `JoinPass` or a `Seat`, never a bare room, user or
  connection id (`dispatch_seated`, `ws_media.rs:299`). A new handler has nothing else to
  act on.
- A refusal says the same for every reason, `Not a participant of this call`
  (`media_gate.rs:35`). Only join, produce and consume answer at all, as they answered
  their failures before; the reason goes to the log.
- A `media:join` that took marks its connection's seat in the pod's socket table until
  that connection's `media:leave` of the room, its socket's close or its next join that
  took (`call_marks`, `ws_media.rs:180`), so at `act` a page in a call is never the one
  the socket budget ends
  ([below](#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)).
- `media:play_audio` plays only a live file of the call's own room, in the room's tenant,
  and each playback carries its own `playback_id` (`ws_media.rs:1060`).
- `GET /api/cluster/status`, which lists every live meeting room on a pod, is for platform
  admins only (`crates/api/src/routes/cluster.rs:23`).

**Tests.** `crates/tests/src/conference_gate_tests.rs`: an account of another org, a member
outside a Private room and a member not in the call each get nothing from any `media:*`
command, and nothing of theirs reaches the call; the participant path end to end; a
playback of another room's file, or of a removed one.
`cluster_tests::cluster_status_is_for_platform_admins_only`.

### A seat ends with the membership that admitted it

The gate checks membership once, at `media:join`. The seat it admits lasts only as long as
that membership: when someone is removed from the org or leaves it, or leaves the room, any
seat they hold in a call of that org or room goes at once, on whichever pod serves the call.
When no word of it reaches that pod, the pod finds it by its own seat check, within 40 s
([below](#the-pod-serving-a-call-checks-its-own-seats)).
The membership's owner tells `conference` through core's `MembershipLifecycle` hook
(`crates/core/src/hooks.rs:253`), once the membership row is gone, so nothing can be
admitted on it again while the seats are withdrawn. A room deleted mid-call ends every
membership of it at once, and so its whole call
([below](#a-room-deleted-mid-call-ends-its-call)).

```mermaid
sequenceDiagram
    participant R as member route (host) or room leave (chat)
    participant H as core.hooks
    participant C as conference (revoke.rs), the pod that served R
    participant O as the call's owner pod
    participant M as the person's sockets
    participant P as everyone else in the call
    R->>R: delete the membership row
    R->>H: org_member_removed / room_member_removed
    H->>C: MembershipLifecycle
    C->>O: media.withdraw_seats (or locally, when this pod serves the call)
    O->>O: close the person's transports, producers, consumers
    O->>M: room:call_ended, reason not_a_member
    O->>P: media:peer_left for each closed connection
    C->>C: close their call sessions: the count drops, a call they were last in ends
```

| Trigger | Told by | What ends |
|---|---|---|
| Removed from the org by an admin, or left it (`DELETE …/member/{user_id}`) | `crates/api/src/routes/user.rs:239`, `org_member_removed` | every call of the org they may sit in: the rooms they belong to whose call is live, and any where they still hold an open call session (`dao/room.rs:1141` `call_rooms_of_member`), plus any room on the pod where they sit (`revoke.rs:251`). Their open call sessions close through the hang-up path, `finalize_call_leave_db` |
| Left the room (`POST …/room/{room_id}/leave`) | `crates/modules/chat/src/room.rs:239`, `room_member_removed` | their seats in that room's call (`revoke.rs:223`). The membership row held their call sessions, so the leave itself drops the call's count (`dao/room.rs:526`), and a call they were the last one in ends (`call.rs:331` `settle_call_after_departure`) |
| The room was deleted (`DELETE …/room/{room_id}`) | `crates/modules/chat/src/room.rs:393`, `room_removed` | the room's call, for everyone in it (`revoke.rs:120` `room_deleted`): every seat, the router, the claim and the call's stats record ([below](#a-room-deleted-mid-call-ends-its-call)) |

- The seats close on the pod that holds them (`revoke.rs:355` `withdraw_seats_here`), reached
  over the bus as `media.withdraw_seats` when it is the other pod (`revoke.rs:316`,
  `media_cluster.rs:882`). A withdrawal that does not reach that pod (no answer within the
  bus deadline, or no bus on this pod) is not taken to mean the pod is gone: it may be alive
  and serving the call. It is a warning with the org, the room, the person and the pod
  (`alert = membership_seat_unreached`), conference's hook still answers `Ok` so the hooks
  after it run, and the pod serving the call ends the seat by its own check where it runs
  one ([below](#the-pod-serving-a-call-checks-its-own-seats)). A request that was only late
  closed the seat there and settled nothing: a call a room leave emptied stays `in_progress`
  at count 0 until the next leave in it or the next pod start (`maintenance.rs:21`
  `stale_call_reset`), as before the check. An org removal's hook settles the call itself.
- `room:call_ended` is what the web client already reads as "this call is over for you"
  (`ui/src/stores/ws.ts:471`): it tears the call down, with no client change.
- A join already on its way when the membership ends asks the gate again once its seat
  exists (`ws_media.rs:491`): either the withdrawal sees that seat, or the seat sees the
  membership gone and closes itself before the client hears anything.
- The routes answer the membership change whatever the hook says, since it has happened; a
  hook that fails (a database read or write of the call's books) is logged as an error with
  the org, room and person. A pod the withdrawal did not reach is no failure of the hook.
- Before the seats, `network` (first in `HOOK_ORDER`) removes the tunnel clients the person
  owns in the org ([tunnels.md](tunnels.md#what-ends-a-tunnel-client)). It never stops the
  cascade, so a failure there cannot keep a seat or a room membership alive.
- After the seats, `chat` (the record owner, later in `HOOK_ORDER`) drops the person's room
  memberships of the org they left (`crates/modules/chat/src/membership.rs`). Every room
  fan-out (messages, reactions, pins, typing, mentions) is addressed to those rows, so the
  org's rooms stop reaching the person with the org membership. Rows of people no longer in
  the org are ended by `POST /api/admin/room-members/prune`, an operator step (a dry run
  by default, bounded, idempotent).

**Tests.** `conference_gate_tests`: a member removed from the org, one who leaves it and one
who leaves the room each lose the seat at once (their client hears the call ended, the host
sees them leave, their transports, producers and consumers close, the host's consumer of
their camera closes, they are off the participant list and the count, and their socket gets
nothing more); `the_last_participant_leaving_the_room_ends_its_call`.
`cluster_tests::an_org_removal_on_one_pod_withdraws_the_seat_the_other_pod_holds` and
`a_room_leave_on_one_pod_withdraws_the_seat_the_other_pod_holds`.

### The pod serving a call checks its own seats

A withdrawal reaches only a pod that answers. When the bus request is lost or late, when
the pod that took the membership's end has no bus, when the pod serving the call runs an
older image during a roll, or when a membership goes by a path that never calls the hook,
no word reaches the seat, and the pod serving the call is not gone: the person would keep
hearing and being heard in a meeting of an org or a room they no longer belong to. So that
pod checks its own seats (`crates/modules/conference/src/seat_check.rs`). Its reads pick the
seats whose admission reads as gone twice in a row, a pass apart; the room guard `media:join`
runs then decides each, and only its refusal ends the seat there.

```mermaid
sequenceDiagram
    participant R as membership's end, on the pod the request reached
    participant O as the pod serving the call (seat_check.rs)
    participant DB as MongoDB primary
    participant M as the person's sockets
    participant P as everyone else in the call
    R--xO: media.withdraw_seats lost, late, no bus, or an older image
    R->>R: warn alert=membership_seat_unreached, the hook answers Ok, chat's hook runs
    loop every SEAT_CHECK_SECS = 10 s
        O->>O: read its seats into owned values, each connection with its send transport
        O->>DB: rooms by _id, tenant_members, room_members of members-only rooms, within 5 s
        DB-->>O: one complete read, each document decoded on its own, or a failed read
        O->>O: seats_to_end, a second miss in a row is a verdict
    end
    O->>DB: the room guard of media:join, for each verdict, all within 5 s
    DB-->>O: a refusal ends the seat, an admission, a failure or no answer keeps it
    O->>O: close each connection still holding the seat read, same person and send transport
    O->>M: room:call_ended, reason not_a_member
    O->>P: media:peer_left for each closed connection
    O->>O: warn seat check ended a call seat whose admission is gone, alert=seat_check_ended
    O->>DB: close their open call sessions, settle the call once
```

- **The loop.** Every pod runs it in a task of its own (`seat_check::spawn`,
  `seat_check.rs:280`, started at `crates/modules/conference/src/lib.rs:202`), every
  `SEAT_CHECK_SECS` = 10 s (`seat_check.rs:109`), the room reconcile's cadence. A pass is a
  read half and an end half, in that order (`check_seats_once`, `:341`). The read half
  (`read_seats`, `:370`) first reads the pod's seats out of the room manager into owned
  values (`seats_here`, `:325`): each person in each room, with their connections and the
  seat each holds, its send transport's id (`HeldSeat`, `:320`), which every join makes
  anew. No guard of the room manager is held across a read. The end half (`end_seats`,
  `:418`) ends only what the read half hands it, and a test drives the two apart to act
  between them.
- **The reads pick, the guard decides.** The reads re-check two of the three checks
  `media:join` passed (`media_gate.rs:114`): membership of the room's org (the `tenant_id`
  the room records), and, in a room whose visibility `requires_membership()` (Private,
  Secret), a room membership. Each counts as `is_member` counts it: `{tenant_id, user_id}`
  for the org, `{tenant_id, room_id, user_id}` for the room. The third, an open call session
  for the connection, is not re-read: a person's other tab, or a call whose sessions a sweep
  closed, would lose a seat they are entitled to. What the reads find is a cheap filter: it
  picks the seats to ask the room guard about, and the guard's own answer decides each, so
  any admission path the guard has or gains keeps its seats with no change here.
- **One read a pass, three queries, from the primary** (`read_admissions_unbounded`,
  `:907`): the rooms by `_id`; `tenant_members` by `$in` lists of the rooms' orgs and the
  people, on its unique `(tenant_id, user_id)` index (`crates/db/src/indexes.rs:155`); and,
  for the members-only rooms only, `room_members` by `$in` lists of their orgs, the rooms and
  the people, the three fields `RoomDao::is_member` names
  (`crates/services/src/dao/room.rs:565`), served by the unique `(room_id, user_id)` index
  (`crates/modules/chat/src/lib.rs:276`) with the org checked on the rows it fetches, or by
  `(user_id, tenant_id)` (`:260`); no index is new. Each query has a projection and reads the
  primary whatever the connection string says (`seat_check.rs:951`), so a person added a
  moment ago reads as a member, as the join's own gate read them; all three together within
  `READ_TIMEOUT` = 5 s (`:117`). A pod with 300 seats in 20 rooms makes three indexed queries
  every 10 s, with `$in` lists of at most 20 rooms, their orgs and the seated people, and
  reads back at most about 620 small documents; a pod with no seats reads nothing.
- **The verdict** (`seats_to_end`, `:219`, a pure function), counted by the person in the
  room. A seat whose admission the `MISSES_TO_END` = 2nd complete read in a row finds gone
  (`:113`) is a verdict. A read that fails, breaks off or is late changes nothing, not even
  what it forgets, and from the `FAILED_READS_TO_WARN` = 3rd in a row each one warns
  (`:121`). A person found admitted, one seated in a room the read found no document for
  (the reconcile's case, [below](#a-room-deleted-mid-call-ends-its-call)), and one a document
  that did not decode bears on all start again from zero, and a seat no longer held is
  forgotten.
- **A document that does not decode costs only its own seats their verdict.** Each room
  document and each membership row decodes on its own (`RoomsRead::decode`, `:677`;
  `decode_rows`, `:748`). One that does not fails no read: the seats it bears on read
  `Unreadable` (`:178`), and every other seat reads as the complete read would read it
  without that document (`readings_of`, `:828`). When in doubt, more seats lose their
  verdict, never fewer:

  | The document that does not decode | The seats it bears on, which get no verdict |
  |---|---|
  | a room (a visibility the model does not know, a `tenant_id` that is not an id) | the room's own. It stays out of the membership reads, and its `_id` decodes, since the read matched it by `_id` |
  | a `tenant_members` row (an id in an array, an id missing) | every seat whose room's org is among the row's `tenant_id` values and whose person is among its `user_id` values |
  | a `room_members` row | every seat whose room is among the row's `room_id` values and whose person is among its `user_id` values, whatever its `tenant_id` |

  A value is the id itself or an array's elements, and a field that holds no id could name
  any. ⚠️ A membership row that does not decode is never "absent": `TenantDao::is_member`
  counts rows without decoding them (`crates/services/src/dao/tenant.rs:639`), so the guard
  admits a person through an org row whose `tenant_id` is an array holding the org, and
  skipping such a row would end a seat the guard admits. A `room_members` row of no org or
  of another org is no doubt: the filter never matches it, as the guard's own filter never
  does. Each document that does not decode warns (`ODD_DOCUMENT`, in the log below); while it
  stays so, a pod warns about it at most once an hour (`ODD_DOCUMENT_WARN_EVERY`, `:174`),
  and again at its first pass after a start.
- **The room guard decides each end** (`ask_the_room_guard`, `:535`). For each verdict the
  end half asks `roomler_ai_mod_chat::guards::require_room_in_tenant_with`
  (`crates/modules/chat/src/guards.rs:89`), the function `media:join`'s gate runs
  (`crates/modules/conference/src/guards.rs:24`), about the person, in the org the read found
  for the room. Its two DAOs sit on a handle that reads the primary (`on_the_primary`,
  `seat_check.rs:579`), as the check's own reads do: the driver's default is the primary, but
  a connection string naming another read preference would move the default DAOs to a
  secondary, where a lagging one could admit a person whose row is gone or refuse one added a
  moment ago. At most `GUARD_READS_AT_ONCE` = 8 asks run at once (`:149`), all within one
  deadline of `READ_TIMEOUT` (`:539`). Only a refusal ends a seat, matched by the error's
  variant (`guard_word`, `:518`), never by its message, and never through `admit_join`'s
  folded refusal:

  | The guard answers | The seat |
  |---|---|
  | `NotAMember`: not in the room's org (`chat/src/guards.rs:49`) | ends, and `ENDED` names the refusal (`guard = not_a_member`) |
  | `Forbidden`: a private room the person is not in (`:81`) | ends (`guard = forbidden`) |
  | `NotFound`: no live room of that id in the org (`:51`), or a secret room the person is not in (`:79`) | ends (`guard = not_found`) |
  | `Ok`: it admits the person | stays, and warns `GUARD_ADMITS` with what each read found |
  | any other error (a failed read, a row its typed read cannot decode), or no answer by the deadline | stays: debug, and from the 3rd in a row a warning |

  A verdict the guard does not refuse is spent, and the seat is read again from zero, so a
  guard that does not answer keeps it for two more passes at least. The 24-cell matrix test
  stays as the other direction: wherever the guard refuses, the reads find the seat gone.
- **One teardown, counted once.** A seat the guard refuses ends as a withdrawal that reached
  it ends (`revoke::withdraw_these_seats_here`, `revoke.rs:372`), for each connection still
  holding the seat the pass read: the same person and the same send transport, decided and
  removed under one lock of the room's map (`RoomManager::close_participant_seat`,
  `media/room_manager.rs:1280`, one `remove_if`). A connection that took a seat again since
  (a rejoin on it makes a new send transport) or closed meanwhile (a hang-up, a withdrawal
  that came late) is left alone, and a seat taken since is the next passes' to judge. Each
  connection closed hears `room:call_ended` with `reason: "not_a_member"` once, and everyone
  left hears `media:peer_left` once for it. Then the call's books, as a hang-up keeps them
  (`seat_check.rs:485`): the person's open call sessions in the room close and the count
  drops (`finalize_call_leave_db`, `call.rs:302`), and the call is settled once: by finalize
  when it closed their last session, else by the check (`settle_call_after_departure`,
  `call.rs:331`), as when the membership's hook closed the sessions already or finalize
  failed. So a call they were the last one in ends on the pod where its media is. A pass that
  closed nothing for a verdict logs nothing and keeps no books. A room row deleted by a raw
  write took its call sessions with it; the count it leaves is the stale sweep's, not the
  check's. ⚠️ **The cross-pod repeat stays.** Where the pod that took an org membership's end
  closed the person's sessions (its hook's finalize settles the call, `revoke.rs:251`) and
  the pod serving the call then ends the seat by its check, that pod settles too: the room's
  members hear `room:call_updated` twice, with one count. Nothing dedupes it across pods.
- **The bound.** On a pod whose reads succeed, a seat whose admission is gone ends within
  `2 × (SEAT_CHECK_SECS + 2 × READ_TIMEOUT)` = 40 s of the membership's end: the read under
  way then, two sleeps, the two reads that miss and one ask of the room guard, each at its
  5 s limit (each takes milliseconds on a healthy pod, so the seat goes in about 20 s). Asks
  about other seats in the same passes can add up to 5 s to each of the two passes before the
  deciding one, 50 s at most: many seats ending at once (an org removal of a person seated in
  many rooms on one pod) cost one ask each, 8 at a time, all within their pass's one 5 s
  deadline. A guard that does not answer keeps the seat for two more passes. Before the
  guard decided, the bound was `2 × (SEAT_CHECK_SECS + READ_TIMEOUT)` = 30 s.
- **Doubt keeps the seat.** Wherever the guard admits, the seat stays, whatever the reads
  found, and a read or an ask that fails or is late keeps every seat it bears on. A room that
  still has a document, a tombstone included, is judged by its memberships, as the reconcile
  reads "no document" literally: the guard, which answers 404 for a tombstone, is asked only
  about a seat whose admission the reads found gone.
- **The window that is left.** A person added back after the guard's read and before the
  close loses the seat they held, and is admitted again on their next join. Before the guard
  decided, the same read-then-act window ran from the deciding read to the close, wider.
- **Who holds a seat.** Every participant entry is made by `RoomManager::create_transports`
  (`media/room_manager.rs:333`), whose one caller, `handle_media_join` (`ws_media.rs:476`),
  takes a `JoinPass` that only `admit_join` mints (`media_gate.rs:138`). A recording is no
  seat (a member uploads it over REST), and the room manager's RTP taps are kept apart from
  its participants. ⚠️ A seat made any other way (a recorder, a bot, a pipe between pods or
  workers: anything no membership admits by design) must be skipped by the check, or the
  check ends it.
- **The switch.** `ROOMLER__CONFERENCE__SEAT_CHECK` (`SWITCH`, `seat_check.rs:124`) is read
  from the environment only, once, as the pod starts: no config file sets it (`Settings` has
  no `conference` section), and turning it off takes a pod restart with the variable set,
  not a new image. `spawn` reads it in one line and hands the value to `start` (`:289`),
  which the tests drive with each value. `false`, `0`, `off` or `no`, in any case and with
  the space around it aside, turns the check off on that pod; unset, empty, `true`, `1`, `on`
  or `yes` leaves it on; any other value leaves it on and warns (`SWITCH_UNKNOWN`), so a typo
  never turns it off unseen (`switch_of`, `:263`). As it starts, a pod logs
  `seat check: on this pod` or `seat check: off on this pod` at info; with it off, a seat no
  withdrawal reached keeps its call.
- **The log, read by hand.** Each line has one wording, and most an `alert` field: a handle
  for a person reading the pod logs, on which nothing files or pages. Count them with
  `grep -F` on plain text (strip the colour codes from a log older than #4402's roll first):

  | Line (its wording, and what it carries) | `alert` | Expected | A count above that means | Seen firing in |
  |---|---|---|---|---|
  | `seat check: on this pod` / `seat check: off on this pod`, info (`seat_check.rs:307`, `:292`) | none | one of the two at each pod's start | | every test app's log |
  | `seat check: ended a call seat whose admission is gone` (`ENDED`, `:132`): the org, the room, the person, the connections closed, both readings and the guard's refusal (`guard`) | `seat_check_ended` | one per seat no withdrawal reached, beside a membership's end | a seat ended with no membership's end near it: read its two readings and its `guard` | `cluster_tests::an_org_removal_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` |
  | `seat check: the room guard admits a seat its reads found gone; the seat stays` (`GUARD_ADMITS`, `:145`): the org, the room, the person and both readings | `seat_check_guard_admits` | 0 | the reads and the guard disagree (an admission path the reads do not know): the seat stays | `seat_check_tests::a_seat_the_room_guard_admits_is_not_ended_whatever_the_reads_found` |
  | `seat check: a document did not decode; the seats it bears on get no verdict` (`ODD_DOCUMENT`, `:135`): the collection, the `_id` and the fields read | `seat_check_odd_document` | 0 | a document the models cannot read: the seats it bears on go unchecked while it stays | `seat_check_tests::a_document_that_stays_odd_warns_once` |
  | `seat check: the switch has a value it does not know; the check runs on this pod` (`SWITCH_UNKNOWN`, `:128`): the value | `seat_check_switch_unknown` | 0 | a mistyped switch: the check runs anyway | `seat_check_tests::the_switch_decides_inside_spawn` |
  | `seat check: the admissions read keeps failing; no seat ends here until it reads again` (`:386`) | none | 0 | a pod that ends no seat until it reads again | `seat_check_tests::a_failed_read_ends_no_seat_and_keeps_the_count` |
  | `seat check: the room guard keeps failing to answer; the seat stays` (`:452`) | none | 0 | a guard that cannot read: every verdict is kept | `seat_check_tests::a_seat_whose_room_guard_cannot_answer_is_kept` |
  | `call seat withdrawal did not reach the pod serving the call; that pod's seat check ends the seat where it runs one, and a pod without the check keeps it` (`revoke.rs:316`): the org, the room, the person and the pod, on the pod that took the membership's end | `membership_seat_unreached` | once per room with a remote claim when a removal lands in a roll's mixed minute, else 0 | a bus that did not answer | `cluster_tests::an_org_removal_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` |

  The unreached line keeps its prefix, `call seat withdrawal did not reach the pod serving the
  call`, byte for byte, so a roll's count reads it on both images; only what follows the
  semicolon changed.
- **Mixed versions.** The check runs where the seat lives and adds no message:
  `media.withdraw_seats` and its reply are unchanged, so pods on either image ask and answer
  each other as before. During a roll, the pod on the previous image runs that image's check:
  before #3950, one that ends a verdict on its own reads with no word from the guard; before
  #3839, none, and a seat it serves that no withdrawal reached lasts until that pod is
  replaced.

**Tests.** `seat_check::tests`: a seat ends on its second miss in a row and not before; an
admitted seat never ends; a failed read changes nothing; one miss then found starts again
from zero; no room document and no reading give no verdict; only the seat whose admission is
gone ends; a seat no longer here is forgotten; both readings are reported; the switch knows
its on and off values and no others; a room document decodes with the model's visibility
default; the readings of a world of documents are the ones a complete read gave before, and
a room document, an org row or a room row that does not decode costs only the seats it could
name their verdict (`the_worlds_readings_are_the_ones_master_gives` and the three after it);
the room rows are read by the rooms' orgs, as the guard reads them;
`only_a_refusal_of_the_room_guard_ends_a_seat`;
`a_document_that_stays_odd_warns_once_an_hour_at_most`. `media::room_manager::tests`:
`a_close_of_a_gone_or_a_foreign_connection_reports_false_and_changes_nothing` and
`a_close_of_a_seat_taken_again_on_its_connection_reports_false_and_keeps_it`.
`seat_check_tests` (one pod; each cell drives its own passes, the read and the end half apart
where it says so, within the background loop's 10 s window):

| Test | What it pins |
|---|---|
| `a_room_document_that_does_not_decode_costs_only_its_own_seats_their_verdict` | a room of a visibility the model does not know blinds the pass to no other seat |
| `an_org_row_that_does_not_decode_keeps_the_seats_it_could_admit_and_blinds_no_other` | an org row with an array `tenant_id`, which the guard admits by, gives that seat no verdict, and another seat ends |
| `a_room_row_that_does_not_decode_keeps_the_seats_it_could_admit_and_blinds_no_other` | the same for a room row with an array `room_id` |
| `a_room_row_without_its_org_is_not_read` | a `room_members` row with no `tenant_id` is not read, so it blinds the pass to nothing |
| `a_room_row_of_no_org_does_not_hide_the_seat_it_names` | nor does it hide the seat it names: the guard refuses, and the seat ends |
| `a_document_that_stays_odd_warns_once` | `ODD_DOCUMENT` fires, once over three passes, and ends nothing |
| `a_failed_read_ends_no_seat_and_keeps_the_count`, `a_late_read_ends_no_seat_and_keeps_the_count` | a read that fails (the 3rd in a row warns) or is late ends nothing and keeps the miss before it |
| `one_person_on_two_connections_loses_both_seats_counted_once` | both connections close, under one key, each frame heard once |
| `an_ended_seat_settles_its_call_once` | the host hears one `room:call_updated`, as a hang-up gives |
| `a_seat_the_room_guard_admits_is_not_ended_whatever_the_reads_found` | a verdict for an entitled person ends nothing and `GUARD_ADMITS` fires; the same verdict ends the seat once the guard refuses |
| `a_seat_whose_room_guard_cannot_answer_is_kept` | a guard that cannot be reached keeps the seat (the 3rd in a row warns) |
| `a_pass_ends_only_the_seat_it_read`, `a_join_on_a_new_connection_after_the_read_is_not_ended_by_that_pass` | a rejoin on the same connection, or a join on another, between the read and the end keeps its seat |
| `a_reached_withdrawal_during_a_pass_leaves_it_nothing_to_end` | a withdrawal that reached the seats first leaves the pass nothing, each frame heard once |
| `the_switch_decides_inside_spawn` | no loop for each off value; a loop, and `SWITCH_UNKNOWN`, for a value it does not know |

`cluster_tests`:
`an_org_removal_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` and
`a_private_room_leave_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` (the pod
serving the call cannot be reached: the removal answers, chat's hook runs, and the seat ends
within the bound with `not_a_member`, the call going on for the host, counted once; both
fail without the check), `the_seat_checks_reading_agrees_with_the_room_guard_in_every_cell`,
`an_entitled_member_keeps_the_seat_across_seat_checks`,
`a_person_the_rooms_visibility_admits_without_a_room_row_keeps_the_seat` and
`the_seat_check_ends_only_the_seat_whose_admission_is_gone_and_once` (the same person's seat
in another room of the org and in a room of another org stays, a call they were the last one
in ends, and passes after the closes end nothing).

### A room deleted mid-call ends its call

Deleting a room (`DELETE /api/tenant/{tenant_id}/room/{room_id}`, `MANAGE_CHANNELS`) ends
every membership of it at once: `cascade_delete` (`dao/room.rs:348`) removes the room's
document and its `room_members` rows, and the call sessions those rows held go with them.
The call running in the room ends with them, for everyone in it, on whichever pod serves
it. `chat` tells `conference` through `MembershipLifecycle::room_removed`
(`crates/core/src/hooks.rs:288`) once the room is gone
(`crates/modules/chat/src/room.rs:393`).

```mermaid
sequenceDiagram
    participant D as room delete (chat), on the pod the request reached
    participant H as core.hooks
    participant C as conference (revoke.rs)
    participant O as the pod serving the call
    participant P as each connection seated in the call
    D->>D: cascade_delete: the room, its memberships, their call sessions
    D->>H: room_removed
    H->>C: MembershipLifecycle
    C->>O: media.close_room, reason room_deleted (or locally, when this pod serves the call)
    O->>O: close every seat's transports, producers, consumers, the router, release the claim
    O->>P: room:call_ended, reason room_deleted
    O->>O: close the call's stats record, by the room
    Note over O: no word of the delete reached it: two reconcile reads in a row find no room document, and the same teardown runs
```

- **The order: the delete first, then the hook.** Every admission reads the room's document
  (`media_gate.rs:127`), so once it is gone nothing new is admitted while the call ends. A
  join or a start already on its way when the room went looks again once it has built its
  seat or its router (`ws_media.rs:500`, `call.rs:62`), and a room that is gone takes an
  empty router with it.
- **One teardown.** Whatever finds a deleted room's call ends it in `close_room_here`
  (`media_cluster.rs:475`), the way `call/end` ends a call: every seat's transports,
  producers and consumers close, the router goes and the claim is released. The release
  waits at most `CLAIM_RELEASE_BOUND`, 2 s: a Redis link lost without a reset parks a
  command with no answer, and the people are told all the same, while the record's own
  30 s TTL ends the claim. Each connection
  that was seated hears `room:call_ended` with `reason: "room_deleted"` (`revoke.rs:170`
  `deleted_rooms_call_ended`), and the call's stats record closes by the room
  (`dao/stats.rs:473`), because the room's `current_call_id` went with its document. The
  member list went too, so the connections to tell come from the call's media, and they are
  told wherever their sockets are (`send_to_connection_routed`).
- **The other pod.** A delete that reaches the pod not serving the call asks the one serving
  it over the bus: `media.close_room` with `reason: "room_deleted"` (`media_cluster.rs:397`
  `close_room_everywhere`, handled at `:898`). The hook awaits one directory read, at most
  one request whose reply waits at most `RPC_DEADLINE`, 2 s
  (`crates/core/src/cluster/bus.rs:42`), a second read and a release when no reply comes,
  and one update of the stats record.
- **The delete waits a bounded time.** The hook runs in a task of its own, and the delete
  waits for it at most `ROOM_REMOVED_BOUND`, 5 s (`crates/modules/chat/src/room.rs:351`),
  well above the slowest healthy teardown. Past the bound (a Redis or Mongo node lost
  without a reset hangs a read without end), or when the client hangs up, the delete
  answers and the teardown goes on: it is never cut off between a router removed and its
  people told. The task itself logs how the teardown ended, so a failure past the bound is
  still seen: an error names each holder that failed, and a teardown that ends after the
  delete answered says how long it took.
- **The pod serving the call ends it on its own** when no word of the delete reached it: the
  hook failed, its request was lost, or a pod whose code ends no call served the delete. Its
  reconcile (`end_calls_of_rooms_gone`, `media_cluster.rs:704`), a loop of its own every
  `MEDIA_REFRESH_SECS` = 10 s (`:934`), apart from the claim heartbeat so that neither
  waits for the other, reads the documents of the rooms it serves media for, and a room
  with no document in `MISSES_TO_END` = 2 reads in a row (`:680`) is gone: its call ends
  through the same teardown, within about 20 s. Only a read that completes counts: one that
  fails, breaks off or takes longer than 5 s (`:684`) changes nothing, and from the third
  failed read in a row (`FAILED_READS_TO_WARN`, `:688`) each one is a warning, so a
  reconcile that cannot read shows in the log. "No document" is literal: a legacy room that
  still carries `deleted_at` has a document, and its call is left alone. The reconcile runs
  on every pod, whether or not it has a cluster directory.
- **The delete answers 200 whatever the hook says**, since the room is gone. When the pod
  serving the call could not be reached (`RoomClose::NotReached`, `media_cluster.rs:377`),
  the hook fails, the delete logs it as an error with the org and the room, and that pod
  ends the call itself as above. When no reply comes in time, the claim is read again
  (`media_cluster.rs:434`): a claim gone with the media means that pod closed the call and
  answered late, and nothing failed (`RoomClose::Owner` with no seats); a claim that still
  names it, as a crashed pod's does until its record runs out, is pruned and stays a
  failure. Every holder of `room_removed` runs even when one before it fails
  (`crates/core/src/hooks.rs:455`), and the error names each failure. A stats record that
  does not close behind the reconcile or a guard of a join or a start is closed by the stats
  rollup's orphan sweep as `stale_reset` within 15 minutes (`maintenance.rs:63`
  `close_orphaned_call_state`, each cycle at `crates/api/src/stats_rollup.rs:633`).
- **It is idempotent.** A call that already ended, or a second `room_removed`, finds no
  media and no open record: nothing closes and nobody hears anything.
- **During a roll**, a pod on the previous image that serves the call takes the request as
  an ended call: its seats, router and claim go, but its people hear nothing until that pod
  is replaced. A request with no `reason`, as the previous image sends, closes the room as
  an ended call, as before.
- The web client reads `room:call_ended` as "this call is over for you" whatever its reason
  (`ui/src/stores/ws.ts:471`), so a deleted room needs no client change.

**Tests.** `conference_gate_tests`: `deleting_a_room_mid_call_ends_its_call_for_everyone_in_it`,
`deleting_a_room_leaves_a_call_in_another_room_alone` (the deleted room has no call, and
the call's people are members of it),
`removing_a_room_whose_call_ended_or_a_second_time_tells_no_one`,
`a_room_removed_again_after_its_call_ended_ends_nothing_twice`,
`a_call_whose_room_is_gone_is_ended_by_the_pod_serving_it`,
`a_router_left_for_a_room_already_gone_is_reaped` and
`a_room_delete_answers_at_its_bound_and_its_teardown_runs_on` (a holder that outlasts the
bound: the delete answers at the bound and the holder still runs to its end; it fails both
with the hook awaited inline and with a plain timeout around it). `cluster_tests`:
`a_room_deleted_on_the_pod_serving_its_call_ends_the_call_on_both_pods`,
`a_room_deleted_on_the_other_pod_ends_its_call_on_the_pod_serving_it`,
`a_call_whose_room_is_gone_is_ended_by_the_pod_serving_it_across_pods`,
`the_pod_serving_a_deleted_rooms_call_tells_its_own_people`,
`a_room_deleted_while_the_pod_serving_its_call_cannot_be_reached_ends_it_afterwards` (the
delete answers within the bound, and the reconcile ends the call) and
`a_close_answered_too_late_after_its_claim_went_is_no_failure`. The two-miss rule and the
close request's reason are unit tests in `media_cluster::tests`, and every holder running
past a failing one is `hooks::tests::a_holder_that_fails_a_deleted_room_does_not_stop_the_others`.
The guards of a join and a start that raced the delete have no test of their own: reaching
either needs the room to go between two reads inside one request, which no test can time
without a seam in production code. What they miss, the reconcile reaps within two passes
(`a_router_left_for_a_room_already_gone_is_reaped`).

### A socket's `media:*` frames are limited

Each socket has a token bucket for its `media:*` frames: `[meetings] media_frame_burst`
frames at once (400), refilled at `media_frame_rate` a second (20)
(`crates/config/src/settings.rs:323`, `:328`; env `ROOMLER__MEETINGS__MEDIA_FRAME_BURST` and
`…_RATE`; `0` turns the limit off). A frame is counted on the pod that holds the socket, as it
arrives and before anything is looked up for it (`ws_media.rs:57`), so a frame forwarded to
the call's owner pod is counted once, where it came in.

| A frame over the limit | Where |
|---|---|
| is not run, and the socket hears `media:error` with `code: "rate_limited"`, `retry_after_ms` (the time until the bucket holds a frame again) and a `message` | `crates/modules/conference/src/frame_limit.rs:48` `refused` |
| leaves the socket open: a client that overruns loses that frame, never its socket or its call | the same |
| counts in `media_frames_rate_limited_total` on `GET /api/cluster/status` | `crates/core/src/cluster/metrics.rs:41`, `crates/api/src/cluster/metrics.rs:64` |
| is logged: the socket's first refusal at warn, and its total at info when it closes | `frame_limit.rs:48`, `:85` `socket_closed` |

**How deep, measured.** The deepest burst a real client sends is a join into a large
meeting: the join, one `media:consume` for every producer already in the call, back to back
as fast as the answers come (`consumeChain`, `ui/src/stores/conference.ts`), both
transports' connects, its own camera and microphone, and the view reports its tiles trigger.
`conference_rate_tests` builds Business's largest meeting, 100 people with a camera and a
microphone each, and joins it that way: **212 frames** (1 join, 198 consumes, 2 connects,
2 produces, 9 view reports) in about 1 s, at most 211 in any one second. The default holds
that join on the bucket's depth alone, with room for screen shares, people on two devices and
a rejoin a second later. The refill is twice the fastest steady sender the client has, the
view report (debounced to 10 a second while the grid scrolls), and holds a flood to 20 frames
a second after its first 400.

**Tests.** `conference_rate_tests`: the 100-person join passes the shipped limit whole, and a
flood of 1000 frames on the same socket right after it is refused frame by frame (791
refused, 209 run, measured), the socket answers a ping and gets on with the call once the
bucket refills; a refusal's wire and that the frame never reaches the participation gate; a
zero burst turns the limit off. Unit: the bucket's arithmetic (`frame_limit.rs` `tests`).

### A meeting receives what is visible (FR-127 P1)

One room is one mediasoup router on one worker thread, and every participant's every
video stream used to be forwarded to every other participant whether or not a tile showed
it — which is the N×(N−1) that FR-115 O4 measured running out at about 20 cameras.
[FR-127](fr/FR-127-meeting-room-scales-past-one-worker.md) lifts that in three levers; P1
is the first: **the viewer says what it renders, and the server forwards only that.**
Audio always flows, and the microphone is produced with Opus DTX so a silent participant
costs the worker about one packet every 400 ms instead of fifty a second.

```mermaid
sequenceDiagram
    participant V as Viewer (browser)
    participant S as Owner pod (ws_media.rs → room_manager.rs)
    participant W as mediasoup worker

    V->>S: media:join {room_id, caps: ["view"]}
    S-->>V: media:transport_created {…, meeting: {view, audio_dtx, simulcast: null}}
    S-->>V: media:new_producer (one per producer already in the room)
    V->>S: media:consume (one per producer)
    S->>W: Consumer created paused for video the view does not name, resumed for audio
    Note over V: the layout mounts its tiles and each remote tile reports it is on screen
    V->>S: media:view {room_id, seq, video: [{producer_id, w, h} …]} (the whole set, debounced 100 ms)
    S->>W: resume the named video consumers, pause the rest, audio untouched
    W-->>V: a key frame per resumed consumer (the worker requests it on resume)
```

**The wire** — two additive fields, both ignored by a server or a client that predates them:

| Message | Change | Where |
|---|---|---|
| `media:join` | `caps: ["view"]` declares a client that will report its view. Read only while the lever is on | `crates/modules/conference/src/ws_media.rs:468` |
| `media:transport_created` | `meeting: { view, audio_dtx, simulcast: null }` — the levers this server runs, so a behaviour the client carries (DTX now, simulcast in P2) keeps a server-side switch | `ws_media.rs:638`, `meeting_levers` at `:847` |
| `media:view` | `{ room_id, seq, video: [{ producer_id, w, h }] }`, the WHOLE rendered set, never a delta: idempotent, self-healing after a lost message. `seq` only grows, and the server drops a report older than the one it holds. `w`/`h` are device pixels, kept for P2's layer map | the arm at `ws_media.rs:321`, the handler at `:864`, applied by `RoomManager::apply_view` (`media/room_manager.rs:654`) |

It is dispatched where `media:consume` is — through the C-4 placement gate — so a viewer
whose socket is on the other pod reaches the owner's participant state over `media.cmd`
like every other command, and one connection's `join` → `view` → `consume` order holds end
to end because the WS loop awaits each message in turn.

**Three states, never collapsed.** A participant's view is `Option<ViewState>`
(`media/room_manager.rs:56`, the pure half in `media/view.rs:38`):

| `ParticipantMedia.view` | Who | Video consumers | Audio consumers |
|---|---|---|---|
| `None` | a legacy client — no `caps` on its join, or the lever off | all resumed, as before P1; a `media:view` from it is ignored (`room_manager.rs:685`), never read as "show nothing" | resumed |
| `Some(empty)` | a view client that renders nothing yet (just joined, navigated to the mini view, its grid empty) | all paused | resumed |
| `Some(set)` | a view client showing `set` | the named ones resumed, every other paused | resumed |

The decision is pure and unit-tested (`view::wants`, `view.rs:68`; `view::plan`,
`view.rs:97`): a consumer is created with `ConsumerOptions.paused = !wanted`
(`room_manager.rs:589` — ⚠️ mediasoup 0.20.0 creates consumers *resumed* by default,
whatever the old comment there said), and a report that names a producer before its
consumer exists is kept and honoured at the consume.

**No map guard across a worker round trip (P1.1).** Every async method of the room
manager reads under its DashMap guards, drops them, awaits the worker, and takes a guard
again only to record the result — the pattern FR-30's `set_producer_paused` set. A guard
held across an `.await` does not park the task that holds it; it parks the **thread** of
every task that wants the same shard, and a production pod's 2 CPUs give tokio 2 worker
threads:

```mermaid
sequenceDiagram
    participant A as task A (consume)
    participant W as mediasoup worker
    participant B as tasks B, C (consume)
    participant RT as tokio's 2 threads
    A->>A: takes the participant's entry
    A->>W: consume, then await
    B->>RT: scan the same map, PARK both threads
    W-->>A: answered, A is ready to run
    Note over A,RT: no thread is left to poll A, so the entry is never released<br/>and /health stops answering until the liveness probe kills the pod
```

P1 first shipped with `consume` holding the participant's entry across both of its round
trips, and on 2026-10-27 a field run's joins froze a production pod that way twice before
it was rolled back. Two nets now catch it, and neither catches everything:

- **A build error for the common shape.** The root `clippy.toml` lists dashmap's guard
  types for `clippy::await_holding_invalid_type`, which CI's `-D warnings` denies. A guard
  dropped with `drop()` still counts, because a value that was borrowed stays in the future
  until its scope ends, so a guard lives in a block that ends before the await
  (`connect_transport`, `room_manager.rs:359`). ⚠️ The lint matches the type of the value
  held, so it sees a bare guard but **not** one inside an `Option` (a `map.get(k)` kept
  unwrapped), a `Result`, a tuple, a struct or an iterator adapter. The review measured
  it: `consume` holding an `Option<RefMut>` across its awaits passed clippy. Read what the
  await needs into owned values first, and `rooms_ref()` is crate-private so every caller
  is behind the same gate.
- **Tests on two worker threads** (`room_manager.rs`'s `tests`, `room_manager.rs:1558`). A burst of
  joins, publishes, consumes and view reports in one room, behind a watchdog: on the old
  code both threads park in dashmap's lock and the test fails at 60 s, and the review's
  `Option<RefMut>` variant froze it too. Fixed, the conference unit suite finishes in under
  2 s. Three more tests hold a participant's turn from the outside, so dropping the turn
  or its identity check fails them deterministically, and a 50-round race of two room
  creators checks `create_room`.

What the held guards used to serialise as a side effect, three pieces now hold explicitly:

| Piece | Rule | Where |
|---|---|---|
| the participant's `ops` turn | an async mutex that `consume` and `apply_view` hold from decision to record, so a report cannot land between a new consumer's `wanted` and its push into `consumers`; a waiter yields its thread | `room_manager.rs:67`, taken at `:538` and `:665` |
| "the same participant" | a record step re-reads the participant and compares its `ops` to the one it started with: a participant that left meanwhile, or left and joined again on the same connection, gets nothing recorded, and the new producer or consumer is dropped, which closes it | `room_manager.rs:488`, `:618` |
| one room per id | two joins that both found no room each build a router, and the first to insert keeps the room; an `insert` would have replaced a room that may already hold the first joiner's transports | `create_room`, `room_manager.rs:243` |

**Two pauses, two flags.** FR-30's owner pause is `Producer::pause()`, which the worker
mirrors into every consumer's `producer_paused` and which `media:consumer_created` and the
`media:producer_paused` event carry. The viewer's pause is `Consumer::pause()`, the
consumer's own `paused`. Nothing in P1 reads or writes the owner's flag, and the planner's
input (`view::ConsumerLine`, `view.rs:80`) has no field for it, so the two cannot be
confused: a viewer hiding a tile changes nothing another viewer sees, and an owner's pause
reaches every viewer whatever their view says. Locked against a real worker by
`crates/tests/src/conference_view_tests.rs:439`.

**What "visible" is.** Each remote `VideoTile` runs an `IntersectionObserver` on its root
(`ui/src/components/conference/VideoTile.vue:481`), which applies the clip of every
scrolling ancestor, and emits `visible: { visible, w, h }` once per change and `false` on
unmount (`:527`), while its parent still listens. Every layout forwards it with the stream
key (`layouts/TiledLayout.vue:23`, `SpotlightLayout.vue:25`, `SidebarLayout.vue:25`), the
call page hands it to the store (`ConferenceView.vue:441`), and the store keeps the tiles on
screen, maps stream keys to the video producers it consumes
(`ui/src/stores/conference.ts:428`) and sends one `media:view` at most every 100 ms
(`:672-734`) — and again every 15 s while in the call and when the tab returns to the
foreground, so a report the socket dropped or a forward the owner pod never got heals
within the period (`seq` keeps the re-send idempotent, and the server plans nothing for a
report that changes nothing). A tile never reports for the local stream: nothing is received
for it. The cap is declared on the join only where an `IntersectionObserver` exists: a
declared viewer that never reported would have every camera paused.

| Layout | Rendered | In the view |
|---|---|---|
| tiled | `primary`, at most `tiledMaxTiles` (`useConferenceLayout.ts:306`), no scrolling | exactly the rendered remote tiles |
| spotlight | the big tile, a 120 px filmstrip that scrolls sideways | the big tile plus the strip tiles inside the strip's viewport |
| sidebar | the big tile, a 280 px column that scrolls | the same rule |
| the mini view (another page of the app, `MiniConference.vue`) | up to three remote cameras in the app bar's widget, no `VideoTile` | exactly those three (the widget reports them itself; the per-key count tolerates its report overlapping a tile's during the page switch); the rest paused until the call page is back; audio flows, and the app shell's `CallAudio` plays every participant's, these three included (#3563) |

A tile scrolled into view plays within a second: one debounce, one round trip, and the
worker requests a key frame the moment a consumer resumes (`SimpleConsumer::UserOnResumed`
in mediasoup-sys 0.10.0). FR-124's black-picture detector needs three black samples, about
3 s, so a resumed tile paints long before it could be judged. Its sampler keeps running on a
paused tile too — safely: `sampleLuma` answers `null` until the element has a frame
(`ui/src/utils/blackPicture.ts:82`), and once a tile has painted, pausing its consumer
leaves the last frame on screen, which is not black unless the camera was. A tile in
picture-in-picture reports itself visible even when its strip has scrolled it out, so the
floating window keeps playing.

**Opus DTX.** When `meeting.audio_dtx` is true the microphone producer is created with
`codecOptions: { opusDtx: true }` (`ui/src/stores/conference.ts:371`); Chrome then sends
about one packet every 400 ms while the microphone hears silence, and the SFU forwards
exactly what it gets. FR-127's P0 arithmetic is why: fifty people unmuted and quiet cost
more packets than one worker carries without it.

**Switches** — `[meetings]` in `crates/config/src/settings.rs`, env `ROOMLER__MEETINGS__*`:

| Setting | Default | Off means |
|---|---|---|
| `visible_tiles` (`:387`) | on | the server ignores `caps` and every `media:view`, every consumer is resumed at creation, and the client is told `meeting.view = false`, so it stops reporting — today's shape, exactly |
| `audio_dtx` (`:394`) | on | `meeting.audio_dtx = false`, the client produces as before |
| `view_max` (`:399`) | 49 (the UI's own grid maximum) | a load guard, not a policy: a longer report is truncated in the order sent |

**Reading it.** `GET /api/cluster/status` gains `local.media_video_paused` — the video
consumers held back by their viewers' views, never the owner's FR-30 pause
(`crates/api/src/cluster/metrics.rs:101`, from `MediaGauges::video_paused_total`,
`crates/modules/conference/src/lib.rs:135`) — and each row of `media_rooms_detail` its
`video_paused`. With `RUST_LOG=roomler_ai_mod_conference=debug` every applied report logs
`view applied` with `resumed` and `paused` counts. What this lever buys in packets, and the
two that follow it (simulcast, a room piped across workers), are in the FR's §3.0.

## The `rc:*` plane (agents, tunnel clients, controllers)

Defined in `crates/remote_control/src/signaling.rs` (`ClientMsg` / `ServerMsg`,
~60 wire tags). Serialization is **wire-locked by tests**: tags are pinned,
ObjectIds serialize as raw hex, `Permissions` as pipe-separated names. Renaming a
tag is a deliberate wire break.

| Family | Tags | Purpose |
|---|---|---|
| Agent lifecycle | `rc:agent.hello` · `rc:agent.heartbeat` · `rc:agent.sleeping` · `rc:agent.update` · `rc:agent.join_org` · `rc:goodbye` | Hello carries caps (codecs, transports, rpc), displays, advertised routes; heartbeat every 30 s, with the device's power posture (`power`, FR-55 P4); `rc:agent.sleeping {power}` is the device's goodbye just before the OS sleeps it, which the server records and answers with the ordinary teardown, so the device reads **asleep** instead of **offline** ([power.md](power.md) §3); `rc:agent.update {pin?, deadline_secs?, push_id?}` is an operator's push: since FR-156 P2a the server always names how long the device may wait for its live work (900 s unless the operator picks another, at most 7 h, 0 with `rc.update_wait` off) and an id per push, which the device's caps word `update_wait` names when it reports on the push ([installation.md](installation.md#an-operators-push-and-its-deadline-fr-156-p2a)); `goodbye` carries a close reason (deleted / replaced / policy) |
| Remote-desktop session | `rc:session.request` · `rc:session.created` · `rc:request` · `rc:ready` · `rc:terminate` · `rc:session.stats` · `rc:error` | Session state machine between controller, server, agent |
| Session resume ([FR-138](fr/FR-138-the-session-outlives-its-control-socket.md), wire only) | `rc:agent.resume_window {secs}` · `rc:session.resumed {session_id}` · `rc:session.detached {session_id, resume_by}` · `rc:session.rejoin {session_id}`, and the fields `kept_sessions` on `rc:agent.hello`, `replaces` on `rc:session.request`, `resume_secs` on `rc:session.created`, with the `rc-resume` verb in `AgentCaps.rpc` | A live session outlives its device's control socket: the device keeps its peer and claims it back in its next hello, the viewer holds and rejoins, and the server decides each claim. **Inert at window 0**, as P1a shipped it: every field is absent unless set, nothing sends the four messages, nothing reads `kept_sessions` or `replaces`, and a rejoin is dropped unanswered, as a server before it drops it. The window (`ROOMLER__RC__SESSION_RESUME_SECS`, default 0) and the platform admin's resume scope (`/api/admin/rc-resume-scope`) gate it. `resume_by` is unix ms on the server's clock. `rc:agent.resume_window` is never sent to an agent without the verb |
| Tunnel session resume ([FR-158](fr/FR-158-tunnel-session-outlives-control-sockets.md) P2) | `rc:agent.tunnel_resume_window {secs}` · `rc:tunnel.resumed {session_id}`, and the field `kept_tunnels: [{session_id, role: client \| exit}]` on `rc:agent.hello`, with the `tunnel-resume` verb in `AgentCaps.rpc` | A live quic-v1 tunnel session outlives either device's control socket for the window: the server detaches the half whose socket dropped, sends nothing, and ends what nobody claims by `resume_by`. The window (`ROOMLER__RC__TUNNEL_RESUME_SECS`, default 0) and FR-138's resume scope gate it; it is told after the hello, right after `rc:agent.resume_window`, and never to an agent without the verb. `kept_tunnels` is absent unless set, and a role this server does not know decodes as `unknown`, which no record names. Each claim is answered once, before the hello's read loop starts: `rc:tunnel.resumed {session_id}` when every check passes (P2b), and otherwise `rc:tunnel.terminate {server_terminated}`, `close_connection` true for a claim as `exit` and false for one as `client`. At window 0 every claim is refused with nothing read. See [tunnels.md](tunnels.md#the-claim-p2b) |
| Control-socket hand-over ([FR-22](fr/FR-22-time-to-first-frame.md) Part 5, wire only) | `rc:agent.handover {level}`, with the `ws-handover` verb in `AgentCaps.rpc` | How far the server accepts a device's replacement control socket at a network change: `shadow` or `act`, told after the hello to a device that says the verb. Silence is `off`, from this server and from one that has never heard of the hand-over alike. The level is `ROOMLER__RC__CONTROL_WS_HANDOVER` (default `shadow`), and the device does the lower of it and its own key. Never sent to an agent without the verb. See [how an agent socket ended](#how-an-agent-socket-ended-3517) |
| SDP / ICE | `rc:sdp.offer` · `rc:sdp.answer` · `rc:ice` | WebRTC negotiation relayed through the server |
| Consent | `rc:consent` | Owner consent decision (pairs with the HTTP capability URLs) |
| Keepalive | `rc:ping` / `rc:pong` | Application-level liveness |
| Tunnel session | `rc:tunnel.hello` · `.open` · `.opened` · `.terminate` · `.revoked` | Client ⇄ agent tunnel establishment (`open_nonce` correlates concurrent opens) |
| Tunnel TCP flows | `rc:tunnel.tcp.request` → `.forward` → `.accept`/`.reject` · `.half_close` · `.closed` | Per-flow lifecycle |
| Tunnel UDP flows | `rc:tunnel.udp.request` → `.forward` → `.accept`/`.reject` · `.closed` | SOCKS5 UDP ASSOCIATE flows |
| Tunnel carriers | `rc:tunnel.sdp.offer`/`.answer` · `.ice` · `.quic.setup`/`.ready`/`.candidate` | WebRTC-DC and QUIC data-plane negotiation |
| Overlay | `rc:overlay.join` · `.endpoints` · `.srflx` · `.leave` · `.relay_request` → `.netmap` · `.netmap_delta` · `.relay_grant` · `.force_derp` · `.warm_relay_request`/`.warm_relay_grant` | Mesh membership, endpoint discovery, relay coordination |
| Relay / DERP | `rc:relay.regions` · `.probe_report` · `.derp_ticket_request`/`.derp_ticket` | Multi-region PoP selection + ticket auth for standalone DERP relays |
| Fleet RPC | `rc:rpc.exec` · `.cancel` · `.result` · `.request` · `.response` | Remote command execution over the control WS (see [fleet-rpc.md](fleet-rpc.md)) — capability-gated via `AgentCaps.rpc` |
| Overlay key rotation | `rc:agent.key_rotate` → `rc:agent.key_rotated` | An **order** to re-mint the device's overlay key, never a delivery: the order carries no key material (test-locked), the report carries public keys only and is sent on every outcome, refusals included, then re-sent on the next session. One order waits with no report: on an `[[orgs]]` entry of root's daemon on a Mac whose overlay is off, while the host holds live work (FR-155 P3-3; see [overlay-key-rotation.md](overlay-key-rotation.md)) — capability-gated via `AgentCaps.rpc` (`key-rotate`), never sent blind |
| Retired with FR-90 (FR-137) | `rc:hive.*` · `rc:vault.*` · `rc:knowhow.*`, and the user socket's `hive:*` | **Reserved, never reused.** A 0.4.199 agent, or a tab opened before FR-90 was parked, still sends and expects frames under them, so a new tag named into one would feed a build that means something else by it. The same holds for FR-90's 21 `RpcCap` spellings, which such an agent keeps advertising and which match by equality, and for the module ids `hive`, `vault`, `knowhow`. The lists are `RETIRED_RPC_VERBS` (`crates/remote_control/src/models.rs:1402`), `RETIRED_RC_TAG_FAMILIES` (`:1431`), `RETIRED_USER_WS_NAMESPACES` (`:1436`) and `RETIRED_MODULE_IDS` (`:1440`), locked by `retired_rpc_verbs_are_never_reused` (`:9315`), `retired_wire_families_and_module_ids_are_never_reused` (`:9384`) and a frozen 0.4.199 hello (`a_0_4_199_hello_with_the_retired_words_still_parses`, `crates/remote_control/src/signaling.rs:5499`). The checklist: [retired-names.md](retired-names.md#reserved-after-fr-90-was-parked-fr-137) |

### Remote-desktop session setup

```mermaid
sequenceDiagram
    participant C as Controller (browser /ws user)
    participant S as Server (Hub)
    participant A as Agent (/ws role=agent)

    C->>S: rc:session.request {agent_id}
    S->>A: rc:request {session, controller, permissions}
    A->>A: consent (auto-grant or LocalAPI/tray prompt, 30 s timeout)
    A->>S: rc:ready
    S->>C: rc:session.created
    C->>S: rc:sdp.offer
    S->>A: rc:sdp.offer
    A->>S: rc:sdp.answer
    S->>C: rc:sdp.answer
    C-->>S: rc:ice (trickle, both directions)
    S-->>A: rc:ice
    Note over C,A: DTLS/SRTP established — video, input,<br/>clipboard, files, apps ride P2P from here
    C->>S: rc:terminate (or agent/server side)
```

Once the P2P link is up, everything else is **DataChannel traffic that never
touches the server**: input events, clipboard chunks, file transfers, the apps
menu, cursor shapes, decoder statistics (`rc:decodestat` feedback that drives the
agent's rate control), decode-error reports (`rc:decode-error`, one per error, counted
into the session's stats: FR-132, [remote-control.md §11.10](remote-control.md#1110-the-viewers-decode-errors-fr-132-p1)),
and — on the DC render paths — the video bitstream itself.

### Tunnel flow open

```mermaid
sequenceDiagram
    participant T as roomler CLI
    participant S as Server (policy)
    participant A as Agent (exit)

    T->>S: rc:tunnel.hello {supported_transports}
    T->>S: rc:tunnel.open {agent_id, transport}
    Note over T,A: Drawn for quic-v1 / quic-derp-v1. On webrtc-dc-v1, rc:tunnel.sdp.offer / .answer and rc:tunnel.ice<br/>take the place of the quic.* frames, the tcp.* frames are the same,<br/>and each flow rides the pool DataChannel its tcp.accept names (dc_index)
    S->>A: rc:tunnel.quic.setup {quic_auth_token}
    S->>T: rc:tunnel.opened {session_id, transport, quic_auth_token}
    A->>S: rc:tunnel.quic.ready {cert_fingerprint, addrs}
    S->>T: rc:tunnel.quic.ready
    T->>S: rc:tunnel.quic.candidate {relay addr} (QUIC-over-TURN only)
    S->>A: rc:tunnel.quic.candidate
    T-->>A: QUIC (direct → TURN-relayed → TURNS/TCP :443, or DERP)
    T->>S: rc:tunnel.tcp.request {flow_id, dst}
    S->>S: ACL policy evaluate (default-deny)
    S->>A: rc:tunnel.tcp.forward
    A->>A: agent-local ACL + dial dst
    A->>S: rc:tunnel.tcp.accept
    S->>T: rc:tunnel.tcp.accept
    T-->>A: QUIC stream for the flow ({flow_id} preamble)
```

### Overlay join

```mermaid
sequenceDiagram
    participant N as Node (roomlerd / CLI)
    participant S as Server (IPAM + netmap)
    participant P as Peers

    N->>S: rc:overlay.join {wg_pubkey, advertised_routes}
    S->>S: lease overlay IP (pool-first, then cursor)
    S->>N: rc:overlay.netmap {self, peers, cidr, magic_dns}
    S->>P: rc:overlay.netmap_delta {adds}
    N->>S: rc:overlay.endpoints {lan, public} + rc:overlay.srflx
    S->>P: rc:overlay.netmap_delta (endpoint refresh)
    Note over N,P: carriers negotiate per peer:<br/>LAN → public → srflx punch → relay → DERP
    N->>S: rc:overlay.relay_request (only if needed)
    S->>N: rc:overlay.relay_grant {worker, creds}
```

## DERP

`GET /derp?role=agent&tid=<tenant>` with `Authorization: Bearer <agent-jwt>` (or,
from a daemon older than 0.4.210, `?token=<agent-jwt>`; [above](#where-a-native-clients-credential-travels-3656))
upgrades to a minimal frame relay for overlay pairs where **both** sides are
UDP-blocked:

- Frames are `[dst_pubkey(32) || payload]` client→server, rewritten to
  `[src_pubkey(32) || payload]` on delivery.
- Hard tenant/network isolation; the payload is WireGuard ciphertext the relay
  cannot read.
- Standalone regional PoPs (`crates/derp-relay`) run the same protocol DB-free,
  authenticated by Ed25519 tickets minted over `rc:relay.derp_ticket_request`. A
  ticket travels like the JWT: `Authorization: Bearer <ticket>`, or `?ticket=` from
  an older daemon, with the same precedence and the same challenge
  ([scripts/relay-pop/README.md](../scripts/relay-pop/README.md#the-admission-ticket-and-the-access-log-3656)).
  - **Each control connection asks for its ticket once (#4569).** The first
    `rc:relay.regions` list on a connection that names a regional relay asks for
    an admission ticket, whatever ticket the org loop's slot already holds, and no
    later list on that connection asks again (`DerpTicketConn::on_regions`,
    `agents/roomlerd/src/relay_probe.rs:176`, from the arm at
    `agents/roomlerd/src/signaling.rs:6469`). The arm that takes the reply fills the
    slot, which the regional dialer reads at each connect attempt
    (`agents/roomlerd/src/derp.rs:367`), and schedules the ticket's renewal on the same
    connection, at about 90 % of its remaining validity
    (`agents/roomlerd/src/signaling.rs:6511`, `relay_probe.rs:193`).
    The renewal ends with its connection, so a later connection's ask never waits on
    it. So while a daemon is connected it holds a regional relay ticket that has not
    ended, after any number of reconnects, and the tickets minted stay about one per
    connection, plus the renewals.

**A token rotation (FR-155 P1d).** While the agent token rotation is on, the central
relay admits a registration only at the device's current token generation, and a
rotation ends the device's registrations below its new generation on every pod
([overlay-communication.md § 6](overlay-communication.md#server-side)). A refused
registration wrote nothing, and its line says why:

| Line | Fields | What refused it |
|---|---|---|
| `derp: REFUSED at registration` | `reason`, `generation`, `row_gen`, `at=registration` | the row, read on the primary after the registration frame: removed, quarantined, or of another generation (the upgrade's `reason`) |
| `derp: REFUSED — agent row unavailable` | `e`, `at=registration` | the row could not be read within 10 s; DERP fails closed, as at its upgrade |
| `derp: registration REFUSED — below the generation this pod admits for the device; closing` | `generation`, `floor`, `at=registration` | the floor of a rotation this pod applied, or the registration of a higher generation in place for the key, which stays |

A registration that a rotation ended closes with
`derp: closing: a token rotation ended this connection (by=rotated)`, then the usual
`derp: node disconnected`.

**A socket that goes silent (#4600).** The central relay pings each `/derp` socket
every 30 s and ends one that has delivered no frame for 90 s, three of its periods,
as a lost link: its registration goes as after a read that failed, and a newer
registration of the same key stays, on its pod or another. The registration frame is
awaited under the same deadline, armed at the upgrade
([overlay-communication.md § 6](overlay-communication.md#a-socket-that-goes-silent-is-ended-4600)).
Each end says why in one INFO line:

| Line | Fields | What ended the socket |
|---|---|---|
| `derp: no registration frame within the receive deadline; ending the socket as a lost link` | `agent_id`, `node`, `silent_s` | no frame within 90 s of the upgrade. Nothing was registered, so no line follows it |
| `derp: the node delivered no frame within its receive deadline; ending its socket as a lost link` | `agent_id`, `network_id`, `node`, `pk`, `silent_s` | a registered node sent nothing for 90 s. The usual `derp: node disconnected` follows |

The regional relays (`crates/derp-relay`) do the same with the same numbers, their
first Ping one period in, and say why in their own two lines
([overlay-communication.md § 6](overlay-communication.md#a-socket-that-goes-silent-is-ended-4600)):

| Line | Fields | What ended the socket |
|---|---|---|
| `derp-relay: no registration frame within the receive deadline; ending the socket as a lost link` | `network`, `silent_s` | no frame within 90 s of the upgrade. Nothing was registered, so no line follows it |
| `derp-relay: the node delivered no frame within its receive deadline; ending its socket as a lost link` | `network`, `silent_s` | a registered node sent nothing for 90 s. The usual `derp-relay: node disconnected` follows |

## Connection hygiene

- Agents keep one outbound WSS control link: WS ping every 25 s,
  `rc:agent.heartbeat` every 30 s, exponential reconnect capped at 60 s.
  - The ladder restarts at 1 s when a connection that sent its hello lived ≥ 30 s
    and then dropped (#2221). Before that, a successful reconnect kept the
    ladder where the outage left it, so the next ordinary drop waited out the
    PREVIOUS outage's step (8 s in the field after a pod roll; up to 60 s).
  - A server that accepts and drops at once still climbs the ladder. That 30 s
    bar is what keeps a flapping server from drawing a fleet-wide reconnect
    every second.
- A `401` on upgrade (after [the one query-form redial](#how-the-daemon-and-the-cli-dial-3656)
  where that applies) is not fatal. It closes the sessions the agent kept, and
  FR-103 looks for a newer token in the config file, else renews this one, and
  retries once (`agents/roomlerd/src/signaling.rs:1751`). Otherwise the agent
  waits 30 s, 60 s, 5 min, then an hour between tries
  (`agents/roomlerd/src/signaling.rs:2114`), and the third refusal in a row raises
  the re-enrollment prompt on the primary org.
- Agents also enforce **receive-liveness**: no inbound frame for 80 s ⇒ reconnect —
  this heals half-open sockets that TLS-inspecting middleboxes keep artificially
  alive.
- Tunnel clients (`roomler`) keep one WSS control socket per session, with a WS ping
  every 30 s and a 90 s receive deadline of their own. The server pings that socket
  every 30 s as well and ends one that has delivered no frame for 90 s, as a lost
  link (#4571, [tunnels.md](tunnels.md#a-socket-that-goes-silent-is-ended-4571)).
  Each write the server makes to it has a send deadline of 30 s plus its size at
  32 KiB/s (#4680), and one that misses it ends the socket the same way; the server's
  own end of the socket completes within 10 s (#4649,
  [tunnels.md](tunnels.md#each-write-has-a-deadline-and-the-servers-end-is-bounded-4649)).
  A frame from outside the connection (what the session's exit relays, an overlay
  push) is put on its queue at once, and a full queue (4,096 frames, or 16 MiB) ends
  the socket as a lost link (#4662, `crates/modules/network/src/tunnel/queue.rs:279`,
  [tunnels.md](tunnels.md#every-push-returns-at-once-and-a-full-queue-ends-the-socket-4662)).
- Each overlay node keeps one `/derp` socket to a relay. The central relay pings it
  every 30 s and ends one that has delivered no frame for 90 s as a lost link, a socket
  that never sends its registration frame too (#4600, `DERP_KEEPALIVE`,
  `DERP_SILENT_PERIODS`, `crates/modules/network/src/derp.rs:100`, `:109`;
  [overlay-communication.md § 6](overlay-communication.md#a-socket-that-goes-silent-is-ended-4600)).
  Every daemon that dials it answers each Ping, and since agent-v0.3.0-rc.293 it also
  pings every 25 s and dials again after 80 s with no inbound frame
  (`agents/roomlerd/src/derp.rs:56`, `:61`). A regional relay does the same, with the
  same numbers and its first Ping one period in (`DERP_KEEPALIVE`,
  `DERP_SILENT_PERIODS`, `crates/derp-relay/src/main.rs:1283`, `:1290`;
  [scripts/relay-pop/README.md](../scripts/relay-pop/README.md#a-socket-that-goes-silent-4600)):
  every daemon that dials one, since agent-v0.3.0-rc.302, pings every 25 s on its own.
- Each agent's control socket (`/ws?role=agent`) has its own writer on the server, with
  a bounded queue in front of it (#4675, core's writer with no Ping period,
  `crates/modules/fleet/src/socket.rs:292-295`, started once the Hub admits the
  connection). The pump puts each of the Hub's messages to the device on the queue and
  returns, and the writer sends it (`pump_server_messages`, `:1818`). The pump starts only
  once the registration's read of the row admits the connection (`:494`,
  [below](#how-an-agent-socket-ended-3517)). The queue holds 64 messages, as many as the Hub's
  channel to a device (`SERVER_TX_CAPACITY`, `crates/modules/fleet/src/hub.rs:47`), and
  16 MiB. A full queue drops the message, as a full channel to a device does, and the
  socket stays; one WARN a second at most counts the drops (`agent WS queue full:
  messages dropped`, with `dropped`). The one sender that waits instead is a hello's
  answers to its tunnel claims (FR-158 P2b): each waits for room in this queue, up to
  the hello's answer deadline, and goes in directly, not through the Hub's channel
  (`SocketQueue`, `crates/core/src/agent_socket.rs:94`; `WsSender::send_when_room`,
  `crates/core/src/ws/writer.rs:327`; [tunnels.md](tunnels.md#the-claim-p2b)). Each
  write has a send deadline of 30 s plus its
  size at 32 KiB/s (`AGENT_SOCKET_SEND_DEADLINE`, `AGENT_SOCKET_SEND_FLOOR`,
  `socket.rs:1788`, `:1799`), so the netmap a large organisation sends at each join,
  several MB, gets the time a slow link needs. A write that misses it ends the socket as
  a lost link (`cause=send_deadline`, [below](#how-an-agent-socket-ended-3517)), and the
  device dials again. At the teardown the writer writes what is queued, within 1 s,
  then ends; a device that does not read is cut at the bound (`socket.rs:1297-1315`).
  The server sends no Ping on this socket: the device's own pings and heartbeats feed
  its receive deadline, and a socket silent past `rc.ws_rx_deadline_secs` is reaped.
- Each pod ends the control socket of a device whose row reads removed or quarantined
  within one period of `rc.presence_sweep_secs` (30 s by default, never under 5 s) and
  5 s more, whatever the token rotation says (#4704). Once a period the pod reads the
  rows of the device sockets it holds, on the primary in one query
  (`AgentDao::row_liveness_on_the_primary`, `crates/services/src/dao/agent.rs:1689`),
  and each entry takes its verdict (`verdict`,
  `crates/modules/fleet/src/generation_check.rs:232`). A removed row's connection is told
  the removal's `rc:goodbye AgentDeleted` and ends `by=removed` 5 s on, through the step
  the removal's kick runs (`Hub::end_for_its_row`,
  `crates/modules/fleet/src/hub/row_check.rs:81`). A quarantined row's is told the
  upgrade's goodbye and ends `by=quarantined`, and its teardown closes the socket with
  the upgrade's close frame 4003 `agent_deleted` (`close_queue`,
  `crates/modules/fleet/src/socket.rs:2251`). A row the read does not return ends its
  connection at the second read in a row that misses it, as a removed row's. A read that
  fails ends nothing, a row of another tenant is left as it is with a warning, and an end
  takes the entry only while it holds the connection the round read. The presence
  writes match only a row a registration admits, live and not quarantined
  (`AgentDao::admitted`, `crates/services/src/dao/agent.rs:1737`): the hello's, the
  teardown's `Offline`, `mark_status`, a pod's shutdown and the heartbeat's `Online`. So
  none of them changes the `status` of a removed or a quarantined row; the heartbeat
  writes its other fields on such a row as on any other. `rc.row_liveness_check`
  (`ROOMLER__RC__ROW_LIVENESS_CHECK`, default on) is the switch; off, the round is
  FR-155 P1c's alone
  ([`device-credentials.md`](device-credentials.md#each-pods-round-ends-the-socket-of-a-removed-or-quarantined-row-4704)).
- `rc:goodbye` close reasons distinguish *replaced by newer connection* (benign
  restart) from *deleted / policy-rejected* (stop retrying).
- At a MAJOR network change an agent pings its control link at once and judges it
  in two windows of 10 s, instead of trusting it for another keepalive. Beside
  that it dials a replacement socket, and where both sides say `act` and the old
  socket stays silent, the next connection starts on the replacement
  ([below](#the-control-socket-at-a-network-change-fr-22-part-5)).
- Browser tabs keep one WSS socket each (`/ws` with no `role`). Each has its own
  writer, with a bounded queue: a delivery puts its message on the queue and returns,
  and the writer sends it (#4657, `crates/core/src/ws/writer.rs:460`). A full queue
  (4,096 messages, or 16 MiB of queued messages: `crates/core/src/ws/writer.rs:89`, `:98`),
  or a write past the 30 s send deadline (`crates/core/src/ws/writer.rs:65`), ends
  that socket as a lost link. The server pings the socket every 30 s and ends one
  that has delivered no frame for 90 s, as a lost link (#4600,
  `crates/core/src/ws/writer.rs:41`, `:50`). The page is connected at the server's
  `connected` frame (`ui/src/stores/ws.ts:267`), sends its own `ping` every 30 s from
  then (`:277`), and dials again 3 s after a close (`:255`). A page that reads the line
  `socket:seat_ended`, or a close with code 4030, arms no redial (FR-162 P2, `:311`
  `park`): it dials once when it comes into view again, or when its person presses
  Reconnect on its notice (`:339` `resume`). Every dial names its page (`:142`). Every
  end of the socket runs its cleanup once (`crates/api/src/ws/handler.rs:456`).
- One rule holds on an agent's control socket and on a browser tab's socket: the
  WebSocket library answers a Ping with one Pong, with the Ping's payload, and neither
  read loop sends a Pong (#4675, `crates/modules/fleet/src/socket.rs:1192`; #4692,
  `crates/api/src/ws/handler.rs:497`).
- Every socket holds a place in its pod's table of sockets, under its identity, from
  its upgrade to the end of its task. The table is counted and recorded, and it
  refuses no socket. At `act` it ends one kind: a device's oldest socket that has said
  no hello, when the device holds more of them than its number
  ([below](#the-sockets-an-identity-holds-on-a-pod-fr-162)).

### The control socket at a network change (FR-22 Part 5)

When the network monitor reports a MAJOR change (the default route moved or addresses
vanished, as when a VPN comes up or goes away), the loop does not wait for its keepalive to
learn whether the control socket survived it. It pings at once and reads the answer at two
ticks of 10 s (`WS_NETCHANGE_PROBE_DEADLINE`, `agents/roomlerd/src/signaling.rs:530`;
the arm, `:3182`). A frame since the ping keeps the socket. A first silent tick
pings again, and a second ends the connection as `netchange_probe`, about 20 s after the
change. The two windows are deliberate: behind a throttling VPN a healthy socket answers in
6 to 15 s, and the first cut, one window of 5 s, cycled working sockets all over such a
host.

Part 5 shortens the dead case without shortening those windows. At the same moment the
device dials a **replacement** socket beside the old one, up to the upgrade's answer and
with no hello, and the two race: the old socket's first frame, against a wait of at least
2 s and at least twice the replacement's dial. The dial took about three round trips of
the path as it is now and a pong takes one, so twice the dial gives the old socket about
six, at whatever speed the path has. The dial's time also holds the server's check of the
token before it answers the upgrade, one database read, so a loaded server moves the look
later and never earlier.

**P5a runs that race and acts on none of it.** The replacement is closed unused as soon as
its upgrade answers, with the reason `handover-probe-unused`
([what the server makes of it](#how-an-agent-socket-ended-3517)), the old socket is judged
exactly as before, and one log line says what the race saw and what the rule would have
done. The hand-over itself is P5b. It is built, and acts only where a device's own key
says `act`. A fleet's records are to be read against the bar in
[the spec](fr/FR-22-time-to-first-frame.md) before any device's key says so.

```mermaid
sequenceDiagram
    participant M as network monitor
    participant L as control loop
    participant R as race, a task of its own
    participant S as server
    M->>L: MAJOR change
    L->>S: ping on the old socket
    L->>R: probe, where the device's key and the server's word both say shadow
    R->>S: the replacement, an upgrade and no hello
    S-->>R: 101, after T
    R->>S: close, reason handover-probe-unused
    alt the old socket answers
        S-->>L: pong
        L->>R: its first frame and its first pong, each with its time
    else it stays silent
        Note over L: ticks at 10 s and 20 s, today's rule
        L->>R: the connection ended, as netchange_probe
    end
    Note over R: one record, written like any log line
```

**P5b acts on it, at `act`.** Where both sides say `act`, the connection keeps its
sessions through its loss and the loop's hand-overs are not held, the dial keeps the
replacement. At the rule's moment, if the old socket has still said nothing, the race
offers it to the loop. The loop looks at its socket once more, and then either sends the
replacement away or starts its next connection on it: no close on the old socket, the old
connection ends by the exit `handover`, and the server replaces it at the replacement's
hello. The steps, the cases that hand nothing over, the hold and what a hand-over costs
are in
[remote-control.md §12.1.8](remote-control.md#1218-the-control-sockets-hand-over-after-a-network-change-fr-22-part-5).

The loop never waits on the race, but for its offer while a race may hand over. It tells
it what it sees and goes on: the probe, each first frame, the connection's end, and at
`act` its take of the offer or its no.

| Step | Code |
|---|---|
| The hello says `ws-handover`, unless the device's key says `off` | `Handover::began` (`agents/roomlerd/src/handover.rs:907`), read once per connection (`agents/roomlerd/src/signaling.rs:2476`) |
| The server's word arrives, silence is `off`, and a word the hello did not ask for is not stored | the `rc:agent.handover` arm (`agents/roomlerd/src/signaling.rs:6452`), `Handover::server_said` (`agents/roomlerd/src/handover.rs:917`) |
| The probe starts a race where both say `shadow` or more | the MAJOR arm (`agents/roomlerd/src/signaling.rs:3227`), `Handover::probe` (`agents/roomlerd/src/handover.rs:1078`) |
| The old socket's first frame, and its first pong that answers the probe's own ping | `Handover::frame` (`agents/roomlerd/src/handover.rs:952`), at the loop's four receive arms |
| The connection's end, stamped when its exit is named | `SessionTable::end_connection` (`agents/roomlerd/src/session_table.rs:1651`), taken by `run` (`agents/roomlerd/src/signaling.rs:1703`) |
| The replacement's dial and its goodbye | `dial_replacement` (`agents/roomlerd/src/handover.rs:595`), `close_unused` (`:627`) |
| The race on the clock, and the verdict | `race` (`agents/roomlerd/src/handover.rs:440`), `Facts::record` (`:270`) |
| At `act`: the offer, the loop's last look at its socket, and its take or its no | the offer arm (`agents/roomlerd/src/signaling.rs:3244`), `Handover::took` (`agents/roomlerd/src/handover.rs:1032`), `Handover::declined` (`:1059`) |
| After a take: the old socket read for what it says, and acted on by nothing | `look_after` (`agents/roomlerd/src/handover.rs:697`) |
| A wrong hand-over counted, and the hold | `Handover::finished` (`agents/roomlerd/src/handover.rs:1244`), `State::wrong_at` (`:815`) |

The replacement goes through the loop's own dial path
([how the daemon dials](#how-the-daemon-and-the-cli-dial-3656)), with the token as it is
at that moment. It marks no token refused or accepted: a refusal there is a fact for the
record, and only the loop's own dial decides what the other loops do with the token.

It also carries the token only the way this endpoint's dials carry it at that moment
(`dial_as_noted`, `agents/roomlerd/src/ws_connect.rs:257`). Where a path
drops the `Authorization` header, the loop's own dial tries once more with the token in the
URL and notes the endpoint for 6 h. A replacement nothing depends on does neither: it is
refused, and no token went into a URL for a socket that was thrown away. A failed
replacement does ask the address cache to look again, as every failed dial does, and the
remembered address stays until a lookup finds another.

**The rule.** `T` is how long the replacement's dial took. The rule looks once, at the
later of 2 s and twice `T` after the probe (`Rule::decides_at`,
`agents/roomlerd/src/handover.rs:161`; the numbers, `Rule::FIRST`, `:146`).

| The record says | When |
|---|---|
| `handover=true` | the replacement was ready, the look fell inside the first 10 s, the old socket had sent no frame up to the look, and its connection had not ended |
| `wrong=true` | a hand-over the old socket answered within 15 s of the look: it was alive after all. After a hand-over that was done, the server's goodbye to the replaced connection is no answer (`bye_ms`, below) |
| `handover=false` | the old socket spoke first, or the dial failed or ran out its 10 s, or twice the dial is past 10 s. There today's two windows decide, as now |

**The record.** One INFO line per race, target `roomlerd::handover`, with the message
`control socket hand-over, shadow: what the race at this network change saw (FR-22 P5a)`
(`RECORD_MSG`, `agents/roomlerd/src/handover.rs:70`). A race that handed over writes the
same message, with `acted=true`, so one query reads a fleet of mixed versions. It reaches
`agent_logs` like any other line, under `lines.msg` and `lines.fields`, and is kept there
for 7 days. A device whose log upload is off keeps its records in its own log file only.
Every time is a number of milliseconds since the probe, `keeps`, `handover`, `wrong` and
`acted` are booleans, and a field that does not apply is left off the line.

| Field | What it says |
|---|---|
| `org` | the loop: `primary`, or the org's label |
| `does` | what both sides allowed: `shadow` or `act` |
| `keeps` | whether this connection keeps its sessions through its loss: its server's resume window is open at the probe (FR-138, `SessionTable::window_open`, `agents/roomlerd/src/session_table.rs:1391`). P5b hands over only where it does |
| `dial` · `dial_ms` | `ready`, `failed` or `timeout`, and `T` |
| `err` · `http` · `io` | a failed dial's kind (`http`, `io`, `tls`, `protocol`, `url`, `other`), the status of an answer that was no upgrade, the kind of an I/O error |
| `old` | what the old socket did first: `answered`, `ended` or `silent` |
| `answer_ms` · `pong_ms` | its first frame since the probe, of any kind, which is what today's rule reads as life, and its first pong that answers the probe's own ping or a later one |
| `exit` · `end_ms` | the exit that ended the old connection (`netchange_probe` when today's rule did, `handover` when the replacement took over), and when |
| `handover` · `at_ms` · `wrong` | the verdict, and when the rule looked |
| `acted` | the replacement took over (P5b). Then `old`, `answer_ms` and `pong_ms` are what the old socket said after it, and `exit` is `handover` (`Record`, `agents/roomlerd/src/handover.rs:355`) |
| `why` | only at `act`, where the rule decided for a hand-over and none was done: `held` (the loop's hand-overs are held), `no_window` (the connection keeps no session through its loss), `answered` (the old socket spoke between the rule's look and the loop's), `token` (the device's token changed after the dial), `ended` (the connection ended first) or `untaken` (the loop never came for the replacement) (`agents/roomlerd/src/handover.rs:362`) |
| `bye_ms` | after a hand-over that was done: when the server's goodbye to the replaced connection reached the old socket. It is told apart from an answer and not counted as one: the path still delivers to this device, which says nothing about the way up (`agents/roomlerd/src/handover.rs:367`) |

⚠️ **A record never holds a dial's error text or its URL.** A dial refused in the query
form carries the device's credential in its URL, so the line says one word for the error
and no more.

⚠️ **What a record cannot see.**

- In shadow the old socket still ends by today's rule, about 20 s after the change. An
  answer after a hand-over can be seen only until then: the whole 15 s for a look at up to
  5 s, and less for a later one. `end_ms` says where the watch stopped. After a hand-over
  that was done, the old socket is read until 15 s past the look unless it ends first,
  and a pong ends that read early.
- A first frame can have been on its way before the network moved. `pong_ms` is there
  for that reason: a frame with no pong after it within 5 s reads `answer_ms` alone.
  So can the pong of a keepalive sent before the change. The loop stamps every ping and a
  pong echoes its stamp, so the race's pong is the one that echoes the probe's own stamp
  or a later one, and an earlier one counts as a frame.
- One race at a time for a loop, and none within 60 s of the last one's start. A probe
  already in flight covers a second change, as it does for today's rule.
- A daemon that stops in the seconds a race takes closes the replacement without its
  reason, and the server writes its usual warning for a socket that ended before its hello.
- A replacement whose path went away before its close frame was read tells the server
  nothing. The server ends a control socket that has said no hello for 120 s, and writes
  that warning with `cause=no_hello`
  ([before the hello](#how-an-agent-socket-ended-3517)).
- A path that drops the `Authorization` header refuses the replacement, which reads
  `dial=failed err=http http=401`, where the loop's own dial would have got through with
  the token in the URL. Such a path counts as one with no replacement ready.

**The two switches.** A race runs only where both say `shadow` or more, and hands over
only where both say `act` ([what a device is told](#how-an-agent-socket-ended-3517)).

| Whose | Switch | Values | Takes effect |
|---|---|---|---|
| the device's | `control_ws_handover` in its config (`roomler config set control_ws_handover off`; `crates/agent-core/src/config_surface.rs:750`). The device's own: the server can never write it (`agents/roomlerd/src/remote_config.rs:220`) | `shadow` (unset, the default) · `act` · `off` | `off`, and `act` after `shadow`: at the next network change, with no restart (`RemoteConfigServices::control_ws_handover`, `agents/roomlerd/src/remote_config.rs:411`). Anything after `off`: at the device's next connection, when its hello says the verb |
| the server's | `rc.control_ws_handover` (`ROOMLER__RC__CONTROL_WS_HANDOVER`) | `shadow` (the default) · `off` · `act` | at each device's next connection, after a server restart |

A device told `act` by its server does `act` only where its own key says `act` too, and
unset, the key reads `shadow`. A build before P5b goes no higher than `shadow`, whatever
it is told. Since P5b the most a device's key does is `act` (`DEVICE_CEILING`,
`agents/roomlerd/src/handover.rs:80`). A GUI worker's loop on the stand-in control plane
says no verb and runs no race. The hello's word is the connection's for its whole life. A
level the server names to a connection whose hello did not say the verb is not stored, so
a key set to `shadow` or `act` on a connection that began with it at `off` races from the
next connection on.

**The hold.** Only a hand-over that was done is counted. Three wrong ones of one loop
inside 600 s hold that loop's hand-overs for 3600 s, and the hold starts with one WARN
line, target `roomlerd::handover`, with `org`, `limit`, `within_s` and `hold_s`
(`Handover::finished`, `agents/roomlerd/src/handover.rs:1244`; `HOLD_MSG`, `:75`):

```
control socket hand-over, held: old sockets answered after this loop's hand-overs, so it hands over no more for a while and today's rule decides (FR-22 P5b)
```

A held loop races as at `shadow`, and a record whose rule decided for a hand-over says
`why=held`. The hold is in memory only: a daemon that restarts starts with no hold and no
count.

**Reading the records.** `scripts/handover-shadow-read.cjs` reads the fleet's records out of
`agent_logs` and judges them against P5a's bar
([production-mongo-reads.md §9](production-mongo-reads.md#9-fr-22s-hand-over-records-read-against-the-bar)).
It also counts the hand-overs that were done, the `why` of those that were not, and the
holds' lines. It finds a record by the start of its message and a hold by the start of
its own, and reads a record by the names above, so one test in `handover.rs` holds the two
together (`the_reader_reads_the_record_the_daemon_writes`): the script's phrase, its field
names in a line's order, the hold's phrase, and the three times it reads a record by.

**Tests.** The rule, the race on a paused clock and the loop's handle are unit tests in
`handover.rs`, with one on a loopback socket that reads the close frame a server gets
(`an_unused_replacement_says_so_as_it_closes`) and one on a front that drops the header
(`a_replacement_never_moves_the_token_into_a_url`). Since P5b they also hold the take, the
look after it, the hold and every refusal. Through the real server, with the real daemon
in the same process (`crates/tests/src/agent_handover_tests.rs`): the daemon says the verb
and reads `shadow`, does `shadow` when its server says `act` and its own key says nothing,
and says no verb with its key at `off`. The integration tests build the daemon without the
network monitor, so a network change reaches it through
`signaling::simulate::major_netchange` (`agents/roomlerd/src/signaling.rs:625`), which a
build with the monitor never listens to. Through a relay that cuts the way up under the
control socket while the server's frames still arrive, the daemon hands over at `act`
(`a_control_socket_whose_way_up_is_gone_hands_over`) and hands nothing over at `shadow`
(`at_shadow_the_same_path_hands_nothing_over`). What real paths do, on the hosts that
matter, is still proven on the fleet.

#### The path wake (FR-22 Part 6)

A control socket's dial that ends with no HTTP answer (no route to the server, a reset, a
TLS failure, or nothing within the dial's 30 s) waits out the next step of the loop's
ladder before it dials again: 1, 2, 4, 8, 16, 32 and then 60 s. A path that comes back
early in a long step keeps the device away for the rest of it, while other sockets of the
same daemon already reach the same server: the central relay's `/derp` socket waits at
most 10 s between two dials (`DERP_BACKOFF_MAX`, `agents/roomlerd/src/derp.rs:50`), and
another org's control socket on the same server keeps a ladder of its own.

Part 6 lets them tell the loop. Every WebSocket of the daemon dials through
`ws_connect::connect`, which counts each upgrade it completes under its server's
`host:port`, the key the address cache uses, so a server's `/ws` and `/derp` share one
count. A loop that waits after a dial with no HTTP answer hears the count move, and its
next dial comes sooner: 0.5 to 1 s after the upgrade, never sooner than 10 s after the
failed attempt began, and only where that is before the ladder's own dial.

```mermaid
sequenceDiagram
    participant L as control loop
    participant R as the relay's socket, /derp
    participant C as ws_connect, the one dial path
    participant S as the server's front
    L->>S: dial /ws
    S--xL: no HTTP answer
    Note over L: the ladder's wait, 16 s here
    R->>C: dial /derp, same host and port
    C->>S: upgrade
    S-->>C: 101
    C-->>L: one more upgrade to this host and port
    Note over L: the wait now ends 0.5 to 1 s later, and no sooner than 10 s after the failed attempt began
    L->>S: dial /ws
```

| The wait after | What an upgrade to the same `host:port` does |
|---|---|
| a dial with no HTTP answer, on the ladder | brings the next dial forward, once, and writes one INFO line |
| the same, where the ladder's own dial comes sooner | nothing, and no line |
| an answer that refused the upgrade, of any status (FR-28's 502 among them; a 401 has a wait of its own) | nothing: the front answered, so the path to it works |
| a socket that upgraded and then dropped (#2221) | nothing: the dial got through, and the ladder climbs as before |
| FR-28's flat wait | nothing: it is 0.5 to 1 s already |

**What it never does.**

- It never dials by itself. The wait's own timer still ends the wait, so the ladder
  doubles as before, the sessions the last connection kept are served until then, and the
  next attempt starts as any other does.
- It never brings a dial forward twice in one wait, and never makes one later. The spread
  is drawn once per wait, so a later upgrade cannot move the dial again
  (`path_wake_after`).
- It never counts an upgrade from before the failed attempt began: the loop reads the
  count as seen when each attempt starts.
- Beside sockets that keep opening and dropping, the loop dials through the wake at most
  once every 10 s (`PATH_WAKE_SPACING`). The limit is the loop's own. The relay redials
  1 s only after a session that lived 10 s, and after a shorter one it waits its ladder's
  next step, up to 10 s (#4802, `agents/roomlerd/src/derp.rs:660`, `:631`).
- A MAJOR network change still ends the wait at once, as before.

**What it can add.** A dial that ran out its 30 s is one with no HTTP answer, whether it
never connected or a front took the request and held it, and by then the 10 s have
passed. Beside another socket of the daemon that keeps reconnecting, such a loop can dial
as often as every 31 s, where the ladder alone gives 30 s plus its step of up to 60 s. A
socket that stays up counts once, so this takes a second socket that keeps dropping.

| Step | Code |
|---|---|
| Each upgrade the dial completes counts once for its `host:port`, on every path of the dial. A refusal, an I/O failure and a timeout count nothing | `connect` (`agents/roomlerd/src/ws_connect.rs:343`), `upgraded` (`:400`) |
| A loop listens to its server's count where the switch is on | `upgrades_to` (`agents/roomlerd/src/ws_connect.rs:390`), at the top of `run` (`agents/roomlerd/src/signaling.rs:1523`) |
| The count is read as seen when an attempt starts | `agents/roomlerd/src/signaling.rs:1663` |
| A dial that ends with no HTTP answer is marked, by the last answer where #3656's one redial in the query form followed a refusal, and its log text stays today's | `got_no_http_answer` (`agents/roomlerd/src/signaling.rs:755`), `dial_failed` (`:766`), `NoHttpAnswer` (`:728`), at the dial (`:2399`) and its timeout (`:2402`) |
| The wait's arm, and the moment it moves the dial to | the arm (`agents/roomlerd/src/signaling.rs:2072`), `path_wake_after` (`:711`), `PATH_WAKE_SPACING` (`:703`) |

**The line.** One INFO line per wait it shortens, with `saved_ms`, how much sooner the
dial comes than the ladder's own:

```
signaling: a socket of this daemon reached the server, so the reconnect wait is cut short (FR-22 P6)
```

**The switch.** `ws_path_wake` in the device's config, on unless set off
(`roomler config set ws_path_wake off`, or `ROOMLERD_WS_PATH_WAKE=0`;
`crates/agent-core/src/config_surface.rs:734`). Each loop reads it once, when it starts
(`path_wake_from_config`, `agents/roomlerd/src/ws_connect.rs:366`), so a change takes
effect at the next restart. It is the device's own, as `ws_flat_redial` is: the server's
remote config has no such field.

**Tests.** In `signaling.rs`, the rule (`a_path_wake_brings_a_dial_forward_and_never_back`),
the mark (`only_a_dial_with_no_http_answer_is_marked`,
`a_marked_dial_error_reads_as_it_always_did`) and the arm's ear
(`the_path_wake_hears_an_upgrade_and_turns_off_without_its_sender`). In `ws_connect.rs`,
the count (`an_upgrade_tells_the_loops_of_its_host_and_port`,
`a_refusal_or_a_failed_dial_tells_no_loop`). Through the real control loop, against a
front that closes each `/ws` dial before it answers
(`an_upgrade_beside_an_unanswered_dial_brings_the_next_dial_forward`,
`crates/tests/src/agent_redial_tests.rs`): a `/derp` upgrade 10 s into the 16 s step
brings the next dial to under 15 s after the one before it. With the switch off, after a
502, or after a socket that upgraded and then dropped, the 16 s stand.

### How an agent socket ended (#3517)

Every end of a registered agent socket leaves one line on the pod that held it, at the
end of its teardown (`crates/modules/fleet/src/socket.rs:1375-1387`), and its `cause`
says how the socket ended:

```
INFO roomler_ai_mod_fleet::socket: remote-control agent WS disconnected agent_id=… cause=error kind=eof error="…"
```

Each exit of the read loop (`socket.rs:713`) breaks with a `SocketEnd`
(`crates/modules/fleet/src/socket_end.rs:34`), so an exit added later does not compile
until it names its cause. A registration that its read of the row refuses ends with one
too, `Refused`, and runs the same teardown with no read loop (#4685, `socket.rs:352-381`;
**At the registration**, below). `cause` is always on the line. Every other field appears only
with the cause it belongs to, so the line never carries a field that means nothing for
its end. Before #3517 the line carried the agent id alone, and a close frame or a reset
showed on no line at all.

```mermaid
flowchart LR
    RL["read loop<br/>(biased select!)"]
    RL -->|"the Hub's cancel"| C["cancelled · by"]
    RL -->|"no frame past the deadline"| L["liveness_deadline · elapsed_s"]
    RL -->|"rc:agent.sleeping"| S["sleep"]
    RL -->|"a close frame"| CL["close · code · reason<br/>or close_no_frame"]
    RL -->|"a failed read"| E["error · kind · error"]
    RL -->|"the stream ended"| SE["stream_end"]
    RL -->|"the writer's end (#4675)"| W["send_deadline<br/>or write_error"]
    RG["the registration's read of the row<br/>(#35;4685, before the read loop)"] -->|"removed, quarantined or gone"| R["refused"]
    C & L & S & CL & E & SE & W & R --> T["teardown:<br/>unregister, end the writer, Offline"]
    T --> D["remote-control agent WS disconnected<br/>cause=…"]
```

| `cause` | its fields | what ended the socket |
|---|---|---|
| `close` | `code`, `reason` (quoted) | the device sent a close frame with a status code |
| `close_no_frame` | — | a close frame with no status code: the daemon's own clean stop, on a service stop, a restart or an update (`agents/roomlerd/src/signaling.rs:2862`), and since #4774 its end on the server's `rc:goodbye`, once its peers have ended (`end_on_goodbye`, `:10103`). So a told device whose row was removed or quarantined ends its socket this way before the 5 s of `removed` or `quarantined` (below) pass; before #4774 that line read `cause=error kind=eof`. A replaced connection's line still reads `by=replaced`: the Hub cancels its loop at once, before the daemon's close can arrive. Since #4780 a key rotation's end reads this way too, after the device's report and the end of its peers (`end_on_key_rotation`, `:10121`); before #4780 that line read `cause=error kind=eof`. Every such close goes through `close_control_socket` (`:10156`): after the frame the daemon reads on, and drops what it reads, until the pod answers, which it does by ending the socket once this line is written; for 2 s at most (`CLOSE_ANSWER_WITHIN`, `:10135`), within `WS_SEND_TIMEOUT` with the send. A socket dropped with input it has not read is reset on Linux and on Windows, and the reset discards a close that still waits in the device's kernel behind bytes the far end has not acknowledged; read to the answer, the drop leaves nothing unread and ends the socket after the close. The rotation's side: [overlay-key-rotation.md](overlay-key-rotation.md#how-a-rotations-end-reads-on-the-pod-4780) |
| `error` | `kind`, `error` (quoted) | the read failed; `kind` below |
| `liveness_deadline` | `elapsed_s` | no frame for longer than `rc.ws_rx_deadline_secs` (90 s by default): a half-open socket, reaped (`socket.rs:747`). The check runs on a tick, so `elapsed_s` reads past the deadline |
| `send_deadline` | — | a write to the device did not complete within its send deadline, 30 s plus the write's size at 32 KiB/s ([above](#connection-hygiene), #4675): a lost link. The loop sees the writer's end in the arm right after the cancel's (`socket.rs:732`), and the device dials again |
| `write_error` | — | a write to the device failed: a lost link (#4675) |
| `queue_full` · `writer_ended` · `queue_closed` · `writer_panicked` | — | the writer's other ends (`WriteEnd`, `crates/core/src/ws/writer.rs:237`), none expected here: the agent socket's queue drops a message that does not fit, the server ends the writer only in the teardown, and the loop holds a handle to the queue while it runs. `writer_panicked` is a panic in the writer's task |
| `cancelled` | `by` | the Hub cancelled the loop; `by` below |
| `sleep` | — | the device said it is going to sleep (FR-55 P4). Its daemon sends a close frame next, which the loop never reads |
| `stream_end` | — | the stream ended with neither a frame nor an error. tokio-tungstenite ends it that way only after a close or an error, and the loop leaves on both first, so this is not expected |
| `refused` | — | the registration's read of the device's row, on the primary right after the Hub admitted the connection, found the row removed, quarantined or gone (#4685). The device was sent `rc:goodbye AgentDeleted` and the close frame 4003 `agent_deleted`, and the read loop never ran (**At the registration**, below) |
| `budget` | — | the socket budget ended the socket before its hello (FR-162 P1): its device held more sockets that had said no hello than its number, and this was the oldest of them. Nothing was registered for it, so the disconnect line never says this. Only the line before a hello does, at debug (**Before the hello**, below) |

`by`, for `cause=cancelled`. Each trigger records itself just before its notify
(`AgentCancel`, `crates/modules/fleet/src/hub.rs:229`), and each notifies with
`notify_one`, which a loop busy with a message still sees on its next turn (#4742).
The cancel arm's own line, `agent connection cancelled by Hub; exiting read-loop`, carries the same `by`.

| `by` | the trigger |
|---|---|
| `replaced` | a newer connection for the same agent registered (`Hub::register_agent_resuming`, `hub.rs:1200`): a reconnect that beat the old socket's teardown, a hand-over, or two daemons on one identity. A hand-over (FR-22 P5b) is the device's hello on the replacement it dialled at a network change: it says no close on the old socket, so that socket's line reads `cause=cancelled by=replaced`, and the device's own record names its exit `handover` ([above](#the-control-socket-at-a-network-change-fr-22-part-5)) |
| `idle_nudge` | the idle nudge cycled an idle agent, so its reconnect re-hashes through the LB (`Hub::nudge_agent_if_idle`, `hub.rs:1490`) |
| `renumber` | an overlay renumber (`Hub::cycle_agent_ws`, `hub.rs:1518`) |
| `shutdown` | this pod's graceful shutdown (`Hub::cancel_all_agents`, `hub.rs:1533`) |
| `rotated` | the device's token rotated (FR-155), and this connection was admitted below the new generation (`Hub::end_below_generation`, `crates/modules/fleet/src/hub/rotation.rs:244`): on the pod the rotation reached, on another through the control channel's `end_below_generation` (`ctrl.rs:284`), or, while the rotation is on, in any pod's own check of its entries against their rows' generations, once a period of `rc.presence_sweep_secs` (FR-155 P1c: `generation_check::run`, `crates/modules/fleet/src/generation_check.rs:105`, with `rc.row_liveness_check` off, and the round's `after_read`, `:277`, with it on, #4704). Nothing is sent to the device first |
| `removed` | the device was removed, and 5 s (`REMOVED_CLOSE_WITHIN`, `hub.rs:442`) have passed since the kick took this connection out of the hub (`Hub::kick_removed_agent`, `hub.rs:1394`, #4670): on the pod the removal ran on, or on the one that holds the socket, through the control channel's `kick` (`ctrl.rs:75`). The device was told `rc:goodbye AgentDeleted` at the kick when its removal tells it ([`device-credentials.md`](device-credentials.md#a-connected-device-is-told-at-once-and-its-socket-ends-within-5-s-2267-4670)). A pod's round ends a connection the same way, told unless `rc.removal_goodbye` is off, once it reads the device's row removed, or once two of its reads in a row miss the row (`Hub::end_for_its_row`, `crates/modules/fleet/src/hub/row_check.rs:81`, #4704, [above](#connection-hygiene)) |
| `quarantined` | a pod's round read the device's row quarantined, and 5 s (`REMOVED_CLOSE_WITHIN`) have passed since it took this connection out of the hub (`Hub::end_for_its_row`, `crates/modules/fleet/src/hub/row_check.rs:81`, #4704). The device was told the upgrade's `rc:goodbye AgentDeleted`, and the teardown closes the socket with the upgrade's close frame 4003 `agent_deleted` (`close_queue`, `crates/modules/fleet/src/socket.rs:2251`) |
| `unknown` | a cancel with no trigger recorded. Nothing fires one today |

`kind`, for `cause=error` (`error_kind`, `socket_end.rs:233`):

| `kind` | what the transport under the socket said |
|---|---|
| `eof` | the TCP leg ended with no close frame |
| `reset` | the TCP leg was reset |
| `aborted` · `timeout` · `broken_pipe` · `io` | the other I/O errors; `io` is any not named |
| `protocol` | a frame RFC 6455 forbids, invalid UTF-8 in a text frame among them |
| `capacity` | a frame over `MAX_WS_MESSAGE_BYTES` |
| `other` | an error that is not tungstenite's |

⚠️ **The pod sees the hop in front of it, not the device.** The binary's peer is the
pod's nginx ([deployment.md § Topology](deployment.md#topology)), so a device whose
process died or whose network dropped mid-stream usually reads `kind=eof` once the
proxies close their legs, whatever the device's own TCP stack sent. `eof` means *no
close frame*, not *a clean FIN at the device*.

⚠️ **`kind=other` on every error means the tungstenite pin drifted.** `error_kind`
downcasts axum's error to the tungstenite that `crates/modules/fleet/Cargo.toml`
pins. If axum moves to another one, every error reads `other`, and the loopback test
`socket::tests::a_dropped_tcp_leg_reads_eof` fails first.

**Before the hello.** A socket that ends before its `rc:agent.hello` registered nothing,
so it gets no disconnect line. The hello wait (`read_hello`, `socket.rs:2178`,
over `read_next_rc`, `:1765`) says how it ended on its own warn line,
`agent opened WS without rc:agent.hello — closing`, with the same `cause`, `code`,
`reason`, `kind` and `error`. Before #3517 that line read `other=None` for every end.

A control socket has 120 s to say its hello (`HELLO_WAIT`, `socket.rs:2174`,
FR-22 P5a). One that says none and does not end either is closed then, with
`cause=no_hello elapsed_s=120` on that warning. The time is the whole wait's: frames that
are no hello do not start it again. A device says its hello right after the upgrade.
Before it, it closes only the sessions whose deadline has passed, 5 s each at the most,
and its own watchdog calls a setup of 90 s a stall, so the wait ends no socket a working
device is still setting up. What it ends is a socket nothing will speak on, such as a
hand-over probe whose path went away before its close frame was read.

One end before the hello is expected, and writes no warning (FR-22 P5a). At a network
change a device opens a replacement control socket beside the one it has, up to the
upgrade's answer, and says no hello on it. When it does not take the replacement over, as
at `shadow` it never does, it closes it with the reason `handover-probe-unused`
(`UNUSED_HANDOVER_PROBE`, `crates/remote_control/src/ws_close.rs:18`). That end is one
debug line, `agent WS closed before its hello: an unused hand-over probe`, with `cause`,
`code` and `reason`, under the same target as the warning
(`SocketEnd::log_before_hello`, `crates/modules/fleet/src/socket_end.rs:191`). The reason
is compared whole, so a text that only starts like it is still the warning. Only a daemon
with the shadow race sends that reason
([the control socket at a network change](#the-control-socket-at-a-network-change-fr-22-part-5)).
An older one never closes a socket before its hello on purpose, so from it the warning
means what it always did.

A second end before the hello writes no warning either, and it is the server's own
(FR-162 P1). At `act` the socket budget ends a device's oldest socket that has said no
hello, once the device holds more of them than its number
([below](#the-sockets-an-identity-holds-on-a-pod-fr-162)). The hello wait hears that end
beside its read (`hello_under_budget`, `crates/modules/fleet/src/socket.rs:2283`), and
the upgrade's wait on the database before it is over at that end (`unless_budget_ended`,
`crates/modules/fleet/src/socket.rs:2322`). The
server drops the socket and writes nothing to it: no close frame, and no typed goodbye.
Its line is one debug line,
`agent WS closed before its hello: ended by the socket budget`, with `cause=budget`
(`SocketEnd::log_before_hello`, `crates/modules/fleet/src/socket_end.rs:191`). It is at
debug because the table has said it already, at info and by device: at a device's 1st,
2nd, 4th, 8th… time in an hour, so a device that stays over its number does not fill the
log, and a line for each socket would undo that.

**What a device is told about the hand-over (FR-22 P5a).** A device opens that replacement
socket only on a connection whose server said it accepts one. A device that can open it
says the `ws-handover` verb in its hello (`RpcCap::WsHandover`,
`crates/remote_control/src/models.rs:1269`), and the server answers after the
registration with `rc:agent.handover {level}` (`ServerMsg::AgentHandover`,
`crates/remote_control/src/signaling.rs:2762`; the send, `socket.rs:411`). The level is
the server's `rc.control_ws_handover` setting (`crates/config/src/settings.rs:1174`), one
word of `Level` (`crates/remote_control/src/handover.rs:21`):

| The hello says `ws-handover` | `rc.control_ws_handover` | The device is told |
|---|---|---|
| no | any | nothing: an older agent drops a tag it does not know |
| yes | `shadow`, the default | `rc:agent.handover {level: "shadow"}` |
| yes | `act` | `rc:agent.handover {level: "act"}` |
| yes | `off`, or a word that names no level | nothing, and the device reads silence as `off` |

The device does the lower of that level and its own `control_ws_handover` key
(`Level::both`, `crates/remote_control/src/handover.rs:61`), and a level word it does not
know is `off` to it (`Level::heard`, `:56`). Two things follow.

- **The setting is the fleet-wide switch.** At `off` no device opens a second socket from
  its next connection on, with no agent release and no change on any device. The server
  can lower what a device does, and never raise it past the device's own key.
- **A server that has never heard of the hand-over is left alone.** An older server, a
  self-hosted one not yet updated and a stand-in control plane all say nothing, so no
  device sends them a socket that closes before its hello.

`announcement` decides what a connection is told (`crates/modules/fleet/src/handover.rs:48`).
A setting that names no level is read as `off` and logged once, as a warning (`accepted`,
`:26`): a typo never turns a fleet on. `the_setting_is_the_fleet_wide_switch` and
`a_device_that_asks_is_told_the_servers_level_and_no_other_is`
(`crates/tests/src/agent_handover_tests.rs`) hold it through the real socket.

**At the registration (FR-155).** A socket refused before the Hub admits it
registered nothing either, and gets no disconnect line; its own line says why. `refusing
agent WS: below the generation this pod admits for the device`, with `floor`, is the Hub's
refusal (`socket.rs:279`): a rotation's floor (P1b) or, while the rotation is on, the entry
of a higher generation, which stays (P1c). While the rotation is on, the registration first
reads the row after the hello (`registration_generation`, `socket.rs:1605`), and its
refusals carry `at=registration`: `refusing agent WS: token of another generation`, with
the upgrade's `reason` and `row_gen`, and `refusing agent WS: row gone (a reaped ephemeral
device?)`. A row that is gone is answered there as the upgrade answers a removed one:
`rc:goodbye AgentDeleted`, then the close frame 4003 `agent_deleted`, both within 1 s
(`write_refusal`, `socket.rs:1743`).

Then, whatever the rotation says, every registration runs in one order (#4685):

1. **The admit.** The Hub takes the connection (`register_agent_resuming`, `socket.rs:260`),
   and the connection's writer starts (`:292-295`).
2. **The row, on the primary.** The registration reads the device's row
   (`registration_row`, `socket.rs:1672`) and judges it as the upgrade does
   (`refusal_reason`): a row that is removed or quarantined refuses, and so does a row that
   is gone. A read that fails admits, as the rotation's read does, with the warning `agent row
   unreadable after the admit: admitted, as the rotation's read does`.
3. **The announcement**, for a row the read admits: the sessions' and the tunnels' resume
   announcements and the hand-over level, the ONLINE transition, the presence claim and the
   holders' `hello`, then the pump and the read loop.

A refused row ends the connection at step 2 (`socket.rs:352-381`), as a kicked connection
ends. Its own entry leaves the Hub by its tx identity (`Hub::end_refused_registration`,
`crates/modules/fleet/src/hub.rs:1444`), so a newer connection of the device is never taken
out by it, and the device's sessions end. The goodbye and the close frame go on the writer's
queue (`queue_refusal`, `socket.rs:1732`), and the teardown runs with `cause=refused`. The
entry is gone by then, so the teardown writes no `Offline`, releases no presence and runs no
overlay leave. The pump never starts, so nothing the Hub queued for the connection reaches
the device. The line is `refusing agent WS with rc:goodbye`, with `at=registration`, the
`reason` and `own_entry` (`false` when the removal's kick took the entry first). The removal
writes the row before its kick, on every pod
([`device-credentials.md`](device-credentials.md#a-registration-reads-the-row-after-its-admit-4685)),
so in any order of a removal and a registration the device's connection ends the same way.

The hello's write of the row comes before step 1 (`socket.rs:189-206`). It matches only a row
that is live and not quarantined (`AgentDao::update_hello`,
`crates/services/src/dao/agent.rs:671`), so on a removed or quarantined row it writes nothing,
and step 2 reads such a row as it was.

**The grep.** Since #4402 a pod's log is plain text; a log written before that roll carries
ANSI colour codes, which the `sed` below strips (on plain text it changes nothing). Tenant affinity pins
each socket to one pod, so read every pod. Select the pods by their label. A name match
such as `grep roomler2-` also catches the `roomler2-prepull-*` pods of FR-28's pre-pull
DaemonSet (`.github/workflows/promote.yml:46`), which carry `app=roomler2-prepull` and
run no `roomler2` container.

```bash
for p in $(kubectl -n roomler-ai get pods -l app=roomler2 -o name); do
  echo "== $p"
  kubectl -n roomler-ai logs "$p" | sed -E 's/\x1b\[[0-9;]*m//g' \
    | grep 'remote-control agent WS disconnected' \
    | grep -oE 'cause=[a-z_]+( kind=[a-z_]+| by=[a-z_]+)?' | sort | uniq -c | sort -rn
done
```

For one device's history, replace the last `grep -oE …` with `grep 'agent_id=<hex>'`.

⚠️ **`kubectl logs` reads only the pod's current log file.** The kubelet rotates that
file at its size cap, which under daytime traffic has been every 10 to 15 minutes, so an
empty grep can be the file's boundary rather than the absence of a disconnect. Most of
those lines were one DEBUG line per item: two for each request, one for each peer of an
overlay fan-out, one for each inserted row and one for each WS message sent or received.
Since #4402 they write at TRACE, except a request's finished line for a 4xx, a 5xx or an
answer of 1 s or more (`crates/api/src/request_log.rs:32`), and a fan-out pass writes one
`overlay: delta fanned out` line with its counts (`crates/modules/network/src/overlay.rs:2306`).
The other part of the size was colour codes. The server coloured every line whatever its output
was, and in the first hour after that change the codes were 41 % of the busier pod's bytes. It
now colours only when stdout is a terminal and `NO_COLOR` is unset or empty
(`crates/api/src/logging.rs:58`, asked once at start in `crates/api/src/main.rs:27`). In a
container stdout is a pipe, so the node stores plain text, with the same words, levels, targets
and fields as before. For an older window, read the rotated files through the kubelet's log proxy. The newest rotated
file is plain text and the older ones are gzipped, and each line there carries the CRI
prefix `<ts> stdout F`:

```bash
P=roomler2-…   # the pod's name, without the pod/ prefix
N=$(kubectl -n roomler-ai get pod "$P" -o jsonpath='{.spec.nodeName}')
U=$(kubectl -n roomler-ai get pod "$P" -o jsonpath='{.metadata.uid}')
D="/api/v1/nodes/$N/proxy/logs/pods/roomler-ai_${P}_${U}/roomler2"
kubectl get --raw "$D/"                  # lists 0.log, 0.log.<ts> and the *.gz files
kubectl get --raw "$D/0.log.<ts>" | sed -E 's/\x1b\[[0-9;]*m//g' | grep 'remote-control agent WS disconnected'
```

### The sockets an identity holds on a pod (FR-162)

A pod keeps one table of the sockets it holds, by identity, for every socket role
(`SocketBudget`, `crates/core/src/ws/budget.rs:565`). A socket takes its place in the
table as a **permit** in its upgrade function, and gives the place back when its task
ends. [FR-162](fr/FR-162-socket-budget-per-identity.md) counts and records every role's
sockets, and **the table refuses no socket.** How far it goes is its level
(`ROOMLER__WS__SOCKET_BUDGET`). At `shadow`, the default, it ends no socket. At `act` it
ends a device's oldest waiting socket, once the device holds more of them than its number,
and a tunnel client's and a relay socket's the same way once the role's number is set. A
socket of those two roles also has a time to wait for its work, which ends it at `act` once
that wait is set.
A person's sockets are counted as the seats of their pages, and with a number given for a
person `act` ends the idle seat open longest for one page more
([below](#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)).

| Role | Its upgrade, and where the permit is taken | The identity | Let in | Carries work |
|---|---|---|---|---|
| `device` | `ws_upgrade_agent` (`crates/modules/fleet/src/socket.rs:1991`, `:2091`) | the device | waiting (`admit`, `crates/core/src/ws/budget.rs:637`) | once its hello is read (`hello_under_budget`, `crates/modules/fleet/src/socket.rs:2283`) |
| `person` | `ws_upgrade_user` (`crates/api/src/ws/handler.rs:146`, `:226`) | the signed-in user | at work, as its page's seat (`admit_person`, `crates/core/src/ws/budget.rs:772`) | from its first frame |
| `tunnel_client` | `ws_upgrade_tunnel_client` (`crates/modules/network/src/tunnel.rs:3417`, `:3478`) | the tunnel client | waiting (`admit`) | once its session is in the pod's table (`enter_session`, `crates/modules/network/src/tunnel/budget.rs:142`), or once the overlay admits its client's join over it (`after_join`, `crates/modules/network/src/tunnel/budget.rs:179`) |
| `relay` | `admit` (`crates/modules/network/src/derp.rs:364`, `:487`) | the device, as a role of its own | waiting (`admit`) | once its registration frame is read and admitted, ahead of the write of its registration (`registers`, `crates/modules/network/src/derp.rs:780`) |

```mermaid
stateDiagram-v2
    [*] --> waiting: a device's, a tunnel client's or a relay socket's upgrade
    [*] --> working: a person's upgrade
    waiting --> working: a device's hello is read, a tunnel client's session is taken or its overlay join admitted, or a relay socket's registration is admitted
    waiting --> ending: at act, its identity is over its number and this is the oldest that waits
    waiting --> ending: at act, with its role's wait set, its wait for its work ran out
    ending --> [*]: its socket is dropped, and its task ends
    waiting --> [*]: its task ends
    working --> [*]: its task ends
```

- **A device's relay socket is not one of its control sockets.** It is counted under the
  same device, as the role `relay`, so the two never add up to one number.
- **The permit is taken after every refusal that answers before the upgrade.** A
  credential turned away there takes no place in the table. A socket refused after its
  upgrade (a removed device's typed goodbye, a revoked tunnel client) holds its place
  until its task ends.
- **An upgrade that never completes gives its place back.** The permit moves into the
  upgrade's closure, and a closure that never runs is dropped with it. Each closure
  names the permit (`let _permit = permit;`), because a capture the body never names is
  not moved in at all.
- **Dropping the permit is the one way out of the table** (`impl Drop for Permit`,
  `crates/core/src/ws/budget.rs:1693`), so every end of a socket's task gives the place
  back, and none has a line of its own to forget.
- **A device's socket stops waiting when its hello is read** (`hello_under_budget`,
  `crates/modules/fleet/src/socket.rs:2283`, over `Permit::working`,
  `crates/core/src/ws/budget.rs:1321`). From there the table never chooses it. The step
  comes before anything registers, so no connection the Hub holds is one the budget
  ended.
- **A device's and a tunnel client's waiting sockets are held against a number.** A
  device's is `ROOMLER__WS__SOCKET_BUDGET_DEVICE`, 4 by default and never under 4. A tunnel
  client's is `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT`: unset by default, which counts its
  sockets against no number, and never under 8 (`WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR`,
  `crates/config/src/settings.rs:1858`), since each forward and SOCKS5 process holds a
  socket and they all dial again at once after a roll. A device's on the relay is
  `ROOMLER__WS__SOCKET_BUDGET_RELAY`: unset by default, and never under 4
  (`WS_SOCKET_BUDGET_RELAY_FLOOR`, `crates/config/src/settings.rs:1870`). At `shadow` the
  number decides which sockets the record marks. At `act` it decides which are ended:
  for each socket over the number, the oldest that still waits, and never the one just
  let in.
- **At `act` a socket is ended or it carries work, and never both.** `Permit::working`
  decides in one step under the table's lock, and a socket told to end first hears
  `false` there and closes. The hello wait looks for the hello first and for the end
  second, so a hello that has already arrived when the end is heard is read, and that
  step counts the socket (`ended_then_worked`). The socket closes all the same.
  ⚠️ That count is a sign and no measure. It holds an attempt its daemon gave up after
  its hello was sent: a daemon gives a connection up after 80 s with nothing received
  (`WS_RX_DEADLINE`), and a pod that reads slowly reads the hello later than that. It
  does not hold a hello that was still on its way when the socket ended. So it is not
  `would_end_then_worked` under another name. That one counts, at `shadow`, a marked
  socket whose hello is read at any later time, and a number is turned on only where it
  stayed 0 through the role's read. At `act` the first thing to read is `ended` itself,
  against the `shadow` hours of the same fleet.
- **The end is heard at every wait between the refusal check and the hello.** That is
  the hello wait, and before it the upgrade's write of the credential's expiry
  (`stamp_unless_budget_ended`, `crates/modules/fleet/src/socket.rs:2352`, over
  `unless_budget_ended`, `crates/modules/fleet/src/socket.rs:2322`). The upgrade's task
  waits there for as long as the database takes, and a slow database is when a daemon
  gives an attempt up and dials again. For a socket the budget ended that wait is over at
  once, and the socket's own task then hears the end in its hello wait. No other place
  ends a socket on the budget's word, and a hello that has reached it is counted there. The write is
  not cut off: it goes on to its answer on a task of its own, because a write dropped in
  the middle costs the pool its connection. A socket that is already ended starts none.
  ⚠️ A new wait there needs the same.
- **A socket whose hello is read is at work from there, also while its registration
  waits on the database.** The budget does not take it back: a live daemon is never cut
  during a slow registration.
- **A tunnel client's socket waits until it carries work** (FR-162 P3). It turns to working
  at one of two steps, each `Permit::working` with nothing awaited between it and what it
  guards: the write of its session into the pod's table (`enter_session`, called in
  `handle_tunnel_open`, `crates/modules/network/src/tunnel.rs:1246`), and the overlay's
  admission of its client's join over it (`after_join`,
  `crates/modules/network/src/tunnel.rs:446`). A join is admitted once its node's row is
  written and kept, past the owner's settlement (`handle_overlay_join` answers `true`,
  `crates/modules/network/src/overlay.rs:266`, through
  `relay_overlay_msg_from_node_judged`, `:99`). A join the overlay refuses is no work: the
  socket stays as it was, waiting and held against its number. A socket the budget ended
  first enters no session, and its loop drops it. A join the overlay admits on a socket
  the budget ended while the join ran is not work either: the loop drops the socket, and
  its end leaves the node, as a link lost right after a join does. Its task hears the end
  while it waits as well: in its loop (`crates/modules/network/src/tunnel.rs:384`), in the
  read of each frame (`:409`), and ahead of each wait of its start, where it asks and
  never cuts a wait already begun: the upgrade asks once the read of the client's row has
  answered, ahead of the socket's task (`:3571`), and the task asks ahead of its presence
  (`:200`) and ahead of the read of the client's row for its audit (`:205`). Each of
  those gives back what the socket took by then, its permit and, past the presence, its
  presence seat, and writes nothing.
- **The budget never sends an answer of its own.** An answer the open's own checks give
  (an `rc:error`), or the overlay's to a join, is true, and it may be the one that stops
  its client's dialing, so it is still sent, as the connect-time goodbye is. The budget's
  end never takes the form of an answer that ends a client for good
  (`rc:tunnel.revoked`, `rc:error` with `origin_revoked` or `cross_tenant`): the client
  reads a lost connection and dials again by its growing wait.
- **A device's relay socket waits for its registration** (FR-162 P3, `crate::derp_budget`).
  Its wait for the registration frame hears the budget's end (`first_frame`, in
  `registration_frame`, `crates/modules/network/src/derp.rs:949`), and a socket ended by then is dropped ahead of the registration's
  reads. Its task asks ahead of each of its reads as well, and never cuts a read already
  begun: ahead of the read of its node (`:625`), at its first frame, which is ahead of
  the retired-key read (`ended_at_frame`, `:669`), and ahead of the read of the device's
  generation (`:737`). Each gives back its permit and drops the socket with nothing
  written, and a registration frame read by then is counted as work that reached an
  ended socket. It turns to working once the frame is read and admitted, at one step ahead of
  the write of its registration (`registers`, `crates/modules/network/src/derp.rs:780`). Nothing is awaited
  between that step and the write, and nothing between the read of the device's
  generation and the write (FR-155). A socket the budget ended first writes no
  registration, replaces none, and is dropped with nothing written. The registration in
  place, and a socket whose registration a newer one replaced, carry work: the budget
  never ends them, and the relay's own ends, a move to another pod and a credential's
  rotation, end them through the relay's own record and are not counted by the budget.
  Nor is the relay's receive deadline (#4600, [§ DERP](#derp)), which ends a node
  silent for 90 s.
  Its wait is `RELAY_WAIT`, 30 s (`crates/modules/network/src/derp_budget.rs:29`): a daemon sends the frame the moment
  its upgrade is done and gives a dial up after 30 s. With
  `ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS` set (never under 15) it ends the socket at
  `act`, and unset it only counts, as a tunnel client's does. At every level the receive
  deadline drops a socket that sends no frame within 90 s of its upgrade (#4600,
  [§ DERP](#derp)); when the budget's end and the deadline are both due, the budget's
  is heard first.
- **A tunnel client's socket has a time to wait for its work** (`SocketWait`,
  `crates/modules/network/src/socket_wait.rs:25`, over `Permit::waited_long`,
  `crates/core/src/ws/budget.rs:1529`). A released client asks for its session as soon as
  its socket is up and gives the attempt up after 15 s, so a socket that holds no session
  and no admitted join at twice that is one its client has given up (`TUNNEL_CLIENT_WAIT`, 30 s,
  `crates/modules/network/src/tunnel/budget.rs:47`). There the table counts the socket
  once, in the wait's own count (`waited_out`), at every level. With
  `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS` set, the wait is that many seconds,
  never under 15: it ends the socket at `act` (`waited_out_ended`), and at `shadow` it
  takes the socket out of its number's count from there, as at `act`. Unset, the wait only
  counts, and the socket is still held against its number. No socket that carries work is
  ended by its wait, and work that reaches a socket its wait counted is counted in the
  wait's family too (`waited_out_then_worked`).
- **The wait's counts are its own.** The number's counts (`would_end`,
  `would_end_then_worked`, `ended`, `ended_then_worked` and the youngest socket) hold what
  the number did and nothing of the wait's, and the wait's three hold what the wait did.
  Each family counts a socket once, so a socket the number marked and the wait counted is
  counted once in each.
- **A tunnel client's overlay entry is the socket's that joined.** `overlay_nodes_by_id`
  holds one queue for each client, the one its netmaps and deltas are pushed through. A
  join takes it for its own socket (`overlay_step`,
  `crates/modules/network/src/tunnel/budget.rs:98`), since the join's answers reach the
  socket through it. A join the overlay refuses gives it back (`give_back_entry`,
  `crates/modules/network/src/tunnel/budget.rs:204`), in one step under the entry's guard:
  an entry the socket held before its join stays as it is, and so does one another socket
  took while the join ran. An entry still this socket's is removed, and what it held is put
  back when that is another socket's queue that is still open. A socket says its own end to
  its queue as its loop leaves, ahead of the entry's release (`OriginQueue::close`,
  `crates/modules/network/src/tunnel/queue.rs:306`, called at
  `crates/modules/network/src/tunnel.rs:697`), so its queue reads ended from that step on,
  whenever its write side lets the receiver go. When that socket ended while
  the join ran, its end found the entry this socket's and left the node as it was, so the
  socket of the refused join leaves the node in its place (`Joined::LeaveNode`,
  `crates/modules/network/src/tunnel.rs:459`). A socket's end gives the entry back and
  leaves the overlay only while it is its own (`release_entry`,
  `crates/modules/network/src/tunnel/budget.rs:126`, at
  `crates/modules/network/src/tunnel.rs:712`). A leave from a socket that does not hold the
  entry is ignored. So the end of another socket of the client, the budget's or its
  client's, leaves the node in its peers' maps. A socket the budget ended takes the loop's
  own way out: it closes its own presence seat and gives its permit back, and its write
  side is aborted with nothing written.
- **A socket the budget ended is dropped, and the server writes nothing to it.** No
  close frame, and no typed goodbye. A daemon that still holds such a socket reads a
  lost connection (`agents/roomlerd/src/signaling.rs:4265`). Every version counts that
  as a failed attempt and answers by its reconnect ladder: a wait of at least 1 s that
  doubles up to 60 s, until a connection lasts 30 s (`ladder_after_drop`,
  `agents/roomlerd/src/signaling.rs:691`). So a device whose sockets a pod keeps ending
  dials that pod more and more slowly. ⚠️ A close frame would undo that. A daemon reads
  one as a clean end (`agents/roomlerd/src/signaling.rs:4251`): its backoff goes back
  to 1 s and it dials again with no wait. Most such sockets are attempts the daemon
  gave up, and nothing reads their end.
- **A device that is refused hears the refusal, whatever the budget did.** A socket
  whose row is removed or quarantined gets `rc:goodbye AgentDeleted` and the close frame
  4003 from its upgrade, which comes before every wait the budget's end is heard in. The
  read of the row that decides it does not hear the budget's end, by design: that
  goodbye is what stops the device's dialing, and a socket ended in front of it would
  only bring the next one.
- **So does a tunnel client** (FR-162 P3). A removed or quarantined client, and a token
  that predates its client's removal, get `rc:tunnel.revoked` and the close frame 4003
  from the upgrade. The read of the client's row that decides it does not hear the
  budget's end, and the budget's end is asked once that read has answered and neither
  goodbye was due (`crates/modules/network/src/tunnel.rs:3571`).
- **The level a pod runs at is the setting's** (`from_setting`,
  `crates/core/src/ws/budget.rs:591`, read at `crates/api/src/state.rs:524`). The build's
  ceiling is `act` since P1, because a device's waiting socket hears its end and closes.
  A tunnel client's and the relay's sockets are ended at `act` only where their role's
  settings are set. A person's seats go as far as the level since P2,
  because a seat that carries a call or a remote-control session is marked, and a marked
  seat is never the one ended
  ([below](#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)).
- **At `ROOMLER__WS__SOCKET_BUDGET=off` no permit exists.** `admit` answers `None`, and
  every site carries an `Option`.
- **Where it shows.** Live, to a platform admin, as `local.sockets` of
  `GET /api/cluster/status` (`snapshot`, `crates/core/src/ws/budget.rs:995`). Kept, as
  one `stats_sockets` document per pod and hour
  ([production-mongo-reads.md](production-mongo-reads.md#11-the-socket-hours-what-each-identity-held)).
  Both carry counts, and no identity: `ended` and `ended_then_worked` are what the
  number did at `act`, `would_end` and `would_end_then_worked` what it would have done
  at `shadow`. `waited_out`, `waited_out_ended` and `waited_out_then_worked` are the
  wait's, at every level: the sockets that still waited when their wait ran out, the ones
  of those it ended, and the ones work reached after. ⚠️ A number is taken from
  `would_end_then_worked` and a wait from `waited_out_then_worked`: each is given only
  where its count read 0 through the role's `shadow` hours. On the pod, the table says a
  device over its number at info
  (`socket budget: an identity is over its number of waiting sockets`), at the device's
  1st, 2nd, 4th, 8th… time in an hour, and each ended socket has one debug line
  ([above](#how-an-agent-socket-ended-3517)).

#### A person's sockets are the seats of their pages (FR-162 P2)

A page names itself on every dial with `page=<id>`, an id it makes once per load
(`ui/src/stores/ws.ts:142`, `:36`). The server reads 16 to 64 characters of the base64url
alphabet as a page's name and anything else as no name, and refuses no dial for the word
(`page_named`, `crates/core/src/ws/upgrade.rs:89`). A person's sockets are counted by
**seats**: one for each page, and one for each socket that names no page (`admit_person`,
`crates/core/src/ws/budget.rs:772`). ⚠️ This seat is a page's place in the pod's socket
table. It is not the seat a connection holds in a call's media
([above](#a-seat-ends-with-the-membership-that-admitted-it)).

```mermaid
stateDiagram-v2
    [*] --> seated: a page's dial, or a dial that names no page
    seated --> replaced: its page dials again
    replaced --> [*]: its task ends, or at act it is dropped once its time is up and nothing runs on it, or as the one the count of its seat takes
    seated --> carrying: a call or a remote-control session marks one of its connections
    carrying --> seated: its last mark drops
    carrying --> [*]: its task ends
    seated --> told: at act, one page more than the ceiling, and this is the idle seat open longest
    told --> [*]: the line, the close frame 4030, then the page's own close
    seated --> [*]: its task ends
```

- **A page that dials again takes its own seat, at any count.** Its newest socket holds
  the seat, and the socket it replaced shares it until that socket's task ends. A replaced
  socket is left 90 s (`REPLACED_FOR`, `crates/core/src/ws/budget.rs:190`), and a seat
  keeps sixteen of them (`REPLACED_KEPT`, `:186`). Past either, `act` drops the socket
  with nothing written, as it drops a device's (`seat_end`,
  `crates/api/src/ws/handler.rs:382`).
  A replaced socket that carries a call or a session is not ended by its time: a page
  that has dialed again has its call on the older socket until it takes it over. Past its
  time, its task asks the table again as soon as nothing runs on it, and `act` drops it
  then (`Permit::unmarked`, `crates/core/src/ws/budget.rs:1485`). Past the count, the
  oldest replaced socket with nothing on it is the one dropped, and the oldest of them
  all when each carries one (`admit_person`, `:855`). So a seat keeps no more than
  sixteen replaced sockets whatever runs on them, and what one person holds on a pod has
  a bound for any page.
- **The ceiling is a number of seats** (`ROOMLER__WS__SOCKET_BUDGET_PERSON`, unset by
  default and never under 8: `person_seats_at_most`,
  `crates/config/src/settings.rs:1908`). With no number, nothing is held against one.
- **At `act`, one page more than the ceiling is let in**, and the seat open longest that
  carries no call and no session ends for it (`idle_seat`,
  `crates/core/src/ws/budget.rs:406`). Its page reads the line
  `{"type":"socket:seat_ended"}` and then a close frame with the code 4030 and the reason
  `seat-ended`, on its connection's queue behind what that holds (`tell_page`,
  `crates/api/src/ws/handler.rs:521`). The page answers with its own close, within 5 s or
  the socket is dropped, and waits for its person (`park`, `ui/src/stores/ws.ts:311`).
- **When every seat carries a call or a session, the newest page is the one told**, as
  its socket's first frames and with no `connected` frame ahead of them, and nothing live
  is cut.
- **A dial that names no page is a seat of its own.** At the ceiling `act` answers it 429
  ahead of its upgrade (`at_the_ceiling`, `crates/api/src/ws/handler.rs:106`), and no seat
  ends for it.
- **A seat carries work while a module holds a mark on one of its connections**
  (`SocketBudget::mark`, `crates/core/src/ws/budget.rs:1642`). The module names the
  connection by the id its `connected` frame gave (`Permit::connection`, `:1576`), the
  table sets the mark under its own lock, and the mark's drop takes it off. A mark asked
  for on a seat that is already ended is refused, and counted.
- **At `shadow`, and with no number at any level, a person's seats are counted and none
  ends.** With a number at `shadow`, a seat that `act` would have ended is marked once and
  counted (`would_end` under `person`), a socket `act` would not have let in is marked
  too, and the hour's record carries the seats (`seats_document`,
  `crates/core/src/ws/budget_record.rs:93`;
  [production-mongo-reads.md](production-mongo-reads.md#11-the-socket-hours-what-each-identity-held)).
  The record's `seats.level` is the table's level.
- **The module that owns the call or the session sets its mark, and that owner's own end
  drops it.** The mark is set on the pod that holds the page's connection, at the frame
  that makes the seat busy, before the join, the session's creation or its rejoin is
  done. On a connection the budget ended first (`Ended`) that frame is not performed and
  nothing is answered, as its socket is closing. Where the table holds no such connection
  (`Unknown`: the budget is off, or the connection has gone) the work goes on with no
  mark. A join or a request that is refused drops its mark with the refusal.

| Work on the seat | Where its mark is set | Who keeps it | What drops it |
|---|---|---|---|
| a call | `media:join`, after `admit_join` and before placement (`crates/modules/conference/src/ws_media.rs:180`); kept once the join took (`:216`) | the conference module, one for each connection in a call (`call_marks`, `crates/modules/conference/src/lib.rs:96`) | the connection's `media:leave` of that room (`ws_media.rs:241`), its socket's close (`on_closed`, `:86`), a later join of it that took |
| a remote-control session this pod's hub holds | `rc:session.request` (`crates/modules/remote/src/controller.rs:184`), `rc:session.rejoin` (`crates/modules/remote/src/rejoin.rs:258`), an external-access session (`crates/modules/remote/src/extauth.rs:1140`) | the hub, beside the session, while that connection is its viewer (`Hub::keep_mark`, `crates/modules/fleet/src/hub.rs:1620`, from `dispatch_marked`, `:3728`), also once the session leaves the hub for its device's claim | the session's end (`end_removed`, `:2862`), its viewer's socket's end (`unregister_controller`, `:1592`), a rejoin on another connection, a request on the same connection that replaces a session kept for its device's claim (`Hub::end_replaced`, `crates/modules/fleet/src/hub/hold.rs:290`) |
| a remote-control session a hub on another pod holds | the same frames; a request holds its one mark through the probe and the relay (`controller.rs:285`, `relay::dispatch`, `crates/modules/remote/src/relay.rs:879`) | the remote module, one for each connection, beside its sender (`rc_relay_marks`, `crates/modules/remote/src/lib.rs:116`), kept once the frame was relayed, and when no answer came back from the owner (`controller.rs:351`, `:386`, `rejoin.rs:359`, `extauth.rs:1152`, over `keep_relayed`, `crates/modules/remote/src/seat.rs:55`) | the connection's end (`forward_conn_closed`, `crates/modules/remote/src/relay.rs:538`), or the next close of another connection once its sender has closed (`connection_closed`, `seat.rs:67`) |
| a remote-control session held for its device's claim, while a rejoin is answered `rc:session.detached` | `rc:session.rejoin` (`rejoin.rs:258`) | the remote module, as above, for as long as the answer says the session is held (`answer_held`, `crates/modules/remote/src/rejoin.rs:235`) | as above |

A session a hub on another pod holds keeps its page's seat marked until that page's
connection ends, as the session's end is that pod's to see: the seat may stay busy after
the session, and is never told while the session lives. So does a rejoin answered
`rc:session.detached`, while the session waits for its device's claim. A mark kept when a
frame is forwarded stays when the owner refuses the frame, as that refusal comes back over
the relay later, and a request the owner's hub refuses in its answer keeps none. A
request's mark is kept as well when no answer came back from the owner,
or Redis failed the publish: the owner may have made the session for this connection. A
session kept for its device's claim keeps its mark until its viewer's connection ends or
asks to replace it. When a viewer's connection ends and its page dials again, the new
connection carries the mark from its rejoin frame on, on whichever pod holds the session.

Twenty-three integration cells hold it against a real pod (`crates/tests/src/socket_budget_tests.rs`).
Five of them open real sockets of the four roles:
`a_devices_socket_waits_until_its_hello_and_leaves_the_table_with_its_task`,
`every_roles_sockets_are_counted_under_their_identity`,
`with_the_budget_off_a_real_socket_takes_no_permit` and, at `act`,
`at_act_a_device_over_its_number_holds_the_number_and_its_newest_socket_registers`: a
device opens one socket more than its number and says no hello, the oldest is dropped
with nothing written to it, the newest stays, and a hello on it registers. The fifth,
`at_act_the_upgrades_write_does_not_hold_a_socket_the_budget_ended`, pauses each
upgrade in front of its database write (`rc.token_exp_stamp_pause`, which no deployment
sets): the oldest is dropped, and its place given back, while that write is still out.

Two more hold what the budget at `act` does beside FR-22's hand-over, with the real daemon
in the same process (`crates/tests/src/agent_handover_tests.rs`). Until its hello a
replacement is one more waiting socket of its device.
`under_the_socket_budget_at_act_a_hand_over_ends_no_socket`: the replacement and the socket
at work are under a device's number, no socket ends, and the hand-over's record reads as it
does with the budget at its default.
`under_the_socket_budget_at_act_a_hand_over_past_the_number_ends_the_oldest_attempt`: with
as many attempts as the number already waiting, the replacement is one over it. The oldest
attempt is dropped with nothing written to it, the others still wait, and the daemon takes
its replacement with no dial of its own.

Nine more go through a person's real upgrade (FR-162 P2).
`a_persons_sockets_are_counted_by_their_pages_seats` and
`with_no_number_a_persons_seats_are_counted_at_act_and_none_ends` hold what a pod does
with no number for a person, as a deployment runs by default: at `act` too, every seat
is counted and none ends. Four hold `act` with a number: one page more than the ceiling
is let in and the idle seat open longest reads the line and the close frame, a page at the
ceiling dials again and no other page ends, a dial that names no page is answered 429 at
the ceiling, and with a mark on every seat the newest page is the one told. Two hold the
modules' marks through their real frames:
`at_act_the_seat_in_a_call_is_never_the_one_told` joins a call with `media:join` on the
seat open longest, and
`at_act_the_seat_with_a_remote_control_session_is_never_the_one_told` opens a session on
an enrolled device with `rc:session.request` there. In each, one page more tells the idle
seat after it and never that one, and once the call is left or the session is ended, that
seat is the one told. The ninth, `at_act_a_replaced_socket_in_a_call_stays_past_its_time`,
joins a call on a page that then dials again with its own name while its older socket stays
open: past the replaced socket's time, that socket still answers and the call is still on
it.

Four more go through a tunnel client's real upgrade at `act` (FR-162 P3).
`at_act_a_tunnel_client_over_its_number_has_its_oldest_waiting_socket_dropped_and_its_newest_opens`:
the socket that holds a session stays, the oldest socket with no work is dropped with
nothing written, and the newest opens its session.
`the_released_clients_dial_is_dropped_over_its_number_with_nothing_written` dials with the
released client's own dial (`roomler_cli::forward::dial`).
`a_clients_node_stays_in_its_peers_maps_when_another_socket_of_its_client_ends`: no delta
names the node of a client whose join was admitted while its other sockets come and go,
and the joined socket's own end is the node's leave.
`at_act_a_socket_whose_join_was_refused_is_the_oldest_waiting_one_and_the_newest_ends_it`:
a socket whose join the overlay refused `key_retired` still waits, the entry its join took
goes back, and the newest socket over the number ends it. On the relay,
`at_act_the_relays_registration_in_place_stays_while_sockets_with_no_frame_come_and_go`.

Seventeen unit tests hold the tunnel client's steps. Eleven drive a loop of the real steps
on loopback sockets (`tunnel_sockets_on_loopback`,
`crates/modules/network/src/tunnel/budget.rs`): a socket held between the read of its
open and the step that decides, and ended there, enters no session; over the number the
oldest socket with no work is dropped and the newest opens; a socket that holds a session
stays however many newer ones its client opens; the socket that joined keeps its overlay
entry when another socket of its client ends; the wait drops a socket with no work at
`act` only with its setting set; at `shadow`, at `off` and with the settings unset no
socket is ended; a socket whose join was refused still waits and is the one its number
ends; a refused join gives the entry back to the socket that joined; a socket carries
work once its join is admitted, and waits while the join runs; a socket the budget ended
while its join ran is dropped and its node left; and a refused join on the socket that
holds the entry leaves the entry as it is. One holds the entry's rules after a join on a
map of its own (`after_a_join_the_overlay_entry_goes_back_by_its_rules`). Five hold the
wait itself (`crates/modules/network/src/socket_wait.rs`). Three hold the relay socket's steps
(`relay_sockets_on_loopback`, `crates/modules/network/src/derp_budget.rs`): a socket held
between the read of its registration frame and the step that decides, and ended there,
writes no registration; the registration in place stays while sockets that send no frame
come and go, at the number and at their wait; and the kill switches end none.

Six unit tests drive the hello wait under a budget on a loopback socket
(`budgeted_hello_on_loopback`, `crates/modules/fleet/src/socket.rs:3074`): the oldest
waiting socket is dropped and the newest stays, at `shadow` every socket stays, a socket
whose hello is read is never the one ended, a socket told to end is dropped with its
hello already sent, and is counted, one whose first frame is no hello ends as the
budget's, and such a frame on a socket that is not ended is its caller's. Two more hold
the upgrade's wait: the end is heard while the work is out and the work goes on, and a
socket that is already ended starts none.

Nine unit tests hold the end of a person's socket by the budget (`serve`,
`crates/api/src/ws/handler.rs:456`, and `seat_end`, `:382`). A told page reads what its
connection had queued, then the line and the close frame, and its own close ends the
socket. A page that does not answer is dropped at the bound, the writer's end ends that
wait at once, and a dropped socket is written nothing. The seat's end is heard as told at
the ceiling and as dropped for a replaced socket past its time, and it is never heard
where seats are only counted, or by a socket with no permit. A replaced socket with a call
on it stays past its time, and is dropped once the call goes. A tenth test reads the page's
store (`ui/src/stores/ws.ts:26`, `:27`) and holds its line and its close code to the
constants this server writes.

The owners of the marks hold them in unit tests. The hub's six
(`crates/modules/fleet/src/hub/hold.rs:990`, `:1021`, `:1061`, `:1096`, `:1123`, `:1162`):
a requested session keeps its viewer's mark until it ends; the session's end, its viewer's
socket's end and its device's socket's end each take it, a duplicate request that joins
the live session leaves one mark, and a refused request keeps none; a rejoin moves the
mark to the connection that rejoined; a session kept for its device's claim keeps it, a
request on the same connection that replaces it takes it, and one on another connection
leaves it; and a request the hub refuses leaves its mark with the caller, while a session
that keeps it takes it out. The remote module's three
(`crates/modules/remote/src/seat.rs:112`, `:134`, `:160`): a seat the budget ended first
takes no session and a live one is marked, a relayed session's mark is kept until its
connection ends, and a mark kept after its connection's close goes at the next close,
while a keep for a connection whose sender has closed keeps nothing. The pod's table ends
a person's idle seat at `act` and none at
`shadow` (`at_act_the_pods_table_ends_a_persons_idle_seat_at_the_ceiling`,
`crates/api/src/state.rs:619`), and the table's own test holds the same with the hour's
`seats.level` (`a_persons_seats_go_as_far_as_the_tables_level_and_the_hour_says_it`,
`crates/core/src/ws/budget.rs:2744`).
The table keeps a replaced socket that carries a call past its time, wakes its task when
its last mark drops, and ends it then (`crates/core/src/ws/budget.rs:2315`, `:2349`).
Past the count of kept sockets it ends the oldest with no call on it, and the oldest of
them all when each carries one, and at `shadow` it counts and ends none (`:2384`,
`:2405`, `:2455`).
