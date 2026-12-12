# Tunnels — Concepts & Protocol

How a port on your laptop becomes any `host:port` an enrolled machine can reach.
This is the concepts/reference page; the step-by-step runbook is
[tunnel-install.md](tunnel-install.md), the 5-minute overview is
[agent-tunnel-architecture.md](agent-tunnel-architecture.md), and the L3 mesh the
tunnels increasingly ride on is [overlay-communication.md](overlay-communication.md).
*As of 0.3.0-rc.381.*

## Roles and flow types

```mermaid
flowchart LR
    subgraph client["Client side"]
        CLI["roomler CLI<br/>(standalone, TunnelClient JWT)"]
        DMN["roomlerd-embedded client<br/>(declared routes, agent JWT)"]
        DESK["roomler-desktop<br/>(Tunnels pane via LocalAPI)"]
    end

    subgraph server["roomler.ai"]
        POL["default-deny ACL policy<br/>+ tunnel_audit"]
    end

    subgraph exit["Exit side — any enrolled roomlerd"]
        ACC["acceptor: server-granted flow<br/>× agent-local forward_acl<br/>→ dial destination"]
    end

    CLI & DMN -->|"rc:tunnel.* over /ws"| POL -->|granted flows| ACC
    CLI <==>|"data plane: QUIC / WebRTC DC"| ACC
```

| Flow type | What it does |
|---|---|
| **TCP forward** | `roomler forward --agent <name> --local 127.0.0.1:5432 --remote db:5432` — a local listener whose connections come out of the chosen agent |
| **SOCKS5 (single agent)** | `roomler socks5 --agent <name> --local 127.0.0.1:1080` — RFC 1928 proxy exiting through one agent. CONNECT **and UDP ASSOCIATE** are supported (one UDP flow per destination, idle-reaped); BIND is not |
| **SOCKS5 mesh** | `roomler socks5 --local …` (no `--agent`) — one proxy for the whole tenant: address an agent *by name or id as the SOCKS hostname*, and LAN-IP targets route by longest-prefix match against the subnets agents advertise |
| **Declared routes** | `[[tunnel_routes]]` in the daemon config — `roomlerd` supervises the listeners itself, restart-safe, managed via `roomler route add/rm/ls/enable/disable` or the desktop app |
| **Overlay netstack SOCKS** | a loopback SOCKS5 front into the WireGuard mesh itself (peer names / MagicDNS / overlay IPs, TCP + UDP) — no OS TUN device required |

Declared routes live in a supervisor with explicit state — a revoked or
cross-tenant route parks as `failed` and never hammers the server:

```mermaid
stateDiagram-v2
    [*] --> Pending: roomlerd start / route add
    Disabled --> Pending: enable
    Pending --> Active: flow created
    Pending --> Backoff: create failed (retryable)
    Backoff --> Pending: next retry (backoff)
    Active --> Pending: flow lost / WS reconnect
    Pending --> Failed: revoked / cross-tenant (terminal)
    Active --> Disabled: disable
    Failed --> Pending: operator re-enable
```

### One writer owns the route-to-flow map (#1035)

The route reconciler holds two maps: the **declared** routes (`[[tunnel_routes]]`, what
the operator asked for) and the **runtime** map from each route id to its hub flow
(`Pending`, `Live { flow }`, `Failed`). Until #1035 the LocalAPI verbs and the reconcile
pass both wrote the runtime map, each after an `.await` and without reading it again. In
the field (agent 0.4.189, a Windows host with a SOCKS5 route), a pass that ran inside
`route enable`'s config save created the route's flow, and the verb then wrote a fresh
`Pending` over that `Live`. The hub kept the flow and its port, nothing pointed back to
it, and every later create read `backoff … os error 10048` until the daemon restarted.

| Who | Writes | Where |
|---|---|---|
| a verb (`add`, `replace`, `remove`, `set_enabled`) | the **declared** side only: the route list, and the route's **generation**, which every change to the route bumps. There is one counter for every route, so a removed and re-added id never reuses a generation. The verb saves the config, kicks the task, and answers after the pass that applies its change, waiting at most 5 s (`APPLY_WAIT`). So `route rm` still answers with the flow gone, and `route add` with the flow made or its create failure recorded | [`route_reconciler.rs:768`](../agents/roomlerd/src/tunnel/route_reconciler.rs) `add` · `:838` `replace` · `:899` `remove` · `:938` `set_enabled` · `:988` `await_applied` |
| the reconcile task | the **runtime** map, alone. `spawn` starts one task, and a second call starts nothing. Debug builds assert that two passes never overlap | [`route_reconciler.rs:298`](../agents/roomlerd/src/tunnel/route_reconciler.rs) `spawn` · `:371` `reconcile_pass` |

A pass, in order:

1. **Entries.** A route that is gone or disabled loses its entry and its flow. An entry
   that an older generation of its route wrote starts over, unless it holds a live flow
   built from exactly the descriptor the route declares now. So `route enable` on a live
   route keeps its flow, an enable still clears a terminal `failed` or a create backoff,
   and a replace never keeps the old descriptor's flow.
2. **Lost flows** (`adopt_or_stop_lost_flows`,
   [`route_reconciler.rs:613`](../agents/roomlerd/src/tunnel/route_reconciler.rs)). A hub
   flow tagged for a route whose entry does not hold it is **adopted** when its route is
   enabled, declares exactly the flow's descriptor and has no live flow of its own. In
   every other case it is **stopped**. Flows are read oldest first, so of two lost flows
   for one route, the one adopted is the one likelier to hold the port. An ad-hoc flow
   (`roomler forward`, `roomler socks5`) carries no tag and is never touched.
3. **Creates.** A create commits only when its route still declares exactly the
   descriptor the flow was built from. Otherwise a disable or a replace landed inside the
   create's await, and the pass stops the flow it just made. A create on a port that a
   flow was stopped on less than 2 s ago (`PORT_RELEASE_WAIT`) first waits for the port to
   bind, polling every 10 ms for at most those 2 s (`wait_for_port`,
   [`route_reconciler.rs:1165`](../agents/roomlerd/src/tunnel/route_reconciler.rs)). A
   stopped flow frees its port only once the runtime has dropped its task and then its
   listener's accept task, and a pass, or the next one when a kick landed during a pass,
   runs on with no yield between. Without the wait, a replace that keeps the local port
   (an edit of the route's target) found its own old listener and read
   `backoff … 10048` until the next tick. Past the 2 s the create runs anyway and fails as
   it would have: `backoff`, healing once the port frees.

Every flow a pass stops goes through `kill_flow` (`stop_flow`,
[`route_reconciler.rs:665`](../agents/roomlerd/src/tunnel/route_reconciler.rs)), which
tells the server the session id
([#1754](#%EF%B8%8F-every-client-path-that-ends-a-session-must-tell-the-exit-agent-1754)), so the
session's TURN allocation and data channel go with the flow.

**How a flow names its route.** Each flow a pass creates carries a `RouteTag` in the
hub's per-flow record: the descriptor it was built from and the route's generation at
the time ([`client_mgr.rs:276`](../agents/roomlerd/src/tunnel/client_mgr.rs), set by
`create_route_flow` `:1020`, read back by `flow_routes` `:1044`). The tag is not on the
wire: `roomler flows` and `route ls` read as before.

**What the port-holder line says.** Once a route has been refused its port for two
minutes, the log line `route still cannot bind its local port` names the holder
([`port_holder.rs:154`](../agents/roomlerd/src/tunnel/port_holder.rs) `describe_flow`).
When the holder is this daemon, the line names the tunnel flow on the port and what it is
to the routes: a flow its route lost (the next pass adopts or stops it), another enabled
route's serving flow (two enabled routes declare the port), or an ad-hoc flow, which
`roomler kill fl-N` stops. Before, it read "a listener no flow owns", which misnamed
#1035's shape: a flow did own the listener, and its route had lost the flow.

```mermaid
sequenceDiagram
    participant V as route enable (verb)
    participant D as declared routes
    participant P as reconcile pass
    participant H as tunnel hub

    V->>D: enabled = true, generation bumped
    V->>V: config save (0.7 to 1.5 s under the config lock)
    P->>D: snapshot: enabled, generation g
    P->>H: create the route's flow, tagged with its descriptor and g
    H-->>P: fl-N, bound on the port
    P->>P: entry = Live fl-N at g
    Note over V,P: before the fix the verb now wrote a fresh Pending over Live fl-N, and fl-N was lost
    V->>V: save done, kick the task, wait for the pass that applied g
    P-->>V: applied g
    Note over P,H: every later pass keeps Live fl-N, and adopts or stops any tagged flow no entry holds
```

Locked by lib tests in `route_reconciler.rs`, each shown red before the code it locks:

| Test | What it locks |
|---|---|
| `a_reenable_that_a_pass_overtakes_keeps_the_passs_flow` | the field case: a pass inside `route enable`'s config save leaves the route on that pass's flow, with no second create |
| `an_enable_of_a_live_route_keeps_its_flow` | an enable of a route that is already live keeps its flow |
| `a_disable_inside_a_create_leaves_no_flow` | a disable inside a create's await: no flow, and no `Live` entry, for the disabled route |
| `a_replace_inside_a_create_keeps_only_the_new_descriptors_flow` | a replace inside a create's await: one flow, the new descriptor's |
| `a_lost_flow_of_a_removed_route_is_stopped`, `a_lost_flow_of_a_disabled_route_is_stopped` | a lost flow of a route since removed or disabled is stopped on the next pass |
| `a_lost_flow_matching_its_route_is_adopted` | a lost flow built from exactly the declared descriptor is adopted: no second create, no 10048 |
| `a_lost_flow_of_an_older_descriptor_is_stopped_not_adopted` | a lost flow of an older descriptor is stopped, and the route ends on one flow for its new shape |
| `the_port_holder_line_names_the_lost_flow_and_its_route`, `the_port_holder_line_names_a_serving_or_an_ad_hoc_flow` | the port-holder line names the flow on the port and what it is to the routes |
| `a_verb_answers_after_the_pass_that_applies_it` | with the reconcile task running, `add`, `replace`, `set_enabled` and `remove` each answer after the pass that applies them |
| `a_replace_that_keeps_the_port_moves_the_route_in_one_pass` | a replace that keeps the local port moves the route onto the new descriptor's flow in one pass, with no backoff |
| `the_pass_after_one_that_stopped_a_flow_waits_for_its_port_too` | a pass that starts at once after one that stopped a flow, with no yield between, still waits for that flow's port |

## Data-plane transports

Signalling always rides the control WebSocket (`rc:tunnel.*`,
[real-time.md](real-time.md)). The server relays a device's exit-side frames (flow
accepts, rejects and closes, the SDP answer, ICE, QUIC-ready, terminate) to a
session's client only for the sessions that device serves as their exit: every arm
of `relay_tunnel_msg_from_agent` (`crates/modules/network/src/agent_arms.rs:481`)
asks `serves_as_exit` (`:395`) first, and a frame for a session another device
serves is dropped and counted (`:447`).

Flow bytes ride one of the negotiated transports:

| Transport | Wire | Properties |
|---|---|---|
| `quic-v1` (preferred) | quinn; one bidirectional stream per flow | Ephemeral self-signed certs, **SHA-256 fingerprint pinned over signalling** (no CA); low overhead, stream-multiplexed |
| `webrtc-dc-v1` (fallback) | SCTP DataChannel pool with 4-byte flow-mux framing | `bufferedAmountLow` backpressure; the native⇄native SCTP window is raised to 8 MiB (vendored fork) so throughput stays link-bound at high BDP |

QUIC climbs a relay ladder — each side picks its tier independently, so one
NAT-ed side doesn't drag both onto a relay:

```mermaid
flowchart TB
    T1["Tier 1 — direct host candidates<br/>(UDP, hole-punchable)"] -->|blocked| T2["Tier 2 — QUIC over TURN/UDP<br/>(coturn relay)"]
    T2 -->|"UDP blocked entirely"| T3["Tier 3 — QUIC over TURNS/TCP :443<br/>(TLS; vendored webrtc-ice fork)"]
```

Two force-multipliers:

- **Loopback TURN host**: every agent runs an in-process TURN server on loopback
  + its overlay IP (coturn-REST-shaped ephemeral creds). A viewer or client on
  the same machine/LAN gets a "relayed" path with zero WAN round-trip — which is
  why relayed-but-local flows are exempt from the relay bitrate caps.
- **Overlay as carrier**: when both nodes are in the mesh, tunnel flows can ride
  the WireGuard data plane (`wireguard-v1` capability) instead of building their
  own P2P session.

Feature negotiation is version-gated (`agent_supports_quic` / `…_overlay`), so
mixed-version fleets degrade to the transports both ends speak.

### A `webrtc-dc-v1` flow is held on every channel before its request leaves (#4822)

On `webrtc-dc-v1` each flow rides one DataChannel of the session's pool, and each
channel's [`FlowDemux`](../crates/tunnel-core/src/forward.rs) hands a frame to the
flow its 4-byte `flow_id` names. A frame for a flow the demux does not hold is
dropped (`forward.rs:403-409`). The exit registers a flow on its channel
(`flow_id % pool_size`, [`acceptor.rs:218`](../agents/roomlerd/src/tunnel/acceptor.rs)),
sends `rc:tunnel.tcp.accept` over its control WebSocket (`:242`) and starts pumping
the target's bytes over that channel at once. The accept reaches the client through
the server, two WebSocket hops; the bytes take one data channel. Until #4822 the
client registered the flow only once the accept arrived, so a target that speaks
first (a greeting, a banner, a refusal line) could lose its first bytes: the app
read a stream with its head cut off, and nothing reported it.

**The rule: on `webrtc-dc-v1` the client holds a flow on every channel of the pool
from before its `rc:tunnel.tcp.request` leaves** ([`PendingFlow::register`](../crates/tunnel-core/src/driver.rs)
`driver.rs:1499`, called at `:1338` in `handle_local_connection`). What the target
sends before the accept arrives waits in the flow's mailbox on the channel it rode,
in order, and the app reads it first. The accept keeps the channel it names; every
other channel lets the flow go.

```mermaid
sequenceDiagram
    participant App as local app
    participant C as client (carrier)
    participant S as server
    participant E as exit
    participant T as target

    App->>C: connect
    C->>C: hold the flow on every channel of the pool (PendingFlow::register)
    C->>S: rc:tunnel.tcp.request {flow_id}
    S->>E: rc:tunnel.tcp.forward
    E->>T: dial
    E->>E: register on channel k = flow_id mod pool_size
    E->>S: rc:tunnel.tcp.accept {dc_index: k}
    T-->>E: first bytes (a banner)
    E-->>C: frame on channel k, held in the flow's mailbox
    S->>C: rc:tunnel.tcp.accept {dc_index: k}
    C->>C: keep channel k, let the others go (PendingFlow::accept)
    C-->>App: the first bytes, then the rest, in order
```

| How the request ends | What the held channels do | Where |
|---|---|---|
| accepted, `dc_index` in the pool | the named channel keeps the flow and what it holds; every other channel unregisters, and what reached it is read out | [`PendingFlow::accept`](../crates/tunnel-core/src/driver.rs) `driver.rs:1519`, called at `:1414` |
| accepted, but bytes reached a channel the accept does not name (only a broken exit sends them) | the flow fails with a warning, and the app's connection closes with nothing delivered: the bytes' order is lost, and a stream with a hole in it is worse than none | `PendingFlow::accept` `:1519` |
| accepted, `dc_index` out of the pool | every channel unregisters, and the flow fails, as before | `PendingFlow::accept` `:1519` |
| refused, timed out (`FLOW_OPEN_TIMEOUT`, 10 s), its reply dropped, or the request not sent | every channel unregisters, and what they held goes with their mailboxes | `PendingFlow::release` `:1563`, called at `:1360`, `:1372`, `:1377`, `:1401` |
| the pending flow dropped on any other path | a task unregisters every channel | `impl Drop for PendingFlow` `:1570` |

What is held is bounded as any flow's mailbox is: `FLOW_INBOX_CAP` (4096) messages
a channel (`forward.rs:87`), and the demux's `on_message` awaits a full one, so
backpressure works as it does for a running flow. It is held only until the request
ends, at most `FLOW_OPEN_TIMEOUT`. Today's exit fills only the channel it names.

- **Every channel, not only the exit's.** The client does not depend on the exit's
  channel rule, so an older exit gets the fix with a newer client, and an accept never
  names a channel the flow is not held on.
- **Never on a draining carrier.** The registration runs inside the connection's
  carried task, which the carrier counts in flight before the task starts
  ([`Carrier::carry`](../crates/tunnel-core/src/driver.rs) `driver.rs:614`, `InFlight`
  at `:619`), and a connection is carried under the flow listener's slot lock, which a
  promotion swaps under (#1816, [`offer`](../crates/tunnel-core/src/flow_listener.rs)
  `flow_listener.rs:197`). So a carrier that is draining
  (§"Re-upgrade: probe → promote → drain") gets no new flow, and the flows it holds
  are counted until they end.
- **The exit and the QUIC transports are unchanged.** `quic-v1` and `quic-derp-v1`
  open a stream per flow. UDP over the data channel needs no hold: its target cannot
  send before the client's first datagram, which leaves after the accept and the
  registration.

Locked by lib tests in `driver::tests` (`crates/tunnel-core/src/driver.rs`), which
drive a real client carrier and play the exit by hand on the other end of its DC
pool. A witness frame on the same ordered channel proves that a frame has been
through the client's demux before the accept is sent, so the cells make the order
without a timer. All but the two companions fail on the code before the fix:

| Test | What it locks |
|---|---|
| `a_targets_first_bytes_reach_the_app_when_they_arrive_before_the_accept` | the issue's cell: the first line is through the client's demux before the accept, and the app reads it, then the later line, then the end |
| `a_targets_line_and_end_reach_the_app_when_both_arrive_before_the_accept` | a line and the half-close, both before the accept: the app reads the line, then the end |
| `a_targets_bytes_after_the_accept_reach_the_app_as_before` | companion: the accept first, then the bytes, delivered as before |
| `a_frame_for_a_closed_flow_is_dropped_and_reaches_no_later_flow` | companion: a frame for a flow the client closed and unregistered is still dropped, and the next flow never reads it |
| `a_targets_first_bytes_reach_the_app_on_whatever_channel_the_accept_names` | an exit that names another channel than `flow_id % pool_size`: the first bytes still reach the app |
| `a_flow_whose_bytes_reach_a_channel_its_accept_does_not_name_fails` | bytes on a channel the accept does not name fail the flow: nothing delivered, the connection ends, no channel holds it |
| `a_request_that_ends_without_its_accept_leaves_no_registration_and_no_bytes` | a refusal, a lost reply and a timeout each leave no channel holding the flow, and the held bytes reach nobody |

### ⚠️ A WebRTC peer MUST be `close()`d — dropping it frees NOTHING

Fixed 2026-08-22. An `RTCPeerConnection`'s UDP sockets — one host candidate per
local address, plus webrtc-ice's mDNS listener on `0.0.0.0:5353` — are owned by
**tasks the ICE agent spawned**, not by the struct, so an `Arc` drop leaves every
one of them live.

`tunnel_core::transport::webrtc_dc::TunnelPeer` had no `close()` and no `Drop`,
and `run_tunnel_session` has many `?` early returns, so **every failed tunnel
session leaked its whole socket set**.

Measured on devbox: `roomlerd` held **15,446 UDP sockets after 12 h** (10,367 on
`:5353`) — the entire 16,384-port ephemeral range. Every socket allocation on the
**host** then failed `WSAENOBUFS`/10055 and **the whole machine lost DNS**, while
`ping 1.1.1.1` stayed at 3 ms.

⚠️ **That signature — names unresolvable, IPs fine, `nslookup` "No response" even
from a reachable server — is a socket-exhaustion tell, not a DNS-server problem.**
Check this first:

```bash
netstat -ano -p UDP | awk '{print $NF}' | sort | uniq -c | sort -rn | head
```

⚠️ It also masquerades as flaky tests: the QUIC/relay-probe loopback tests fail
with the same 10055 when the host is starved.

The fix is an explicit `close()` plus a `Drop` net that spawns it, mirroring
`AgentPeer`. mDNS is additionally `Disabled` in the tunnel `SettingEngine` — it is
a browser privacy feature, both ends here are ours, and `MulticastDnsMode`
defaults to `QueryOnly`, which still binds 5353.

**The amplifier is fixed alongside**: the flow supervisor reset its retry ladder
on *any* clean session end, so a flow that opened and died on arrival span hammered
at the 1 s floor forever. A reset now requires `SESSION_RAN_THRESHOLD` (30 s) of
actual uptime — the condition the code comment already assumed.

### ⚠️ The same trap, a second time: the TURN client (FR-48)

Fixed in `agent-v0.4.100` ([#1556](https://github.com/gjovanov/roomler-ai/pull/1556),
[FR-48](fr/FR-48-roomlerd-ice-socket-leak.md)). Every overlay node leaked **~9 UDP
sockets an hour**, never reclaimed within a daemon's life, and it was the rule above
in a different crate.

`turn::Client` has **no `Drop` anywhere**. `listen()` spawns a read loop that owns a
clone of the underlay socket's `Arc`, and that loop exits only when `close_notify` is
cancelled — which only `Client::close()` does. So dropping the client, or the
`TurnRelayConn` wrapping it, freed nothing; the comment on that field claimed
*"dropping it closes the allocation on coturn"*, and the claim was the leak.

⚠️ **The dominant path was cancellation, not an error return.** Every caller wraps an
allocation in `tokio::time::timeout`, so on a node that cannot reach coturn the usual
outcome is not an `Err` a `?` could catch — it is the whole future being **dropped**
mid-`allocate()`. A fix that closed only on the error paths would pass a happy-path
test and leak exactly the case that happens in the field.

```mermaid
sequenceDiagram
    participant C as caller
    participant A as allocate_turn_relay_from
    participant T as listen() read-loop task
    participant S as underlay UDP socket

    C->>A: timeout(UDP_ALLOC_TIMEOUT, …)
    A->>S: bind (Arc #35;1)
    A->>T: listen() spawns — takes Arc #35;2
    Note over A: guard armed HERE, before listen()
    C--xA: timeout fires → the future is DROPPED
    alt before #35;1556
        Note over T,S: task still holds Arc #35;2 → socket bound forever
    else after #35;1556
        A->>T: ClientCloseGuard::drop spawns close()
        T-->>S: close_notify cancelled → task exits → Arc #35;2 dropped → socket freed
    end
```

The fix is `ClientCloseGuard`, armed **before** `listen()` — the call that spawns the
task holding the `Arc` — so cancellation, `?` and panic all close; `disarm()` hands the
client to `TurnRelayConn`, whose own `Drop` spawns the close when a live connection
goes away. Both allocators are covered: UDP, and TURNS/TCP, where the stranded
resource is a TLS connection and its task, invisible to `ss -uanp` — the same bug.

**Measured after the fix** — an hourly census over 24 h on four fleet hosts, counting only
the daemon's own pid. The "after" column is the longest single daemon lifetime:

| host | before (`0.4.99`) | after (`0.4.100`, 20.0 h) |
|---|---|---|
| jupiter | 134 sockets @ 14.5 h ≈ **9.2/h** | 5 → 5, **0.000/h** |
| zeus | 300 @ 38 h | 5 → 5, **0.000/h** |
| mars | 1269 @ 288 h | 6 → 6, **0.000/h** |
| asahi | 849 @ 292 h | 5 → 5, **0.000/h** |

At the old rate, 20 hours would have added ~180 sockets per host; no host exceeded 7 at any
sample in the full 24 h. The lifetime is 20 h rather than 24 because an unrelated release
auto-updated the fleet mid-window and restarted every daemon — it carried the fix too, and
stayed flat.

#### What made it hard to find — each worth keeping

- ⚠️ **It was eliminated early by counting the wrong event.** "TURN re-allocation"
  was ruled out at 4 events/day against ~11 sockets per 2 h — but that counted
  *successful* re-allocations. The leak came from *cancelled* attempts, which never
  register as one.
- ⚠️ **A snapshot of a long-uptime host is worthless.** The count resets on every
  control-WS reconnect, so a daemon up for 175 h can show 58 sockets while leaking at
  the full rate. Only growth measured **within one daemon lifetime** means anything —
  and one host's uptime ran 175 → 200 h *without* restarting while its count reset
  twice, which is how that was proven.
- ⚠️ **The leak had a period.** Sockets arrived in pairs ~60 s apart every ~20 minutes.
  A 14-minute uprobe window cannot observe a 20-minute period, and one suspect was
  "eliminated" by exactly that. Measure the period before trusting an elimination.
- ⚠️ **`bpftrace` on `comm == "roomlerd"` sees almost nothing.** The daemon runs ~19
  threads named `tokio-rt-worker` and one named `roomlerd`; `comm` is per-thread and
  every socket call happens on a worker. Filter on `pid`.
- 🔑 **`ustack` cannot unwind this binary** (no frame pointers — the frame above
  `__GI_socket` resolves into `[heap]`), **but at function entry the return address is
  at `[rsp]`**, so a uprobe plus one dereference names the caller with no unwinding at
  all. Chaining that walked the stack one reliable level per probe:
  `socket() ← mio::UdpSocket::bind ← tokio::UdpSocket::bind_addr ←
  tunnel_core::transport::relay::allocate_turn_relay_from`.
- ⚠️ **A socket census must count only the daemon's own pid.** A host can run a second
  `roomlerd` inside a container; `pgrep -x roomlerd | head -1` returns whichever comes
  first, and a bare `grep -c roomlerd` sums both. Ask systemd for `MainPID`.

### ⚠️ The same trap, a third time: a closed ICE agent kept by its mDNS resolution (#1740)

Fixed in the vendored `webrtc-ice` ([#1740](https://github.com/gjovanov/roomler-ai/issues/1740)).
Here the peer **was** `close()`d, and the close did run to the end. It still freed
nothing below the ICE agent.

A browser hides its LAN host candidates behind `<uuid>.local` names. `roomlerd`'s
`mdns_resolve` asks the OS resolver first. When that gets no answer within 750 ms, which
is the normal case for a browser that is not on the agent's LAN, the candidate goes
unmodified to webrtc-ice. webrtc-ice resolves it itself: a task that asks `224.0.0.251`
**once a second until someone answers**. The query has no deadline and never notices the
agent closing, and the task held a strong `Arc` of the agent's internals. So every
ended session left its ICE agent alive for the life of the daemon, together with every
UDP socket its candidates owned, the mDNS socket, and the query itself.

```mermaid
sequenceDiagram
    participant B as browser (controller)
    participant R as roomlerd mdns_resolve
    participant A as webrtc-ice agent
    participant Q as resolution task
    participant M as mDNS socket :5353

    B->>R: host candidate <uuid>.local
    R->>R: OS resolver, 750 ms: no answer (browser off this LAN)
    R->>A: add_remote_candidate (unmodified)
    A->>Q: spawn: holds the agent's internals + the mDNS conn
    loop every 1 s until answered
        Q->>M: QM query <uuid>.local
    end
    Note over A: session ends: pc.close() → agent.close()
    alt before #35;1740
        Note over Q: never answered, never told: asks forever,<br/>and the closed agent keeps every socket bound
    else after #35;1740
        A-->>Q: close() raises `closed` (a watch) → the task returns
        Note over A: agent, candidates, sockets freed
    end
```

The fix, in the vendored crate (`crates/vendored/webrtc-ice.patch`), is to race the
resolution against the agent's close. The task now holds the agent only weakly, which
is what pion does when it closes the agent's mDNS conn. The same patch also closes a
narrower door: a candidate whose gathering finished **after** `close()` (a late STUN or
TURN answer). It was started and kept, and its receive loop held the agent. Now it is
closed on arrival. Both are locked by `agents/roomlerd/src/ice_lifetime_tests.rs`, which
counts the tasks alive on a runtime of its own. Without the patch, a closed agent
leaves one behind in each test; with it, none. CI runs them in its Linux lib-test
lane, where a host that cannot open the mDNS socket fails the mDNS test instead of
passing it vacuously. They also pass natively on Windows, where the mDNS socket opens
too, so Windows hosts had the leak as well.

**Measured** on a vmtest Ubuntu root daemon with the #1730 drop harness (the production
viewer's container SIGKILLed once it streams): three ended sessions on each build, same
guest, same harness. The "before" build is master with #1739, i.e. what the next release
would have shipped without this fix.

| | UDP sockets | on `:5353` | mDNS queries in 10 s | ctx switches/s |
|---|---|---|---|---|
| before, no session yet | 3 | 0 | 1 (not the daemon's) | 13.5 |
| before, after 3 ended sessions | **54**, +17 each | **3**, +1 each | **61**, +20 each | 27.1, ≈ +4.5 each |
| after, no session yet | 3 | 0 | 1 | 11.3 |
| after, after 3 ended sessions | **3** | **0** | **1** | 11.4 once idle |

The "before" rows are what every ended session cost, cumulatively, until the daemon
restarted, which in practice means until the next update. At this guest's 17 sockets a
session, Windows' default 16,384-port ephemeral range would last about a thousand
sessions, the same exhaustion as the 08-22 note above. (The per-session count depends on
the host's interfaces. It was measured on this guest, not on a Windows host.)

The signature, one line on the host: the daemon asking, once a second, for the same
`<uuid>.local` names, names that belong to sessions which ended long ago.

```bash
sudo timeout 10 tcpdump -ni any 'udp dst port 5353' | grep -oE '[0-9a-f-]{36}\.local' | sort | uniq -c
```

#### What made it hard to find

- ⚠️ **The peer's own objects were all freed**, and that made "the session leaked"
  look disproven. Weak probes on the `RTCPeerConnection` and on its SCTP and DTLS
  transports all read 0 ten seconds after the close. The leak was one level down,
  in an ICE agent that nothing in the peer referenced any more.
- ⚠️ **The noise at every close looked like the evidence.** Each session end logs
  `Failed to close candidate … the agent is closed`. Those are the *browser's*
  candidates: they were never started and never had a socket.
- 🔑 **The task dump named no crate at all.** Release inlining left only the leaf
  shape: one task per unanswered name, `PollFn → {Sleep, mpsc::recv, mpsc::recv}`.
  That is exactly `webrtc_mdns::DnsConn::query`'s loop, and the `tcpdump` above
  confirmed it: four names, ten queries each, two sessions after they ended.
- ⚠️ **It was filed as a per-*drop* residue, but nothing about it is specific to a
  drop.** The drop harness was simply the only thing measuring it. The unit test
  closes an agent that never had a session at all.

The same investigation found the control channel owning itself: its `on_message`
closure held a strong clone of the channel it is stored in, so a session's control
channel, and everything its handler captures, was never freed. It now holds a `Weak`.

### ⚠️ The same trap, a fourth time: a close that never reaches the ICE agent (#3716)

Fixed in the vendored `webrtc`, `webrtc-sctp` and `webrtc-ice`, with a net in the agent
([#3716](https://github.com/gjovanov/roomler-ai/issues/3716)). Here the peer **was**
`close()`d, but the close stopped partway and was then dropped. Everything it had not
reached yet stayed alive until the daemon exited.

The agent waits for a peer's close at most `PEER_CLOSE_BUDGET` (5 s,
`agents/roomlerd/src/signaling.rs:211`), through `close_within_budget`
(`signaling.rs:318`, #1738). `RTCPeerConnection::close` marks the peer closed at its first
step, so a later close returns at once. Before #3716 a close that overran was dropped
where it stood: the ICE agent, every socket and the SCTP association it had not reached
lived on.

**Field:** 17 UDP sockets per ended session on a Linux system install after a 15 s network
drop, on every build back to 0.4.213. On Windows, a UDP socket and four TCP sockets (one per
TURNS relay) after the viewer's tab closed on a `tcp-turn` session. In both cases the
association went on retransmitting into the dead link once a minute
(`failed to write packets on net_conn … SCTP retransmits (N in this run)`).

**The stall:** a session's video rides a data channel, written by a send task of its own. When
the path dies, no SACK comes back, SCTP's 128 KiB send queue fills, and the send task parks in
flow control. The peer's close then waited behind it, before the SCTP stop
(`crates/vendored/webrtc/src/peer_connection/mod.rs:1969-1977`), and never got any further.

```mermaid
sequenceDiagram
    participant W as video send task
    participant D as RTCDataChannel
    participant Q as SCTP pending queue
    participant C as RTCPeerConnection::close

    Note over W,Q: the path dies: no SACK, the 128 KiB queue fills
    W->>D: send(): took the slot lock for the whole write
    D->>Q: append(): holds semaphore_lock, waits for permits forever
    C->>D: step 3, close(): waits for the slot lock (this channel)
    C->>Q: or Stream::shutdown → push(EOS): waits for semaphore_lock (any channel)
    Note over C: never reaches step 4 (SCTP stop), so nothing lets the writer go
    Note over C: budget: dropped. ICE agent, sockets, association: alive for good
```

Three links had to break, one in each place that owned it:

| Where | Change | Anchor |
|---|---|---|
| `webrtc` | `send`/`send_text` take the channel out of its slot instead of holding the slot's lock across the write. They take turns on a `send_lock` of their own, which `close()` and `buffered_amount()` never take: the slot lock was the only thing ordering a channel's writes, and two at once shared a stream sequence number or split a message | `crates/vendored/webrtc/src/data_channel/mod.rs:378`, `:89` |
| `webrtc-sctp` | a stream's reset (the EOS a channel's close queues) is queued at once if no writer is parked in flow control, otherwise right after it, on a task. The close goes on either way. A write holds its stream's `write_turn` from its shutdown check until its chunks are queued, and the reset waits for that turn too, so it never goes ahead of a write the check let through | `crates/vendored/webrtc-sctp/src/stream/mod.rs:584`, `:324`, `queue/pending_queue.rs:261` |
| `webrtc-sctp` | the association's close closes the pending queue's semaphore, which lets every parked writer go with an error instead of waiting forever | `src/association/association_internal.rs:284`, `queue/pending_queue.rs:254` |

#1856's comment expected a transport that is really gone to fail the association's `recv`.
Nothing below SCTP ever fails it on a dead path, because the ICE agent's conn ends only when
the agent is closed. So it is the peer's close that ends the association, and that close
can no longer stall before it.

**The Mac's stall point** is a different one. A supervised Mac overran about 1 close in 15 to 26
plain sessions on a healthy network, on every build. Its DTLS stop was reached, and it waited
in the ICE agent's candidate sweep. That was not reproduced here. Its two suspects are closed
off in `crates/vendored/webrtc-ice/src/agent/agent_internal.rs`:

- `add_candidate` closed a late or duplicate candidate while holding `local_candidates`, the
  lock the sweep takes (`:585`).
- `delete_all_candidates` closed the local candidates one at a time under that lock, so one
  close that waits on the network (a relay's TURN client) held the agent's close, and every
  other socket with it (`:709`).

Now no candidate is closed under the lock. Each local candidate closes on a task of its own,
and one still closing after 5 s is named in a `closing candidate … is taking over 5s` warning.
That line names the ICE role and the candidate, not the session, which the ICE agent never
learns. A remote-desktop session logs each of its local candidates with the session
(`ICE: gathered local candidate`, `agents/roomlerd/src/carrier_rank.rs:76`), and the candidate's
address and port join the two lines.

**The net under the rest:** `AgentPeer::close` and `TunnelPeer::close` run `pc.close()` through
`agents/roomlerd/src/peer_close.rs:84`, on a task of its own, bounded by
`PEER_CLOSE_CEILING` (60 s, `:28`). The caller still waits at most the 5 s budget. A close
past the budget now goes on to its end, and logs `peer close finished in the background, past
its budget` (or, at the ceiling, `peer close did not finish within its ceiling`). The overrun
line now reads `peer close overran its budget — it goes on in the background (#3716)`. A close
that panicked logs `peer close panicked` with its session and the panic from its own task, so
the line comes even after the caller stopped waiting, and a caller still waiting gets an error,
not a clean close.

**The ceiling is spent in steps (#4593).** `within_steps`
(`agents/roomlerd/src/peer_close.rs:54`) gives a close its 60 s one second at a time
(`CEILING_STEP`, `:31`), on one tokio timer a step. One timer over the whole ceiling had run
out at the first poll after a sleep, because on Windows the monotonic clock counts the sleep
(#3530). A close the suspend caught was cut at the wake unless it finished in that very poll,
however little of its ceiling it had used, and what it had not reached stayed alive. Spent in
steps, a sleep costs the one step it landed in: that timer has run out at the wake, and the
next one starts from the clock as it reads then. No clock of the OS's own is read, so the same
holds for a hibernate, a paused VM and a frozen process, and on every OS. A close that never
ends is still let go after 60 steps. `peer close finished in the background` carries `took_ms`,
which is by the clock, and `steps`, which is what the close was given: hours of `took_ms`
beside a few `steps` is a sleep that fell inside the close. The ceiling line carries `took_ms`
beside its `ceiling_ms`.

Its cells are in the module itself (`mod tests`, `:154`), under tokio's paused clock, where a
sleep is one jump of the clock with nothing run in between.
`a_peer_close_under_way_at_a_sleep_goes_on_at_the_wake` (`:268`) drives the peer's close
(`close_with`, `:93`) across a three-hour jump and finds it still there; on one timer it is cut
at the jump. `sleeps_do_not_lift_the_ceiling` (`:227`) counts sixty steps across two eight-hour
jumps, and `a_peer_close_that_never_ends_is_let_go_at_its_ceiling` (`:298`) reads 60 s exactly.

**Tests** (`agents/roomlerd/src/peer_close_tests.rs`, two plain webrtc-rs peers on a vnet,
black-box: close time, the parked writer, packets on the wire, the agent's tasks alive on a
runtime of its own, what the receiver gets):

| Test | Holds | Before the fix |
|---|---|---|
| `a_dead_path_under_a_data_channel_writer_does_not_stall_the_close` (`:358`) | the wire is cut under a 16 KiB-message writer, then the agent's close runs inline under the budget: it ends within 2 s, lets the writer go, leaves no task, and from 250 ms after it (`IN_FLIGHT`, `:77`) sends nothing for 2 s | took 5.01 s, `stuck at data channel closing, sctp connected, dtls connected, ice disconnected` |
| `a_healthy_close_still_takes_milliseconds` (`:426`) | the same close with the path alive | passes, 1 ms here |
| `a_close_its_caller_stopped_waiting_for_still_finishes` (`:522`) | the caller polls `peer_close::close` once and drops it while the close is held at its first step, then lets the close go on; nothing is left | an inline close cut the same way leaves 14 tasks alive, in 10 runs of 10 |
| `many_writers_share_one_ordered_channel` (`:652`) | eight writers send 60 messages each at once on one ordered channel to a webrtc-rs receiver, every other one big enough to fragment: every message arrives whole, once, and in its writer's order | with the slot lock taken off `send` and nothing in its place, 1 of 480 arrived in 15 s and the other 479 never did |

The stand-in viewer runs on a runtime of its own (`on_viewer`, `:95`), so the agent's runtime
counts the agent's tasks alone. The viewer's peer, the one that offers, now and then keeps two
tasks alive after its close: in 6 runs of 60 with the agent closing first, and 3 of 30 with the
viewer first. On a runtime both peers shared, the healthy-close test read them as the agent's
and failed (`3 tasks alive after both closes, 1 before the peers`). The agent's runtime never
kept a task past its baseline in those 90 runs.

**A close while a channel is still being taken up (#4103).** The SCTP transport takes up each
channel the browser opens on a task of its own (`accept_data_channels`,
`crates/vendored/webrtc/src/sctp_transport/mod.rs:246`), and the loop's body awaits the agent's
`on_data_channel` handler (`:339`), which awaits in turn (`agents/roomlerd/src/peer.rs:1288`).
Upstream's stop woke that task with one `notify_waiters()`, which wakes only the waiters of that
instant and stores nothing, and the loop made its next wait after the body. So a stop that came
while the task was in its body was lost: the task waited for good, holding the association, the
DTLS conn under it and that conn's outgoing loop, two tasks over the baseline. Under load that
was 2 runs in 2,958 and 2 in 5,652 of a test that closes as its channel opens. By reading, the
conn also holds the ICE conn, and with it the session's UDP sockets, as a peer that was never
closed does. The stop is now a `watch` value that `stop` sets first and keeps
(`sctp_transport/mod.rs:231`). The loop and `start` read it before they wait (`stopped`,
`:107`), so a stop from any moment before is seen. `start` reads it again under the
association's slot lock (`:189`), so an association whose handshake ended as the stop came is
closed instead of stored. With the fix, none of 12,000 runs of that test, six at once on two
CPUs, left a task.

| Test | Holds | Before the fix |
|---|---|---|
| `a_close_while_a_channel_is_being_accepted_leaves_nothing` (`peer_close_tests.rs:777`) | the viewer opens a second channel, and the agent's handler for it waits at a gate (`AcceptGate`, `:733`) while the agent's close (`peer_close::close`) runs to its end; then the gate opens, and nothing is left | `3 tasks alive after both closes, 1 before the peers`, in 12 runs of 12 |

**The same loss one layer down (#4116).** Every data-channel read ends in the SCTP stream's
`read_sctp` (`crates/vendored/webrtc-sctp/src/stream/mod.rs:202`). A stream is shut down two
ways: by its own `shutdown`, which a channel's close runs (`:444`), and by the association's
`unregister_stream`, which its close runs for every stream
(`src/association/association_internal.rs:390`). Each sets `read_shutdown` and then wakes
the reads of that instant with one `notify_waiters()`, and only the first one wakes anything.
Upstream's read checked the flag and the queue, and made its wait only once it had found
nothing to read. So a shutdown that landed between the check and the wait was lost. The read
waited for good, and the channel's read loop with it, holding the channel, its stream and the
handlers the agent set on it (`crates/vendored/webrtc/src/data_channel/mod.rs:310-317`).
This is the second site of the class, after the accept loop above. The read now makes its
wait and registers it (`Notified::enable`, `stream/mod.rs:218-219`) before it checks
anything: a shutdown after that wakes it, and the check sees one from before. A chunk still wakes a read with
`notify_one()`, which stores a permit when no read waits. One that reaches a read that then
finds data anyway is not lost either: as the read's unused wait drops, tokio hands the wake-up
to the next waiter, or stores it as the permit (tokio 1.52.3, `src/sync/notify.rs:1365-1375`).

The channel's read loop has the accept loop's shape too: `close()` wakes it with one
`notify_waiters()` (`data_channel/mod.rs:451`), and the loop makes its next wait only after
the agent's message handler has run (`:366-373`), so a close during the handler is lost to
it. It is left as it is, because that wake is no longer its only stop. The same `close()`
then shuts the channel's stream (`:455`), which sets `read_shutdown` before its first await
(`stream/mod.rs:454`). The loop ends through its end-of-stream arm
(`data_channel/mod.rs:326`), since the flag stays set and the read now sees it whenever it
was set. That arm also runs the channel's `on_close` handler, as it did whenever the read
ended the loop. A close that comes before the channel is stored shuts nothing: the accept
loop lists the channel and calls the agent's handler before `handle_open`
(`crates/vendored/webrtc/src/sctp_transport/mod.rs:337-347`). The association's close,
which the peer's close always reaches, then sets the flag on every stream, and ends that
loop the same way.

| Test (`crates/vendored/webrtc-sctp/src/`) | Holds | Before the fix |
|---|---|---|
| `test_stream_a_read_sees_a_shutdown_between_its_check_and_its_wait` (`stream/stream_test.rs:676`) | on one thread, the test holds the stream's reassembly-queue lock, so a read stops there, past its check of the flag; the channel's close (`shutdown(Both)`) runs, the lock goes, and the read returns `(0, Unknown)` within 5 s | the read waited for good, in 10 runs of 10 |
| `test_assoc_close_ends_a_read_between_its_check_and_its_wait` (`association/association_internal/association_internal_test.rs:1482`) | the same, with the association's close in place of the channel's | the read waited for good, in 10 runs of 10 |
| `test_stream_a_chunk_that_races_a_read_still_wakes_it` (`stream/stream_test.rs:725`) | a chunk that races a read for the queue's lock is read, whichever takes the lock first, and a wake-up the read took but did not need is kept for the next wait | passes: it guards the data path the fix moved |

With the fix each of the three passed 200 runs of 200, one at a time, and the fork's whole
suite passed (155 tests). CI runs them with the rest in the check "Vendored webrtc-sctp tests".

**Not covered:** two more wakes of this shape were read for #4116 and left as they are. The
RTP sender's `stop()` sets its flag and wakes with one `notify_waiters()`
(`crates/vendored/webrtc/src/rtp_transceiver/rtp_sender/mod.rs:565-566`). Its RTCP `read`
never reads the flag, and it makes its second wait after an await (`:593-611`), so a stop
before the call, or between its two waits, is lost to that read. The agent's RTCP reader
calls `read_rtcp`, which wraps it, in a loop (`agents/roomlerd/src/peer.rs:802`), but the
agent's close aborts that task before it closes the peer (`stop_serving`, `:2046-2048`). Once
the sender has sent, the read also ends when `stop()` closes the sender's SRTCP stream
(`crates/vendored/webrtc/src/rtp_transceiver/srtp_writer_future.rs:164-179`). That close ends in webrtc-util's `Buffer::close`, which has
the same shape: its read checks the flag, lets its lock go, and only then makes its wait
(webrtc-util 0.10.0, `src/buffer/mod.rs:250-261`). A read that misses both ends at the
agent's abort.

**How the dead-path test reads the wire.** The vnet router counts a packet on a task of its own,
after the send that queued it has returned. On a loaded CI runner that task started late, and
the close's own DTLS close_notify, sent before `close()` returned, was counted inside the 2 s
window: `the closed peer still put 1 packets on the wire in 2 s`, about one run in three on
Linux and Windows alike, with nothing sent after the close. So the test reads the wire through
a probe:

| Piece | What it does |
|---|---|
| `ROUTER_LAG` (`:64`) | the test's router holds every packet 20 ms, so the counting lag is there on every run, not one run in three: without the probe the test fails 12 runs of 12 |
| `Wire::sent_by_agent` (`:138`) | a third host on the wire (`PROBE_IP`, `:47`) sends a marker; the router's queue is first in, first out, so once the marker is counted, so is everything the agent sent before it |
| `IN_FLIGHT` (`:77`) | the count starts 250 ms after the close. After `close()` the ICE agent's conn refuses every write, so only the ICE connectivity loop can still send: it sees the close between two passes, and a pass under way still sends its STUN check, within 1 ms of the close (3 runs of 120 that closed while the keepalive checks ran) |

The task count is asserted before the wire. When packets went out, it says whether the close
left something running (a leak) or a last send landed late.

**How the caller-stopped test holds its close.** A close that has already ended when its caller
stops waiting proves nothing, and the test's own guard says so. Before #4086 the test took that
precondition from one poll: `peer_close::close` spawns `pc.close()`, and the runtime's other
worker could run the whole close before the poll, about one CI run in 100. Now the agent's peer
has one test interceptor ahead of the session's (`CloseGate`, `:466`), whose close waits until
the test opens the gate. `RTCPeerConnection::close` closes its interceptors before it stops
anything else (`crates/vendored/webrtc/src/peer_connection/mod.rs:1950`). So a close held at the
gate has stopped nothing yet, its first poll is Pending on any scheduler, and the test opens the
gate only after it has dropped the close. Exactly two tasks over the baseline at the end was
another failure, #4103's: a closed peer could keep two of its tasks for good, with the gate or
without it, about one run in 1,500 under load. The fix for #4103 above ended it, so two over is
now a regression of that fix. The test does not tolerate it, and its message names it.

The reset's order has a unit test of its own, on one thread:
`test_stream_reset_waits_for_a_write_turn`
(`crates/vendored/webrtc-sctp/src/stream/stream_test.rs:240`). While a write holds its turn,
the shutdown returns at once and queues nothing. Once the write has queued its message and let
go of the turn, the reset follows it. Without the reset task's wait for the turn, the queue
ends [reset, data]. CI runs the vendored crate's tests in the check "Vendored webrtc-sctp tests"
([testing.md](testing.md#the-tests-of-the-vendored-forks-4503)); how to run them by hand is in [the next section](#%EF%B8%8F-a-send-cut-short-leaves-its-stream-whole-3755).

**Not covered:** a TURNS/TCP leg that is dead but never reset. Its writes block until the OS
gives the connection up (`crates/tcp-turn-conn/src/lib.rs:257`), with the TURN client's lock
held across them. Its read side does report a reset or EOF, to the TURN client's read loop
only: that loop exits, and nothing above it hears. Every field case had the link reset
(`os error 10054`, `Broken pipe`), so its writes failed fast.

Nor the viewer's two tasks: they were not named, since tokio's task dump runs on Linux only.
The agent answers in these tests, as it does a browser, and its peer never kept them. As a
tunnel client the daemon offers too (`crates/tunnel-core/src/driver.rs:1191`), a role these
tests do not give it.

### ⚠️ A send cut short leaves its stream whole (#3755)

Fixed in the vendored `webrtc-sctp`
([#3755](https://github.com/gjovanov/roomler-ai/issues/3755)), in agent 0.4.222. It was found
by reading the code. A lab guest then showed it on 0.4.221 and not on 0.4.222
([what the lab showed](#what-the-lab-showed-3755)). The tests below are its reproduction in
the crate.

Every data-channel send ends in `Stream::write_sctp`
(`crates/vendored/webrtc-sctp/src/stream/mod.rs:324`), which can wait twice before its
chunks are queued: for the pending queue's lock, and for room in the queue (128 KiB, shared
by every stream of the association). Upstream spent the write's stream sequence number (SSN)
and added its bytes to `buffered_amount` in `packetize`, **before** those waits. A caller that
dropped the write while it waited (a timeout, a `select!` arm, a task abort) kept both
changes and lost the message. The receiver of an ordered stream delivers SSN *n*+1 only
after *n* (RFC 4960 §6.6), so it waited for the lost number forever, and every later message
on that stream waited behind it. The receiver is a browser's SCTP stack, so the fix is on the
sending side only.

```mermaid
sequenceDiagram
    participant C as caller with a timeout
    participant S as Stream::write_sctp
    participant Q as pending queue, full
    participant R as browser, ordered stream

    Note over C,R: before: the commit came first
    C->>S: notice A
    S->>S: packetize: SSN n spent, buffered_amount + len
    S->>Q: append: waits for room
    C--xS: the timeout drops the write
    C->>S: notice B
    S->>Q: queued with SSN n+1
    Q->>R: B
    Note over R: holds B until SSN n comes: never
    Note over C,R: after: the commit comes with the push
    C->>S: notice A
    S->>Q: append: waits for room, nothing spent
    C--xS: the timeout drops the write, nothing of it is left
    C->>S: notice B
    S->>Q: room: SSN n spent and B pushed, no await between
    Q->>R: B with SSN n, delivered
```

The agent drops send futures on purpose. On the control channel, `send_control_notice`
(`agents/roomlerd/src/peer.rs:6404`) bounds each attempt with a timeout and retries, and the
idle warning (`agents/roomlerd/src/session_idle.rs:465`) and the session's `rc:ended`
(`agents/roomlerd/src/session_table.rs:377`) each have a 2 s budget. Other sends race the
session's end in a `select!` or die with an aborted pump. A tunnel flow's cancel cuts its
write on a `tunnel-N` channel, and the eight channels are shared by every flow of the tunnel,
round-robin (`crates/tunnel-core/src/driver.rs:636`), so one cut flow stalled the flows that
shared its channel. Each of those cuts loses a message only while the queue is full, which is
what a congested or dying path makes.

**The class** is a future that changes shared protocol state before its last await. Every
layer above (`RTCDataChannel::send`, `webrtc-data`, `PollStream`) ends in this one write, so
the fix is there and no caller changed:

| Where | Change | Anchor |
|---|---|---|
| `stream/mod.rs` | `packetize` only reads the SSN. `commit_write` spends it and adds the write's bytes to `buffered_amount`; the queue calls it once the first chunk has room. A write refused because the association is not established commits nothing either | `crates/vendored/webrtc-sctp/src/stream/mod.rs:395`, `:417`, `:556` |
| `queue/pending_queue.rs` | `append` takes the queue's lock and the room, then commits and pushes, with no await between the two. The commit runs before the push, so an acknowledgement can never release bytes not yet counted | `crates/vendored/webrtc-sctp/src/queue/pending_queue.rs:333`, `:356` |
| `queue/pending_queue.rs` | a message of two thirds of the queue (87,381 bytes) or more is queued chunk by chunk. Once its first chunk is queued, it is begun: dropped before its last chunk, `BegunMessage` queues the rest at once, in place, under the lock it still holds, so the peer reads it whole and once. The rest's bytes are owed first (`overdraft`), then the free room pays what it can, and `pop` pays the remainder before it gives room again | `queue/pending_queue.rs:648`, `:656`, `:589` |
| `queue/pending_queue.rs` | an append that must wait for room wakes the write loop first (`take_room`). The loop woke only after a whole append, so a message larger than the free room, on an association with nothing in flight, waited forever with its first chunks queued and never sent. That was a separate bug, which the same tests found | `queue/pending_queue.rs:368` |

**What a cut write means now** (`write_sctp`'s doc comment, `stream/mod.rs:309`):

- dropped at any await before its first chunk is queued, a write leaves no trace: the SSN and
  `buffered_amount` are as if it had never been called, nothing of it is sent, and the next
  write is delivered;
- a write that returned `Ok` was queued whole, in order;
- a write of 87,381 bytes or more, dropped after its first chunk was queued, is delivered
  whole, once, in its place. A caller that retries it may deliver it twice.

⚠️ **The product reaches only the first two.** The agent's associations keep the default
maximum message size of 65,536 bytes: the vendored `webrtc` passes 0
(`crates/vendored/webrtc/src/sctp_transport/mod.rs:177`), which means the default
(`crates/vendored/webrtc-sctp/src/association/association_internal.rs:116`,
`association/mod.rs:67`), and `prepare_write` refuses a larger write before it waits
(`stream/mod.rs:350`). So every agent and tunnel send is below the large threshold and is all
or nothing: a cut send was never sent. `send_control_notice`'s retry therefore sends its notice
once, and a tunnel write (at most 65,535 bytes, `crates/tunnel-core/src/forward.rs:68`) is the
same. The begun-message path and its overdraft are reached only by the tests. The drop records
the debt before it reads the room, so a `pop` on another worker thread that decides what it
pays after that pays the debt instead of freeing room. One race is left: a `pop` decides what it
pays, then gives the rest of its chunk back as room, in two steps, and one that decided before
the debt was recorded gives its room back after the drop read the room. So **one chunk of room
can be free per racing drop** while the rest is owed; a large message that begins on it and is
cut while the debt is owed adds its own rest, **one rest per race**, so **at most (1 + races)
times the largest message is owed**. On one thread no `pop` runs during a drop, and nothing is
free while anything is owed. **At rest the accounting is exact**: room + queued bytes −
overdraft = the queue's size.

**On the success path** nothing was added that a send pays for: no lock, allocation or task.
The same two atomic updates run later, the first try for room is a `try_acquire_many` (cheaper
than building the semaphore's wait when there is room), the commit is a closure call, and a
`pop` makes one more atomic load while nothing is owed.

**Tests** (`crates/vendored/webrtc-sctp/src/`; the association tests run a pair over the
crate's in-memory bridge, with a queue of a few KiB, and close the pair at the end):

| Test | Holds | On master's code |
|---|---|---|
| `test_assoc_a_write_cut_by_its_timeout_leaves_no_gap` (`association/association_test.rs:2866`) | video fills the queue while the link holds every packet; a timeout cuts a notice on the ordered control stream; once the link moves, the next notice is read, and `buffered_amount` is what it was before the cut, then 0 | `the next notice never arrived: the peer waits for the cut notice's stream sequence number`; `buffered_amount` 1,500 once everything was acknowledged |
| `test_assoc_a_large_write_cut_part_way_is_never_read_in_part` (`:3002`) | a 20,000-byte write cut after its first chunks: the peer reads it whole, once, then the next message | the next message never arrived; `buffered_amount` 12,800 at rest |
| `test_assoc_writes_cut_at_any_wait_keep_the_stream_whole` (`:3532`) | seeded: writers share one ordered stream, each write awaited or cut at a random wait (turn, lock, room, a later chunk's room): only whole messages, each writer's in order, none twice, every `Ok` write read; every task's end is read, so a panic in the write path fails the round; no large message begins while anything is owed, and the overdraft stays under the largest message | seed `0x3755`: 37 of the 47 writes that returned `Ok` were never read |
| `test_assoc_writes_cut_on_two_threads_keep_the_queue_accounting` (`:3561`) | the same on two worker threads, and the queue's accounting exact once drained; at every sample while the writers run, the overdraft is at most (1 + the large messages that began while something was owed, as the queue counts them) times the largest message | uses the fix's accessors |
| `test_assoc_a_message_larger_than_the_queue_goes_out_on_a_quiet_association` (`:3134`) | the wake: a message larger than the free room, on an idle association, goes out | `the write never finished: its first chunks were never sent` |
| `test_stream_a_write_dropped_at_any_await_leaves_no_trace` (`stream/stream_test.rs:354`) | the stream's SSN, `buffered_amount` and queue after a drop at each await | each drop spent an SSN and the write's bytes |
| `test_stream_a_write_refused_before_the_association_is_up_leaves_no_trace` and `test_stream_an_empty_write_spends_no_sequence_number` (`:566`, `:613`) | a write refused before the association is established, and an empty write, leave the SSN, `buffered_amount` and queue as they were; the next write takes the number | (SSN, `buffered_amount`, chunks) after the refused write (1, 5, 0), after the empty one (1, 0, 0), not (0, 0, 0) |
| `test_pending_queue_an_append_cut_before_it_has_room_leaves_no_trace` and the four `test_pending_queue_a_begun_message_dropped_*` (`queue/queue_test.rs:517`, `:543`, `:618`, `:667`, `:706`) | the queue alone: a cut append leaves no trace; a begun message's drop queues its rest, owes the room and wakes the write loop, queues nothing once the queue is closed (what a `pop` paid meanwhile is room again), and works outside any runtime and while unwinding | uses the fix's accessors |
| `test_pending_queue_pops_during_a_drop_pay_its_debt_first` (`:750`) | a stand-in for the write loop on another thread pops 0 to 3 whole chunks at each step of a begun message's drop, every one after the debt was recorded: those pops pay the debt before they give room, so none of their room is left free while anything is owed, the accounting holds, and the rest goes out whole, in order | uses the fix's accessors |
| `test_pending_queue_a_pop_split_around_a_drop_frees_at_most_its_chunk` (`:820`) | the race that is left: a `pop` on another thread, held between what it pays and the room it gives back while a drop records its debt and reads the room, leaves at most its own chunk free while the rest is owed; a large message that begins on it and is cut adds one rest, within (1 + races) times the largest message; every later `pop` pays first; the queue drains whole, in order, to rest | uses the fix's accessors |

**CI** runs these in the check "Vendored webrtc-sctp tests", the `webrtc-sctp` entry
(`.github/workflows/ci.yml:3422`) of the `vendored-tests` job (`:3353`), which is not yet one
of the checks the `rust` aggregator needs. The fork is not a workspace member, so no other
`cargo test` builds it. The entry seeds the fork's standalone build with the workspace's
`Cargo.lock`, so the tests run against the tokio the agent ships, and skips the two
`fuzz_artifact_test` tests by name, which fail on any checkout: the crates.io tarball ships no
`fuzz/` tree. Every fork's entry is in
[testing.md](testing.md#the-tests-of-the-vendored-forks-4503). By hand, the entry's command:

```bash
cp Cargo.lock crates/vendored/webrtc-sctp/Cargo.lock
cargo test --manifest-path crates/vendored/webrtc-sctp/Cargo.toml --lib -- --exact \
  --skip fuzz_artifact_test::packet_crash_artifacts --skip fuzz_artifact_test::param_crash_artifacts
rm crates/vendored/webrtc-sctp/Cargo.lock   # before a revendor --regen or --check, which would read it as drift
```

The fork's deltas, #3755's among them, are listed in its `Cargo.toml` header, and
`crates/vendored/webrtc-sctp.patch` is the ledger `scripts/revendor-webrtc-sctp.sh` checks.
The newest is FR-148's pacer (`association/pacer.rs`), which holds new data to a rate only
while a writer has it on. Nothing in the product turns it on yet: only the open-time train's
cells do (`docs/rate-control.md` § The open-time train). Off, it keeps no state and arms no
timer, so a tunnel's association sends as it did.

#### What the lab showed (#3755)

A Linux lab guest (GNOME on Wayland, the agent as a root service) and a browser viewer on a
second machine: direct path, VP9 4:4:4 over the data channel. A step script on the guest
dropped every DTLS record of the session in both directions for a few seconds, twice a run,
and locked the session 2.3 s into each cut, while a window of changing content kept the video
writer busy. The rule was written before the counted runs, and it and every run are on
[the issue](https://github.com/gjovanov/roomler-ai/issues/3755).

| Agent | Cut | DTLS dropped, outgoing | "Host locked" on the stream that was live at the lock | Then |
|---|---|---|---|---|
| 0.4.221, one run | 6.4 s | 325,401 B | never | "video stalled", then a new connection 15.5 s after the lock |
| 0.4.222, three runs | 6.4 s | 661,403 to 666,457 B | 4.6 to 4.9 s after the lock, 0.5 to 0.9 s after the cut's end | every later lock and unlock shows within 2 s, on one stream from start to end |

**What a person saw on 0.4.221 was a reconnect, not a chip that stays wrong.** The lock
notice (`rc:host_locked`, `agents/roomlerd/src/peer.rs:11065`) was lost, and nothing the agent
sent on the control channel after it was read. On this guest a locked session sends no video.
The viewer's media watchdog spares only an agent that said it cannot capture or that it waits
(`ui/src/composables/useRemoteControl.ts:5148`), and no such word could arrive. So it asked
for a keyframe 6 s after the last picture and built a new connection at 10 s (`:339-341`,
`:700-702`): 15.5 s after the lock. The new connection showed "Host locked".

**The defect needs three things at once**, which is why it was rare, and why a one-way test
never shows it:

| Condition | Why | Anchor |
|---|---|---|
| the video writer is waiting for room in the pending queue | with a wide congestion window the DC pump stops at its own 1 MiB mark first (on a relayed session under `ROOMLERD_INFLIGHT_BUDGET=on`, at the in-flight budget instead, and the mark sheds nothing: [rate-control.md](rate-control.md#the-budget-acts-under-on-d46-b3)) and the queue is empty: a notice then only waits its turn, which was the first cut of every run. A retransmission timeout collapses the window, so the next stall meets a waiting writer | `agents/roomlerd/src/peer.rs:4390`, `:5370`, `crates/vendored/webrtc-sctp/src/association/association_internal.rs:2642` |
| the stall is in both directions | the viewer's clock probe arrives twice a second. The agent's echo is a send with no timeout: it waits in the full queue and holds the channel's send turn, so the timed notice behind it is cut before it takes a sequence number. With the incoming packets cut too, no probe arrives and nothing covers the notice | `ui/src/composables/useRemoteControl.ts:6637`, `:2272`, `agents/roomlerd/src/peer.rs:11730`, `crates/vendored/webrtc/src/data_channel/mod.rs:403` |
| the stall outlasts the notice's first attempt | the lock state is polled every 2 s and an attempt has a budget of 2 s, so an attempt can start up to 2 s after the lock and is cut 2 s later | `agents/roomlerd/src/peer.rs:1572`, `:6404`, `agents/roomlerd/src/lock_state.rs:1261` |

A real path failure cuts both directions. The second row is read from the source: two runs on
0.4.221 with only the agent's outgoing packets cut, and a waiting writer, delivered every
notice, and the runs do not show the send turn directly. For the third row, one two-way run
on 0.4.221 with a 5.4 s cut delivered its notice, so the counted runs used 6.4 s.

**Not covered:** the unlock direction (a locked session sends no video on this guest, so
nothing fills the queue), a relayed path, a Windows or macOS host. The change is in the SCTP
layer all of them share.

### ⚠️ Every client path that ends a session must tell the exit agent (#1754)

The leaks above are the *client* failing to free its own sockets. This one is the
mirror image: the client frees itself cleanly, but the **exit agent** never learns
the session ended, so *its* per-session `AgentTunnelPeer` — the ICE sockets plus
the DataChannel pool (WebRTC) or the quinn endpoint (QUIC) — lives forever.

The exit agent builds that peer when it sees the client's offer / QUIC setup, and
drops it **only** when told: the client sends `rc:tunnel.terminate`, the server
relays it on to the agent
([`relay_tunnel_client_msg_from_agent`](../crates/modules/network/src/tunnel.rs)
→ `send_to_agent`). There is **no idle timeout** on the agent side. So a client
path that ends a session without sending a terminate leaks one agent-side peer,
and a declared route whose target never comes up does it *once per retry* (every
1–30 s), unbounded.

⚠️ **Field-measured on `0.4.110`.** A daemon-run WebRTC forward
(`roomler forward --daemon --agent … --transport webrtc`), used once then stopped
with `roomler kill fl-N`: the macOS root exit agent's UDP socket count climbed
**5 → 11 → 16 across five kills** — its `AgentTunnelPeer` map only ever grew.

The audit (against `origin/master` 9532fdeee) found the client ends a session
**without** `ClientMsg::TunnelTerminate` on:

| Client path | Where | Why it sent nothing |
|---|---|---|
| `kill_flow` (LocalAPI `KillFlow`, and every route-reconciler kill) | [`client_mgr.rs`](../agents/roomlerd/src/tunnel/client_mgr.rs) `kill_flow`; [`route_reconciler.rs`](../agents/roomlerd/src/tunnel/route_reconciler.rs) | it only `abort()`ed the supervisor task — an abort frees the client peer via `TunnelPeer::drop`, but sends no wire message |
| every `?` early return after `rc:tunnel.opened` | [`driver.rs`](../crates/tunnel-core/src/driver.rs) `run_webrtc_session` / `run_quic_session` | `PEER_READY_TIMEOUT` (30 s, DC pool never opens), a failed local bind, an `accept_answer` error, a QUIC-setup soft-fall — all returned straight up |

**The fix (layer A — client side).** A `TerminateOnDrop` guard, created in
[`run_tunnel_session`](../crates/tunnel-core/src/driver.rs) the moment the session
id is known, sends `rc:tunnel.terminate { ClientShutdown }` on **every** way the
driver stops owning the session — the normal return, any early `?`, a
`QuicSetupFailed` soft-fall, **and the future being aborted by `kill_flow`**. It
is [`AbortOnDrop`](../crates/tunnel-core/src/driver.rs)'s lesson one layer up: the
rule lives in a type, not in each call site that kept forgetting it.

```mermaid
sequenceDiagram
    participant K as kill_flow / early-?/ abort
    participant D as run_tunnel_session (client)
    participant S as server
    participant A as exit agent

    Note over D: session id known → TerminateOnDrop armed
    K->>D: end the session (return / abort)
    Note over D: guard Drop spawns the send (Drop can't await),<br/>the spawned task is independent of an aborted one
    D->>S: rc:tunnel.terminate { session_id }
    S->>A: rc:tunnel.terminate (relayed)
    Note over A: reaps AgentTunnelPeer — sockets + DC pool freed
```

⚠️ **`Drop` cannot await, and it must work from an aborted task.** It uses
`tokio::runtime::Handle::try_current()` + `spawn`, never `.await` — the same shape
as `TunnelPeer::drop`. The spawned task is independent of the aborted supervisor,
so the abort that ended the session can't kill the delivery.

⚠️ **`kill_flow` also sends the terminate synchronously** (`sink_now().try_send`)
before it drops the session's demux entry — the guard's abort-driven send is
best-effort *timing*, this one is deterministic. The two together are at most one
**harmless** duplicate: the server's terminate handling is idempotent
(`sessions.remove` is a no-op once reaped; an unknown session's terminate is
dropped), which is also why the existing explicit sends (the `session_dead`
backstop and the dispatch loops' session-gone / server-terminate / revoked arms)
are left as-is rather than re-plumbed.

> A client that never sends its terminate (an older version, a crash, a network
> that vanished) is covered from the other side: the exit agent reaps a peer
> whose client is gone, next section.

### ⚠️ The exit agent reaps a peer whose client is gone (#1754)

The `close()` rule above has a precondition nobody had written down: **something has
to decide to call it.** On the exit agent, only two things ever removed a tunnel peer
from the signaling loop's session maps — a `rc:tunnel.terminate` from the server
(`agents/roomlerd/src/signaling.rs`, the `ServerMsg::TunnelTerminate` arm) and the
control WS ending (`close_all_tunnel_peers`). Nothing observed the data plane. A client
that never sent its terminate left its peer in the map, `close()`d by nobody, for the
life of the connection.

**Field, 0.4.110, a macOS exit agent**: a daemon-run WebRTC forward, used once, then
`roomler kill fl-N` on the client. The agent never received a terminate. Its UDP
sockets went **5 → 11 → 16 over five kills** and were still held minutes later — each
kill stranded the ICE sockets and the 8-channel DC pool of one `AgentTunnelPeer`. On
the relayed QUIC flavours the stranded object is the TURN allocation too.

Two layers fix it. Layer A makes the client always send its terminate. This section is
**layer B**: the agent reaps a peer whose client is gone **whether or not a terminate
ever arrives** — older clients stay in the field, clients crash, networks vanish.

```mermaid
sequenceDiagram
    participant C as client (CLI / daemon)
    participant A as exit agent: AgentTunnelPeer
    participant L as signaling loop (reap arm)
    participant S as roomler.ai

    alt clean close (Ctrl-C, roomler kill)
        C->>A: pc.close(): SCTP stream reset, DTLS close_notify
        A->>L: TunnelReap { dc_closed } — every pool DC's read loop hit EOF (ms)
    else client vanished (crash, cable, sleep)
        Note over A: no STUN answer to the 2 s binding requests
        Note over A: ICE Disconnected at 5 s — NOT reported, a live client crosses this
        A->>L: TunnelReap { pc_failed } at ~30 s — terminal, frees nothing by itself
    end
    L->>L: remove from BOTH maps, neither held it → nothing (a peer's own close reports too)
    L->>A: close_within_budget(peer.close(), "tunnel_remote_gone") — the sockets go here
    L->>S: rc:tunnel.terminate { io_error } (relayed to a client still registered)
```

The peer's own report travels a per-org channel (`agents/roomlerd/src/tunnel/reap.rs`),
created beside the overlay "Disconnect" channel in `signaling::run` and borrowed into
every connection, so a report that lands during a reconnect gap is drained by the next
connection rather than lost. Per org, not per process: a process-global sender would
land a secondary org's reap in the primary's maps.

| Signal | Where it is armed | Latency | What it means |
|---|---|---|---|
| `dc_closed` | `on_close` on all eight pool DCs, `AgentTunnelPeer::accept_offer` (`agents/roomlerd/src/tunnel/peer.rs`) | milliseconds | the client closed its peer cleanly; a DC read loop only starts when the channel opens, so arming before the handshake leaves no window |
| `pc_failed` | `on_peer_connection_state_change`, same place | ~30 s of silence | ICE gave the remote up: `disconnected_timeout` 5 s + `failed_timeout` 25 s in the vendored `webrtc-ice` (`crates/vendored/webrtc-ice/src/agent/agent_config.rs`) with binding requests every 2 s. **Terminal** — tunnel-core has no ICE restart — and it **frees nothing**: only `close()` does |
| `pc_closed` | same handler | — | reachable only through a local `close()`; the net under any close that skipped the map |
| `quic_conn_ended` | the accept task's end, `spawn_accept_loop` (`agents/roomlerd/src/tunnel/quic_peer.rs`) | ms after a close; ≤ 30 s after silence | the ONE connection the peer serves is over — closed by the client, or idle-timed out by quinn once the client's 8 s keepalives stopped |

**One bad stream costs only that stream** (#4501, FR-158 P1). The accept loop awaits only
`accept_bi` and reads each stream's 4-byte `flow_id` preamble on a task of its own,
within the forward's 10 s wait for its stream, so a stream reset, finished or stalled
before its preamble is dropped alone, with one `info!` naming the session and the error,
and `quic_conn_ended` fires only on the connection's end. On the client, a flow whose
local side fails before its first byte finishes its stream instead of resetting it, so
its preamble still reaches the exit.

⚠️ **Not `Disconnected`.** That is five seconds without a packet — a relay hiccup, a
laptop's Wi-Fi roam, a CGNAT rebind — and ICE recovers from it on its own. Reaping there
would tear down healthy tunnels, which is the one thing this pillar must never do. The
remote-control watchdog gives a *disconnected* RC session 20 s of grace for the same
reason (`agents/roomlerd/src/peer.rs`, `DISCONNECTED_GRACE`); a tunnel gets ICE's full
30 s and the certainty of `Failed`.

⚠️ **Idle is not gone.** A declared SOCKS5 route with no traffic for hours still
exchanges ICE binding requests every 2 s, DC keepalive frames every 20 s
(`crates/tunnel-core/src/forward.rs`, `DC_KEEPALIVE_INTERVAL`) and, on QUIC, quinn
keepalives every 8 s under a 30 s idle timeout (`crates/tunnel-core/src/transport/quic.rs`).
None of the four signals can fire while the client lives. The positive control
`an_idle_but_live_client_is_never_reaped` idles a pair for 35 s — past the whole
`Failed` horizon — asserts silence, then closes the client and asserts the same channel
reports it at once, so the silence was the design and not a harness that cannot hear.

Three details that matter:

- **Handlers hold a sender, the session id and a latch — never the peer.** A closure
  stored inside the peer connection that holds an `Arc` of it is the cycle #1740 found in
  the RC control channel. The latch makes a peer report **once**, however many of its
  nine handlers fire.
- **The arm removes from BOTH maps and does nothing for a session neither held**
  (`take_reaped_tunnel_peer`). That is the ordinary case, not an error: a peer closed by
  the terminate arm reports its own close (the DCs' EOF, then `Closed`), and a parked QUIC
  peer's report can arrive after the R3 reclaim already ended it. Removing, not reading,
  is what makes the second report a no-op rather than a second close and terminate. When
  both maps held the session, the WebRTC peer is handed back and the QUIC one is ended
  (`AgentQuicPeer::end`, #4721).
- **R3 parking reclaims no corpses.** `reclaim_survived_quic_peers` ends
  (`AgentQuicPeer::end`, #4719) a parked QUIC peer whose accept task ended while it was
  parked (`AgentQuicPeer::accept_ended`) — the client gave up during the outage, and
  re-adopting its endpoint and TURN allocation would keep them until a terminate that never
  comes.

⚠️ **What changes for a live session:** a relay outage longer than ~30 s now ends a
WebRTC tunnel session at the agent, and the client's flow supervisor re-opens it — the
same path it already takes when the agent's control WS drops. Nothing that used to work
is lost: such a session was `Failed` forever anyway (no ICE restart), only now its sockets
are freed and the client is told.

Locked by lib tests (`cargo test -p roomlerd --lib tunnel`), each shown red with its
fix commented out: `a_client_that_closes_cleanly_is_reaped_at_once` (2 s budget),
`a_client_that_vanishes_is_reaped_when_ice_fails` (the client runs on a runtime of its
own whose only thread is parked — no keepalive answers, no clean close, sockets still
bound — and must be reported as `pc_failed` no earlier than 20 s in),
`a_client_that_drops_its_connection_is_reaped` (QUIC),
`a_reap_for_an_unknown_or_already_reaped_session_takes_nothing` and
`the_reclaim_drops_a_parked_quic_peer_whose_connection_ended`
(`agents/roomlerd/src/signaling.rs`).

### A new open ends the session it replaces, as a close does (#4649)

A tunnel client's socket holds one session at a time: `roomler` opens one on each
socket it dials. An `rc:tunnel.open` on a socket that holds a session ends that session
first, through the code a close takes (`end_session`,
`crates/modules/network/src/tunnel.rs:2219`), then opens the new one, which is never
refused for it.

| The end of the session it replaces | Where |
|---|---|
| its exit is told `rc:tunnel.terminate` with reason `client_shutdown` (a close relays the client's own reason), and `close_connection: false` unless the server is ending the socket ([below](#a-session-the-server-ends-itself-closes-its-quic-connection-at-the-exit-4542)) | `Held::terminate` (`crates/modules/network/src/tunnel.rs:819`) |
| it leaves the session map and the by-exit index, so the directory heartbeat drops its token and its record ends with its TTL | `end_session` (`crates/modules/network/src/tunnel.rs:2219`), the heartbeat (`crates/modules/network/src/lib.rs:417-433`) |
| its close is audited, `peer_close` | `audit_peer_close` (`crates/modules/network/src/tunnel.rs:2184`) |

An open the admission rule refuses ([below](#one-rule-admits-a-tunnel-client-4574))
leaves the held session as it is. The open's arm is in `handle_tunnel_client_socket`
(`crates/modules/network/src/tunnel.rs:512-516`). The integration cell
`a_new_open_ends_the_session_it_replaces` (`crates/tests/src/tunnel_tests.rs`) opens
twice on one socket, then once more past a refusal, then closes it.

### A control connection's end closes its tunnel peers off the loop, and waits only where the process may end (FR-22 P5-0)

A WebRTC tunnel peer is welded to the control connection it was offered on: its flows
signal over that socket. So when the connection ends, by any of its nineteen exits, the
sweep closes every one of them (`close_all_tunnel_peers`,
`agents/roomlerd/src/signaling.rs:7968`). A QUIC peer is not part of this: at every end
it leaves the map ended (`AgentQuicPeer::end`, which is synchronous), or parked where R3's
switch is on and the exit is not a shutdown, a goodbye or a key rotation (#4721).

Before FR-22 P5-0 the sweep closed the peers **in turn**, and the loop waited for each,
up to `PEER_CLOSE_BUDGET` (5 s, `agents/roomlerd/src/signaling.rs:211`) apiece. The dial
that follows the exit could not start meanwhile. With N peers on a path that was gone,
the device stayed unreachable for up to N × 5 s more than its network required: for a
remote-desktop viewer as for everything else that reaches it through its control socket.

Since P5-0 the closes run on tasks of their own, and each exit gets one of three sweeps
(`TunnelSweep`, `agents/roomlerd/src/signaling.rs:7892`; the rule is `tunnel_sweep_at`,
`:7925`, a match with no wildcard arm, so an exit added later does not compile until it
is placed):

| Sweep | Exits | The closes | The loop |
|---|---|---|---|
| `Waited` | `Shutdown`, `Goodbye` | all at once, each on a task of its own | waits for all of them together: one budget at most |
| `InTurn` | `Sleep` | one after the other, on one task | does not wait |
| `Together` | the other sixteen | all at once, each on a task of its own | does not wait: the dial starts, or after a hand-over the next connection |

| | Before P5-0 | Since P5-0 |
|---|---|---|
| The loop waits | for each close, at every exit | at `Shutdown` and `Goodbye` only |
| A close that overruns its budget | one WARN, then the next peer starts | one WARN each, as before (`close_within_budget`, `agents/roomlerd/src/signaling.rs:318`); the close goes on in the background (#3716) |
| The sweep's line | `torn down agent tunnel peers on ws disconnect count=N` | the same text, with `exit=` and `took_ms=`, written when the last close ended |
| The org on those lines | the loop's span | the same: the tasks carry the loop's span, so a daemon with several orgs still reads which org's peers closed |

```mermaid
flowchart LR
    E["a control connection ends<br/>(one of 19 exits)"] --> S["every tunnel peer leaves the map"]
    S --> Q{"what may happen next?"}
    Q -- "the process may end:<br/>Shutdown, Goodbye" --> W["all closes at once,<br/>the loop waits: one budget at most"]
    Q -- "the computer may suspend:<br/>Sleep" --> T["one close at a time on one task,<br/>the loop returns at once"]
    Q -- "a dial or a hand-over follows:<br/>the other 16" --> D["all closes at once,<br/>the loop returns at once: the next connection starts"]
    W -.-> L["the sweep's line, when the last close ended:<br/>count, exit, took_ms"]
    T -.-> L
    D -.-> L
```

**A hand-over** (FR-22 P5b,
[remote-control.md §12.1.8](remote-control.md#1218-the-control-sockets-hand-over-after-a-network-change-fr-22-part-5))
ends the connection too, by the exit `handover`, whose sweep is `Together`
(`agents/roomlerd/src/signaling.rs:7943-7944`). Its WebRTC tunnel peers close at the take
(`:3284`), although the next connection needs no dial: it starts on the replacement socket
that is already open. Its QUIC peers are parked for that connection where R3's switch,
`ROOMLERD_TUNNEL_PEERS_SURVIVE_REATTACH`, is on (`tunnel_peers_survive_enabled`, `:8372`),
and ended where it is off, its default (`park_survived_quic_peers`, called at `:3285`).
Where FR-158's switch, `ROOMLERD_TUNNEL_SESSIONS_SURVIVE_REATTACH`, is on and the connection
holds a window, the kept table takes the quic-v1 sessions the device serves as their exit
first, and the next connection's hello claims them
([the exit keeps its sessions](#the-exit-keeps-its-sessions-for-the-window-p3a)).

**Why two exits still wait, and where that wait holds.** A shutdown ends the process,
and so does a goodbye that removes the primary org's install (exit 7). A close left to a
task there would be cut with the runtime, and the tunnel's client would learn of the end
by silence. The wait holds where the stop waits for the loop: the primary org's loop, on
a stop the daemon decided itself (an update, a rollback, a requested restart) and before
exit 7. ⚠️ A stop from the operating system (a signal, a service stop) waits 200 ms for
the loops and then goes on to end the runtime, whatever a loop is still doing
(`agents/roomlerd/src/app.rs:6155` and `:6166`). No wait in the loop extends that. What
P5-0 changes there: once the sweep is reached every close starts at once, where before
each stood behind the one before it.

**Why a sleep closes in turn.** Before a sleep the loop reports its goodbye as sent
before it closes anything (`agents/roomlerd/src/signaling.rs:2882`), and that report is
what the sleep was being held for (`say_goodbye`,
`agents/roomlerd/src/sleep_notice.rs:269`). The closes come after it, so the suspend
can land inside one. Where the
monotonic clock counts the sleep (Windows, #3530), such a close was past its ceiling
(`PEER_CLOSE_CEILING`, 60 s, `agents/roomlerd/src/peer_close.rs:28`) when the computer
woke: it was cut there, and what it had not reached stayed alive. Since #4593 the ceiling
is spent in one-second steps (`within_steps`, `:54`), so the sleep costs that close one
step and it goes on at the wake. The closes before a sleep still run one at a time, as
P5-0 left them. That order is no longer what keeps a caught peer from leaking, and it
did not change with #4593 (which is about the ceiling
itself). The loop still does not wait:
the next dial is held until the wake either way (`agents/roomlerd/src/signaling.rs:1604`),
and after it the dial does not stand behind the closes that are left.

⚠️ **A task is what starts a close.** `AgentTunnelPeer::close`
(`agents/roomlerd/src/tunnel/peer.rs:346`) does nothing until it is polled: it cancels
the flows and spawns the peer connection's close at its first poll
(`agents/roomlerd/src/peer_close.rs:98`). "Not waiting" must never be written as
"dropping the future". An idle flow ends only when `close` cancels it (#2129), so a peer
whose close never started keeps its flows and their sockets, and the `Drop` net under it
is the best case.

⚠️ **No way out skips the sweep (#4592).** The two maps of tunnel peers belong to the
org's loop (`run`, `agents/roomlerd/src/signaling.rs:1292`) and are lent to each
connection, as the session table is (FR-138). After every connection the loop closes
what the connection left in them (`close_stranded_tunnel_peers`,
`agents/roomlerd/src/signaling.rs:7989`, called at `:1718`). An exit arm that ran
left nothing, and then this does nothing. A way out that ran no arm leaves its peers in
the maps: that is every error that leaves `connect_once` through `?`, such as a failed
send of a remote-control answer (`agents/roomlerd/src/signaling.rs:6234`). They close
there, together and off the loop as after a transient exit, behind one warning that
names the count: `a connection ended without its exit arm; closing the tunnel peers it
left`. The QUIC peers are parked or ended as a transient exit does.

Before #4592 both maps were locals of `connect_once`. A `?` dropped them, and dropping a
WebRTC tunnel peer starts no close: its flows and their sockets stayed for the daemon's
life. An exit arm added later that forgets its sweep is caught by the same net.

⚠️ **A peer's own "closed" report can reach the next connection's loop, and is dropped
there.** The reap channel of #1754 is one per org loop
(`agents/roomlerd/src/signaling.rs:1389`), so that a report that lands in a reconnect
gap is not lost. With the closes off the loop, the report of a peer the sweep closed can
arrive after the next connection started. No map there holds its session, so the reap
arm reads "already gone" (`agents/roomlerd/src/signaling.rs:3893`). That rests on one
fact: a tunnel client offers a session id once (`crates/tunnel-core/src/driver.rs:1192`).

**What this does not change.** A remote-control session that cannot be kept at a
connection's end still closes inside the loop, within the same budget. That is FR-138's
order, in `docs/remote-control.md`.

Locked by lib tests (`cargo test -p roomlerd --lib -- tunnel_peers tunnel_closes`), five
of them shown red on the code before them:
`an_exit_a_dial_follows_does_not_wait_for_its_tunnel_peers`
(the caller waited 15 s for three closes that overran; now 0),
`tunnel_peers_left_behind_by_an_exit_still_close`,
`a_shutdown_waits_for_its_tunnel_peers_together` (3 s; now 1 s),
`a_sleep_closes_its_tunnel_peers_in_turn_and_does_not_wait`,
`a_tunnel_closes_lines_name_their_loops_org`,
`each_exit_says_how_its_tunnel_closes_run` (the rule, over every `ConnExit`) and
`an_exit_with_no_tunnel_peers_does_nothing`. #4592 adds
`tunnel_peers_a_connection_left_without_its_arm_close_after_it` (red with the net's sweep
taken out: no close starts) and `tunnel_peers_of_an_exit_that_ran_its_arm_leave_the_net_nothing`.

### ⚠️ A session that ends with a live flow ends that flow, both halves (#2129)

The two #1754 sections free the per-session *peer* when a session ends. They do
not free a *flow* still live at that moment — and that is the same leak again,
one layer in. A `webrtc-dc-v1` session torn down mid-flow left the flow's
[`run_flow`](../crates/tunnel-core/src/forward.rs) `forward.rs:661` hanging
**forever** on both ends: `pump_dc_to_tcp` ends only when its mailbox closes,
and the one sender lives in the DC's `on_message` closure that the flow's own
`dc: Arc<RTCDataChannel>` keeps alive; `pump_tcp_to_dc` ends only on a `read`
that an idle app never completes. So closing the peer could not actually free
its sockets — the live flow's DC reference kept the whole ICE/DTLS/SCTP set
bound. Field-measured client→exit on 0.4.133: **+13 UDP sockets per occurrence**
on a many-interface exit (the closed peer's whole host-candidate set), still
bound minutes later, with the dst socket left in **CLOSE-WAIT** and the app
getting no EOF.

**The rule: when a WebRTC-DC session ends, its live flows end — both halves,
promptly.** A session-scoped cancellation —
[`FlowCanceller`](../crates/tunnel-core/src/forward.rs) `forward.rs:530` →
[`FlowCancel`] `forward.rs:559` — is handed to every `run_flow`, which `select`s
it against its two pumps. When it fires both pumps are aborted: dropping each
pump's `TcpStream` half closes the local socket in **both** directions (the app
or the dst sees EOF/RST, no CLOSE-WAIT), and `run_flow` returns, releasing this
flow's DC reference so the peer's sockets are freed once the peer is closed. The
flow's `rc:tunnel.tcp.closed` reason is **`ServerTerminated`** — the session was
torn down, which is neither a clean `Eof` nor a socket `IoError`. A flow's handle can
also carry the flow's own end (`FlowCancel::with_end`, FR-163), which stops that flow
alone the same way while its session goes on
([below](#a-live-flow-ends-when-the-forward-gate-does-not-admit-it-fr-163)).

⚠️ **A mailbox close alone is not enough.** The demux's in-band
`HALF_CLOSE_MAGIC` path ends only `pump_dc_to_tcp`; `pump_tcp_to_dc` stays parked
on an idle `read`. Cancellation is what drives **both** halves — an idle app or a
target holding a half-open connection would otherwise still pin the flow.

Where it fires:

| End | Trigger | Where |
|---|---|---|
| exit | `AgentTunnelPeer::close` — the one method every real teardown reaches: the `rc:tunnel.terminate` arm, the #1754 reap, and the WS-disconnect sweep (`close_all_tunnel_peers`) | [`peer.rs:354`](../agents/roomlerd/src/tunnel/peer.rs), the handle passed to the flow at [`acceptor.rs:259`](../agents/roomlerd/src/tunnel/acceptor.rs) |
| client | the DC carrier being dropped (`kill_flow`, the session dying, a re-upgrade drain reaching zero, the standalone CLI's session end) — a `CancelOnDrop` in `Plane::Dc` fires it from `Drop` | [`driver.rs:494`](../crates/tunnel-core/src/driver.rs) · installed at `driver.rs:1288` |

⚠️ **The exclusion is `close`, not the loop exit.** The cancel is tied to
`AgentTunnelPeer::close`, so a peer that is **kept** — never closed, e.g. one
preserved across a control-WS reattach (R3, `tunnel_peers_survive_reattach`) —
keeps its live flows. Only a real teardown, which closes the peer, ends them.

⚠️ **An FR-86 drain is unaffected.** A draining carrier is dropped only once its
`active()` reaches 0 (§"Re-upgrade: probe → promote → drain"), so when its
`CancelOnDrop` fires there is no live flow to cancel — make-before-break still
never cuts an established connection.

Locked by lib tests, each shown red with a one-line `// NC2129-*` negative
control: `forward::tests::a_live_flow_ends_on_both_ends_when_its_session_is_cancelled`
(a real two-peer DC flow, both ends idle, cancelled → both see EOF within 2 s),
`driver::tests::dropping_a_dc_carrier_ends_its_live_connection` (the client
carrier drop), and `tunnel::peer::tests::closing_the_peer_ends_its_live_flows`
with its exclusion control `a_kept_peer_keeps_its_live_flows`
(`agents/roomlerd/src/tunnel/peer.rs`).

### A session the server ends itself closes its QUIC connection at the exit (#4542)

A session the server ends itself closes its QUIC connection at the exit, and so does
every end of the exit's own control connection, a roll among them, unless R3 parks the
exit's QUIC peers (#4721). A terminate the other half sends does not (FR-158 keeps those
sessions).

The server says which it is on the frame. `rc:tunnel.terminate` carries an additive
flag (`crates/remote_control/src/signaling.rs:3348`):

| Field | Type | Meaning |
|---|---|---|
| `session_id` | hex ObjectId | the session |
| `reason` | `CloseReason` | the taxonomy a flow's close uses |
| `close_connection` | bool; absent reads `false` | the exit closes this session's connection |

An exit without the field decodes the frame unchanged (`ServerMsg` has no
`deny_unknown_fields`), and the client ignores it.

**Which terminates carry it.** Every terminate the server sends the exit for a session
it ends itself, and no other:

| Path | `close_connection` | Where |
|---|---|---|
| a tunnel-client connection the server ends: the connection loop tells the exit at once, or the end does once 5 s pass without the loop's answer; the exit is told once, whoever gets there first, and the client is told after it | `true` | `exit_end` (`crates/modules/network/src/tunnel.rs:2506`), from the end-signal arm of `handle_tunnel_client_socket` (`:351`) and from `end_socket` (`:2787`); `signal_end` (`:2524`) sets the flag first and waits for that arm at most 5 s (`END_TOLD_WITHIN`, `:108`) |
| that connection's teardown, for a session the end has not told (one opened after it) | `true` | `Originator::exit_terminate` (`crates/modules/network/src/tunnel.rs:931`), which reads `Originator::server_ended`; a session the end told is told nothing more, on the client's ack or at the teardown (`Held::terminate`, `:819`) |
| an agent connection the server ends itself: `Hub::kick_removed_agent`, and a pod's round for a row it reads removed or quarantined (#4704), set the connection's `ServerEnded` in one step (`Hub::end_within_the_bound`, `crates/modules/fleet/src/hub/row_check.rs:128`), which `AgentCtx::server_ended` shares (`crates/core/src/agent_socket.rs:85`); the agent's relays from then on, and its teardown, which runs within 5 s of that step (#4670) | `true` | `relay_tunnel_client_msg_from_agent` (`crates/modules/network/src/tunnel.rs:3012`), `teardown_agent_originated_sessions` (`:3268`) |
| a kept session the server ends (FR-158 P2): nobody claimed it by `resume_by`, the sweep, a removed device (whose own client half on this pod ends with its connection's teardown, the row above), the other half of a refused claim, or a device's hello that did not claim it (the registration read) | `true` to the exit, `false` to the client | `exit_end_terminate` and `client_terminate` (`crates/modules/network/src/tunnel_resume.rs:353`, `:362`), from `finish_entry` (`:1144`) |
| a claim the server refuses (FR-158 P2), to the device that claimed | `true` for a claim as `exit`, `false` for one as `client` | `refusal` (`crates/modules/network/src/tunnel_resume.rs:344`) |
| every other relay and teardown: a socket that drops, a roll, a replacement, for a session that is not kept (a kept session's drop sends nothing, [below](#a-tunnel-session-outlives-its-control-sockets-for-a-window-fr-158-p2)) | `false` | the same sites |
| a push to a client (`terminate_agent_sessions_now`, the relays in `agent_arms.rs`) | `false` | `crates/modules/network/src/tunnel.rs:3372`, `crates/modules/network/src/agent_arms.rs` |

```mermaid
sequenceDiagram
    participant S as server
    participant X as exit agent
    participant C as client

    Note over S: the server ends a tunnel client's connection
    S->>X: rc:tunnel.terminate { close_connection: true }
    Note over X: AgentQuicPeer::end — connection closed (code 2), then flows stop
    S->>C: tells the client
    C->>S: ack (rc:tunnel.terminate)
    Note over S: the exit was told once — the ack ends the session here, and nothing is relayed
```

**What the exit does.** The `ServerMsg::TunnelTerminate` arm
(`agents/roomlerd/src/signaling.rs:6902`) hands the QUIC half to
`terminate_quic_session` (`:8190`), through `terminate_tunnel_quic_session` (`:8240`): a
session claimed from the exit's kept table and not yet answered leaves the table first, and
its terminate is handled as one with the flag (FR-158 P3a,
[below](#the-exit-keeps-its-sessions-for-the-window-p3a)):

- **with the flag**, `AgentQuicPeer::end` (`agents/roomlerd/src/tunnel/quic_peer.rs:666`):
  the connection closes with application code `2` (`SESSION_END_CODE`, `:60`, reason
  `session ended`, distinct from a failed auth's `1`); then every flow stops, its two
  halves aborted, which drops its destination socket and its streams. The close goes
  first, so each flow's client reads the end as that close and never as a finished
  stream (`SessionLink::end`, `:125`). The endpoint closes and the accept loop stops.
  The endpoint's UDP socket, and on the relayed flavours the TURN allocation, go once
  the closed connection drains. A peer R3 parked and reclaimed is ended the same way;
- **without it**, `AgentQuicPeer::close`, and the session's `SessionLink` is kept in
  `ENDED_QUIC_SESSIONS` (`agents/roomlerd/src/signaling.rs:8164`) for 60 s
  (`ENDED_SESSION_TTL`, at most 64 sessions a tenant, the oldest first out). A
  terminate with the flag that arrives after one without still reaches the session
  through it and ends it.

A `SessionLink` (`agents/roomlerd/src/tunnel/quic_peer.rs:89`) holds a `Weak` to the
connection and the stop every flow runs under (`run_flow_quic_until`,
`crates/tunnel-core/src/forward.rs:859`, for TCP; a `select` for UDP,
`agents/roomlerd/src/tunnel/acceptor.rs:642`), so a kept link holds no socket. A
forward still waiting for its stream (`take_flow`,
`agents/roomlerd/src/tunnel/quic_peer.rs:622` and `:635`) returns when the session
ends.

**The reap.** A #1754 reap (`ReapSignal::QuicConnEnded`) goes through `reap_quic_peer`
(`agents/roomlerd/src/signaling.rs:8222`, from the reap arm at `:3910`) to
`AgentQuicPeer::reap` (`agents/roomlerd/src/tunnel/quic_peer.rs:678`): when the
connection itself has ended (`close_reason()` is set), it ends the session as above.
When the connection is still up, it only closes the peer and keeps the session's link.
Since FR-158 P1 the accept loop ends only with its connection (#4501), so that branch is
a guard. A reap never closes a connection that is up.

Locked by lib tests: `a_tunnel_terminate_without_close_connection_decodes_unset` and
`a_tunnel_terminate_that_asks_to_close_decodes_on_an_agent_without_the_field`
(`crates/remote_control/src/signaling.rs`);
`a_terminate_that_asks_to_close_closes_the_connection_and_what_runs_on_it`,
`terminates_that_do_not_ask_and_a_drop_that_r3_parks_keep_the_connection_open`,
`a_terminate_that_asks_to_close_closes_a_peer_r3_kept`,
`a_terminate_that_asks_to_close_after_one_that_did_not_still_closes`,
`a_reap_on_a_live_connection_does_not_close_it`,
`a_terminate_that_asks_to_close_after_a_reap_of_a_live_connection_still_closes`,
`a_reap_of_a_connection_that_ended_stops_its_flows`,
`a_session_end_releases_what_the_exit_held_for_it` and the `org_map` cells, one for each
way out of the exit's map of QUIC peers, #4721 (`agents/roomlerd/src/signaling.rs`);
`a_session_end_stops_a_forward_waiting_for_its_stream` and
`an_ended_session_is_kept_for_its_ttl_and_the_oldest_goes_first`
(`agents/roomlerd/src/tunnel/quic_peer.rs`); the server side in
`crates/modules/network/src/tunnel.rs`, `crates/modules/fleet/src/hub.rs` and
`crates/core/src/agent_socket.rs`; and the integration cell `an_exit_is_asked_to_close_the_connection_of_a_session_the_server_ends`
(`crates/tests/src/tunnel_tests.rs`).

### A tunnel session outlives its control sockets for a window (FR-158 P2)

With a window, the server keeps a live quic-v1 tunnel session across the loss of either device's control
socket instead of ending it. The half whose socket dropped is **detached** until `resume_by`, the other half hears
nothing, and the session goes on. A claim in the device's next hello takes the half back, on this pod or another,
and the session carries forwards again; what nobody claims by `resume_by` ends. P2a built the window, the record, the
detach and every end. P2b builds the claim that resumes a session, its fencing, the forward requests held while the
exit is away, and the hello's registration read. The devices' half is P3: P3a builds the exit's
([below](#the-exit-keeps-its-sessions-for-the-window-p3a)), and P3b the client's
([below](#the-client-keeps-its-sessions-for-the-window-p3b)). A device advertises `tunnel-resume`
only while its own switch is on, which it is not by default, so nothing is kept until both devices of a session turn
it on, whatever the setting says ([FR-158](fr/FR-158-tunnel-session-outlives-control-sockets.md) §3.3).

| Switch | Where it lives | Default | Off |
|---|---|---|---|
| **The window**, `rc.tunnel_resume_secs` (`ROOMLER__RC__TUNNEL_RESUME_SECS`), in seconds | the server's config, read at boot (`crates/config/src/settings.rs:1142`); at most 120 s is announced (`capped_window`, `crates/modules/fleet/src/resume_scope.rs:496`) | 0: nothing is announced or recorded, the sweep does not run, a socket loss ends every session as before, a claim is refused with nothing read, and a device's removal reads nothing | 0, with the roll that restarts the pods |
| **The resume scope**, FR-138's list (`GET` / `PUT /api/admin/rc-resume-scope`) | `rc_resume_scope` | empty | a `PUT` without the device or org: each connection it covered is told a window of 0, which withdraws it |
| **The device's switch**, `tunnel_sessions_survive_reattach` (`ROOMLERD_TUNNEL_SESSIONS_SURVIVE_REATTACH`), which the hello says as the verb `tunnel-resume` in `AgentCaps.rpc` | the device's config, read at each connection's hello (`tunnel_sessions_survive_enabled`, `agents/roomlerd/src/signaling.rs:8380`); the device's own, never pushed ([remote-config.md](remote-config.md#6-shape)) | off | off on the device, then a restart: a connection without the verb is never told a window |

**Which sessions are kept** (`keepable`, `crates/modules/network/src/tunnel_resume.rs:212`): a quic-v1 session that
is live (its exit said `rc:tunnel.quic.ready`), opened by a device (a tunnel client's sessions are not kept), whose two
connections each hold a window, and whose devices the server has not ended. A webrtc-dc-v1 or quic-derp-v1 session,
one still in setup, and one whose exit holds no window take today's path.

**The window.** Fleet reads the scope once per hello for both windows (`resume_hello`,
`crates/modules/fleet/src/resume_scope.rs:380`; `windows_for`, `:447`) and sends
`rc:agent.tunnel_resume_window {secs}` right after FR-138's `rc:agent.resume_window`
(`crates/modules/fleet/src/socket.rs:401`), only to a connection that advertises the verb. Each connection holds its
window in a cell (`TunnelWindow`, `crates/core/src/agent_socket.rs:142`), shared by its context and the hub's entry. A
scope change sets the cell and tells the device again (`reannounce_tunnel`, `resume_scope.rs:478`;
`Hub::announce_tunnel_window`, `crates/modules/fleet/src/hub/resume.rs:400`), and a teardown reads its own
connection's window. The scope's `GET` and `PUT` answer `tunnel_window_secs` beside `window_secs`.

**The record.** `tunnel_sessions` (`TunnelSessionRecord`, `crates/remote_control/src/models.rs:5619`) holds one row
per kept session, `_id` the session id, inserted when the exit says ready (`on_quic_ready`, `tunnel_resume.rs:522`,
from the exit's frame before it is relayed). The insert is spawned, so the relay never waits on MongoDB:

| Field | Meaning |
|---|---|
| `tenant_id`, `owner_user_id`, `transport` | the org, the opener's owner, `quic-v1` |
| `client {kind: agent, id, conn, pod, attached_at, detached_at?}` | the opening device; `conn` is the connection that holds the half, null while it is away |
| `exit {agent_id, conn, pod, attached_at, detached_at?}` | the target device, in the same shape |
| `attach_seq` | the fencing number: 0 at the insert, bumped by each claim that resumes the session |
| `detached_at`, `resume_by` | the earliest detach of a half still away, and when the session ends unless claimed; absent while whole |
| `ended_at` (null while open), `end_reason`, `end_source` | the end: `client` · `exit` · `drop` · `removed` · `claim` · `timer` · `sweep` · `registration` |
| `expires_at` | always set (O7 b): the last attach plus 30 days while whole, `resume_by` plus a day while a half is away, `ended_at` plus a week once ended |

A session that stays whole for 30 days without one drop loses its row, and at its next drop it takes today's path.

**Detach.** A drop sends nothing to either device:

| A control socket drops | What the server does | Where |
|---|---|---|
| the opener's | its half is detached: `client.conn` cleared, `resume_by = now + window`, the reply path and the by-origin index dropped | `on_client_teardown` (`tunnel_resume.rs:644`), from `teardown_agent_originated_sessions` (`crates/modules/network/src/tunnel.rs:3268`) |
| the exit's | its half is detached the same way and leaves the device's by-target set, so today's path does not end it | `on_exit_teardown` (`tunnel_resume.rs:768`), before `terminate_sessions_targeting_agent` (`crates/modules/network/src/agent_socket.rs:368`) |
| either, on a connection with no window (a scope change can withdraw one), or one the server ended | the session ends as today, and its record ends (`drop`, or `removed`). At the exit's, today's path tells only an attached client, whose own terminate audits the close; when the client half is away, the teardown audits it, as `finish_entry` does (`exit_teardown`, `tunnel_resume.rs:780`; #4706) | the same |
| either, for a session whole for 30 days | the session ends as today, and nothing is written: the record may be gone | the same |

The detach's write is spawned and fenced (`TunnelSessionDao::detach`, `crates/services/src/dao/tunnel_session.rs:93`):
it matches only the open record at the number the pod holds, whose half names the connection that dropped.
`detached_at` and `resume_by` only go down (`$min`), so the first half away decides. The pod arms a timer for
`resume_by`.

**Every end.** Each end the server decides asks the exit to close the session's connection, and never the client
(#4542, [above](#a-session-the-server-ends-itself-closes-its-quic-connection-at-the-exit-4542)). The pod that holds
the session tells the exit device on its current connection to that pod, whether or not that connection holds the
half (`finish_entry`, `tunnel_resume.rs:1144`):

| What ends a kept session | `end_source` | The exit | The client | Where |
|---|---|---|---|---|
| nobody claims it by `resume_by`: the pod's timer, which reads the record and ends it at the number read | `timer` | told, `close_connection: true` | told, `false` | `on_timer` (`tunnel_resume.rs:1580`), armed at the detach |
| a record no pod ended by `resume_by` (its pod went away): the sweep, every `rc.presence_sweep_secs`, on one pod a cycle | `sweep` | the same, from the sweeping pod | the same | `run_sweep` (`:1679`), spawned by `spawn` (`:1647`) only while the window is on |
| a claim the server refuses at a check past the newest-connection gate: `resume_by` passed, a device removed, or a policy that no longer admits it ([the claim](#the-claim-p2b)) | `claim` | `true`: its refusal, or told when the client claimed | `false`: its refusal, or told when the exit claimed | `refuse_and_end` (`:2015`), from `answer_claims` (`:1733`) |
| a device's hello that does not claim it, while that connection is the device's newest, for a record created before that registration | `registration` | `true` | `false` | `spawn_registration_read` (`:2487`), from `answer_claims` (`:1733`) |
| one of its devices is removed, at once, connected or not (O7 a), while the window is on (`removal_reads`, `:2555`): at 0 a removal reads nothing | `removed` | `true` | `false` | `end_removed` (`:2579`), from `NetworkHooks::agent_removed` (`crates/modules/network/src/hooks.rs:47`), before the row delete and the kick. Like every end the server decides, the exit is asked to close and the end is audited once; the removed device's own client half, when attached to this pod, ends with its kick's teardown, which does both. What the removal does not finish here, past its `REMOVAL_BUDGET` (5 s, `tunnel_resume.rs:74`) or on another pod, ends at the kick's teardown or at `resume_by`, and is audited there too (#4706) |
| a device's own terminate | `client` or `exit` | relayed as today | relayed as today; an exit's own end of a kept session whose client is away ends the session there, and with no client to tell, nothing is relayed (its close is audited there) | `asked_end` (`:1084`); the exit's from `on_exit_frame` (`:1050`), before the relay |

Each end the server decides is fenced at the number the pod holds or read (`EndFence`,
`crates/services/src/dao/tunnel_session.rs:34`; the end at `resume_by` also on `resume_by <= now`), so a late write
from an older connection or pod matches nothing. A device's own terminate and a removal end the open record at any
number. A detach that matched nothing reads the record again and gives up only what its connection held
(`after_lost_write`, `tunnel_resume.rs:401`): an ended or absent record ends what this pod holds, a number moved by
the other half's claim is tried once more, and a half that moved to another connection is given up. A give-up takes
the entry only by compare-and-set, while its half is still away at a number no newer than the lost write's
(`gives_up`, `:1473`).

#### The claim (P2b)

A device names the sessions it kept in its hello
(`kept_tunnels: [{session_id, role: client | exit}]`, `crates/remote_control/src/signaling.rs:101`). A hello's claims
are its first 256 ids, each session once, the first naming winning (`MAX_TUNNEL_CLAIMS` and `tunnel_claims`,
`crates/modules/fleet/src/resume_scope.rs:459`, `:464`). The ids past them are treated as absent: they get no answer,
so the work a hello does stays bounded, as FR-138 leaves the ids past its `MAX_KEPT_READ` unread, and the
registration read ends their records as it ends every record the hello did not claim. Each claim is answered once, in
network's lifecycle `hello`, before the read loop starts (`answer_claims`,
`crates/modules/network/src/tunnel_resume.rs:1735`, from `crates/modules/network/src/agent_socket.rs:325`). At window
0 each is refused at once, with nothing read. With a window, each is decided from its record, eight at a time, under
one 5 s deadline (`CLAIM_DEADLINE`, `tunnel_resume.rs:69`). A decision only reads, so a claim not decided by then is
refused with nothing written. A refusal is `rc:tunnel.terminate {server_terminated}`, with `close_connection` true for
a claim as `exit` and false for one as `client` (`refusal`, `:344`). A claim that resumes is answered
`rc:tunnel.resumed {session_id}`. `decide_claim` (`:289`) asks for each fact only once every check before it has
passed (`decide_one`, `:1891`), and a fact that cannot be read counts as false:

| Check, in order | When it fails | The record |
|---|---|---|
| the record is read, is in the device's org, and names the device in the role the claim names | refused | nothing is written |
| it is open | refused | nothing is written |
| this connection is still the device's newest: the hub's entry for the device on this pod is this connection (`Hub::is_current_connection`, `crates/modules/fleet/src/hub/resume.rs:487`), and the device's presence names no other pod, read within 250 ms (`newest_connection`, `tunnel_resume.rs:1937`) | refused | nothing is written: a displaced connection's claims never write |
| `resume_by` has not passed, when the record has one | refused | ended at the number read (`claim`), and its other half on this pod is told |
| neither device was removed: both rows read as the agent socket checks them, in the session's org (`devices_live`, `:1960`) | refused | the same |
| the exit's org still admits the opener toward the exit: an active policy names the subject, built as each forward builds it (`forward_subject`, `crates/modules/network/src/tunnel.rs:1567`), and the exit, and allows a destination (`admits_any`, `crates/tunnel-core/src/policy.rs:161`; `admitted`, `tunnel_resume.rs:1984`) | refused | the same |
| every check passed | `rc:tunnel.resumed` | the commit, below |

A claim refused with the record's end goes on in a task of its own: the end, the other half's tell, then the
claimant's refusal (`refuse_and_end`, `:2015`). A claim that resumes does too (`commit_and_rebuild`, `:2077`). The
hello's deadline never cuts such a task short. The hello waits for them up to 2 s past it (`ANSWER_GRACE`, `:77`), and
one still running then answers its own claim. Each answer waits for room in the socket's own queue until that time,
with no guard held (`Claimant::answer`, `:1866`; `SocketQueue`, `crates/core/src/agent_socket.rs:94`;
`WsSender::send_when_room`, `crates/core/src/ws/writer.rs:327`). A message the server's other parts send a device goes
through the Hub's channel into that queue, and is dropped while the queue is full (#4687); an answer waits there
instead, so a hello's answers are written in order as the socket's writer drains them, and one is counted lost only
when the writer has made no room for it by then. An answer goes into the queue directly, so it can be written before a
message that the Hub's channel to the device still holds.

**The commit** (`TunnelSessionDao::commit_claim`, `crates/services/src/dao/tunnel_session.rs:136`, in the shape of
FR-138's `commit_resume`): one conditional update from the number read to the next, matching the open record at that
number whose `resume_by` has not passed. The claimed half takes the claiming connection and this pod, attached now.
Whether the session is whole is read from this pod's memory, never from the record (`whole_here`,
`tunnel_resume.rs:2060`):

| The other half | The commit writes |
|---|---|
| attached on this pod, and the record still names its connection | whole: `detached_at` and `resume_by` go, and `expires_at` is the attach plus 30 days |
| away, or attached on another pod | waiting: `resume_by` is lowered to `now + window` (set when the record has none, as on a record a dead pod left attached), so the wait is always bounded, and `expires_at` is a day past it |

A commit that matched nothing reads the record once more. Ended or gone, the claim is refused with nothing written;
past `resume_by`, it is refused with the record's end; otherwise, while this connection is still the device's newest,
it commits once more at the number read, and if not, it is refused with nothing written.

**The rebuild** (`rebuild`, `:2202`), under the entry's guard: the entry, made from the record when this pod holds
none (after a roll, the first claim on the survivor; `Kept::from_row`, `:137`); the claimed half's connection; the
entry's number, which only goes up; a client half's reply path and by-origin index; an exit half indexed again, as at
the open. A session whole on this pod loses its `resume_by`; one that waits keeps the earliest and arms its timer at
the new number. Then, outside the guard: a client half's session goes into its connection's map, out of an older
connection's on this pod (`ClientSessions::adopt`, `crates/modules/network/src/agent_socket.rs:72`); the directory
record is claimed for this pod; a session that became whole here after its commit waited is written whole
(`whole_again`, `tunnel_session.rs:191`); `rc:tunnel.resumed` is queued; and the forward requests held while the exit
was away are released. Three cases go otherwise:

| When | What happens |
|---|---|
| the commit made the session whole here, and the entry has gone since: an end took it | the entry is not made again from the record (`claimed_entry`, `tunnel_resume.rs:2342`). The record ends at the committed number (`claim`); both halves are told, whatever the write says: an exit claimant's client through its reply path, a client claimant's exit asked to close its connection; then the claimant hears its refusal (`whole_claim_lost`, `:2363`). A client claimant's half is in no connection's map, so the close's audit is written there, when that end matched |
| an exit half's connection is no longer open once the half is back in the device's set | the half is detached compare-and-set on that connection, as the connection's teardown detaches a half it holds (`exit_gone`, `:889`), and its id leaves the device's set; with no window, the session ends as that teardown ends it (`exit_claim_gone`, `:933`; `exit_conn_gone`, `:973`). Its held requests go through the forward path again |
| a client half's connection has closed before the session reached its map | `adopt` reads the connection under its lock before the insert, so the session goes into no map that the connection's teardown reads, and what that teardown does for a session in its map is done here, its `PeerClose` audit included (`claimed_conn_gone`, `:2167`) |

**Fencing.** Every write a pod decides carries the number it holds, and a write on a half the connection that held
it, so a late write from an older connection or pod matches nothing. After a claim on another pod, the first pod's
late detach changes nothing, and its entry gives the half up. An entry adopts a number only upward (`adopted`,
`tunnel_resume.rs:1483`): a claim on this pod can raise the entry's number between a lost write's read and its
adopt, and that number stands.

**A forward request while the exit is away** (`hold_forward`, `:1204`, from `handle_forward_request`,
`crates/modules/network/src/tunnel.rs:1703`, after the session's id checks and the origin check
([#4749](#a-forward-reads-its-origin-as-it-reads-its-exit-4749)), before the device's re-read):

| When | What happens |
|---|---|
| the session is kept, its exit is away, `resume_by` is ahead, and the request comes on the connection that holds the client half | it waits in the session's entry, neither refused nor relayed; nothing waits on the connection's lock |
| 64 are waiting already (`MAX_HELD`, `tunnel_resume.rs:1511`) | it goes on as today: it is relayed when the exit device has a connection, which does not hold the session's half, and answered as an absent device is when it has none |
| the exit's claim | after `rc:tunnel.resumed` is queued, each is replayed in order, in a task, through the whole forward path: the origin check, the device's re-read, the policy, the roles and the gate decide every flow again (`spawn_replay`, `:2463`; `replay_forward`, `tunnel.rs:1615`). One whose connection closed is skipped; one whose origin's connection the server has ended since is refused for its origin |
| the session ends first | the client hears the terminate, then each one is refused as a request for a missing session (`spawn_refuse_held`, `tunnel_resume.rs:1188`; `REJECT_REASON_NO_SESSION`) |
| the client half's connection drops | what that connection asked for goes with it |

**The registration read** (`spawn_registration_read`, `tunnel_resume.rs:2489`; `open_unclaimed_before`,
`tunnel_session.rs:217`). After the claims, while this connection is the device's newest, every open record naming the
device in either role that its hello did not claim, created before this registration, ends at the number read
(`registration`), oldest first, at most 256 a hello. The halves this pod holds are told, and the exit is asked to
close. FR-138's registration read is the model. The ids past a hello's first 256 count as not claimed.

So **a hello claims every session the device holds, attached or away** (P3's contract). A session the hello leaves
out is ended here, even one whose half is still attached on the device's older connection on this pod, as at a
hand-over, when the new connection's hello runs while the old one is still up.

**A split pair (O2).** A claim that finds the session's other half attached on another pod commits it waiting, so the
session ends at `resume_by` unless that half drops and is claimed here first. Each such claim is counted
(`split_claims`, `tunnel_resume.rs:88`) and logged with both pods (`note_split`, `:2415`).

Nobody claims the session:

```mermaid
sequenceDiagram
    participant C as client device
    participant S as server
    participant X as exit device
    Note over C,X: a live quic-v1 session, both devices announced a window
    X--xS: the exit's control socket drops
    Note over S: the exit's half detached: resume_by = now + window
    Note over S: nothing is sent to the client
    Note over S: resume_by passes, no claim
    S->>C: rc:tunnel.terminate { server_terminated }
```

A roll, and both halves claimed on the survivor, the client first:

```mermaid
sequenceDiagram
    participant C as client device
    participant A as pod A
    participant B as pod B
    participant X as exit device
    Note over A: A rolls: both control sockets drop, both halves detach
    C->>B: rc:agent.hello { kept_tunnels: [S as client] }
    B->>C: rc:tunnel.resumed { S }  (attach_seq 1, waiting for the exit)
    C->>B: rc:tunnel.tcp.request (held)
    X->>B: rc:agent.hello { kept_tunnels: [S as exit] }
    B->>X: rc:tunnel.resumed { S }  (attach_seq 2, whole)
    B->>X: rc:tunnel.tcp.forward (the held request, through the gate)
```

Locked by lib tests: `only_a_live_quic_session_opened_by_a_device_with_both_windows_is_kept`,
`a_claim_is_decided_from_its_row_as_the_table_says`, `a_refused_claim_asks_an_exit_to_close_and_never_a_client`,
`a_write_that_matched_nothing_gives_up_only_what_its_connection_held`,
`a_removal_reads_the_records_only_while_the_window_is_on`,
`an_exits_own_end_of_a_kept_session_whose_client_is_away_is_not_relayed`,
`a_lost_detach_gives_up_its_entry_only_while_its_half_is_still_away` and
`a_client_teardown_leaves_a_half_a_newer_connection_took_alone` (`crates/modules/network/src/tunnel_resume.rs`);
`a_tunnel_window_needs_the_setting_the_verb_and_the_scope`,
`a_scope_change_tells_only_the_connections_whose_tunnel_window_changes` and
`a_connection_without_the_verb_is_never_sent_a_tunnel_window` (`crates/modules/fleet/src/resume_scope.rs`);
`tunnel_resume_is_spelled_once_and_matched_by_equality` (`crates/remote_control/src/models.rs`),
`the_hello_names_kept_tunnels_only_when_it_kept_some`, `a_kept_tunnel_with_an_unknown_role_decodes_as_unknown` and
`the_tunnel_window_has_its_wire_shape` (`crates/remote_control/src/signaling.rs`); `the_tunnel_window_defaults_to_off`
(`crates/config/src/settings.rs`); and the integration cells A1-A12, A10b (a device removed while offline), A10c (a
removed exit whose client is away) and R2 (a hello's claims are answered in the hello) in
`crates/tests/src/tunnel_resume_tests.rs`. P2b's: `admits_any_needs_a_live_policy_naming_the_subject_and_the_exit`
(`crates/tunnel-core/src/policy.rs`); the P2b rows of `a_claim_is_decided_from_its_row_as_the_table_says`,
`adopt_moves_the_entrys_number_only_upward` and
`held_requests_are_capped_released_in_order_and_dropped_with_their_connection` (`tunnel_resume.rs`);
`the_tunnel_resumed_answer_has_its_wire_shape` (`signaling.rs`); and the integration cells B1-B8 in
`crates/tests/src/tunnel_resume_tests.rs`: a session claimed on the other pod after a roll that forwards again (B1),
a forward that waits for the exit's claim (B2) or is refused once the session ends (B3), a claim the policy no longer
admits (B4) or whose other device was removed (B5), a late detach from the older pod (B6), the registration read
(B7), and an exit's end that reaches its attached client (B8). The audit at an exit's teardown (#4706):
`an_exits_teardown_with_no_window_audits_the_close_of_a_session_whose_client_is_away`,
`after_the_servers_end_each_close_an_exits_teardown_meets_is_audited_once` and
`an_exits_teardown_audits_no_close_that_a_client_answers_or_that_does_not_end` (`tunnel_resume.rs`), each a teardown
run on the pod's two maps with what it starts recorded (`Spawns`, `tunnel_resume.rs:1348`).

#### The exit keeps its sessions for the window (P3a)

The exit device keeps the quic-v1 sessions it serves through the loss of its control socket, in its org loop's kept
table (`KeptTunnels`, `agents/roomlerd/src/tunnel/kept.rs:207`, owned by `run`,
`agents/roomlerd/src/signaling.rs:1477`, and lent to each connection), claims them in its next hello, and takes back
what the server answers. The client's half is P3b ([below](#the-client-keeps-its-sessions-for-the-window-p3b)): with
both, a session is kept through either device's redial and through a roll. The server keeps a session only while both
devices' connections hold a window, so the client device turns its switch on too.

The switch is read once a connection, at its hello (`signaling.rs:2462`), and the window is the last
`rc:agent.tunnel_resume_window` that connection heard (`set_window`, `kept.rs:279`): at most 120 s (`WINDOW_CAP`,
`agents/roomlerd/src/session_table.rs:71`), withdrawn by 0, and ignored with the switch off. What a connection's end
does to the sessions it serves as their exit is decided by the exit's kind, FR-138's (`ConnExit::kind`,
`session_table.rs:227`), in `detach` (`kept.rs:404`), called from `park_survived_quic_peers`
(`signaling.rs:8442`) at each arm's park, and from `run` (`signaling.rs:1711`) for an exit that skipped its arm:

| The connection ends | The switch on and a window | Otherwise |
|---|---|---|
| on a transient exit (an RX deadline, an unanswered keepalive, a read or write error, the server's close, a pong's RTT, a rekey) or a net-change one (a net-change probe or its reprobe, a failed ping, a hand-over) | each live quic-v1 session, direct or over TURN, is kept until now plus the window; a quic-derp-v1 session, and one whose QUIC connection already ended (#1754), ends | the table takes nothing: R3's park runs as before (`park_quic_peers`, `signaling.rs:8458`) |
| on a terminal exit (a shutdown, a goodbye, a key rotation, a sleep, a resume from suspend) | every session the table holds ends, and every session of the connection (`end_all`, `kept.rs:461`, at the shutdown, goodbye and key-rotation arms, `signaling.rs:2858`, `:6389`, `:7717`) | what the table holds ends; the connection's sessions end or park as before |
| by an exit that skipped its arm (a `?`) | every session of the connection ends | the connection's sessions close as before (`close_stranded_tunnel_peers`, `signaling.rs:7989`) |

In each row, a session claimed by the ending connection and not yet answered waits again with the deadline it was
kept with, window or not, unless the exit is terminal or its QUIC connection ended: a deadline is set once, at the
first detach (FR-138's M3).

**The claim** (`begin_connection`, `kept.rs:239`, at the hello, `signaling.rs:2465`). The hello says
`tunnel-resume` while the switch is on (`apply_tunnel_resume_word`, `kept.rs:88`, by equality, from
`Announcer::caps`, `signaling.rs:9154`) and names every kept session once, oldest session id first, as
`{session_id, role: exit}` (`kept_tunnels`, `signaling.rs:2544`). Before the hello the device ends what can no longer
be claimed: everything when it reads its switch off, and otherwise each session past its deadline or whose QUIC
connection ended, and each past the first 256 (`MAX_CLAIMS`, `kept.rs:56`, the server's `MAX_TUNNEL_CLAIMS`). What
the hello claimed is back in the connection's map before the connection reads its first frame (`adopt`, `kept.rs:299`,
at `signaling.rs:2737`), each with the deadline it was kept with, and waits there for its answer:

| The device hears | The exit |
|---|---|
| `rc:tunnel.resumed`, before the deadline | settles the claim: its timer stops, and the session goes on with no deadline until its next detach (`resumed`, `kept.rs:324`, from `answer_tunnel_resumed`, `signaling.rs:8265`) |
| `rc:tunnel.resumed` after the deadline, or for a session the device no longer holds | ends the session, and answers `rc:tunnel.terminate` |
| `rc:tunnel.resumed` again, for a session it settled | nothing |
| `rc:tunnel.terminate`, a refused claim among them | the claim leaves the table, and the session ends with its QUIC connection closed, whatever `close_connection` says (`settle`, `kept.rs:359`, from `terminate_tunnel_quic_session`, `signaling.rs:8240`) |
| nothing by the deadline | the session's timer ends it, whether or not a control socket is up, and only then reports `kept_deadline` on the org loop's reap channel (`Kept::new`, `kept.rs:124`; `ReapSignal::KeptDeadline`, `agents/roomlerd/src/tunnel/reap.rs:53`): a claim still in the connection's map leaves it, and the server is told, as at a #1754 reap. The reap arm skips the report for a claim settled or ended meanwhile (`reaped`, `kept.rs:377`, from `signaling.rs:3885`) |

**Either order.** The exit can hear the answer, its connection's window and a forward request the server held while
it was away in any order ([the claim](#the-claim-p2b)). A forward for a claimed session finds the session in the map
whichever comes first, and the answer is taken while the switch is on, whether or not the window has arrived: the
window decides only what the next detach keeps.

**Every way out of the table ends the peer** (`AgentQuicPeer::end`): its deadline, a terminal exit, a refused
claim, a QUIC connection that ended, the claim past 256, the switch read off, and the end of the org loop (`Drop`,
`kept.rs:504`). R3's stash (`tunnel_peers_survive_reattach`) is left as it is: while the table keeps, it takes the
connection's sessions first and R3 parks nothing, and otherwise R3 runs exactly as before.

An exit's redial, the client's socket up:

```mermaid
sequenceDiagram
    participant C as client device
    participant S as server
    participant X as exit device
    Note over C,X: a live quic-v1 session, both devices' switches on, both connections told a window
    X--xS: the exit's control socket drops: a transient or net-change exit
    Note over X: kept: the table holds the session until now + window
    Note over S: the exit's half detached until resume_by, and nothing is sent to the client
    C->>S: rc:tunnel.tcp.request (held while the exit is away)
    X->>S: rc:agent.hello { tunnel-resume, kept_tunnels: [sid as exit] }
    Note over X: the claim is in the connection's map before its first frame
    par in any order
        S->>X: rc:tunnel.resumed { sid }
    and
        S->>X: rc:agent.tunnel_resume_window { secs }
    and
        S->>X: rc:tunnel.tcp.forward (the held request)
    end
    Note over X: settled: its timer stops, and the session goes on
```

Locked by lib tests in `agents/roomlerd/src/tunnel/kept.rs`: `every_exit_keeps_or_ends_the_exits_peers_as_its_kind_says`,
`a_stranded_exit_ends_the_peers_it_left`, `a_derp_peer_and_a_corpse_are_never_kept`,
`a_kept_peer_ends_at_its_deadline_with_no_control_socket`,
`a_kept_deadline_is_set_once_and_survives_a_reconnect_without_a_window`,
`the_hello_claims_every_kept_exit_session_once_at_most_256_and_ends_the_rest`,
`a_hand_over_claims_what_the_old_socket_held`, `each_org_loops_table_keeps_and_claims_only_its_own_sessions`,
`an_adopted_peer_serves_a_forward_before_its_resumed_answer`,
`resumed_before_the_window_and_after_it_both_settle_the_claim`, `every_way_out_of_the_kept_table_ends_the_peer`,
`a_window_is_ignored_with_the_switch_off` and `the_tunnel_resume_word_follows_the_switch_by_equality`; in
`agents/roomlerd/src/signaling.rs`: `production_never_sets_tunnel_keep`, `every_park_names_its_exit`,
`a_resumed_answer_for_a_session_no_longer_held_is_answered_with_terminate`,
`a_refused_exit_claim_ends_the_peer_and_its_deadline` and
`the_hello_says_tunnel_resume_exactly_while_the_switch_is_on`; `tunnel_sessions_survive_reattach_set_echo_clear`
(`crates/agent-core/src/config_surface.rs`); and the integration cell B,
`an_in_flight_tunnel_connection_survives_its_exits_control_socket_cycling`
(`crates/tests/src/tunnel_survival_tests.rs:475`), run with both switches on: the pods announce a 60 s window to both
devices, which run with the switch on, and the forward runs the same session before and after the exit's redial.
Cells A, the roll, and C, the client's redial, run with P3b ([below](#the-client-keeps-its-sessions-for-the-window-p3b)).

#### The client keeps its sessions for the window (P3b)

The daemon's tunnel client keeps the quic-v1 sessions its flows serve through the loss of its control socket
(`TunnelClientHub`, `agents/roomlerd/src/tunnel/client_mgr.rs:125`, whose flows outlive each connection), claims them
in its next hello as `{session_id, role: client}`, and sends nothing for a claimed session until the server answers.
With P3a's exit, a session is kept through either device's redial and through a roll.

The switch is the device's own, the one P3a reads (`tunnel_sessions_survive_reattach`): read once a connection,
before its hello, it is handed to the hub too (`begin_connection`, `client_mgr.rs:479`, from `connect_once`,
`agents/roomlerd/src/signaling.rs:2468`). The window is the connection's last `rc:agent.tunnel_resume_window`, which
the hub reads on its way to the exit's arm (`set_window`, `client_mgr.rs:554`, from the hub's intercept, `:1278`): at
most 120 s (`WINDOW_CAP`), withdrawn by 0, and ignored with the switch off. The hub holds what it keeps in one table
(`Keep`, `client_mgr.rs:170`), each session away, claimed or resumed (`Held`, `:186`).

**At the socket's loss** (`detach`, `client_mgr.rs:644`, from `SinkGuard::drop`, `:1336`), for the session each flow
runs:

| The flow's session | The switch on and a window | Otherwise |
|---|---|---|
| quic-v1, serving (its carrier installed behind the flow's listener), its source still open | kept until now plus the window: its demux entry stays, and a timer ends it at the deadline (`arm_deadline`, `:1367`) | ends, as P1b ends it |
| quic-v1, kept by an earlier loss, its claim not answered | keeps the deadline that loss set: a deadline is set once (FR-138's M3) | the same |
| quic-v1, in setup, or its source ended | ends, as P1b ends it | the same |
| on another transport (webrtc-dc-v1, quic-derp-v1) | left as it was (P1b) | the same |

A session resumed after an earlier loss is kept again with a new deadline, and one no flow names any more ends.

**The connection's end** (`connection_ended`, `client_mgr.rs:614`, from `run`, `signaling.rs:1715`, with the exit
`run` took):

| The connection ended | The hub |
|---|---|
| on a transient or net-change exit | keeps what the loss kept |
| on a terminal exit (a shutdown, a goodbye, a key rotation, a sleep, a resume from suspend) | ends every session it keeps |
| by an exit that skipped its arm (a `?`) | ends what that connection's loss kept; a claim the connection left unanswered waits again with its own deadline |

**The claim.** Before the hello the hub ends what can no longer be claimed: everything when it reads the switch off,
and otherwise each session past its deadline or whose source ended, and each past the room the exit's claims leave in
the hello's 256 (`MAX_CLAIMS`, `agents/roomlerd/src/tunnel/kept.rs:56`). The hello names the rest once each, oldest
session id first, after the exit's (`kept_tunnels`, `signaling.rs:2552`), and each waits for its answer:

| The hub hears | What happens |
|---|---|
| `rc:tunnel.resumed`, before the deadline | settles the claim: its timer stops, the session holds no deadline until its next loss, and its sends go out on this socket (`resumed`, `client_mgr.rs:571`) |
| `rc:tunnel.resumed` after the deadline | the session ends there, and the frame passes on to the exit's arm, which answers `rc:tunnel.terminate` (P3a) |
| `rc:tunnel.resumed` for a session the hub does not keep | passes on to the exit's arm, as before |
| `rc:tunnel.resumed` again, for a session it settled | nothing |
| `rc:tunnel.terminate`, a refused claim among them | the session's source takes it, as it takes any terminate: the session ends, and its flow opens a new one |
| nothing by the deadline | the session's timer ends it, whether or not a control socket is up (`deadline_passed`, `client_mgr.rs:740`) |

**A kept session's sends wait until it is resumed** (`send_kept`, `client_mgr.rs:791`, from `DaemonSink::send`,
`:1432`): none goes out ahead of `rc:tunnel.resumed`.

| The session | A send |
|---|---|
| not kept | goes out on the socket the session was opened over, as before |
| resumed | goes out on the socket up now |
| away, or claimed and not answered | waits for the answer, at most 64 a session (`MAX_WAITING_SENDS`, `client_mgr.rs:164`, as many as the server holds for an exit that is away), and past them fails at once. A waiting send fails when the session ends, and at its deadline |
| a terminate, while away or claimed | ends the session, and is not sent. A removed flow (`kill_flow`, `client_mgr.rs:1147`) sends none for a session whose claim is not answered |

**The backstop** (`request_forward`, `crates/tunnel-core/src/driver.rs:2311`). A forward request whose answer times out
counts toward the session's P7 backstop, which ends the session at three in a row, only when it timed out on the
control socket it went out on: the sink's epoch (`TunnelSignalingSink::epoch`,
`crates/tunnel-core/src/signaling_link.rs:36`) did not move between the send and the timeout. The hub's sink reads the
losses its session was kept through (`DaemonSink::epoch`, `client_mgr.rs:1467`); every other sink keeps the default,
0, and counts every timeout as before.

**Every way out of the hub's kept sessions ends the session** (`end_taken`, `client_mgr.rs:761`): its deadline, a
terminal exit, a refused claim, an exit that skipped its arm (what that loss kept), a source that ended, the claim
past the room in 256, the switch read off, the flow's end of the session (`end_session`, `client_mgr.rs:2442`) and
the flow's removal. Its demux entry goes, so its source ends, its carrier reads dead and the flow's next cycle opens a
new session, as P1b's end does; its waiting sends fail.

A roll, both halves kept:

```mermaid
sequenceDiagram
    participant C as client device
    participant A as pod A
    participant B as pod B
    participant X as exit device
    Note over C,X: a live quic-v1 session, both devices' switches on, both connections told a window
    Note over A: A rolls: both control sockets drop
    Note over C: kept: the hub holds the session until now + window
    Note over X: kept: the table holds the session until now + window
    Note over C: a new local connection: its forward request waits
    C->>B: rc:agent.hello { tunnel-resume, kept_tunnels: [sid as client] }
    par in any order
        B->>C: rc:tunnel.resumed { sid }
    and
        B->>C: rc:agent.tunnel_resume_window { secs }
    end
    Note over C: settled: the waiting request goes out on this socket
    C->>B: rc:tunnel.tcp.request (held while the exit is away)
    X->>B: rc:agent.hello { tunnel-resume, kept_tunnels: [sid as exit] }
    par in any order
        B->>X: rc:tunnel.resumed { sid }
    and
        B->>X: rc:tunnel.tcp.forward (the held request)
    end
    Note over C,X: the same session, both halves settled
```

Locked by lib tests in `agents/roomlerd/src/tunnel/client_mgr.rs`:
`a_kept_quic_session_keeps_its_demux_entry_when_its_socket_drops`, `a_session_opened_as_its_socket_dropped_is_not_kept`,
`a_promoted_session_on_a_kept_route_is_kept_or_ended_as_it_was_live`, `a_kept_sessions_egress_follows_the_next_socket`,
`a_kept_sessions_send_waits_until_resumed_and_fails_at_its_deadline`,
`a_kept_session_ends_at_its_deadline_and_its_flow_reopens`, `a_terminal_exit_ends_the_kept_client_sessions`,
`a_stranded_exit_ends_the_client_sessions_its_loss_kept`, `the_hub_claims_its_kept_sessions_with_role_client`,
`resumed_is_consumed_by_the_hub_only_for_a_session_it_holds`, `a_kept_sessions_waiting_opens_are_capped`,
`the_client_keeps_only_with_the_switch_on_and_a_window`,
`a_kept_sessions_deadline_is_set_once_and_survives_a_reconnect_without_a_window` and
`every_way_out_of_the_clients_kept_table_ends_its_session`, beside P1b's three, which hold the path with the switch
off; in `crates/tunnel-core/src/driver.rs`: `a_request_lost_with_its_socket_does_not_count_toward_the_backstop` and
`a_timeout_on_the_socket_it_went_out_on_still_counts`. A macOS CI step runs the hub's cells
(`.github/workflows/ci.yml:1762`). And the integration cells in `crates/tests/src/tunnel_survival_tests.rs`, with both
switches on (`Switches::On`, `:172`): cell A, `an_in_flight_tunnel_connection_survives_a_rolled_pod` (`:401`), a roll
with three connections opening as the pod goes down, and cell C,
`an_in_flight_tunnel_connection_survives_its_clients_control_socket_cycling` (`:495`), in each of which the forward
runs the same session before and after. Two hold today's behaviour after a roll:
`after_a_rolled_pod_the_forward_serves_a_new_connection` (`:431`) on the default rig, and
`with_the_switch_off_a_window_changes_nothing` (`:452`), with the pods' window on and the devices' switch off, where
the flow opens a new session as it did before FR-158.

### An update waits for a flow that moves bytes (FR-156 P1)

An update restarts the daemon, and the restart ends every flow it runs. So a
flow is live work while it moves bytes: a flow that moved bytes, either way,
within the last 90 s defers an update as an open SSH connection does
([installation.md](installation.md#an-update-waits-for-live-work-3429)), and
one quiet for longer does not, so a forward left open and idle never holds the
fleet's updates.

- **One list for the process.** Each of the four runners (`run_flow`,
  `run_flow_quic`, `run_flow_udp_dc`, `run_flow_udp_quic`) lists its flow in
  `forward::flows()` for as long as it runs, held by a guard that leaves on a
  return, a panic or an aborted task. The exit side's handlers and the daemon's
  own forwards and SOCKS5 listeners all run these four; the netstack's SOCKS5
  front lists each CONNECT the same way.
- **A stamp beside the byte counts.** The pumps stamp the flow's `FlowStats`
  where they count bytes read from the app or the peer, before passing them on:
  one clock read and one relaxed store, no lock.
- **The clock counts the host's sleep** (`crates/tunnel-core/src/liveness.rs`),
  so a laptop that slept an hour does not read its last bytes as recent.
- `ROOMLERD_LIVE_WORK_PROOF=0` counts no flow, as before.

### ⚠️ The exit never awaits a TURN allocation on its signaling loop (#1761)

An exit agent serves every session of its org from **one** signaling loop
(`connect_once` in `agents/roomlerd/src/signaling.rs`): the control WS, the
outbound pump, the reap arm, every `rc:*` message. Until 0.4.112 the
`ServerMsg::TunnelQuicSetup` arm awaited `allocate_relay_from_ice` **inline** on
that loop whenever the server had minted coturn credentials (QUIC-over-TURN). On a
network where the relay ladder is slow — every UDP tier timing out before the
TLS tier answers — one allocation is ~20 s, and for those 20 s the loop reads
nothing: pings go unanswered, nothing is sent, no other session's setup runs, no
ICE, no terminate, no remote-control signaling. N routes opened together were
N × 20 s of backlog.

**Field, 2026-09-28, both ends 0.4.112.** A Windows client daemon holding four
declared routes to a corporate-laptop exit whose network blocks UDP (the overlay
reaches it over DERP/TCP — expected there). Its routes churned every ~90 s. The
exit's own log:

| Exit time (UTC) | Event |
|---|---|
| 18:32:39.9 · 18:33:00.2 · 18:33:20.5 · 18:33:40.8 | `agent QUIC peer ready` (QUIC-over-TURN) for four sessions — **exactly 20.3 s apart, strictly serial** |
| 18:33:40.76 | `agent QUIC-over-DERP peer ready` for a session the client opened at **18:33:02** and abandoned at **18:33:32** — the quic-derp branch is synchronous and instant, and still answered 38 s late, past the client's 30 s `QUIC_READY_TIMEOUT` (`crates/tunnel-core/src/driver.rs:286`) |
| 18:33:40.77–.80 | the WebRTC fallbacks' SDP answers, in the same burst, also late |
| 18:32:09 | `torn down agent QUIC tunnel peers on ws disconnect count=4` — the exit's control WS had dropped mid-backlog, its keepalives unanswered |

So the routes cycled QUIC → quic-derp → webrtc-dc → dead → re-open, and the
first diagnosis — "the quic-derp setup never reaches the exit" — was wrong: it
arrived, and answered after the client had given up.

**The fix.** The TURN branch spawns its allocation and returns at once; the peer
comes back to the loop on a per-org channel, and the loop inserts it and sends the
ready. The direct-bind and quic-derp branches are synchronous and stay inline.

```mermaid
sequenceDiagram
    participant S as roomler.ai
    participant L as exit: signaling loop
    participant T as setup task (spawned)
    participant C as client

    S->>L: rc:tunnel.quic.setup (TURN creds)
    L->>L: pending.begin(session) → attempt id
    L-->>T: spawn: allocate_relay_from_ice + setup_over_relay
    Note over L: keeps reading: pings, other setups, ICE, terminates…
    S->>L: rc:tunnel.quic.candidate (client's relayed addr)
    L->>L: buffered on the pending entry
    T-->>L: QuicSetupOutcome { session, attempt, peer } (per-org channel)
    L->>L: settle: attempt held & not cancelled → Ready
    L->>L: permit buffered candidates, insert into tunnel_quic_peers
    L->>S: rc:tunnel.quic.ready
    S->>C: relayed
```

The channel (`signaling.rs:1398`) has the #1754 reap channel's shape: created in
`signaling::run` **per org loop** — a process-global sender would land a secondary
org's peer in the primary's maps — borrowed into every `connect_once`, a sender
retained for the loop's life so the receiver never closes. The in-flight
bookkeeping is `PendingQuicSetups` (`agents/roomlerd/src/tunnel/quic_setup.rs`),
fresh per connection (`agents/roomlerd/src/signaling.rs:2746`) like the session maps, and free of I/O
so tests drive it directly:

| While a setup is in flight… | Rule | Where |
|---|---|---|
| `rc:tunnel.quic.candidate` for the session | **buffered** on the entry (≤ 16), permitted on the peer the moment it lands, **before** the ready goes out — without its TURN permission coturn drops the client's opening Initials, so a dropped candidate is a session that silently never connects | `agents/roomlerd/src/signaling.rs:6851-6859`, `quic_setup.rs:243` |
| `rc:tunnel.terminate` for the session | **cancel**: the result is `close()`d, never inserted (a peer in no map is closed by nobody — the #1754 class) | `agents/roomlerd/src/signaling.rs:6894`, `quic_setup.rs:258` |
| the result belongs to an attempt this connection does not hold — it finished after the control WS reconnected, or after a cancel-and-retry | **late**: `close()`d. Every attempt carries a process-unique id, checked on completion, so a stale result never evicts a newer attempt for the same session | `quic_setup.rs:272`, `agents/roomlerd/src/signaling.rs:3939` |
| a second `rc:tunnel.quic.setup` for a session whose first is live | **refused** (`AlreadyPending`, a warn, no ready): the server sends one setup per open, the first attempt already answers the session, and a second ~20 s allocation per duplicate would be an amplifier. After a cancel a new attempt may start; the old one's result is late | `quic_setup.rs:210` |
| more than 64 setups in flight on one connection | **refused** (`AtCapacity`, a warn, no ready — the client soft-falls back exactly as after a failed allocation). Each in-flight setup is one task and one allocation, so the cap is a socket bound: above the largest legitimate burst (every client daemon re-opening every declared route to this exit after a server roll), two orders of magnitude under the port-range exhaustion above | `quic_setup.rs:61` |
| the control WS ends | the entry map dies with the connection (one log line names how many were in flight); the results reach the next connection and are closed there. The #1754 teardown and R3 parking of the **maps** are unchanged | `quic_setup.rs:335` |

⚠️ **Closing a discarded peer is an abort, not a drop.** An `AgentQuicPeer` dropped
without `close()` keeps its accept task, its endpoint socket and its TURN allocation
until its one connection ends — never, for a client that never dials. And `close()`
aborts the accept task, so a late attempt's peer can never later report a
`quic_conn_ended` reap for a session id the maps by then hold a *newer* peer under.
A result the loop cannot receive at all (the org loop is gone) is closed by the task
itself (`quic_setup.rs:403`).

⚠️ **The task has its own deadline (120 s, `quic_setup.rs:74`) as a slot-leak guard
only.** The ladder bounds every step itself (~65 s worst case) and the client gave up
at 30 s; the deadline exists so a future ladder change that stalls cannot pin an
in-flight slot forever.

Locked by lib tests (`cargo test -p roomlerd --lib tunnel`, `tunnel::quic_setup`), each
shown red with a one-line negative control: `a_slow_turn_allocation_never_holds_the_loop`
(the allocator for session A parks until released; the TURN branch must return within
1 s regardless, session B's setup completes and is ready while A is parked, A lands
when released with its buffered candidate — red when the task's work is awaited inline
instead of spawned), `candidates_buffered_before_completion_are_returned_on_insert`
(red with the buffer's push removed), `a_cancel_before_completion_closes_never_inserts`
and `settle_closes_a_cancelled_or_late_peer_and_returns_the_held_one` (red when a
cancelled attempt inserts instead of closing — the latter watches the peer's accept
task actually end), `a_completion_with_no_entry_or_a_stale_attempt_is_closed_late`,
`a_duplicate_setup_is_refused_while_live_and_allowed_after_a_cancel`,
`the_in_flight_bound_refuses_the_extra_setup_until_one_completes` and
`a_result_the_loop_cannot_receive_is_closed_by_the_task`.

### An open to an exit that is not connected is answered at once (#4821)

After a server roll every client opens its sessions again at once, and an open can
reach a pod before the exit's control socket is back on it: that pod's hub does not
hold the exit, and no other pod holds a presence record for it. Until #4821 such an
open went on. The pod relayed the quic-v1 setup to no exit, warned
(`crates/modules/network/src/tunnel.rs:1365`), and answered `rc:tunnel.opened` with
quic-v1 anyway (`:1373`). The client waited its whole `QUIC_READY_TIMEOUT` (30 s,
`crates/tunnel-core/src/driver.rs:286`) for a ready that could not come, then opened
again forcing webrtc-dc-v1 (`agents/roomler-cli/src/forward.rs:336`), and `roomler
forward` stayed there until its session ended (a daemon flow re-upgrades later, FR-86
P2 below). A webrtc-dc-v1 open did no better: its offer reached no exit either
(`tunnel.rs:2393`), and the client waited `PEER_READY_TIMEOUT` (30 s, `driver.rs:277`).
The field read on 0.4.243 (#4821) saw a route's local port closed for about 34 s, and
counted eight of those warnings in the roll's first seconds.

Step 3d of `handle_tunnel_open` (`tunnel.rs:1134-1159`) answers such an open at once,
before a session exists:

| The exit, when the open arrives | The open's answer |
|---|---|
| held by this pod's hub | the open goes on as before, however slow the exit's setup is (#1761, above) |
| held by another pod, by a fresh presence record (step 3a½, `tunnel.rs:1024`) | `rc:error` `agent_on_other_pod`, as before: the client dials again and lands on the exit's pod |
| held by no pod | `rc:error` `agent_offline`, `device is not connected; retry the open`, with the open's nonce. No session starts |

```mermaid
sequenceDiagram
    participant C as client
    participant S as pod
    participant E as exit
    Note over S,E: a roll: the exit's control socket is not back yet
    C->>S: rc:tunnel.open (quic-v1, nonce)
    S-->>C: rc:error agent_offline (nonce), no session
    E->>S: rc:agent.hello
    Note over C: its backoff: 1 s, then 2 s, …
    C->>S: rc:tunnel.open (quic-v1, nonce)
    S->>E: rc:tunnel.quic.setup
    S-->>C: rc:tunnel.opened (quic-v1)
```

- **Every client retries it.** `refused_for_good` does not name `agent_offline`
  ([below](#a-refusal-that-cannot-heal-ends-the-client-4639)): `roomler forward` and
  `roomler socks5` retry on their backoff (1 s, doubling to 30 s), a daemon's flow on
  its ladder, and a client older than the classifier retried every open error. A retry
  asks for the transport its client wanted, so the first one after the exit's hello
  opens on quic-v1. A roll costs a route a few seconds of reconnect, not 30 s and its
  best transport.
- **It is remote control's answer to the same miss** (`agent_offline`,
  `crates/modules/remote/src/controller.rs:1079`): a device whose hello the pod has not
  registered yet is not connected at that moment, and the retry finds it.
- **The earlier answers keep their order.** Step 3d comes after the target's checks
  (steps 1 to 3a½), the opener's own row (3b) and a retired grant (3c), so a refusal
  that cannot heal is never turned into a retry. It reads the hub again rather than
  reuse step 3a½'s read, since 3a½'s Redis read (up to 250 ms) and 3b's row read come
  between.
- **What still waits.** The relay's warning stays for the instant between step 3d and
  the relay, and for an exit whose queue is full: such a client waits as before.
- **Counted.** Each answer is one `info` line, `tunnel open answered at once: the
  device is not connected`, and one more `tunnel_exit_offline_total` on
  `GET /api/cluster/status` (`crates/core/src/cluster/metrics.rs:26`,
  `crates/api/src/cluster/metrics.rs:57`), beside `tunnel_rehome_total`. After a roll
  the relay's warning should be rare, and this counter should rise instead.

| Cell (`crates/tests/src/tunnel_open_exit_not_connected_tests.rs`) | Locks |
|---|---|
| `an_open_to_an_exit_that_is_not_connected_is_answered_at_once_and_its_retry_opens_on_quic_v1` (`:141`) | a tunnel client's quic-v1 open to an exit that connected once and is gone: `agent_offline` with the nonce, and no session; with the exit back, the retry opens on quic-v1 and the exit hears the setup |
| `a_devices_open_to_an_exit_that_is_not_connected_is_answered_at_once_with_its_nonce` (`:201`) | a daemon's path: a device's open over its own control socket is answered the same, with its nonce, and no session starts |
| `an_open_to_a_connected_exit_opens_on_quic_v1_as_before` (`:244`) | the control: a connected exit opens on quic-v1, and hears the setup with the client's token |
| `an_open_to_an_exit_another_pod_holds_is_still_answered_agent_on_other_pod` (`:284`) | two pods: the rehome answer keeps its place for a quic-v1 open |
| `refusal::tests::every_other_code_and_a_lost_link_are_retried` (`crates/tunnel-core/src/refusal.rs:152`) | `agent_offline` is retried |

### The flow owns the listener; a session is a carrier (FR-86 P1)

Until 0.4.113 a tunnel session bound the route's loopback port itself and ran its
own accept loop (`run_webrtc_session` / `run_quic_session` in
`crates/tunnel-core/src/driver.rs`), spawning one task per accepted connection that
held `Arc`s to *that* session's DC pool or QUIC connection. Two consequences, both
field-visible on 2026-09-28 ([FR-86](fr/FR-86-tunnel-transport-reupgrade.md),
[#1769](https://github.com/gjovanov/roomler-ai/issues/1769)):

| Consequence | Why |
|---|---|
| A route that fell back to `webrtc-dc-v1` stayed there for hours while `quic-v1` through the same exit worked | a second session could never be established beside the first — both would bind `127.0.0.1:<port>` — so the only way to try the better transport was to end the session, which cuts every connection it carries |
| A client got `connection refused` during every reconnect | the port lived and died with the session: unbound from the moment one ended until the next reached its bind, which comes *after* `rc:tunnel.opened` and the 30 s pool-open / QUIC-ready wait — the whole ladder toward a slow or busy exit |

P1 splits the session in two and moves the port to the flow. It changes no wire
and nothing on the exit; its one visible effect is that a route no longer refuses
connections while it reconnects. What it enables is P2: a second carrier
established beside the first, promoted, the first drained.

| Piece | What it is | Where |
|---|---|---|
| `establish_tunnel_session` | everything a session did up to (not including) its bind — hello/open, the transport handshake, the DC pool open or the QUIC connection authenticated, the dispatcher task, the keepalive, the #1754 terminate guard — returning `Establishment::Established(carrier)`, or the same `QuicSetupFailed` soft-fall the ladder always keyed on | [`driver.rs:963`](../crates/tunnel-core/src/driver.rs) |
| `Carrier` | **one type for both transports** — they differ only in the plane they pump on, everything else (sink, session id, target, reply registry, the P7 backstop, the dispatcher, the guard) is the same object. `carry(tcp, peer_addr)` spawns exactly the per-connection task the accept loop used to; `active()` counts connections in flight; `dead()` is the accept loop's old exit arms (the dispatcher exited · the P7 backstop tripped · QUIC `conn.closed()`), sending the same `io_error` terminate the loops sent; **dropping it is the old end of the session function** — dispatcher aborted, peer closed, terminate sent | [`driver.rs:453`](../crates/tunnel-core/src/driver.rs) · `carry` `:614` · `dead` `:778` |
| `FlowListener` | the flow's port: bound **once**, an accept task hands each connection to the current carrier — or **holds** it while there is none — under one lock, so "no carrier ⇒ hold" and "install ⇒ drain the hold" cannot interleave to strand one, and (#1816) the hand-off itself — `carry`, which counts the connection — runs under that lock too, so it cannot interleave with a promotion's swap | [`flow_listener.rs:90`](../crates/tunnel-core/src/flow_listener.rs) · `install` `:150` · `offer` `:197` |
| `HoldPolicy` | the hold's bounds: at most **64** connections, each for at most **30 s**; past either bound the connection is **closed** (the client sees EOF), never refused | [`flow_listener.rs:67`](../crates/tunnel-core/src/flow_listener.rs) |
| the daemon's flow | binds once when its supervisor starts (a failed bind retries on the same ladder a failed session did), runs the transport ladder to a carrier, installs it, waits for `dead()`, clears, backs off — the port bound throughout | [`client_mgr.rs:1986`](../agents/roomlerd/src/tunnel/client_mgr.rs) `run_flow_supervisor` · `:2179` `run_flow_cycle` |
| the standalone CLI | `run_tunnel_session` composes establish + a private accept loop with a per-session bind, so `roomler forward` / `socks5` behave exactly as before | [`driver.rs:901`](../crates/tunnel-core/src/driver.rs) |

**A quic-v1 session ends with the control socket it was opened over** (#4501, FR-158
P1b). When the daemon's control WS drops, its `SinkGuard` ends every flow's quic-v1
session: the session's Source ends, its carrier reads `dead()`, and the flow's next
cycle opens a session on the next socket while the listener holds new connections.
One that becomes the flow's only as the socket drops (an open finishing then, or a
re-upgrade promoted after it) ends there (`end_if_its_socket_dropped`). A session on
another transport is left as it was. With FR-158's two switches on, a session that
serves is kept for its claim instead (P3b,
[above](#the-client-keeps-its-sessions-for-the-window-p3b)).

```mermaid
sequenceDiagram
    participant C as client app
    participant L as flow listener (bound once)
    participant A as carrier A
    participant S as flow supervisor
    participant B as carrier B

    A-->>S: dead(): dispatcher exited / P7 backstop / conn.closed()
    S->>L: clear()
    Note over L: the port stays bound, no carrier
    S->>A: drop — dispatcher aborted, peer closed, rc:tunnel.terminate
    C->>L: connect — the kernel accepts it
    L->>L: hold (≤ 64 held, ≤ 30 s each)
    S->>S: backoff, then the ladder: open → handshake → ready
    S->>L: install(B) — every held connection handed to B, flow = Up
    B->>C: the connection proceeds (SOCKS5 handshake / forward request)
```

⚠️ **`Up` still means "it serves", not "it is bound".** The flow's port is bound
before any session exists, so #1685's rule had to move one step: `FlowLive::mark_listening`
([`client_mgr.rs:349`](../agents/roomlerd/src/tunnel/client_mgr.rs)) now fires when a
carrier is **installed** — the same call that hands it the held connections — not from a
bind hook. A route to an offline node reads `backoff` exactly as before; a held connection
is not a serving route. (`SessionParams::on_listening` stays for `run_tunnel_session`'s
own per-session bind; the daemon passes `None`.)

⚠️ **Held is a different failure from refused, and the client sees it.** A connect now
succeeds at once and the first byte waits — up to 30 s — where before it got
`ECONNREFUSED` immediately. A client with an application timeout shorter than the
reconnect sees that timeout instead; one that retried on refusal no longer has to.

⚠️ **The bounds are the design.** 64 is above the burst a desktop app opening its pooled
connections makes, and small enough that a client hammering a route whose exit never
comes back cannot pile up sockets on the daemon. 30 s covers a full re-establishment (the
open's 15 s and the ready's 30 s are caps a healthy exit cuts to 1–5 s) and is under any
client timeout worth waiting out. Both are constants in P1, not config.

⚠️ **Nothing about #1754 moved.** The terminate guard is created at the same point
([`driver.rs:1064`](../crates/tunnel-core/src/driver.rs), the moment the session id is
known) and *moves into the carrier*, so an early `?`, a `QuicSetupFailed` soft-fall, the
carrier's drop and the `kill_flow` abort all still tell the exit, and `kill_flow`'s
synchronous fast path is unchanged. A killed flow drops its listener — the accept task is
an `AbortOnDrop` — and every held connection with it.

⚠️ **One dead signal came back.** The R4 derp-lead (`quic_over_turn_failing`, the
"lead with `quic-derp-v1` once QUIC-over-TURN failed on this path" heuristic) read the
flow's `transport` cell *after* `drive_one` had already cleared it — since it was written
(#711) — so it never fired. The supervisor now reads the carrier's own transport. It is
behind `TUNNEL_DERP_FALLBACK`, default off, so nothing changes on a default fleet.

Locked by lib tests, each shown red with a one-line negative control (`// NC86A`…):

| Test | What it locks | Red with |
|---|---|---|
| `flow_listener::tests::a_client_connecting_between_carriers_is_held_then_carried_never_refused` | the port is bound once across a carrier replacement; a client connecting in the gap is accepted and held — never refused, never closed — then carried by the next carrier with its bytes intact | NC86A: the accept task aborted on `clear()` (the listener dies with the session); NC86B: no hold (closed on arrival) |
| `…a_connection_held_past_the_wait_bound_is_closed` | the time bound: closed after `max_wait`, never handed to a later carrier | NC86D: no expiry |
| `…a_connection_beyond_the_count_bound_is_closed_and_the_held_ones_are_carried` | the count bound, and hand-off in arrival order | NC86C: no count bound |
| `…dropping_the_listener_releases_held_connections_and_unbinds_the_port` | a killed flow releases what it held and frees the port | NC86E: the accept task outlives the listener |
| `driver::tests::a_quic_carrier_carries_counts_dies_and_terminates`, `…is_dead_when_its_connection_closes` | a real QUIC carrier over a loopback pair: `carry` round-trips bytes through the real dispatcher, `active()` counts, `dead()` stays pending while healthy and resolves on the control channel closing / the connection closing (with the `io_error` terminate), the drop sends the guard's terminate | — (the refactor's own safety net: the pre-existing suites, unchanged) |
| `tunnel::client_mgr::tests::a_client_connecting_before_any_carrier_is_held_and_released_by_kill_flow` | the daemon path: `create_forward` binds before any session; a client is held while the flow reads `connecting`; `kill_flow` releases it and unbinds | NC86B · NC86E |
| `tunnel_tests::agent_daemon_originated_forward_reaches_target` (integration) | the real daemon-originated flow accepts a client while its open is in flight, and `kill_flow` releases it | NC86B |

### Re-upgrade: probe → promote → drain (FR-86 P2)

P1 makes a second carrier able to open beside the first. P2 uses that: a **declared
route** (`[[tunnel_routes]]`) that fell back to a lower transport probes for the best
one in the background and, when it works, switches to it **make-before-break** — an
established connection is never cut, and a new connection is never refused during the
switch. This is the field bug it fixes: after a client-daemon restart during an exit's
restart, two routes sat on `webrtc-dc-v1` for hours while `quic-v1` through the same
exit worked ([#1769](https://github.com/gjovanov/roomler-ai/issues/1769)).

Only the daemon's supervised flows re-upgrade (the standalone `roomler forward` CLI is
unchanged). The transport order is **`quic-v1` > `quic-derp-v1` > `webrtc-dc-v1`**
(`quic-derp-v1` counts only where `TUNNEL_DERP_FALLBACK` is on), and only an `auto`
flow probes — a pinned `--transport` is a decision and never probes.

```mermaid
sequenceDiagram
    participant L as flow listener
    participant A as carrier A (webrtc-dc, active)
    participant S as flow supervisor
    participant B as carrier B (quic-v1, candidate)
    participant X as exit agent
    Note over A: route fell back at open — A is below the best transport
    S->>S: probe timer fires (first at 60 s, then 2→5→15→60 min on failure)
    S->>X: open a candidate session requesting quic-v1 (background task)
    X-->>S: quic-v1 ready — candidate fully established
    S->>L: install(B) — new connections → B (atomic swap)
    S->>S: log "flow re-upgraded webrtc-dc-v1 → quic-v1", FlowLive.transport = quic-v1
    Note over A: DRAINING — no new connections, established ones keep flowing
    A-->>S: active() reached 0 (or A died)
    S->>X: drop A → rc:tunnel.terminate (the #35;1754 guard) — the exit frees its peer
```

The schedule (a pure [`ReupgradeBackoff`](../agents/roomlerd/src/tunnel/client_mgr.rs) ·
[`client_mgr.rs:1557`], mapped to deadlines by [`ProbeTimer`] `:1594`), reset on a netwatch
**Major** and after a **promotion**, at most **one candidate per flow** in flight:

| Failed probes | Next probe after |
|---|---|
| 0 (fresh below-best carrier) | 60 s |
| 1 | 2 min |
| 2 | 5 min |
| 3 | 15 min |
| 4+ | 60 min (cap) |

| Piece | What it is | Where |
|---|---|---|
| the probe gate | `auto` flow **and** kill switch on (`reupgrade_active`); a pinned transport never probes | [`client_mgr.rs:1637`](../agents/roomlerd/src/tunnel/client_mgr.rs) · ranking `better_transports` `:1657` |
| the candidate | a background task that runs the restricted ladder — only transports **better** than the active one, best first — over the shared agent WS, into a throwaway `FlowLive` so a failed/aborted probe never touches the live route's demux | [`spawn_candidate` `:1857`](../agents/roomlerd/src/tunnel/client_mgr.rs) · `establish_candidate` `:1894` · `CandidateGuard` `:1821` |
| promotion | `listener.install(candidate)` (new connections → candidate, atomically) + `FlowLive.transport`/`session_id` updated + one info line; the old carrier becomes draining | [`run_flow_cycle` `:2179`](../agents/roomlerd/src/tunnel/client_mgr.rs) |
| the drain | the old carrier keeps its established connections until `active()` hits 0 (or it dies), then is dropped → terminate → the exit frees its peer, and its demux entry is reaped — both from a guard, so an aborted reaper ends the same way | [`drain_carrier` `:1784`](../agents/roomlerd/src/tunnel/client_mgr.rs) · `DrainGuard` `:1755` · `spawn_drain` `:1812` · [`Carrier::drained`](../crates/tunnel-core/src/driver.rs) `driver.rs:594` |

⚠️ **A draining connection is NEVER cut, and there is no maximum drain time.** An RDP
session that lives for hours keeps its old carrier for hours. The old carrier is dropped
only when its own `active()` reaches 0 — signalled by a `Notify` the RAII in-flight
counter fires on the last decrement ([`Carrier::drained`], `driver.rs:594`), not by any
timer. Cutting it would defeat the whole point.

⚠️ **A draining carrier's end runs on every exit of its reaper — abort included**
([#1816](https://github.com/gjovanov/roomler-ai/issues/1816)). The end is two steps in
one order: drop the carrier (its terminate goes out, the #1754 guard), THEN reap its
demux entry. Both live in the `DrainGuard` the reaper owns, so `kill_flow` — which
aborts the supervisor, whose `drains` abort each reaper mid-`select!` — and the
supervisor's own returns end a draining carrier exactly as a finished drain does.
Before the guard the reap was the reaper's last line: an aborted reaper told the exit
but left `client_sessions[old_sid]` behind for the life of the daemon, and nothing
reaps such an entry lazily — the server forgets a session the client terminated and
never sends for it again.

⚠️ **The listener counts a connection on a carrier under the same lock that swaps
carriers** (#1816). `offer` calls `carry` — which counts the connection
(`InFlight::new`) synchronously, before it spawns — while holding the slot lock
`install` swaps under. So a connection is either counted on the old carrier before a
promotion, and that carrier's drain waits for it, or offered to the new one: a promotion
can never hand a connection to a carrier whose drain has already seen it at zero. (Before
this, `offer` cloned the `Arc`, released the lock, then carried; in those few µs
`install(new)` + `spawn_drain(old)` could close the old carrier under the very connection
it was about to count — the one cut P2 promises never happens.) The `Carry` contract
follows from it: `carry` must not block and must not call back into the listener.

⚠️ **A pinned `--transport` never probes.** `reupgrade_active` gates on
`pref == Auto`; `quic`/`webrtc` are decisions the operator made. `better_transports`
returns empty for an already-best (`quic-v1`) carrier, so a best carrier never probes
either.

⚠️ **Failure is isolated.** A candidate establishes into its own throwaway `FlowLive`
and its own `c`-prefixed nonce namespace, so a probe that fails, errors or is aborted
mid-flight never touches the live carrier, the listener or the flow's demux — its
`CandidateGuard` reaps its own pending-open / session entries, and its `TerminateOnDrop`
tells the exit. Only the backoff grows.

⚠️ **The kill switch is `ROOMLERD_TUNNEL_REUPGRADE=0`** (or the `tunnel_reupgrade`
config key). Off ⇒ no probe is ever opened and the flow behaves exactly as after P1.
Read once per serving epoch, so the env var flips it on the next cycle; the config key
applies on the next daemon restart.

⚠️ **The `--start-transport` flag is a TEST PIN, not an operational knob.**
`roomler forward --daemon --start-transport webrtc` forces the daemon's FIRST session
onto `webrtc-dc-v1` so the probe has a below-best carrier to upgrade, without restarting
daemons (later sessions and the probe behave as `auto`). It exists for the field
verification of AC7/AC8; normal routes omit it and start on the ladder.

⚠️ **After a promotion, the Flows table's byte/active counters are approximate for that
flow** until it next reconnects: the promoted (candidate) carrier keeps its own
throughput aggregate, deliberately, so a probe never disturbs the live route's counters
during the frequent probe-and-fail case. The **transport** column — the re-upgrade's
actual signal — updates immediately on promotion.

Locked by lib tests, each shown red with a one-line negative control:

| Test | What it locks | Red with |
|---|---|---|
| `client_mgr::tests::reupgrade_backoff_ladder_and_reset` | 60 s → 2/5/15/60 min cap, reset to 60 s | NC86P2N: `on_failure` a no-op |
| `…probe_timer_deadlines_follow_the_ladder` | the ladder mapped onto injected-time deadlines | — |
| `…transport_ranking_and_better_set` | the order, and "below best" only for webrtc-dc / quic-derp | — |
| `…reupgrade_gate_respects_pinned_and_kill_switch` | pinned never probes; kill switch off disables it | NC86P2K: gate ignores `pref` · NC86P2S: gate ignores the switch |
| `…kill_switch_reads_the_env` | `ROOMLERD_TUNNEL_REUPGRADE=0` turns probing off | NC86P2E: `reupgrade_enabled` hardcoded true |
| `…drain_carrier_keeps_the_old_carrier_until_active_reaches_zero` | the old carrier is not dropped while it carries a connection, and IS dropped at 0 | NC86P2P: drop the old carrier at promotion (promote-by-cut) |
| `…an_aborted_drain_reaper_still_reaps_its_demux_entry_carrier_first` | an ABORTED reaper drops the carrier AND reaps its demux entry — the carrier first (#1816) | NC1816-1: the reap on the reaper's last line (master) · NC1816-1b: the entry reaped before the carrier drops |
| `flow_listener::tests::install_cannot_complete_while_a_carry_on_the_old_carrier_is_in_progress` | `install(B)` waits for a `carry` in progress on A — the count and the swap serialise (#1816) | NC1816-2: carry after releasing the lock (master) |
| `driver::tests::make_before_break_a_keeps_flowing_while_b_takes_new_connections` | two real QUIC carriers behind one listener: A keeps flowing bytes after B is promoted; a new connection rides B; A drains | NC86P2A (listener ignores the promotion) |
| `driver::tests::a_carrier_is_drained_when_idle_and_pends_until_its_last_connection_ends` | `Carrier::drained` resolves only at 0 in-flight | — |

## Policy — two independent gates

1. **Server-side ACL** (`tunnel_policies`, default-deny): evaluated per flow open
   as *subject* (user / role / tunnel client / agent / all users) ×
   *target* (agent) × *destination* (`host:port`, protocol), the originator
   matched as [below](#who-a-forward-is-matched-as-3635). Read and written
   only by holders of `MANAGE_AGENTS` (the org's owner and admins), on the
   **Network → ACL** page's Tunnel ACL tab, as the overlay ACL is; every route, the
   list included, refuses a member without it 403 `forbidden`
   ([security-baseline.md](security-baseline.md#a-tunnel-policy-is-a-grant-manage_agents-reads-included)).
   The forward itself reads no permission bit: the policy is the grant, made to let
   people who hold no management bit reach what a holder named them for
   (`crates/modules/network/src/tunnel.rs:1744`). Every decision lands in
   `tunnel_audit` (90 d). A device the org
   removed is refused as a target while it is removed; if its machine enrolls
   again, the device is taken out of every live policy's subjects and targets
   before its row comes back, because it comes back as a new device (#3627). A
   policy left naming nobody grants nothing and stays in the list to edit.
   A destination host longer than 255 bytes is refused `acl_denied`, `destination host
   longer than 255 bytes`, before any policy is matched, for TCP and UDP and from every
   origin (`MAX_HOST_BYTES`, `crates/tunnel-core/src/policy.rs:207`, in
   `check_forward_request`, `:272`), and a pass that decides a live flow
   again applies the same rule: no name a resolver can resolve is that long, so each
   flow the gate admits fits the flow table
   ([below](#a-live-flow-ends-when-the-forward-gate-does-not-admit-it-fr-163)). Held by
   `policy::tests::a_host_longer_than_the_bound_is_refused_and_one_of_the_bound_is_decided_as_before`
   (`crates/tunnel-core/src/policy.rs:1525`).
2. **Agent-local `forward_acl`** (config.toml): the exit machine's own last word —
   it survives a compromised server. Empty-but-enabled means "trust the server".

### Who a forward is matched as (#3635)

A forward is matched in the org whose policies decide it, the target device's
(`policy_tenant`, `crates/modules/network/src/tunnel.rs:1738`); a forward from
another org is refused `cross_tenant` whatever those policies say. In that org the
originator is matched as the person it acts for, its `owner_user_id`:

| Originator | `UserId` | `RoleId` | `TunnelClientId` / `AgentId` | `AllUsers` |
|---|---|---|---|---|
| A tunnel client: `roomler` on its own socket, with its tunnel-client credential | the person who enrolled it; for a paired client, whoever approved the pairing | a role that person holds in the org | `TunnelClientId` = this client; an `AgentId` never matches it | yes |
| A device opening forwards over its own device socket: `forward --daemon`, a declared route, a supervised SOCKS5 listener ([tunnel-install.md](tunnel-install.md#declared-routes-daemon-supervised--p6)) | the device's owner, as read when the device's socket connected | a role the device's owner holds in the org | `AgentId` = this device; a `TunnelClientId` never matches it | yes |

The roles come from `forward_role_ids` (`crates/modules/network/src/tunnel.rs:1466`),
through `TenantDao::member_live_role_ids` (`crates/services/src/dao/tenant.rs:868`),
the same read every gate that matches a role makes
([permissions.md](permissions.md#which-roles-count-the-orgs-own-read-where-they-are-used)):

- **On every forward request**, never at enrollment or when the socket connects. A
  role given counts from the person's next forward, on a tunnel that is already open
  too; a role taken back, or the person's removal from the org, refuses the next one
  (`acl_denied`), and a live flow the gate then refuses ends
  ([below](#a-live-flow-ends-when-the-forward-gate-does-not-admit-it-fr-163)).
- **Only roles that org has count**: a role of another org, or one this org no longer
  has, satisfies no policy here.
- **Only when a live policy names a role.** Otherwise no role list could change the
  decision, and nothing is read.
- **A read that fails gives no roles**, with a WARN naming the origin
  (`tunnel forward: roles unreadable; role subjects will not match this forward`).
  Role subjects then match nobody on that forward, every other subject kind evaluates
  as before, and it never becomes an allow.
- **A device acts for its owner**, so it matches its owner's roles, and stops matching
  them once the owner is no longer a member of the org: they hold no role there. The
  device itself stays, because removing one is a device manager's decision.
- **A role is a group of people here.** The forward reads which roles the person
  holds, never a role's permission bits: the policy is the grant (item 1).

```mermaid
flowchart TD
    REQ["rc:tunnel.tcp.request / rc:tunnel.udp.request"] --> POL["read the live policies<br/>of the target device's org"]
    POL --> ANY{"does a live policy<br/>name a role?"}
    ANY -- no --> NONE["no roles, nothing read"]
    ANY -- yes --> READ["read the roles the owner holds in that org,<br/>keeping roles the org has"]
    READ -- read --> ROLES["those roles"]
    READ -- failed --> WARN["no roles + WARN"]
    NONE --> EVAL["evaluate: first match wins, default deny"]
    ROLES --> EVAL
    WARN --> EVAL
    EVAL -- allow --> FWD["relay the forward to the device"]
    EVAL -- deny --> REJ["reject: acl_denied"]
```

A `UserId` subject matches the owner only while that owner is a member of the org
(FR-163): `forward_subject` (`crates/modules/network/src/tunnel.rs:1567`) reads the
owner's membership on each forward, only while a live policy names the owner
(`names_person`, `:1503`), and a subject with no counted owner matches no `UserId`
subject (`crates/tunnel-core/src/policy.rs:130`). A read that fails refuses that
forward alone, `acl_denied` with `origin refused: the owner's membership could not be
read` and a WARN naming the origin; the session and the socket stay. The FR-158 claim
builds the same subject, so a claim is admitted by what admits a forward.

| Test | What it locks |
|---|---|
| `tunnel_role_subject_tests::a_role_subject_forwards_for_a_member_who_holds_the_role_and_for_no_one_else` (`crates/tests/src/tunnel_role_subject_tests.rs:297`) | a holder of the role forwards; a member without it is refused `acl_denied` |
| `access_ends_with_membership_tests::a_grant_naming_a_person_forwards_for_their_device_while_they_are_a_member` (`crates/tests/src/access_ends_with_membership_tests.rs:943`) | a device forwards through a grant naming its owner while the owner is a member; the owner removed, its next forward on the same session is refused `acl_denied`, while a grant to the device and one to all users forward |
| `tunnel::tests::only_a_live_policy_naming_the_owner_asks_for_the_owners_membership` (`crates/modules/network/src/tunnel.rs:5036`) | the owner's membership is read only while a live policy names the owner |
| `…::the_role_is_read_on_every_forward_so_losing_it_or_the_org_stops_the_next_one` (`:342`) | on one open session: the role taken back refuses, given back allows, the person removed from the org refuses |
| `…::a_device_forwards_on_its_owners_roles_until_its_owner_leaves_the_org` (`:398`) | a device forwards on its owner's role, and is refused once the owner left the org |
| `…::a_role_of_another_org_or_one_the_org_deleted_satisfies_no_policy_here` (`:455`) | a role of another org, and a role the org deleted, grant nothing here; the rule naming the other org's role is a stored one, because a policy write takes only the org's roles |
| `…::the_other_subject_kinds_forward_as_before` (`:539`) | user, tunnel client, all users and device subjects as before; a role-or-user policy still forwards through the user |
| `tunnel::tests` (`crates/modules/network/src/tunnel.rs:3590`) | no live role subject: no read; only a deleted role policy: no read; the roles read decide the role policy; a failed read: no roles, the WARN, no allow, while a user subject still allows |

### A forward reads its origin as it reads its exit (#4749)

Each forward request, `rc:tunnel.tcp.request` and `rc:tunnel.udp.request`, reads its
origin before the rest of the gate, as it reads its exit: in `handle_forward_request`
(`crates/modules/network/src/tunnel.rs:1688`), after the session checks and before a
kept session holds the request (`hold_forward`, `:1703`), so a held request's replay
(`replay_forward`, `:1615`) reads it again. The check, `check_origin` (`:1934`), reads:

| What it reads, in order | The forward is refused when | The read it costs |
|---|---|---|
| the end the server gave the origin's connection, `Originator::server_ended`, set once the server ends that connection itself ([above](#a-session-the-server-ends-itself-closes-its-quic-connection-at-the-exit-4542)) | the end is set; nothing more is read | none |
| a device origin's row | fleet's rule for a device refuses it (`refusal_reason`, as the device's own open asks it at [step 3b](#a-devices-own-open-is-answered-from-its-own-row-4639)), or the row cannot be read, a row that is gone included | none more: the exit row's own query reads both rows (`find_by_ids`; `device_ids`, `crates/modules/network/src/tunnel.rs:2015`; `device_rows`, `:2029`), one id when the device forwards to itself |
| a tunnel client's row | the admission rule refuses it, with the generation the client's socket was admitted at ([one rule](#one-rule-admits-a-tunnel-client-4574)), or the row cannot be read | one indexed read, the row deleted or not (`find_any_in_tenant`), beside the exit's (`forward_rows`, `crates/modules/network/src/tunnel.rs:1960`) |

- **The answer.** `rc:tunnel.tcp.reject` or `rc:tunnel.udp.reject`, kind `acl_denied`,
  with the reason `origin refused: <why>` (`REJECT_REASON_ORIGIN_REFUSED`,
  `crates/modules/network/src/tunnel.rs:1906`, the server's text alone): `the server
  ended its connection`, the rule's reason, or `its row could not be read`. The refusal
  is audited as every refused forward is, a `tcp_reject` row (`refuse_for_its_origin`,
  `:2063`), and the exit hears nothing of the flow.
- **One flow, never the session.** A client reads only `agent_error` with a
  session-death reason as a lost session (`is_session_gone_reject`,
  `crates/tunnel-core/src/driver.rs:205`), so on `acl_denied` it fails that one local
  connection and keeps its session. A row that cannot be read refuses that forward
  only: the socket stays open, and the next forward reads the row again.
- **The relays.** Once the server has ended the origin's connection, the three frames
  the server relays from a session's client to its exit, `rc:tunnel.sdp.offer`,
  `rc:tunnel.ice` and `rc:tunnel.quic.candidate`, are relayed no more (`relay_exit`,
  `crates/modules/network/src/tunnel.rs:2090`).
- **On every pod.** The check reads the origin's own connection and the rows, so it
  answers the same on whichever pod serves the forward.

| Test | What it locks |
|---|---|
| `tunnel_tests::a_forward_from_an_origin_the_server_has_ended_is_refused_and_its_exit_hears_nothing` (`crates/tests/src/tunnel_tests.rs:2688`) | a device whose connection the server ended, its row live: each TCP and UDP forward is refused `acl_denied` and audited, and the exit hears no forward, SDP offer, ICE or QUIC candidate up to the session's end |
| `…::a_forward_from_a_device_is_refused_while_its_row_refuses_it_or_cannot_be_read` (`:2634`) | quarantined and deleted refuse with the rule's reason, a row that is gone as unreadable; the session carries the next forward once the row is back |
| `…::a_forward_from_a_deleted_tunnel_client_is_refused_before_its_sockets_next_check` (`:2733`) | a deleted tunnel client's next forward is refused with the rule's reason while its socket is still served |
| `…::a_forward_from_a_live_origin_is_admitted_as_before` (`:2803`) | the control: a device's forwards to another device and to itself, and a tunnel client's, reach the exit |
| `tunnel_resume_tests::a_held_forward_from_an_origin_the_server_ended_is_refused_when_replayed` (`crates/tests/src/tunnel_resume_tests.rs:1221`) | a request held while the exit was away, replayed at the exit's claim after the server ended its origin's connection, is refused, and the exit hears no forward |
| `tunnel::tests` (`crates/modules/network/src/tunnel.rs:3701`) | an ended origin is refused with no read; a live origin's row is read once and refuses what its rule refuses or cannot read; one query for a device and its exit; the reject's kind and text; the relays' early return |

### A live flow ends when the forward gate does not admit it (FR-163)

A flow lives while the forward gate admits it. The pod whose gate admitted a flow
records it, and decides it again through the same gate at a change of membership or
rights and at each of its re-checks. A flow the gate does not admit is sent its end at
its exit, and at its origin when the origin is a device; a device that advertises
`tunnel-flow-end` ends that flow, while its session and the session's other flows go
on. The rule is the gate's, so nothing here admits a flow the gate would refuse, or
sends the end of one it would admit.

**The table** (`Flows`, `crates/modules/network/src/flows.rs:175`). A flow is recorded
once the gate admits it and its relay to the exit is sent (`record_flow`,
`crates/modules/network/src/tunnel.rs:1869`, called at `:1814`), by session, flow id
and protocol, with what the gate decided it on: the origin, its org and its owner, the
token generation a tunnel client's socket was admitted at, the exit, the org whose
policies decide, and the destination (`FlowSession`, `flows.rs:91`). It leaves the
table when its exit refuses it, when either side closes it, and when its session ends
on this pod (`remove`, `end_session`, `flows.rs:299`, `:317`). Each re-check first
drops the flows of a session this pod holds no part of: not its origin's reply path,
not in its exit's set of sessions and not kept (`recheck_here`, `flows.rs:1036`). The
table holds at most 4096 flows of one session (`MAX_FLOWS_PER_SESSION`,
`crates/tunnel-core/src/live_flows.rs:36`) and 262,144 in all (`MAX_FLOWS_PER_POD`,
`flows.rs:80`). A flow past either bound is admitted as the gate decided and is not
recorded, so no pass ends it: a session's bound is said once in a WARN (`flows.rs:246`),
and the pod's at most once a minute (`:275`). Every flow the gate admits fits the
table's host bound, 255 bytes, since the gate refuses a longer destination host
([above](#policy--two-independent-gates)); the table looks at the bound as well
(`MAX_HOST_BYTES`, `flows.rs:86`, looked at in `Flows::record`, `:223`), with a WARN at
most once a minute (`:292`).

**The decision** (`decide`, `crates/modules/network/src/flows.rs:813`) reads durable
state alone, each read on the primary whatever the connection string prefers, and
each once per pass (`Reads`, `flows.rs:606`):

| What it reads | The flow ends when | The read |
|---|---|---|
| a device origin's row | the row is gone, or fleet's rule for a device refuses it: deleted or quarantined (`refusal_reason`, as [step 3b](#a-devices-own-open-is-answered-from-its-own-row-4639) applies it) | one read for every device of the pass, exits and origins (`find_by_ids_on_the_primary`, `crates/services/src/dao/agent.rs:564`) |
| a tunnel client's row | the row is gone, the admission rule refuses it with the generation its socket was admitted at ([one rule](#one-rule-admits-a-tunnel-client-4574)), or its owner is not a member of its org | `find_any_in_tenant_on_the_primary` (`crates/services/src/dao/tunnel_client.rs:388`); the membership, `is_member_on_the_primary` (`crates/services/src/dao/tenant.rs:646`) |
| the exit's row | the row is gone, deleted or quarantined | the devices' read above |
| the org's live policies, and the subject, built by the gate's own builder (`forward_subject`, `crates/modules/network/src/tunnel.rs:1567`) | `check_forward_request` (`crates/tunnel-core/src/policy.rs:230`) refuses the flow: its host is longer than 255 bytes, or no live policy admits its subject to that exit, destination and protocol | `list_active_for_tenant_on_the_primary` (`crates/services/src/dao/tunnel_policy.rs:71`) |
| the owner's roles in that org, only when a live policy names a role | as the row above | `member_live_role_ids_on_the_primary` (`tenant.rs:879`) |
| the owner's membership of that org, only when a live policy names the owner | as the row above: a `UserId` subject matches the owner only while a member ([above](#who-a-forward-is-matched-as-3635)) | `is_member_on_the_primary` |

- **Nothing transient decides.** A socket's presence, the exit's presence, a kept
  session's hold or resume window, the server's end of a connection and the rate
  limits are not read here.
- ⚠️ **A read that fails decides nothing.** The flows that need it go on until the next
  pass. The pass writes one WARN for each read that failed, naming the read and the
  number of flows it left undecided (`rc access: a read the flows' decisions need
  failed; the flows it left undecided go on until the next re-check`, `Unreads::say`,
  `flows.rs:503`), at most `MAX_UNREAD_LINES` a pass (`flows.rs:478`: 10 000, the SSH
  pass's bound), then one WARN that counts the rest. A flow whose owner's roles cannot
  be read is decided without them: one the gate admits goes on, and one it would
  refuse is left as it is until the next pass, counted in the roles read's WARN.

**When.** The flows are decided in the same runs as the SSH grants, right after them
([roomler-ssh.md](roomler-ssh.md#a-granted-session-ends-with-its-persons-access-fr-163);
`crates/modules/network/src/access.rs:398`, `:432`, `:478`, `:501`):

| What changes | Where and when | Which flows |
|---|---|---|
| a removal from the org | on the pod that took the removal, 750 ms after it; then on every other pod that holds a socket of one of the org's devices, each 750 ms after it is asked over `PodBus` (`net.access_recheck`) | the person's: those whose owner they are, in the org whose policies decide them |
| a role given or taken, a role's permissions edited, a device's allow-list or owner edited, a device's SSH allow-list edited | the same, one run per org at a time on each pod | every flow the org's policies decide |
| every `rc.access_recheck_secs` (60 s) | each pod's re-check, from the database | every flow the pod records |

A policy edited or deleted starts no pass of its own (`delete_tunnel_policy`,
`crates/modules/network/src/routes/tunnel.rs:1320`): the flows it decides are decided
again at the pod's next re-check, as is everything else the gate reads.

**Within what time.** A flow is recorded on the pod whose gate admitted it, the one
that holds its origin's socket. When that pod took the change, the exit is sent the end
about a second after it, and when another pod took it, a little later, once that pod
asks. A pod that is not asked, because it holds no socket of the org's devices, or that
misses the message, sends the end at its own re-check, within `rc.access_recheck_secs`.
The device ends the flow when the frame arrives.

**The end** (`end_flow`, `crates/modules/network/src/flows.rs:955`; `Hub::tell_flow_end`,
`crates/modules/fleet/src/hub/access.rs:296`):

1. `rc:tunnel.tcp.end` or `rc:tunnel.udp.end` `{session_id, flow_id}`
   (`ServerMsg::TcpFlowEnd`, `UdpFlowEnd`, `crates/remote_control/src/signaling.rs:3679`,
   `:3688`) is sent to the flow's exit, and to its origin when the origin is another
   device, each through its connection, to this pod or to another (below).
2. It goes only to a device of the org whose policies decide the flow, on a connection
   that advertises `tunnel-flow-end` (`RpcCap::TunnelFlowEnd`,
   `crates/remote_control/src/models.rs:1309`), read at registration and at each caps
   announcement (`crates/modules/fleet/src/socket.rs:452`, `:1062`) and matched by
   equality. A connection without the verb is sent nothing, with a DEBUG line, and the
   flow goes on there.
3. Once per connection: the send and the connection's memory of it are one step under
   the hub entry's lock. A flow whose send failed, or whose device is connected to no
   pod, is sent at the next pass, and a device's next connection is told again.
   The memory holds 4096 flows a connection, the oldest forgotten first
   (`TOLD_PER_CONNECTION`, `hub/access.rs:331`); a flow told again ends nothing more.
4. A tunnel client is sent nothing: its exit ends the flow, and the client's end of it
   closes on the data path (below).
5. The record stays until a close or the session's end takes it out; the exit's close,
   with `server_terminated`, does.

```mermaid
sequenceDiagram
    participant P as Pod whose gate admitted the flow
    participant X as Exit device
    participant O as Device origin
    participant C as Tunnel client origin
    Note over P: a change of membership or rights, or the re-check
    P->>P: decide each recorded flow again through the forward gate
    P->>X: rc:tunnel.tcp.end / rc:tunnel.udp.end {session_id, flow_id}
    P->>O: the same, when the origin is a device
    X->>X: stop the flow, close its socket to the destination
    X-->>C: the flow's end on the data path
    X->>P: rc:tunnel.tcp.closed / rc:tunnel.udp.closed, server_terminated
    Note over P: the flow leaves the table
```

**A device connected to another pod (D11).** With R3's grace on
(`rc.tunnel_grace_secs` above 0; it is 0 by default), an exit whose control socket
comes back on another pod within the grace keeps its sessions, and the pod that
admitted their flows keeps their records, while the exit's socket is on the other pod.
A device origin can be connected to another pod too. So a pass tells each device on
whichever pod holds its socket: after its own tells, it reads the presence records of
the devices not connected to this pod, in one read, and asks the pod each record names
on the `PodBus` class `net.flow_end` (`ask_away`, `FLOW_END`,
`crates/modules/network/src/flows/other_pods.rs:397`, `:54`):

- one ask a device and a pass, naming each flow the device is to be told, at most 1024
  an ask (`MAX_FLOWS_PER_ASK`, `:57`), at most 16 asks at once (`MAX_ASKS_IN_FLIGHT`,
  `:60`), each within the bus's 2 s deadline;
- the asked pod decides nothing: it tells the device each flow through its own hub,
  once per connection and only for the org the ask names, and answers what each tell
  did (`answer_ask`, `:225`, answering from the module's init, `wire`, `:250`); with
  `rc.device_access_ends` off there, it tells nothing;
- the asking pod counts each end sent there as one sent here, and writes the flow's
  `rc access ended` line the first time the flow is told, whichever pod told it
  (`first_end`, `flows.rs:1000`);
- a device with no record, or a record naming the asking pod, is asked for nowhere,
  and the next pass tells it where it is connected then;
- records that cannot be read, and each pod that does not answer, are one WARN a pass
  with `alert = rc_access_unreached`; a pod that did not answer is asked no more in
  that pass, and the next pass asks again.

The record stays on the pod that admitted the flow until a close or the session's end
takes it out, so a later pass asks again and is answered that the connection was told
already.

```mermaid
sequenceDiagram
    participant P as Pod that admitted the flow
    participant R as Redis
    participant Q as Pod that holds the exit's socket
    participant X as Exit device
    Note over P: a pass refuses the flow, and the exit is not connected here
    P->>R: MGET the presence records of the devices not connected to P
    R-->>P: the exit's record names Q
    P->>Q: PodBus net.flow_end {tenant_id, agent_id, flows}
    Q->>X: rc:tunnel.tcp.end / rc:tunnel.udp.end, once per connection
    Q-->>P: told, for each flow: sent, already_told, no_verb, away, failed or off
    Note over P: each end sent is counted, and the flow's line written once
```

**On the device** (the arm, `agents/roomlerd/src/signaling.rs:7815`; `end_tunnel_flow`,
`:8324`): the flow ends at every end this process is of it, with `server_terminated`,
and its session and the session's other flows go on.

| The device is the flow's | What it does |
|---|---|
| exit, on webrtc-dc-v1 | stops the flow's pumps, closes its socket to the destination, sends the flow's in-band end marker so the other end of the flow closes too (`send_half_close`, `crates/tunnel-core/src/forward.rs:1398`), and reports the close, `rc:tunnel.tcp.closed` or `rc:tunnel.udp.closed` with `server_terminated` (`handle_forward_request`, `handle_udp_forward_request`, `agents/roomlerd/src/tunnel/acceptor.rs:164`, `:454`) |
| exit, on quic-v1 | stops the flow's pumps and drops its stream, whose send half then finishes and whose receive half stops, closes its socket to the destination, and reports the close the same way (`handle_forward_request_quic`, `handle_udp_forward_request_quic`, `acceptor.rs:303`, `:576`) |
| origin: `forward --daemon`, a declared route, a supervised SOCKS5 listener | ends the local connection or UDP flow, closes the exit's end on the data path as the exit closes the origin's, and reports the close (`crates/tunnel-core/src/driver.rs:1341`, `:2381`; UDP, `crates/tunnel-core/src/udp.rs:280`, `:368`) |

An end that comes before the exit has dialed means no dial: each of the four handlers
looks at the flow's end before it dials and races the dial against it (`unless_ended`,
`agents/roomlerd/src/tunnel/acceptor.rs:66`). A flow ended there is refused with the
refusal an exit already sends, `AclDenied` (`ENDED_BEFORE_ACCEPT`, `:61`), so the
origin's pending flow ends at once.

Each handler looks at the flow's end again once its dial is done, before it accepts the
flow: on webrtc-dc-v1 after it waits for its pool (`acceptor.rs:231`, `:517`), on quic-v1
at once (`:316`, `:589`). A flow ended in between is refused the same way, and the socket
it dialed closes.

- **The registry** (`crates/tunnel-core/src/live_flows.rs`). Each flow a process
  carries is held by session, flow id and protocol, with its own end (`FlowEnd`,
  `crates/tunnel-core/src/forward.rs:597`), which joins its session's cancel
  (`FlowCancel::with_end`, `forward.rs:570`): the flow stops as it stops at its
  session's end. An exit holds a flow from the arm that reads its request, before the
  handler runs (`exit_flow`, `agents/roomlerd/src/signaling.rs:8302`), and a client's
  driver from before it asks for the flow, so an end that follows the server's answer
  finds it. A flow leaves the registry when its handler returns. An end latches: a
  flow still dialing ends as it starts. An end for a flow the process does not carry,
  or one already ended, changes nothing (a DEBUG line); one that ends a flow writes an
  INFO line, `rc:tunnel flow ended at the server's word` (`signaling.rs:8339`).
- **The verb.** Every build advertises `tunnel-flow-end`
  (`agents/roomlerd/src/encode/caps.rs:5022`), and `ROOMLERD_ACCESS_ENDS=0` withdraws it
  at each announcement (`apply_flow_end_word`, `agents/roomlerd/src/signaling.rs:8946`),
  read as it is for `ssh-revoke`
  ([roomler-ssh.md](roomler-ssh.md#a-granted-session-ends-with-its-persons-access-fr-163)).
  While the switch is off, a frame that still arrives ends nothing, with a WARN, and
  the device reports no flows.

**A resumed session (D6).** A session kept while its exit was away (FR-158) can resume
on a pod that holds no record of its flows. After `rc:tunnel.resumed`, an exit with the
verb answers a claim it settles, and a repeated answer, with `rc:tunnel.flows
{session_id, flows}`: the flows of that session it carries as its exit and that are
not ended, each with its flow id, protocol and destination, at most 4096
(`report_tunnel_flows`, `agents/roomlerd/src/signaling.rs:8288`; `ClientMsg::TunnelFlows`,
`crates/remote_control/src/signaling.rs:1983`). The server takes the report only to end
flows (`take_report`, `crates/modules/network/src/flows.rs:1113`, from the device
socket's arm, `crates/modules/network/src/agent_socket.rs:171`):

- it is read only from the session's exit, a device of the session's org, for a
  session kept live on this pod; any other report is dropped, with a DEBUG line;
- its flows are recorded under the kept session's own origin, owner and org, never the
  report's, TCP and UDP only, at most 4096 (`report_session`, `record_report`,
  `flows.rs:1154`, `:1173`); a row whose host is longer than 255 bytes is dropped and
  counted before anything is recorded (`report_rows`, `:1075`);
- nothing is admitted or sent on its word: the next pass whose scope holds the flows
  decides them through the gate, the pod's re-check at the latest;
- with `rc.device_access_ends` off, nothing is read.

A server that does not know the tag ignores the frame and keeps the connection
(`crates/modules/fleet/src/socket.rs:1187`).

**The lines and the switch.** Each pod writes one INFO line per recorded flow, the
first time it has that flow's end sent, through its own hub or another pod's,
`rc access ended`, with `user`, `agent` (the exit), `session`, `flow`, `proto`, `dst`,
`cause` and `why` (`ended`,
`crates/modules/fleet/src/access.rs:116`). `rc.device_access_ends` (default `true`) is
the kill switch: off, no flow is recorded and none is ended. Who a new forward admits
does not depend on it.

| Test | What it locks |
|---|---|
| `access_ends_on_devices_tests::an_exit_back_on_another_pod_within_the_grace_is_sent_the_end` (`crates/tests/src/access_ends_on_devices_tests.rs:559`) | with R3's grace on, a tunnel client's flow through an exit whose control socket came back on the other pod within the grace: the pod that admitted the flow keeps its session and its record, and at a removal it has the exit sent the flow's end on the pod that holds the exit's socket, and counts it |
| `access_ends_forwards_tests::a_removal_ends_the_flows_the_holders_grant_admitted_and_no_other` (`crates/tests/src/access_ends_forwards_tests.rs:259`) | on webrtc-dc-v1 and quic-v1, TCP and UDP: within 10 s of a removal, the exit and the device origin are each sent the end of every flow a grant naming the owner admitted, and of no flow a grant to the device admits |
| `…::a_role_taken_ends_the_flow_the_role_admitted` (`:302`) | a role taken: the end of the flow a grant to that role admitted, and of no other |
| `…::a_pod_that_drops_the_message_ends_the_flow_at_its_recheck` (`:344`) | a pod that drops the change message sends the end at its re-check |
| `…::an_exit_without_the_word_is_sent_nothing` (`:408`) | an exit without `tunnel-flow-end` is sent nothing, and is counted once at each pass that refuses the flow, while the device origin, which has it, is sent its end once |
| `…::with_the_switch_off_nothing_ends` (`:456`) | with `rc.device_access_ends` off, no flow is recorded and none ends, while the removal refuses the person's next forward |
| `…::a_removal_closes_the_connection_the_holders_grant_admitted_and_no_other` (`:489`) | both devices' own signalling loops, over quic-v1: the connection a grant naming the owner admitted closes within 10 s of the removal, and one a grant to the device admits carries bytes on |
| `flows::tests` (`crates/modules/network/src/flows/tests.rs:392`) | the table on each close path, its bounds and its host bound, a pass's scope and the sweep, which keeps a kept session's flows while its exit is away; the decision's outcomes, each read once per pass, a read that fails and its one WARN a pass; the subject the gate and a pass build alike, for each kind of subject; a host longer than the bound refused by the gate and ended by a pass alike, TCP and UDP, and one of the bound admitted by both (`the_gate_and_a_pass_refuse_a_host_longer_than_the_bound_alike`, `:1865`); the end sent once per connection to the exit and a device origin, an exit without the verb, a device away; a report taken only from a kept session's exit, bounded, and decided by the gate |
| `hub::access::tests::a_flow_is_told_once_per_connection` (`crates/modules/fleet/src/hub/access.rs:695`), `…::a_flow_whose_send_failed_is_told_at_the_next_pass` (`:768`) | the connection's memory of the flows it was told |
| `dao::agent::tests::an_access_pass_reads_a_forwards_devices_on_the_primary`, `dao::tunnel_client::tests::an_access_pass_reads_a_forwards_tunnel_client_on_the_primary`, `dao::tenant::tests::an_access_pass_reads_a_membership_on_the_primary`, `dao::tunnel_policy::tests::an_access_pass_reads_an_orgs_policies_on_the_primary` | each of the pass's reads goes to the primary under a connection string that prefers otherwise |
| `flows::tests::a_device_on_another_pod_is_asked_for_there_once_a_pass_with_all_its_flows`, `…::a_device_with_no_record_or_one_naming_this_pod_is_asked_for_nowhere`, `…::an_ask_that_fails_is_one_warn_a_pass_and_is_asked_again_at_the_next`, `…::the_asked_pod_tells_through_its_hub_and_decides_nothing` (`crates/modules/network/src/flows/tests.rs:1189`, `:1271`, `:1320`, `:1396`) | a device on another pod asked for there once a pass, with all its flows, an exit and a device origin alike, and each end counted and its line written once; a device with no record, or one naming this pod, asked for nowhere; a pod that does not answer, and records that cannot be read, one WARN a pass each and asked again at the next; the asked pod's answer, told through its hub for the org the ask names, nothing with the switch off, and a body that is not an ask refused |
| `live_flows::tests` (`crates/tunnel-core/src/live_flows.rs:207`), `forward::tests::a_flows_own_end_resolves_its_handle_alone` (`crates/tunnel-core/src/forward.rs:2356`), `driver::tests::a_clients_flow_ended_alone_ends_at_the_exit_and_its_session_goes_on`, `…::a_clients_quic_flow_ended_alone_ends_and_its_session_goes_on` (`crates/tunnel-core/src/driver.rs:4351`, `:4414`) | the registry; a flow's own end resolves its handle alone; a client's flow ended alone closes at the exit on both data planes while its session goes on |
| `udp::tests::an_origins_dc_udp_flow_ends_at_the_servers_end`, `…::an_origins_quic_udp_flow_ends_at_the_servers_end` (`crates/tunnel-core/src/udp.rs:685`, `:728`) | an origin's UDP flow ends at the server's end, with `server_terminated`, on both data planes |
| `tunnel::peer::tests::the_dc_handlers_end_a_flow_at_its_own_end_and_the_session_goes_on` (`agents/roomlerd/src/tunnel/peer.rs:985`), `tunnel::acceptor::tests::the_quic_handlers_end_a_flow_at_its_own_end_and_the_session_goes_on` (`agents/roomlerd/src/tunnel/acceptor.rs:915`) | the exit's four handlers end one flow at its own end, with `server_terminated`, while a TCP flow of the session carries bytes |
| `tunnel::acceptor::tests::an_ended_flow_is_not_dialed_and_an_end_during_its_dial_drops_it`, `…::a_quic_tcp_flow_ended_before_its_accept_is_refused_and_never_dialed`, `…::a_quic_udp_flow_ended_before_its_accept_is_refused_and_never_accepted` (`agents/roomlerd/src/tunnel/acceptor.rs:1125`, `:1267`, `:1347`), `tunnel::peer::tests::a_dc_tcp_flow_ended_before_its_accept_is_refused_and_never_dialed`, `…::a_dc_udp_flow_ended_before_its_accept_is_refused_and_never_accepted` (`agents/roomlerd/src/tunnel/peer.rs:1235`, `:1330`) | a flow whose end came first is never dialed and is refused, on each of the four handlers, and an end during the dial drops it, while a flow not ended dials once |
| `tunnel::peer::tests::a_dc_tcp_flow_ended_after_its_dial_is_refused_and_its_connection_closed`, `…::a_dc_udp_flow_ended_after_its_dial_is_refused_and_never_accepted` (`agents/roomlerd/src/tunnel/peer.rs:1601`, `:1733`) | on webrtc-dc-v1, a flow whose end comes after its dial, while its handler waits for the pool, is refused when the pool opens and never accepted, and the TCP connection it dialed closes, while a flow not ended is accepted |
| `signaling::announce_tests::the_flow_end_word_follows_the_switch`, `…::a_flow_end_ends_its_flow_at_every_end_and_nothing_with_the_switch_off` (`agents/roomlerd/src/signaling.rs:15449`, `:15490`), `signaling::tests::tunnel_keep::a_resumed_session_that_goes_on_is_answered_with_its_exit_flows` (`:14135`) | the verb and its switch; the arm; the report after `rc:tunnel.resumed` |

### A retired agent-session grant is refused (FR-137)

Parked FR-90 let an agent session open a tunnel under a grant its vault signed,
presented as `net_grant` on `rc:tunnel.open`. That code is off master, but a
0.4.199 device still sends the field, and `ClientMsg` ignores a field it does not
know. Dropped from the wire, such an open would parse as the device's own and
reach whatever the device may reach. So:

- `net_grant` stays on `ClientMsg::TunnelOpen`, parse-only
  (`crates/remote_control/src/signaling.rs:1404`), and no build sends it;
- the server refuses any open that carries one, at step 3c
  (`crates/modules/network/src/tunnel.rs:1121`), before a tunnel session exists
  (step 4, `:1229`), with `rc:error {code: net_grant_refused}`
  (`NET_GRANT_REFUSED`, `signaling.rs:126`). An old device reads that code as the
  end of its grant, never as a reason to retry.

`a_tunnel_open_with_a_net_grant_is_refused`
(`crates/tests/src/parked_wire_tests.rs:89`) locks it. The field may go once no
agent at 0.4.199 or older is left (FR-137 D8). The other surfaces FR-90 left
reserved are listed in
[retired-names.md](retired-names.md#reserved-after-fr-90-was-parked-fr-137).

## How a tunnel client enrolls (#3328, FR-159)

`roomler enroll` and the setup wizard trade a single-use tunnel enrollment token for the
client's own credential at `POST /api/tunnel-client/enroll` (`enroll_tunnel_client`,
`crates/modules/network/src/routes/tunnel.rs:189`). The request carries no user
session: the enrollment acts for the person the token was minted for, and a row it makes
is theirs.

**Two ids name a client.**

| id | what it is | who sends it |
|---|---|---|
| `machine_id` | a hash of the client's name, the `HOSTNAME` variable (`COMPUTERNAME` on Windows, `unknown` when it is not set), the OS and the architecture (`derive_machine_id`, `agents/roomler-cli/src/cli.rs:1587`) | every client; every server keys by it |
| `instance_id` | 32 lowercase hex characters the install made at random and keeps on its machine ([FR-159](fr/FR-159-tunnel-client-identity.md) D1) | an FR-159 client, beside `machine_id` (D2): `roomler enroll` and the setup wizard from FR-159's P2 on ([below](#a-tunnel-clients-own-id-fr-159)) |

The `machine_id` is a guess at the machine. Where `HOSTNAME` is not set, two machines
enrolled under one name in one org send one hash, and the second lands on the first one's
row (#4479). The `instance_id` is the install's own. A row keeps the `machine_id` it was
made with for good, because the client's overlay node is keyed by it, and it holds an
`instance_id` once an FR-159 client has claimed it (`TunnelClient`,
`crates/remote_control/src/models.rs:3937`). A row an FR-159 client creates takes its
`instance_id` as its `machine_id` too (`create_row`, `routes/tunnel.rs:490`), so no legacy hash
ever finds it.

**The order.** Every refusal comes before the token is spent, and the token is spent once
on every path:

| # | step | refuses |
|---|---|---|
| 0 | the request's `instance_id`, while `rc.tunnel_instance_id` is on (`read_instance_id`, `tunnel_enrollment.rs:50`) | **400** unless it is 32 lowercase hex |
| 1 | the token is verified | 401 |
| 2 | the archived-org gate (#3042) | 403 |
| 3 | the token's person is still a member of its org | 403 `ENROLLER_LEFT_THE_ORG` |
| 4 | the rows, by each id, and the decision (`decide`) | the 409s, and the plan's cap (403) |
| 5 | the spend (`UsedTokenDao::spend`) | 401 spent before, 503 the ledger cannot answer |
| 6 | the write; the membership asked again; the credential minted at the row's `token_gen` | a race only (below) |

```mermaid
flowchart TD
    R["POST /api/tunnel-client/enroll"] --> I{"instance_id in the request?"}
    I -- "no: an older client" --> T["the row by machine_id: revive_scope, or the cap for a new row"]
    I -- "yes" --> A{"a row holds this instance_id?"}
    A -- "yes, live or removed" --> V["revived within revive_scope, or 409"]
    A -- "no" --> L{"a row has the request's machine_id?"}
    L -- "no" --> C["a row of its own: the cap, the spend, the insert"]
    L -- "yes, another install holds it" --> C
    L -- "yes, no install holds it" --> Q{"revive_scope"}
    Q -- "in scope" --> K["claimed: the revival and the instance_id in one update"]
    Q -- "live, someone else's" --> C
    Q -- "removed, out of scope" --> X["409 REMOVED_TUNNEL_CLIENT"]
    K -- "matched nothing: another install claimed it first" --> C
```

| request | the row found | outcome |
|---|---|---|
| no `instance_id` | by `machine_id`, or none | the path of before: revived within `revive_scope` or its 409, or a new row under the cap. No `instance_id` is written and no `keyed_by` answered |
| `instance_id` | a row holds it, live or removed | revived within `revive_scope`, or its 409 |
| `instance_id` | none holds it; a row has the request's `machine_id` and no `instance_id`, in scope | **claimed** |
| `instance_id` | that row is live and someone else's | a row of its own (D4) |
| `instance_id` | that row is removed, and out of scope | 409 `REMOVED_TUNNEL_CLIENT` (D4) |
| `instance_id` | that row holds another `instance_id` | a row of its own |
| `instance_id` | no row at all | a row of its own |

- **The decision is one pure function** (`decide`,
  `crates/modules/network/src/tunnel_enrollment.rs:216`) of the request, the row
  found by each id, the scope's answer and the cap's answer, and the table above is its
  test (`every_row_of_the_outcome_table`). It asks for the scope's answer, and then for
  the cap's, only when it needs one: an owner's revival reads neither, as before.
- **The owner scope stands.** Every revival, by either id, goes through `revive_scope`
  (`routes/tunnel.rs:414`), and the write holds the same scope (`ReviveScope`). An
  `instance_id` never revives another person's row. The one refusal FR-159 lifts is
  #4479's second case: an install that meets someone else's live row by the legacy hash
  alone gets a row of its own, which grants nothing a new name does not.
- **The plan's cap** counts a new row: a split (below) is one, a claim is not. A claim
  reads the cap anyway, before the spend, because a claim that loses its race becomes a
  new row; at the cap, that read counts a collision in `growth_daily` though the claim
  itself takes no slot.

**The claim** (`TunnelClientDao::claim`,
`crates/services/src/dao/tunnel_client.rs:172`) is today's revival with one more
field: one update that clears `deleted_at`, refreshes the OS and the version, and writes
the `instance_id`, and that matches only while the row holds none. It never writes
`machine_id`, so the overlay node keyed by it stays the row's, and it mints no new
`token_gen` (D3): the token comes at the row's generation, as every re-enrollment's does.
When the update matches nothing the DAO reads the row again to tell why:

| the row, read again | `Claim` | the route |
|---|---|---|
| holds another `instance_id` | `TakenByAnother` | a row of its own, under the cap read before the spend; at the cap, 403 (the token is spent by then) |
| holds this request's own `instance_id` (one config enrolling twice at once) | `Revived` | the row, revived within the scope: never a second insert, which the unique index would refuse |
| holds none, and the scope no longer holds (removed meanwhile) | `OutOfScope` | 409 `REMOVED_TUNNEL_CLIENT`, as a revival that lost its scope is |

**A row two machines share splits** over their two enrollments. The other machine keeps
working on the row with the token it has (D3), and moves to a row of its own at its own
next enrollment:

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

**The answers.**

| status | when | the sentence |
|---|---|---|
| 400 | an `instance_id` that is not 32 lowercase hex, with the switch on | `instance_id must be 32 lowercase hexadecimal characters` |
| 409 `SOMEONE_ELSES_TUNNEL_CLIENT` | an older client's `machine_id` (any request's, while the switch is off) names someone else's live row | enroll under a different name (the name is in the hash), or ask an administrator |
| 409 `SOMEONE_ELSES_TUNNEL_INSTANCE` (`routes/tunnel.rs:128`) | the row the request's `instance_id` holds is someone else's live row | another name changes nothing for that id: enroll from another configuration, or ask the client's owner or an administrator |
| 409 `REMOVED_TUNNEL_CLIENT` | a removed row, by either id, and the token's person does not hold `MANAGE_AGENTS` | only a device manager brings it back |
| 403 | the plan's cap, for a new row | `Tunnel-client limit reached …` |

**`keyed_by`** is in the answer to a request that carried an `instance_id`, and only there:
`instance_id`, or `machine_id` while the switch is off (`keyed_by`,
`tunnel_enrollment.rs:76`). A request without one is answered exactly as before,
and an older server never says it, which tells a newer client it was keyed the old way.
Today's clients ignore fields they do not know.

**The switch.**

| switch | default | off means |
|---|---|---|
| `rc.tunnel_instance_id` (`ROOMLER__RC__TUNNEL_INSTANCE_ID`, `crates/config/src/settings.rs:1163`) | on | every request is looked up as an older client's, by `machine_id` alone; no `instance_id` is written and none is refused 400; a request that carried one is answered `keyed_by: machine_id`. A row keyed by an instance id is then not found by the legacy hash, so its client gets a new row at its next enrollment: the switch is for a fault, not a setting to leave off |

The tests: the decision's table in `tunnel_enrollment.rs`, and the integration tests from
`two_installs_with_one_legacy_hash_get_two_rows` on in
`crates/tests/src/tunnel_enroll_tests.rs`, beside #3328's.

### A tunnel client's own id (FR-159)

`roomler enroll` and the setup wizard's tunnel role take the request's two ids from one
function, `enroll_ids` (`agents/roomler-cli/src/identity.rs:90`). The wizard passes them to
`tunnel_enroll::enroll` (`agents/roomler-setup/src/orchestrator_tunnel.rs:330`,
`crates/roomler-setup-core/src/tunnel_enroll.rs:105`), so its mechanics crate keeps no
tunnel dependency.

- **`machine_id`** is the legacy hash, byte for byte (`legacy_machine_id`,
  `agents/roomler-cli/src/cli.rs:1598`), pinned by a test to values computed from the
  derivation before FR-159. Its two environment reads stay in `cli.rs` (`hostname_lossy`,
  `:1617`), by design: they are part of the hash.
- **`instance_id`** is kept in a file of its own beside the config,
  `<config file name>.instance-id` (`id_file_path`, `identity.rs:73`): `config.toml.instance-id`,
  or beside the path `--config` names. Not inside `config.toml`: every released writer of that
  file replaces it whole or parses and saves it again, which drops a key it does not know. Two
  config files are two clients.

**The id file** holds two keys: `instance_id`, 32 lowercase hex from the OS's random source
(`fresh_id`, `identity.rs:239`), and `bound_to`, a table that holds, for each fact the OS
gives about the machine the id was made on, the SHA-256 of the tag
`roomler/tunnel-client-instance/v1`, the fact's name and its value, each followed by a 0 byte
(`fact_hash`, `identity.rs:261`). It is written owner-only and
replaced atomically, as the config is (`write_private_atomic`,
`agents/roomler-cli/src/config.rs:633`), and before the request, so a request whose answer was
lost sends the same id when it is tried again. The hash never leaves the machine.

| OS | the facts (`machine_facts`, `identity.rs:281`) |
|---|---|
| Linux | `gethostname(3)`, and `/etc/machine-id`, else `/var/lib/dbus/machine-id` |
| macOS | the root half's (`read_mac_hardware`, `crates/agent-core/src/machine.rs:403`): the `IOPlatformUUID`, and on a virtual Mac the permanent `en0` address. Never the host name, which follows the network |
| Windows | the computer name from `GetComputerNameExW(ComputerNamePhysicalDnsHostname)`, the type the setup wizard pre-fills as a device's name, and the `MachineGuid` through the 64-bit registry view (`read_windows_facts`, `machine.rs:102`). Nothing from a variable |

The host name is in the binding on Linux and Windows because it is what makes a renamed clone a
machine of its own. So a machine renamed there makes a new id at its next enrollment: its old
row stays in the organization's list, offline, and the line the enrollment prints names it
(`left_behind`, below).

A fact the machine does not have (no machine-id file, no `MachineGuid` value, a physical Mac's
`en0`) hashes as empty, so a machine that never had one keeps its id. A fact whose read failed
this time (any other error) is told apart from it (`machine_id_from`, `identity.rs:313`;
`mac_facts`, `:330`; `guid_read`, `crates/agent-core/src/machine.rs:175`):

- an enrollment compares only the facts it read: a read fact that differs makes a new id, and
  one that could not be read is skipped, never hashed as empty;
- after a failed read nothing is written. With no usable id file, with a file from another
  machine, or with a file and not one fact read, the request goes without an `instance_id`
  this time, and one line says why. The next enrollment that reads every fact makes the id.

```mermaid
flowchart TD
    E["an enrollment: roomler enroll, or the wizard's tunnel role"] --> S{"ROOMLER_TUNNEL_INSTANCE_ID=0?"}
    S -- "yes" --> O["no instance_id, said"]
    S -- "no" --> F{"the id file beside the config"}
    F -- "bound to this machine" --> K["its id"]
    F -- "none" --> M["a new id"]
    F -- "made on another machine or before a rename, or not an id" --> M2["a new id, said"]
    F -- "cannot be read" --> O2["no instance_id, said; the file is left"]
    M --> W{"written, owner-only and atomically?"}
    M2 --> W
    W -- "yes" --> R["the request: machine_id and instance_id"]
    W -- "no" --> O3["no instance_id, said"]
    K --> R
    O --> R0["the request: machine_id alone, as an older client's"]
    O2 --> R0
    O3 --> R0
```

`roomler enroll` checks the server URL before any of this, so a request that cannot be sent
makes no file.

**What the client says.**

| when | the line |
|---|---|
| no id: the switch is off, the file cannot be read, the OS gives no random bytes, or the file cannot be written | `Enrolling without this client's own id, as an older client does`, and why (`identity.rs:53`) |
| a file made on another machine or before this machine was renamed, or not an id, is replaced | the file, and why a new id is made |
| a request that carried an id is answered without `keyed_by`, or with `keyed_by: machine_id` | the server keyed the client the old way (an older server, or its switch is off); the client keeps its id, and its next enrollment against a server that reads it claims the row (`keyed_note`, `:351`) |
| a new id, where the config it replaces held another row's credential | that row, named by the old token's `sub`, read without verifying it, stays in the organization's list: remove it there if no other machine uses it (`left_behind`, `:379`). The line says the client enrolled with an id of its own only when the answer's `keyed_by` is `instance_id` |

`roomler enroll` prints each line. The wizard shows the first, the second and the fourth as
preflight warnings, and logs the third.

**Where the files live (D6).** On Windows the config and the id live in the local app-data
folder, under `%LOCALAPPDATA%` (`default_config_path`, `config.rs:102`, through
`ProjectDirs::config_local_dir`): an id bound to the machine it was made on must not follow a
roaming profile to other machines, and the config moves with it so that the two files stay
together. Before FR-159 the config was the same file under `%APPDATA%` (`roaming_config_path`,
`:130`); the paths are in [tunnel-install.md](tunnel-install.md#4-enroll-the-tunnel-client).
Linux and macOS keep their paths.

A config in the old place is settled once per start, before the config or the id is read or
written (`settled_config`, `config.rs:157`; `settle`, `:242`). The new place always wins, and
modification times decide nothing. Before anything in the old place is moved, copied, removed
or said not to be used, the two places are compared (`one_place`, `config.rs:279`):

| the old place | the new place | the result |
|---|---|---|
| nothing | anything | the new place, and nothing said |
| the new place's file under another name: one path, or folders that resolve to one (a link, or the two app-data folders set to one) | the same file | the new place, with nothing moved or removed and nothing said. When a folder cannot be resolved, nothing is touched either: the new place is used if it holds a config, else the old, and a warning says why (`uncompared`, `:293`) |
| a config | nothing | moved: renamed, else copied owner-only and atomically and then removed (`move_config`, `:335`). When neither can be done, the old place is used for this run, a warning says why, and the next start tries again. When the copy is made but the old file cannot be removed, the copy's hash is kept beside the new config, in `config.toml.old-copy` (`copy_marker`, `:470`; `remove_copy`, `:445`) |
| a config | a config | the new place. The old file is removed only when it is a copy: the bytes a failed removal marked, unchanged, so that a token renewed meanwhile changes nothing; or, with no mark, a token byte-equal to the new file's. A marked file whose bytes changed (a writer from before FR-159) is not a copy, and its mark goes; otherwise both stay, and a warning says once per start that the old one is not used, and which of the two to delete (`both_places`, `:388`). A token that cannot be read, or is empty, counts as another client's |
| a link or a folder | nothing | used where it is, never moved or removed, and said |
| a link or a folder | a config | the new place; the old one is left, and said not to be used |

- **Probes move nothing.** The wizard's Welcome probe and its preflight row find a config with
  `found_config_path` (`config.rs:200`): the new place, else the old.
- **A rollback.** A `roomler` or a setup wizard from before FR-159 knows only the old place.
  After the move, the older `roomler` finds no config until it is enrolled again, and an older
  wizard's fresh enrollment lands in the old place, where a newer client says it is not used.
- **A roaming profile used on several machines.** The first machine whose client moves the
  config keeps it. Once the profile has synced, the others find none, and each one enrolled
  there is a client of its own.
- **An uninstall** with `install.ps1 -Uninstall` keeps the client's `config` folder and removes
  the rest of its install folder (`scripts/install.ps1:595-603`).

| switch | off means |
|---|---|
| `ROOMLER_TUNNEL_INSTANCE_ID=0` on the client (`identity.rs:93`) | no id file is read or made, and the request carries no `instance_id`: the client enrolls as an older one does. The wizard takes it only when it is not elevated, as every `ROOMLER*` variable (`distrusted_variable`, `agents/roomler-setup/src/launch.rs:254`) |
| fail-open, always | an id file that cannot be read or written: the same, and the enrollment says why |
| `ROOMLER_TUNNEL_CONFIG_MOVE=0` on the client (`config.rs:163`) | the Windows move is off: nothing is moved, copied or removed, and the client uses the config in the new place when there is one, else the old place (`settle_unless_off`, `config.rs:220`). The wizard takes it only when it is not elevated, as the id's switch |

The tests: `identity.rs`'s; the move's in `config.rs`, each in a test's own folders;
`the_legacy_machine_id_is_masters_byte_for_byte` and
`the_enroll_request_carries_the_instance_id_when_there_is_one` in `cli.rs`; the wizard's
request and answer in `tunnel_enroll.rs`; `a_windows_machine_names_itself_from_the_os` in
`machine.rs`; and the wizard's `every_override_the_wizard_reads_is_refused_when_elevated`
(`launch.rs:777`), which scans `identity.rs` and `config.rs`.

## What ends a tunnel client

A tunnel client acts for the person whose enrollment token enrolled it, its
`owner_user_id`: the gate above matches it as that person (`AllUsers`, their
`UserId` grants, and the roles they hold in the org for `RoleId` grants), and its
overlay node is a peer of the org's mesh. For a paired client that person is
whoever approved the pairing, so an admin who mints the token for someone else's
laptop, or approves its pairing, owns that client.

Three things end one, all through one removal (`end_tunnel_client`,
`crates/modules/network/src/routes/tunnel.rs`): the row is tombstoned and its
`token_gen` advanced, THEN its overlay node is released, so the peers hear
`removes` and the address goes back to the pool. Tombstone first, because from there
a join on the socket the client still holds takes no address, and the release
cannot be followed by a lease nothing would release.

| What ends it | Where |
|---|---|
| A device manager removes it: `DELETE …/tunnel-client/{cid}` (`MANAGE_AGENTS`) | `delete_tunnel_client` |
| Its owner stops being a member of the org: an admin removes them, or they leave | `network`'s `MembershipLifecycle` hook, `crates/modules/network/src/membership.rs` |
| The org is archived (#3042) | `network`'s `TenantLifecycle` hook, `crates/modules/network/src/hooks.rs` |

From the tombstone on, a reconnect is told `rc:tunnel.revoked` and stops, an
`rc:tunnel.open` is answered `origin_revoked` (as a device's own open is, once the
device's row is deleted or quarantined:
[step 3b](#a-devices-own-open-is-answered-from-its-own-row-4639)), a renewal and the
agent roster answer 401 ([one rule](#one-rule-admits-a-tunnel-client-4574)), and the
client takes no address. Its open socket
closes at the next 60 s revocation poll, on whichever pod holds it, and each forward it
asks for meanwhile reads its row and is refused `acl_denied`
([the forward's origin check](#a-forward-reads-its-origin-as-it-reads-its-exit-4749)).
A grant through a role is read the same way: the forward reads the owner's roles in
the org on every request, and
a person who is no longer a member holds none there, so their next forward through a
`RoleId` grant is refused `acl_denied`
([above](#who-a-forward-is-matched-as-3635)).

- **The membership hook never stops the removal's cascade.** It tries every client,
  and logs one it could not finish at ERROR with `alert = membership_tunnel_end`: a
  tunnel-client write that failed must not keep the person in a live call or on the
  org's rooms, the holders after it in `HOOK_ORDER`. It also releases a lease one of
  the person's already removed clients still holds, so a second run finishes a first
  one that failed half-way.
- **An enrollment token acts for the person it was minted for**, so once they are no
  longer a member it enrolls nothing: 403, before the token is spent, nothing written.
  A pairing's token is the approver's and is refused the same way. The enrollment asks
  again after its write, so one that raced the removal leaves no row behind.
- **Clients whose owner is no longer a member**, left by a removal before this or by
  one the hook could not finish, are ended by
  [`POST /api/admin/tunnel-clients/prune`](api.md#platform-admin-platform_admins-objectid-allowlist-404-on-miss),
  an operator step that runs the removal's own cascade per (org, person). Every path
  refuses such a client too ([one rule](#one-rule-admits-a-tunnel-client-4574)).
- **Devices the person enrolled are not removed with them.** A device is not a tunnel
  client, and removing one stays a device manager's decision. Tunnel policies naming
  the person are left in place for an admin to edit. A device the person owns stops
  matching `RoleId` grants at once, because the forward reads its owner's roles in
  the org on every request and its owner holds none there any more. It stops matching
  a `UserId` grant that names the person the same way: the forward counts the owner
  only as a member of the org (FR-163,
  [who a forward is matched as](#who-a-forward-is-matched-as-3635)).

### One rule admits a tunnel client (#4574)

Every path that asks whether a tunnel client may act asks one rule,
`tunnel_admission::admission` (`crates/modules/network/src/tunnel_admission.rs:91`),
about the client's row, `tunnel_admission::refusal` (`:126`), and about its owner's
membership of its org, as the open's own check of an agent origin asks fleet's rule for
a device ([step 3b](#a-devices-own-open-is-answered-from-its-own-row-4639)). A tunnel
client acts for its owner, so it is admitted only while its owner is a member of its
org, read at each call (FR-163), with no switch. The row admits a token
while it is live, its status is `Online` or `Offline`, and the token's generation is
the row's `token_gen`. The rule reads the deletion first, then the status, then the
generation; `rc.token_generation_check` switches the generation test off. Every path
reads the row deleted or not (`find_any_in_tenant`), so a tombstone is an answer,
never a lookup failure.

| Asked by | The token's generation | When the rule refuses | When the row or the membership cannot be read | Where it asks |
|---|---|---|---|---|
| the socket's upgrade | the one the upgrade is handed | `rc:tunnel.revoked` with the rule's reason, then close 4003; the socket does not start | no frame; the socket is dropped | `ws_upgrade_tunnel_client`, `crates/modules/network/src/tunnel.rs:3526` |
| the 60 s check, on every tick while the socket is open | the one the upgrade admitted | the session's exit is told first, once, then `rc:tunnel.revoked` with the rule's reason; the socket closes, in bounded time ([below](#each-write-has-a-deadline-and-the-servers-end-is-bounded-4649)) | the socket stays open | `spawn_revocation_check`, `crates/modules/network/src/tunnel.rs:2839` |
| each `rc:tunnel.open` on the socket | the one the upgrade admitted | `rc:error` `origin_revoked` with the rule's reason; no session starts, and the session the socket holds is left as it is | `rc:error` `origin_lookup_failed`; no session starts | `open_refusal`, `crates/modules/network/src/tunnel.rs:2565` |
| each forward request on the socket ([the forward's origin check](#a-forward-reads-its-origin-as-it-reads-its-exit-4749)) | the one the upgrade admitted | the forward's reject, `acl_denied` with `origin refused: ` and the rule's reason; the exit hears nothing, and the session and the socket stay | the same reject, with `origin refused: its row could not be read`; the server's WARN line names the read that failed | `forward_rows`, `crates/modules/network/src/tunnel.rs:1988` |
| the client's HTTP routes, `POST /api/tunnel-client/renew` and `GET /api/tunnel-client/agents` | the request's | 401 with the rule's reason | 500; a row that does not exist is 401 `no such tunnel client` | `accepted_tunnel_client`, `crates/modules/network/src/routes/tunnel.rs:602` |

The rule's reasons are `tunnel client has been deleted`, `tunnel client is
quarantined`, `tunnel client is unenrolled`, the generation test's own, and
`tunnel client's owner is not a member of its organization`
(`crates/modules/network/src/tunnel_admission.rs:78`), which writes one INFO line,
`tunnel client refused`, with `cause` = `member_removed`. Every tunnel
client reads the open's two codes through one classifier, by the code and never by an
error's text ([below](#a-refusal-that-cannot-heal-ends-the-client-4639)):
`origin_revoked` is a refusal that cannot heal, and `origin_lookup_failed`, like every
code the classifier does not name, is retried. `roomler forward` and `roomler socks5`,
which hold a tunnel-client socket, end on `origin_revoked` and on the upgrade's
`rc:tunnel.revoked`, so the first dial a removed client makes is its last.

### A device's own open is answered from its own row (#4639)

A device that opens a tunnel over its own agent socket, a daemon's flow (a declared
route, or a forward or SOCKS5 listener handed to the daemon with `--daemon`), is not a
tunnel client, and the rule above does not ask about it. Step 3b of
`handle_tunnel_open` (`crates/modules/network/src/tunnel.rs:1103`) asks
`agent_origin_refusal` (`:2605`) instead, which splits its answer as `open_refusal`
does: the device's row is read deleted or not (`find_by_id`), and judged by fleet's
one rule for a device, `refusal_reason` (`crates/modules/fleet/src/auth_agent.rs:60`),
which reads the deletion before the status.

| The device's row | The open's answer |
|---|---|
| deleted, quarantined, or both | `rc:error` `origin_revoked` with the rule's reason: `device has been deleted` for a tombstone, whatever its status, and `device is quarantined` otherwise. No session starts |
| cannot be read, a row that is gone included | `rc:error` `origin_lookup_failed`, with `originating device could not be read; retry the open`. No session starts |
| live | the open goes on past step 3b |

- **The target's checks come first** (steps 1 to 3a½), so an open toward a device of
  another org is answered `cross_tenant`, whatever the opener's own row says.
- **Who reads the two codes.** `roomlerd`'s flow reads them through the classifier
  ([below](#a-refusal-that-cannot-heal-ends-the-client-4639)): `origin_revoked` stops
  the flow, which opens once more at the next control socket the server accepts, and
  `origin_lookup_failed` is retried. A daemon that predates the classifier sorts by
  text: it reads `revoked` in `origin_revoked` and stops the flow with no re-arm, so
  only `route enable`, a new flow or a restart brings it back.
- **A refused row reaches step 3b between the row's write and the daemon's stop on the
  goodbye.** That window is at most the removal's bound: the server ends the device's
  control socket within 5 s of the kick
  ([`device-credentials.md`](device-credentials.md#a-connected-device-is-told-at-once-and-its-socket-ends-within-5-s-2267-4670)).
  A removal writes the row before it tells the device `rc:goodbye`
  (`remove_agent_device`, `crates/modules/fleet/src/removal.rs:52`), as an org's
  archive does for each of its devices, and the daemon stops on the goodbye: it exits 7
  for its primary org, and a secondary org's loop ends. A deleted or quarantined device
  that connects hears `rc:goodbye` at its connect
  (`crates/modules/fleet/src/socket.rs:2133-2140`), and one whose row is gone is refused
  401 before the upgrade (`:2056-2064`). No server path quarantines a device's row
  while it is connected: the one writer of a device's `quarantined` is a re-enrolment
  that carries it over from a quarantined tombstone
  (`crates/services/src/dao/agent.rs:377-378`). A temporary device's removal deletes its
  row outright, so its open in that window is answered `origin_lookup_failed`.
- **A server that predates this** answers a refused row and an unreadable one alike,
  `origin_unavailable`, which every client retries.
- **Each forward the device asks for reads the same row**, judged by the same rule, in
  the exit row's own query: a refused row, or one that cannot be read, refuses that
  forward ([the forward's origin check](#a-forward-reads-its-origin-as-it-reads-its-exit-4749)).

The cells: `an_open_from_an_agent_origin_whose_row_is_refused_is_answered_origin_revoked`
(`crates/tests/src/tunnel_tests.rs:2434`, a row quarantined, deleted, and both) and
`an_open_from_an_agent_origin_whose_row_is_gone_is_answered_origin_lookup_failed`
(`:2491`). A live device's open opens in
`agent_originates_tunnel_authorized_and_relayed_to_target` (`:1886`).

### A refusal that cannot heal ends the client (#4639)

Every tunnel client sorts a refused open with ONE classifier, `refused_for_good`
(`crates/tunnel-core/src/refusal.rs:89`): `roomler forward` and `roomler socks5` in
their reconnect loop, and `roomlerd`'s flow supervisor. The driver returns the open's
two typed answers as an `OpenRefusal` (`crates/tunnel-core/src/driver.rs:1034-1044`,
`refusal.rs:36`), whose text is the text those errors always had, and the classifier
finds one in the error's chain and compares its code with `==`. It never reads an
error's text: a TLS error that says `Revoked`, a message that holds a code, or a code
that only starts with one (`origin_revoked_x`) is a failure like any other, and is
retried. So is every code the classifier does not name, so a server that answers with
a new code never stops a client.

| The open's answer | What it refused | `roomler forward`, `roomler socks5 --agent` | `roomler socks5` (the mesh) | `roomlerd`'s flow |
|---|---|---|---|---|
| `rc:tunnel.revoked`, the upgrade's goodbye before close 4003 | the client itself | ends, exit 7 | ends, exit 7 | never meets it: the frame carries no open nonce |
| `rc:error` `origin_revoked` | the client's own row | ends, exit 7 | ends, exit 7 | stops, and opens once more at the next control socket |
| `rc:error` `cross_tenant` | the device: it is in another org | ends, exit 7 | that device's proxy ends; the mesh serves on | stops for good |
| any other code (`origin_unavailable`, `agent_unavailable`, `agent_on_other_pod`, `agent_offline` ([#4821](#an-open-to-an-exit-that-is-not-connected-is-answered-at-once-4821)), `origin_lookup_failed`, one it does not know), a lost link, a timeout | nothing for good | retried: 1 s, doubling to 30 s, and 1 s again after a session that ran | retried, per device | retried on its ladder: 1 s to 30 s, sooner after a network change |

A client removed while it holds a session hears `rc:tunnel.revoked` from the 60 s
check ([one rule](#one-rule-admits-a-tunnel-client-4574)). That ends the session, not
the process: the next dial meets the upgrade's goodbye, and that ends it.

**The exit status.** `REFUSED_EXIT_CODE` is 7
(`agents/roomler-cli/src/forward.rs:274`), the daemon's own status for a row the
server removed (`AGENT_DELETED_EXIT_CODE`, `agents/roomlerd/src/watchdog.rs:121`); a
daemon cell pins the two together
(`a_refused_tunnel_client_exits_with_the_status_of_a_removed_row`,
`agents/roomlerd/src/tunnel/client_mgr.rs:4453`). A service unit that runs `roomler
forward` names it the way the daemon's units do, `RestartPreventExitStatus=7`, and is
not restarted against a server that already said no. Every other failure exits 1, and
a forward that runs never ends by itself. The last line, on stderr, names the refusal
and the way back (`refused_line`, `forward.rs:300`; the loop's refusal arm is `:253`,
the process ends in `end_on_refusal`, `:279`):

```text
roomler: refused for good, not dialling again: tunnel revoked by server during open: tunnel client has been deleted. The server no longer admits this tunnel client: re-enrol it (`roomler enroll`), then run this command again. Re-enrolling does not lift a quarantined or unenrolled status.
```

The refusal in it is the server's reason as sent, here a deleted client's at the upgrade.
The upgrade, the 60 s check and an open all send the rule's own reason (`Refusal::reason`,
`crates/modules/network/src/tunnel_admission.rs:51`), so a quarantined or unenrolled
client reads `tunnel client is quarantined` or `tunnel client is unenrolled` there. A
client whose owner is not a member of its org reads the owner's reason there,
`tunnel client's owner is not a member of its organization` (`NotAdmitted::reason`,
`:75`; FR-163).

The way back is one sentence for every refusal of the client's own row, since the
classifier reads the code and never the reason. So it holds for each of the rule's four
refusals (`Refusal`, `crates/modules/network/src/tunnel_admission.rs:35`, #4671):

| The row's refusal | What re-enrolling (`roomler enroll`) does to it | Where |
|---|---|---|
| deleted | revives the row: `deleted_at` is cleared, and the new token is minted at the row's generation. Only an enrollment token minted by a holder of `MANAGE_AGENTS` (Manage devices) revives a removed row, its owner's included: any other is answered 409 `REMOVED_TUNNEL_CLIENT`, whose sentence says so. A row quarantined before its removal comes back quarantined | `revive_scope`, `crates/modules/network/src/routes/tunnel.rs:414`; the 409's sentence, `:137`; the mint, `:381` |
| a token from before a removal | mints a token at the row's current generation, which the rule admits | the mint, `crates/modules/network/src/routes/tunnel.rs:381` |
| quarantined, unenrolled | nothing: a re-enrolment never writes `status` (`revive`'s update, `crates/services/src/dao/tunnel_client.rs:225-230`), so the client is refused again | `rehydrate`, `:151`, and `claim`, `:172`, both through `revive`, `:215` |

Nothing in the product sets or lifts either of the last two. A row is written `offline`
(`create`, `crates/services/src/dao/tunnel_client.rs:88`), no route writes its `status`
after that, and the one write of `quarantined` (`quarantine`, `:478`) has no caller but
the integration tests. Only a write to the database sets or lifts them, as with a
device's quarantine ([device-credentials.md](device-credentials.md#a-revived-device-starts-from-a-new-devices-settings-3627)).

The owner's refusal (FR-163) is not the row's, and no re-enrolment lifts it: a
re-enrolment keeps a live row's owner (`revive`,
`crates/services/src/dao/tunnel_client.rs:215`). The client is admitted again once its
owner is a member of its org again. A member's removal tombstones the clients they own
in the org (`end_tunnel_clients_of`, `crates/modules/network/src/membership.rs:263`),
and the first row above is the way back for those.

On Unix, the four commands that talk to the server from their own process keep SIGPIPE
ignored while they run (`Command::on_broken_pipe`, `agents/roomler-cli/src/cli.rs:921`):
`forward` and `socks5` without `--daemon`, `enroll` and `self-update`. On Linux a write
to a socket the server has closed then returns an error, never the signal (exit 141
through the `roomler` shim). The write that raises it is `writev(2)`, which takes no
`MSG_NOSIGNAL`: rustls writes every TLS record with it, as on the tunnel's `wss://`
socket (#4639), and hyper writes a plaintext request with it (#4707): an enrollment's
or a self-update's to a loopback server, or a self-update's under
`allow_plaintext_server`. `enroll` and `self-update` speak TLS through native-tls
today, which writes with `send(.., MSG_NOSIGNAL)`, so their HTTPS requests never
raised it; reqwest 0.13 defaults to rustls. On macOS every socket std and mio make
carries `SO_NOSIGPIPE`, so no socket write raises it there.

| Command | A write meets a socket the server has closed | Nothing reads its stdout |
|---|---|---|
| `forward`, `socks5` | the session ends, and a refusal that cannot heal still ends the command with the status and the line above | a log line is dropped (`LogStdout`, `cli.rs:1003`), and it serves on |
| `enroll` (`enroll_cmd`, `cli.rs:1414`) | it says what failed and exits 1, and no config is written | its line is dropped: 0 once the config is written, 1 when the enrollment fails |
| `self-update` (`self_update`, `agents/roomler-cli/src/update.rs:131`) | it says what failed and exits 1, and nothing is installed | its lines are dropped: 0 once it has checked or installed, 1 when it fails |

`enroll` and `self-update` say their lines with `say!` (`print_line`, `cli.rs:1042`) on
every OS, which drops a line whose reader has gone (`unless_epipe`, `cli.rs:1026`).
`println!` panics on such a line once the signal is ignored, and on Windows, which has
no SIGPIPE, it panicked already (exit 101). Where its stdout or stderr is not a
terminal, `self-update`'s `.deb` install gives dpkg a pipe in its place and says dpkg's
lines through the same writer (`run_to_its_end`, `agents/roomler-cli/src/update.rs:652`;
`write_line`, `cli.rs:1054`), so dpkg runs to its end when that reader has gone. Every
other command, the `--daemon` forms included, ends quietly on a closed pipe, as a Unix
tool does.

The mesh (`roomler socks5` without `--agent`) runs one proxy per device it is asked
for. A refusal of the client itself ends the process the same way; a refused device,
a device id of another org named as the SOCKS host, ends that device's proxy only
(`get_or_spawn_proxy`, `agents/roomler-cli/src/mesh.rs:449`).

**The daemon's re-arm.** A flow stopped on `origin_revoked` is not stopped for good:
it opens once more at the next control socket the daemon is given (`Stop`,
`agents/roomlerd/src/tunnel/client_mgr.rs:2477`). A flow meets `origin_revoked` only
between its row's write and the daemon's stop on the goodbye
([step 3b](#a-devices-own-open-is-answered-from-its-own-row-4639)), and a deleted or
quarantined device that connects hears `rc:goodbye` at its connect
(`crates/modules/fleet/src/socket.rs:2133-2140`), on which the daemon exits 7 for its
primary org, and a secondary org's loop ends. So a re-armed flow serves again only on
a control socket whose row the server admits. The supervisor's `Err` arm reads the
classifier (`client_mgr.rs:2110`):

```mermaid
stateDiagram-v2
    [*] --> Opening
    Opening --> Serving: opened
    Serving --> Opening: the carrier died
    Opening --> Retrying: any other error
    Retrying --> Opening: the backoff, or a network change
    Opening --> Waiting: origin_revoked
    Waiting --> Opening: the next control socket
    Opening --> Stopped: cross_tenant
    Stopped --> [*]
```

| | What it does | Where |
|---|---|---|
| the stop | the flow reads refused, with the reason: `failed` in `roomler flows`, `FAILED: <reason>` in `route ls`, and no countdown. Its port closes, and a re-upgrade probe in flight and the carriers draining end, as a stopped flow's do | `client_mgr.rs:2110` |
| the trigger | the next control socket the daemon is given: `publish_sink`, which the signaling loop calls on every accepted connection. `wait_for_next_socket` waits for a socket published after the one the refused open went out on, so one published while the refusal was being read counts, and a flow opens once on each socket, never twice on one | `client_mgr.rs:449`, `agents/roomlerd/src/signaling.rs:2615`, `client_mgr.rs:2525` |
| refused again | the flow stops again and waits for the next socket: one open for each socket, never a loop | the same arm |
| more than one org | each org's control socket publishes to that org's own hub ([multi-org.md](multi-org.md)), so a socket starts its own org's flows only | |
| a daemon restart | starts every flow, as it always did | |

What never re-arms:

- **A refused target** (`cross_tenant`). For a declared route the reconciler reads it
  through `flow_fatal` (`client_mgr.rs:1082`), stops the flow and marks the route
  failed (`route_reconciler.rs:467`), and `route enable` clears it.
- **A flow the operator stopped or removed** (`kill_flow`: `roomler kill`, `route rm`,
  `route disable`). Its supervisor ends, so no socket starts it.
- ⚠️ **A flow waiting for the next socket is still its route's flow.** `flow_fatal`
  names only a stop that does not re-arm, so the reconciler's `MarkFailed` leaves the
  waiting flow alone, and the route reads `FAILED` through the flow's own report
  (`route_state_for_flow`, `route_reconciler.rs:1105`) until the flow opens again.
  Stopped as a refused target's flow is, it would leave the re-arm no flow to start. A
  `route enable` or an edit still builds the route a fresh flow at once.
- **A device whose row stays refused.** Step 3b answers its own open `origin_revoked`
  between the row's write and the daemon's stop on the goodbye
  ([step 3b](#a-devices-own-open-is-answered-from-its-own-row-4639)). Its next connect
  hears `rc:goodbye` while the row is refused, so no flow of it is served again until
  the row is admitted. Its open is answered `origin_lookup_failed` when the row cannot
  be read, which is retried, and a server older than step 3b's two answers replies
  `origin_unavailable`, also retried: against such a server a daemon flow stops on
  `cross_tenant` only.

The cells: the classifier's in `crates/tunnel-core/src/refusal.rs` (among them
`a_text_that_holds_revoked_is_not_a_refusal` and
`a_code_that_only_starts_with_or_holds_a_permanent_code_is_retried`), the driver's
`the_opens_refusals_leave_the_driver_typed` (`driver.rs:3830`), the reconnect loop's
two in `forward.rs` (`:866`, `:914`), the re-arm's four beside `publish_sink`'s tests
in `client_mgr.rs` (`:4328`, `:4368`, `:4393`, `:4423`), and a declared route's two in
`route_reconciler.rs` (`:1789`, `:1834`).

## How a tunnel client's presence is read (#4553)

A tunnel client's row carries a `status`, and nothing its socket does writes it. The
row is written `offline` (`create`, `crates/services/src/dao/tunnel_client.rs:88`), and
no route writes its `status` after that: only a write to the database sets
`quarantined` or `unenrolled` (#4671, [above](#a-refusal-that-cannot-heal-ends-the-client-4639)).
`online` and `offline` both mean active, and the other two end the socket at its next
60 s check. Whether the client is connected is derived on
every read from its live tunnel socket, the way an agent's presence is derived from
its hub registration (Phase A-1). ONE function does it,
`derive_tunnel_client_presence` (`crates/modules/fleet/src/agent.rs:2952`), beside
`derive_agent_presence` (`:2750`), and every list that shows a tunnel client calls
it: the unified device list and a device's own listing
(`crates/api/src/routes/device.rs:226`, `crates/api/src/routes/agent_self.rs`), and
`GET …/tunnel-client` with the PUT's answer
(`crates/modules/network/src/routes/tunnel.rs:742`). Each row carries `presence` and
`is_online` beside `status` ([api.md](api.md)).

```mermaid
flowchart TD
    R["a list reads a tunnel client"] --> L{"a socket of it on this pod?"}
    L -- yes --> ON["online"]
    L -- no --> D{"the directory answered?<br/>one MGET, 200 ms"}
    D -- "yes, a fresh record from any pod" --> ON
    D -- "yes, no record" --> OFF["offline"]
    D -- "no: no Redis, an error, the budget spent" --> T{"last_seen_at under 180 s old?"}
    T -- yes --> ST["stale"]
    T -- no --> OFF
```

| What the read finds | `presence` | `is_online` |
|---|---|---|
| a socket of the client is live on this pod (`TunnelClientSockets`, `agent.rs:2790`) | `online` | `true` |
| else, a fresh record of it from any pod (`tunnel_client_presence_batch`, `agent.rs:2918`) | `online` | `true` |
| else, the directory answered | `offline` | `false` |
| else (no Redis, an error, or the 200 ms budget spent), and `last_seen_at` is fresh | `stale` | `false` |
| else | `offline` | `false` |

⚠️ **The heartbeat trail speaks only when the directory cannot answer.** An agent's
`stale` is gated on the `Online` status its own socket writes at the hello and its
clean teardown clears. A tunnel client cannot have that gate: no socket writes its
`status`, since with two pods a disconnect's write could land after the client
reconnected through the other pod. Its `last_seen_at` stays fresh for up to 180 s
after a clean close, so read on its own it would show every client that just closed,
or just enrolled, as `stale`. A directory that answered knows the sockets; the trail
stands in only for one that did not, and then it is never green: with Redis down, a
pod reads a client connected to the other pod as `stale` (`tunnel_client_presence`,
`agent.rs:2982`, and its table test).

### The record its sockets write

One Redis record per client, `roomler:own:tunnel-client:<client_id>`
(`tunnel_client_key`, `crates/core/src/cluster/directory.rs:292`), in the ownership
directory every pod reads ([multi-pod-scale-out.md](multi-pod-scale-out.md)). Its TTL is
180 s, 3 × the socket's 60 s check (`TUNNEL_CLIENT_TTL_SECS`, `:305`), the headroom the
agent and user records keep over their 30 s beat: one missed refresh drops neither a
live client nor its trail.

| When | What | Where |
|---|---|---|
| connect | `last_seen_at` is touched (the check's first run is a full period away); the socket takes a seat on this pod; a client new to this pod gets its token there; the record is claimed with `claim_if_newer`, newest wins by the time each pod minted its token | `handle_tunnel_client_socket` (`crates/modules/network/src/tunnel.rs:197-204`), `PresenceRecord::open` (`:2921`) |
| every 60 s | the check that re-reads the row and its owner's membership and applies the upgrade's rule to them, `tunnel_admission::admission` (`crates/modules/network/src/tunnel_admission.rs:91`), the rule each `rc:tunnel.open` and the client's HTTP routes ask too ([above](#one-rule-admits-a-tunnel-client-4574)), with the generation the socket was admitted at: a socket the rule refuses is told `rc:tunnel.revoked` with the rule's reason, once its exit is told, and closed; a socket it admits touches `last_seen_at` and refreshes the record with `refresh_if_mine`, the token read live: ours or gone is set again, another pod's is left alone | `spawn_revocation_check` (`crates/modules/network/src/tunnel.rs:2808`), its refresh at `:2852` and, when the row or the membership could not be read, `:2881` |
| close, 90 s with no frame, or a write past its deadline ([below](#a-socket-that-goes-silent-is-ended-4571)) | the check is aborted and awaited, then the seat leaves; the client's LAST socket on this pod releases the record, compare-and-delete, so an old pod's late close never takes a newer socket's record | `:592-598`, `PresenceRecord::close` (`:2345`) |
| pod shutdown | every token this pod holds is taken, so no refresh writes it back, then released | `NetworkState::shutdown` (`crates/modules/network/src/lib.rs:1049`) |

- ⚠️ **The client's sockets on one pod share one token**, as an agent's hub slot holds
  one (`TunnelClientSockets::sit`, `agent.rs:2808`). Two `roomler` processes on one
  machine hold two sockets, and the newer one often closes first (a short `roomler
  ssh` beside a long-lived forward). With a token per socket, that close would delete
  the record the other socket stands behind, and every other pod would read the client
  offline until the next refresh, up to 60 s. Shared, the first close releases nothing;
  the last one releases the record (`leave`, `:2868`).
- ⚠️ **The release waits for the check.** `refresh_if_mine` writes a missing key back:
  that is how a record lost to a Redis blip heals within one check. A refresh still in
  flight after the release would bring the record back for its whole TTL, so the
  teardown awaits the aborted check before the seat leaves.
- **`status` is never written by a socket**, and `TunnelClientDao::mark_status`, which
  had no caller, is gone.
- **Presence is a fact the server observes.** No authorization decision reads it.

Known gaps:

- **A pod that crashes** releases nothing, so its clients' records live out their TTL:
  a dead client reads `online` on the other pod for up to 180 s (an agent's record has
  the same gap, for its 90 s).
- **Two sockets of one client on two pods:** when the one whose pod holds the record
  closes, the other pod's next refresh claims it again, so for up to 60 s the closing
  socket's pod reads the client `offline` while its other socket is open.
- **A deployment with no Redis at all** has no directory to ask, so it reads every
  client without a socket on this pod by its trail: one that closed, or enrolled, in
  the last 180 s reads `stale`, never `offline`, even on a single pod.

### A socket that goes silent is ended (#4571)

A client can go without closing its socket: a laptop that slept, a NAT that dropped
its mapping, a network that changed. Until #4571 such a socket kept its seat and its
record, and so read `online`, until something closed it from outside or a write to it
failed: up to 300 s behind the hosted deployment's proxy, which closes an idle link,
and for hours on a path with no such proxy. The read loop had no receive deadline, and
the 60 s check writes to the database and Redis, never to the socket. Now the server
pings every tunnel client's socket and ends one that has gone silent.

| What | How | Where |
|---|---|---|
| The keepalive | a WebSocket Ping every 30 s, from the write side: the socket's one writer, which also writes the queue's frames and the server's end ([below](#each-write-has-a-deadline-and-the-servers-end-is-bounded-4649)). The first goes one period after the connect | `write_side` (`crates/modules/network/src/tunnel.rs:2649`), `TUNNEL_PING_EVERY` (`:85`) |
| The deadline | the read loop ends a socket that has delivered no frame for 3 periods, 90 s. Any frame resets it before it is matched: a message, the client's own Ping, its Pong to the server's | the read loop's `select!` (`:294-342`), `TUNNEL_SILENT_PERIODS` (`:90`) |
| The end | a lost link: it leaves the loop as a read error does (`:346`), so the socket's normal teardown runs, the seat leaves, the record is released and both lists read the client `offline`. The exit is told what a lost link tells it, and nothing new is audited: whatever a lost link does to the client's tunnel sessions, a silent socket does the same. One INFO line names the client: `tunnel-client WS delivered no frame within its receive deadline; ending it as a lost link` | `:332-341` |

Why these numbers: 30 s is the client's own keepalive (`WS_KEEPALIVE`,
`agents/roomler-cli/src/forward.rs:67`) and the DERP socket's (`DERP_KEEPALIVE`,
`crates/modules/network/src/derp.rs:100`), ten periods inside the 300 s idle timeout of
the proxy in front of the pods that `DERP_KEEPALIVE`'s note records. 3 periods is the
client's own receive deadline (`WS_RX_DEADLINE`, `forward.rs:77`), so each side gives a
dead link up in the same 90 s, and a client that vanished reads `offline` 90 s after
its last frame, whatever is in front of the pods.

Every released `roomler` stays inside the deadline while it is healthy. It reads its
socket for the socket's whole life (the driver's dispatcher,
`crates/tunnel-core/src/driver.rs:1606` and `:2163`, back to the oldest release), and
tungstenite answers each Ping as it reads it; since tunnel-v0.3.0-rc.148 it also sends a
Ping of its own every 30 s from its writer, whatever its reader is doing.

- ⚠️ **The deadline never waits on a write.** It is the read loop's, and the loop
  makes no write of its own: the write side, a task beside it, writes every frame,
  Ping and close, each within its send deadline, and the loop's replies wait for room
  in the queue at most the send deadline's base
  ([below](#each-write-has-a-deadline-and-the-servers-end-is-bounded-4649)). The
  server's Ping goes from the write side too.
- ⚠️ **A frame that has arrived wins.** The `select!` is `biased` with the deadline
  last, so a client whose frames waited while a handler ran is not ended for the wait.
- The integration tests run the keepalive at 1 s through `rc.tunnel_ping_every`, a
  `serde(skip)` field (`crates/config/src/settings.rs:987`), and the send deadline's base
  at 0.5 s through `rc.tunnel_send_deadline` (`:1182`), another: no environment variable
  or file can set either, so a deployment always runs 30 s, 90 s, and a send deadline of
  30 s plus each write's size at 32 KiB/s.

#### Each write has a deadline, and the server's end is bounded (#4649)

Every write the server makes to a tunnel client's socket completes within its send
deadline, 30 s plus the write's size at 32 KiB/s (#4680), or the socket ends as a lost
link, and an end the server starts itself completes in bounded time. A client that
reads on a link that carries 256 kbit/s never meets either bound: it takes a small frame
in milliseconds and a large one in the time its link takes to carry it, and the frames
it reads, in their order, are the queue's.

| What | How | Where |
|---|---|---|
| The write side | the socket's one writer, a task that owns the sink. It writes the queue's frames in order, the keepalive's Ping between them, and, on the server's end, what is queued and then the close. Each write completes within its send deadline, and the close within the base, or the write side ends | `write_side` (`crates/modules/network/src/tunnel.rs:2649`), `write` (`:2704`) |
| The send deadline | 30 s, the keepalive's period, plus the write's size at 32 KiB/s, about 256 kbit/s, as on a device's control socket (#4680). A Ping and the close get 30 s, a reply or an overlay delta of a few hundred bytes milliseconds more, a frame of 32 KiB 31 s. The largest frame is the overlay netmap a tunnel-client node gets at each join, which grows with its organisation at about 0.3 to 0.75 KB a peer: 30 s + 229 s for 10,000 peers. A frame's size is its payload, as core's writer counts it. A write waits only once the client has read nothing for as long as the buffers between the two sides take to fill, so a client that reads on a link that carries 256 kbit/s never meets it. A write that misses it ends the socket as a lost link: the read loop, which selects on the write side, leaves through the teardown the receive deadline's end takes. One INFO line names the client and the base (`base_s`): `a write to the tunnel-client WS failed or missed its send deadline; ending it as a lost link` | `TUNNEL_SEND_DEADLINE`, `TUNNEL_SEND_FLOOR` and `send_deadline` (`crates/modules/network/src/tunnel.rs:128`, `:139`, `:145`), `write` and `weight` (`:2704`, `:2719`), the loop's arm for the write side (`:363-372`) |
| A reply | the read loop's replies wait for room in the socket's queue at most the send deadline's base, 30 s, so the loop never waits on the queue without a bound. A wait for room is not a write, so it does not grow with a frame's size (#4680), and a reply waits only on a queue full by frames, where every other frame ends the socket at once. A reply that finds no room within the base ends the write side, and the socket ends as a lost link: `a reply to the tunnel-client WS found no room in its queue within the send deadline; ending it as a lost link` | `Originator::reply` (`crates/modules/network/src/tunnel.rs:911`), `ReplyDeadline` (`:900`) |
| The server's end | the 60 s check's refusal. The session's exit is told first, once: by the connection loop, or by the end itself once 5 s pass without the loop's answer. Then `rc:tunnel.revoked`, behind what is queued, and the close, within 5 s, best-effort; the write side is then ended, and the loop's teardown drops the connection. At most 10 s from the refusal to the write side's end | `end_socket` (`crates/modules/network/src/tunnel.rs:2787`), `exit_end` (`:2506`), `WriteSide::end` (`:2756`), `END_TOLD_WITHIN` (`:108`), `END_CLOSE_WITHIN` (`:155`) |
| The teardown | it ends the write side and drops the read half first, so the connection closes there. The session's exit is told what a lost link tells it, unless the server's end told it already | `handle_tunnel_client_socket` (`crates/modules/network/src/tunnel.rs:692-698`), `Held::terminate` (`:819`) |

- **A reply waits for room; every other frame is queued at once.** The read loop's
  replies wait at most the send deadline's base. What the session's exit relays, the
  overlay's pushes and the terminate a session's client gets when its exit's socket
  drops come from outside the connection:
  each is put on the queue and returns at once, and a full queue ends the socket
  ([below](#every-push-returns-at-once-and-a-full-queue-ends-the-socket-4662)).
- **The exit is told once.** `exit_end` marks the held session told under the lock the
  loop and the check share (`HeldSession`, `crates/modules/network/src/tunnel.rs:778`),
  so of the loop's arm and the end's
  own tell only one sends, and the client's ack and the teardown tell that session's
  exit nothing more.
- Locked by the lib tests in `crates/modules/network/src/tunnel.rs`, each over a sink
  whose writes never complete or one that takes every write:
  `a_write_that_does_not_complete_within_the_deadline_ends_the_socket`,
  `a_ping_that_does_not_complete_within_the_deadline_ends_the_socket`,
  `a_reply_that_cannot_be_queued_within_the_deadline_ends_the_socket`,
  `the_servers_end_completes_within_its_bound_and_tells_the_exit_once`,
  `the_servers_end_tells_the_exit_once_when_the_loop_has_told_it`,
  `the_exit_of_a_held_session_is_told_once` and
  `a_write_side_whose_client_reads_is_never_ended_early`; and by the integration cell
  `a_client_that_reads_stays_connected_while_the_server_writes_to_it`
  (`crates/tests/src/tunnel_client_presence_tests.rs`), a client that reads, kept
  connected past several shortened deadlines. Its frames are small, so each one's
  deadline grows by milliseconds.
- #4680's rule is locked by `a_deployments_send_deadline_grows_with_the_size_of_the_write`
  (30 s for a Ping or the close, 30 s + 20 ms for 670 bytes, 31 s for 32 KiB, 30 s +
  228.881 s for 7.5 MB, and a test's deadline replaces the base only), and on the real
  clock, with a test's base and the deployment's floor, by
  `a_write_that_completes_after_the_base_within_its_deadline_keeps_the_socket`,
  `a_write_that_misses_its_deadline_ends_the_socket_at_that_deadline`,
  `a_ping_gets_the_base_whatever_frame_went_before_it` and
  `the_close_gets_the_base_whatever_frame_went_before_it`.

#### Every push returns at once, and a full queue ends the socket (#4662)

The socket's queue has two kinds of producer. The read loop's own replies wait for
room within the send deadline's base
([above](#each-write-has-a-deadline-and-the-servers-end-is-bounded-4649)). Every
other frame comes from outside the connection: what the session's exit relays, an
overlay push to the client as a node, the terminate a session's client gets when its
exit's socket drops. Each is put on the queue through the connection's handle,
`OriginQueue`, and the push returns at once. A full queue ends a tunnel client's
socket as a lost link, and the client dials again, as after any lost link.

| What | How | Where |
|---|---|---|
| The queue | 4,096 frames, and 16 MiB of them, for each socket. tokio allocates its slots 32 at a time as it fills | `OUTBOUND_CAP`, `OUTBOUND_BYTES`, `channel` (`crates/modules/network/src/tunnel/queue.rs:49`, `:60`, `:69`) |
| The handle | one type for both registries: the overlay's `overlay_nodes_by_id` holds a tunnel client's own, by its id, and the session map `tunnel_clients_by_session` a session's originator's, by the session's id. Its two constructors, one for each kind of connection, set what a full queue does. A push puts its frame on the queue and returns at once, queued, full or closed | `OriginQueue` (`crates/modules/network/src/tunnel/queue.rs:96`), `tunnel_client` (`:227`), `device_origin` (`:247`), `send` (`:279`) |
| Who pushes | what the session's exit relays; an overlay push to a tunnel-client node; the terminate for each session of an exit whose socket drops | `relay_into` (`crates/modules/network/src/agent_arms.rs:745`), `push_to_client_node` (`crates/modules/network/src/overlay.rs:2373`), `terminate_agent_sessions_now` (`crates/modules/network/src/tunnel.rs:3372`) |
| A tunnel client's full queue | the first push that finds it full (4,096 frames, or a frame past 16 MiB on a queue that holds anything) ends the socket, once: the write side is ended, and the read loop leaves through the teardown a lost link takes. Every later push finds the socket ended. One INFO line names the client, the session when the frame is a session's, and the bound (`full`, `frames` or `bytes`): `a frame for the tunnel-client WS found its queue full; ending it as a lost link` | `ClientEnd::send` (`crates/modules/network/src/tunnel/queue.rs:326`), `ClientEnd::end` (`:357`), the loop's arm for the write side (`crates/modules/network/src/tunnel.rs:363`) |
| A device origin's full queue | a session a device originates (`Principal::Agent`) has the device's own agent socket's queue, the Hub's (64 frames). A full one drops the frame, as the Hub's own sends to a device do, and the device's socket stays. One WARN line a second at most for each session, with the count since the last: `a frame for a session the device originates found its socket's queue full; dropped` | `DropLine::dropped` (`crates/modules/network/src/tunnel/queue.rs:380`), the handle the agent socket builds (`crates/modules/network/src/agent_socket.rs:301`), `send_to_agent` (`crates/modules/fleet/src/hub.rs:3528-3536`) |
| A closed queue | the connection has ended or is ending: nothing is queued, and nothing more ends. The relay's line is at DEBUG | `Pushed::Closed` (`crates/modules/network/src/tunnel/queue.rs:127`) |
| The overlay's count | a push that found a tunnel-client node's queue full counts as `queue_full` in its pass's line, one that found it closed as `not_here` | `Delivery::QueueFull` (`crates/modules/network/src/overlay.rs:2269`) |

Why these numbers. The largest burst queued for one tunnel client at once: `roomler` holds at most 256 frames for the server (`WS_OUT_CHANNEL_DEPTH`,
`agents/roomler-cli/src/forward.rs:62`), so at most 256 forward requests go out
together, and the exit relays at most three frames back for each flow (its accept or
reject, a half-close, its close): 768. The session's own signalling adds a few tens,
an overlay pass two at most, and the keepalive Ping takes no slot. That is under 900,
and 4,096 holds it over four times. The largest frame is an overlay netmap, about
600 bytes a peer: some 6 MB for a network of 10,000 nodes, the largest plan's 5,000
devices and 5,000 tunnel clients (`crates/db/src/models/tenant.rs:603-604`). 16 MiB
holds it with a full queue of deltas, about 670 bytes each, behind it. An empty
queue takes one frame of any size, as a user socket's does
([real-time.md](real-time.md#connection-hygiene)).

- **The bytes are counted at the push, and taken off as the write side takes the
  frame** (`QueuedBytes::take`, `crates/modules/network/src/tunnel/queue.rs:162`). The
  read loop's replies are not counted, so the count is never more than the queue
  holds.
- **A device origin's socket is never ended for a full queue.** The frame is
  dropped, as the Hub's own sends to a device do.
- **The goodbye is bounded too.** A refusal at the upgrade says why, then closes:
  `send_goodbye_and_close` sends its two frames within 5 s (`GOODBYE_WITHIN`,
  `crates/core/src/ws/upgrade.rs:184`), and past that the socket drops without them.
- Locked by the lib tests, each over a queue the cell fills itself: in
  `crates/modules/network/src/tunnel.rs`,
  `a_deployment_queues_4096_frames_and_16_mib_for_a_tunnel_client`,
  `a_full_tunnel_client_queue_ends_that_socket_once`,
  `a_frame_past_the_queues_byte_bound_ends_that_socket_once`,
  `an_empty_queue_takes_one_frame_of_any_size`,
  `the_write_side_takes_each_frames_bytes_off_the_queue`,
  `a_full_device_origin_queue_drops_the_frame_with_one_line_a_second`,
  `a_queue_with_room_takes_every_frame_in_order_and_ends_nothing` and
  `a_closed_queue_takes_nothing_and_ends_nothing`; in
  `crates/modules/network/src/agent_arms.rs`,
  `a_relay_to_a_full_tunnel_client_queue_ends_that_socket_once`,
  `a_relay_to_a_full_device_origin_queue_drops_the_frame`,
  `a_relay_to_a_queue_with_room_queues_every_frame_in_order` and
  `a_relay_to_a_closed_queue_does_nothing`; in
  `crates/modules/network/src/overlay.rs`,
  `an_overlay_push_to_a_full_tunnel_client_node_ends_that_socket_once`; in
  `crates/core/src/ws/upgrade.rs`, `a_goodbye_returns_within_its_bound` and
  `a_goodbye_sends_its_text_then_the_close`. And by the integration cell
  `a_tunnel_client_that_reads_stays_connected_while_the_exit_relays_to_it`
  (`crates/tests/src/tunnel_tests.rs`): 768 frames from the exit at once, in order, to
  a client that reads, which stays connected.

## LocalAPI

The on-host control surface — how `roomler`, `roomler-desktop`, and scripts talk
to a running `roomlerd` without any token:

- **Endpoints**: Windows named pipe `\\.\pipe\roomler` (SYSTEM + Admins + the
  daemon's own account in full; Interactive Users read and write data only,
  never a new instance; no-write-up); Unix socket `/var/run/roomler/roomler.sock`
  for a system daemon, else `$XDG_RUNTIME_DIR/roomler.sock` (the per-user temp
  folder's `roomler/roomler.sock` on macOS), 0600, and only in a directory
  private to the daemon's account.
- **Who a client keeps** (#3736): an endpoint served by its own account, root
  or SYSTEM (on Windows, a pipe owned by SYSTEM, the Administrators group or
  its own account). Any other is refused by name, and on Unix the client goes
  on to the system socket. The pipe client opens with read and write data
  only, at identification level. Detail: [security-baseline.md](security-baseline.md).
- **Protocol**: newline-delimited JSON, `{"t": "<verb>", "d": {…}}`.

| Verbs | Purpose |
|---|---|
| `Status` · `Peers` · `Flows` | Node status, mesh peers (carrier, RTT, upgrade state), live flows |
| `Ping {target, timeout_ms, prefer_v6}` | Overlay reachability probe |
| `CreateForward` · `CreateSocks5` · `KillFlow` | Imperative flow control |
| `RouteList` · `RouteAdd` · `RouteUpdate` · `RouteRemove` · `RouteSetEnabled` | Declared-route management (`RouteDescriptor` is one type for wire + disk). `RouteUpdate` replaces a route in one save; an invalid replacement leaves the old route running. Each write verb answers after the reconcile pass that applies its change, at most 5 s later; past that it answers with the change saved, and the next pass applies it ([#1035](#one-writer-owns-the-route-to-flow-map-1035)). A row's `state` is the port's truth (#1685): `active` = the local listener is bound; a flow whose tunnel session is retrying reads `backoff` **with** `flow_id`, `attempts` and `last_error` (additive fields — the tag set is unchanged so an older reader still parses it), `pending` with `flow_id` while its first attempt is in flight |
| `ConsentPending` · `ConsentDecide` · `ConsentRelaying` | Remote-desktop consent prompts (how the tray approves sessions under a SYSTEM service). `ConsentRelaying` is a two-row Mac's per-user half telling its root half, over the person socket, that it lists the root half's questions (#3967, [desktop-companion.md](desktop-companion.md) §10.8.1). An answer, like the banner's `RcDisconnect`, is taken only from the person at the screen the daemon shows, SYSTEM or an elevated administrator ([desktop-companion.md](desktop-companion.md) §12.4) |
| `SetDeviceName` | Rename the node |
| `ConfigGet` · `ConfigSet` | The config surface, grouped (FR-84 D2) |
| `RestartDaemon` | "Apply now" — restart only under a proven supervisor (FR-84 D3) |
| `EncoderCaps` · `Devices` · `Mesh` | What the companion's Overview and Devices pages show (FR-84 D4, D5) |
| `LiveWork` · `AskForUpdate` | A Mac's update gate (FR-151). `{"t":"live_work"}` answers `{"t":"live_work","d":{…}}`: what an install that restarts this daemon would cut (`rc_sessions`, `ssh_connections`, `exec_runs`, `work` for transfers and recordings, `tunnel_flows` since FR-156 P1, absent from an older daemon's answer and read as none, `net_transition`) and `ask_age_secs`, the age of the newest update ask it recorded. The root update helper reads it from both halves before it installs. `{"t":"ask_for_update"}` records the person's own ask ("Apply update", a `roomlerd self-update` run as the person) and answers `{"t":"update_ask_recorded"}`; a daemon that runs as root refuses it. Neither is served on the person socket (`crates/localapi/src/lib.rs:1924`, `:1932`; `person_may`, `:3895`; [installation.md](installation.md#macos-the-root-update-helpers-gate-fr-151)) |

⚠️ **On Windows the pipe keeps a pool of listening instances** (`localapi_pipe_pool`,
default 4; `1` is the pre-FR-84 single instance). With one instance, a client that
opened the pipe while another was being served got `ERROR_PIPE_BUSY` at once — the
companion's three simultaneous polls lost 60 of 60 bursts on the reporting host, and
its Routes page blanked. Clients retry a busy pipe on a bounded backoff (≤ 315 ms).
The companion's side of this is [desktop-companion.md](desktop-companion.md) §3.

## CLI

`roomler` is the tunnel CLI on every platform; on daemon hosts the installed
`roomler` binary is a ~150 KB shim that re-execs `roomlerd cli` — one command
surface, no version skew. On macOS the shim lands at `/usr/local/bin/roomler`
and resolves the daemon inside the `.app` bundle, since there the two binaries
cannot be siblings. (Before rc.454 the macOS `.pkg` shipped **no** CLI at all.) Highlights (run `roomler --help` for the full set):

| Verb | Purpose |
|---|---|
| `enroll --server --token --name` | Enroll this machine as a tunnel client |
| `forward` / `socks5` | Open flows (above); `--transport auto\|quic\|webrtc`; `--daemon` hands ownership to `roomlerd`; refused for good, they exit 7 ([#4639](#a-refusal-that-cannot-heal-ends-the-client-4639)) |
| `route add/rm/ls/enable/disable/edit` | Declared routes |
| `status` / `peers` / `flows` / `ping` (`--json`) | Live node state via LocalAPI |
| `devices` | The devices this node's mesh can see, with display names, from the server (FR-84) |
| `restart` | Restart the daemon through its supervisor — refused when it has none it can prove (FR-84) |
| `kill <flow-id>` · `rename <name>` · `logs` · `config ls/set/clear` | Node management |
| `exec` | Run a command on a fleet device — four default-deny gates, full audit ([fleet-rpc.md](fleet-rpc.md)) |
| `diag host` / `diag pair` | Diagnostic evidence bundles (CLI-side, so new probes don't need a fleet rollout) |
| `self-update` | Tunnel-only hosts update in place; on daemon hosts the MSI/.deb owns the binaries and the shim refuses |

**`enroll` spends its token once** (#3328). A tunnel enrollment token enrolls one
client; a second use answers 401 `This enrollment token has already been used`, and
a retryable 503 means the server could not check, with the token still good. The
client's `machine_id` is a hash of `--name`, the `HOSTNAME` environment variable
(`COMPUTERNAME` on Windows, `unknown` where it is not set), the OS and the
architecture (`derive_machine_id`, `agents/roomler-cli/src/cli.rs:1587`), so running
`enroll` again with the same name, in the same environment, re-enrolls the same client.
The variable is often not set on Linux and macOS, and two machines enrolled there under
one name then send one id, so the server takes the second for the first (#4479);
[FR-159](fr/FR-159-tunnel-client-identity.md) gives each client an id of its own. From
its P2 on, `enroll` also sends the id it keeps beside its config, so a server that reads
it finds the same client again whatever the name or the variable
([the client's own id](#a-tunnel-clients-own-id-fr-159)).
Enrolling again takes a fresh token
minted by the client's owner while the client is live, or by a holder of
`MANAGE_AGENTS`, the only way a removed client comes back (as the holder's own: the
token acts for them). Anyone else's token is
refused 409 with a sentence the CLI prints, nothing is written, and that token still
enrolls the machine under a different `--name` as a new client. The server side is
[above](#how-a-tunnel-client-enrolls-3328-fr-159), with the id of its own that an FR-159
client sends beside the hash, and in [api.md](api.md#authentication) and
[security-baseline.md](security-baseline.md#an-enrollment-token-is-spent-once-through-one-owner-3328).

### Every request the CLI sends has a bound (#4869)

Up to #4869 three of the CLI's requests had no timeout: the enrollment, the
mesh's roster fetch and the self-update, each on a client of its own
(`reqwest::Client::new()`, or a builder with a User-Agent alone). On a network
that accepts the connection and never answers (a TLS-inspecting middlebox, a
proxy that keeps the connection, a path whose far end is gone), `roomler enroll`
and `roomler self-update` waited with no words for as long as the person did,
and the mesh (`roomler socks5` without `--agent`) bound its port and served
nobody, because its start waited for that first roster fetch.

Now every HTTP request the CLI sends goes out on a client from the daemon's
shared builder, `roomler_node_core::http::builder` (`crates/agent-core/src/http.rs:90`),
with a `Bound` stated in a `const` beside the request: how long the whole request
may take, and how long its connect phase may (the name, the TCP connect, a proxy's
tunnel and the TLS handshake). The section on the daemon's crate in
[installation.md](installation.md#every-request-the-daemons-crate-sends-has-a-bound-4865)
has the builder and its refusals.

| Request | Its bound | Whole | Connect phase | Before |
|---|---|---|---|---|
| `roomler enroll`: `POST /api/tunnel-client/enroll` | `ENROLL`, `agents/roomler-cli/src/cli.rs:1503`: every enrollment's (`crates/agent-core/src/enrollment.rs:38`) | 60 s | 30 s | none |
| The mesh's roster: `GET /api/tunnel-client/agents` | `ROSTER`, `agents/roomler-cli/src/mesh.rs:72` | 10 s | 10 s | none |
| `self-update`'s release lookup (`GET /api/tunnel/latest-release`) and the artifact's `.asc` | `LOOKUP`, `agents/roomler-cli/src/update.rs:267` | 30 s | 30 s | none |
| `self-update`'s download (`GET /api/tunnel/installer/<platform>`) | `DOWNLOAD`, `update.rs:278` | 600 s | 30 s | none |
| The token renewal before `forward` and `socks5` connect: `POST /api/tunnel-client/renew` | `RENEW`, `agents/roomler-cli/src/credential.rs:191` | 20 s | 20 s | 20 s for the whole |

- **One rule sets the values.** A request whose whole is a minute or less lets
  its connect phase take all of it, as the daemon's crate does. The enrollment
  keeps its two phases apart, because its words need them apart (below). The
  download connects within 30 s, as the setup wizard's download does, so a
  handshake that never finishes ends in half a minute, not ten.
- **The self-update keeps the daemon's own wholes**: 30 s for its update check
  (`fetch_releases_from`, `agents/roomlerd/src/updater.rs:950`) and 600 s for its
  download (`download_asset`, `:1445`). The largest tunnel artifact, the macOS
  tarball (13.0 MiB at tunnel-v0.4.215), arrives within 600 s at an average of
  23 KB/s.
- **The roster's is the shortest**, because a connection waits on it: a SOCKS
  connection that names a device by its name, or a LAN address that no route
  of the table covers yet, waits for one fetch. The answer is one page of at
  most 500 devices (`list_tenant_agents`,
  `crates/modules/network/src/routes/tunnel.rs:532`).
- **The forwarder's WebSocket dial** is no HTTP client, and keeps the 30 s bound
  it has (`WS_DIAL_TIMEOUT`, `agents/roomler-cli/src/forward.rs:491`).

**What a timed-out `roomler enroll` says.** The token is single-use, so a
request that was sent before its time ran out may have spent it: the server may
have used the token and lost its answer, and nothing on this side can tell.
`late_enrollment` (`cli.rs:1548`) reads the error's causes for reqwest's own
timeout (`RanOut::of`, `crates/agent-core/src/http.rs:111`), never their text,
and words it as the daemon's `explained` does, in the CLI's terms. The command
then exits 1, and no config is written.

| How it ended | `Error:` says, above its causes |
|---|---|
| Ran out in its connect phase: nothing was sent | ``the server did not answer in time. Check this computer's network or proxy, then run `roomler enroll` again.`` |
| Ran out after the request was sent | the same, then ``The server may have used the enrollment token before its answer was lost: if `roomler enroll` then says the token was already used, get a new one and run it again.`` |
| Failed another way: a refusal, a refused connection, a name that does not resolve | what it said before |

The causes follow, from `POST <server>/api/tunnel-client/enroll` to reqwest's
own `operation timed out`. A token the server did spend is refused at its second
use with 401 "This enrollment token has already been used", and a new token
minted by the client's owner revives the row the lost answer made (above).

```mermaid
flowchart LR
  R["roomler enroll"] --> C{"connected within 30 s?"}
  C -->|"no"| N["the server did not answer in time:<br/>nothing was sent, the token is unused"]
  C -->|"yes: the request is sent"| A{"answered within 60 s?"}
  A -->|"yes"| E["enrolled, or the server's refusal, as before"]
  A -->|"no"| S["the server did not answer in time,<br/>and the token may have been used"]
```

**The mesh serves at once.** Its first roster fetch runs beside the accept loop,
never before it (`serve`, `mesh.rs:132`; `first_fetch`, `:223`), and a fetch that
fails logs its causes, so one that ran out says so. A raw 24-hex agent id needs
no roster. A device name, or a LAN address the table does not cover, waits for
one fetch of its own within `ROSTER` and resolves to nothing when that fetch fails
(`resolve_target`, `:508`): a lookup waits for one bounded fetch at most. Each
fetch has a client of its own (`fetch_roster`, `:573`), never a connection a pool
kept, which a middlebox may have left half-open.

```mermaid
sequenceDiagram
    participant A as an app
    participant M as the mesh
    participant S as server
    M->>M: bind the port, start the accept loop
    M->>S: the first roster fetch, beside the loop, within ROSTER
    A->>M: SOCKS5 CONNECT to a raw agent id
    M-->>A: served at once: an id needs no roster
    A->>M: SOCKS5 CONNECT to a device name the table does not hold yet
    M->>S: one fetch of its own, within ROSTER
    S-->>M: the roster, or no answer within 10 s
    M-->>A: the device, or a failure with its cause logged
```

**The gate.** `request_gate` (`crates/agent-core/src/request_gate.rs`) parses the
CLI's source too (`CLI_FOLDER`, `:48`) and fails on a reqwest client built anywhere
in it and on a `timeout`, `connect_timeout` or `read_timeout` set anywhere in it
(`every_client_the_tunnel_cli_builds_comes_from_the_one_builder`, `:288`). The CLI
has no parser of its own, so the gate runs in the daemon's crate's tests. Test code
is left out: a `#[cfg(test)]` item, and a test module in a file of its own, such as
the tests' server (`the_gate_reads_every_file_the_tunnel_cli_ships_and_no_test_file`,
`:337`). On the code before #4869 it named five sites: the enrollment's client, the
roster fetch's, the self-update's, and the renewal's client and its timeout.

The tests run each request against a local server that takes the connection and
never answers (`agents/roomler-cli/src/silent.rs`), with a bound of 2 s whose
connect phase is 1 s:

| Test | Shows |
|---|---|
| `cli::tests::enroll_bound::an_enrollment_that_gets_no_answer_ends_at_its_bound` | `roomler enroll` over `http://` ends within 2 to 7 s as a request that was sent, with both sentences above its causes, and writes no config |
| `cli::tests::enroll_bound::an_enrollment_whose_handshake_never_finishes_ends_at_the_connect_bound` | over `https://`, a TLS handshake that never finishes ends within 1 to 2 s, in the connect phase, with no word of the token, and no config |
| `cli::tests::enroll_bound::a_late_enrollment_says_so_in_the_clis_terms` | the words name `roomler enroll`; any other failure comes back as it was |
| `mesh::tests::a_roster_fetch_that_gets_no_answer_ends_at_its_bound` | the roster fetch ends within 2 to 7 s as a timeout |
| `mesh::tests::the_mesh_serves_while_its_first_roster_fetch_hangs` | the mesh answers a SOCKS5 greeting while its first fetch gets no answer |
| `mesh::tests::a_lookup_waits_for_one_bounded_roster_fetch_at_most` | a raw id resolves with no fetch; a name and an uncovered LAN address each make one fetch, which ends at the bound |
| `update::tests::a_release_lookup_that_gets_no_answer_ends_at_its_bound` | `self-update --check` ends within 2 to 7 s, naming `GET /api/tunnel/latest-release` |

## Corporate-network behaviour

The whole stack is built to work from inside strict networks: outbound-only WSS
control links, TURNS/TCP on :443 as the transport of last resort, the DERP
fallback for the overlay, and installer downloads proxied through `roomler.ai`
(not `github.com`) so AV allow-lists trust them. The field-tested walkthrough —
including TLS-inspecting middleboxes and UDP-free networks — is
[tunnel-install.md](tunnel-install.md).
