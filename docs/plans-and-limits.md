# Plans and limits — what each plan allows, and where the code holds the line

**Status:** shipped in [FR-115](fr/FR-115-pricing-reshape.md) (#2557): the ladder and per-seat
billing (P1+P2), the concurrent-session cap (P3, counted cluster-wide by P3b since
2026-10-21), and the meeting cap (P5). The relay allowance on DERP (P4a) has been on since
2026-10-21. Per-org TURN bytes (P4b) have been counted on the cluster's coturn since
2026-10-22 and on the regional PoPs' since 2026-10-23 (P4b-2). TURN has counted toward the
allowance, and an over-allowance org's mesh has left TURN for the DERP floor (P4c), since
2026-10-23, with the operator's own orgs exempt. Exit nodes are on every plan (P4d). Claims
were checked against the code at `09ed1474a`, and the relay allowance section at `f0f4a6df9`
plus this change.

The price list and the reasoning behind it are in [business-model.md](business-model.md) §4.
This page is the engineering view: where the numbers live, the one place they are compared,
which limits can be softened and which cannot, and the switches that turn each off.

## 1. Where the numbers live

One function holds the matrix: `Plan::limits_for(seats)` (`crates/db/src/models/tenant.rs:555`). Fields priced
per seat (concurrent sessions on Pro, relay, storage) are multiplied by the org's billed
seats, `Tenant::billed_seats` (`crates/db/src/models/tenant.rs:466`): one on Free, the subscription's quantity
on a paid plan, never below one. A paid org whose webhook has not landed yet is computed at
one seat, so a missing number can only under-grant.

| Limit (`PlanLimits` field) | Free | Pro (per seat) | Business (per seat) |
|---|---|---|---|
| `max_members` | **10** | unlimited (every user is a seat) | unlimited |
| `max_devices` · `max_tunnel_clients` | 100 · 100 | 1,000 · 1,000 | 5,000 · 5,000 |
| `max_concurrent_sessions` | **1 per org** | 1 per seat | unlimited |
| `video_max_participants` · `meeting_max_minutes` | **10 · 60** | 50 · unlimited | 100 · unlimited |
| `storage_bytes` | 1 GiB | 10 GiB per seat | 50 GiB per seat |
| `relay_bytes_per_month` | 10 GB | 25 GB per seat | 100 GB per seat |
| `magic_dns` · `exit_nodes` · `recordings` | yes · **yes** (P4d) · no | yes · yes · no | yes · yes · yes |

"Unlimited" is spelled `u32::MAX`, never `Option`: a counted cap reads it as "no cap"
(`count_cap`), and the published JSON carries the number. `billing_tests` reads most of
these cells back through `GET /api/stripe/plans`; the code is the source, this table its
summary.

**Enterprise** (not sold at checkout, so not in the table) has Business's limits with one
difference: it has **no relay allowance**. Its relay is "custom" on the ladder, so nothing
throttles it (`crates/db/src/models/tenant.rs:624`).

## 2. One decision point

```mermaid
flowchart TD
    A["a gated action<br/>enroll · invite · upload · start a session · join or run a meeting"] --> S{"plans sold here?<br/>Core::plans_sold"}
    S -->|no: self-hosted| OK[allow · count nothing]
    S -->|yes| E["quota::evaluate_for(plan, seats, mode, limit, used, delta)"]
    E -->|under the cap| OK
    E -->|over| C{established?}
    C -->|yes| R["refuse, in every mode"]
    C -->|no| M{"org's plan_enforcement"}
    M -->|off| OK
    M -->|warn| W["allow, log the line"]
    M -->|enforce| R
    R --> N["FR-102: count the collision for the org"]
    W --> N
```

`services::quota::evaluate_for` (`crates/services/src/quota.rs:301`) is the only place a limit is
compared. Call sites go through `roomler_core::quota::check` (`crates/core/src/quota.rs:38`), which adds
two things: the FR-102 collision count per org (`growth_daily`), and `Core::plans_sold`
(§6).

## 3. Which limits ignore the mode

`plan_enforcement` (`off` → `warn` → `enforce`, per org; new orgs start on `warn`) exists to
stage a new gate safely. An **established** limit ignores it and refuses in every mode,
`off` included (`Limit::is_established`, `crates/services/src/quota.rs:93`):

| Established | Since | Why |
|---|---|---|
| devices, tunnel clients | before FR-32 | the original caps; the mode was never meant to reach them |
| members | FR-115 D2 | with per-seat pricing, Free's ten users is the line a team crosses into a paid plan |
| concurrent remote sessions | FR-115 P3 | Free's objective fence, in place of "personal use" detection |
| meeting participants, meeting length | FR-115 P5 | "10 people, 60 minutes" is what Free sells |

Everything else (storage, channels, recordings, exit nodes, MagicDNS, cloud integrations) is
staged by the mode.

## 4. The gates

| Limit | Checked at | Refusal |
|---|---|---|
| devices | enrollment (`crates/modules/fleet/src/agent.rs:472`) | 403, before the single-use token is claimed |
| tunnel clients | `crates/modules/network/src/routes/tunnel.rs:453` | 403, before the single-use token is claimed (#3328) |
| members | invite and admin add (`crates/api/src/routes/invite.rs:241`) | 403 naming the counts |
| storage | upload (`crates/modules/chat/src/file.rs:312`) | 403; the check is `current + incoming`, so a file that exactly fills the quota fits |
| meeting participants | `media:join` on the owner pod (`crates/modules/conference/src/ws_media.rs:448`) | `media:error`; a rejoining participant keeps their seat |
| meeting length | the sweep (`crates/modules/conference/src/meeting_cap.rs:100`) | `room:call_ending_soon` at 55, `room:call_ended {reason: plan_limit}` at 60 |
| concurrent sessions | the hub, after its coalesce (`crates/modules/fleet/src/hub.rs:1997`); with `rc.session_slots` on, a cluster-wide slot claimed on the pod that owns the device before the hub runs (`crates/modules/remote/src/slots.rs`) | `org_session_limit`, naming who holds the slot and where; an external session gets `session_limit` |
| relay past the month's allowance | the DERP forward path, on the API pods (`crates/modules/network/src/derp.rs:1064`) and on each PoP (`crates/derp-relay/src/main.rs:186`) | **never refused**: bulk frames are held to the plan's rate (*The relay allowance* below) |
| recordings, exit nodes, MagicDNS | `require_feature` at each route | 403 in feature wording ("not available on the Free plan"). Every plan has exit nodes (since P4d) and MagicDNS, so of these three only recordings is refused today |

The two fences that are not a request — a meeting that runs long, a session started on
another pod — are where the design is unusual:

- **Meeting length is a sweep, not a timer.** Every pod reads the calls in progress every
  30 s; the warning and the end are writes conditional on the call it read, so two pods act
  once and a restarted meeting is never ended by a stale read. Detail:
  [FR-115 *Meetings, as built*](fr/FR-115-pricing-reshape.md#meetings-as-built-p5).
- **Concurrent sessions are counted by the hub that owns the device.** Tenant affinity puts
  an org's devices and controllers on one pod, so that pod's count is the org's; a request
  relayed from another pod carries the cap its gate read.
- **P3b makes the count cluster-wide** (`rc.session_slots`, on in production since 2026-10-21): one record per
  payer in Redis (`crates/core/src/cluster/session_slots.rs`), claimed atomically, renewed
  every 30 s by the pod that holds the session, and freed within 90 s of a pod dying. A
  session FR-138 keeps through its device's socket loss keeps its slot until its
  `resume_by` plus 10 s, which its detach writes once ([remote-control.md §11.18](remote-control.md#1118-a-session-outlives-its-control-socket-the-servers-half-fr-138-p1b)).
  It needs **Redis 7.0 or later**: a renewal and a restore only lengthen a lease (`ZADD … GT`,
  `PEXPIRE … GT` and `PEXPIRE … NX`), and on an older Redis every renewal fails and each lease
  lapses in 90 s, so a deployment that turns slots on with an older Redis upgrades it first.
  An org's own sessions and the external (FR-52) sessions its members run for it share its
  slots: the outsider picks the org on `/connect`, from any of theirs, and no paid org is
  needed. An account in no org gets Free's one session, counted against the account. When
  Redis cannot answer, the hub's count decides, as before.

### The relay allowance: a throttle, never a refusal (P4a, P4b, P4c)

An org past its month's `relay_bytes_per_month` (§1) is never disconnected. Its mesh keeps
the DERP floor, the path that always connects, and only that floor's **bulk** frames slow
down: to 1 Mbit/s on Free and 4 Mbit/s on a paid plan (`relay_allowance.free_rate_kbps` and
`paid_rate_kbps`, `crates/config/src/settings.rs:375`). A WireGuard handshake and disco are
never held. A throttle that delayed a handshake past its retry window would turn "slow" into
"down" for exactly the hosts that have no other path.

P4c extends it to TURN, behind two switches that ship **off** and have been on in production
since 2026-10-23. With `count_turn` (P4c-0),
`turn_bytes` count toward the allowance beside `derp_bytes`. With `turn` (P4c-1), the org's
overlay pairs leave TURN for that same DERP floor, and so meet the same throttle. One pair
keeps TURN all the same: a pair with an end that has said, on its relay request, that it
cannot hold `/derp` (`derp_mux_failed`, #2992). An agent says so when it has no `/derp` to
open, or when its `/derp` has been down for 60 s. The server keeps the report per node, on
the pod that heard it, for 30 min or until that node's next request finds `/derp` up, and
each change re-stamps the node's pairs at once. Remote
desktop, meetings and tunnels keep TURN: a browser's WebRTC has no DERP path of its own, and a
tunnel's TURN leg cannot be steered from the server. The plan's session and meeting caps bound
them instead, and their bytes still count (FR-115 *P4c, as proposed*). A remote-desktop session
that rides the mesh is the exception: over DERP it meets the throttle too
(`docs/remote-control.md` §4.4).

```mermaid
flowchart LR
  subgraph counted["Counted per org, in the FR-20 ledger"]
    DP["DERP forward<br/>API pods and every PoP"] -->|derp_bytes| L[("stats_usage, _1h, _1d")]
    CT["coturn-worker-1..3<br/>redis-statsdb"] -->|PUBLISH total_traffic| R[("cluster Redis")]
    R -->|PSUBSCRIBE, SET NX once| TU["turn_usage.rs"]
    TU -->|turn_bytes| L
  end
  subgraph held["Held: the mesh's relay"]
    L -->|month-to-date derp_bytes, plus turn_bytes with count_turn, every 5 min, one pod| J["relay_allowance::compute"]
    J -->|networks over, each with its rate, TTL 15 min| S[("over-allowance set")]
    S -->|every 60 s| P["API pods: a bucket on bulk frames"]
    S -->|signed POST on the /stats poll| Q["every PoP: the same bucket"]
    S -->|with turn: a DERP verdict, no TURN grant| V["the org's overlay pairs: on the DERP floor"]
  end
  X["direct path, org relay"] -.->|no server process sees the bytes| N["neither meter"]
```

| Piece | Where | What it does |
|---|---|---|
| The numbers | `crates/services/src/relay_allowance.rs:25` (`allowance_bytes`), `:52` (`rate_for`) | the allowance for the plan and seats, and the rate for an org past it |
| Who it never applies to | `crates/services/src/relay_allowance.rs:42` (`is_exempt`), asked by the job (`crates/modules/network/src/relay_allowance.rs:144`) and the org's page (`crates/api/src/routes/cost.rs:553`) | an org named in `relay_allowance.exempt_tenants` (`crates/config/src/settings.rs:402`), the operator's own, is never throttled and is shown no allowance (`exempt`). Enterprise has no allowance at all (§1) |
| Month to date | `crates/services/src/dao/stats.rs:211` (`relay_month_to_date`) | `derp_bytes` from the hourly rollups since the month began, plus the current hour's raw buckets. With `count_turn` (P4c-0, `crates/config/src/settings.rs:390`), `turn_bytes` beside them, for the throttle and the org's page alike |
| The job | `crates/modules/network/src/relay_allowance.rs:122` (`compute`), every 5 min (`:42`) | one pod (a Redis claim), only where plans are sold, publishes the networks of every org past its allowance, each with its rate, for 15 min (`:45`) |
| The refresh | `crates/modules/network/src/relay_allowance.rs:278`, every 60 s (`:47`) | every pod's own copy of the set. An absent or unreadable set is an empty one, so a stopped job, a Redis outage and the kill switch all fail open |
| The bucket on the API pods | `crates/modules/network/src/derp.rs:1064` | a bulk frame of a network in the set takes tokens (`relay_allowance.rs:86`). Without one it is dropped, and the TCP inside the tunnel settles at the rate |
| The bucket on the PoPs | `crates/derp-relay/src/main.rs:186`, the set arriving on `POST /stats` (`:1061`) | the same bucket, fed by the set the API signs and pushes on its `/stats` poll (`crates/core/src/relay_load.rs:219`). It goes only to endpoints whose last `/stats` reported an `allowance` (`:156`). A PoP that holds no set throttles nothing |
| The mesh leaves TURN (P4c-1) | `crates/modules/network/src/overlay.rs:2940` (`turn_withheld`, behind `crates/config/src/settings.rs:396`), the relay request (`crates/modules/network/src/overlay.rs:1249`, decided by `:2952` `keeps_pair_on_derp`), the warm creds (`:228`), the verdict (`:2889`), and the re-stamp (`:1644` `refan_networks`, from `crates/modules/network/src/relay_allowance.rs:208`) | an over-allowance org's overlay pair gets no TURN grant and a DERP verdict, and a node too old for verdicts gets a forced-DERP pin. Only a pair with a DERP floor at both ends: any other keeps its grant, since withholding it would refuse the pair. An org relay still wins. When the set changes, the network's pairs are re-stamped at once, and an agent from 0.4.175 on moves a pair already riding TURN onto DERP while it is live, once a probe over `/derp` proves the peer can be reached there; a peer that cannot be keeps the pair on TURN. One end on 0.4.175 is enough, since an older peer follows it onto DERP; a pair whose two ends are both older keeps TURN until it re-establishes (#2820: `stamp_to_derp` in `crates/tunnel-core/src/overlay/relay_link.rs`, and `docs/overlay-nat-traversal.md`, *Phase D*). The stamp opens a node's `/derp` when it has none, and a pair with an end that reports it cannot hold `/derp` (`derp_mux_failed`) keeps its grant and its capability verdict, so the pin never parks a pair on a floor one end cannot reach (#2992: the report kept per node for 30 min, `crates/modules/network/src/overlay.rs:2977` `DERP_REPORT_MEMORY`, `:2988` `note_derp_report`, read by the relay request and the verdict, `:2968` `pair_pinned_to_derp`; the agent's half in `docs/overlay-communication.md`, *Lazy connection*) |
| What the org sees | `crates/api/src/routes/cost.rs:531` (`relay_quota`), on `GET /api/tenant/{tid}/stats/resources` | `quota.relay`: used, allowance, rate, `enforced`, `throttled`, and `counts_turn` (P4c-0) |
| TURN bytes per org (P4b) | the cluster's collector `crates/modules/network/src/turn_usage.rs:124`, the PoP pull `crates/core/src/relay_load.rs:314`, both booking through `crates/core/src/turn_bytes.rs:86`; the username from `crates/remote_control/src/turn_creds.rs:387` | coturn's end-of-allocation totals become `turn_bytes` for the org the username names, recorded once across pods. A PoP keeps its coturn's totals for an hour and the API pulls them (P4b-2), with a request the PoP checks against the ticket key. With `count_turn` they count toward the allowance (P4c-0) |

⚠️ **Without `count_turn`, the allowance counts DERP bytes only**, so a deployment that has
not switched it on throttles nobody for TURN. Production has counted both since 2026-10-23.
TURN bytes have been attributed per org on every coturn since 2026-10-23 (the cluster's since
2026-10-22), but only P4c-0 makes the allowance read them. A username that names no org (the
session-less pre-fetch) is logged as unattributed, never guessed.

⚠️ **The pod's over-allowance map is process-wide, with each entry tagged by its database**
(`crates/modules/network/src/relay_allowance.rs:170`). In production a process serves one
database, so this changes nothing. In a test process, though, several apps share the map, and
each app's refresh replaces only its own entries.

⚠️ **A direct path and an org relay meet neither meter**, because no server process ever sees
their bytes. That is placement, not a filter, and a future meter fed from agent-reported
counters would break it. So AC7 was proven on prod as a pair. Between the same two devices,
8 MiB over an org relay added 7,424 B of background. Over DERP it added 9,807,954 B and ran at
866 kbit/s, with the org past its allowance (FR-115 field log, 2026-10-22).

## 5. Seats and billing

```mermaid
sequenceDiagram
    participant UI as billing page
    participant API as roomler (saas)
    participant S as Stripe
    UI->>API: POST /api/stripe/checkout {plan, interval, currency}
    API->>API: refuse a currency not on sale · refuse a 2nd live subscription (409)
    API->>API: refuse a plan below one set outside billing (409 plan_managed)
    API->>S: Checkout Session, quantity = seats
    S-->>API: customer.subscription.created / .updated (webhook)
    API->>API: tenants.billing ← plan, status, seats, interval, currency
    loop every 15 min, one pod
        API->>S: subscription item quantity = members who accepted (proration)
    end
    UI->>API: POST /api/stripe/change-plan
    API->>S: swap the item's Price on the live subscription (proration)
```

A seat is a member who accepted; a pending invite is not one. Checkout bills
`quantity = seats` (`crates/services/src/stripe.rs:307`); the reconcile keeps it equal to the member count
(`crates/services/src/stripe.rs:588`, spawned by `crates/modules/saas/src/stripe.rs:187`); a plan change moves the existing
subscription's item instead of starting a second one (`crates/services/src/stripe.rs:477`).

**A checkout never lowers a plan set outside billing** (#4433). An org can hold a plan that no
subscription bills: one Roomler granted by hand, such as Enterprise, which `GET /api/stripe/plans`
never lists. A paid checkout writes the plan it sold (`checkout.session.completed`,
`crates/services/src/stripe.rs:1324`), so an Enterprise org that bought Pro would have dropped to Pro.
While an org has no live subscription, checkout refuses a plan that ranks strictly below the org's
own (`Plan::rank`, Free < Pro < Business < Enterprise, `crates/db/src/models/tenant.rs:688`): 409 with
`error: "plan_managed"` (`crates/modules/saas/src/stripe.rs:128`). The check sits beside the
subscription check, before the Price is read and before a customer is created or recorded
(`crates/services/src/stripe.rs:344`), so a refused checkout calls no Stripe API and writes nothing.
The org's own plan or a higher one still checks out, a Free org is unchanged, and a subscribed org is
still refused as already subscribed. Nothing is migrated: the refusal at checkout is the guard.

The org's billing status follows Stripe's **subscription**; the webhook
(`crates/services/src/stripe.rs:1310`) writes it like this:

| Stripe event | What it writes on the org |
|---|---|
| `customer.subscription.created` / `.updated` | status, period end, cancel flag, seats, interval, currency, and the plan its price names while it bills (`crates/services/src/stripe.rs:1188`). The org is the one holding the subscription, else the one named on its metadata, unless that org holds another subscription and either this one has ended (`canceled`, `incomplete_expired`) or the one held bills (`crates/services/src/stripe.rs:1590`) |
| `checkout.session.completed` | the plan bought, the subscription, the customer, `active` |
| `customer.subscription.deleted` | Free and `canceled`, only on the org holding that subscription |
| `invoice.payment_failed` | a renewal: `past_due` at once, whether or not the subscription's own update follows. The **first** invoice (`billing_reason: subscription_create`): nothing (`crates/services/src/stripe.rs:1474`) |
| `invoice.paid` | nothing; the subscription's own update makes it `active` |

A card that needs 3-D Secure, as most EU cards do under PSD2, fails the first invoice once
per authentication attempt before it pays, and the subscription stays `incomplete` until it
does. Until #4432 each of those failures marked the org past due, which counts as
subscribed: the first real purchase read `past_due` for 16 minutes, and a buyer who
abandoned the authentication was refused a new checkout (409) until Stripe expired the
subscription, about a day later. An abandoned checkout now leaves the org on Free with an
`incomplete` subscription, which does not bill (`crates/services/src/stripe.rs:1565`:
active, trialing or past due), so a new checkout is accepted at once. The retry is a
second subscription, and when Stripe expires the abandoned one, its end never lands on the
org that pays for the retry. A renewal that fails still marks the org past due, and a
past-due org still cannot start a second checkout.

The billing page's current-plan card reads the org's billing from `GET /api/stripe/summary`
alone (`crates/services/src/stripe.rs:624`, MANAGE_TENANT): the status, the period end,
"Cancels at period end", and "Manage Subscription" (Stripe's portal: cancel, card, invoices)
from `has_billing_account`, a non-empty customer id (`crates/services/src/stripe.rs:1602`).
The ids themselves never reach the browser. `GET /api/tenant`, which every member reads,
carries no billing (`crates/api/src/routes/tenant.rs:16`); until #4431 the card read it from
there, so a paying org saw none of the four. A member without MANAGE_TENANT is refused the
summary and sees none of them. The status shows only while the org is subscribed
(`ui/src/views/billing/BillingView.vue:344`): without a live subscription the stored status
describes none the org has. A checkout's start records `active` before any subscription
exists, an abandoned one leaves `incomplete`, and an ended one `canceled` (#4432).

The summary's `plan_managed` says the plan was set outside billing: above Free, with no live
subscription (`crates/services/src/stripe.rs:1612`). The page then offers no checkout below the
plan (that card reads "Included in your plan", `ui/src/views/billing/BillingView.vue:195`), and the
current-plan card says Roomler set the plan and to contact Roomler to change it. A page older than
the plan that still gets the 409 says the same and reads the summary again
(`ui/src/views/billing/BillingView.vue:528`).

| Setting | Effect | Default |
|---|---|---|
| `ROOMLER__STRIPE__PRICE_PRO`, `…__PRICE_BUSINESS` | the monthly Prices (one unit per seat) | — |
| `ROOMLER__STRIPE__PRICE_PRO_ANNUAL`, `…__PRICE_BUSINESS_ANNUAL` | the annual Prices (two months free); empty hides annual | empty |
| `ROOMLER__STRIPE__CURRENCIES` | the currencies on sale; a currency joins once every Price carries it | `usd` |
| `ROOMLER__STRIPE__SEAT_SYNC` | the 15-minute quantity reconcile | on |

## 6. Plans bind only where they are sold

Every org is created on `free`, on every server (`crates/services/src/dao/tenant.rs:362`).
On the hosted service that is a plan; on a self-hosted server it only means nobody sold the
org anything. `Core::plans_sold` (`crates/core/src/state.rs:141`) is true only where the
hosted `saas` module is compiled in and switched on (`crates/api/src/state.rs:341`); the
published self-host image and the compose build both leave it out. With it false,
`roomler_core::quota` refuses nothing and counts nothing (`crates/core/src/quota.rs:49`), and
the session cap (`crates/modules/remote/src/controller.rs:896`) and the meeting sweep
(`crates/modules/conference/src/meeting_cap.rs:104`) stand down.

⚠️ Until FR-115 found it, nothing exempted a self-hosted server: the device cap had always
bound its orgs, and FR-115's own new caps would have too, from the next self-host image on.
Each fence now has an integration test on a server without `saas`.

## 7. Kill switches

| Switch | Turns off |
|---|---|
| `ROOMLER__RC__ORG_SESSION_CAP=false` | the concurrent-session cap |
| `ROOMLER__RC__SESSION_SLOTS=false` | P3b's cluster-wide count: back to P3's count on the device's hub, and external (FR-52) sessions uncapped. On in production; it takes effect on a rollout restart, since the ConfigMap carries no content hash |
| `ROOMLER__RELAY_ALLOWANCE__ENABLED=false` | the relay allowance on DERP (P4a): no over-allowance set is published, and the API pods and every PoP drop the one they hold within a period. On in production since 2026-10-21; like the line above, it takes effect on a rollout restart |
| `ROOMLER__RELAY_ALLOWANCE__TURN_ATTRIBUTION=false` | per-org TURN bytes (P4b): no subscription to coturn's statistics, so no `turn_bytes`. On in production since 2026-10-22, and also applied on a rollout restart. coturn keeps publishing, and a message nobody hears is dropped. An empty `coturn_redis_statsdb` in `k8s-cluster-multi`'s coturn role stops the publishing itself |
| `ROOMLER__RELAY_ALLOWANCE__COUNT_TURN=false` | P4c-0: the allowance counts `derp_bytes` only, for the throttle and the org's page alike. **Off by default**; the next job run (≤ 5 min) recomputes the set without TURN |
| `ROOMLER__RELAY_ALLOWANCE__TURN=false` | P4c-1: an over-allowance org's overlay pairs are granted TURN again, and their verdicts follow capability. **Off by default**. A pair a forced-DERP pin already holds keeps it until the pin lapses (30 min) |
| `ROOMLER__RELAY_ALLOWANCE__EXEMPT_TENANTS=<id>,<id>` | the allowance for the orgs it names (the operator's own): never throttled, whatever they relay. Unset or empty: none |
| `ROOMLER__MEETINGS__FREE_CAP=false` | the meeting-length cap |
| `ROOMLER__STRIPE__SEAT_SYNC=false` | the quantity reconcile (the quantity is then set at checkout only) |
| an org's `settings.plan_enforcement = off` | every **staged** limit for that org (never an established one) |
| `ROOMLER__MODULES__SAAS=false` | the hosted billing module itself, and with it every plan limit (no plans sold). Not a switch for the hosted service: it also takes checkout away |

## 8. Not built yet

- **A meeting room carries fewer people than Pro and Business sell** (FR-115 O4, measured
  2026-10-26 with production's worker settings and codecs): one room is one mediasoup worker,
  which delivers to about 20 people with cameras on, or about 40 on audio alone, against Pro's
  50 and Business's 100. On 2026-10-27 the operator chose to scale the room rather than lower
  the numbers. [FR-127](fr/FR-127-meeting-room-scales-past-one-worker.md) builds it (receiving
  only the visible tiles, simulcast, a room across workers) and measures again, and the
  published caps follow that measurement. Until then they stand as published.
