# Security baseline

The controls that hold the product's security properties up, and **why each one
is shaped the way it is**. Most were written after a real defect; the reasoning
is the load-bearing part, because nearly every one of them reads as an
over-complication to someone who did not see the failure.

> **Scope.** This is the *server and web* baseline. The device-side gates —
> exec, SSH, remote config, peer relays — are default-deny ladders documented
> with their features: [fleet-rpc.md](fleet-rpc.md), [roomler-ssh.md](roomler-ssh.md),
> [remote-config.md](remote-config.md), [peer-relays.md](peer-relays.md).
> The permission bit catalogue is [permissions.md](permissions.md).

```mermaid
flowchart TB
    subgraph edge["Edge"]
        CORS["CORS · rate limit · security headers · CSP"]
    end
    subgraph ident["Identity — who is this?"]
        JWT["JWT: one audience per credential, cross-audience rejected"]
        COOK["Session cookie — HttpOnly, Secure in prod"]
        EMAIL["Email ownership — the unique index is a RESERVATION"]
    end
    subgraph authz["Authorization — may they?"]
        MEMB["Tenant membership"]
        OBJ["Object-level scoping — resolve WITHIN the tenant"]
        PERM["Permission bits + managed-role reconcile"]
        ROLES["A member's roles — the org's own, read where a rule is evaluated"]
    end
    subgraph plane["Data-plane guards"]
        AGENT["Agent token → row status-checked on every use"]
        CEIL["Per-(caller, device) exec/SSH ceilings"]
        SSRF["Push endpoint SSRF validation"]
        CONTENT["Upload sniffing · message HTML allowlist"]
    end
    edge --> ident --> authz --> plane
```

---

## 1 · Identity and sessions

| Control | Shape |
|---|---|
| Access token | 7 d (`ROOMLER__JWT__*`) |
| Refresh token | 30 d |
| Hashing | Argon2 |
| Audiences | `Access` · `Refresh` · `Enrollment` (single-use, 10 min) · `Agent` (1 y) · `TunnelEnrollment` (single-use, 10 min) · `TunnelClient` (1 y) |

`verify_agent_token` rejects a user JWT and vice-versa; locked by tests in
`crates/services/src/auth/mod.rs::tests`.

**Cookies carry `Secure` in production** (`app.environment == "production"`;
plain http in dev so the localhost flow still works). The cookie *is* a full API
credential — the auth extractor accepts it — so it must never travel in
cleartext.

**JWT default secret**: with `app.environment=production` the server **refuses to
boot** on the built-in default secret. Development keeps a loud warning.

### The browser no longer holds tokens (closed 2026-08-25, re-verified 2026-08-26)

Browser sessions used to hand JS **both** tokens — access (7 d) + refresh (30 d)
in `localStorage` — and shipped the access token in URL **query strings**
(`/oauth/callback?token=`, `/ws?token=`) that nginx logged in plaintext. Any XSS
stole 30 days of re-mintable access that survived logout.

Closed by the cookie-only session work (#680/#682/#690/#691). Current state,
verified against the tree rather than from memory:

- the only `localStorage` use left is a boolean `SIGNED_IN` hint documented as
  *not* a credential (`ui/src/api/session.ts`), plus a one-shot purge of the
  legacy token keys;
- `ui/src/stores/ws.ts` no longer puts `token=` on the WS dial;
- `oauth_callback` returns the token in the **URL fragment**, which browsers
  never send to a server, so it cannot reach an access log or a `Referer`.

⚠️ Two transitional shims remain and can be dropped now both halves have rolled:
the server still appends `#token=` for cached older bundles, and
`OAuthCallbackView.vue`'s comments still describe accepting a query-string form
the code no longer reads.

### Native clients' credentials ride a header (#3656)

The daemon's agent JWT, the tunnel CLI's TunnelClient JWT and a regional relay's
admission ticket are long-lived bearer credentials, and a request line is what
access logs and URL-logging proxies record. So `/ws` (agent and tunnel-client
roles), `/derp` and `derp-relay` take them as `Authorization: Bearer`, the header
every other native route already reads.

- **The query form stays.** Every daemon and CLI before 0.4.210 sends `token=` (or
  `ticket=`), and a device that cannot connect cannot update. It goes only when no
  supported client sends it.
- **The header decides.** With a Bearer header present the query is not read, so a
  good query never rescues a refused header. Another scheme counts as no header.
- **Only the carrier changed.** The credential reaches the same checks in both
  forms: audience, `tid`, the device's row (deletion first) and its token
  generation.
- **A refusal says which it was.** `WWW-Authenticate: Bearer realm="roomler"`,
  with `error="invalid_token"` when a credential arrived. A client tries the query
  form only after a refusal without that `error`, so a refused credential is never
  sent again in a URL.
- **Not ambient.** A browser cannot put a header on a WebSocket handshake, so
  reading one on the native roles opens nothing to a page; the browser role still
  reads no header.
- The relay PoP's nginx logs the path without its query
  (`scripts/relay-pop/nginx-pop.conf.tpl`), as the pod's nginx logs neither
  socket (`files/nginx-pod.conf`). The server's own spans drop a query that names a
  token (`crates/api/src/lib.rs`).
- **Only the header keeps a credential out of every log.** An access-log setting
  does not reach nginx's error log, which names the whole request line, query
  included, whenever the upstream cannot be reached: a pod restarting behind the
  load balancer, an API still booting behind the pod's nginx, a PoP whose
  `derp-relay` is down. A client that still puts its credential in the URL can
  land there, whatever the access log says.
- **The clients send the header (0.4.210) and fall back once.** A redial in the
  query form follows only a refusal with no verdict on the credential, and an
  endpoint where that redial upgraded keeps the query form for 6 h, in memory
  ([real-time.md](real-time.md#how-the-daemon-and-the-cli-dial-3656)).
- **No client log writes the request.** tungstenite writes a client's whole upgrade
  request at TRACE, the `Authorization` line included; the daemon's and the CLI's
  subscribers drop those lines whatever `RUST_LOG` asks (`upgrade_auth::may_log`).

### Open: user sessions are irrevocable

`logout` only clears the cookie, there is **no password-change flow at all** (no
route exists), and nothing checks a `token_epoch` (the identifier appears nowhere
in the tree). A stolen access token stays valid for its full 7 days, and
disabling or deleting a user does not end their live sessions. Refresh tokens are
not rotated, so reuse is undetectable.

**Fix** = a `token_epoch` in the claims, checked on verify.

⚠️ The **agent** half of this is fixed. `agent_log.rs` / `agent_crash.rs` no
longer parse the bearer themselves: both go through
`crates/modules/fleet/src/auth_agent.rs::AuthAgent`, which loads the row
(`find_any_in_tenant`) and refuses via `refusal_reason`.
⚠️ A lookup **failure is deliberately 500, not 401** — a Mongo blip must not tell
a healthy fleet its credentials were revoked, which would turn a database wobble
into an enrollment storm.
⚠️ **Deletion wins over status**: the cascade tombstones the row without
necessarily rewriting `status`, so an Online-looking tombstone still refuses.
Verified in the field 2026-08-30, when a throwaway device's agent JWT was
surfaced in a daemon log line and the device had already been deleted.

---

## 2 · Email ownership — the invariant that closes the nOAuth class

The invariant in `find_or_create_by_oauth` is that **`users.email` holds an
address only if that account PROVED it**. It is a UNIQUE index, so it is a
*reservation*, not a contact field, and it is what account-linking keys off.

Three rules implement it. All three are load-bearing:

1. An **unverified** provider assertion takes a `.invalid` placeholder (RFC 2606)
   with the claim recorded in the non-indexed `unverified_email` — so a hostile
   Entra tenant cannot even *reserve* an address it does not own, let alone link
   into one.
2. Linking checks the **target** account is verified too — otherwise an attacker
   registers `victim@corp` with a password, never activates, and collects the
   victim's later Google sign-in, after which the activation mail *that lands in
   the victim's own inbox* hands over a password login.
3. A proven identity **evicts** an unproven claim instead of inheriting it. Safe
   only because an unverified account cannot have been signed into (password
   login refuses it; any verified provider identity would have made it verified).

On top of those, **step 2c** refuses an *unverified* identity whose asserted
address already belongs to someone (#610). That one is a **UX policy, not a
security control**: it arrived as a mechanical necessity (the create used to
collide on email and blame the username) and the placeholder removed the
collision, so it could now mint a parallel account and simply chooses not to,
because that account would be invisible to whoever owns the address.

> Deleting 2c costs UX. Deleting any of the three above costs security.

⚠️ Do **not** "simplify" this back to a one-sided `email_verified` check — that
was the state between #360 and this fix, and it left both the reservation and the
unactivated-signup paths open. Locked by 4 unit tests on the placeholders + 4
integration tests in `oauth_tests`.
⚠️ #610 and #613 fixed the same defect with different designs, in parallel
sessions, and git auto-merged them cleanly — verify the result on the buildhost
lane, because CI does not run this crate.
⚠️ **Microsoft is the only provider that is *always* unverified** (its Graph
`mail`/UPN are tenant-settable); its `id` (the `oid`) stays trusted and is the
provider-identity key.

### The activation resend (#3199)

`POST /api/auth/resend-activation` is an open form that mails whoever its body
names, keyed on the same reservation. It changes none of the three rules above: it
never writes `email`, never sets `is_verified`, and a row it reaches stays unproven
until a link is redeemed. It exists because a re-registration that replaced an
unverified row would have reopened exactly those rules. What binds it:

- **One answer.** A 202 and one sentence for an address that is unknown, waiting,
  active or inside the cooldown (`accept_resend`). `subscribe` draws the same line;
  see its module note.
- **The answer does not wait for the lookup.** `subscribe` detaches its mail, and
  that is not enough here, because a known address also costs more Mongo round trips
  than an unknown one. `accept_resend` is deliberately not `async`, so it cannot await
  the row. ⚠️ Moving the lookup back into the handler is a timing oracle, and
  `the_answer_does_not_wait_for_the_lookup` fails if it does.
- **Two limits, and only one of them is visible.** Per client address, a 429 that
  cannot depend on the address. Per account, a 15-minute cooldown that sends nothing
  and says nothing, because a 429 would fire only for an address with an account.
  ⚠️ Keep the cooldown's stamp on the `users` row: `activation_codes` is TTL-reaped,
  so at a 5-minute link a stamp kept there is gone before it has run.
- **Only a password sign-up that is still waiting is mailed**
  (`UserDao::claim_activation_resend`). Never an active account, a tombstone or a
  `.invalid` placeholder. An evicted row keeps its password, so the address is what
  excludes it.
- **The mail carries the sign-up's own text**, so `display_name` is escaped
  (`render_activation`). Unescaped, this route would be a way to send a stranger's
  HTML from our domain on demand.
- **The token is 21 characters, up from 7.** Redeeming it is what proves an address,
  and each resend opens a new window to guess it in.

Two residuals, neither of them new:

- `POST /api/auth/register`'s 409 still says an address is taken. Closing that would
  mean answering 201 for a taken address and mailing its owner instead, which is a
  separate change.
- A stranger who registered someone else's address can have the activation mail sent
  again, at the cooldown's pace, and whoever clicks it hands that stranger a password
  login. Registering a case variant of the address could already do this, because the
  index is case-sensitive. The mail's "if you did not create an account, please ignore
  this email" is what stands in the way of both.

### OAuth CSRF

`oauth_redirect` binds its random `state` to the browser in a short-lived
`HttpOnly` `oauth_state` cookie, and `oauth_callback` **requires** the query
`state` to equal it (double-submit), clearing it one-shot.

Before this the state was minted and thrown away with the callback validating
nothing, so an attacker could feed a victim a pre-obtained `code` and silently
sign them into the **attacker's** account (login CSRF): everything the victim
then wrote landed in the attacker's account.

⚠️ Any test driving `/api/oauth/callback/*` directly must now send the cookie.

---

## 3 · Authorization

### Object-level tenant scoping (closes a CRITICAL cross-tenant break, 2026-08-23)

**`is_member(tid)` is NOT an authorization check for anything keyed by id.**

Any user can create a tenant for free (`routes/tenant::create` is gated only by
`AuthUser`), so a caller can *always* satisfy `is_member` for a tenant they own
and then pass **another** tenant's `room_id` / `message_id`. The older
collaboration handlers did exactly that, and the DAO reads (`find_in_room`,
`find_pinned`, `find_thread_replies`, `find_by_room`, `list_members`,
`list_participants`) filter by the bare id with **no `tenant_id`**.

That exposed every org's chat history, bulk xlsx export, room rosters, recordings
and live call state to any authenticated account, and allowed injecting
`@everyone` messages into another org's channel.

**The invariant now: resolve the object WITHIN the tenant before touching it** —
`guards::require_room_in_tenant` / `require_message_in_room` / `require_file`
(chat's `guards.rs`). They check membership *and* resolve the object in the
tenant, so a foreign id 404s and leaks neither content nor existence.

⚠️ A handler keyed by `message_id` **must** use the message guard, not the room
one — the two ids are decoupled, so a caller can pass their own room with a
foreign message. `guards::require_message_in_room` binds them: the path room
passes the room guard, and the message is a live message of that room. The path
room is then the message's own, and every message route fans out to it.
⚠️ **One guard per id kind, room visibility included** (`crates/modules/chat/src/guards.rs`):

| Id | Guard |
|---|---|
| room | `require_room_in_tenant` |
| message | `require_message_in_room`: the path room, then a live message of it |
| file | `require_file`: a live file of the path tenant, then its own room through the same visibility gate |
| recording (`conference`) | `recording::delete`: the path room through `require_room_in_tenant`, then a live recording of that room (`RecordingDao::find_live_in_room`); deleted by its starter or a `MANAGE_CHANNELS` holder, as a room delete removes its recordings |

A listing that spans rooms (the org's files, search) keeps to `room_reach`, the
same rule over every room of the org at once: content only from rooms the caller
may read, and a Secret room listed to its members only. An upload names a room
through the room guard, an edit is the author's (404 otherwise), and a file
delete is the uploader's (403 otherwise, as a message delete is the author's).
`room_access_tests::every_message_and_file_route_answers_only_for_a_room_the_caller_can_read`
walks every route with a message or file id in its path, as the composition
baseline lists them, so a new one cannot skip its guard unnoticed.
⚠️ **Never re-fetch with a bare `find_by_id` after a tenant-scoped write**:
`message::update` did, and returned another tenant's content in the response even
though the write itself was correctly scoped.
⚠️ **An id in a request body is resolved like one in the path.** A reply's
`thread_id` and `referenced_message_id` must name a live message of the reply's own
room (`MessageDao::find_live_in_room`), or the send answers the 404 a nonexistent
message gets, before anything is written. The thread-metadata write, the thread
listing, the root's re-read and the boot-time thread repair are scoped to that
tenant and room, and a mention notifies members of the room only.
⚠️ `room::join` additionally requires `is_open` — it previously had **no checks at
all**, so anyone could join any private room in any org and receive its WS
fan-out. `room::update`/`delete` now require `MANAGE_CHANNELS` (they were
member-only, so any guest could archive or cascade-delete a channel).

### A member's roles are the org's own, read where a rule is evaluated

A role is a group of people inside one org, and an id in a membership row only
points at it. **Every gate counts the ids of a member's row that are `roles` rows
of the org it decides for, read at that decision**, and nothing else. The
permission mask (`TenantDao::get_member_permissions`) and every rule that names a
role (the tunnel forward, the overlay ACL, a device's remote-control, SSH and exec
allow-lists) read through one filter, `TenantDao::org_roles_among`
(`crates/services/src/dao/tenant.rs:729`). Each reader, each writer and the delete
are in [permissions.md](permissions.md#which-roles-count-the-orgs-own-read-where-they-are-used).

- **Scoped to the org like any id.** A role of another org never satisfies a rule
  here and never grants a bit here, whatever a membership row lists.
- **Read where it is used.** Nothing caches a member's roles at an enrollment, a
  socket's connect or a session's start. A role taken back or deleted stops
  counting at the next decision, and a change of roles re-fans the org's overlay
  while its ACL is `warn` or `enforce`.
- **Written only from the org, for every caller.** `ADMINISTRATOR` passes the
  permission-bit check of a grant, never the lookup. Assigning a role, adding a
  member and creating an invite resolve each role in the org (404 otherwise); a
  policy write that adds a role id the org does not have is a 400
  `Unknown role id`; an invite gives at redemption only the roles its org still has.
- **Deleting a role takes it from its holders**: the role row goes, then its id is
  pulled from the org's membership rows (`RoleDao::delete`,
  `crates/services/src/dao/role.rs:114`).
- ⚠️ **The read-time filter stays, with the writes checked too.** It is the half no
  write path can get around, and a membership row can still list an id the org no
  longer has (a pull that failed, an assign that raced a delete). Such an id is
  inert, so correctness needs no migration.
- ⚠️ **Default-deny.** A failed read, a non-member and a missing role all give an
  empty role set: role entries do not match, the failure is logged at WARN, and
  every other subject kind is decided as before. A failed read never becomes an
  allow.
- ⚠️ **An empty role set is not an empty allow-list.** On a device's policies an
  allow-list with no entries means no restriction by role. So a stored role id is
  never pruned, on a write or on a role's delete: removing the last one would turn
  "nobody by role" into "everybody". A policy write accepts back the ids it already
  stores, because the editors send them on every save.

`crates/tests/src/member_role_ids_tests.rs` pins each reader, each writer and the
delete, with a positive control that every member keeps the permissions their roles
give.

### Access ends with the membership or the right it rests on (FR-163)

**Owning a device admits its owner only while they are a member of the device's org,
at every gate that admits a person to a device, and what a membership or a right
admitted ends with it, on every pod.** The spec is
[FR-163](fr/FR-163-access-ends-with-membership.md).

| Gate | The rule | Where |
|---|---|---|
| a remote-control request, and a resume (the device's claim, the viewer's rejoin) | the owner is admitted only while a member of the device's org; an owner who is not one is answered as any non-member is | `owner_admitted`, `crates/modules/remote/src/access.rs:67`; the request, `crates/modules/remote/src/controller.rs:924`; the resume, `:1247` |
| the owner's consent (`email`, `push`, the email of `prompt_then_email`) | the owner is asked only while a member; otherwise the device's on-host prompt asks. Nothing is sent to an owner who is not a member, and their link answers 404 whatever its state and decides nothing | `consent_route`, `crates/modules/remote/src/access.rs:79`; `crates/modules/fleet/src/consent_consumer.rs:127`; `crates/modules/fleet/src/consent.rs:52` |
| a tunnel grant that names a person (`UserId`) | the originator's owner matches only while a member of the org whose policies decide, read on each forward | `forward_subject`, `crates/modules/network/src/tunnel.rs:1591` |
| an overlay rule that names a person (`UserId`) | a node matches through its owner only while the owner is a member of the compile's org | `counted`, `crates/modules/network/src/overlay.rs:3734` |
| a tunnel client, on every path that asks | admitted only while its owner is a member of its org, read at each call | `tunnel_admission::admission`, `crates/modules/network/src/tunnel_admission.rs:91` ([below](#a-tunnel-client-ends-with-its-owners-membership)) |

- **Read where it decides, with no switch.** Each gate reads the membership at its
  decision, and nothing caches it.
- **A live remote-control session ends at a change.** A removal from the org, a role
  given or taken, a role's permissions edited, and a device's allow-list or owner
  edited each have the sessions on the org's devices decided again (`AccessHooks`,
  `crates/modules/remote/src/access.rs:253`), on the pod that holds each one: a pod
  decides the sessions its own hub holds, and asks every other pod that holds one of
  the org's devices to do the same (`PodBus` `rc.access_recheck`). A session the
  decision does not admit ends, both ends told `rc:terminate` `admin_terminated` with
  the limit `access_ended` (`end_for_access`, `crates/modules/fleet/src/hub/access.rs:89`).
- **Each pod re-checks its own sessions** every `rc.access_recheck_secs` (60 s) from
  the database (`spawn_recheck`, `crates/modules/remote/src/access.rs:224`), so a
  session ends within that period even when the message about a change never reached
  its pod.
- **A Fleet RPC call in flight ends at a change.** The same changes, and an edit of a
  device's exec allow-list, have the org's calls in flight decided again for the
  person who asked, on the pod that holds each, and so does each pod's re-check: a
  member of the device's org, holding `EXEC_DEVICE` there, and on the device's exec
  allow-list, by the rules a new call's gates 2 and 3 run (`the_right`, `the_allow_list`,
  `crates/modules/fleet/src/access.rs:245`, `:275`). A call the decision does not admit
  is answered at once, refused `no_permission` or `caller_not_allowed`, and its device
  is told once to end the command (`end_call`, `crates/modules/fleet/src/access.rs:356`;
  [fleet-rpc.md](fleet-rpc.md#a-call-in-flight-ends-with-its-callers-access-fr-163)).
- **A roomler SSH session ends at a change.** The same changes, and an edit of a
  device's SSH allow-list in its users or roles, have the grants on the org's devices
  decided again for the person each was granted to, on the pod that holds each
  device, and so does each pod's re-check: a member of the device's org, holding
  `SSH_DEVICE` there, and on the device's SSH allow-list (`ssh_right`,
  `ssh_allow_list`, `crates/modules/network/src/access.rs:130`, `:152`). A device
  that advertises `ssh-revoke` is told `rc:ssh.revoke` of each grant the decision
  does not admit, once per connection for a grant its worker holds and at every
  pass for one its SYSTEM service claimed, and ends the sessions that grant admitted
  (`pass_here`, `crates/modules/network/src/access.rs:255`;
  [roomler-ssh.md](roomler-ssh.md#a-granted-session-ends-with-its-persons-access-fr-163)).
- **A tunnel forward's live flow is sent its end at a change.** The same changes have the live
  flows the org's policies decide decided again through the forward gate, on the pod
  whose gate admitted each, and so does each pod's re-check: the origin's row and the
  exit's, the org's live policies, and the subject they match, the owner's membership
  and roles included (`decide`, `crates/modules/network/src/flows.rs:813`). The exit,
  and a device origin, are each sent `rc:tunnel.tcp.end` or `rc:tunnel.udp.end` for
  each flow the gate does not admit, once per connection and only on a connection
  that advertises `tunnel-flow-end`, and end that flow alone (`end_flow`,
  `flows.rs:955`;
  [tunnels.md](tunnels.md#a-live-flow-ends-when-the-forward-gate-does-not-admit-it-fr-163)).
  What a resumed session's exit reports of its flows is recorded for the next
  decision, and nothing is admitted on it.
- ⚠️ **A read that fails decides nothing.** A re-check or a resume whose read fails
  leaves the session as it is until the next decision, and a pass leaves a Fleet RPC
  call, an SSH grant or a forward's flow as it is until the next pass; a request whose
  membership or role read fails is refused as one whose access could not be checked,
  never as a person without the right (`member_bits`,
  `crates/modules/remote/src/controller.rs:1370`); a
  tunnel client's is answered as a row read that fails. A session
  request is refused when its device's row is gone or cannot be read (`device_read`,
  `crates/modules/remote/src/controller.rs:1350`). An owner's consent keeps the device's
  mode when the owner's membership could not be read (`consent_route`,
  `crates/modules/remote/src/access.rs:79`).
- **The lines.** Every refusal and every end writes one INFO line, `rc access refused`
  or `rc access ended`, with `user`, `agent`, `session` (a Fleet RPC call's:
  `exec_request`; an SSH grant's: `ssh_grant`; a forward's flow: `session`, `flow`,
  `proto` and `dst`), `cause` (`member_removed`, `right_removed` or `recheck`) and
  `why`.
- **Kill switches:** `rc.access_ends` (`crates/config/src/settings.rs:1262`, default
  `true`) turns off the ends of sessions at a change and the re-check, and
  `rc.device_access_ends` (`:1291`, default `true`) those of Fleet RPC calls, roomler
  SSH sessions and tunnel forwards' flows; neither turns off a gate's rule.
- **The devices a removed person owns stay in the org**, their rows unchanged
  (FR-163 D3): removing one stays a device manager's decision.

`crates/tests/src/access_ends_with_membership_tests.rs` pins each gate and each end of a
session, `crates/tests/src/access_ends_on_devices_tests.rs` each end of a Fleet RPC
call, `crates/tests/src/access_ends_ssh_tests.rs` each end of a roomler SSH grant, and
`crates/tests/src/access_ends_forwards_tests.rs` each end of a forward's flow.

### A tunnel policy is a grant: `MANAGE_AGENTS`, reads included

A tunnel policy names who may reach which `host:port` through which of the org's
devices, so writing one is granting access. Every `…/tunnel-policy` route needs
**`MANAGE_AGENTS` in the path org**, the bit the overlay ACL beside it sits behind
(`tunnel_policy_manager`, `crates/modules/network/src/routes/tunnel.rs:999`; the
overlay twin is `gate`, `crates/modules/network/src/routes/overlay_policy.rs:157`).
The org's owner and admins hold it; the managed `moderator`, `member` and `guest`
roles do not.

- **Membership authorizes no grant.** The rule above is about ids; a route that
  creates a grant has no id to resolve, and `is_member` is still not enough for it.
  Being someone a policy may name does not make you someone who may write one.
- **The reads too.** The list is the org's whole tunnel ACL: every subject, every
  target device, and the internal hosts, ranges and ports behind them. A member
  learns what they may reach by reaching it; a refused forward says `acl_denied`.
- **The bit is decided first**, before the policy id is parsed, the body read or a
  policy looked up. A member without it gets one 403 `forbidden` whatever the id
  names (a policy of their org, another org's, nothing) or the body is, so the
  refusal says nothing about which policies exist. It is never `not_a_member`, the
  one 403 the web app leaves the org on; someone outside the org is still told
  `not_a_member`. For a holder, another org's policy or an id that names nothing is
  a 404.
- ⚠️ **A body that does not parse is no exception** (#4187). Taken as an extractor,
  axum's `Json<T>` refuses such a body before the handler runs, so its 400, 415 or
  422 came before the gate. The tunnel-policy writes, and the overlay ACL's create,
  update and mode, take the body as `Result<Json<T>, JsonRejection>` and read it
  with `let Json(body) = body?;` straight after the gate. `ApiError::JsonBody`
  (`crates/core/src/error.rs:55`) answers it exactly as the extractor did, the
  status and the plain-text words, so a holder sees no change. The extractor
  still buffers and parses the bytes before the handler runs, as `Bytes` would;
  what waits for the gate is its answer. The overlay ACL's half is pinned in
  `crates/tests/src/overlay_tests.rs` (`overlay_acl_decides_the_bit_before_the_body`).
  The rest of the network module's gated writes followed in #4218, and a guard now
  holds the order in every module ([below](#a-gated-write-decides-its-gate-before-it-reads-its-body)).
- ⚠️ **The forward itself reads no permission bit, and must not.**
  `handle_forward_request` (`crates/modules/network/src/tunnel.rs:1649`) asks only
  the policies: default deny, first match. The policy IS the grant. It exists to let
  people who hold no management bit reach what a holder named them for, so a bit on
  the forward would either defeat it or repeat it. When a policy names a role, the
  forward reads which roles the person holds in the org at that forward; in a policy a
  role is a group of people, and its permission bits are not read
  ([tunnels.md](tunnels.md#who-a-forward-is-matched-as-3635)). What keeps the
  chain sound is who may write the policy, and the exit device's own `forward_acl`
  stays its last word ([tunnels.md](tunnels.md#policy--two-independent-gates)).
- **The web app asks the mask first** (`canManageTunnelPolicies`,
  `ui/src/utils/permissions.ts:375`). The store sends nothing for a caller without
  the bit, a server 403 lands in the same state, and the Tunnel ACL tab then says who
  manages policies instead of drawing an editor ([permissions.md](permissions.md) §5).

`crates/tests/src/tunnel_policy_permission_tests.rs` pins each point, the last one
end to end through a member's own tunnel client.

### The org's MagicDNS: `MANAGE_AGENTS` to change it, any member to read it

The org's MagicDNS domain and upstream resolvers (`…/magic-dns`) are applied by every
overlay node of the org: its resolver answers for the domain and forwards every other
name upstream, and under an exit node the host's whole DNS goes there
([magicdns.md](magicdns.md#who-sets-the-domain-and-the-upstreams)). Changing them
changes every node's DNS, so **`PUT …/magic-dns` needs `MANAGE_AGENTS`**, like the
overlay ACL's mode and the retired-key switch (`set_magic_dns`,
`crates/modules/network/src/routes/overlay_route.rs:564`):

- **Decided first**, before the body is read (#4218), normalized, or the plan gate or
  the domain checks run. A member without the bit gets one 403 `forbidden` whatever
  the body says, one that does not parse included, never `not_a_member`; someone
  outside the org still gets `not_a_member`.
  Switching MagicDNS off, or setting only the upstreams, is a change like any other.
- **The read stays any member's**, unlike the tunnel ACL's above, and the difference
  is the content: every node of the org receives the domain and the resolvers in its
  netmap anyway, and a member reaches peers by `<node>.<domain>`. The tunnel ACL is a
  map of everyone's grants that no member needs.
- **The web app asks the mask first** (`canEditMagicDns`,
  `ui/src/utils/permissions.ts:392`): a member without the bit sees the
  current settings read-only with a note, and a save the server refuses turns the page
  read-only rather than showing an error.

`crates/tests/src/magic_dns_permission_tests.rs` pins each point.

### A gated write decides its gate before it reads its body

axum runs a handler's extractors before the handler's first line, and `Json<T>` as an
extractor answers a body that does not parse there: 400, 413, 415 or 422. A write that
takes `Json<T>` and decides its gate in its body therefore answers such a body before
the gate. A caller the gate refuses is told about the body instead of being refused,
and a platform-operator route, which answers anyone else 404 so that it stays unseen,
is seen (#4187, #4218, #4254).

- **The order.** A write gated on a permission bit or on the platform-operator
  allowlist takes `Result<Json<T>, JsonRejection>` and unwraps it with
  `let Json(body) = body?;` straight after its gate, before it parses or looks up any
  id its gate does not need (a bit's gate asks about one org, so that org's id is
  parsed first). A caller the gate refuses gets the gate's answer, whatever the body
  is. A caller it lets through gets what the extractor answered, the status and the
  plain-text words (`ApiError::JsonBody`, `crates/core/src/error.rs:55`), whatever the
  id is, as before.
- **Where it holds.** Every gated write of the api crate and of every module:
  - `network` (#4187, #4218): the overlay ACL and tunnel-policy writes, the route and
    exit-node approvals, `PUT …/magic-dns`, the retired-key switch, the peer-relay
    mode, a device's SSH policy, the org's SSH settings, a tunnel client's update and
    the block renumber, and the four platform-operator routes: block reclaim, host
    reconcile, orphans and the tunnel-client prune.
  - the api crate (#4254): an invite, a batch of invites and an added member
    (`INVITE_MEMBERS`), a role's create and update (`MANAGE_ROLES`), and the growth
    exclusions (platform operator).
  - `chat` (#4254): a room's update (`MANAGE_CHANNELS`, after the room guard) and the
    room-membership prune (platform operator). A message's edit answers its author
    check before its body too, where the guard cannot see it (below).
  - `fleet` (#4254): a device's settings, the forced self-update of one device and of
    the fleet, a device's exec policy and an ephemeral enrollment key's mint
    (`MANAGE_AGENTS`), and the org's exec switch, ephemeral-key settings, external
    access and keep-busy settings (`MANAGE_TENANT`). Adding a device to a second org
    is below.
  - `remote` (#4254): the org's remote-session policy and limits (`MANAGE_TENANT`).
  - `saas` (#4254): the newsletter's create, edit, test send and send (platform
    operator). The send takes `Result<Option<Json<T>>, JsonRejection>`, so a request
    with no content type still reaches it with no body.

  The fleet module's `rc-resume-scope` and the remote module's `close-dead` read theirs
  after the platform-operator check too, and answer an operator's malformed body a 400
  JSON.
- **A gate that needs the body comes after it.** Two such gates sit among these
  writes:
  - the billing writes, `POST /api/stripe/checkout`, `/change-plan` and `/portal`:
    their gate asks about the org the body's `tenant_id` names, and their routes carry
    no org in their path. They are on the guard's `BY_DESIGN` list.
  - adding a device to a second org (`POST …/agent/{agent_id}/join-org`) asks
    `MANAGE_AGENTS` of two orgs: of the path's org before the body, and of the org the
    body names after it, since only the body names that org. A holder on the path's
    org who sends a body that does not parse gets the extractor's answer, as no org
    was named. The scan sees the first gate before the body, and no list holds it.
- **The guard.** `gate_before_body` (`crates/api/src/gate_before_body.rs`), a unit
  test of the api crate, reads the server's source: the api crate, `roomler-core` and
  every module. It fails when a function takes its body as `Json<T>` or
  `Option<Json<T>>` and calls a gate, or takes the `Result` of either and uses it
  before its gate. A gate is a function, other than a handler, that checks a
  permission bit (`permissions::has`) or the allowlist (`platform_admins.contains`),
  or that calls a gate, so a new helper built on `require_permission` is one without
  being named. Its `BY_DESIGN` list holds the checks that need the body, each with
  why. It may only shrink: an entry the scan no longer flags fails the test until it
  is removed.
- ⚠️ **What it cannot see** is written in its header: an ownership or author check, a
  check called as a method or through a macro, a handler a macro writes, and the other
  extractors that answer before the handler runs (`Query<T>`, a typed `Path<T>`,
  `Form<T>`, `Multipart`, a `Bytes` or `String` body's 413). Those stay the reviewer's.
  A message's edit (`chat::message::update`) is one: since #4254 its author check is
  answered before its body, so someone who is not the author gets the answer a missing
  message gets, whatever the body holds. Only its integration test
  (`crates/tests/src/room_access_tests.rs`) shows that order.

The routes are pinned by the integration tests that cover them: each file has a test
that a caller the gate refuses gets its answer for `{`, a field of the wrong type and
a body sent as `text/plain` (`does_not_parse` in its name), and a control that a
caller it lets through gets the extractor's answer
(`crates/tests/src/tunnel_policy_permission_tests.rs`, `holder_problems`).

### A 403 is an answer, not an expired credential (FR-82)

Full treatment in [permissions.md](permissions.md). The two rules that bind new
code:

- **A 403 never ends a session, on any method.** The only 403 with a navigation
  is `not_a_member` (`ApiError::NotAMember` ⇒ `error: "not_a_member"`, a
  server-sent **code** — never a message-string sniff, because chat's
  `Forbidden("Not a member of this room")` is the same shape and must not evict
  anyone from their org), and it leaves the *tenant*, not the product.
- ⚠️⚠️ **The default direction is the guarantee**: an unclassified 403 does
  nothing but throw, so a newly-added gated route is inert on the client by
  construction.

- **A system-managed role is reconciled, not frozen at its birthday.** One
  `role::MANAGED_ROLES` table, reconciled by `TenantDao::reconcile_managed_roles`
  under the existing `startup_maintenance` lease.
  ⚠️⚠️ **Additive (`stored | definition`), never a replace** — a managed mask *is*
  editable, so overwriting would silently revoke an org's own grant.
  ⚠️⚠️ `EXEC_DEVICE`/`SSH_DEVICE` are in no row below the `ADMINISTRATOR` bypass,
  and `no_managed_role_below_administrator_seeds_a_root_shell` enforces it: the
  reconcile grants what the table says to **every existing org**, so
  `DEFAULT_ADMIN |= EXEC_DEVICE` — a one-token edit that reads as tidying — would
  open exec-as-SYSTEM deployment-wide at the next boot, with no migration to
  review and no admin action to audit.

### Per-(caller, device) ceilings on exec and SSH

`crates/api/src/rate_limit.rs`, wired into `agent_exec::authorize` and
`agent_ssh::decide`. `exec_limits`/`ssh_limits::RATE_LIMIT_PER_MINUTE` and the
`RateLimited` deny reasons existed but had **no production readers** — the
constants were dead and the variant was built only in tests. The HTTP
`tower_governor` is per-IP and never saw the device-originated
`rc:rpc.request` / `rc:ssh.request` WS legs, so those had no ceiling at all.

⚠️ Enforcement sits **after** the identity gates on purpose: a refusal is then
attributable and lands in `exec_audit`/`ssh_audit` like any other.
⚠️ It also protects the **target** — the device's pending-grant table holds 16 and
evicts the oldest, so an unthrottled caller could burst a legitimate caller's
un-redeemed grant out of existence.

**Remote-desktop session requests got the same ceiling in FR-101 P4a**
(`crates/modules/remote/src/controller.rs`, `SESSION_REQUESTS_PER_MINUTE` = 60
per (caller, device)). `rc:session.request` rides the controller's `/ws`, which the
per-IP governor never sees. Without a ceiling, a signed-in caller could put a
consent prompt in front of the person at a device as fast as the socket carries
frames.

- The check sits **after** the authz gate, so a caller without the right to ask is
  refused `permission_denied` every time and never spends a slot.
- A refusal is `rc:error` `rate_limited`, which the viewer does not retry.
- No legitimate client comes near 60: the viewer's reconnect ladder asks about a
  dozen times in its first minute.

**A session can be bounded in length and in idleness** (FR-101 P4b,
[remote-control.md](remote-control.md) §11.6). Both limits are off by default and
set per org. The hub keeps the maximum length from the moment a session goes live.
The idle limit is kept by the device, the only party that sees both the
controller's input and the screen, and a device's own `auto_terminate_idle_minutes`
can only shorten the org's. Both end the session as `idle_timeout` and name the
limit (`max_duration` or `idle`) in `rc:terminate` and in the `session_ended` audit
row. The hub honours `idle` from the agent only.

### The SSH request route checks membership before the device lookup

`agent_ssh::member_tenant`, mirroring `agent_exec`. Without it a non-member could
distinguish "agent exists" (200 + refusal) from "no such agent" (404) across
tenants, write attacker-timed rows into another org's `ssh_audit`, and read
whether that org had `remote_ssh_enabled`.

### The media socket admits only the call's participants

A `media:*` command on the user socket names a room by id, so it gets the same
object-level check a REST route does, on the path that carries the media. A connection
may use `media:*` for a room only while it is a participant of that room's call, which
is what REST `call/join` establishes (`crates/modules/conference/src/media_gate.rs`):

- **`media:join`** needs a member of the **room's** tenant (read from the room, never from
  the frame), the room's visibility, and an open call session for this connection, or one
  with no connection id (an older client). The socket path admits only someone the REST
  path admitted. The join is admitted before placement, so a refused one claims no room.
- **Every other command** needs this connection's seat in the room's media, as this user,
  which only an admitted join creates. It is checked on the pod that holds the seat, so a
  command forwarded to the owner pod is checked there.
- The handlers take the gate's proof, a `JoinPass` or a `Seat`, never a bare room, user or
  connection id. ⚠️ A new `media:*` handler takes one too: a handler keyed by the frame's
  `room_id` alone is the cross-tenant IDOR above, on a socket.
- A refusal is one answer for every reason, so it says neither whether a room exists nor
  whose it is.
- **A seat ends with the membership that admitted it.** Removed from the org or leaving
  it, or leaving the room, ends any seat the person holds in a call there at once, on the
  pod that holds it, through core's `MembershipLifecycle` hook run after the membership
  row is gone (`crates/modules/conference/src/revoke.rs`). A join on its way at that
  moment asks the gate again once its seat exists. ⚠️ A new way to lose a membership (a
  room kick, a deleted account) calls the hook too, after the row is gone, or the seats it
  admitted outlive it. A room deleted mid-call ends every membership of it, and its whole
  call with them: `chat`'s room delete calls the hook's `room_removed` once the room is
  gone, and the pod serving the call ends it for everyone in it. That pod also ends it on its own when it
  finds the room's document gone in two reconcile reads in a row, so a lost word cannot
  keep the call alive. The same holds for one seat: the pod serving a call checks its own
  seats every 10 s (`crates/modules/conference/src/seat_check.rs`, flow in `docs/real-time.md`).
  A seat whose admission (the org membership, and the room membership where the room's
  visibility wants one) reads as gone in two complete reads in a row is put to the room guard
  `media:join` runs; only its refusal ends it there, within 40 s, so a withdrawal that did not
  reach that pod cannot keep it. ⚠️ The guard's own answer decides each end, never a copy of
  its rule; doubt (a failed or late read, a document that does not decode, no answer) keeps it.
- **A room membership ends with the org membership.** Every room fan-out (messages,
  edits, reactions, pins, typing, mentions) reaches the people holding a row in
  `room_members`, so the same hook, run after the org membership row is gone, drops the
  person's rows in that org's rooms: `chat`'s `MembershipLifecycle`
  (`crates/modules/chat/src/membership.rs`), after `conference` has ended the call seats
  those rows held. Room memberships of people no longer in the org are ended by the
  operator step `POST /api/admin/room-members/prune`: platform operators only, a dry run
  by default, bounded per call, and idempotent.
- **Each socket's `media:*` frames are limited** by a token bucket
  (`crates/modules/conference/src/frame_limit.rs`, `[meetings] media_frame_burst` /
  `media_frame_rate`), checked before the gate: a frame over it is answered
  `media:error {code: "rate_limited"}` and not run, and the socket stays. The HTTP governor
  never sees socket frames, so this is the socket's own ceiling. ⚠️ Size it from a measured
  join burst (`conference_rate_tests`), never down by a guess: a consume refused in a join is
  a tile with no media.

`GET /api/cluster/status` lists every live meeting room on a pod, so it is a platform
admin's route (`require_platform_admin`, 404 otherwise), like `/api/admin/*`.

---

## 4 · The device plane

**A device's credentials renew themselves, and a removal ends every one it held**
(FR-103, [`device-credentials.md`](device-credentials.md)). An agent or tunnel-client
token lives a year. The device renews it 180 days early, and a device off across its
expiry renews within a 90-day grace that only the renew routes honour; every other
route enforces `exp`.
- Renewal does not rotate: the old token stays valid until its own `exp`, so a lost
  answer, or a copy that missed the change, cannot cut a device off.
- What ends a credential is **removal**, not the calendar. Each token carries its
  row's `token_gen`, removing the device increments it in the same atomic update
  that tombstones the row, and all five verification sites compare the two.
  Re-enrolling the same machine revives the row, but never its old tokens.
- **A removed device that enrolls again starts from a new device's settings**
  (#3627). The revive replaces the row with what a new enrollment writes and keeps
  only its identity and history (`_id`, `machine_id`, `created_at`,
  `enrolled_by`), `token_gen`, the desired-config revision counter and a quarantine
  (a restriction, which a re-enrollment never lifts), so nothing
  the removed device was allowed comes back: policies, approvals, the connect code,
  approved routes, a pending config, the owner. Before the row is live, `network`
  takes the device out of the org's tunnel policies and releases a lease its
  removal left. A live row's re-enrollment keeps everything, and it writes only
  while the row is live, so a removal landing mid-enrollment is never undone
  ([`device-credentials.md`](device-credentials.md#a-revived-device-starts-from-a-new-devices-settings-3627)).
- ⚠️ The deleted/quarantined check stays FIRST at each site, so a removed device is
  still told it was removed (and stops), rather than seeing a bare 401 it would
  retry forever.
- A device **connected** at its removal is told on the socket it holds, at once
  (#2267). Told or not, the server ends that socket within 5 s of the removal's
  kick, on the pod that holds it, and the socket's teardown ends the device's
  tunnel sessions and tells their other sides (#4670,
  [`device-credentials.md`](device-credentials.md#a-connected-device-is-told-at-once-and-its-socket-ends-within-5-s-2267-4670)).

### A program the daemon starts keeps its standard streams only

A command, a terminal session's shell, `sftp-server`, an app launch, the virtual
desktop, the recorder and an installer keep 0-2 and nothing else of the daemon's:
the daemon's own descriptors (a session's pty ends, the overlay TUN) are close-on-exec,
those children mark everything above stderr close-on-exec before they exec, and on
Windows a terminal session's own pipe handles are not inheritable
([`roomler-ssh.md`](roomler-ssh.md#interactive-sessions-p4a-unix-p4b-windows)).

### A Windows machine config is the machine's only as found (#3609, #3666)

The service runs the machine enrollment as SYSTEM, so it takes it only from
`%PROGRAMDATA%\roomler\roomler` files that SYSTEM and Administrators alone may
change, and it repairs drift before it checks. A repair seals whatever an entry
holds, so it first reads the tree as found
([`installation.md`](installation.md), the as-found rule): the parent gave no
account other than an administrator a right to replace the machine folder, and
the folder and the config none to add to or change them. A config that fails is
never sealed, run, folded into a new enrollment, or re-enrolled from (its server
would receive the token); an elevated Setup or `roomlerd enroll --machine-global`
writes a fresh one that keeps no `.prev` and no unknown key of the old. A wrong
answer only ever stops a device: a deny is never credited, and a domain account
that is an administrator only through a domain group reads as no administrator,
because an answer that needed a domain controller would flap SYSTEM mode. What
the daemon writes there itself, its device keys and browser keys in `peer-auth\`,
comes out as the repair leaves it (#3956, the sites table below), so a repair
changes something only where an entry drifted, and its log line says so.

At the machine-global location, an elevated save (Setup, `roomlerd enroll
--machine-global`, `roomlerd adopt-enrollment`) folds an enrollment only into
the config file it judged, read through the same open file. It opens the file
once, never through a link: the as-found rule and the check read the file's
owner and DACL through that handle, and the bytes it folds come through it too
(`crates/agent-core/src/config.rs:4051`; `open_config` and `may_fold`,
`crates/agent-core/src/machine_tree.rs:2151`, `:2202`). A file it could not
judge as the machine's, a link, a folder, or a path in a folder below the
machine folder is never folded into, whatever `ROOMLERD_MACHINE_TREE_CHECK`
reads. A file that does not open for any other reason is still judged, by the
same rule, and a refusal reads as a config that is not the machine's
(`may_recover`, `crates/agent-core/src/machine_tree.rs:2227`).

Each elevated save of the machine config, the service's own included, keeps
aside each file in the machine folder that a reader loads and that was not the
machine's as found, by the same rule: the `.prev`, each key file in
`peer-auth\`, and a config it refuses or keeps nothing of. Each goes to a name
no reader loads, and none is deleted (`keep_aside_what_was_not_the_machines`,
`crates/agent-core/src/machine_tree.rs:4719`). While such a save reads the
machine folder, no other account can change what it holds: the folder, its
parent and `peer-auth\` are closed to every account but SYSTEM and
Administrators, each through its own handle and on that entry alone, and each
is then set by the save's own writes as they always set it, or written back as
it was found (`close_and_keep_aside`,
`crates/agent-core/src/machine_tree.rs:4990`). One it cannot move stops the save
with every owner and entry as found, and so does the parent or `peer-auth\` when
it must close and this process may not change its DACL, or any of the three when
the write that closes it fails; Setup, its seal of `%ProgramData%\roomler`
included, and `roomlerd enroll --machine-global` stop there before they spend
the enrollment token. Where this process may not change the machine folder's
owner and DACL, nothing is closed and nothing is kept aside.

At the same location, `roomlerd re-enroll` and `roomlerd org` load only the
config file they judged as the machine's, read through the same open file
(`crates/agent-core/src/config.rs:5499`; `may_load`,
`crates/agent-core/src/machine_tree.rs:2280`). The as-found rule reads the
file's owner and DACL through that handle, with no repair, and the bytes they
load come through it too. A config that was not the machine's as found is
refused, or with `ROOMLERD_MACHINE_TREE_CHECK=0` logged and loaded. A link, a
folder, a file this process may not read, or one that does not open for any
other reason is refused, whatever that switch reads. With no config there,
`roomlerd re-enroll` refuses, and the `roomlerd org` verbs load only the copy a
start would restore it from (#4176).

On the same host, the desktop companion of a machine-wide service uses the
machine config (`active_config_in`, `agents/roomler-desktop/src/commands.rs:461`;
`read_machine_config`, `crates/agent-core/src/config.rs:5431`) only when it
judged that file the machine's as found, by the same rule, read through the same
open file, with the check always on, whatever `ROOMLERD_MACHINE_TREE_CHECK` reads
(that switch is the service's). Choosing and reading the machine config repairs
nothing, reads no copy and writes nothing there. Otherwise the companion uses the
person's own per-user config: with no config there, with one this process may
not read, and, with one WARN, with one that was not the machine's as found, which
is what the service runs on such a host (#3387). One that does not open for any
other reason leaves no config in use, and each action says to try again. Every
action of the companion acts on the config in use, or on the device service's own
answer ([`desktop-companion.md`](desktop-companion.md) §3.3, #4787).

The SYSTEM service's FR-94 anchor is no file: it is read only from `HKLM\SOFTWARE\Roomler\ExecService`, a key that SYSTEM or Administrators own and no other account may change, read or create, below a parent no other account may change, neither of them a registry link (#3737, [`fleet-rpc.md`](fleet-rpc.md#where-the-anchor-lives-3737)). A writer makes a key that fails that check again rather than sealing it where it stands, so a handle opened while it was loose reaches nothing.

### SYSTEM acts below the machine's folders by handle (FR-145)

A process running as SYSTEM, or elevated, acts on a path below a known base only through
handles. The base is opened as itself, and its final path must be the base's own name.
Every folder below it is opened relative to the handle above it (`NtCreateFile` with
`RootDirectory` and `FILE_OPEN_REPARSE_POINT`), never through a link, and its final path
must be its parent's plus its own name. A folder it makes is sealed when it is made, its
security descriptor in the create call itself, so it never inherits anything first. A
file it writes is made fresh and published by a rename relative to the held folder. A
removal deletes, by handle, what the same walk opened.

Why: a check made by path and an act made by path are two lookups of the same name, and
the name can change in between; a walk by handle looks each name up once, and every act
goes through the handle that was checked. One helper carries the rule,
`machine_tree::HeldPath` (`crates/agent-core/src/machine_tree/held.rs:423`), so a new
SYSTEM writer gets it by calling the helper rather than by re-deriving it
([FR-145](fr/FR-145-machine-tree-by-handle.md)). `OBJ_DONT_REPARSE` goes on every
relative open as a second lock where the build honours it, and nothing relies on it
alone.

The writer's walk (`walk_sealed`, `HeldPath::machine`); the clean-up's `walk` makes
nothing, refuses a link at any name, and ends in `remove_tree`:

```mermaid
flowchart TD
    B["HeldPath::base: the base opened as itself"] --> F{"its final path is its own name?"}
    F -- no --> R1["refused: Elsewhere, naming the final path"]
    F -- yes --> C["the next name, opened below the handle above it,<br/>FILE_OPEN_REPARSE_POINT"]
    C --> M{"the last name?"}
    M -- no --> L{"a link, or a final path that is not<br/>its parent's plus its name?"}
    L -- yes --> R2["refused: Link or Elsewhere, one WARN;<br/>the site does without"]
    L -- no --> C
    M -- yes --> P["the leaf policy: made sealed, sealed in place,<br/>or moved aside and made sealed"]
    P --> A["act by handle: write_file, read_file, rename_file,<br/>remove_file, remove_tree"]
```

| `Seal` | Owner and DACL | Used for |
|---|---|---|
| `Private` | owner Administrators; protected; SYSTEM and Administrators full control, handed down to what is made below | what only SYSTEM and Administrators read: the machine config's key files, the restart record, the companion's launch marker, the unattended `recordings` folder (P3) |
| `Readable` | `Private`, plus Users read, list and traverse (`0x1200a9`) | `crashes`, which a worker running as the signed-in person drains; `service-logs` (P2); the SystemContext attempt record, the machine attention file and the peer-presence lock (P3) |

What SYSTEM makes is owned by Administrators from its creation. A thread that acts as
another account (it holds an impersonation token) never makes anything there: where that
account could not name Administrators as the owner, the make is refused rather than
left to that account, and the site logs its one line.

What SYSTEM finds where it writes (the leaf policy):

| Found at the leaf | What happens | What a person or an operator sees |
|---|---|---|
| nothing | made sealed | nothing |
| a folder SYSTEM or Administrators own (every folder the service made before FR-145) | sealed in place, by handle, on the folder alone (`SetKernelObjectSecurity`): nothing is handed down to what it holds, so a hard link left in it never carries the seal to a file outside. A name in it that the site writes or reads is sealed through its own handle when it is a plain file of one link owned by SYSTEM or Administrators, and deleted by handle when it is not; other names are never opened and keep what they had | nothing; the files in it stay |
| a folder another account owns | moved aside whole, by handle, as `<name>.moved-<unix>`, its owner and contents unchanged, and a sealed one made. One WARN | a `<name>.moved-<unix>` entry |
| a link, or anything else that is not a folder | the entry itself moved aside by its own handle, never followed, and a sealed folder made. One WARN | a `<name>.moved-<unix>` entry; what a link led to is untouched |
| above the leaf: a link, or a folder whose final path is elsewhere | refused, one WARN, and the site does without | the WARN line, which names the path |

The machine folder and its parent are only opened (made sealed when they are not there),
never moved or re-sealed: they hold the machine config, and their repair is FR-94's
(above). A worker running as the signed-in person reads `crashes` below a machine folder
it may not list: a name its read walk passes through is then held with
`FILE_READ_ATTRIBUTES` alone, which NTFS grants through the parent's list right, and is
still checked for a link and for its final path. Nothing is listed, read or done in such
a folder, and no write walk does this.

The sites on it since P1:

| Site | By handle | Code |
|---|---|---|
| A crash record SYSTEM writes: the supervisor's `crashes`, a SYSTEM worker's `service-logs\crashes` | `HeldPath::machine(.., Seal::Readable)`, then `write_file`. A link on the way leaves the crash unrecorded, never written anywhere else | `crates/agent-core/src/crash_recorder.rs:401` |
| Reading the records, setting a malformed one aside, the uploader's delete | `below`, `entries`, `read_file`; `rename_file` into `malformed`; `remove_file` through the folder the record was read from | `crates/agent-core/src/crash_recorder.rs:657`, `crates/agent-core/src/crash_recorder.rs:544` |
| The uploader's verdicts ledger in a SYSTEM worker's `service-logs` (`crash-verdicts.txt`) | `HeldPath::machine(.., Seal::Readable)`, then `append_file`; read with `read_file`. A link, or a file with more than one name, at its name is deleted as itself and the file made again | `crates/agent-core/src/crash_recorder.rs:755` |
| #3799 — the service's sweep of `crashes`: a record a person's worker sent and may not delete | `crashes` reached `below` `ProgramData` and listed with `entries`; each profile's ledger read with `read_file_tail`, its last 1 MiB, after `base` and `walk` from the profile the system records for the SID (`ProfileList`), never through a link and never a file of two names. A record goes, by `remove_file`, only when a ledger line equals the signature SYSTEM made from its own listing of a plain `<digits>-<digits>.json` file: no line names what is removed, and nothing is sent | `crates/agent-core/src/crash_recorder.rs:939`, `crates/agent-core/src/machine_tree/held.rs:816`, `agents/roomlerd/src/win_service/supervisor/crash_sweep.rs:220` |
| The install clean-up's per-Machine arm | `roomler\<segment>` walked below `ProgramData`, then `remove_tree("service-logs")` | `agents/roomlerd/src/install_cleanup.rs:1160` |
| The install clean-up's per-user arm | the profile the system records for the session account's SID (`ProfileList`), never `C:\Users\<name>`, which can be another account's folder or none; then `AppData\<area>\roomler` walked and `remove_tree(<segment>)` | `agents/roomlerd/src/install_cleanup.rs:1042`, `agents/roomlerd/src/system_context/user_profile.rs:62` |
| The sweep of the vacated install folder | the folder above it walked from its base, then `remove_file` per product file and `remove_empty_dir` | `agents/roomlerd/src/install_cleanup.rs:349` |
| #3737's readers (`PrivateFolder::open`, the earlier anchor files' deletes) | `HeldPath::below(ProgramData, dir)` | `crates/agent-core/src/machine_tree.rs:2667` |
| The machine config's key files the daemon writes: a device key (`peer-auth\<tenant>.json`) and the browser keys (`<tenant>.controllers.json`), #3956 | `HeldPath::base(<machine folder>)`, then `open_or_make_dir("peer-auth", Seal::Private)`: opened as it is, or made sealed, with no leaf policy, since the keys folder is FR-94's to repair; then `write_file(.., Seal::Private)`, so each file comes out as that repair leaves it. A link at `peer-auth` leaves the key unwritten, and the hello offers none | `agents/roomlerd/src/peer_auth.rs:1193`, `crates/agent-core/src/machine_tree/held.rs:609` |

P2 put the service logs on it (next table), and P3 every other writer of the machine
folder and its parent (the table after it), with a test that fails on a new write there by
path. `ROOMLERD_MACHINE_TREE_HELD=0` in the service's environment sends each of them back
to its write by path, with one WARN that names the variable that turned the switch off
(`crates/agent-core/src/machine_tree.rs:523`, `:710`). The clean-up's removals have no switch: a
removal that follows a link has no safe old way to return to.

The service logs since P2: a process with a `ServiceLogRole` (the service host, the
SYSTEM worker, `netd`, the per-Machine package's steps) holds its `service-logs` for its
whole life, `HeldPath::machine(.., Seal::Readable)`, and acts there only below that
handle; an act refused there walks again once, since the folder may have been deleted or
swapped. A process with no role, and every platform but Windows, writes as before. With
the switch on, a `service-logs` writer acts under the machine's `ProgramData` only
through a hold: where no hold of the process covers the file, in the machine folder or
not, the marker and the caches below write, rename and remove nothing there, name the
first such file in one WARN, once a process, and their callers go on as after a failed
write (`held_logs::not_by_path`,
`crates/agent-core/src/logging/held_logs.rs:320`).

| Writer | By handle | Code |
|---|---|---|
| The day's log | `append_file("<basename>.<YYYY-MM-DD>")`, tracing-appender's daily name, a new one each UTC day, rolled forward only. A day whose file cannot be opened keeps the day before's, as tracing-appender's roll does | `crates/agent-core/src/logging/held_logs.rs:339`, `crates/agent-core/src/logging/held_logs.rs:404` |
| The prune, the panic file, stderr's file (#3292, #3438) | `entries` and `remove_file`, by the same name and age rule; `write_file`; `append_file` twice, the cap read from the file itself, never from the folder's listing, which NTFS updates lazily for a file open for writing | `crates/agent-core/src/logging.rs:1166`, `crates/agent-core/src/logging.rs:1218`, `crates/agent-core/src/logging.rs:863` |
| The daemon's encoder caps cache, install record, wedged MSI log and update-attempt marker | `write_file`; the cache read with `read_file`; the wedged log's slot before with `rename_file` | `agents/roomlerd/src/encode/caps_cache.rs:319`, `:339`, `agents/roomlerd/src/post_install.rs:272`, `agents/roomlerd/src/post_install.rs:1000`, `agents/roomlerd/src/updater.rs:261` |
| `gpu-cross.json` and the rate-class cache beside the caps cache (P3b-2: the rate-class cache), the push record | the caps cache's own write, `write_file` | `agents/roomlerd/src/encode/caps_cache.rs:349`, `agents/roomlerd/src/encode/gpu_cross.rs:805`, `agents/roomlerd/src/encode/fps_class_cache.rs:107`, `agents/roomlerd/src/updater.rs:4816` |
| The GPU clock pin's marker (P3b-2) | `write_file`, and `remove_file` when the pin ends | `agents/roomlerd/src/gpu_clock.rs:433`, `:452`, `crates/agent-core/src/logging/held_logs.rs:125` |

Every handle a writer keeps open there appends and reads attributes, nothing more: the
one `append_file` gives holds `DELETE`, for what it finds at the name and deletes, so it
is opened again by its own handle without it (`ReOpenFile`,
`crates/agent-core/src/logging/held_logs.rs:212`). While a handle with `DELETE` is open,
a reader that does not share deletion (PowerShell's `Get-Content`, `type`) cannot open
the file, and a day's log is open all day. A hold that is refused (a link above
`service-logs`) takes #3073's per-profile fallback, the reason the first line logged; what
the hold itself logs, the leaf policy's one WARN, is logged once the log is open, since
the hold comes before it (`crates/agent-core/src/logging/held_logs.rs:242`). The stall
capture prunes its older reports only where it writes one, on macOS and Linux: on Windows
it removes nothing from the folder it is given (P3b-2,
`agents/roomlerd/src/thread_dump.rs:67`).

The machine folder and its parent since P3: each writer of either holds its folder with
`HeldPath::machine_owned` (`crates/agent-core/src/machine_tree/held.rs:477`), a walk from
the machine's `%ProgramData%` that reads the owner of the parent and of the machine folder
through their handles, and refuses one that is not an administrator's (`Why::Foreign`)
before anything is made, sealed, moved or written. The repair, the adoption and a save's
close keep their own judgement of such a folder, and open what they change by a walk of
their own (the table). A folder on the way that is not there is made with the writer's
seal. The peer-presence lock's folder, beside them below `%ProgramData%`,
takes the leaf policy.

| Writer | By handle | Code |
|---|---|---|
| The machine config's saves: the config, its `.prev`, the copy of a config that does not load | the machine folder held once per save, before its close and the repair; the temp file, the `.prev` and the config written below that handle. A refusal stops the save with the config as it was | `crates/agent-core/src/config.rs:5269` |
| A save's close, keeping aside what was not the machine's | each entry opened as itself below its own folder, reached by a walk, and renamed through its handle relative to the machine folder's, never over an entry already there. The keep-aside's own walk alone holds a machine folder or parent another account owns, so what such a folder holds that was not the machine's is kept aside too, and the check refuses the tree. A copy kept as found is a plain file of one link (P3b-2) | `crates/agent-core/src/machine_tree.rs:5526`, `:5474`, `crates/agent-core/src/machine_tree/held.rs:497`, `:898` |
| The opens of the repair, the adoption, Setup's seal of the parent and a save's close | each entry they change opened below a walk from `%ProgramData%`: a link on the way is refused | `crates/agent-core/src/machine_tree.rs:579` |
| Setup's probe, take, seal and look | the probe makes the save's temp file below the folder a save holds; the take takes the parent, then makes the machine folder below it, never in one another account owns; the seal makes the parent below `%ProgramData%` opened as itself; before the token, Setup takes an existing machine folder another account owns, then looks at `%ProgramData%`, the parent and the machine folder, whatever its takes and its seal answered, and makes nothing. Setup spends the enrollment token only on a machine tree its save will accept (FR-145 D12): a link, an entry that is not a folder, or one that ends elsewhere at any of the three, a parent or machine folder another account still owns, or that Setup may not open, once its take had its turn, and a parent or machine folder whose take wrote only its owner where a start's check would refuse it as it stands, or the look could not open it, each stop it before the token. A take from an owner that is not an administrator leaves that account no entry of the folder's own; a take opens a folder whose DACL keeps Administrators out with the right to restore files and directories in effect on its own thread, for that one open, never through a link. Any change made to the tree after the look still costs the token; the save's own hold, its repair or the service's check then refuses or seals it, and nothing is written through it | `crates/agent-core/src/config.rs:4269`, `:5687`, `:5713`, `:5768`, `:5828`, `:5874`; `crates/agent-core/src/machine_tree.rs:493`, `:613`, `:1650`; `crates/agent-core/src/machine_tree/held.rs:1436`, `:1548` |
| The SystemContext attempt record, the machine attention file, the companion's launch marker | `write_file` (the marker `write_file_new`: the first one wins) and `remove_file` | `agents/roomlerd/src/win_service/system_context_attempt.rs:185`, `crates/agent-core/src/notify.rs:177`, `agents/roomlerd/src/companion/launch_once.rs:181` |
| The peer-presence lock, in its folder directly below `%ProgramData%` | `sealed_dir` with the leaf policy, then `write_file` and `remove_file`; its reader reads through the same walk | `agents/roomlerd/src/system_context/peer_presence.rs:215` |
| The service's restart record | `write_file(.., Seal::Private)` below the held machine folder | `agents/roomlerd/src/supervision.rs:612` |
| The unattended `recordings` folder | made, or sealed in place, by the leaf policy. The recorder's own writes inside it are a design pass of their own (FR-145 D11) | `agents/roomlerd/src/recording/folder.rs:102` |
| The key folder's seal, where the config's folder is the machine folder (P3b-2) | made sealed at the end of the walk; a refusal leaves the key unwritten, never written by path. A person's own config folder is made by path. With the switch at 0, so is the machine's, only when it is not there, with one WARN, once the seal holds the folder it made, that says so and names the variable; `peer-auth` and its files are still sealed and written by handle | `agents/roomlerd/src/peer_auth.rs:1435`, `:1564` |

A test keeps it so (FR-145 D8). `machine_folder_gate`
(`crates/agent-core/src/machine_folder_gate.rs`) reads every file a Windows product build
of the daemon, Setup and the per-Machine package's custom actions compiles, finds each
function that names the machine folder, `%ProgramData%` or a service's `service-logs`,
and fails on a write by path in one of them outside `machine_tree::held`, naming its
`file:line`. A write that stays by path is a row of `BY_PATH` that names its file, its
function, its writes and one of four reasons: the kill switch's branch; a write that is
not the machine's; and two design passes of their own, file transfer (D5) and the
recorder's own writes inside `recordings` (D11). A row never names a folder or a module,
and a stale row fails too. A glob import of a module whose writes the gate knows by their
names (`use std::fs::*`, `use tempfile::*`) hides those names, so in a product build it
fails the gate on its own, in any form, naming its line: import the names. The gate does
not see a glob import that a macro builds from its input, or a process the roots do not
link, such as the tray, which runs as the signed-in person.

### A viewer's file transfer acts as the person at the screen (#3048, #3669, #3688)

On a Windows background-service install the worker is LocalSystem. What a
viewer's file transfer touches on the person's side runs through `FsAs`
(`agents/roomlerd/src/files.rs`): a received file is placed, and a download, a
folder download and the drawer's listing, its drive list included (#3682), are
read, as the person signed in to the session the worker serves, their token
impersonated on a blocking thread for one step at a time. With nobody signed in,
each is refused with a reason the viewer shows ([`desktop-companion.md`](desktop-companion.md) §9.2, §9.3). A
worker that cannot read its own token is taken for LocalSystem here: the answer
is then the person or nobody, never the worker itself. The person is looked up
off the async worker, 1.5 s at most; a lookup that gives no answer in that time
refuses the read or the write, saying it could not tell who is signed in, and
never falls back to the worker itself (#3682). Only the service's own
staging is written as the service. A new file verb takes the
same path: `FsAs::for_write()` for a write and `FsAs::for_read()` for a read
from an async task (`FsAs::now()` only on a blocking thread), and every call on
the person's side inside `FsAs::run`. The person's token is the boundary;
`validate_outgoing_path`'s denylists and `is_agent_secret` stay, as a second
line.

On a Linux system install the daemon is root, and the same `FsAs` takes the
person at seat0 in both directions: a received file is written as them (FR-97
P3d), and a download, a folder download and the drawer's listing are read as
them (#3688). Each read step runs on a blocking thread with their fsuid, fsgid
and groups and an empty effective capability set
(`fs_identity::FsIdentity::begin_reading`), and every handle it opens, a
file's or a folder's, is held to what was asked and kept off the kernel's own
file systems before it leaves the step; a folder is then listed through its
handle, never through its path again. A folder download ends with an error
once the person has left seat0. With nobody at seat0, a read is refused with a
reason the viewer shows, and a received file is the daemon's, 0600 and root's
only, in root's own Downloads, but never in a folder a controller chose. A host
with no logind at all has no seat0, so nobody is there. Any other lookup of
seat0 that fails or runs out of time refuses the read too, saying it could not
tell who is there.
root itself at seat0, a user install and `ROOMLERD_FILES_AS_SEAT_USER=0`
are the daemon, both ways. Only root sets that switch, in the service's own
environment (a systemd drop-in); remote config cannot reach it
([`desktop-companion.md`](desktop-companion.md) §9.4).

### An upload's id is one plain name (#3688)

The viewer chooses an upload's `id`, and the daemon names the upload's staging
folder after it. So the id is one plain name: letters, digits, `.`, `_` and
`-`, not starting with `.`, at most 128 bytes (`transfer_id`,
`agents/roomlerd/src/files.rs:1711`). Every entry that takes an id from the
files channel checks it first, on every OS and before anything on disk is
touched: `files:begin`, `files:resume`, `files:cancel` and `files:end`. Any
other id is refused with a `files:error` the viewer shows. `partial_dir_for`,
which builds the staging path, refuses one too, so a new verb that forgets the
check still builds no path from it. The viewer's own ids
(`up-<base36>-<base36>`) are such names. A download's id (`files:get`,
`files:get-folder`) names no path and is only echoed back. Pinned by
`files::transfer_id_tests`, one test per entry.

### What a viewer sends is escaped in the device's log (#3688, #3733)

A viewer chooses every string it sends on a session's data channels, the
channel's own name included, and the daemon's log writes one event a line. So
on every channel the session's peer routes (`on_data_channel`,
`agents/roomlerd/src/peer.rs:1242`: input, control, cursor, clipboard, files,
record, privacy, video-bytes, and a channel of any other name), a string the
viewer sent, and a reason or an error built from one, is logged with Debug
escaping (`?`), so a line break or another control character in it stays inside
its own log line. A parse error counts: serde quotes a `t` it does not know as
it came, so every channel logs one as `e = ?e.to_string()`. A `&str` field
logged bare prints through `str`'s Debug, which escapes too. A string is logged
as it is only after a check of its own shape:

| Logged as it is | The check it passed |
|---|---|
| an upload's id (`files:end`, `files:cancel`, `files:resume`, a chunk) | `transfer_id` (above) |
| `rc:layout.set`'s layout token | at most 16 hex digits (`agents/roomlerd/src/peer.rs:11853`) |
| `rc:decode-error`'s codec and message | control characters dropped, cut short (`viewer_decode_error`, `agents/roomlerd/src/peer.rs:11153`) |

The daemon's own ids (`anative-N`, `ahtml-N`, `aimg-N`, `ev-N`) and an error the
host returns (its clipboard's, a socket's) hold nothing a viewer sent, and are
logged as they are. Text the server relays from a person follows the same rule:
a fleet RPC command's `caller`, the server's name for who asked (their display
name, or `name (via device)`), and what an SSH grant brings (below). Pinned by
`peer::files_log_tests` (the files channel) and `peer::wire_text_log_tests` (the
clipboard channel, and a channel named with a line break).

### What an SSH client sends, and what a grant names, are escaped too (#3815)

The device's SSH server writes its log by the same rule. A client chooses its
login name, the terminal it asks for, a subsystem's name and every place it
asks to forward to. A grant brings two strings a person typed: `caller`, the
server's name for who asked, and the account a `named` policy runs as, which an
admin typed into the device's SSH policy. So each of these is logged with Debug
escaping, on every line that holds it:

| Field | What it holds | Its lines |
|---|---|---|
| `user` | the name the client logs in as | `ssh: authenticated (server grant)`, `ssh: authenticated (ssh_authorized_keys)`, `ssh: rejected — no live grant …` |
| `term` | the terminal the client asks for | `ssh: pty requested`, `ssh: interactive session started` |
| `request` | a subsystem's name the client asks for, or the `sftp` or `shell` the device refuses | `ssh: refused an unsupported request` (`agents/roomlerd/src/ssh.rs:2639`) |
| `host`, `why` | where the client asks to forward to, and the refusal, which names it (`forward_allowed`, `agents/roomlerd/src/ssh.rs:2502`) | the four `ssh: forward …` lines |
| `caller` | the grant's caller as the server words it; in a session `ssh:«caller»@«address»`, or `ssh:«user»@«address» (key-list)` with the client's own login name (`agents/roomlerd/src/ssh.rs:930`, `:953`) | the six `rc:ssh.grant` lines in `agents/roomlerd/src/signaling.rs`, the SYSTEM service's claim (`agents/roomlerd/src/ssh_service.rs:677`), every line of a session, the question to the person at the device, and the exec engine's lines for the command (`fleet-rpc: running command`, `exec: streaming command`, `exec: refusing to run …`, in `agents/roomlerd/src/exec.rs`) |
| `run_as` | `daemon`, `console_user` or `named:«account»` (`RunAs::label`, `agents/roomlerd/src/exec.rs:794`) | `ssh: sftp session started`, `ssh: interactive session started`, `ssh: exec finished`, `exec: refusing to run …` |
| `e` | the terminal's start error, which on Windows quotes `named:«account»` | `ssh: could not start the terminal session` |
| `msg` | what `sftp-server` writes to its stderr, which can quote a path the client sent: its first 4 KiB, with `cut_bytes` counting the rest (`SftpStderr`, `agents/roomlerd/src/ssh.rs:2587`, #3890) | `ssh: sftp-server stderr`, one line a session, written when the child closes its stderr, from both spawns (a Windows `console_user` session's too) |

Logged as they are: the server's ids (`grant_id`) and the daemon's own (a
question's id), which the SYSTEM service checks with `valid_object_id` before it
logs one; the server's word for the account mode (`account_mode`: `daemon`,
`console_user` or `named`); a key's fingerprint; the resolver's error for a
forward, which names no host; and a refusal the worker sends back to the SYSTEM
service, which `clean_reason` has stripped of control characters. The exec
engine's lines serve fleet RPC too, so a fleet RPC command's `caller` is escaped
there as well. Pinned by `ssh::tests::wire_text_log_tests`: a client's login
name, terminal, subsystem and forward hosts; a grant's caller, through the
question to the person at the device and on the SYSTEM service's port; a
named account; and a stand-in `sftp-server`'s stderr, exactly one line for it
(#3890). Each holds a line break and a control character; one more stand-in
writes 6000 bytes and its line keeps 4 KiB.

### A received file's folders are its writer's own (#3688)

On Linux, where the daemon writes a received file as itself (a system install
with nobody at seat0, root at it, or the switch off; a per-user daemon), no
folder on its way is one another account can write
([`desktop-companion.md`](desktop-companion.md) §9.5):

- **Its default folder** is its XDG Downloads when that exists and passes, else
  `~/Downloads`, made 0700 when a file arrives, else a refusal the viewer shows
  (`default_download_dir`, `agents/roomlerd/src/files.rs:5234`). The folder each
  is opened to must be the writer's own: for root, one no other account may
  write; for a per-user daemon, one not every account may, unless its file
  system keeps no owners or modes, where it need only be one the daemon can
  write into. Never the temp dir. Root's home is the one its account names,
  never `HOME`, and must pass root's rule itself
  (`own_home_and_downloads`, `files.rs:5547`); FR-84's rule judges a
  configured or a chosen folder against that home too.
- **Its staging** (`.roomler-partial`, `<id>`, `meta.json`, `data`) is made with
  explicit modes whatever the umask, and is used, resumed or registered by the
  startup sweep only when each piece is its stager's own and nobody else may
  write it, every step below the folder opened without following a link
  (`agents/roomlerd/src/files/staging.rs`).
- **A folder whose file system keeps no Unix modes** (a FAT disk, a share
  mounted with fixed modes) cannot hold staging of the writer's own: its upload
  stages in the writer's own private folder, `~/.local/state/roomler/staging` or
  root's `/var/lib/roomler/staging`, and is copied across at its end
  (`stage_held`, `files.rs:5328`). There root still never places into a
  folder another account can write, and its private folder sits only in a
  `/var/lib/roomler` that is root's and no other account may write.
- **A root writer's resume and end** place only in a folder the rule gives it
  now (`root_may_place_in`, `files.rs:5448`): the one the partial sits beside,
  or, for one staged in root's private folder, the one its notes record. Never
  where its notes alone say.
- **A transfer holds** its folders from its begin, or its resume, to its end, and
  renames, or copies, from those handles.

A new step on a received file's staging goes through `files/staging.rs`, on
the stager's own thread (`FsAs::run`), so the thread's fsuid is the owner every
check asks for. Pinned by `files::seat_user_tests::own_staging`, which CI runs
again as root.

### An enrollment token is spent once, through one owner (#3328)

**A single-use enrollment token enrolls once**, at every door: the daemon's
`POST /api/agent/enroll`, `POST /api/tunnel-client/enroll`, and the anchor. Single use
used to be a convention each door had to remember, and a door that forgot it minted a
year-long credential per replay. It is a type now (`crates/services/src/auth/single_use.rs`):

| Step | What holds it |
|---|---|
| Verifying a single-use audience (`Enrollment`, `TunnelEnrollment`) yields an **unspent** token | it reads claims and mints nothing |
| `UsedTokenDao::spend(token, purpose)` records the one use and yields a **spent** token | the `used_tokens` insert, `_id` = the `jti`: the unique key arbitrates, with no read-then-write race |
| `issue_agent_token`, `issue_tunnel_client_token` and `issue_agent_service_token` take the spent token by value | nothing outside the services crate can make one, so a door that skips the spend does not compile, and one spend mints one credential |
| An FR-51 ephemeral key's use is claimed on its own row (`EnrollmentKeyDao::claim_use`) | the agent mint takes that claimed use instead; the key is reusable by design |
| Renewal keeps its own entry (`renew_agent_token`, `renew_tunnel_client_token`, `renew_agent_service_token`) | a renewal authenticates with a credential the device already holds |

The rules each door keeps:

- **Every refusal that must leave the token usable runs before the spend**: an archived
  org, a tunnel token whose subject is no longer a member of its org
  ([below](#a-tunnel-client-ends-with-its-owners-membership)), a daemon or anchor token
  whose issuer may no longer enroll devices in its org
  ([below](#an-enrollment-credential-ends-with-its-issuers-right-to-enroll-devices)), the
  plan's cap, a tunnel re-enrollment the token's subject may not make, a read that
  failed. **The spend runs before anything is written.**
- **Two answers, never one.** A token spent before is 401 `This enrollment token has
  already been used`. A ledger that cannot answer is a retryable 503 and the token stays
  valid. "Already used" sends a person looking for whoever used the token, so a ledger
  blip must not borrow those words (`From<SpendRefusal> for ApiError`,
  `crates/core/src/error.rs`).
- **The spend fails closed.** An enrollment cannot succeed without MongoDB, so failing
  open never rescued one; it only let a replay through in the one window where the insert
  failed and the row write did not.
- FR-104's anchor second use stays an explicit, named spend
  (`UsedTokenDao::spend_anchor_second_use`, key `<jti>:anchor`).

**Re-enrolling a known machine id revives a tunnel client only for its owner, while
the client is live, or for a holder of `MANAGE_AGENTS`.** A **removed** tunnel client
comes back only through a holder of `MANAGE_AGENTS`, its owner included. The enroll
request carries no user session, so "who" is the person the enrollment token was minted
for (its `sub`), with their permissions read at enrollment time.
- Anyone else gets **409**, before the spend, and **nothing is written**: no row, no
  ledger entry, no overlay lease or address. The refused token still enrolls a machine of
  its own. The 409 comes first on purpose: a refusal the person can only fix elsewhere
  must not burn the token, and the spend would otherwise write to the ledger.
- The write holds the decision again (`ReviveScope`,
  `crates/services/src/dao/tunnel_client.rs`): an owner's re-enrollment refreshes the row
  only while it is still live and theirs, so a removal that lands between the check and
  the write is not undone. That race is the one case where a refused token is spent.
- An allowed re-enrollment changes no `token_gen` (a removed client's revival mints at
  the generation its removal set, so its old tokens stay dead), and it leaves the
  overlay alone; the client takes a lease when it joins. It keeps a live client's owner.
  **A removed client a device manager brings back becomes theirs** (`owner_user_id` =
  the reviver, the person its new token acts for, as a removed device enrolled again
  takes its enroller, #3627), so a client whose owner left the org does not come back
  owned by someone who is not a member. One pipeline update reads the tombstone and
  writes the owner (`TunnelClientDao::rehydrate`), so a removal or revival racing the
  route's read cannot get it wrong.
- **FR-159: the scope holds by either id.** A client that sends its own `instance_id`
  revives the row that id holds through the same `revive_scope` and the same
  `ReviveScope`, and someone else's row found that way is 409 with a sentence of its own.
  A claim of an unclaimed row by its legacy `machine_id` is the same revival, written in
  the same pipeline update (`TunnelClientDao::claim`). An `instance_id` never revives
  another person's row. The one refusal FR-159 lifts (D4): an install that meets someone
  else's **live** row by the legacy hash alone gets a row of its own, as a new name always
  could; a removed one stays 409. A claim lost to another install while the org is at its
  plan's cap is the second race in which a refused token is spent (403)
  ([tunnels.md](tunnels.md#how-a-tunnel-client-enrolls-3328-fr-159)).

### A tunnel client ends with its owner's membership

A tunnel client acts for the person whose enrollment token enrolled it
(`owner_user_id`; for a paired client, whoever approved the pairing): the forward gate
matches it as that person (`AllUsers`, `UserId`, and the roles they hold in the org),
and its overlay node is a peer of the org's mesh. So it lasts only as long as that
person's membership of the org, as a call seat and a room membership do
([§3](#the-media-socket-admits-only-the-calls-participants)):

- **Removed from the org, or leaving it, removes the person's tunnel clients there**,
  the way a device manager's `DELETE …/tunnel-client/{cid}` removes one
  (`end_tunnel_client`, `crates/modules/network/src/routes/tunnel.rs`): the row is
  tombstoned and its `token_gen` advanced, THEN the overlay node is released (the peers
  hear `removes`, the address is pooled). From the tombstone on, a reconnect, an
  `rc:tunnel.open`, a renewal, the agent roster and an overlay join refuse it, and its
  open socket closes at the next 60 s poll
  ([below](#a-removed-thing-answers-nothing-1821-1829)). This is `network`'s
  `MembershipLifecycle` hook (`crates/modules/network/src/membership.rs`), next in
  `HOOK_ORDER` to `remote`'s, which ends the person's remote-control sessions on the
  org's devices ([§3](#access-ends-with-the-membership-or-the-right-it-rests-on-fr-163)).
- **Every path admits a tunnel client only while its owner is a member of its org**
  (FR-163): one rule, `tunnel_admission::admission`
  (`crates/modules/network/src/tunnel_admission.rs:91`), reads the owner's membership
  at each call: the upgrade, the 60 s check, each `rc:tunnel.open`, each forward and
  the client's HTTP routes ([tunnels.md](tunnels.md#one-rule-admits-a-tunnel-client-4574)).
  A client refused for its owner gets what a client refused for its row gets, with the
  reason `tunnel client's owner is not a member of its organization`, and a membership
  read that fails is answered as a row read that fails.
- **That hook never stops the cascade.** The cascade stops on a failing holder because
  `chat` must not drop the room rows `conference` reads to find the person's calls;
  nothing after `network` reads what it holds, so it tries every client, logs one it
  could not finish (`alert = membership_tunnel_end`), and answers `Ok`. A tunnel-client
  write that failed must not keep the person in a live call or on the org's rooms.
- **What a removal left is an operator step's**: `POST /api/admin/tunnel-clients/prune`
  ends the tunnel clients, and the overlay leases of removed ones, whose owner is no
  longer a member: platform operators only, a dry run by default that lists each client
  a real run would end, bounded per call, the membership re-read per pair, the removal's
  own cascade per pair, and nothing found on a second run.
- **An enrollment token acts for the person it was minted for**, so once they are no
  longer a member it enrolls nothing: **403** before the spend, nothing written, for a
  new machine, their own removed client, and a token a pairing delivered (the
  approver's). The enrollment asks again after its write: a removal deletes the
  membership and then lists the person's clients, so a write that landed after that
  list is seen by the second read and removed.
- **Devices the person enrolled are not removed with them**: a device belongs to the
  org's fleet, and removing one stays a device manager's decision
  (`DELETE …/agent/{id}`). Tunnel policies naming the person are left in place for an
  admin to edit; they apply again if the person is added back.

### An enrollment credential ends with its issuer's right to enroll devices

A single-use enrollment token and an FR-51 ephemeral key act for the admin who minted
them (the token's `sub`, the key's `created_by`): the device they enroll is that
person's, and an anchor records them as `anchored_by`. So every use asks again what the
mint asked, whether that person holds `MANAGE_AGENTS` in the credential's org
(`issuer_may_enroll`, `crates/modules/fleet/src/agent.rs:164`, the mint's own
`require_permission`, which nobody outside the org passes):

- **Both doors ask it**: `POST /api/agent/enroll`, for a token and a key alike
  (`crates/modules/fleet/src/agent.rs:383`), and `POST /api/agent/anchor`
  (`crates/modules/fleet/src/exec_service.rs:151`). They ask after the archived-org
  gate and before the token's spend or the key's claim
  ([above](#an-enrollment-token-is-spent-once-through-one-owner-3328)). A token a
  pairing delivered acts for the approver, and a join-org push's token for the admin
  who pushed it.
- **A refusal is a plain 403 `forbidden`**, with one sentence whether the issuer left
  the org or no longer manages its devices, so the credential tells whoever holds it
  nothing more about its issuer; the log line keeps the reason. It is never
  `not_a_member`, the code that sends a page out of the org
  ([§3](#a-403-is-an-answer-not-an-expired-credential-fr-82)): these doors are a
  device's. The token stays unspent, the key's `uses` stay as they were, and nothing is
  written. A read that failed is a 500 that spends nothing.
- **Removed from the org, or leaving it, revokes the live keys the person minted
  there**, the way `DELETE …/agent/enroll-key/{key_id}` revokes one. This is `fleet`'s
  `MembershipLifecycle` hook (`crates/modules/fleet/src/membership.rs`), after
  `network` in `HOOK_ORDER`. It is one write under the claim's own liveness filter
  (`EnrollmentKeyDao::revoke_minted_by`), so a use racing it either claimed first or is
  refused, and a key that expired or was used up keeps how it ended. The key list shows
  the revoked keys as revoked, and a second run changes nothing.
- **That hook never stops the cascade either.** It logs a write that failed
  (`alert = membership_key_revoke`) and answers `Ok`. A key it could not revoke still
  enrolls nothing while its minter is not a member, and its first refused use revokes
  it, as it does any key whose minter's membership ended without the hook. Until then
  the key is listed as active, and it works again once its minter is back in the org
  with Manage devices: revoke such a key by hand to end it for good.
- **Losing Manage devices while staying a member pauses a credential**, whether a role
  was taken away or a role's bits were edited. The credential is refused but not
  revoked, the key list still shows the key as active, and it works again if the person
  regains the permission. A single-use token is never revoked: it lives ten minutes,
  and each use asks.
- **Nothing is asked after the write.** Devices the person enrolled stay theirs when
  they leave, so an enrollment that passed the check just before a removal ends like
  one that finished before it. For a key, the claim and the removal's revoke arbitrate
  on the key row itself.
- **What an issuer's departure leaves as it was**: the devices they enrolled (an
  ephemeral one still ends by its own TTL), who owns a device that enrolls again
  ([#3627](device-credentials.md#a-revived-device-starts-from-a-new-devices-settings-3627)),
  and the anchors they set. A join-org push asks for `MANAGE_AGENTS` in both orgs at
  the click; at enrollment its token is asked about in the target org only.

### A removed thing answers nothing (#1821, #1829)

Devices, tunnel clients, tunnel policies, overlay ACL policies, chat messages,
files and recordings are **tombstoned, not deleted**: the row stays with a
`deleted_at`, so `{_id, tenant_id}` still finds it unless the query asks for a live
row. **A removed thing answers nothing by default** (#3327).
`BaseDao::find_by_id_in_tenant`, the per-id lookup the routes reach for, answers
live rows only, and a tombstone gets `NotFound`, the answer an unknown id gets:

| Lookup | Finds a tombstone | For |
|---|---|---|
| `BaseDao::find_by_id_in_tenant`, and each DAO's `find_live_in_tenant` | no: `NotFound`, like a bogus id | every GET of the thing itself, every write, every session start |
| `BaseDao::find_any_by_id_in_tenant`, only through a DAO's named `find_any_in_tenant` (and `AgentDao::find_any_in_tenant_on_the_primary`, the token rotation's, which reads the primary) | yes | a reader whose job is the tombstone, with the reason on the DAO method |

- **The live predicate is `deleted_at: null`**, which matches null and absent
  alike and is the one every live listing uses. `{"$type": "null"}` is the
  spelling for partial unique indexes only: in a query it would 404 a live row
  whose field is absent. Locked for chat by
  `chat_tombstone_tests::a_message_or_file_with_no_deleted_at_field_is_live`, and
  for devices, tunnel clients and policies, and overlay policies by their own
  `…_whose_deleted_at_field_is_absent_is_still_live` tests.
- **The rule is a lint.** `find_any_by_id_in_tenant` is listed under
  `disallowed-methods` in the root `clippy.toml`, so a call from a route fails the
  clippy gate CI runs. Each legitimate reader is a named DAO method that carries
  `#[expect(clippy::disallowed_methods, reason = "…")]` and a doc comment saying why
  it must see a tombstone. ⚠️ The lint catches a call of that method, not every way
  to read a tombstone: the tenant-less `BaseDao::find_by_id` and a hand-written
  `find_one` filter are not covered.
- **Why a default.** Until #3327 the un-suffixed lookup was the ANY one, so every
  call site had to opt in to liveness, and the hole was closed one DAO at a time:
  devices (#1821); tunnel clients, tunnel policies and overlay ACL policies (#1829);
  FR-52's External access routes, which reached through `base` after #1821 and
  reopened the device hole (#3322: they minted connect codes and wrote approvals
  onto removed devices, and a tombstone then revived whole when its machine
  re-enrolled, until #3627); and chat (#3327), where a deleted file's GET and download, and a
  deleted message's edit, reaction and thread, still answered 200.
- **A write that raced the removal matches nothing.** The admin setters are
  live-scoped on their own (`AgentDao::live_row`), the anchor and the desired
  config among them, and so is the soft delete
  (`BaseDao::soft_delete_in_tenant`), so the route answers 404 and the first
  removal time stays.

**Chat files and messages** (#3327). Every route keyed by a message or file id
resolves it live through its guard (`require_message_in_room`, `require_file`,
[above](#object-level-tenant-scoping-closes-a-critical-cross-tenant-break-2026-08-23)).
After a `DELETE` that answered 200:

- the file's GET and download, and the message's edit, reaction add and remove,
  thread, pin and unpin answer 404, and the room hears nothing more about it;
- a second `DELETE` of either answers 404, and the first removal time stays;
- attaching the file to a new message attaches nothing, and playing it in a call
  starts nothing.

The writes behind those routes keep to live rows on their own too, so one that
passed its guard before the delete landed matches nothing: the soft delete, a pin,
an edit, a reaction count. The soft delete is shared with recordings, whose route
answers as it did. A room's `DELETE` removes it outright (`cascade_delete`), but a
room deleted before that change still carries a `deleted_at`. Every room listing
left it out already, and now its id agrees: its routes, files and messages answer
404, and the org's file list and search leave it out (`guards::room_reach`). The
web app takes a 404 on its own delete of a message or file as "already deleted":
the row leaves the list and no error is shown (`ui/src/utils/alreadyDeleted.ts`).
A deleted file's stored bytes stay: purging them is a decision of its own.

Readers that keep the tombstone, and why:

| Reader | Why it must see one |
|---|---|
| `auth_agent`, the agent socket upgrade, `/derp`, the token rotation (`POST /api/agent/self/rotate`, FR-155), `accepted_tunnel_client`, the tunnel socket's connect, its 60 s poll and each `rc:tunnel.open` it carries, and each `rc:tunnel.open` a device sends over its own agent socket (`agent_origin_refusal`, [step 3b](tunnels.md#a-devices-own-open-is-answered-from-its-own-row-4639)) | they say **why** a device is refused. A removed device is told `rc:goodbye AgentDeleted` or `rc:tunnel.revoked` and stops, and an open it sends is answered `origin_revoked`; a bare `NotFound` would read as a network fault and it would reconnect forever. On any of them a lookup **failure** stays apart from a removal: 500, a kept socket or an open answered `origin_lookup_failed`, never a revocation |
| `recording-activity`, `transfer-activity`, `privacy-activity`, `…/logs`, `…/crash` (both read under `MANAGE_AGENTS`, [below](#device-diagnostics-manage_agents-and-a-second-scrub)), the External access decision log and people list | an audit view of a removed device. Removing a device must not be the way to hide what it did |
| External access's re-read of its gates as a session opens (`extauth::org_gates_open`) | a removed device is its removal's to end (`removal::kick`), not this read's, and a tombstone answering here keeps a removal that raced the open from reading as a failed read. It reached through `base` until #3327, and reads through `AgentDao::find_any_in_tenant` now |
| `find_by_tenant_and_machine` on agents and tunnel clients, at enrollment | the unique `(tenant_id, machine_id)` index covers tombstones, so a known machine must revive its row or it could never enroll again. Revival advances nothing that a removal ended: old tokens stay dead (`token_gen`) and the exec anchor stays gone, and a device's row comes back with a new device's settings, everything else it was allowed staying with the removal ([#3627](device-credentials.md#a-revived-device-starts-from-a-new-devices-settings-3627)). A tunnel client's tombstone revives only through a holder of `MANAGE_AGENTS` ([above](#an-enrollment-token-is-spent-once-through-one-owner-3328)) |
| `overlay_nodes` by id after a release | the release's own `removes` frame goes to the tombstone's address (`docs/overlay-communication.md` §1). The lease order is not changed by any of this: a node is tombstoned first, then its host goes back to the pool, and pooling first would lock the next joiner out permanently |

**An overlay join reads the row, and a removed row does not join.** A socket can
outlive its row: a tunnel client's by up to the 60 s of its revocation poll, and a
device's until the kick reaches the pod holding it. The join used to read the row by
id, not ask whether it was live, and lease a fresh address to something already
removed. Peers were told of it, and `DELETE` on that row is a 404, which left only an
admin finding the node and evicting it by hand. `handle_overlay_join` now refuses a
tombstoned identity, and any identity in an archived org. A tunnel client's `DELETE`
tombstones before it releases, so the window is the join already past that check; an
agent's removal keeps its own load-bearing order (`crates/modules/fleet/src/removal.rs`).

What stays open by design: an **already admitted** tunnel-client socket keeps the
tunnel session it has open, and the flows it asks for inside it, until that 60 s poll
closes it; each new `rc:tunnel.open` asks
[the rule](tunnels.md#one-rule-admits-a-tunnel-client-4574). Those flows end with the
socket and leave nothing behind, so the lag is bounded; a push on removal would need a
cross-pod channel the tunnel socket does not have.

**A WG public key cannot be claimed by two live nodes in a network** —
`overlay_nodes::wg_key_taken_by_other`, checked in `ws::overlay` join,
**fail-closed**.

The key is client-supplied but used as an **addressing** key (DERP authorizes
registration against it; WireGuard keys peers by it) and nothing proves
possession of the private half, so a second enrolled device could advertise a
peer's key and black-hole its DERP traffic (registration is last-writer-wins).

Live-scoped so tombstones do not block a joiner; `machine_id`-scoped so a device
rotating its **own** key is unaffected. That rotation is an admin action from the
device grid — an *order* the device answers with a locally minted key, never a key
the server chose or saw; the device's re-join under the new key is what the server
verifies: [`overlay-key-rotation.md`](overlay-key-rotation.md) (FR-40).

**A key a node moved away from cannot rejoin, where the org enforces it** (FR-40 P2).
Each node row keeps the public halves of the keys it moved away from, written by the
accepted join that replaced them, never by a device's report. Under the org's
`retired_key_mode = enforce`, a join or a DERP registration presenting one — a `.prev`
rollback, a restored backup, a config copied to another machine of the org — is refused
`key_retired`, checked against every row of the network, tombstones included, so removal
is not a pardon. A device that supports rotation is ordered to rotate instead of being
left off the mesh, through the same order path, ceiling and audit as an admin's order,
with the server named as the actor. The switch defaults to `off`: a refusal fails
closed, but a wrong one costs a legitimate device the mesh, and `warn` shows what it
would refuse first: [`overlay-key-rotation.md` § Retired keys](overlay-key-rotation.md#retired-keys).

**The LocalAPI's ACL is the local trust boundary.** The daemon's local control
endpoint carries administrative verbs: exec, SSH grants, config, routes, restart. On
Windows it is a named pipe whose security descriptor admits `SYSTEM`,
`Administrators` and the daemon's own account (OWNER RIGHTS) in full, and the
interactive user to read and write data only (`0x12008b`): only the first three may add
an instance of the pipe, and every instance carries the first one's owner, which a
client checks. On Unix a root daemon's socket is
`/var/run/roomler/roomler.sock`, 0700 / 0600, root only. Per-verb checks sit on top:
the recording verbs require the console user (FR-85, on Windows the person at the screen
the daemon shows, below), and a consent answer
(`ConsentDecide`, an approval or a denial) and a Disconnect (`RcDisconnect`) require the
person at the screen the daemon shows, `SYSTEM` or an elevated administrator
(`peer_may_decide_for_the_screen`,
[`lib.rs:2853`](../crates/localapi/src/lib.rs#L2853)). An approval lets someone see and
control the screen, and the pipe admits every interactive user, so the ACL alone does not
say whose screen a caller is at. The peer is what the OS read at accept: the client's
session, and its account and elevation from its token. `SYSTEM` is named by its SID
(`S-1-5-18`; LocalService and NetworkService are not `SYSTEM`).
- **The screen's session** on Windows is the daemon's own: a worker's, which the service
  host starts in the active console session, or a per-user daemon's, where its person
  signed in, over RDP too. The person at the console is then someone else and is refused.
  A daemon in session 0 takes the console session; with neither known, only `SYSTEM` and
  an elevated administrator are taken (`screen_session`,
  [`lib.rs:2826`](../crates/localapi/src/lib.rs#L2826)).
- **Fail closed**: a peer whose session and account the pipe could not read is refused,
  in words, with a warn line, and nothing reaches the daemon (`not_the_screens_person`,
  [`lib.rs:4145`](../crates/localapi/src/lib.rs#L4145)).
- **On Unix nothing changes**: the daemon's own account or root are taken, who its
  owner-only socket admits. The person socket keeps its own seat check (below).
- The tray's Approve, Deny and Disconnect and `roomlerd consent` run as the person in their
  own session, so they are taken; the native consent panel and the Windows badge's
  Disconnect never cross the pipe (`desktop-companion.md` §12.4).
- **The console person's gates follow the same screen.** A console person's `ConfigSet`
  key (`CONSOLE_PERSON_KEYS`), the recording verbs, keep busy on and the external-access
  password's set and clear take, on Windows, a peer in the screen's session
  (`peer_is_console_user`, [`lib.rs:2751`](../crates/localapi/src/lib.rs#L2751);
  `peer_may_start_keep_busy`, [`lib.rs:2695`](../crates/localapi/src/lib.rs#L2695)).
  Nothing else about them changed: keep busy on still takes only a person's account
  (never root, `SYSTEM`, LocalService, NetworkService or an unreadable account),
  elevation passes none of them, and the person socket keeps its own rules. A machine-wide
  install's worker runs in the console session, so there they decide as they always did.
  Their refusals name the person they take, "only the person at this device's screen …"
  (#3907), never the console, whose person a per-user install over Remote Desktop refuses.

**A LocalAPI client keeps an endpoint only when its own account or the system serves
it (#3736).** The CLI, the companion, the wizard and the daemon's own workers all go
through `localapi::connect()` ([`lib.rs:5860`](../crates/localapi/src/lib.rs#L5860)), and
each check runs on the connected endpoint, before the client sends anything:

| OS | The endpoint is kept when | Otherwise |
|---|---|---|
| Linux, macOS | the server's uid, read from the kernel (`SO_PEERCRED`, `getpeereid`), is the caller's own or root's ([`lib.rs:5142`](../crates/localapi/src/lib.rs#L5142) `server_uid_trusted`) | refused with `PermissionDenied`, naming the path and the uid, and the client goes on to the next candidate, the system socket ([`lib.rs:5886`](../crates/localapi/src/lib.rs#L5886) `connect_first_trusted`) |
| Windows | the pipe's owner, read through the client's own handle, is SYSTEM, the Administrators group or the caller's own account ([`lib.rs:6135`](../crates/localapi/src/lib.rs#L6135) `pipe_owner_trusted`). Not the server process's token: a person may not open a SYSTEM process's token, so that check would refuse the real daemon | refused with `PermissionDenied`, naming the pipe and its owner, and what to run instead ([`lib.rs:6167`](../crates/localapi/src/lib.rs#L6167) `connect_windows_checked`) |

- **Where a per-user endpoint lives.** Only in a directory private to its account: a
  real directory, not a link, owned by that account and writable by neither its group nor
  anyone else ([`lib.rs:5116`](../crates/localapi/src/lib.rs#L5116)
  `per_user_socket_path_for`). Off macOS that is `$XDG_RUNTIME_DIR` and nothing else; on
  macOS it is the per-user temp folder (`/var/folders/…/T`), and never for root. A caller
  with no such directory (root under `sudo`, a cron job, a system service) has no
  per-user candidate and goes straight to the system socket.
- **What a daemon serves.** A system daemon serves `/var/run/roomler/roomler.sock`
  alone. A per-user daemon serves its own per-user socket, and with no private directory
  it serves none and logs why ([`lib.rs:5156`](../crates/localapi/src/lib.rs#L5156)
  `unix_endpoints`); `roomler`'s "not running" line then says the same
  ([`localclient.rs:2186`](../agents/roomler-cli/src/localclient.rs#L2186)).
- **What root is told (#3937).** With no system socket, root's "not running" line names
  that socket and says that a per-user daemon answers only its own account
  ([`lib.rs:5213`](../crates/localapi/src/lib.rs#L5213) `not_running_words_for`). It
  names the account `sudo` ran for only when `SUDO_USER` is a POSIX portable user name,
  and only prints it: no path is built from it, and no other account's socket is tried.
- **The pipe client's open.** `GENERIC_READ | FILE_WRITE_DATA`, at identification level
  (`SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`): read and write data, never the
  right to create an instance of the pipe, and the server may learn who the client is but
  never act as it ([`lib.rs:6147`](../crates/localapi/src/lib.rs#L6147)). It works
  against every daemon version.
- ⚠️ **An attended Windows install whose person is a standard user.** There the worker,
  and so the pipe, runs as that person. A CLI run as another account, `SYSTEM` included
  (`roomler exec` through an anchor, FR-94), is refused with the owner named: run the
  command as that person.

⚠️ **One deliberate carve-out: the person socket (FR-27 P11, #1911; FR-97 P2g).** A
Linux system install's companion runs as the desktop user and could not reach the root
socket. That left the person at the screen with no "being viewed" banner, no
Disconnect, and on Wayland no consent prompt. The root daemon therefore also serves
`/run/user/<uid>/roomler.sock`:
- it belongs to the person signed in at the machine's own screen: logind's active session
  on `seat0`, when that session is a person's (`companion::seat0_uid`,
  `agents/roomlerd/src/companion.rs:5222` — the rule received files and `console_user`
  already used). Never a remote login (xrdp, GNOME Remote Login), which sits on no seat
  although logind calls it active. Until #2871's review the socket went to the first
  active graphical session anywhere, which on a host with remote logins could be one;
- it is 0600 and theirs because it is **made as them**: the bind and the `chmod` run on a
  thread switched to their filesystem ids (`setfsuid`/`setfsgid`). Their own directory
  lets them swap the path between any two root calls, and `chmod`/`chown` follow
  symlinks, so a root `chown` of that path could be raced into handing them
  `/etc/shadow`. The daemon therefore never runs a root path operation there;
- `SO_PEERCRED` is checked against that user or root on every connection, and again by
  the per-peer gates (below);
- it serves exactly `Status`, `RcSessions`, `RcDisconnect`, `ConsentPending`,
  `ConsentDecide` and `RecordStatus`; `KeepBusyStatus`, `KeepBusyOff` and
  `KeepBusyOn` (FR-92 P10, the start gated again on the peer); since FR-97 P2g,
  `Devices` and `Mesh`; since P2h, `Peers`, served through `person_view`; since FR-85
  P2e, `RecordStart`, `RecordStop`, `RecordingsList` and `RecordingDelete`, the start,
  stop and delete gated again on the peer; and since #2871 (design A, the operator's
  decision) `ConfigGet` — the listing, no secret being on that surface, with every key
  the socket will not set marked `read_only = "root_only"` — and `ConfigSet` of exactly
  the keys that are the console person's own call (`localapi::CONSOLE_PERSON_KEYS`,
  `crates/localapi/src/lib.rs:3683`): the keys the daemon's own endpoint already
  gated to that person because Windows' pipe admits every interactive user.
  Never the device-owned gates `exec_enabled`, `ssh_enabled` and
  `remote_config_enabled`, which a `ConfigSet` is refused for by name with the
  administrator's command (`not_on_the_person_socket_for_key`, `:4068`).
  Since #3967 it also takes `ConsentRelaying`, from its own person only and never
  from root: a two-row Mac's per-user half saying it lists the root half's consent
  questions. It reads nothing and grants nothing. The root half keeps it in memory
  for that connection's life, and it decides only whether that person's app counts
  as the questions' surface ([desktop-companion.md](desktop-companion.md) §10.8.1).

The recording verbs (P2e) are the second widening past the safety surface, and
**Stop** is safety on its own: without `RecordStop` the host could not end a remote
recording of their own screen from the banner. They reach nothing the person could not
reach already. The recorder runs as the person at the seat, the daemon lists and deletes
with that person's filesystem identity (`FsIdentity`), never in the unattended folder,
and `ConfigSet` of `record_dir` stays refused, so where recordings go remains root's on
a root-mode install, pending a check of the folder each time a recording starts. Since
#2871's design A the two remote switches (`record_remote_*`) are the person's there. The
socket follows a user switch within 5 s, so a background user's client can act for that
long, as Disconnect and keep busy can; it acts as the person now at the seat, whose folder
it is. A `ConfigSet` does not wait for the switch, and since #3845 neither does a consent
answer: the daemon asks the seat again, fresh, before it writes or takes the answer
(`LocalApiState::at_the_seat_now`).

`Devices` and `Mesh` were the first widening for a read rather than a safety control,
and they are bounded the same way the companion's page is everywhere else. They only
read. The server shapes the answer by **this machine's** overlay ACL (`agent_self.rs`),
so the person can search, sort and page the set but never widen it. The rows carry no
machine ids, keys or owner ids. Windows already serves the same verbs to its
interactive users.

`Peers` (P2h) is the live state of the links to those same devices: online, direct or
relayed and over what, round trip, last seen. The person socket serves it through
`localapi::person_view`, which drops everything only an administrator debugging a path
needs. That is the endpoints of either end and of a relay (`relay_local`, `relay_dst`,
`relay_server`), the carrier snapshot (`debug`), the path decision (`why`) and the
prober's measurements (`probes`). Those name other devices' public and LAN addresses,
which the overlay addresses already on the Devices page do not.

**A Mac's root half serves one too (FR-97 P2g).** Only root can hold a utun, so a
two-half Mac (FR-43) is on the private network through its root half alone, and the
per-user half that the companion talks to has no node. The root half therefore serves
the console user a person socket at `/var/run/roomler-person/<uid>.sock`, and the
per-user half asks it for `Devices` and `Mesh`. The bind is not the Linux one, because
the directory is not the person's:
- `/var/run/roomler-person` must be a real directory (not a link), owned by root, and
  writable by nobody else (`root_only_dir`, checked on every bind). Nobody but root
  can create, swap or link an entry there, so root may bind and then hand the socket
  over (`lchown` to the person, then 0600). In a directory the person owns, that is
  exactly the race the Linux bind avoids. macOS has no per-thread filesystem ids to
  borrow in any case;
- nothing is accepted until that hand-over is done, and `getpeereid` is checked
  against that user or root on every connection, whatever the mode was in between;
- the person is the console user (`/dev/console`'s owner), never the login window;
- the per-user half believes an answer only from a socket **root** serves
  (`connect_unix_served_by_root`: the server's uid, from the kernel). The directory
  already keeps everyone else out; this is the second lock, because the answer is shown
  to the person as the machine's own.

The allowlist (`localapi::person_may`) is an exhaustive match with no `_` arm, so a
new verb cannot reach it by default. Widening it is a security change and needs
review like one — #2871's design A was one: it admitted `ConfigGet`, and `ConfigSet`
for the keys of `CONSOLE_PERSON_KEYS` only, after the operator's decision, and left
`exec_enabled`, `ssh_enabled` and `remote_config_enabled` root's on every root-mode
install pending a separate policy call. FR-151's two verbs stay off it: `live_work`
lists the root half's SSH connections and runs, and `ask_for_update` recorded by a
root daemon would let the Mac's update helper install over everything, so a person
records it only in the daemon behind their own socket
(`live_work_and_the_ask_are_not_on_the_person_socket`). The dispatcher gates the peer again, three ways
(#2871's review):
- **who**: the connection's uid, which the kernel read, must be the person the socket was
  made for, or root (`peer_may_set_console_key`, `crates/localapi/src/lib.rs:2794`, by
  `person_peer_ok`, `:5426`). The listener makes that check before a byte is read, and a
  test drives the listener itself over a real socket: another account's connection is
  closed unanswered, although it sent nothing, and nothing it sends reaches the daemon
  (`serve_person_listener`, `:5577`). The gate makes the check again where the decision
  is, so the rule does not rest on that one call site. An unknown peer is refused;
- **still there**: the socket's person is seat0's on Linux and the console user on a Mac,
  and the listener follows the seat on a 5 s poll. Before a `ConfigSet` is applied the
  daemon asks once more, fresh, whether that uid is at the seat
  (`LocalApiState::at_the_seat_now`, `:2966`), so a person who switched away cannot change
  the next person's settings over a connection still open. #3845 — it asks the same before
  it takes a consent answer, an approval or a denial (`:4009`): an approval lets someone
  see and control the screen, so it must come from whoever is at the seat now. Root is not
  asked. The daemon's own endpoint takes one only from the person at the screen it shows,
  `SYSTEM` or an elevated administrator (above). On Linux that is a logind lookup, which a stalled logind can hold, so it waits
  1.5 s at most, one lookup in flight whoever asks (#3796). With no answer in that time,
  or any look that cannot tell (#3845), the change or the answer is refused with "Could not
  tell who is signed in at this computer's screen. Try again." (`AtTheSeat::NotKnownYet`,
  `:3733`), never applied and never "the seat changed" (`desktop-companion.md` §9.4). A
  look that cannot tell also never closes the socket as if nobody were there: not known is
  not nobody, so the socket stays where it is while nothing changes through it
  (`desktop-companion.md` §12.3);
- **which keys**: names, matched whole (`ConsoleKey::person_socket`, `:3339`). The
  `record_` and `external_` prefixes console-gate the daemon's own endpoint and never
  widen this one, so a new key reaches the person socket only by a decision.

An accepted change is logged with the peer's uid (`crates/localapi/src/lib.rs:4550`),
beside the daemon's own `config key updated` line, which carries the value. Its target,
`roomler_localapi`, sits below the packaged units' `RUST_LOG=roomlerd=info,warn` and the
default filter, so the daemon's filter keeps that crate at INFO under any spec that would
leave it coarser (`keep_info_targets`, `crates/agent-core/src/logging.rs:567`, #3525). A
spec that names the crate keeps its say: `RUST_LOG=debug` keeps its DEBUG lines, and
`roomler_localapi=off` silences it. Only root sets a root daemon's `RUST_LOG`, so the
person at the device cannot turn the record off.

The value in the daemon's line is never a secret, because no secret is on the config surface:
`agent_token`, `ssh_host_key`, `overlay_wg_secret_key`, each `[[orgs]]` entry's own, and FR-52's
password record have no row there, and `apply` refuses them like any unknown key
(`crates/agent-core/src/config_surface.rs:2983`). Two tests lock it:
`secrets_and_identity_are_not_exposed` (`:5207`) and
`no_external_credential_key_is_editable_through_the_config_surface` (`:6029`).

#3831 widened the allowlist by one read: `EncoderCaps`, the companion's encoder matrix. The
daemon answers it from the probe's cached summary alone (`caps::summarize_cached`,
`agents/roomlerd/src/encode/caps.rs:311`), which starts no probe, runs no vendor code
(`not_probed_never_triggers_a_probe`) and changes nothing on the host. Besides what the probe
found, it carries the denylist and the encoder preference, which the configuration listing
(`ConfigGet`) already shows. Like `Status` and `Peers`, it has no per-peer gate of its own.

The server reaches none of it (the socket is local, and `remote_config_enabled` stays
structurally outside `DesiredConfig`). The root socket itself is unchanged. Kill switch:
`ROOMLERD_PERSON_SOCKET=0`.

**A remote-desktop session's media transport is hardened past webrtc-rs' defaults**
(FR-101 P1, `agents/roomlerd/src/rc_transport.rs`, applied in `AgentPeer::new`):

| Setting | Default now | Why | Switch back |
|---|---|---|---|
| DTLS cipher suites | the two ECDHE-AES-128-GCM-SHA256 suites | webrtc-dtls' default list still offers ECDHE-AES-256-CBC-SHA; every supported browser negotiates GCM | `ROOMLERD_DTLS_LEGACY_SUITES=1` |
| SRTP + SRTCP replay window | 64, **pinned**, not switched on | webrtc-srtp's `Session::new` already gives the remote context a 64-packet window when its config has none, so sessions refused replays before FR-101 too. Setting it explicitly keeps it 64 should a release change that default | none: `ROOMLERD_SRTP_REPLAY_WINDOW=N` sizes it, and `0` leaves the library's 64 |

> [!NOTE]
> **Corrected 2026-10-13: replay protection was never off.** FR-101's evidence said
> webrtc-srtp 0.14 had no replay window unless one was set. That read the fallback in
> `Context::new`, and a session never reaches it, because `Session::new` supplies a
> window first. FR-16 L0's replay cells (`agents/roomlerd/tests/l4_latency.rs`) capture
> the controller's SRTCP PLI on the link and deliver it to the agent again, into a live
> session:
>
> | Cell | Result |
> |---|---|
> | this policy | refused |
> | no window set, as before FR-101 | refused |
> | protection disabled through the setting engine | obeyed: one keyframe per replay |
>
> The third cell is the negative control. No production setting disables the
> protection, and none ever did. The same cells read the agent's real ClientHello off
> the link: only `c02b c02f` by default, `c00a` and `c014` back with the switch.

The suite list needs a setter upstream does not have. It is a one-field patch to the
vendored webrtc crate (`SettingEngine::set_dtls_cipher_suites`, noted in the workspace
`Cargo.toml`). Tunnel and overlay peers build their own engines and are unchanged.

**A device reaches its server over TLS, whatever its config says** (FR-101 P1b,
`crates/remote_control/src/server_url.rs`). Enrollment always rewrote `http://` to
`https://`. But a `server_url` that reached a config some other way, by a hand edit or an
enrollment from before the rule, was dialled as written. That meant a plaintext control
WebSocket, and plaintext HTTP for the token renewal, the updater and the uploads, with
the device's credential on every request. Now one rule holds wherever a server URL
enters: a remote `http://` is read as `https://`, and `ws://` as `wss://`.

| Entry point | A remote plaintext URL | Before |
|---|---|---|
| The agent's enrollment: `roomlerd enroll` and `re-enroll`, the wizard's agent role, the desktop companion | promoted | promoted, but only when spelled `http://` in lower case |
| Every load of the agent's config: `server_url`, `ws_url`, and each `[[orgs]]` entry's | promoted, with a warning naming the field | dialled as written |
| `roomler enroll`, the wizard's tunnel role | promoted | **the tunnel enrollment token was posted in plaintext** |
| The tunnel CLI's config, from the file or `ROOMLER_TUNNEL_SERVER` | promoted | dialled as written |
| `roomlerd anchor create` (FR-104) | refused, unchanged: the claim's answer is the command SYSTEM runs | refused |

- **Loopback is exempt** (`localhost`, `127.0.0.0/8`, `::1`). It has no off-host path to
  defend, and dev, test and CI servers run plaintext there.
- ⚠️ **The guard reads a URL the way its dialler does.** reqwest parses by the WHATWG
  rules, which accept `HTTP:roomler.ai`, `http:\\roomler.ai`, surrounding whitespace and
  a tab inside the scheme. They also put the host after the authority's last `@`, so
  `http://localhost:80@evil.example` dials `evil.example`. A guard stricter than its
  dialler is a guard with a hole. A unit test therefore parses every spelling with the
  real `url` crate and checks that the two agree.
- **The escape belongs to the device.** A lab whose server has no TLS sets
  `allow_plaintext_server = true` in the device's own `config.toml`. The LocalAPI accepts
  that key only from the console, and it is structurally absent from `DesiredConfig`, so
  a compromised server cannot talk a fleet down to plaintext. The tunnel CLI reads the
  same key, or `ROOMLER_TUNNEL_ALLOW_PLAINTEXT=1` on its environment path. There is no
  escape at enrollment: a token always travels over TLS.
- **Counted before the default changed.** The ingress logged no plaintext agent `/ws`
  attempt over about eight hours. Production's port 80 answers everything with a 301, and
  a WebSocket client does not follow it. No deployed device could have been connected
  over plaintext, so the rule can only bring such a device back.

**Clipboard, files and audio follow a policy, and the device's own floor survives a
compromised server** (FR-101 P2, [remote-control.md](remote-control.md) §11.3b). An org
(`rc-session-policy`) and each device's owner (`rc_clipboard`, `rc_files`, `rc_audio`) can
each switch a feature to `on`, `ask` or `off`, and the stricter wins.
- The device's floor can be set over the LocalAPI only from the console, and it is
  absent from `DesiredConfig`, so no server can switch on what the owner switched off.
  The agent masks the grant itself, whatever the hub sends: a request carrying `FILES`
  with no policy, as from a bypassed hub, loses `FILES` on a device set to `off`.
- The hub strips the refused bits before the request and names each refusal:
  `features_refused` to the viewer, `features_stripped` in the `session_requested`
  audit row. The viewer can therefore say whose decision it was.
- `ask` holds only for a session the person at the device approves on a prompt that
  names the feature. Every other path drops the feature (`needs_consent`).
- A tenant row the gate could not read withholds the features (`policy_unavailable`).
  A database blip must not hand over what an org switched off.

The audit rows FR-101 writes, and who writes each one:

```mermaid
flowchart LR
    subgraph hub["hub (the server's decisions)"]
        REQ["session_requested:<br/>features_stripped, idle_secs"]
        END["session_ended:<br/>reason, limit (max_duration / idle)"]
    end
    subgraph dev["roomlerd (the device's claims)"]
        TR["clipboard + file tallies<br/>on rc:session.stats"]
    end
    REQ --> RA[("remote_audit")]
    END --> RA
    TR -->|"kept only for a granted session"| TA[("transfer_activity")]
```

**Clipboard and file traffic is audited as the device's claim** (FR-101 P3,
`crates/modules/remote/src/agent_socket.rs`, [remote-control.md](remote-control.md) §11.3a).
The payload travels peer to peer, so the server cannot observe a transfer. The device reports
counts, bytes and a SHA-256 of each file name on `rc:session.stats`. The hub keeps them in
`transfer_activity` only for a session of that device whose grant allowed the traffic:
`CLIPBOARD` for the clipboard, `FILES` for files.

- **Never content, never a name.** A name hash that is not 64 lowercase hex digits is
  dropped, so a host cannot store a name in its place.
- ⚠️ **Kept apart from `remote_audit`**, which holds the server's own decisions, as
  `recording_activity` and `ssh_activity` are. An empty result is not proof that nothing
  crossed: a compromised host can stay silent.

**Privacy mode is audited the same way** (FR-99 P1d, [privacy-mode.md](privacy-mode.md#what-is-recorded)).
The server decides the `PRIVACY` grant and writes it, or the strip and its reason, into
`session_requested`. The curtain itself is drawn on the host, at a request that travels peer to
peer, so the device reports each curtain up, each take-down with its reason, and each refusal on
`rc:privacy.activity`. The hub keeps a report in `privacy_activity` only for a session of that device
whose grant held `PRIVACY`.

- A process killed with a curtain up cannot report it. The OS takes the curtain down with the
  process, so the screen is uncovered, but nothing reaches the server. Each curtain is therefore
  written to a ledger file before it goes up. The next process to start reports every entry it finds
  as `off {worker_exit}`, and the stored session row decides that report after the session ended.
- A reason must be a short code. Free text from a host that may be compromised is dropped, and the
  row is kept without it.

**An admin's lock ask is the server's decision** (FR-99 P3b,
[privacy-mode.md](privacy-mode.md#an-admin-can-ask-for-stricter-p3b)). `session_requested` records
what the device's access policy asked of the session's end (`lock_on_end`) and whether the device
honours an ask (`lock_enforced`). The ask can only make the owner's own `lock_on_end` stricter, and
only an install that can lift the lock remotely takes one, so it can never cost an operator remote
access to a per-user install.

**A session's DTLS keys are bound to keys the two ends hold, not to the signalling path** (FR-100,
[remote-control.md](remote-control.md) §11.4a). The SDP fingerprints are the only thing tying each side's DTLS
certificate to an identity, and the hub rebuilds every offer and answer frame around them. So a hostile hub,
its Redis, or a TLS-inspecting box on a signalling leg could otherwise stand in for either end.

| Who signs | With what | Checked by | Shipped |
|---|---|---|---|
| The device, its answer | a P-256 key per enrollment, made on the device; the private half in `<config dir>/peer-auth/<tenant>.json`, never sent: 0600 on Unix, and on Windows sealed to SYSTEM and Administrators wherever the daemon runs elevated or as SYSTEM, where a key file another account can change is not offered ([`docs/remote-control.md` §11.4a](remote-control.md#114a-the-device-and-the-browser-prove-who-they-are-fr-100-p1p2b)). A per-user install's stays in its person's profile | the browser, **before** it applies the answer; the key is pinned per (user, device) on first use | key + signature 0.4.145 (P1a, P1b); the browser's check P2a |
| The browser, its offer | a P-256 key per user, made in the browser, non-extractable, kept in IndexedDB | the device, which remembers each browser key per user in `<tenant>.controllers.json` | the signature P2b; the device's check 0.4.146 (P1c) |

- **The browser fails closed.** A different key, or a signature that does not verify, ends the attempt
  before any media or input flows, and only the person's click trusts a changed key.
- **The device refuses nothing yet.** `peer_auth = audit` judges, remembers and records. `enforce` (P3) is
  refused by name at `config set` until the controller prompts exist: before them it would refuse every
  session to the device, which is a self-wedge. The policy is device-owned, console-only over the LocalAPI,
  and never pushable (`no_peer_auth_key_is_server_pushable_via_desired_config`).
- ⚠️ **Not stopped yet.** An attacker in the signalling path who strips the nonce or the signatures gets an
  **Unverified** session, not a refusal, until P3. And whoever serves the viewer's JavaScript can make the
  browser's key sign anything (FR-100 §1).
- ⚠️ **The verdict on `session_started` is the device's word**, kept on the server's row on purpose (§11.4a):
  the hub checks the word, never the judgement behind it.

### Device diagnostics: `MANAGE_AGENTS`, and a second scrub

A device's crash reports (`GET …/agent/{aid}/crash`, the last 50) and its uploaded logs
(`GET …/agent/{aid}/logs`, up to 500 batches of the last 7 days, every structured field
included) are the least-filtered view of a device. The ordinary device list needs only
membership. These two need **`MANAGE_AGENTS` in the path org**, the bit the connect code is
read under (`require_reader`, `crates/modules/fleet/src/diagnostics.rs`):

- **The bit is decided before the device is looked up.** A caller without it gets one 403
  `forbidden` whatever the id names, so the refusal says nothing about which devices exist.
  It is never `not_a_member`, the one 403 the web app leaves the org on; someone outside the
  org is still told `not_a_member`.
- **Then the device resolves within the org, ANY rather than live.** Another org's id, or one
  that names nothing, is a 404. A removed device still reads: both are audit views (the table
  above).
- **The web app asks the mask first.** It sends neither request for a caller without the bit,
  the device menu leaves both views out, and a dialog that meets a refusal anyway explains it
  instead of showing an error (`canReadDeviceDiagnostics`, `ui/src/utils/permissions.ts`).

**What a device uploads is scrubbed again on the way in.** The device scrubs first: the crash
recorder before it writes a report, and a config file's parse error names where the file
broke, never what it held (§8). The server scrubs again, because a device that predates a
device-side fix sends what it had. The pass covers **every string a log line carries**
(`msg`, `target`, each string in `fields` at any depth) and every string of a crash report,
on the agent and the browser ingest alike. It knows four shapes:

| Shape | Recognised as | Stored as |
|---|---|---|
| the source line a `toml` parse error quotes | the `N \| …` line under its own `TOML parse error at line N` header, its newlines escaped or not | `N \| [REDACTED_TOML_LINE]` |
| a JWT | `eyJ…` with two dots, 64 characters or more | `[REDACTED_JWT]` |
| a bearer credential | `Bearer ` (or `bearer `) and 8 or more RFC 6750 token characters | `[REDACTED_BEARER]` |
| a WireGuard key, public or private | exactly 32 bytes of standard base64 standing alone: 43 characters, the last one a character that can end 32 bytes, then one `=` | `[REDACTED_KEY]` |

⚠️ Each rule is tight on purpose, and the tests pin what each one leaves alone: a hex digest,
an ObjectId, an address, a base64 value of any other length, `==` padding, a run inside a
longer one, the word "Bearer" with no credential after it. A public key is redacted with a
private one, because the shape cannot tell them apart, and the server holds the public keys
anyway.

---

## 5 · Network-facing surfaces

### Web Push endpoints are SSRF-validated at subscribe time

`routes/push.rs::validate_push_endpoint`: https only, and every resolved address
must be globally routable — loopback, RFC1918, `169.254` metadata, CGNAT-and-overlay
`100.64/10`, ULA, link-local v6 and v4-mapped forms all refused; unresolvable
hosts refused.

The endpoint is browser-supplied and the **server POSTs to it from inside the
cluster** on every notification fan-out, so without this any user had a blind
SSRF + internal port-scan primitive.

⚠️ This is subscribe-time only — DNS can still rebind before send.

### CORS

Unset `cors_origins` allows **only the frontend's own origin** (it was `Any`
until 2026-07-28). An explicit `"*"` keeps permissive mode with a startup
warning. The restrictive branch enumerates methods/headers because
`allow_credentials(true)` + wildcard is rejected by tower-http at request time.

### Rate limiting

`tower_governor`, 60 req/min per IP.

### What an error may say (#3216)

A write that hit a unique index used to answer with MongoDB's own text, which names
the database, the collection, the index and the value: `DaoError::DuplicateKey(msg)`
became `ApiError::Conflict(msg)` unchanged. That variant carried two different
things, and `DaoError` now says which:

| Variant | Holds | The client reads |
|---|---|---|
| `DuplicateKey` | MongoDB's text, or a message that embeds it | `That already exists` |
| `Conflict` | a sentence written for the person | that sentence |

- **It fails closed.** A new raw path needs no care, and a new sentence has to say it
  is one. Matching `E11000` at the seam would fail open: that text is not a contract,
  and `duplicate_key_index` already allows for servers that phrase it differently.
- **The raw text is still read below the seam.** `duplicate_key_is_on` and
  `duplicate_key_index` work on it, so a route that can say what collided does
  (`name_taken` on the touch presets).
- **The log keeps where, not what.** `duplicate_key_site` stops before the `dup key`
  document, because its value is somebody's address or username.
- ⚠️ **A client reads the status or a code, never the words.** Three organization
  forms matched `duplicate` or `E11000` to say a slug was taken, which is the text
  this change removed. `POST /api/tenant` has one 409, so the status is enough; a
  route with several causes needs a code, as `not_a_member` has.

A `500` is not covered: `ApiError::Internal(msg)` still sends `msg` to the client
(§9).

### Security headers and CSP (`files/security-headers.conf`)

`X-Frame-Options`, `X-Content-Type-Options`, `Referrer-Policy`,
`Permissions-Policy`; HSTS + CSP added 2026-07-28. They are one file,
`files/security-headers.conf`, which `files/nginx-pod.conf` and `files/nginx-blog.conf`
include at server level (FR-91); an `add_header` in a location drops all of them there.

**The CSP allowlist is load-bearing and non-obvious** (corrected 2026-07-29, #252):

```
script-src  'self' 'wasm-unsafe-eval' https://purestat.ai
connect-src 'self' wss: https: http://127.0.0.1:<port> http://localhost:<port>, for each probe port
```

| Entry | Why it must stay |
|---|---|
| `https://purestat.ai` | the site's own analytics, loaded in `index.html` |
| `'wasm-unsafe-eval'` | the `/connect` page's OPAQUE client is WebAssembly, which a browser refuses to compile under a `script-src` without it (FR-52 P4e). It permits compiling WebAssembly and nothing else; never `'unsafe-eval'`, which re-opens JS `eval` (`the_deployed_csp_compiles_webassembly_and_nothing_more`) |
| `http://127.0.0.1:<port>` / `http://localhost:<port>` for 47989–47993 and 41989–41993 | **required**: the remote-control viewer probes the local agent's loopback-TURN relay (`/rc-local-turn`) and clipboard bridge (`/rc-clipboard`) on these two bands, `LOCAL_RELAY_PROBE_PORTS` in `ui/src/composables/useRemoteControl.ts`, which mirror `PROBE_PORT`, `PROBE_PORT_FALLBACK` and `PROBE_PORT_BAND` in `agents/roomlerd/src/rc_local_turn.rs`. ⚠️ Enumerated, never `:*`: a wildcard lets any XSS on the origin port-scan the user's whole loopback, and `the_deployed_csp_permits_every_port_we_serve_on` fails on it. A missed port is silent: the probe times out and the viewer falls back to the far coturn |

⚠️ The initial CSP (#242) omitted the analytics and loopback entries and broke
analytics + the RC loopback-relay path **in prod** — the CSP validation had only
exercised dashboard / auth / websocket, never the RC viewer.
⚠️ **When touching CSP, re-scan `ui/` for external *and* loopback endpoints**
(`grep -rhoE "https?://…"`) and exercise the remote-control page, not just the
main SPA.

---

## 6 · Content the product accepts

### Uploads are sniffed, not trusted (fixed 2026-08-25)

File upload stored the client-supplied `content-type` verbatim.
`crate::media_type::resolve` now sniffs the bytes (`infer`) and stores what they
**actually** are; the claim is passed in only to be ignored, so the call sites
read as "we had a claim and did not use it". Both upload handlers go through it.

⚠️ The fallback for signature-less content is a **narrow extension map that
structurally cannot produce `image/*` or `text/html`** — those are exactly the
types worth lying about, so they must be proven by magic bytes; a `.png` name
alone gets `application/octet-stream`. A table-level test enforces that, because
adding `("svg", "image/svg+xml")` later would look reasonable in review and would
reintroduce the whole defect.
⚠️ It is **not** a whitelist of what a client may claim — a whitelist still trusts
the claim.
⚠️ **Correction to the 2026-08-23 re-rating**, which partly rested on "the UI only
ever renders `<a href=…>` (no iframe, no `<img>`)": that is **false**.
`MessageBubble.vue` renders `<v-img :src="att.url">` for any attachment whose type
starts with `image/`. It still was not an XSS (an SVG in `<img>` cannot run
script, and `openAttachment` is `window.open` → a top-level navigation, which
honours `Content-Disposition: attachment`) — but the reasoning was wrong, and the
render decision is now made on a sniffed type instead of a claimed one.
`integration.rs` also steers a recognition backend with this string.

### Message HTML

The sanitizer allowlist (`ui/src/composables/useMarkdown.ts`) deliberately
**excludes `style`** — author-controlled inline CSS let one chat message paint a
full-viewport `position:fixed` overlay inside the trusted origin (credential
phishing that no framing header stops) and fire a `background:url()` beacon at
every viewer. The mention preprocessor HTML-escapes its label/id, so that
string-concatenation step is not relying on DOMPurify's allowlist staying exactly
as it is.

⚠️ Treat `ALLOWED_TAGS` / `ALLOWED_ATTR` as a **security control**: it is the only
XSS boundary for message content.

### Downloads

`Content-Disposition` filenames are sanitized + RFC 5987 encoded on the file
download route (2026-05-23).

---

## 7 · Publishing identity — an allowlist at four layers

This repo is **public**, and two surfaces leak *who* rather than *what*, both
invisible to the machine-name guards:

- a commit's **author/committer email** — metadata, in no blob and no message, so
  `check_shapes.py` walks straight past it;
- a **GitHub account login** on an issue, comment, review or release — never
  touches git at all.

Found by audit: a second GitHub account — a corp one, whose *login alone* named an
employer — had authored one issue and three comments across three days spanning
eleven, plus 520 commits carrying a corp mailbox as their author address. Nothing
failed, nothing warned.

| Layer | Catches | Blind to |
|---|---|---|
| `.githooks/pre-commit` (`--pending`, pure bash+git so it runs where python does not) | the commit about to be made | pushes that skip hooks |
| `.githooks/pre-push` | **survives `--no-verify`** and a clone that never set `core.hooksPath` | GitHub-side writes |
| CI job **No foreign commit identity** | anything that reached a branch | account logins |
| `PreToolUse` hook `.claude/hooks/gh-account-guard.sh` | GitHub **writes** by the active `gh` account (reads always pass — auditing the wrong account is legitimate, and is what found this) | commits |

⚠️ **Allowlist, never a denylist.** A denylist would have to write the unwanted
addresses into a public file, publishing exactly what it removes, and only finds
mistakes someone already thought of. `.githooks/allowed-identities.txt` names only
already-public identities, and the selftest fails on a wildcard or a bare-domain
entry.
⚠️ **`gh auth switch` is GLOBAL** — it re-identifies every concurrent session from
a shared config, and `gh issue comment` prints a URL, not an identity, so the
mistake is invisible from inside the session making it. The hook refuses it
outright; `scripts/gh-scoped-config.sh` builds a config the other account is not
*in*.
⚠️ **`--require-commits` in CI is load-bearing**: an empty range otherwise answers
"all known" over zero commits — the same shape as a `cargo test` filter matching
no test.
⚠️ **Neither leak is recoverable downstream.** A commit identity can only be
*rewritten* (renumbering every SHA above it, and the old objects stay reachable
through `refs/pull/*`); an issue/comment author cannot be changed at all — only
delete-and-recreate, which dangles every reference to its number, including one
already baked into a merged commit subject.
⚠️ **The one hole no local layer closes**: a merge made through the GitHub web UI
is committed *on GitHub* from the email set on the **account**, after every hook
and PR check has passed.
⚠️ **A ruleset cannot close it here** — the whole metadata-rule family
(`commit_author_email_pattern`, `committer_email_pattern`,
`commit_message_pattern`, `branch_name_pattern`) is organisation-and-paid-plan
only and is refused with HTTP 422 on this user-owned repo, in `active` enforcement
as well (`evaluate` is separately Enterprise-only). Measured 2026-09-06 — do not
plan around it.

What covers it is the CI job's **push-to-master** run
(`github.event.before..github.sha`), which turns master red within a minute —
detection, not prevention. ⚠️ Its fallback is load-bearing and was exercised on
day one: after a force-push `event.before` names a commit that no longer exists,
so it falls back to `<sha>~1..<sha>` instead of erroring or silently scanning
nothing.

The actual fix for the account is GitHub Settings → Emails.

---

## 8 · Secrets and dependencies

- TURN `static-auth-secret` was rotated out of the repo on 2026-05-23 — the
  committed `turnserver.conf` carries a `CHANGE-ME` placeholder; the live value
  lives in the operator's `ROOMLER__TURN__SHARED_SECRET` env.
- **No git hooks for secrets**: there is no gitleaks/trufflehog scanner in CI.
  *(Open, [LOW], 2026-03-10.)*
- **An error about a config file says where, never what** (#3086). The daemon's and
  the CLI's config hold a bearer token, and a `toml` error quotes the line it stopped
  at, so a typo on that line put the token in the daemon's log, which uploads to the
  server, on the wizard's page and in the terminal. The parser's error ends where it
  happens, so no chain holds it for a `{:#}` or `{:?}` to print:
  [`docs/installation.md`](installation.md). Rows uploaded before the fix were not
  rewritten. The server's ingest scrub redacts such a quoted line wherever a log line
  or a crash report carries it (§4, [device diagnostics](#device-diagnostics-manage_agents-and-a-second-scrub)).

### Dependency-uplift pass (2026-07-29)

**Rust** — cleared 4 advisories via precise semver-compatible lockfile bumps
(crossbeam-epoch 0.9.18→0.9.20 RUSTSEC-2026-0204, memmap2 0.9.10→0.9.11
RUSTSEC-2024-0429, quinn-proto 0.11.14→0.11.16 RUSTSEC-2026-0185, spin 0.9.8→0.9.9
yanked).

Deferred — each needs a **breaking direct-dep bump** and none is reachable in our
usage:

| Advisory | Why unreached |
|---|---|
| **rsa 0.7.2** Marvin timing ← web-push/jwt-simple | VAPID uses EC (ES256), not RSA-decrypt, so the timing oracle is not reachable |
| **lopdf 0.26.0** stack overflow ← genpdf (at its latest 0.2.0, upstream-blocked) | genpdf only *generates* PDFs, never parses untrusted input |
| **idna 0.5.0** punycode ← validator 0.18 | latest is 0.21, 3 breaking minors |
| **quick-xml 0.38.4** | transitive `^0.38` pin |

**JS** — the only runtime-reachable high is markdown-it→linkify-it (client-side
ReDoS on crafted message links), but the fix is only in linkify-it 6.x which
markdown-it 14 cannot import (`default` export removed → build break), so it is
ecosystem-blocked until markdown-it adopts 6.x. All other JS highs
(jsdom→undici, @vue/test-utils→js-cookie/minimatch, vue-router→rollup) are
dev/build tooling, never shipped in the prod bundle.

Re-run: `bun audit` (ui) + `cargo audit` (buildhost, `~/.cargo/bin`).

---

## 9 · Open gaps

| Sev | Since | Gap |
|---|---|---|
| MEDIUM | 2026-08-23 | **User sessions are irrevocable** — no `token_epoch`, no password-change route, no refresh rotation (§1) |
| LOW | 2026-10-31 | A `500` carries its cause as `message`, a database driver's text included (§5, #3216) |
| LOW | 2026-03-10 | No secret scanner in CI, no pre-commit lint hooks (§8) |
| — | 2026-07-29 | Four Rust advisories + one JS advisory deferred as unreachable (§8) |

Device-side and updater gaps are tracked with their features:
[installation.md](installation.md) (updater trust chain),
[fr/README.md](fr/README.md) (everything in flight).
