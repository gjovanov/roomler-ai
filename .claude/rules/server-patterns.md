---
paths:
  - "crates/api/**"
  - "crates/core/**"
  - "crates/modules/**"
  - "crates/services/**"
  - "crates/db/**"
  - "crates/config/**"
  - "crates/remote_control/src/models.rs"
---

# Server patterns — tenancy, auth, routes and DB models

<!-- Moved from CLAUDE.md on 2026-12-10 (verbatim then; re-worded on 2026-12-12 into one rule a bullet, no rule changed), when that file became an index of about 60 lines
     that every session and every subagent reads. CLAUDE.md keeps the `is_member(tid)` line and a row that points here. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules), never on a search and never
     for a file outside the folder the session started in. Keep it under 40,000 characters: from
     Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like this one are
     stripped before the model sees the file. -->

## Multi-Tenancy

- All data is scoped by `tenant_id`. Routes nest `/api/tenant/{tenant_id}/room/{room_id}/message/...`; `tenant_members` tracks user↔tenant membership, `room_members` room membership.
- ⚠️ **`is_member(tid)` is not an authorization check for anything keyed by id.** See Security Baseline.

## Auth Pattern

- JWT (jsonwebtoken 9) + Argon2. Access token 7 d, refresh 30 d, configurable via `ROOMLER__JWT__*` (`SECRET`, `ISSUER`). OAuth via Google, Facebook, GitHub, LinkedIn, Microsoft.
- Four `TokenType`s share one secret: `Access`/`Refresh` (users), `Enrollment` (single-use, 10 min, bootstraps an agent) and `Agent` (long-lived, on the agent WS).
- ⚠️ Audience checks are load-bearing: `verify_agent_token` rejects a user JWT and vice versa (`crates/services/src/auth/mod.rs::tests`).
- **`/ws` multiplexes roles.** `role=agent` validates the agent audience; no `role` (or `role=user`) takes the user flow. `/ws` and `/derp` take an optional `tid=<tenant-hex>` that the LB hashes on. Agent and tunnel tokens must match their `tenant_id` claim, users must be members (403 otherwise), and an absent `tid` (a legacy client) is accepted.

## Route Pattern

```rust
let room_routes = Router::new()
    .route("/", get(routes::room::list))
    .route("/", post(routes::room::create))
    .route("/{room_id}", get(routes::room::get));

Router::new()
    .nest("/api/tenant/{tenant_id}/room", room_routes)
    .with_state(state)
```

Full route inventory: `docs/api.md`.

## DB Model Pattern

- MongoDB native driver, BSON documents, no ORM. Models live in `crates/db/src/models/`, except the three remote-control entities in `crates/remote_control/src/models.rs`. Every collection, index, TTL and ER diagram: `docs/data-model.md`.
- A module's indexes belong in the module's `index_plan`, never in `crates/db/src/indexes.rs`.
- ⚠️ The unique composite index on `agents.{tenant_id, machine_id}` makes re-enrolling a known machine reuse its row.
- ⚠️ Tombstoned rows use `index_unique_partial(..., {deleted_at: {$type: "null"}})`. Use `$type`, not `{deleted_at: null}`, which also matches absent.
