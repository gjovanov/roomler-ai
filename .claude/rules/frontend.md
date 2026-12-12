---
paths:
  - "ui/src/**"
  - "ui/vite.config.ts"
  - "ui/package.json"
---

# Frontend conventions — the web UI

<!-- Moved from CLAUDE.md on 2026-12-10 (verbatim then; re-worded on 2026-12-12 into one rule a bullet, no rule changed), when that file became an index of about 60 lines
     that every session and every subagent reads. CLAUDE.md keeps a row that points here. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules), never on a search and never
     for a file outside the folder the session started in. Keep it under 40,000 characters: from
     Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like this one are
     stripped before the model sees the file. -->

## Frontend Conventions

- Plugin order i18n → vuetify → pinia → router; Pinia setup stores; TipTap v3 for rich text; mediasoup-client for WebRTC.
- `ui/src/api/client.ts` injects the auth token; Vite proxies `/api` + `/ws` to `:5001`.
- The SPA gates on `/api/capabilities` and fails OPEN until the server answers, since the server enforces every action anyway.
- Layout, store map, responsive padding: `docs/ui.md`.
