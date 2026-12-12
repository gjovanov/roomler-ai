// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
pub mod fixtures;

/// FR-163 P2 — a tunnel forward's live flows end when the forward gate would
/// not admit them: the flow's exit, and a device that originated it, are sent
/// `rc:tunnel.tcp.end` / `rc:tunnel.udp.end` when they say `tunnel-flow-end`,
/// and a device that does not say it is sent nothing.
#[cfg(test)]
mod access_ends_forwards_tests;
/// FR-163 P2 — a person's Fleet RPC calls in flight end with their membership
/// of the device's org, their right to run commands there, or their place on
/// the device's exec allow-list, and the command ends on the device.
#[cfg(test)]
mod access_ends_on_devices_tests;
/// FR-163 P2 — a person's roomler SSH grants end with their membership of the
/// device's org, their right to SSH there, or their place on the device's SSH
/// allow-list: the device is sent `rc:ssh.revoke` naming them, and a device
/// that does not say `ssh-revoke` is sent nothing.
#[cfg(test)]
mod access_ends_ssh_tests;
/// FR-163 — a person's access ends with their membership of the org, or with
/// their right: live remote sessions on every pod, ownership, consent, tunnel
/// grants that name a person, overlay rules that name one, and tunnel clients.
#[cfg(test)]
mod access_ends_with_membership_tests;
/// #3199 — the way back from an expired activation link: one answer for every
/// address, both rate limits, and who can ever be mailed.
#[cfg(test)]
mod activation_resend_tests;
#[cfg(test)]
mod auth_tests;
#[cfg(test)]
mod channel_crud_tests;
#[cfg(test)]
mod channel_tests;
/// #3327 — a deleted message or file answers nothing: every route keyed by
/// its id answers 404, a write that raced the delete matches nothing, and a
/// row that never carried `deleted_at` is live.
#[cfg(test)]
mod chat_tombstone_tests;
/// The `media:*` socket namespace admits only a live participant of the
/// room's call: org, room visibility and call session for `media:join`, the
/// connection's seat for every other command, on both sides of the socket.
#[cfg(test)]
mod conference_gate_tests;
#[cfg(test)]
mod conference_message_tests;
/// The per-socket limit on `media:*` frames: a join into a full Business
/// meeting passes the shipped limit (and measures it), a flood is refused,
/// the socket stays.
#[cfg(test)]
mod conference_rate_tests;
#[cfg(test)]
mod conference_tests;
/// FR-127 P1 — receive what is visible: `caps: ["view"]`, `media:view`, the
/// viewer's pause against the owner's (AC2), the kill switch, the other pod.
#[cfg(test)]
mod conference_view_tests;
#[cfg(test)]
mod export_tests;
#[cfg(test)]
mod file_tests;
/// FR-157 P2 — the server's read of a Mac's screen-worker word: the counts in
/// both overviews, the device list's filter, and none of it while
/// `rc.gui_worker_read` is off.
#[cfg(test)]
mod gui_worker_tests;
/// An org membership takes its room memberships with it; an operator step
/// ends the rows an org membership left before that.
#[cfg(test)]
mod membership_end_tests;
/// A person's tunnel clients end with their org membership: the hook, the
/// enrollment that re-asks, and the operator step for what removals left.
#[cfg(test)]
mod membership_tunnel_tests;
#[cfg(test)]
mod message_tests;
#[cfg(test)]
mod multi_tenancy_tests;
#[cfg(test)]
mod reaction_tests;
#[cfg(test)]
mod recording_tests;
/// A room's messages and files are reached only by someone who may read the
/// room: every message- or file-keyed route, the file lists, uploads, search,
/// attachments and typing.
#[cfg(test)]
mod room_access_tests;
/// #4409 — a room's stored member count is the number of its member rows,
/// from its creation on, and the repair of the counts stored wrong.
#[cfg(test)]
mod room_member_count_tests;
/// #4448 — a room's message count is the number of its live messages: a post
/// counts one, a delete takes its one away, on every room route.
#[cfg(test)]
mod room_message_count_tests;
/// A reply's thread and quote are live messages of its own room, a thread
/// lists its own room's replies, and a mention reaches the room's members.
#[cfg(test)]
mod thread_reply_tests;

/// Tests of the fixture itself, not of the product — see the module docs.
#[cfg(test)]
mod harness_tests;

/// FR-69 — the composition baseline (routes, index plan, wire names) asserted
/// identical after every module move. See docs/fr/FR-69-modular-monolith.md.
#[cfg(test)]
mod composition_tests;

#[cfg(test)]
mod agent_crash_tests;
#[cfg(test)]
mod agent_e2e_tests;
#[cfg(test)]
mod agent_exec_tests;
/// FR-22 Part 5 — the server tells a device that asks how far it accepts a
/// control socket's hand-over, and tells no other device anything.
#[cfg(test)]
mod agent_handover_tests;
#[cfg(test)]
mod agent_presence_tests;
/// FR-28 — the control socket's redial on the load balancer's 502, through the
/// real signaling loop and a scripted front.
#[cfg(test)]
mod agent_redial_tests;
/// #4685 — a device's control socket registers only while its row is live:
/// every registration reads the row on the primary after the Hub admits it.
#[cfg(test)]
mod agent_registration_tests;
/// #2267 — a removal (or an archive) tells a connected device at once with
/// `rc:goodbye AgentDeleted`, instead of leaving it its socket.
#[cfg(test)]
mod agent_removal_tests;
/// #3627 — a removed device that enrolls again starts from a new device's
/// settings: what the removed device was allowed does not come back with its
/// machine id.
#[cfg(test)]
mod agent_revive_tests;
/// #4704 — each pod's round ends a device's control socket once its row is
/// removed or quarantined, and the presence writes leave such a row's status.
#[cfg(test)]
mod agent_row_round_tests;
/// FR-84 D5a — `/api/agent/self/{devices,mesh}`: a device's own view of its
/// org is exactly its netmap ∪ itself (the negative control lives here).
#[cfg(test)]
mod agent_self_tests;
/// #3517 — the agent socket's disconnect line says how the socket ended.
#[cfg(test)]
mod agent_socket_end_tests;
/// #4675 — the agent socket's writer, its queue and its send deadline, on a
/// real server.
#[cfg(test)]
mod agent_socket_writer_tests;
#[cfg(test)]
mod agent_tests;
/// #4189 — four answers that sent a stored id or time raw, read through the
/// routes: every id the 24-hex string, every time RFC 3339.
#[cfg(test)]
mod answer_wire_tests;
/// FR-88 P1a — sign-up attribution: stored once at creation, absent from
/// every user-facing response, parked across OAuth, counted for the admin.
#[cfg(test)]
mod attribution_tests;
#[cfg(test)]
mod billing_tests;
#[cfg(test)]
mod cluster_tests;
#[cfg(test)]
mod cors_tests;
/// #4600 — the DERP socket's receive deadline on real servers: a node gone
/// silent is ended and its registration let go, a healthy idle node stays, a
/// socket that never registers is ended, and the end of an old socket leaves a
/// newer registration of its key in place, on its own pod or another.
#[cfg(test)]
mod derp_deadline_tests;
/// A device's crash reports and uploaded logs are read under `MANAGE_AGENTS`
/// (audit views: a removed device still reads), and what a device uploads is
/// scrubbed again at ingest, every string field included.
#[cfg(test)]
mod device_diagnostics_tests;
#[cfg(test)]
mod device_list_tests;
#[cfg(test)]
mod device_naming_tests;
/// #3565 — a device row's version is its daemon's own: an enrollment stores
/// the program that enrolled, in a field of its own, and a pin to a row with
/// no reported version is refused unless it is forced.
#[cfg(test)]
mod device_version_tests;
#[cfg(test)]
mod enroll_key_tests;
/// An enrollment credential works only while the person who minted it may
/// still enroll devices in its org: the redemption asks again, and a removal
/// revokes the person's keys.
#[cfg(test)]
mod enrollment_issuer_tests;
#[cfg(test)]
mod ephemeral_tests;
#[cfg(test)]
mod exec_service_tests;
// FR-52 P3c — the loopback proof: an outsider logs into the REAL agent through
// the server. ⚠️ A test file that is not registered here compiles green and
// runs nothing (P1 shipped one that way for a day).
#[cfg(test)]
mod extauth_tests;
#[cfg(test)]
mod external_access_tests;
/// FR-102 P6 — the purestat puller (seven closed days frozen once, a frozen
/// day never rewritten, a failed pull recorded rather than read as 0) and
/// the Campaigns table (both planes joined by the normalised key; a revoked
/// key reads `not_measured`, AC16's control; unmounted modules named).
#[cfg(test)]
mod growth_campaigns_tests;
/// FR-102 P8 — the ingest key and routes (AC18: a snapshot pushed twice is
/// stored once; an unknown platform and post text are refused; a wrong key
/// is a 404), and the Channels table's join with the reach column it fills.
#[cfg(test)]
mod growth_channels_tests;
/// FR-102 P1d — the daily digest: every section's exact numbers on a seeded
/// day, the once-only claim under two concurrent runs (AC23), the routes,
/// the no-address rule, and the purestat client against a fake server.
#[cfg(test)]
mod growth_digest_tests;
/// FR-102 P2 — the account funnel with pending/settled (AC6),
/// `growth_org_daily` surviving the audit TTL and dying with the org
/// (AC8), the weekly cohorts and the org views.
#[cfg(test)]
mod growth_funnel_tests;
/// FR-102 P7 — the GitHub puller against a fake GitHub (the closed day's
/// snapshot read once in its window, releases paged, drafts out, traffic
/// only with a token, a refused token recorded rather than zeroed) and its
/// readers (snapshots differenced, a gap read as null, never 0).
#[cfg(test)]
mod growth_github_tests;
/// FR-102 P5 — the newsletter's delivery side: SendGrid's signed Event
/// Webhook refusing what it cannot verify before parsing it, recording only
/// the four events, suppressing a hard bounce at the next send (AC14's test
/// half); the per-issue unsubscribe; the per-issue table and the digest.
#[cfg(test)]
mod growth_newsletter_tests;
/// FR-102 P10 — the read key (AC20: the admin's numbers on every GET view,
/// the empty 404 on every write and on the admin surface), the weekly
/// roll-up's once-only claim and routes, and the alert rules firing once,
/// clearing, and mailing at most once a day.
#[cfg(test)]
mod growth_p10_tests;
/// FR-102 P9a — remote-desktop quality from what is already recorded: the
/// nightly freeze of `growth_quality_daily` from the four sources as they
/// are really written (the camelCase crash payload, the browser's
/// `rc.connect` records, the agents' own batches), both scopes, the 7-day
/// log horizon, the Quality view and the digest's and weekly's sections.
#[cfg(test)]
mod growth_quality_tests;
/// FR-102 P4 — billed revenue through Stripe's own signature scheme (AC13's
/// test half: the lifecycle's invoice amounts, MRR month by month, the
/// coupon control), the frozen months surviving an org's purge, the
/// backfill against a fake Stripe, and the quota-collision counter.
#[cfg(test)]
mod growth_revenue_tests;
/// FR-102 P7 — the search pullers against fakes of Google, Bing and the
/// blog's feed: only final Search Console days, the service account's
/// token exchange, the weighted position, URL Inspection into
/// `growth_content`, Bing at its own grain, every refusal recorded.
#[cfg(test)]
mod growth_search_tests;
/// FR-102 P3b — the setup wizard's opt-in diagnostics (AC12's server half):
/// a record stored with exactly its fields and nothing about the request,
/// every invalid field refused with nothing stored, the kill switch's empty
/// 404, the per-run cap, the nightly freeze into `growth_daily`, and the
/// digest's `wizard_steps` over opted-in runs.
#[cfg(test)]
mod growth_setup_diagnostics_tests;
/// FR-102 — growth observability: the campaign taxonomy at ingress (AC5),
/// the exclusion list and the set every growth number applies (AC4).
#[cfg(test)]
mod growth_tests;
/// FR-102 P3 — the install trace: the token ledger (AC11), the fetch
/// counters by client class with the updater never counted (AC10), and the
/// enroll's `install` claim as the row records it.
#[cfg(test)]
mod install_trace_tests;
#[cfg(test)]
mod invite_tests;
#[cfg(test)]
mod keep_busy_tests;
#[cfg(test)]
mod key_rotation_tests;
/// An org's MagicDNS settings are changed under `MANAGE_AGENTS`, the bit
/// decided before the body is read, and read by any member.
#[cfg(test)]
mod magic_dns_permission_tests;
/// FR-115 P5 — the meeting-length cap: warned at 55, ended at 60, once.
#[cfg(test)]
mod meeting_cap_tests;
/// A member's roles are the org's own roles their row lists, read where a
/// rule is evaluated; role ids are written only from the org's roles; a
/// deleted role leaves its holders.
#[cfg(test)]
mod member_role_ids_tests;
#[cfg(test)]
mod member_tests;
#[cfg(test)]
mod newsletter_tests;
#[cfg(test)]
mod notification_tests;
#[cfg(test)]
mod oauth_tests;
/// FR-115 P3 — an organization's concurrent remote-session cap: refused at
/// start with the holder named, per seat on Pro, carried across pods.
#[cfg(test)]
mod org_session_cap_tests;
/// #4402 — a fan-out pass writes one line for the peers it could not reach,
/// not one line a peer.
#[cfg(test)]
mod overlay_fan_log_tests;
#[cfg(test)]
mod overlay_growth_tests;
#[cfg(test)]
mod overlay_route_offer_tests;
#[cfg(test)]
mod overlay_tests;
#[cfg(test)]
mod pagination_tests;
/// FR-129 A1 — device pairing, the server half: the daemon and tunnel
/// flows end to end, two halves, two pods, the codes (a user code or a
/// forged device code retrieves nothing; the device code in no response
/// but start's), slow-down, expiry, denial, the gate re-checked at delivery,
/// the device cap and an archived org refusing a paired token like a pasted
/// one, the address and account ceilings, the kill switch, the audit trail.
#[cfg(test)]
mod pairing_tests;
/// FR-137 P2 — FR-90's two parse-only wire fields are refused, never served as
/// the owner's, and the audit rows Hive left still list.
#[cfg(test)]
mod parked_wire_tests;
#[cfg(test)]
mod pdf_export_tests;
/// FR-100 P1a — a device's identity key as the fleet stores and shows it, and
/// the real agent's hello carrying one it keeps beside its config.
#[cfg(test)]
mod peer_auth_key_tests;
#[cfg(test)]
mod peer_relay_mint_tests;
#[cfg(test)]
mod peer_relay_tests;
#[cfg(test)]
mod plan_limit_tests;
#[cfg(test)]
mod privacy_activity_tests;
#[cfg(test)]
mod privacy_gate_tests;
/// FR-156 P2a — an operator's update push carries its deadline and its id to
/// the device's socket, says which targets wait for their live work (the
/// `update-wait` verb), sends every push at once with `rc.update_wait` off,
/// and the device's `update_wait` word reaches its row from the caps.
#[cfg(test)]
mod push_deadline_tests;
#[cfg(test)]
mod rate_limit_tests;
/// #4042 — a viewer's hang-up of a session that runs through the cross-pod
/// relay reaches the pod that holds it, at the window's default of 0 and with
/// it on, within a bound measured from a same-pod hang-up; the next Connect
/// gets a new session; and another member's hang-up is refused as on one pod.
#[cfg(test)]
mod rc_cross_pod_hangup_tests;
#[cfg(test)]
mod rc_idle_limit_tests;
#[cfg(test)]
mod rc_no_common_codec_tests;
#[cfg(test)]
mod rc_overlay_default_tests;
#[cfg(test)]
mod rc_request_ceiling_tests;
/// FR-138 P1b-1 — the device's half of the server's resume: the announce, the
/// durable detach, the claim on either pod with the gate run again, fencing,
/// the registration read's inferred ends, and off is today.
#[cfg(test)]
mod rc_resume_claim_tests;
/// FR-138 — how a resumable session ends at the edges the reviews of P1b
/// found: a session its viewer may not hold, a claim refused for no one's
/// choice, two claims of one device racing, the device's own end after an
/// inferred one, a hold nobody rejoins, and the first end over an inferred
/// one.
#[cfg(test)]
mod rc_resume_ends_tests;
/// FR-138 — the server's resume at the edges deferred to "PR D": a detached
/// session's slot against a request on its own pod, a lost claim and the
/// winner's lease, a displaced claim's detach written back, a detached
/// lease's life, the external marker and D3 at the claim, an admin's end that
/// cannot be written, and the rejoin's gate rate.
#[cfg(test)]
mod rc_resume_pd_tests;
/// FR-138 P1b-2 — the viewer's half of the server's resume: the hold through
/// the viewer's own socket loss, the rejoin on either pod with the gate run
/// again, the slot a held session never costs its own viewer (`replaces`
/// and the same-person orphan rule), the ends written to the row while no
/// pod holds the session, a device's own end after its hello, and off is
/// today.
#[cfg(test)]
mod rc_resume_rejoin_tests;
/// FR-138 (D5 = A) — a redial's `replaces` of a session no hub on its pod
/// holds: a detached row ends `agent_disconnect`, marked `end_source:
/// redial`, which the device's own end after its hello replaces; an attached
/// one stays `controller_hangup`.
#[cfg(test)]
mod rc_resume_replaces_tests;
/// FR-138 P1b-2, part two — the rest of the server's resume: the sweep, the
/// re-announce on a scope change, and the dead-row close.
#[cfg(test)]
mod rc_resume_sweep_tests;
/// FR-138 P1a — the session-resume wire, row and scope, all inert: the scope
/// is a platform admin's, an audit listing reads the new kinds and an unknown
/// one, and at the window's default of 0 the new wire changes nothing.
#[cfg(test)]
mod rc_resume_tests;
#[cfg(test)]
mod rc_session_limits_tests;
#[cfg(test)]
mod rc_session_policy_tests;
/// #3840 — a Redis that stops answering, with no reset and no close, fails a
/// command on the shared connection and a request that awaits one within the
/// response timeout, instead of hanging.
#[cfg(test)]
mod redis_bound_tests;
/// #3952 — a Redis subscriber whose own connection goes deaf finds it within
/// a stated bound and subscribes again; a subscribe that gets no answer gives
/// up within #3840's bounds; a healthy subscriber never subscribes again.
#[cfg(test)]
mod redis_subscriber_tests;
#[cfg(test)]
mod relay_allowance_tests;
#[cfg(test)]
mod relay_region_tests;
#[cfg(test)]
mod remote_control_tests;
#[cfg(test)]
mod remote_recording_tests;
/// #4402 — a request writes a line at production's level only when its
/// answer is worth reading: a refusal, an error, or a slow answer.
#[cfg(test)]
mod request_log_tests;
/// FR-40 P2 — a key a device rotated away from cannot be used to rejoin:
/// refused `key_retired` at join and DERP under the org's `enforce`, the
/// device with the verb ordered to rotate (once), `warn` and `off` admit.
#[cfg(test)]
mod retired_key_tests;
#[cfg(test)]
mod role_reconcile_tests;
#[cfg(test)]
mod role_tests;
#[cfg(test)]
mod room_visibility_tests;
/// #3950 — the seat check's follow-ups: a document that does not decode costs
/// only the seats it bears on their verdict, the room guard decides each end,
/// a pass ends only the seats it read, and an ended seat settles its call once.
#[cfg(test)]
mod seat_check_tests;
/// FR-102 P9c — the carrier a session rides: the agent records it on
/// `rc:session.stats` once Active, and the server stores it on
/// `remote_sessions.carrier` — a code only, absent read as unknown, never
/// overwritten by a later sample with none.
#[cfg(test)]
mod session_carrier_tests;
/// FR-132 P1 (§3b) — the viewer's decode errors: a real viewer peer reports
/// one on the control channel, the real agent counts it and sends a sample at
/// once, and the server stores `remote_sessions.stats.decode_errors`; a
/// counted zero is stored as zero, and a sample that did not count never
/// overwrites a stored count.
#[cfg(test)]
mod session_decode_errors_tests;
/// FR-102 P9b — the post-session rating's server half: a party stores one
/// rating with codes only, everyone else is refused with a code, the kill
/// switch's empty 404, `purge_user`, and the digest's `quality.ratings`.
#[cfg(test)]
mod session_feedback_tests;
/// FR-135 R2 — `rc:media-plan` and `rc:viewer-hz` through a real agent and a real
/// viewer peer: the verb, the plan on the control channel, and the viewer's
/// refresh reaching the agent.
#[cfg(test)]
mod session_media_plan_tests;
/// FR-129 B1-s — `GET /api/setup/features`: the Phase B kill switch (one per
/// OS since B1-s2, the legacy `wizard_unix_daemon` for both; default off) and
/// `pairing`, each following its setting, read by a guest and a member alike.
#[cfg(test)]
mod setup_features_tests;
/// FR-55 P4 — a device that says it is going to sleep reads "asleep" until its
/// next hello, and only the connection that said hello can say so.
#[cfg(test)]
mod sleep_announce_tests;
/// FR-162 P0 — the socket table on a real server: the pod's status shows
/// what it holds, an hour reaches `stats_sockets`, and the two switches.
#[cfg(test)]
mod socket_budget_tests;
#[cfg(test)]
mod ssh_grant_ack_tests;
#[cfg(test)]
mod ssh_service_tests;
#[cfg(test)]
mod stats_tests;
#[cfg(test)]
mod subscribe_tests;
#[cfg(test)]
mod tenant_archive_tests;
/// FR-103 — device credentials renew themselves, and a removal ends every
/// earlier token (agents and tunnel clients alike).
#[cfg(test)]
mod token_renewal_tests;
/// FR-155 P1a — a device trades its agent token for one of the next
/// generation: one rotation per generation, an answer that was lost asked for
/// again with its rotation key, at most one first rotation an hour, the
/// switches, and the audit.
#[cfg(test)]
mod token_rotation_tests;
/// #1821, #1829 — what a removal leaves behind answers nothing: External
/// access on a removed device, and an overlay join on the socket it still holds.
#[cfg(test)]
mod tombstone_tests;
/// FR-111 P4a — the org's on-screen control presets: any member reads them,
/// `MANAGE_TENANT` writes them, a foreign id is a 404, a bad body is refused
/// with a code, and an org keeps at most fifty.
#[cfg(test)]
mod touch_preset_tests;
#[cfg(test)]
mod transfer_activity_tests;
/// #4553 — a tunnel client's presence comes from its live socket, on either
/// pod, and from the heartbeat trail only when there is no directory to ask.
#[cfg(test)]
mod tunnel_client_presence_tests;
/// #3328 — a tunnel enrollment token enrolls once, and re-enrolling a machine
/// id that already has a tunnel client revives it only for its owner or a
/// holder of `MANAGE_AGENTS`.
#[cfg(test)]
mod tunnel_enroll_tests;
/// #4821 — a tunnel open whose exit is not connected is answered at once,
/// with a code every client retries, and the retry opens on quic-v1 once the
/// exit is back.
#[cfg(test)]
mod tunnel_open_exit_not_connected_tests;
/// An org's tunnel policies are read and written under `MANAGE_AGENTS`, the
/// bit decided before the policy or the body is read; the forward itself is
/// the policy's to decide.
#[cfg(test)]
mod tunnel_policy_permission_tests;
/// FR-158 P2a — a live quic-v1 tunnel session kept across a drop of either
/// device's control socket for a window: the record, the detach, and every
/// end (the pod's timer, the sweep, a refused claim, a removed device).
#[cfg(test)]
mod tunnel_resume_tests;
/// #3635 — a tunnel policy whose subject is a role forwards for the people who
/// hold that role in the policy's org, read on every forward request.
#[cfg(test)]
mod tunnel_role_subject_tests;
/// #4501 — an in-flight tunnel connection across a pod roll and across its
/// exit's control socket cycling, on two pods.
#[cfg(test)]
mod tunnel_survival_tests;
#[cfg(test)]
mod tunnel_tests;
/// FR-115 P4b — coturn's per-allocation totals into `turn_bytes`, for the
/// org a charged TURN username names, once per allocation leg.
#[cfg(test)]
mod turn_usage_tests;
#[cfg(test)]
mod tutorial_tests;
/// #3656 — a native client's credential in an `Authorization: Bearer` header
/// on `/ws` and `/derp`, beside the query form released clients send.
#[cfg(test)]
mod upgrade_credential_tests;
#[cfg(test)]
mod usage_ledger_tests;
/// #4657, #4600 — the user socket's writer, its Ping and its receive deadline
/// on a real server: a client that reads every frame stays, a silent one is
/// ended, and the server ignores a client's `presence:update`.
#[cfg(test)]
mod user_socket_tests;
#[cfg(test)]
mod ws_auth_tests;
