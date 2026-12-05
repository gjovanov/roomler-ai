# Data Model

MongoDB (native Rust driver, BSON documents, no ORM). *As of 0.3.0-rc.381* the
server maintains indexes on **39 collections plus 8 stats-rollup collections**
(`crates/db/src/indexes.rs` is the authoritative list; models live in
`crates/db/src/models/` and — for the fleet subsystem — `crates/remote_control/src/models.rs`).

Everything is scoped by `tenant_id` (multi-tenancy) except the global registries
called out below.

## Collaboration core

```mermaid
erDiagram
    tenants ||--o{ tenant_members : "has members"
    users ||--o{ tenant_members : "joins"
    tenants ||--o{ roles : defines
    roles ||--o{ tenant_members : "assigned to"
    tenants ||--o{ rooms : contains
    rooms ||--o{ rooms : "parent/child"
    rooms ||--o{ room_members : has
    rooms ||--o{ messages : holds
    messages ||--o{ messages : "thread replies"
    messages ||--o{ reactions : receives
    rooms ||--o{ recordings : records
    rooms ||--o{ call_sessions : hosts
    tenants ||--o{ files : stores
    tenants ||--o{ invites : issues
    tenants ||--o{ background_tasks : runs
    users ||--o{ notifications : receives
    users ||--o{ push_subscriptions : registers
    tenants ||--o{ custom_emojis : defines
```

| Collection | Purpose · key fields / indexes |
|---|---|
| `tenants` | Organizations. Unique `slug`; `owner_id`; plan + Stripe linkage |
| `users` | Accounts. Unique `email`, `username`; text index on `display_name`+`username`. ⚠️ Unique `email` is a **reservation**, so it holds only an address the account has *proven* (activation, or a provider that verified it) — an unproven claim goes to the non-indexed `unverified_email` and the row takes a `.invalid` placeholder |
| `tenant_members` | Membership + role assignment. Unique `(tenant_id, user_id)` |
| `roles` | Permission bitfield (`u64`; 35 bits defined, of which 32–34 are reserved and never reused: parked FR-90's `HIVE_RUN`, `KNOWHOW_VIEW` and `KNOWHOW_EDIT`, still set in stored masks — [permissions.md](permissions.md#reserved-bits-32-34-fr-137)). Unique `(tenant_id, name)`, ordered by `position` |
| `rooms` | Hierarchical tree (text + voice/video): `parent_id`, unique `(tenant_id, path)`, sparse-unique `meeting_code`; text index on `name`+`purpose`+`tags`. Optional `binding {module, ref}` — another module owns what the room *means*; chat stores it and never interprets it. No module sets it now: the rooms parked FR-90 bound (`secret`, path `hive-<session id>`) still carry it and open as plain Secret rooms (FR-137). `member_count` is the number of its `room_members` rows, moved by the code that writes a row ([below](#a-rooms-member_count-is-its-member-rows-4409)). `message_count` is the number of its live messages, moved by `MessageDao`, the one writer of `messages`, and kept right by a sweep ([below](#a-rooms-message_count-is-its-live-messages-4448)) |
| `room_members` | Per-room membership: one row per member, unique `(room_id, user_id)` (`crates/modules/chat/src/lib.rs:276`). A leave deletes the row, so the rows with a room's `room_id` are its members: what the member route lists and counts as its `total`, and what `rooms.member_count` counts |
| `messages` | Chat. Thread via `thread_id`, pins, embeds; text index on `content`. `author_type` `user` (default) · `bot` · `webhook` · `system`; a non-user author carries its own `author_display`, which is read **only** when `author_type` is not `user` — a person cannot rename themselves through it. Optional `binding`, set by no module now (parked FR-90's turn stubs still carry both fields). `MessageDao` is its only writer (#4448), and `(room_id, deleted_at)` is the index the room's `message_count` is counted through ([below](#a-rooms-message_count-is-its-live-messages-4448)) |
| `reactions` | Unicode + custom-emoji reactions, keyed by `message_id` |
| `recordings` | Call-recording rows, metadata only: nothing records a call (#4163). A row's file names a storage provider (`S3`/`MinIO`/`Local`) and holds no media. `created_by`: who started it (absent on older rows) |
| `call_sessions` | Call lifecycle rows (**730 d** TTL on `started_at` — the conference module's index set, not 90 d) |
| `call_chat_messages` | In-call chat (no secondary indexes) |
| `files` | Versioned uploads; uploader, room linkage |
| `invites` | Shareable/email/batch invites; unique `code` |
| `custom_emojis` | Tenant emoji sets |
| `notifications` | @mention & system notifications; `is_read`. ⚠️ A `notification_type` a build does not know reads as `other` — one new kind must not fail a user's whole list on an older pod mid-roll. Parked FR-90's stored `approval_request` rows read so too (`crates/db/src/models/notification.rs:42`) |
| `push_subscriptions` | Web-push endpoints (VAPID) |
| `background_tasks` | Export/processing pipeline; TTL-expired |
| `locks` | Server-wide coordination documents, one per `_id`; no index beyond `_id`, no TTL. `startup_maintenance`: the 120 s startup lease (`expires_at`) that one pod wins at boot and the leader-gated startup jobs run under (`crates/api/src/main.rs:235-252`). `room_member_count`: where the member-count sweep stands — `after` (the last room `_id` of the last batch a pass that stopped early finished; absent when no sweep is under way), `at`, and `swept_at` (when the last sweep finished, which the periodic job reads to begin the next a day later) ([below](#a-rooms-member_count-is-its-member-rows-4409)). `room_message_count`: where the message-count sweep stands — `after` (the last room of the last batch a pass finished; null when a sweep begins at the first room; absent when no sweep is under way), `swept_at` (when the last sweep finished), `begun_at`, `at` ([below](#a-rooms-message_count-is-its-live-messages-4448)) |
| `activation_codes` | Email activation. One row per account, replaced by every new link; TTL on `valid_to`. ⚠️ So nothing that must outlive the link can live here: the resend cooldown's stamp is `users.activation_resent_at` (#3199) |
| `stripe_events` | Stripe webhook dedupe/audit. **FR-102 P4**: an event whose processing failed is un-marked, so Stripe's retry is processed rather than skipped |
| `billing_events` | FR-102 P4 (`saas`): what Stripe billed — one row per webhook event of the six billing kinds (`subscription_created` · `subscription_updated` · `subscription_deleted` · `invoice_paid` · `invoice_payment_failed` · `trial_will_end`) and one per paid invoice the operator's backfill read: `tenant_id`, `kind`, `plan`, `seats`, `amount_cents` (invoices: what was billed, after coupons, before tax; `null` on a subscription event, never 0), `recurring_cents` (the non-proration subscription lines — the basis of billed MRR), `interval_months`, `currency`, `period_start` / `period_end`, `stripe_id` (`in_…` / `sub_…`), `subscription_id`, `status`, `reason`, `cancel_at_period_end`, `event_id` (absent on a backfilled row), `source` (`webhook` · `backfill`), `ts`, `recorded_at`. **Never a card, an address or a name.** Indexes: sparse-unique `event_id`; unique `(kind, stripe_id)` partial on `kind: invoice_paid` (the webhook and the backfill meet on it); `(tenant_id, ts)`; `(kind, ts)`. No TTL — **kept with the org**: `roomler_core::growth::purge_tenant` takes them; the monthly totals frozen into `growth_daily` carry no org and stay ([growth-observability.md](growth-observability.md#revenue-what-stripe-billed-p4)) |
| `subscribers` | FR-39/FR-58 (`saas`): the public updates list — normalised `email` (unique), `source`, `confirmed` + `confirm_token` (double opt-in), `unsubscribe_token` (unique, never expires), `created_at` · `confirmed_at` · `unsubscribed_at`. Rows are kept and stamped on unsubscribe, never deleted (the consent record). **FR-102 P5**: `unsubscribed_via` (the slug of the issue whose link ended the subscription, written once; cleared by fresh consent) and `suppressed_at` + `suppressed_reason` (`bounce` · `spamreport`: SendGrid reported a hard bounce or a spam report — never mailed again until fresh consent). No TTL ([newsletter.md](newsletter.md)) |
| `newsletter_issues` | FR-58 (`saas`): one issue — `slug` (unique), subject, preheader, `body_md`, hero/CTA, `status` (`draft` → `sending` → `completed`), the send claim, `counts` stamped at completion, `sent_at`. **FR-102 P5**: `campaign` (the `utm_campaign` its links carried, `nl-<slug>`; absent with the tags off) and `delivery_events` (its delivery events are recorded: every message named the issue for SendGrid and this server verified the webhook) — stamped when the fan-out starts; `audience` (a **test** issue's 1–20 addresses: the send goes only to the confirmed subscribers among them; fixed with the draft). No TTL |
| `newsletter_sends` | FR-58 (`saas`): the per-recipient delivery ledger — unique `(issue_id, subscriber_id)` (the at-most-once invariant), the address as mailed, `status` (`claimed` → `sent` · `failed` · `suppressed`; `sent` = accepted by SendGrid), `error`. **FR-102 P5**: `delivery {delivered_at, bounced_at, bounce_type, dropped_at, spam_reported_at, reason}` — what SendGrid's signed Event Webhook reported, each time the earliest (`$min`, so a replay writes nothing); **never an open or a click**. Index `(issue_id, status)`. No TTL — the send record, as FR-58 ([growth-observability.md](growth-observability.md#the-newsletter-delivery-per-issue-tags-and-unsubscribes-p5)) |
| `consent_requests` | Remote-session owner-consent capability tokens |
| `used_tokens` | Single-use enrollment tokens' spent uses (1 h TTL): `_id` = the `jti` (`<jti>:anchor` for FR-104's anchor second use), `purpose` = `agent-enroll` · `agent-anchor` · `tunnel-enroll`, `used_at`. Written only by `UsedTokenDao`'s spends (#3328) |
| `growth_exclusions` | FR-102 P1c: the platform admin's explicit exclusion list — `{kind: tenant\|user, id, reason, by, at}`, unique `(kind, id)`. The implicit exclusions (every platform admin, every org an excluded user owns) have no row; `roomler_core::growth::ExclusionSet` folds both into the one set every growth number applies ([growth-observability.md](growth-observability.md)). No TTL |
| `growth_content` | FR-102 P7b (`saas`, its index set in the module): one row per blog post, `_id` = the post's path (`/blog/<slug>/`) — `url`, `title`, `published_at`, `updated_at`, `first_seen_at`, `last_seen_at`, `in_feed`, and `inspection {verdict, coverage_state, indexing_state, page_fetch_state, robots_txt_state, last_crawl_time, google_canonical, inspected_at, attempted_at, error}` from Google's URL Inspection — `inspected_at` the time the verdict was read (absent until one was), `attempted_at` the newest attempt. Read from the site's own Atom feed once a day by the content puller — only an Atom feed changes the list: a 404, a redirect or a page that is not a feed is a failed read; a post that leaves the feed is kept with `in_feed: false`; a failed inspection keeps the last good verdict and its `inspected_at` and records `error`. Read by the host through `roomler_ai_services::dao::growth_content`. Index `(published_at desc)`; no TTL (our own content, no person) ([growth-observability.md](growth-observability.md#search-search-console-bing-and-the-blogs-posts-p7b)) |
| `growth_digests` | FR-102 P1d: one daily digest per closed UTC day, `_id = "YYYY-MM-DD"` — `status` (`computing` → `sent` · `stored` · `failed`), `claimed_at`, `computed_at`, `sent_at`, `attempts`, `error`, `recipients` (a **count**, never the addresses), `excluded {users, tenants}`, `sections` (the typed sections, serialised whole). The unique `_id` is the once-only claim: the insert decides which pod computes and mails. **25-month TTL** on `computed_at` |
| `growth_daily` | FR-102 P3: the frozen daily totals — one row per `(source, metric, dims, day)`, `_id = "<source>:<metric>:<k=v,…>:<day>"` (since P6 every part percent-escapes `%` `,` `=` `:`, so a client-chosen value cannot forge another row's id), `{day: "YYYY-MM-DD", source, metric, dims, value}`. `install:fetch` with `dims {asset, client, os}` from the fleet module's fetch counters, upserted with `$inc` — **never a User-Agent, never an IP**, and never the updater's own checks; since **P3c** `client` is `internal` for a fetch from the operator's internal networks (`growth.internal_networks`, matched in memory against the limiter's client address, which is then dropped), in place of its class; **P3b**: `install:wizard_step` with `dims {step, outcome, os}`, the value the number of **distinct** opted-in wizard runs that ended that step with that outcome that day, written with `$set` by the host's nightly freeze from `setup_diagnostics` (the last three closed days, idempotent; a day with no runs holds no rows) and never rewritten once past that window, so the counts outlive the 90-day rows. **P6**: `source: purestat`, written by the `saas` puller with `$set` (idempotent; write-then-prune per pulled day) — `dims.by` `site` · `campaign` (the normalised key `source`/`medium`/`campaign`/`content`) · `path`, metrics `visitors` `visits` `pageviews` `reads` `goal.<name>`; zeros are not stored, and a day older than 7 days is frozen, never rewritten. **P4**: `quota:collision` with `dims {tenant, limit}` — a plan-limit collision per org, limit and UTC day (`$inc`, from `roomler_core::quota`; refused or let through in `warn`), which **goes with the org** (`purge_tenant` takes every row with a `tenant` dimension); and `source: billing` — the monthly billed totals frozen from `billing_events` (`day` the month's first day, `dims {currency, period: month}`, metrics `mrr_cents` `paying_orgs` `new_cents` `new_orgs` `expansion_cents` `contraction_cents` `churned_cents` `churned_orgs` `net_new_cents` `invoices_paid` `billed_cents`; `$set` by the nightly freeze, no org, rewritten only by the operator's backfill). **P7a**: `source: github` — the `saas` GitHub puller's cumulative snapshot of each closed UTC day (`dims.by` `repo` with `stars` `forks` `watchers` `downloads` (the product's releases, their `.asc`/`.sha256` sidecars left out) `helper_downloads` (the vendored builds and caches CI downloads); `release` (with `kind: product|helper`) and `flavour` (product assets) with `downloads`; `dims.repo` always), `$set` and never rewritten after its 01:00–07:00 window, differenced by the readers (a missing snapshot makes every delta across it null); and with a token `source: github_traffic` — `by: traffic` views / clones per day (13 closed days re-pulled, then frozen) and `by: referrer` GitHub's 14-day ranking under the day it was read after. **P7b**: `source: search_console` — Google's FINAL days only (Pacific-time dates), `by` `site` · `page` · `query` · `page_query` with `clicks`, `impressions` and `position_x100` (the position weighted by impressions ×100; CTR is derived, not stored); `source: bing` — Bing's daily site `clicks` / `impressions`; `source: bing_weekly` — Bing's weekly buckets per `query` and `page` with `clicks`, `impressions`, `avg_impression_position_x10`, `avg_click_position_x10`, under the bucket's date. Index `(source, metric, day)`; no TTL (aggregates about the product, no person) ([growth-observability.md](growth-observability.md)) |
| `growth_keys` | FR-102 P8 (D12): the growth surface's machine keys — `{kind: ingest \| read, label, prefix, hash, created_by, created_at, revoked_at, last_used_at}`. **Only `hex(SHA-256(key))` and a display prefix (`rgi_AbCd1234` / `rgr_…`) are stored**; the key itself is answered once, at mint. An `ingest` key opens `POST /api/admin/growth/ingest/{posts,snapshots}` and nothing else; a `read` key (P10) opens the `GET /api/admin/growth/*` views and nothing else — never a write, never `/keys` or `/exclusions`; revocation is a timestamp. Unique `hash`, index `(kind, created_at)`; no TTL ([growth-observability.md](growth-observability.md)) |
| `growth_weekly` | FR-102 P10: one weekly roll-up per closed ISO week, `_id = "YYYY-Www"` — the daily digest's row shape (`status`, `claimed_at`, `computed_at`, `sent_at`, `attempts`, `error`, `recipients` as a **count**, `excluded`, `sections`) and the same once-only claim, in a collection of its own so the daily store's "latest" never meets a week. `sections` = the week's headline against the weeks before, and the funnel, cohorts, campaigns, channels, newsletter and alerts reports computed for that week. **25-month TTL** on `computed_at` ([growth-observability.md](growth-observability.md#the-read-key-the-weekly-roll-up-and-alerts-p10)) |
| `session_feedback` | FR-102 P9b (`remote`): a person's rating of one remote session, asked by the viewer after a session of 30 s or more — `{session_id, tenant_id, user_id, agent_id, rating: up \| down, reasons: [codes], ts}`; `reasons` from the fixed vocabulary `lag` · `picture` · `input` · `could_not_connect` · `other`, **no text field**; `user_id` from the authenticated request, `agent_id` denormalised from the session row, `ts` the server's clock. Written only by `POST /api/tenant/{tid}/session/{sid}/feedback` from the session's controller or a watcher, never before 30 s after the request, the empty 404 while `ROOMLER__GROWTH__FEEDBACK=false`. Indexes: **unique `(session_id, user_id)`** (one rating per session **per person** — a rating is one person's experience, so the controller and each watcher rate once each; the arbiter between two posts by one person), `(tenant_id, ts)`, `(user_id)`; **25-month TTL** on `ts`; `SessionFeedbackDao::purge_user` takes a person's rows with the account ([growth-observability.md](growth-observability.md#the-post-session-rating-p9b)) |
| `touch_presets` | FR-111 P4a (`remote`): an org's on-screen control presets — `{tenant_id, name, controls, created_by, updated_by, created_at, updated_at}`, where `controls` is the viewer's own `TouchPreset` list (rows of buttons, d-pads, sticks; a button's action is `keys`, `mouse` or a `macro` of press / release / tap steps with waits). Read by any member, written with `MANAGE_TENANT` through `TouchPresetRequest::validate` (keys only on the keyboard page, bounded counts, sizes and waits, labels as text). Index: **unique `(tenant_id, name)`**, which also serves the name-ordered listing. Deleted, not tombstoned: nothing holds a preset's id but a browser's remembered choice, which falls back to off ([touch-controls.md](touch-controls.md#the-orgs-presets-p4)) |
| `growth_quality_daily` | FR-102 P9a: remote-desktop quality per UTC day, scope and agent version, `_id = "{day}:{scope}:{agent_version}"` — `scope` (`external` = the exclusion set applied, `all` = nothing excluded; both frozen, with the set as it stood at the freeze), `agent_version` (a release, `unknown`, or `*` for every version), `sessions {requested, reached_active, not_reached, pending, by_end_reason [{reached_active, reason, count}], duration_ms, peak_fps, avg_rtt_ms, by_carrier [{carrier, reached_active, duration_ms, peak_fps, avg_rtt_ms}]}` (each a `Dist {n, p50, p90, edges, hist}` — the day's exact nearest-rank percentiles plus a histogram over fixed edges so a window can be pooled; `by_carrier` is P9c, the Active sessions by the carrier they rode, a day frozen before P9c having none), `ttff {dist, hidden, later_attempts, outcomes}` (FR-22's time to first frame over foreground first-attempt paints, **present only when every `agent_logs` record of the day still existed at the freeze**), `crashes` (by the payload's `agentVersion`), `device_days` (`stats_machine_1d.online_minutes > 0`), `computed_at`. An absent part is **not measured**, never 0. Written whole by the host's nightly freeze under the org-day fold's claim (the last 3 closed days; 28 on a first fill) and by `POST …/growth/quality/backfill`; replace-then-prune per `(day, scope)`. Index `(scope, day)`; **no TTL** — counts and percentiles about the product, no org, no device, no person ([growth-observability.md](growth-observability.md#remote-desktop-quality-from-what-is-recorded-p9a)) |
| `growth_alerts` | FR-102 P10: one row per time a rule fired — `{rule, key, fired_at, cleared_at, detail, mailed_on}`. `cleared_at` is an explicit **`null` while open** (never absent): the **partial unique index on `(rule, key)` where `cleared_at` is `$type: "null"`** is the fire's arbiter across pods — at most one open row per rule and key, a recurrence after a clear a new row. `detail` holds days, counts and source names, never a person; `mailed_on` is the UTC day of the one mail (a compare-and-set, at most once per rule and key per day). **90-day TTL** on `fired_at` ([growth-observability.md](growth-observability.md#alerts)) |
| `growth_posts` | FR-102 P8: one row per social post the promotion pipeline pushed — `{platform, platform_id, account, format, url, published_at, key {source, medium, campaign, content}, cost_cents, created_at, updated_at}`; the key normalised as a sign-up's attribution is. **Never the post's text** — the ingest refuses any field that looks like copy. Written by the `saas` ingest route through the core DAO, read by the host's Channels and Campaigns views. Unique `(platform, platform_id)` (a re-push updates), index `published_at`; no TTL (our own content, no person) |
| `growth_post_snapshots` | FR-102 P8: a post's metrics at `T+1d` · `T+7d` · `T+28d` — `{platform, platform_id, snapshot, taken_at, metrics {raw name: number}, received_at}`, the platform's own metric names kept verbatim. Unique `(platform, platform_id, snapshot)` and **written once** (`$setOnInsert`): a snapshot pushed twice is stored once (AC18). No TTL |
| `growth_pulls` | FR-102 P6: one row per `(source, UTC day)` a puller attempted, `_id = "<source>:<YYYY-MM-DD>"` — `status` (`ok` once a pull succeeded, and it stays `ok` through a later failure; `failed` while none has), `pulled_at`, `attempted_at`, `attempts`, `rows`, `error` (a short reason, never a credential), `missing_goal`, `truncated`. What lets a reader of `growth_daily` tell **not pulled** (no row) or **failed** from a pulled zero. Written by the `saas` purestat puller, read by the Campaigns table's pull summary. **P4**: `billing:YYYY-MM-01` marks a month's billed totals frozen (the host's nightly freeze), and `billing_backfill:YYYY-MM-DD` a run of the operator's Stripe backfill (`rows` = invoices recorded) — what tells "billed since the webhook was wired" from "billed, history included". **P7a**: `github:YYYY-MM-DD` (the closed day's snapshot, `truncated` when the release list hit its 10-page bound) and `github_traffic:YYYY-MM-DD` (with a token), written by the `saas` GitHub puller and read by `growth::github` — only an `ok` day is a snapshot. **P7b**: `search_console:YYYY-MM-DD` for each FINAL day pulled (a day Google has not settled has no row: pending, never 0), `content:YYYY-MM-DD` and `url_inspection:YYYY-MM-DD` for the day's read of the blog's feed and its inspections, and `bing:YYYY-MM-DD` for a cycle's read of Bing (under the day it followed). Index `(source, day)`; no TTL, like the rows it describes |
| `growth_org_daily` | FR-102 P2: one row per org per UTC day with any activity, `_id = "{tenant_hex}:{YYYY-MM-DD}"` — the day's `rc_sessions` / `rc_session_minutes` / `rc_controllers`, `calls` / `call_participant_minutes`, `tunnel_flows`, `ssh_sessions`, `exec_runs`, `devices_online`, `members_active`, and `value` (bool) + `value_kinds`. Folded whole by a singleton nightly host job (recompute-last-3-closed-days, replace-then-prune per day); it **outlives the 90-day audit rows** it was computed from, which is why it exists. Indexes `(tenant_id, day)` and `(day)`. Bounded by a **25-month TTL** on `day_start`; `roomler_core::growth::purge_tenant` is the one call an org deletion must make to take an org's rows (and its `growth_daily` rows) with it, but **no org hard-delete path exists yet** (orgs are only archived, reversibly), so the TTL is what bounds it for now ([growth-observability.md](growth-observability.md)) |

### A room's `member_count` is its member rows (#4409)

`rooms.member_count` is the number of the room's `room_members` rows: the rows
`RoomDao::list_members` reads (`crates/services/src/dao/room.rs:544`) and the member route
answers as its `total` (`crates/modules/chat/src/room.rs:440`, `:484`). The code that
writes a row moves the count in the same call, and nothing else writes it:

| Writer | The row | The count |
|---|---|---|
| `new_room`, the constructor (`crates/services/src/dao/room.rs:107`) | none yet | stored **0** |
| `RoomDao::create`'s join of the creator (`:173-174`) | inserted | +1 |
| `RoomDao::join` (`:485-489`) | inserted | +1 |
| `RoomDao::join_participant`, the first call join of someone with no row (`:880-883`, through `bump_participant_count` `:894-899`) | inserted | +1, with `participant_count` |
| `RoomDao::leave` (`:509-525`): a leave, and every row of an org membership that ends (`crates/modules/chat/src/membership.rs:70-87`) | deleted | −1 |
| `RoomDao::cascade_delete` (`:362-364`) | all deleted | the room is deleted with them |

Until #4409 the constructor stored 1 and the creator's join added another, so every room
made before the fix read one member ahead of its rows.

**The repair.** `MemberCountRepair` (`crates/services/src/dao/room_member_count.rs`) sets
each room's count back to its rows, in sweeps over every room, each made of bounded passes
(`pass`, `:125`). The count **converges without a boot** (#4609): chat runs passes on two
clocks, neither leader-gated.

- At every boot of every pod, the startup job `room-member-count`
  (`crates/modules/chat/src/lib.rs:213`, `crates/modules/chat/src/member_count.rs:45`) runs
  one pass, on the boot path before the listener binds (`crates/api/src/main.rs:263`,
  `:350`). It goes on with a sweep under way, or begins one at the first room.
- On every pod, the periodic job `room-member-count-sweep`
  (`crates/modules/chat/src/lib.rs:217`, `crates/modules/chat/src/member_count.rs:53`) asks
  every 10 minutes whether a pass is due (`due`,
  `crates/services/src/dao/room_member_count.rs:208`): a sweep is under way, or the last one
  finished 24 h ago or more (`TICK`, `RESWEEP`, `:87-89`). So a sweep that a pass's cap or
  budget stopped finishes without waiting for a deploy, and a count a lost join or leave left
  off its rows is set right within a day, boots or not. The host runs it on `PeriodicJobs`,
  as it runs the message count's sweep [below](#a-rooms-message_count-is-its-live-messages-4448).

Once the stored counts are right a pass reads and changes nothing.

| What a pass holds | How |
|---|---|
| Reads are bounded, on the primary | rooms in `_id` order, 500 at a time, with a projection of `_id` and `member_count`; one `$group` on `room_members` per batch. All three reads (the rooms, the `$group`, the cursor) go to the primary whatever the connection string prefers (`on_the_primary`, `crates/services/src/dao/room_member_count.rs:298`): the order below holds only on one member, and with a `readPreference` naming a secondary in a replica set the rows could come from a member that has not yet applied a join, so a right count would be written one behind |
| A join or a leave is never lost | the rows are counted **after** the batch's counts are read; each write is an `update_many` per pair of (count read, rows), filtered on `member_count` still the count read (`crates/services/src/dao/room_member_count.rs:227`), so a count that moved fails the compare and waits for the next pass (`skipped`) |
| It writes nothing else | only `member_count`, only where it differs from the rows, on the raw collection (no `updated_at` stamp) |
| A pass is bounded | at most 20,000 rooms, and no new batch after 10 s (`crates/services/src/dao/room_member_count.rs:78-82`); a pass that stops early keeps the last room of its last finished batch as `after` in `locks` `room_member_count` (a sweep under way), the next pass begins after it, and the pass that reaches the last room removes `after` and stamps `swept_at` (`keep_cursor`, `:268`) |
| One line a pass | `room member counts: a pass` with `job` (`room-member-count` at boot, `room-member-count-sweep` on a tick), `rooms_read`, `changed`, `skipped`, `more`, `ms` (`crates/modules/chat/src/member_count.rs:67`); a tick with no pass due logs at debug only |

Measured on 20,000 rooms in a local MongoDB 7.0, over three runs: rooms one ahead, 0.05 to
0.07 ms a room (1.1 to 1.3 s a pass); the worst shape, every room its own (count read, rows)
pair and so one write a room, 0.9 to 1.3 ms a room, so the 10 s bound stops a pass after
8,000 to 11,000 rooms.

It is **not leader-gated** (`crates/core/src/job.rs:38-46`). Every write compares the
count it read, so a pass is right beside a live pod's joins and leaves and beside a second
pass. And in a roll the first pod to boot holds the 120 s lease while the other pod still
runs the old code and makes rooms one ahead; the second pod boots inside that lease, so a
gated job would skip there and leave those rooms until some later boot. Ungated, the last
pod to boot passes after the old code is gone.

### A room's `message_count` is its live messages (#4448)

`rooms.message_count` is the number of the room's live messages: the `messages` documents
with its `room_id` that match `deleted_at: null`, the predicate every reader of `messages`
uses (null, or no such field: a message stored before the field existed is live). A post,
a quote and a thread reply each count one. The org dashboard sums the field over the org's
room list, and Explore shows it as "N messages". Until #4448 nothing wrote it, so every room
read 0.

**One writer.** `MessageDao` is the only code that writes `messages`
(`crates/services/src/dao/message.rs:18`), and it moves the count in the same call:

| Writer | The message | The count |
|---|---|---|
| `new_room`, the constructor (`crates/services/src/dao/room.rs:108`) | none yet | stored **0** |
| `MessageDao::create_with_attachments` (`crates/services/src/dao/message.rs:79`, `:136`), which `create` and the post route call | inserted | +1 |
| `MessageDao::soft_delete_in_room` (`:173`, `:192`), the delete route's | `deleted_at` set, if it matched a live message of that room | −1, only when it matched, and never below 0 (`:205`): the field is a `u64`, and a stored −1 would fail every read of the org's room list |
| `RoomDao::cascade_delete` (`crates/services/src/dao/room.rs:348-353`) | all deleted | the room is deleted with them |

A second delete of the same message matches nothing, answers 404 and moves nothing. A
failed `$inc` is logged at warn and does not fail the post: the message is written, and the
next sweep sets the count. `MessageDao`'s collection handle is private, and the api
crate's unit test `message_writer_guard` (`crates/api/src/message_writer_guard.rs:30`, run in
every PR's unit lane) fails on any file under `crates/` or `agents/` that names the
collection outside the readers it lists, each with its reason, so the next writer cannot
skip the count by accident.

**The sweep.** `MessageCountRepair` (`crates/services/src/dao/room_message_count.rs`) sets
each room's count back to its live messages, in sweeps over every room, each made of
bounded passes. Chat drives it on two clocks:

```mermaid
flowchart LR
    B["a pod boots<br/>room-message-count (startup, ungated)"] --> N["begin a sweep at the first room"]
    N --> P["one pass"]
    T["every 10 min, every pod<br/>room-message-count-sweep (periodic, ungated)"] --> D{"due?<br/>a sweep under way, or the last<br/>one finished 24 h ago or more"}
    D -- no --> X["nothing"]
    D -- yes --> P
    P --> M{"stopped at its cap<br/>or its budget?"}
    M -- yes --> C["locks.room_message_count.after = last room finished"]
    M -- no --> F["after removed, swept_at = now"]
```

- At every boot of every pod, the startup job `room-message-count`
  (`crates/modules/chat/src/lib.rs:226`, `crates/modules/chat/src/message_count.rs:38`)
  begins a new sweep and runs one pass. A roll's last pod to boot begins a sweep after the
  last process of the old code is gone, so it also counts what a pod of the old code wrote
  with no count beside it. It is not leader-gated, on the member count's grounds above.
- On every pod, the periodic job `room-message-count-sweep` (`crates/modules/chat/src/lib.rs:230`,
  `crates/modules/chat/src/message_count.rs:48`) asks every 10 minutes whether a pass is due
  (`due`, `crates/services/src/dao/room_message_count.rs:189`). So a sweep a pass's budget
  stopped finishes without waiting for a deploy, and a count a lost `$inc` left wrong is set
  right within a day, boots or not. The host runs it on `PeriodicJobs`
  ([modular-monolith.md](modular-monolith.md)).

| What a pass holds | How |
|---|---|
| Reads are bounded, on the primary | rooms in `_id` order, 100 at a time, with a projection of `_id` and `message_count`; one `$group` per batch over the batch's live messages (`live_pipeline`, `crates/services/src/dao/room_message_count.rs:95`), hinted on the index `room_id_1_deleted_at_1` (`:91`, `:334`; declared in chat's `index_plan`, `crates/modules/chat/src/lib.rs:291`). A missing `deleted_at` and a null one are both keyed null, so it examines one index key per live message of the batch's rooms and none of a deleted message, whatever the size of `messages`. Every read goes to the primary, as the member count's do |
| A post or a delete is never lost | the live messages are counted **after** the batch's counts are read, and each write is filtered on `message_count` still the count read (`set_if`, `:314`): a count that moved fails the compare and waits for the next pass (`skipped`) |
| It writes nothing else | only `message_count`, only where it differs from the live messages |
| A pass is bounded | at most 20,000 rooms, and no new batch after 5 s (`:78-82`) |
| The cursor never goes back, and no room is skipped | a pass moves `locks` `room_message_count` only on a compare with where the sweep stood when it began (`move_sweep`, `:347`). Two passes that began at the same place may repeat a batch, but only the first moves the cursor, and a boot's new sweep is never undone by a pass already under way |
| One line a pass | `room message counts: a pass` at info with `job`, `rooms_read`, `changed`, `skipped`, `more`, `cursor_moved`, `ms`; a pass that set any count logs `… corrected stored counts (a writer missed messages)` at **warn**, with `changed` (rooms), `raised` and `lowered` (by how much, summed) (`crates/modules/chat/src/message_count.rs:61`). In steady state `changed` is 0: a warn after the first sweep means a writer was missed, or a post raced the pass's write |

What a pass cannot see is a post or a delete half done at the moment of its write: the
message written or deleted and counted, its count not yet moved. That room ends one off, and
the next sweep sets it right (that is the one warn a healthy deployment can show).

**The index, on a roll.** The new index is built by the boot's index ensure, which the pod
awaits before it serves (`crates/api/src/main.rs:226`); a failed build stops the boot. On a
deployment with a large `messages` collection, the first pod of the roll serves only once the
build has scanned the collection (MongoDB's hybrid build takes no lasting collection lock, so
the other pod keeps serving); the second pod finds it built. Each message write maintains one
more key.

## Fleet: agents, remote desktop, tunnels, overlay

```mermaid
erDiagram
    tenants ||--o{ agents : enrolls
    agents ||--o{ remote_sessions : serves
    remote_sessions ||--o{ remote_audit : logs
    remote_sessions ||--o{ recording_activity : "device claims (FR-85)"
    remote_sessions ||--o{ transfer_activity : "device claims (FR-101)"
    remote_sessions ||--o{ privacy_activity : "device claims (FR-99)"
    agents ||--o{ agent_crashes : reports
    agents ||--o{ agent_logs : uploads
    agents ||--o{ exec_audit : "exec attempts"
    agents ||--o{ key_rotation_audit : "overlay-key rotation orders (FR-40)"
    agents ||--o{ token_rotation_audit : "agent-token rotations (FR-155)"
    tenants ||--o{ keep_busy_events : "keep-busy history, permanent (FR-92)"
    agents ||--o{ keep_busy_events : "on / off, as the device reported"
    tenants ||--o{ tunnel_clients : enrolls
    tenants ||--o{ tunnel_policies : "default-deny ACL"
    tunnel_clients ||--o{ tunnel_audit : "flow log"
    agents ||--o{ tunnel_audit : "exit side"
    agents ||--o{ tunnel_sessions : "kept tunnel sessions, either half (FR-158)"
    tenants ||--|| overlay_networks : "one mesh (IPAM)"
    overlay_networks ||--o{ overlay_nodes : leases
    agents ||--o| overlay_nodes : "joins as"
    tunnel_clients ||--o| overlay_nodes : "joins as"
    tenants ||--o{ overlay_policies : "L3 ACL"
    overlay_blocks ||--o{ overlay_networks : "carves blocks (global)"
```

| Collection | Purpose · key fields / indexes |
|---|---|
| `agents` | One row per enrolled machine: name, os, the version its daemon reported, caps (codecs/transports/rpc), exec policy, status. **Unique `(tenant_id, machine_id)`** — re-enrollment reuses the row. A **live** row keeps everything; a **removed** row comes back as a new device (#3627): the document is **replaced** with what a new enrollment writes (`AgentDao::revive`), keeping only `_id`, `tenant_id`, `machine_id`, `created_at`, `enrolled_by`, `token_gen`, `desired_config.revision` and a `quarantined` status, and the owner becomes the reviving token's subject ([device-credentials.md](device-credentials.md#a-revived-device-starts-from-a-new-devices-settings-3627)). A live row with `token_gen` above 0 came back from a removal made since FR-103, or rotated its token. FR-155 adds `token_rotation {gen, key_sha256, at}`, the device's last token rotation: the generation it made, the sha256 of the rotation key (never the key) and when. It is absent on a row that never rotated and on a revived one, and a rotation advances `token_gen` (`AgentDao::rotate_token`, [api.md](api.md#public-routes-no-user-jwt)). FR-155 P1e adds `token_rotation.settled_at`: when the work the rotation's commit started reached its end, written last by that work (`AgentDao::mark_rotation_settled`, only while the record is that rotation's), and what an answer asked again on another pod waits for. A rotation's record is written without it. FR-102 P3 adds `install {method, scope, run?}` — how the device was installed, as its enroll said (`wizard` · `script-sh` · `script-ps1` · `msi` · `deb` · `pkg` · `manual` · `container` · `other`; `unknown` when the agent predates the field); written when the row is created or revived, refreshed by a re-enroll of a live row only when that request says, absent on rows from before P3. #3565: `agent_version` is the daemon's own, written only by its hello (`AgentDao::update_hello`) and never by an enrollment, so a new or revived row has none until its daemon first connects (the field is absent; the API sends `""`, shown as "not reported yet"), and a re-enroll of a live row leaves it as it was. `enrolling_program {name, version}` is the program the latest enrollment named and the version it was built as (`roomlerd` · `roomler-setup` · `roomler-desktop`; `other` for a name the server does not know; `unknown` with the request's `agent_version` for an enroller from before the field), written by every enrollment and absent on rows whose latest enrollment came before #3565. It says how the device was enrolled: it is neither the device's version nor `enrolled_by`, the person ([api.md](api.md#authentication)). FR-40 adds three records of different trust: `overlay_identity` (the public key + epoch the device last **joined** with, server-verified, stamped on every join), `key_rotation` (the standing order, with `public_key_before`; since FR-40 P2 an order the SERVER placed for a device that presented a retired key carries `trigger: key_retired` and the zero `requested_by`) and `key_rotation_report` (the device's **claim**; a later refusal never overwrites a `rotated` claim for the same order) — see [overlay-key-rotation.md](overlay-key-rotation.md). FR-100 P1a adds `peer_auth_key`: the public half of the device key this enrollment holds (an uncompressed P-256 point, standard base64; one key per enrollment, kept by the device in `peer-auth/<tenant>.json` beside its config). It is written from **every** hello, and empty when the hello carries none or a malformed one. It is a hint for a browser's first pin, never an authority; the API derives `peer_auth_fingerprint` from it ([FR-100](fr/FR-100-controller-identity.md) §3a). FR-55 P4 adds two of the device's **claims**: `power {policy, on_ac?, held}`, its power posture from the last heartbeat (unset when an agent stops sending it, so a rollback reads unknown, never `never`), and `sleep {at, power}`, written by `rc:agent.sleeping` only where `conn_id` matches the connection that said hello, and unset by the next hello. The API shows `sleep` only on a device that is not online ([power.md](power.md) §3.3) |
| `remote_sessions` | Remote-desktop sessions: agent, controller user, state machine, stats. **FR-102 P9c**: `carrier` — the path the session rode (`direct` · `turn` · `turn_local` · `overlay_direct` · `overlay_turn` · `derp` · `org_relay` · `unknown`), recorded by the agent once the session reached Active and written by the live stats merge **beside** `stats` (so `mark_ended`'s whole-`stats` write cannot reset it); **absent is unknown, never direct**. **FR-132 P1**: `stats.decode_errors`, the viewer's decode errors in the session as the agent counted them, written only by a sample that counted them; **absent is not counted, never zero** (an older viewer or agent, or a session that never decoded in a worker). **FR-132 P1d**: `video`, what the session's video ran on (`encoder`, `capture`, `input_path`, `input_reason`), the agent's newest reading, written by the live stats merge **beside** `stats` as `carrier` is; **absent is not reported, never CPU** (an older agent, a session shorter than the pump's first heartbeat, a follower on a shared pipeline, or a pump with no input form). **FR-135 R0** adds the session's media summary to the same reading: `chroma` (with `encoder`, the cell), `moving_s` and `sparse_s` (seconds of windows capturing 5 or more real frames a second, and the rest), `frames_encoded`, `frames_keepalive`, `followers` (the most at once) and `first_frame_ms`; each **absent until the pump has folded a window, never zero**, and each bounded on receipt ([remote-control.md](remote-control.md) §11.13). **FR-135 R0c** adds the viewer's two counts, `frames_painted` and `freezes` (since #3875, gaps between two painted frames that run more than 200 ms past the host's own longest pause in framing between them), as its decode worker reported them through the agent; each **absent until a viewer that counts reports, never zero**, and bounded like the rest (§11.13.1). FR-101 P3: `transfer_totals`, the last cumulative clipboard tallies the device reported. These sit outside `stats` so that `mark_ended`'s whole-`stats` write cannot reset them; a reset would count everything again. **FR-138**: `stats_at`, the server's time of the last live stats merge, written in the merge's own `$set` while the row is open; `attach_seq`, the session's fencing number, bumped by each claim that resumes it (**absent reads 0** and is never written as 0, so a filter for 0 matches a missing field too); `detached_at` and `resume_by`, set while a session is kept through its device's control-socket loss and cleared by the claim that resumes it; `end_source` (`registration` · `sweep` · `redial` · `backfill`), on a session whose end nobody saw, dated by the row's own last clock, and cleared from a `registration`, `sweep` or `redial` end when the device reports the end itself after its hello; `redial` (D5 = A) is a redial's `replaces` of a session its device's socket left detached. `attach_seq`, `detached_at`, `resume_by` and the `registration`, `sweep` and `redial` sources are written only while the window is on, or (the sweep) for a row a detach marked while it was; `backfill` only by the dead-row close (`POST /api/admin/rc-sessions/close-dead`); a value a newer server writes reads as `unknown`. Two indexes serve the resume's background reads: `{agent_id, phase, created_at}` (the registration read) and `{phase, created_at}` (the sweep and the dead-row close) ([FR-138](fr/FR-138-the-session-outlives-its-control-socket.md) §4.4, [remote-control.md §11.18](remote-control.md#1118-a-session-outlives-its-control-socket-the-servers-half-fr-138-p1b)). **25-month TTL** on `created_at` since 2026-10-17 (`RemoteSession::TTL_SECONDS`; the operator's decision when the privacy policy, which claimed 90 days, was found to disagree with the code, which kept the rows forever; the policy now says 25 months). Controller sessions still outlive the 90-day audit rows, which is why the usage view's `watchers_complete` flag exists. The long-term numbers are frozen in `growth_org_daily` and `growth_quality_daily` |
| `remote_audit` | Per-session audit events (connect, consent, input, terminate). FR-100 P1c: a `session_started` event carries `peer_auth`, what the device concluded about the browser that offered the session (`absent` · `unknown` · `verified` · `mismatch`), as a field an older pod skips; absent from a device without it or with `peer_auth = off`. FR-138: the kinds `session_detached {attach_seq, resume_by}` and `session_resumed {attach_seq}`, written only while the window is on (P1b), and a kind this build does not know reads as `unknown` instead of failing the listing's page. 90 d TTL |
| `recording_activity` | FR-85: what a device **claims** about remote recordings (prompt outcome, started, stopped, refused, downloaded), with name, bytes, duration and reason, never content. Kept only for a session of that device whose grant held `RECORD`; the decision itself is in `remote_audit`. `(tenant_id, agent_id, at desc)`, `(session_id, at)`. 90 d TTL |
| `transfer_activity` | FR-101 P3: the clipboard and file traffic a device **claims** for a remote session. Two kinds of row: a clipboard row per direction per 30 s sample (`count`, `bytes`), and a file row per completed file (`bytes`, `name_sha256`). Never content, never a file name. Kept only for a session of that device, clipboard rows only under `CLIPBOARD`, file rows only under `FILES`; a name hash that is not 64 lowercase hex digits is dropped. `(tenant_id, agent_id, at desc)`, `(session_id, at)`. 90 d TTL |
| `privacy_activity` | FR-99 P1d: what a device **claims** about privacy mode in a remote session: `kind` `on` · `off` · `refused`, with a short `reason` code (`controller`, `session_end`, `disabled_on_device`, `worker_exit`; a refusal names the device gate). Kept only for a session of that device whose grant held `PRIVACY`, the stored row deciding after the session ended (a `worker_exit` comes from the next process); a reason that is not a code (`a-z0-9_`, at most 64) is dropped and the row kept. `(tenant_id, agent_id, at desc)`, `(session_id, at)`. 90 d TTL |
| `consent_requests` | Pending owner-consent decisions (capability token = the auth) |
| `device_pairings` | FR-129 A1 (`fleet`): one row per device pairing an installer started on `POST /api/pair/start` — `device_code_hash` (**unique**; `hex(SHA-256(device_code))` — the code itself is never stored), `user_code` (the 8 typed consonants, **unique among `pending` rows** by a partial index, so a decided pairing frees its code), `status` (`pending` → `approved` → `delivered` · `denied` · `expired`), `machine_name`, `os`, `arch`, `role` (`daemon` · `tunnel`), `halves`, `client`, `client_version`, `start_ip`, `country` (`null` when GeoIP has no answer), `created_at`, `expires_at`, `last_poll_at`, `poll_interval_secs`, `approver_user_id`, `tenant_id`, `decided_at`, `delivered_at`. Every transition is a compare-and-set on `status`; **no token is ever stored** — delivery mints it and hands it out once. TTL on `expires_at` (0 s) only tidies: every reader compares the clock itself ([the spec](fr/FR-129-guided-cross-platform-installer.md#the-pairing-api)) |
| `pairing_audit` | FR-129 A1 (`fleet`): every pairing decision, granted or refused — `action` (`start` · `lookup` · `approve` · `deny` · `deliver` · `expire` · `refuse`), `outcome` (`ok` or `refused:<reason>`), `pairing_id`, `user_id`, `tenant_id`, `client_ip`, `machine_name`, `role`, `at`. Never a device code or a token. `(pairing_id, at)`, `(tenant_id, at)`, `(user_id, at)`. 90 d TTL |
| `agent_crashes` | Crash-report ingest. **30 d TTL** on `reported_at` since 2026-10-17 (FR-102 decision 15, as the privacy policy's §7 says; it was 90 d). The digest's 28-day window, the nightly per-day freeze and the per-device list of the last 50 all fit inside it. The list is read under `MANAGE_AGENTS`, and every string of a report is scrubbed at ingest ([security-baseline.md](security-baseline.md#device-diagnostics-manage_agents-and-a-second-scrub)) |
| `enroll_token_issued` | FR-102 P3: one row per standard enrollment token **minted**, `_id = jti` — `tenant_id`, `issued_by` (an id), `issued_at`, `kind: standard`, and `redeemed_at` + `agent_id` once an enroll spent it (an upsert from the token's claims, so a token minted before the ledger existed is on record too). **The token itself is never stored.** Read by the digest for "issued → redeemed"; the single-use control stays `used_tokens`. 90 d TTL on `issued_at` ([growth-observability.md](growth-observability.md)) |
| `setup_diagnostics` | FR-102 P3b: one row per **step boundary** a setup-wizard run reported, **only when the person ticked the opt-in box** — `{run, step, outcome, elapsed_ms, error_code, os, wizard_version, ts}`: `run` a random 32-hex id the wizard mints per launch (also on `agents.install.run` of the device that run enrolled), `step` and `outcome` (`ok` · `failed` · `cancelled`) and `error_code` from fixed vocabularies (`roomler_ai_remote_control::setup_diagnostics`), `os` the family, `ts` the server's clock. **No IP, no User-Agent, no name, no path, no token** — the handler reads the body and nothing else about the request, and every field is validated or the record is refused. At most 48 rows per `run`. Indexes `(run)` and the TTL on `ts`, which doubles as the range scan. 90 d TTL; the per-day distinct-run counts the host freezes into `growth_daily` (`install:wizard_step`) outlive it ([growth-observability.md](growth-observability.md#the-wizards-opt-in-diagnostics-p3b)) |
| `agent_logs` | Centralized log batches (agent + browser ingest). **7 d TTL** (`created_at_1`), text index on `lines.msg`, and four compound indexes, by their default names: `tenant_id_1_agent_id_1_created_at_-1` (one agent of one org: FR-148's path timeline and path report pin it with `hint`), `tenant_id_1_source_1_created_at_-1` (the path report's other `--tenant` reads), `tenant_id_1_user_id_1_created_at_-1` and `tenant_id_1_session_id_1` (`crates/modules/fleet/src/lib.rs:945-950`). An agent line's `msg` is the event's own text: a field also named `message` stays in `fields` and never replaces it (#3816, `crates/agent-core/src/logs_upload.rs`). Read under `MANAGE_AGENTS`; every string a line carries is scrubbed at ingest ([security-baseline.md](security-baseline.md#device-diagnostics-manage_agents-and-a-second-scrub)) |
| `exec_audit` | Fleet-RPC attempt log — every exec **including refusals**. 90 d TTL |
| `external_rc_audit` | FR-52 (`fleet`): every decision about letting someone from outside an org onto a device, **including refusals**. `action` (`approve` · `rotate_code` · `login` · `session` · `principal`, and an unknown one reads as `other`), `tenant_id`, `agent_id`, `user_id`, `actor` (a name the outsider chose, on their rows), `approved`, `denied` or `login_refused` + `login_detail`, `attempt_id`, `session_id`, and `principal` (the person an admin acted on). The server's record of what it decided, never a record of the session. Indexed by `(tenant_id, at)`, `(agent_id, at)` and `(tenant_id, user_id, at)`. 90 d TTL |
| `external_principals` | FR-52 P5 (`fleet`): one row per person per device, `tenant_id`, `agent_id`, `user_id`, `first_session_at`, `last_session_at`, and while they are barred `revoked_at` + `revoked_by`. **Unique `(agent_id, user_id)`**, which arbitrates two first sessions on two pods. **No TTL**: "first ever" has to outlive the log's 90 days. A session makes the row and no route can, or the list, which joins `users` for a name, would read any account's name to any org admin. `revoked_at` is tested with `$type: "date"`, because letting someone back writes `null` |
| `key_rotation_audit` | FR-40 overlay-key rotation orders — every order **including refusals**: what the **server** decided (`dispatch: pushed`/`queued` or `denied: rate_limited`/`agent_unsupported`), who and when, never what the device did and never any key material. An order the server placed itself (FR-40 P2, a retired key at the join) carries `trigger: key_retired` and the zero `user_id`. `(tenant_id, at)`, `(agent_id, at)`. 90 d TTL |
| `token_rotation_audit` | FR-155 (`fleet`): every decision of `POST /api/agent/self/rotate` — `decision` (`first` · `replay` · `refused` · `rate_limited` · `unsupported` · `hook_failed`, a commit after which a module's hook answered an error, FR-155 P1d), `reason` (a refusal's, the switch that answered 404, or the modules whose hook failed), `client_ip`, `gen_from` (the presented token's generation), `gen_to` (the row's once decided; absent when the row was not read), `tenant_id`, `agent_id`, `at`. Never a token, never a rotation key. A request whose token does not verify names no device and has no row. `(tenant_id, at)`, `(agent_id, at)`. 90 d TTL |
| `keep_busy_events` | FR-92 P7 — the keep-busy history: `kind` (`on` · `off` · `org_denied` · `org_allowed` · `org_default_pattern`), `source` (**`server`** = the server's own decision from the settings route, naming the admin in `actor_user_id`/`actor_name`; **`device`** = a claim derived from two consecutive heartbeat briefs, `actor_name` the brief's `set_by`), `agent_id` (absent on an org row), `agent_name` (denormalised: the row outlives the device), `pattern`, `reason`, `at`. The `ssh_audit` / `ssh_activity` trust split inside one collection. `(tenant_id, at desc)`, `(tenant_id, agent_id, at desc)`. ⚠️ **No TTL — permanent** (operator decision, 2026-10-11); owned by the fleet module — see [keep-busy.md](keep-busy.md) §11 |
| `rc_resume_scope` | [FR-138](fr/FR-138-the-session-outlives-its-control-socket.md) (`fleet`): the orgs and devices a remote session may outlive its device's control socket on, kept by a platform admin through `/api/admin/rc-resume-scope` — `{kind: all \| org \| device, id, note, by, at}`, one row per target, **unique `(kind, id)`** (`all` has no id, so there is one at most). A save that keeps an entry keeps its `by` and `at`. The hub reads it at a device's registration (from P1b, `RcResumeScopeDao::covers`); nothing reads it while `ROOMLER__RC__SESSION_RESUME_SECS` is 0. No TTL: the operator's list |
| `tunnel_clients` | Enrolled `roomler` CLI identities (`owner_user_id`). **Unique `(tenant_id, machine_id)`**, tombstones included: a known machine id revives its row, never inserts a second. [FR-159](fr/FR-159-tunnel-client-identity.md) adds `instance_id`, the id an install keeps on its machine (32 lowercase hex): absent on a row no FR-159 client has claimed, and never cleared, under a **partial-unique `(tenant_id, instance_id)`** on `{instance_id: {$type: "string"}}`, tombstones included too. A row an FR-159 client creates holds its `instance_id` as its `machine_id` as well; a claimed row keeps the `machine_id` it was made with, because its overlay node is keyed by it ([tunnels.md](tunnels.md#how-a-tunnel-client-enrolls-3328-fr-159)) |
| `tunnel_policies` | Default-deny tunnel ACL: subject × target × destination (`dst_host`) |
| `tunnel_audit` | One row per tunnel flow (`tunnel_session_id`). 90 d TTL |
| `tunnel_sessions` | [FR-158](fr/FR-158-tunnel-session-outlives-control-sockets.md) P2 (`network`): one row per tunnel session kept across its devices' control-socket drops, `_id` the session id, inserted when a quic-v1 session opened by a device, both of whose connections hold a tunnel window (`rc.tunnel_resume_secs`), goes live. `tenant_id`, `client {kind, id, conn, pod, attached_at, detached_at}`, `exit {agent_id, conn, pod, attached_at, detached_at}` (`conn` null while that half is away), `owner_user_id`, `transport` (`quic-v1`), `attach_seq` (the fencing number: every write a pod decides carries it), `detached_at` and `resume_by` (absent while whole), `created_at`, `ended_at` (null while open: an open row is `{ended_at: {$type: "null"}}`), `end_reason`, `end_source` (`client` · `exit` · `drop` · `removed` · `claim` · `timer` · `sweep` · `registration`). A claim that resumes the session (P2b) commits with one conditional update from the `attach_seq` it read to the next, matching only an open row whose `resume_by` has not passed: the claimed half's `conn`, `pod` and `attached_at` are set and its `detached_at` cleared; whole on the claiming pod, the row loses `detached_at` and `resume_by` and `expires_at` is the attach plus 30 d; otherwise `resume_by` is lowered to the claim plus the window (set when absent) and `expires_at` is 1 d past it. `(client.id, ended_at, created_at)` and `(exit.agent_id, ended_at, created_at)` serve a removal and the hello's registration read (the open rows naming the device that its hello did not claim, created before its registration), `(ended_at, resume_by)` the sweep. TTL on `expires_at`, always set: the last attach plus 30 d while whole, `resume_by` plus 1 d while a half is away, `ended_at` plus 7 d once ended ([tunnels.md](tunnels.md#a-tunnel-session-outlives-its-control-sockets-for-a-window-fr-158-p2)) |
| `overlay_networks` | **One per tenant** — the mesh IPAM row: CIDR (default carved from `100.64.0.0/10`), monotonic `next_host` cursor + `free_hosts` recycle pool, MagicDNS domain, ACL mode (`off`/`warn`/`enforce`), retired-key mode (`retired_key_mode`, `off`/`warn`/`enforce`, default `off`, FR-40 P2: whether a join or DERP registration presenting a retired key is refused; an unknown stored value reads `off`) |
| `overlay_nodes` | Mesh membership: overlay IP, WG pubkey, advertised + approved routes, exit-node flag. Unique `(tenant_id, machine_id)` and `(tenant_id, network_id, overlay_ip)`; **partial-unique `name`** (MagicDNS) scoped to live rows — nodes are *tombstoned*, not deleted, so a released address/name can be re-issued while history is kept. FR-40 P2 adds `retired_keys[]` — `{public_key, key_epoch, retired_at, reason: rotate\|rejoin}`, every key the node moved away from, public halves only, written by the accepted join that replaced it, the newest 64, kept on tombstones, absent until a key first retires — and two lookup indexes: `(network_id, wg_public_key)` for `wg_key_taken_by_other` and the multikey `(network_id, retired_keys.public_key)` for the retired-key check ([overlay-key-rotation.md](overlay-key-rotation.md#retired-keys)) |
| `overlay_policies` | Overlay L3 ACL rules (compiled into per-node netmaps under `enforce`) |
| `overlay_blocks` | **Global** (not tenant-scoped) registry of disjoint `/22` address blocks for multi-org; slot-unique, freed blocks quarantined. `seq` is the block's position in its network's list (FR-47 P5c growth; absent on pre-P5c rows = 0). Two schemas, chosen by `overlay.multi_block_enabled`: single-block keeps the partial-unique `network_id` (one assigned block per network) and a plain `(network_id, seq)`; multi-block drops both and installs `network_id_1_seq_1_assigned` — `(network_id, seq)` unique over assigned rows, so one block per position (FR-68). The flip is a one-way door: a boot with the flag back off cannot recreate the single-block guard and refuses |

### Parked FR-90 data (FR-137)

FR-90, now parked off master, wrote 22 collections. Its modules gave 21 of them an index set:
`agent_sessions`, `agent_approvals`, `hive_audit`, `hive_policies`, `hive_purges`,
`hive_session_memory`, `brain_facts`, `brain_budgets`, `knowhow_entities`, `knowhow_edges`,
`knowhow_history`, `knowhow_scans`, `knowhow_probes`, and the vault's `vault_secrets`,
`vault_versions`, `vault_audit`, `vault_leases`, `vault_activity`, `vault_approvals`, `vault_roles`
and `vault_policies`. The 22nd, `brain_revs`, had none. They stay in any database that holds them,
and no code reads or writes them. Their schemas are on
[`park/hive-fr90`](https://github.com/gjovanov/roomler-ai/tree/park/hive-fr90).

> [!WARNING]
> **Parked does not mean frozen.** Boot drops no collection and no index: `apply_index_sets`
> (`crates/db/src/indexes.rs:76`) walks only the sets it is given, and the plan's one drop,
> `IndexOp::DropIndexIfPresent` (`:14`), names its index. So the TTL indexes FR-90 built keep
> expiring rows with no code behind them, on up to ten collections: 90 d on `agent_approvals`,
> `hive_audit`, `hive_purges`, `knowhow_scans`, `knowhow_probes`, `vault_audit`, `vault_activity`
> and `vault_approvals`; 7 d past `expires_at` on `vault_leases`; 1 d on `hive_session_memory`.
> Production never mounted the vault, so it holds 13 of the 21, with 48 indexes and six live TTLs.
> Letting them run is the operator's decision (FR-137 D2).

## Observability & analytics

Raw event streams with short TTLs, rolled up hourly/daily by an in-server task
(`$merge` on `_id`, whole-bucket replace).

| Collection | TTL | Purpose |
|---|---|---|
| `stats_relay` · `stats_machine` · `stats_mesh` · `stats_events` · `stats_call` · `stats_call_user` | 7 d | Raw series: relay load (by region), per-machine, mesh edges, platform events, calls, per-user call usage |
| `stats_relay_1h` · `stats_machine_1h` · `stats_call_1h` · `stats_call_user_1h` | 90 d | Hourly rollups |
| `stats_relay_1d` · `stats_machine_1d` · `stats_call_1d` · `stats_call_user_1d` | 730 d | Daily rollups |
| `stats_sockets` | 90 d | FR-162: one document per pod, process and hour, written by the pod itself: for each socket role how many identities peaked at how many sockets, and what the socket budget did or would have done. Counts, and no identity (`crates/core/src/ws/budget_record.rs`) |
| `page_views` | 90 d | SPA route-change beacons (paths normalized server-side) |
| `ws_sessions` | 90 d | WebSocket session bookkeeping |

## Index & retention summary

| Guarantee | Where |
|---|---|
| Unique identity | `users.email`, `users.username`, `tenants.slug`, `(tenant_id, user_id)` membership, `(tenant_id, machine_id)` on `agents`, `tunnel_clients` **and** `overlay_nodes`, partial-unique `(tenant_id, instance_id)` on `tunnel_clients` (FR-159), `(tenant_id, network_id, overlay_ip)`, partial-unique live `overlay_nodes.name`, `overlay_blocks.slot`, partial-unique assigned `overlay_blocks.(network_id, seq)` under the multi-block schema (FR-68), sparse-unique `rooms.meeting_code` |
| Full-text search | `messages.content` · `rooms.{name,purpose,tags}` · `users.{display_name,username}` · `agent_logs.lines.msg` |
| TTL retention | 90 d: `remote_audit`, `recording_activity`, `transfer_activity`, `privacy_activity`, `tunnel_audit`, `exec_audit`, `key_rotation_audit`, `pairing_audit` (FR-129 A1), `enroll_token_issued`, `setup_diagnostics` (from `ts`; FR-102 P3b), `growth_alerts` (from `fired_at`), `page_views`, `ws_sessions`, hourly rollups · 30 d: `agent_crashes` (from `reported_at`; FR-102 decision 15), `stripe_events` (from `processed_at`) · 7 d: `agent_logs`, raw stats · 730 d: `call_sessions`, daily rollups · 25 months: `remote_sessions` (from `created_at`; FR-102 decision 14), `growth_digests`, `growth_weekly`, `growth_org_daily`, `session_feedback` (FR-102 P9b; also with the user) · 1 h: `used_tokens` · on-expiry: `activation_codes`, `background_tasks`, `device_pairings` (FR-129 A1; every reader compares `expires_at` itself), `tunnel_sessions` (FR-158 P2: `expires_at` is always set, 30 d past the last attach while whole, 1 d past `resume_by` while a half is away, 7 d past the end. A session that stays whole for 30 days without one drop loses its row, and at its next drop it takes today's path.) · **never** (permanent, by decision): `keep_busy_events` (FR-92 P7, operator 2026-10-11), `rc_resume_scope` (FR-138, the operator's list), `growth_exclusions`, `growth_daily`, `growth_pulls`, `growth_keys`, `growth_posts`, `growth_post_snapshots`, `growth_quality_daily` (FR-102 P9a), `growth_content` (FR-102 P7b) · kept as the consent and send record, erased on request: `subscribers`, `newsletter_issues`, `newsletter_sends` (with FR-102 P5's delivery status) · **with the org** (no TTL; `purge_tenant` takes them): `billing_events` (FR-102 P4; Stripe is the record), and `growth_daily`'s `quota:collision` rows · parked FR-90's own TTLs keep running with no code ([above](#parked-fr-90-data-fr-137)) |

Two patterns worth knowing when touching this layer:

- **Tombstones over deletes** in `overlay_nodes`: release paths CAS a tombstone
  *first* (the CAS win is the release token), then return the host number to the
  pool, then fan `netmap_delta{removes}` — that order is load-bearing; see the
  address-lease section of [overlay-communication.md](overlay-communication.md).
- **A tombstone answers nothing by default** (#3327). `BaseDao::find_by_id_in_tenant`
  answers live rows only; the tombstone-inclusive `find_any_by_id_in_tenant` is a
  clippy `disallowed-methods` entry (root `clippy.toml`), reached only through a
  DAO's named `find_any_in_tenant` that says why. `agents`, `tunnel_clients`,
  `tunnel_policies` and `overlay_policies` each offer `find_live_in_tenant` and
  `find_any_in_tenant`, and no un-suffixed lookup, so every call site answers "may
  this be a removed row?" A query says `deleted_at: null` (null or absent, the same
  as the listings); `{$type: "null"}` is the spelling for a partial unique index,
  and in a query it would 404 a live row whose field is absent. A soft delete
  matches a live row only, so the first removal time stays. Which readers keep the
  tombstone, and why:
  [security-baseline.md](security-baseline.md#a-removed-thing-answers-nothing-1821-1829).
- **Hand-built updates must name every field** — the DAO layer builds `doc!{}`
  updates explicitly, so adding a model field means adding it to the DAO update or
  it silently never persists.
