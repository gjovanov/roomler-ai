# FR-163: A person's access ends with their membership or their right, on every pod

**Issue:** [#4835](https://github.com/gjovanov/roomler-ai/issues/4835) · **Status:** claimed 2026-12-03. P1 is merged
(#4839). P2 is three PRs in order (D9): PR-1, exec, is merged (#4855); PR-2, SSH, is merged (#4868); PR-3,
forwards, is merged (#4881).

## Goal

When a person leaves an org, or loses a right in it, every access that rested on that membership or that right ends
on every pod. Nothing waits for a session's own end.

- Their live remote-control sessions end: view, control, input, files, clipboard and audio ride the session.
- Their SSH sessions and exec calls end (P2, an agent release).
- Nothing new opens on a right they do not hold. Owning a device counts only while the owner is a member of the
  device's org, at every gate that admits a person to a device, and a tunnel client acts for its owner only while
  that owner is a member of its org.

## Evidence

The rule this FR guarantees, and the paths it covers:

| Path | Who it admits |
|---|---|
| a new remote-control session (`rc:session.request`) | the device's owner only while a member of its org; a member with the right otherwise |
| a resume: the device's claim, the viewer's rejoin (FR-138) | the same decision, read again at the resume |
| a live remote-control session | the same decision, read again at every change and at each pod's re-check |
| an overlay ACL rule that names a person (`UserId`) | a node through its owner only while that owner is a member |
| a tunnel grant that names a person (`UserId`) | a forward through its originator's owner only while that owner is a member, decided at each forward |
| the owner's consent (`email`, `push`, `prompt_then_email`) | sent to the owner, and counted from them, only while the owner is a member |
| a tunnel client: its socket, its opens and forwards, its HTTP routes | the client only while its row admits its token and its owner is a member of its org, read at each call |

## Design

### The admission rule, at every gate (no kill switch)

- **Sessions.** Owning a device admits its owner only while the owner is a member of the device's org, and an owner
  who is not one is answered as any non-member is. The rule is one pure function, `owner_admitted`
  (`crates/modules/remote/src/access.rs:67`), over the membership read. It decides a new request
  (`resolve_session_authz`, `crates/modules/remote/src/controller.rs:799`; the owner at `:924`) and a resume
  (`access_decision`, `:1194`; the owner at `:1247`), which the device's claim and the viewer's rejoin run through
  `resume_gate` (`:1179`). A refusal that is the person's names its cause on `ResumeGate::Deny` (`:1134`). A
  membership read that fails admits no owner and decides nothing. A request is refused as one whose access could
  not be checked, as for the device's row below, never as a person without the right (`member_bits`, `:1370`, read
  at `:967`; the controller's roles likewise, `:1057`). A resume decides nothing (`ResumeGate::Unknown`, `:1138`),
  as for any read of the resume gate that fails.
- **The device's row.** A session request is refused when its device's row is gone or cannot be read, and a read
  that fails decides nothing (`device_read`, `crates/modules/remote/src/controller.rs:1350`, read at `:833`). A row
  that is gone, removed or never there, gets the answer a device the hub does not hold gets: `agent_offline`, in
  that error's own words. A read that fails gets `internal` with the sentence "Your access to this device could not
  be checked just now. Try again in a moment." (`GateRefusal`, `:1293`), and the server's line names what failed.
- **Owner consent.** A mode that asks the owner (`email`, `push`, and the email of `prompt_then_email`) asks them only
  while they are a member of the device's org (`consent_route`, `access.rs:79`, read per request by
  `consent_mode_for`, `:105`, from `controller.rs:956`). Otherwise the device's on-host prompt asks, as `prompt` does:
  every device row names an owner, so the prompt is the one other party to ask. Only a read that answers "not a
  member" does so. A read that fails decides nothing: the device's mode stands, with one WARN line, and the consumer
  and the link read the membership again. The consumer that sends the owner's request reads the membership when it
  handles the event, and sends nothing to an owner who is not a member: no request row, no link, no notice
  (`crates/modules/fleet/src/consent_consumer.rs:127`). A link counts only while its recipient is a member, read
  when it is used, right after its token is found (`crates/modules/fleet/src/consent.rs:52`). A link that does not
  count is answered as one that is not there, whatever its state (waiting, decided or expired), and decides nothing.
- **Tunnel grants.** A `UserId` subject matches the originator's owner only while that owner is a member of the org
  whose policies decide (`forward_subject`, `crates/modules/network/src/tunnel.rs:1567`; the read at `:1591`). The
  membership is read on each forward, on whichever pod serves it, and only when a live policy names the owner
  (`names_person`, `:1503`): at most one more indexed read per forward. A read that fails refuses that forward alone,
  never the socket (`:1773`), as an origin read that fails does (#4749). A subject with no counted owner matches no
  `UserId` subject (`crates/tunnel-core/src/policy.rs:130`). The FR-158 claim builds the same subject, and a read
  that fails refuses the claim (`crates/modules/network/src/tunnel_resume.rs:2006`).
- **Overlay rules.** A `UserId` selector matches a node through its owner only while that owner is a member of the
  compile's org, and `RoleId` selectors see only the roles held there (`counted`,
  `crates/modules/network/src/overlay.rs:3734`; the selector, `crates/tunnel-core/src/policy.rs:395`). The
  membership comes from the read each compile already makes per node for its roles (`member_roles`,
  `overlay.rs:2792`, through `TenantDao::member_live_role_ids_in`, `crates/services/src/dao/tenant.rs:920`, which
  answers `None` for a non-member), so the rule adds no read. Both source builders apply it. The strict one,
  `try_overlay_source_of` (`overlay.rs:2727`), answers a read that fails with its error, and a relay grant that asks
  it is refused. The netmap's, `overlay_source_of` (`:2817`), logs a read that fails and matches that node by
  `AllNodes` and `NodeId` rules alone in that compile. A removal re-fans the org's overlay
  (`crates/modules/network/src/membership.rs:107`), and `org_roles_changed` recompiles it.
- **Tunnel clients.** A tunnel client acts for its owner, so it is admitted only while its row admits its token and
  its owner is a member of its org: one rule, `tunnel_admission::admission`
  (`crates/modules/network/src/tunnel_admission.rs:91`), with the membership read at each call. Every path that asks
  whether a tunnel client may act asks it: the upgrade (`crates/modules/network/src/tunnel.rs:3526`), the 60 s check
  (`spawn_revocation_check`, `:2808`), each `rc:tunnel.open` (`open_refusal`, `:2553`), each forward's origin check
  (`forward_rows`, `:1960`), and the HTTP routes, the renewal and the agent roster (`accepted_tunnel_client`,
  `crates/modules/network/src/routes/tunnel.rs:582`). A client refused for its owner gets what a client refused for
  its row gets, with the reason `tunnel client's owner is not a member of its organization`
  (`tunnel_admission.rs:78`): `rc:tunnel.revoked` and close 4003 at the upgrade, `rc:tunnel.revoked` and the close
  at the 60 s check, `origin_revoked` at an open, `origin refused: <reason>` at a forward, and 401 on the HTTP routes. It adds no wire
  value: a released client stops on the frame, the code and the status whatever their text, as it does for its row
  (`rc:tunnel.revoked` and `origin_revoked` through `tunnel_core::refusal::refused_for_good`,
  `crates/tunnel-core/src/refusal.rs:89`; a 401 at the renewal, `agents/roomler-cli/src/credential.rs:186`). The
  way back is the owner's membership: a re-enrolment keeps a live row's owner. Each refusal writes one INFO
  line, `tunnel client refused`, with `cause` = `member_removed` (`tunnel_admission.rs:105`). A membership read that
  fails is answered as a row read that fails, on each path: the upgrade drops the socket with no frame and the client
  dials again, the 60 s check keeps the socket and reads again at its next tick, an open is answered
  `origin_lookup_failed` and retried, a forward is refused, and the HTTP routes answer 500.

### What ends at a change (kill switch `rc.access_ends`)

```mermaid
flowchart LR
    W["a write: member removed · role given or taken · role's mask edited · device allow-list or owner edited"] --> H["core.hooks"]
    H --> R["remote: decide again, on this pod"]
    R --> B["PodBus rc.access_recheck → every other pod holding one of the org's devices"]
    H --> N["network: re-fan the org's overlay"]
    T["each pod, every 60 s"] --> R2["decide again every session its hub holds"]
    R --> E["Hub::end_for_access"]
    B --> E
    R2 --> E
```

- **The hooks.** The remote module implements `org_member_removed` and `org_roles_changed`
  (`AccessHooks`, `crates/modules/remote/src/access.rs:253`, the module's hooks at
  `crates/modules/remote/src/lib.rs:418`). A removal decides the person's sessions on the org's devices at once
  (`access.rs:288`); a roles change schedules a pass over every session on the org's devices (`access.rs:321`): one
  pass per org at a time on each pod, 750 ms after the change, so changes that land during the wait join it and
  those that land during the pass cost exactly one more (`PassQueue`, `crates/modules/fleet/src/pass_queue.rs:36`).
  Neither returns an error: what a pod could not end is its re-check's.
- **Every pod.** Each pod decides the sessions its own hub holds (`recheck_here`, `access.rs:149`), and asks every
  other pod that holds a socket of one of the org's devices to do the same (`ask_other_pods`,
  `crates/modules/fleet/src/access.rs:184`; the answer, `wire_recheck`, `crates/modules/remote/src/access.rs:190`).
  A pod asked answers at once and queues its pass the same way, one per org, person and cause, and that pass decides
  its own sessions alone. The org's devices are read by id alone, with a projection
  (`AgentDao::live_ids_for_tenant`, `crates/services/src/dao/agent.rs:489`). A pod that does not answer is logged
  with `alert = rc_access_unreached`.
- **The re-check.** Every `rc.access_recheck_secs` (D2: 60 s) each pod decides every session its hub holds again,
  from the database (`spawn_recheck`, `access.rs:224`), so a session ends even when the message about a change never
  reached its pod. A read that fails decides nothing; the session stands until the next pass.
- **The end.** The hub lists the sessions a person controls as a member (`access_holders`,
  `crates/modules/fleet/src/hub/access.rs:69`: every session but an external one, FR-52, in any phase) and ends one
  only while it names the same person and device (`end_for_access`, `:89`): both ends told `rc:terminate` with
  `admin_terminated` and the limit `access_ended` (`:53`), which the audit's `session_ended` carries too, and the
  end written fenced at the number the hub holds.
- **The triggers.** `org_roles_changed` fires at every write of who holds which role, at a change of a role's
  permissions (`crates/api/src/routes/role.rs:229`), and at a change of a device's owner or allow-list
  (`crates/modules/fleet/src/agent.rs:2152`, `:2202`): right after that write is tried, whatever the edit answers
  after it, a later field's refusal or the write's own error included. A removal also re-fans the org's overlay
  (`crates/modules/network/src/membership.rs:107`).
- **The lines.** Every refusal and every end writes one INFO line, `rc access refused` or `rc access ended`, with
  `user`, `agent`, `session` when there is one, and `cause` = `member_removed` | `right_removed` | `recheck`
  (`refused`, `crates/modules/remote/src/access.rs:128`; `ended`, `crates/modules/fleet/src/access.rs:116`).

### Kill switches

| Switch | Default | Turns off |
|---|---|---|
| `rc.access_ends` (`crates/config/src/settings.rs:1269`) | `true` | the ends at a change and at the re-check |
| `rc.access_recheck_secs` (`:1269`) | `60` | (the period, not a switch) |

The admission rule at every gate has no switch. `rc.access_bus_drop` (`:1275`) is a test's: `serde(skip)`, so no
variable and no file sets it.

### Tests

- Unit: `owner_admitted` and `consent_route` (`access.rs`), the resume decision's cause and the request's device and
  membership reads (`controller.rs`), the
  tunnel subject (`policy.rs`; `names_person`, `tunnel.rs`), the overlay source (`overlay.rs`), the tunnel-client
  admission (`tunnel_admission.rs`), and the switch, the period and the test's seam (`settings.rs`).
- Integration (`crates/tests/src/access_ends_with_membership_tests.rs`), on real servers and real sockets:

| Cell | Shows |
|---|---|
| `a_removed_members_live_session_ends_at_once` | a removed member's session ends within 10 s, both ends told; another person's session is left as it is |
| `a_removal_through_another_pod_ends_the_session_where_it_is_held` | the same, with the removal made through a second pod sharing Redis |
| `a_change_of_rights_ends_the_session_it_does_not_admit` | the role taken, the role's mask edited, the device's allow-list edited, the device handed to someone else, also in an edit refused for a field after the owner; at the default period, so each end is the change's |
| `an_edit_that_keeps_the_right_leaves_the_session_as_it_is` | a mask edit that keeps the right leaves the session live after two of the pod's re-checks at 1 s; one that leaves it out ends it |
| `a_change_of_rights_through_another_pod_reaches_the_pod_that_holds_the_session` | a mask edit made through a second pod: one that keeps the right leaves the session live after a pass the message asked for and two re-checks; one that leaves it out ends it |
| `a_pod_that_drops_the_message_ends_the_session_at_its_recheck` | a pod that drops the change message ends the session at its re-check |
| `an_owner_who_is_not_a_member_is_refused_as_a_non_member_is` | the owner's session ends at the removal, and the next request is refused as a non-member's is |
| `consent_that_asks_the_owner_asks_them_only_while_they_are_a_member` | email consent asks the owner while a member, and the device's prompt otherwise |
| `a_consent_link_counts_only_while_its_recipient_is_a_member` | the link of a person who is not a member answers 404 as a link that is not there, whatever its state (waiting, decided or expired), and decides nothing; a member's links answer by their state |
| `nothing_goes_to_an_owner_who_is_not_a_member` | an approval asked of an owner who is not a member, and a break-glass notice to them, leave no request row, no mail and no notification; while they are a member, both reach them |
| `a_grant_naming_a_person_forwards_for_their_device_while_they_are_a_member` | the next forward under that grant is refused; a grant to the device and one to all users forward |
| `an_overlay_rule_naming_a_person_matches_their_device_while_they_are_a_member` | the removal tells the device its peer is gone, and its next join reaches nothing |
| `a_tunnel_client_is_admitted_only_while_its_owner_is_a_member` | the forward, the open, the renewal, the roster, the upgrade and the 60 s check refuse the client with the owner's reason; a member's client is served past its check |

A cell that reads a session after a pass waits on the pod's passes, counted by kind as each ends: its re-checks
and the passes another pod asked for (`AccessPasses`, `crates/modules/remote/src/access.rs:244`, on
`RemoteState::access_passes`). It is a test's seam; nothing reads it in production.

### P2: what ends on the devices (design; D4-D10 decided)

At P1's changes and at each pod's re-check, P2 ends the person's exec calls in flight, their SSH sessions on the
org's devices, and the open forwards that no tunnel policy covers any longer. The decision is the person's (D7): a
member of the device's org, holding the feature's right (`EXEC_DEVICE` or `SSH_DEVICE`), and on the device's
allow-list for that feature. A forward is decided again through the whole forward gate (D5). A read that fails
decides nothing. A new frame goes only to a device that advertises its verb, and a device that does not is sent
nothing new.

```mermaid
flowchart LR
    W["P1's changes"] --> H["core.hooks"]
    H --> F["fleet: the exec calls its hub holds"]
    H --> N["network: SSH grants and open forwards"]
    X["an edit of a device's exec allow-list"] --> F
    Y["an edit of a device's SSH allow-list"] --> N
    F --> FB["PodBus rc.exec_access_recheck → the other pods"]
    N --> NB["PodBus net.access_recheck → the other pods"]
    T["each pod, every rc.access_recheck_secs"] --> F
    T --> N
    F --> FE["the caller answered · rc:rpc.cancel · the service's row withdrawn"]
    N --> SE["rc:ssh.revoke (verb ssh-revoke)"]
    N --> TE["rc:tunnel.tcp.end · rc:tunnel.udp.end (verb tunnel-flow-end)"]
```

| What | Where the server finds it | How it ends | On the device |
|---|---|---|---|
| An exec call in flight | its waiter, on the pod that holds the device's socket (`ExecWaiter`, `crates/modules/fleet/src/hub.rs:4040`), which gains the org and the person | the waiter is answered at once with `no_permission` or `caller_not_allowed`, existing reasons, so every pod reads the audit row; `rc:rpc.cancel` (`hub.rs:3519`) ends the process; a command routed to the SYSTEM service has its pending row withdrawn | `rc:rpc.cancel` (`agents/roomlerd/src/signaling.rs:7367`) ends the request at any point before its result: a question that waits on the person at the device is withdrawn, and nothing runs after it |
| An SSH session | the granted `ssh_audit` rows (`crates/modules/network/src/routes/agent_ssh.rs:354`) of the devices on this pod that advertise `ssh-revoke`, whose session can be live (`window_floor`, `in_window`, `crates/modules/network/src/access.rs:99`, `:108`) and that were written before the pass began (`granted_on`, `crates/services/src/dao/ssh_audit.rs:199`), read by `granted_pairs` and `granted_rows` (`:100`, `:153`) through the `{agent_id, at}` and `{tenant_id, user_id, at}` indexes (`crates/modules/network/src/lib.rs:952-953`) | `rc:ssh.revoke {grant_ids}` to the device (`tell_ssh_revoke`, `crates/modules/fleet/src/hub/access.rs:220`): a grant the worker holds once per connection (D8), and one the SYSTEM service claimed at every pass that refuses it, so it is ended within one re-check period (`rc.access_recheck_secs`) of that pass while the device stays connected and its SYSTEM service answers it; a grant the SYSTEM service has not claimed has no granted row and no pass names it: the first pass after its claim tells it, and every pass after that while it is refused | each session a named grant authenticated ends, and a named grant not yet redeemed is dropped and refused if it arrives again (#3558's rule for a copy); a worker passes the ids it holds nothing of to its SYSTEM service (FR-105) (`revoke_grants`, `agents/roomlerd/src/ssh.rs:4141`) |
| An open forward | a flow table on each pod (`Flows`, `crates/modules/network/src/flows.rs:175`): a flow is recorded once the gate allows it and its relay to the exit is sent (`record_flow`, `crates/modules/network/src/tunnel.rs:1869`, called at `:1814`), and dropped at its close, its reject or its session's end; each re-check drops the flows of a session the pod holds no part of (`recheck_here`, `flows.rs:1036`); at most 4096 flows a session and 262,144 a pod, past which a flow is admitted and not recorded | `rc:tunnel.tcp.end` or `rc:tunnel.udp.end {session_id, flow_id}` to the exit, and to a device that opened the flow, once per connection (`tell_flow_end`, `crates/modules/fleet/src/hub/access.rs:296`), through the hub of whichever pod holds the device's socket (D11) | the flow's own end beside its session's cancel (`FlowEnd`, `FlowCancel::with_end`, `crates/tunnel-core/src/forward.rs:597`, `:570`), held in the process's live flows (`crates/tunnel-core/src/live_flows.rs`), on every transport; the exit's close carries `server_terminated` |

- **The re-check.** Fleet decides the exec calls its hub holds; network decides the grants of the devices whose
  sockets it holds, and its flow table. Each answers its own `PodBus` class at once and queues the pass with P1's
  `PassQueue`, which moves to fleet with `Cause` and the lookup of the other pods (re-exported where P1 has them).
  Every `rc.access_recheck_secs` each pod runs both passes from the database. Every read of either pass, the
  person's membership, permissions and roles, the device's row and the grants, goes to the primary, whatever the
  connection string prefers (`get_member_permissions_on_the_primary`, `member_live_role_ids_on_the_primary`,
  `crates/services/src/dao/tenant.rs:808`, `:879`; `find_live_in_tenant_on_the_primary`,
  `crates/services/src/dao/agent.rs:565`; `granted_pairs`, `granted_rows`).
- **The triggers.** P1's; an edit of a device's exec allow-list (`set_policy`,
  `crates/modules/fleet/src/agent_exec.rs:980`), which queues fleet's own pass over the org's exec calls when its
  allowed users or roles change, and only while `rc.device_access_ends` is on (`:1054`); and an edit of its SSH
  allow-list (`set_policy`, `crates/modules/network/src/routes/agent_ssh.rs:935`), which queues network's own pass
  over the org's SSH grants when its allowed users or roles change (`:1033`), and only while
  `rc.device_access_ends` is on (`ssh_roles_changed`, `crates/modules/network/src/access.rs:422`).
- **The wire.** New `ServerMsg` tags `rc:ssh.revoke`, `rc:tunnel.tcp.end` and `rc:tunnel.udp.end` (and
  `rc:tunnel.flows`, D6), each sent only to a connection whose `AgentCaps.rpc` holds its verb, `ssh-revoke` or
  `tunnel-flow-end`, matched by equality (`RpcCap`, `crates/remote_control/src/models.rs:1020`). A device that
  does not know a tag fails to parse it, drops that one frame and keeps its connection
  (`agents/roomlerd/src/signaling.rs:4216-4229`). The composition baseline is re-recorded for these tags alone, in a
  commit of its own.
- **The lines.** Every end writes one INFO line in P1's form, `rc access ended` with `user`, `agent` and `cause`,
  naming what ended: `exec_request`, `ssh_grant`, or `flow` with `proto` and `dst`.
- **The switch (D4).** `rc.device_access_ends`, default `true`, beside `rc.access_ends`; off, nothing in this
  section ends. On a device, `ROOMLERD_ACCESS_ENDS=0` withdraws both verbs at each announcement; on a Windows
  service install it is set in the service's `Environment` value, which a worker the service host starts as the
  person reads as well as its own environment, off in either being off. A cancel that withdraws a command still
  waiting on the device's person has no switch.
- **The deadline.** A granted session's deadline runs from the moment it authenticates (`auth_succeeded`,
  `agents/roomlerd/src/ssh.rs:1971`).
- **The host bound.** The forward gate refuses a destination host longer than 255 bytes, for TCP and UDP and from
  every origin, and a pass applies the same rule (`MAX_HOST_BYTES`, `crates/tunnel-core/src/policy.rs:207`, in
  `check_forward_request`, `:272`): no name a resolver can resolve is that long, so each flow the gate
  admits fits the table.

#### P2 tests

| PR | Integration (`crates/tests/src/access_ends_on_devices_tests.rs`) | Unit |
|---|---|---|
| exec | an in-process agent: a removed member's command in flight is answered within 10 s and its process ends; a role taken, a mask edit, an exec allow-list edit; an edit that keeps the right; a pod that drops the change message | the decision; the end and the device's answer exclusive in either order; a cancel during the question and between the question and the run; each of the pass's reads on the primary |
| SSH | `crates/tests/src/access_ends_ssh_tests.rs`, a device socket that advertises `ssh-revoke`: the removal, the role, the mask, the SSH allow-list edit, a removal through the other pod and a pod that drops the message each bring `rc:ssh.revoke` naming the person's grants alone; a grant written after a pass began is not named by it; a refused grant the SYSTEM service claimed is named by the change's own pass and told again at the next re-check on the same connection; a device without the verb hears nothing new and its next grant is confirmed; with the switch off, an SSH allow-list edit starts no pass | in the agent (`ssh-server`): a live session ends on a revoke that names its grant while another stays; a grant not yet redeemed is dropped and refused on arrival; the doorbell carries a revoke to the SYSTEM service, which answers that a grant named again ended nothing more; a session whose grant is revoked between its redemption and its registration, and one past the registry's bound, ends as it authenticates; a granted session's deadline runs from the moment it authenticates; the caps word and its switch, and the switch as a service's `Environment` value names it. On the server: the decision's three outcomes, the window and the pass's bound on the rows it reads, a grant the worker holds told once per connection and one the SYSTEM service holds at every call, the connection's bounded memory, one line per grant on a pod, `ssh` not implying `ssh-revoke`, and each of the pass's reads on the primary |
| forwards | `crates/tests/src/access_ends_forwards_tests.rs`, an exit and a device origin on raw device sockets that advertise `tunnel-flow-end`: the removal, on webrtc-dc-v1 and quic-v1, TCP and UDP, sends each of them the end of every flow a grant naming the owner admitted and of no flow a grant to the device admits, within 10 s; a role taken; a pod that drops the message ends it at its re-check; an exit without the verb is sent nothing while the device origin is sent the end; with the switch off nothing is recorded and nothing ends. One cell runs both devices' own signalling loops over quic-v1: the connection a grant naming the owner admitted closes within 10 s of the removal while one under a grant to the device carries bytes. One cell has R3's grace on: an exit that came back on the other pod within it is sent a refused flow's end on that pod, while the pod that admitted the flow keeps its session (D11; `an_exit_back_on_another_pod_within_the_grace_is_sent_the_end`, `crates/tests/src/access_ends_on_devices_tests.rs:559`) | the flow table on each close path, its bounds and the sweep; the decision's outcomes, each read once per pass and on the primary, a read that fails; the end once per connection to the exit and a device origin; a device on another pod asked for there once a pass, a device asked for nowhere, a pod that does not answer, and the asked pod's answer (D11; `crates/modules/network/src/flows/tests.rs:1189`, `:1271`, `:1320`, `:1396`); the report (D6); in the agent and `tunnel-core`, the live flows, a flow's own end on both data planes at the exit and at the client, the verb and its switch, and the report after `rc:tunnel.resumed` |

The tests crate builds the agent without its SSH server, so the SSH cells drive a device socket, and the device's end
is in the agent's unit cells.

#### P2 steps

1. Exec: the server's end and the agent's withdrawal, the pass machinery moved to fleet, the switch, the exec
   allow-list trigger.
2. SSH: the tag and its verb, the device's end, network's pass over grants, the SSH allow-list trigger.
3. Forwards: the tags and their verb, the cancel per flow, the exit's and the origin's end, the flow table and its
   pass.

Each PR is green on its own and carries its docs, and each PR's agent half ships in the next agent release after
its merge.

## Phases

| Phase | What | Kill switch |
|---|---|---|
| P1 | server only: the admission rule at every gate, the ends at a change, each pod's re-check, the lines, and the docs (`docs/security-baseline.md`, `docs/permissions.md`, `docs/remote-control.md`) | `rc.access_ends` (the ends only) |
| P2 | an agent release: at a change, the exec calls and SSH sessions it leaves uncovered end, and the forwards it leaves uncovered close ([above](#p2-what-ends-on-the-devices-design-d4-d10-decided)); SSH's 12 h ceiling (#3511) stays; and its docs (`docs/fleet-rpc.md`, `docs/roomler-ssh.md`, `docs/tunnels.md`) | `rc.device_access_ends` (D4) |

## Acceptance criteria

- [ ] P1 integration tests:
  - [ ] A removed member's live remote-control session ends within 10 s, with the viewer and the device on one pod,
    and on two pods.
  - [ ] The same holds for a member whose role loses the control right, for a role's mask edit, and for an edit of
    the device's allow-list or owner.
  - [ ] An owner who is not a member of the device's org is refused a new session, as any non-member is.
  - [ ] The org's overlay access rules are refreshed at the removal.
  - [ ] The consent, tunnel and overlay gates admit an owner only while a member.
  - [ ] A tunnel client is admitted only while its owner is a member of its org, on every path that asks.
  - [ ] Every existing remote-control, exec, SSH and tunnel cell stays green.
- [ ] P1: when a pod misses the change message, the session still ends within the re-check period. A test drops the
  message to show this.
- [ ] P1 field, after a promote: the reads D1 names.
- [ ] P2: SSH sessions and exec calls end at the change, and the forwards it leaves uncovered close. Integration tests
  show it (an in-process agent for exec and a forward; a device socket for SSH, with the device's end in the agent's
  unit cells), the change ships in an agent release, and a field read shows it there.
  - [ ] A removed member's exec call in flight is answered within 10 s and its process ends; the same for a role
    taken, a mask edit and an edit of the device's exec allow-list.
  - [ ] Within 10 s of the same changes, or of an edit of the device's SSH allow-list, the device is told to end the
    person's SSH grants and no one else's, and ends the sessions they authenticated.
  - [ ] A forward that no policy covers any longer closes at its exit within 10 s; one still covered by a grant to
    the device, to all users or to a role its owner holds stays open.
  - [ ] A pod that misses the change message ends each of them at its re-check.
  - [ ] A device that does not advertise a verb is sent nothing new and keeps working.
- [ ] P2 docs: `docs/fleet-rpc.md`, `docs/roomler-ssh.md`, `docs/tunnels.md`, `docs/security-baseline.md`,
  `docs/permissions.md` and `docs/remote-control.md` state what ends, with `file:line` anchors.
- [ ] Docs: `docs/security-baseline.md`, `docs/permissions.md` and `docs/remote-control.md` state the rule, with
  `file:line` anchors.

## Open decisions

- **D1, where the field read runs.** Open (the coordinator's). Recommended: a throwaway org on production with a
  second identity, on the operator's word; its rows are removed after the read.
- **D2, the re-check period.** Decided: 60 s.
- **D3, what a removed person owns.** Decided: their devices stay in the org, their rows unchanged, and ownership
  counts only while the owner is a member, at every gate: remote-control sessions, overlay rules that name a person,
  tunnel grants that name a person, and the owner's consent. A tunnel client acts for its owner, so it is admitted
  only while its owner is a member of its org, on every path that asks; the removal also ends the person's tunnel
  clients in the org (`end_tunnel_clients_of`, `crates/modules/network/src/membership.rs:97`).
- **D4, P2's switch.** Decided: `rc.device_access_ends` (default `true`) beside `rc.access_ends`, so P2 is turned
  off without turning P1 off; on a device, `ROOMLERD_ACCESS_ENDS=0` withdraws `ssh-revoke` and `tunnel-flow-end` at
  each announcement. A cancel that withdraws a command still waiting on the device's person has no switch.
- **D5, the rule a forward answers to.** Decided: one rule, a flow lives while the forward gate admits it. A pass
  decides on durable state read from the database only: the origin's and the exit's rows (deleted, quarantined),
  the org's live policies, the owner's membership and roles, and the subject match. It never ends a flow for
  transient state: a socket's presence or absence, a kept session's hold or resume window, the exit's presence, a
  rate limit or a cache miss. A read that fails decides nothing for the flows that need it. A policy write fires no
  pass of its own; the periodic pass decides its flows again.
- **D6, a kept session that resumes on another pod.** Decided: after `rc:tunnel.resumed`, an exit with the verb
  sends `rc:tunnel.flows {session_id, flows}`. The server takes it as input that can only end flows: it records the
  reported flows for the next decision and admits nothing on its word, the report is capped by the session's own
  flow limit, and a flow it names that does not belong to that session's originator and exit is dropped. A server
  that does not know the tag skips the frame. Built in PR-3: the exit answers a claim it settles, and a repeated
  answer, with the flows it carries as that session's exit (`report_tunnel_flows`,
  `agents/roomlerd/src/signaling.rs:8288`), and the server reads a report only from the exit of a session kept live
  on its pod and records it under the kept session's own origin, owner and org, at most 4096 flows (`take_report`,
  `crates/modules/network/src/flows.rs:1113`).
- **D7, what the person's decision reads.** Decided: the person only: their membership of the device's org, the
  feature's right (`EXEC_DEVICE` or `SSH_DEVICE`; `ADMINISTRATOR` holds every bit) and their place on the device's
  allow-list for the feature. The org's switch, the device's mode, its shells and the origin's `can_originate` are
  not decided again.
- **D8, how often a device is told.** Decided: once per connection of the device, by a memory that lives in the
  connection's own hub entry, so a new connection starts with none. The device's revoke and flow end are idempotent,
  and a new connection is told again. An SSH grant the device's SYSTEM service claimed is told at every pass that
  refuses it instead, so it is ended within one re-check period of that pass while the device stays connected and
  its SYSTEM service answers it.
- **D9, the steps.** Decided: three PRs in order, each green on its own and each merged before the next starts:
  PR-1 exec, with the pass machinery moved to fleet and re-exported by remote; PR-2 SSH; PR-3 forwards.
- **D10, the names.** Decided: the verbs `ssh-revoke` and `tunnel-flow-end`, each matched by equality (`ssh`
  matches neither, and neither matches `ssh` or `ssh-consent`); the tags `rc:ssh.revoke`, `rc:tunnel.tcp.end`,
  `rc:tunnel.udp.end` and `rc:tunnel.flows`; the bus classes `rc.exec_access_recheck` and `net.access_recheck`.
- **D11, a device connected to another pod.** Decided: a pass tells a refused flow's device through the hub of
  the pod that holds its socket. With R3's grace on (`rc.tunnel_grace_secs` above 0; it is 0 by default), an exit
  that comes back on another pod within the grace keeps its sessions, and the pod that admitted their flows keeps
  their records but cannot reach the exit through its own hub; a device origin can be connected to another pod as
  well. After its own tells, the pass reads the presence records of the devices not connected to its pod, in one
  read, and asks the pod each record names, once a device and a pass, on the `PodBus` class `net.flow_end`,
  naming each flow the device is to be told (`ask_away`, `crates/modules/network/src/flows/other_pods.rs:397`).
  The asked pod decides nothing: it tells each flow through its own hub, once per connection (D8), and answers
  what each tell did (`answer_ask`, `:225`). The asking pod counts each end sent there and writes the flow's line
  the first time it is told. A device with no record, or one naming the asking pod, is asked for nowhere. Records
  that cannot be read, and a pod that does not answer within the bus's deadline, are one WARN a pass with
  `alert = rc_access_unreached`, and the next pass asks again. Ruled out: the asked pod taking the flows as a
  report of its own (D6) and deciding them, and asking every pod.

## Out of scope

- Ending a person's login in every org at once (a token epoch): the known issue "user sessions are irrevocable".
- A shorter SSH ceiling.
- SSH keys that a device keeps in its own config.
- Fewer reads per pass: a pass reads the device, the org and the membership of each session; one read per org and
  pass is later work.
- One membership read per forward: a tunnel client's forward reads its owner's membership in its admission and again
  for its subject; reading it once is later work.
- A database error on the request path answers `internal`, which the viewer does not retry in a reconnect cycle; a
  retryable answer for every read on that path is later work.
- The command-line tunnel client's own end of a flow its exit closed: a CLI release.
- A cancel owed to a device that is away when the call ends is not sent again at its reconnect.

## Related

#3511 (SSH's ceiling), FR-27 (host consent), FR-52 (external access, which has gates of its own), FR-138 (the resume),
FR-158 (the tunnel claim), FR-162 (a socket budget per identity).

## Field log

| Date | Version | Read | Result |
|---|---|---|---|
