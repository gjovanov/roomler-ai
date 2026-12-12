# Deployment

Deploying the Roomler server and its supporting infrastructure. The native fleet
(agents, CLI, wizard) is *not* part of the server image — it ships through GitHub
Releases and the server's installer proxies ([installation.md](installation.md)).
*As of 0.3.0-rc.381.*

## Topology

```mermaid
flowchart TB
    LB["front reverse proxy / LB<br/>TLS · consistent-hash on tenant id"]
    subgraph pod["API pod (1..N replicas)"]
        NG["nginx — SPA files ·<br/>/api /ws /derp proxy · security headers"]
        BIN["roomler-ai-api (Rust)<br/>REST · WS · mediasoup workers"]
    end
    MONGO[("MongoDB")]
    REDIS[("Redis — pub/sub fan-out<br/>+ online registry")]
    MINIO[("MinIO / S3")]
    COTURN["coturn (TURN/STUN)"]
    DERP["derp-relay PoPs<br/>(standalone, DB-free, per region)"]

    LB --> NG --> BIN
    BIN --- MONGO & REDIS & MINIO
    BIN -.->|"mints ephemeral creds"| COTURN
    BIN -.->|"Ed25519 tickets"| DERP
```

**The blog is not on this path.** The edge sends `/blog/` and `/sitemap-blog.xml` to `roomler-blog`,
nginx ×2 in the same namespace, fed from a MinIO bucket by a private publisher (FR-91). Rolling it
touches no long-lived socket, and publishing a post never rolls `roomler2`:
[public-site.md §11](public-site.md).

## The server image

One multi-stage `Dockerfile`:

1. `rust:1.95-bookworm` (the toolchain `rust-toolchain.toml` pins) — builds
   `roomler-ai-api` (+ `derp-relay`) in three layers (FR-73 P1b): `chef` (toolchain +
   `cargo-chef`), `planner` (the dependency recipe from the manifests) and `builder`
   (`cargo chef cook` = every dependency, the mediasoup C++ worker included, as ONE
   cached layer; then the real build over only the Rust sources — a UI-only change
   never touches a Rust layer). Two build args select the composition (FR-69 P8):
   `PROFILE` (`full` | `collab` | `remote` | `mesh` | `access`, the Cargo feature
   aggregate the api crate is built with) and `SAAS` (`1` adds the hosted service's
   billing + newsletter module). **The hosted build passes `PROFILE=full SAAS=1`** —
   also the defaults; the self-host publish workflow passes `SAAS=0` and asserts it.
2. `oven/bun:${BUN_VERSION}` — builds the Vue SPA. The build argument defaults to
   [`.bun-version`](../.bun-version), bun's one record, which every workflow's `setup-bun`
   step reads too, so the image builds with the bun CI tested and prints `bun --version` in
   its build log. `scripts/bun-version-check.sh` (in the frontend checks) fails when the
   default or a workflow drifts from the record (#3400). Until then the stage ran on
   `oven/bun:1`, whatever 1.x was newest on the day of the build.
3. `debian:trixie-slim` — runtime: **nginx + the binary in one image**, SPA at
   `/var/www/roomler-ai`, nginx config from `files/nginx-pod.conf` (SPA fallback,
   API/WS proxy, security headers incl. HSTS + CSP), `EXPOSE 80`, and the user
   analytics' country database at `/usr/share/roomler/geoip/dbip-country-lite.mmdb`
   ([below](#the-country-database-the-image-carries-1896))

## The hosted image pipeline (FR-73)

Since 2026-09-05 the hosted image is **built by GitHub Actions on every merge to `master`**,
served from the public package on GHCR, and **promoted to prod by a dispatch** — the build host
no longer builds or serves it ([FR-73](fr/FR-73-image-build-on-github.md)).

```mermaid
flowchart LR
    M["merge to master<br/>(crates/**, ui/**, Dockerfile, files/**, config/**, Cargo.*)"]
    subgraph gha["hosted-image.yml — GitHub Actions"]
        GE["scripts/fetch-geoip.sh<br/>DB-IP country database → files/geoip/<br/>(a failed download warns, never fails)"]
        B["docker build<br/>PROFILE=full SAAS=1<br/>registry-backed BuildKit cache<br/><i>buildcache-hosted</i>"]
        L["label check<br/>revision = the commit"]
        S["smoke boot with Mongo + Redis<br/>/health = all six modules · device route 401 · / 200<br/>geoip database loaded (when one was staged)<br/>public-site smoke: redirects · 404s · headers · hashed assets · lastmod = git"]
        P["push hosted-&lt;date&gt;-&lt;sha7&gt;<br/>move <b>hosted</b> · attest provenance"]
        GE --> B --> L --> S --> P
    end
    G[("ghcr.io/gjovanov/roomler-ai<br/>public · no pull secret")]
    PR["promote.yml (dispatch)<br/>resolve the tag · refuse non-hosted<br/>pre-pull on the nodes, wait 30 s<br/>bump newTag in the deploy repo"]
    D["deploy repo · k8s/overlays/prod<br/>newName: ghcr.io/gjovanov/roomler-ai<br/>newTag: hosted-…"]
    A["ArgoCD (webhook, automated + selfHeal)"]
    K["cluster: RollingUpdate<br/>maxSurge 0 / maxUnavailable 1<br/>pull ≈ 3 s per node (81 MB)"]
    F["field-verify from the fleet<br/>pods · online agents · an RC session<br/>an overlay pair · a tunnel"]
    M --> gha
    P --> G
    PR --> D --> A --> K --> F
    G -.->|"pulled by tag"| K
    style G fill:#e8f0fe
    style PR fill:#fff4e5
```

| Step | Who | Measured (first day) |
|---|---|---|
| build → tag on GHCR | the workflow, on every merge | cold 13 min 37 s build / 15 min 01 s merge → tag (the `COPY . .` Dockerfile), 17 min 42 s cold with the chef layers' first export; **warm: a Rust change 6 min 49 s, a UI-only change 1 min 04 s, no change 10 s** (the cache holds the previous build's layers, so consecutive merges reuse what they share) |
| promote | a human, `gh workflow run promote.yml -f tag=…` (empty tag = the `hosted` pointer) | runs in the `release` environment, whose secret `DEPLOY_REPO_TOKEN` it uses after proving write access with a dry-run push (verified 2026-09-06); without the secret the job prints the exact bump |
| roll | ArgoCD, one pod at a time | 20 s from the deploy-repo push to both pods on the new image; pulls 3.3 s / 2.7 s per node |
| verify | from the fleet, after every roll | the workflow only proves the public `/health` kept answering |

### The pre-pull: the image lands before the roll (FR-28)

A replacement pod cannot exist until the old one is gone (`hostNetwork`, `maxSurge: 0`), so
every second it takes to start is a second its tenants' sockets have no pod. The pull was the
largest part of that: 3–4 s of each wave's 5.3–6.3 s on the roll read live on 2026-10-31
([FR-28](fr/FR-28-derp-drain-on-pod-roll.md)). So a promote is two commits in the deploy repo,
30 s apart (`.github/workflows/promote.yml:155-181`):

```mermaid
sequenceDiagram
    participant P as promote.yml
    participant D as deploy repo
    participant A as ArgoCD
    participant N as Both nodes
    participant R as roomler2
    P->>D: move the DaemonSet's image line
    D->>A: webhook
    A->>N: roomler2-prepull rolls and pulls the image
    Note over R: no pod of the app is touched
    P->>P: wait 30 s
    P->>D: bump newTag
    D->>A: webhook
    A->>R: the roll, and each replacement finds the image on its node
```

| | |
|---|---|
| What holds the image | `roomler2-prepull` in the deploy repo's `k8s/overlays/prod`: a DaemonSet of `sleep`, on the nodes `roomler2` is pinned to, reading no config and no secret. `roomler2`'s `imagePullPolicy: IfNotPresent` does the rest |
| The kill switch | Delete that file and its line in `kustomization.yaml`. The promote skips the step and pushes its one commit, and a roll pulls as it did before |
| A pull that fails or outlasts the wait | Today's roll: the pod pulls for itself. The runner cannot see the cluster, so nothing waits on the pull |
| A manual bump, or the break-glass path | Moves `newTag` only, so it rolls without a pre-pull |
| Reading it | The replacement pod's events say `Container image already present on machine`, and the promote's summary says `pre-pull: pushed` |
| What it bought | On its first roll (2026-11-07) each replacement started 2 s after its SIGTERM, and the roll took 25 s from the first SIGTERM to the second Ready, against 33.9 s. Five promotes to 2026-11-16 took 24–28 s ([FR-28](fr/FR-28-derp-drain-on-pod-roll.md#ac4-the-rolls-since-the-pre-pull), AC4). A device's sockets now land on their backoff's +3 s dial instead of +7 s: back p50 3.5 s after the cut, against 7.8 s ([FR-28](fr/FR-28-derp-drain-on-pod-roll.md#the-field-read)) |

⚠️ **It is not an ArgoCD sync wave, on purpose.** A wave would wait for the pull exactly, in
one commit. But a DaemonSet that cannot get healthy, on a node that is down, would leave the
sync running, with every later promote and self-heal stuck behind it until someone terminates
the operation. The fixed wait can only ever fall back to today's roll.

⚠️ During those 30 s the deploy repo's `newTag` still reads the old tag and nothing has rolled.

Two things the lane never does: it never writes `latest` (that is the self-host `full` image
without `saas`, owned by `publish-selfhost-image.yml`), and it never deploys — a roll re-homes
every long-lived socket on the replaced pod (agents, RC sessions, tunnels, DERP; a live RC session
can [outlive it](#a-roll-and-a-live-remote-session-fr-138)), so which merge
becomes prod, and when, stays a decision. Retention on GHCR is `ghcr-retention.yml` (Mondays):
untagged BuildKit cache manifests and `hosted-*` tags beyond the newest 20 — never `latest`, `v*`,
a per-arch or per-profile tag, `buildcache-*`, or an attestation (GHCR stores those untagged,
referenced by a `sha256-<subject>` index; the job reads each candidate's manifest back and deletes
only cache configs).

**Break-glass** (a GitHub outage, or a fix that must not wait for a runner): the build host's
recipe in `CLAUDE.md` still works — build, push to the build host's own registry, then set **both**
`newName: registry.roomler.ai/roomler-ai` and `newTag` in the deploy repo. `promote` refuses until
`newName` is switched back to GHCR. Rehearsed after the switch on 2026-09-05: a warm build of
master in 9 min 38 s, pushed in 9 s, not deployed.
⚠️ Run `cd ui && bun docs/dates.ts --write` in the build host's clone **before** `docker build`
([FR-87](fr/FR-87-blog-and-google-indexing.md)). The image has no git history, so the docs' dates
come from that manifest; without it the image publishes no dates at all. That is honest, but it
is a regression from the lane, and `scripts/public-site-smoke.sh <url> .` reports it.
⚠️ Run `scripts/fetch-geoip.sh` there too, for the same reason
([#1896](#the-country-database-the-image-carries-1896)): without it the image carries no country
database and every country reads `unknown`. Do **not** fall back to dropping
`GeoLite2-Country.mmdb` into `files/geoip/` by hand: MaxMind's EULA forbids handing GeoLite data
to third parties, so it must never reach an image anyone else can pull, and the image no longer
reads that path anyway.

### A roll and a live remote session (FR-138)

Before FR-138 a roll ended every live remote-control session on the pods it replaced. The pixels
never crossed the server, but the device closed its peers when its control socket dropped, and the
page opened a new session: 4.7 to 9.0 s without a picture, a new row, and on a device that asks, a
new consent prompt. A session can now outlive the roll. The device keeps its peer, the page holds the
session, and both claim it back on whichever pod they reach next
([remote-control.md §11.19](remote-control.md#1119-a-session-outlives-its-control-socket-the-roll-old-meets-new-and-the-floor-fr-138),
[FR-138](fr/FR-138-the-session-outlives-its-control-socket.md)). Three switches decide, and nothing
is kept unless all three are on:

| Switch | Where it lives | Default | Who sets it | Off, fast |
|---|---|---|---|---|
| **The window**, `rc.session_resume_secs` (`ROOMLER__RC__SESSION_RESUME_SECS`), in seconds | the server's config, read once at boot (`crates/config/src/settings.rs:1139`) | 0: off, and the scope is not read | whoever deploys the server | 0, for the whole fleet. It lands only with the roll that restarts the pods, so the scope is faster |
| **The resume scope**, `GET` / `PUT /api/admin/rc-resume-scope`, entries of kind `all`, `org` or `device` ([api.md](api.md)) | the `rc_resume_scope` collection | empty | a platform admin. Anyone else gets the 404 every `/api/admin/*` route gives | a `PUT` without the entry, or with no entries at all. Every pod tells each device it no longer covers a window of 0 on its live connection, with no roll (`reannounce`, `crates/modules/fleet/src/resume_scope.rs:283`) |
| **The device's switch**, `rc_sessions_survive_reattach` (`ROOMLERD_RC_SESSIONS_SURVIVE_REATTACH`) | the device's config, read when the daemon starts (`crates/agent-core/src/config_surface.rs:742`) | on, since FR-138 P4-1. Only `0`, `false`, `no` or `off` turns it off: an empty or unknown value is on. On with no window, a device behaves exactly as off (P4-0), so the resume scope decides which devices keep sessions | nobody, to have it on. Whoever administers the device turns it off, on the device. Remote config cannot set it: a push naming it is refused 403 `device_owned_switch`, by name ([remote-config.md](remote-config.md#6-shape)) | for one device: `roomler config set rc_sessions_survive_reattach off`, then `roomler restart`. Not `roomler config clear`: a cleared key is the default, on. `ROOMLERD_RC_SESSIONS_SURVIVE_REATTACH=0` in the service's environment wins over the key. For a class of devices, the scope is faster (the row above) |

Production runs the window at 60 s, and its scope has read `all` since 2026-11-13, after FR-138's P4
widened it class by class (D4). The staged entries stay beside `all`, so a `PUT` that drops `all`
alone returns the scope to its last stage. From the agent release that carries FR-138 P4-1 every
device's switch is on unless someone turned it off, so every device on such a release is told the window.
Whatever the setting says, the server announces at most 120 s (`MAX_WINDOW_SECS`,
`crates/modules/fleet/src/resume_scope.rs:493`), and the device keeps a peer no longer than that
either (`WINDOW_CAP`, `agents/roomlerd/src/session_table.rs:71`).

⚠️ **The `PUT` replaces the whole list.** Read the list first and send it back with your change: a
list of one entry leaves exactly one device or org in the scope. An id that names no org or device
is not refused, and matches nothing.

```sh
# The window this pod runs, and the list.
curl -sS "$SERVER/api/admin/rc-resume-scope" -H "Authorization: Bearer $OPERATOR_TOKEN"
# The whole list, replaced: an org and one device.
curl -sS -X PUT "$SERVER/api/admin/rc-resume-scope" \
  -H "Authorization: Bearer $OPERATOR_TOKEN" -H 'Content-Type: application/json' \
  -d '{"entries": [{"kind": "org", "id": "<org id>", "note": "why"}, {"kind": "device", "id": "<device id>"}]}'
# Off for every device, at once, with no roll.
curl -sS -X PUT "$SERVER/api/admin/rc-resume-scope" \
  -H "Authorization: Bearer $OPERATOR_TOKEN" -H 'Content-Type: application/json' -d '{"entries": []}'
```

A withdrawn window stops new keeps only. A session its device kept before the withdrawal is
refused at its next claim, or closes at its own deadline, whichever comes first.

What a roll does to a live session now:

| The session | All three switches on | Any one off |
|---|---|---|
| on `direct` or `turn` | kept: the same row, no redial, no prompt; on a supervised Mac, from agent 0.4.215. Eight sessions over seven field rolls read a pause in the picture of 13 to 262 ms | ends `agent_disconnect`, and the page redials into a new session |
| on `derp` | kept, as on `direct`, when its DERP path is back before ICE gives up on the pair, as a Windows session's was on 2026-11-12, about 4 s after the cut. Otherwise it redials, since `/derp` is pod-local, and the new request ends the old row. Either way there is no `agent_busy`. `gap_ms` under-reads its stall ([remote-control.md §11.17](remote-control.md#1117-a-session-outlives-its-control-socket-the-viewers-half-fr-138-p1c)) | ends as on `direct` |
| external (FR-52), not yet live, or begun before its device entered the scope | ends as before | the same |

**Before a roll**, read:

| What | Why | Where |
|---|---|---|
| The open sessions | A roll ends every session it does not keep: an external one, any on a device outside the scope or without the switch, and one on `derp` whose DERP path is not back in time. Each is a person whose session drops | the `remote_sessions` rows in phase `active`, with their `carrier` and `external`, read bounded through `scripts/prod-mongo-read.sh`, never from a client inside the database pod ([production-mongo-reads.md](production-mongo-reads.md)) |
| The window and the scope | which devices are told a window | `GET /api/admin/rc-resume-scope` |
| Each such device's switch | a device says `rc-resume` only with its switch on | `capabilities.rpc` on its `agents` row, as its last hello reported it |

**After a roll**, run `scripts/fr138-roll-read.sh --from <the promote's dispatch> --to <both pods
Ready>`. It is read-only, and for each session live across the roll it prints the row's end or the
same row kept, the page's `rc.connect` records with `after_drop` and its `rc.resume` record
(`outcome`, `gap_ms`), any consent prompt, the device's detach, resume and close lines, and AC7's
count of the sessions the roll ended. A kept session reads as the same row, live, its `attach_seq`
one higher, with no `rc.connect` record after the cut and one `rc.resume` with `outcome=resumed`. An
ended one reads `agent_disconnect`, seen at the loss or inferred (`end_source` `registration`,
`sweep` or `redial`), or `controller_hangup` with `limit: hold_expired` on its `session_ended` audit
when the device resumed it but its viewer never came back. Take `--from` at the dispatch: an
inferred end is dated by the row's own last clock, which can come a stats interval before the cut.

On each device the leak signature reads: every `rc session detached` line is followed by exactly one
`rc session resumed` or `rc session closed` line for the same session, no `peer close overran its
budget` line names a kept peer, and the daemon's UDP socket count is back at its baseline once the
session has really ended.

⚠️ **The rollback floor.** No server rollback goes to an image built before `79cf1019b` (P1a,
#3607). Production has written the new audit kinds since 2026-11-10, and an older image cannot list
the audit of a session that holds them. What a rollback above the floor still costs is in
[remote-control.md §11.19](remote-control.md#1119-a-session-outlives-its-control-socket-the-roll-old-meets-new-and-the-floor-fr-138).

### A roll and a live tunnel session (FR-158)

A live quic-v1 tunnel session gets a window of its own: the server keeps it across either device's
control-socket drop and ends what nobody claims by `resume_by`
([tunnels.md](tunnels.md#a-tunnel-session-outlives-its-control-sockets-for-a-window-fr-158-p2),
[FR-158](fr/FR-158-tunnel-session-outlives-control-sockets.md)). Three switches decide, as for a
remote session, and nothing is kept unless all three are on:

| Switch | Where it lives | Default | Off, fast |
|---|---|---|---|
| **The tunnel window**, `rc.tunnel_resume_secs` (`ROOMLER__RC__TUNNEL_RESUME_SECS`), in seconds | the server's config, read once at boot (`crates/config/src/settings.rs:1149`); at most 120 s is announced, as for FR-138's | 0: off. Nothing is announced or recorded, the sweep does not run, a socket loss ends a session as before, and a device's removal reads nothing | 0, with the roll that restarts the pods |
| **The resume scope**, FR-138's list (`/api/admin/rc-resume-scope`) | the `rc_resume_scope` collection | empty | a `PUT` without the entry: each device it covered is told a tunnel window of 0 on its live connection, with no roll |
| **The device's switch**, `tunnel_sessions_survive_reattach` (`ROOMLERD_TUNNEL_SESSIONS_SURVIVE_REATTACH`), which the hello says as the verb `tunnel-resume` | the device's config, read when the daemon starts (`crates/agent-core/src/config_surface.rs:670`); no release before FR-158 P3a has it | off. Not pushable ([remote-config.md](remote-config.md#6-shape)) | off on the device, then a restart |

So until both devices of a session say the verb, no tunnel session is kept, whatever the window. The
window stays 0 in production until FR-158's field flip (P4). From P2b the server resumes a session its
device claims ([tunnels.md](tunnels.md#the-claim-p2b)). From P3a an exit keeps the sessions it serves
through its own control socket's loss and claims them in its next hello
([tunnels.md](tunnels.md#the-exit-keeps-its-sessions-for-the-window-p3a)); the client's half is P3b,
so until it ships a roll still ends a session at its client.

## The country database the image carries (#1896)

The platform user analytics records the **country** a browser session came from: the server
resolves the client's address once, at the `/ws` upgrade, and then drops it, so no IP is ever
stored (`crates/core/src/user_analytics.rs:189`). That lookup needs a MaxMind-format database.
While the build host built the image, it dropped MaxMind's GeoLite2 into `files/geoip/` by hand
before each `docker build`. The GitHub lane that replaced it on 2026-09-05 (FR-73) never did, so
every image it built read every country as `unknown` (`geoip: false`), which nobody noticed until
2026-10-09.

The image now carries **DB-IP's "IP to Country Lite"**, which a public image may lawfully
carry, and names it itself, so a deployment needs no setting at all.

```mermaid
flowchart LR
    DBIP[("download.db-ip.com<br/>dbip-country-lite-YYYY-MM.mmdb.gz<br/>CC BY 4.0, monthly")]
    F["scripts/fetch-geoip.sh<br/>this month, else last month<br/>gzip · size · MaxMind metadata<br/>type DBIP-Country-Lite · chmod 0644"]
    CTX["files/geoip/<br/>dbip-country-lite.mmdb<br/>+ .provenance.txt (release, sha256)"]
    IMG["image<br/>/usr/share/roomler/geoip/<br/>ENV ROOMLER__STATS__GEOIP_MMDB"]
    BOOT["GeoIp::open at boot<br/><i>geoip database loaded</i><br/>database=DBIP-Country-Lite built=…"]
    WS["/ws upgrade: country resolved,<br/>address dropped → ws_sessions.country"]
    API["GET /api/admin/stats/users<br/>geoip: true · geoip_database"]
    UI["Countries card<br/>+ IP Geolocation by DB-IP"]
    NONE["no file: one boot warning,<br/>geoip: false, countries read unknown"]
    DBIP --> F --> CTX -->|"COPY files/geoip/"| IMG --> BOOT --> WS --> API --> UI
    F -.->|"download or check failed:<br/>warn, build goes on"| NONE
    style NONE fill:#fff4e5
    style UI fill:#e8f0fe
```

| Piece | Where | What it guarantees |
|---|---|---|
| Fetch + verify | `scripts/fetch-geoip.sh:116` (`fetch`), `:162` (`stage`) | TLS from DB-IP's host; gzip CRC, 1–128 MiB, MaxMind metadata naming `DBIP-Country-Lite`. Writes the file 0644 and a provenance note with its SHA-256. **Every failure exits 0 with a warning**, and every wait is bounded: a host that accepts and then stalls costs 110 s (measured), not the job's timeout |
| Both image lanes | `hosted-image.yml:128`, `publish-selfhost-image.yml:151` | Run the fetch before `docker build`, into the build context, as a step with `continue-on-error` and an 8-minute timeout, so nothing in it can fail a build. Nothing in the Dockerfile downloads, so the layer is keyed by the file's content and a failed fetch can never be cached as an empty layer |
| Bake + default | `Dockerfile:155` (`COPY`), `Dockerfile:161` (`ENV`) | The image names its own database; the deployment sets nothing |
| Load | `crates/core/src/user_analytics.rs:100` | Logs `geoip database loaded` with the database's type and build date, or warns once and degrades. An **empty** value is an explicit off, with no warning |
| Smoke | `hosted-image.yml:229`, `publish-selfhost-image.yml:264` | When the fetch staged a database: the server must log `geoip database loaded` for `DBIP-Country-Lite`, and a non-root user must be able to read the file. When it staged none: a warning, never a failure |
| Payload | `crates/api/src/routes/stats.rs:1364` | `geoip_database`: the loaded database's own `database_type`, or `null` |
| Credit | `ui/src/utils/geoipCredit.ts:35`, `ObservabilityView.vue:369` | "IP Geolocation by DB-IP" linking <https://db-ip.com> under the Countries table, shown only when the server reports a DB-IP database |

**The licence.** DB-IP licenses the Lite database under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/): "You are free to use this IP to
Country Lite database in your application, provided you give attribution to DB-IP.com for the
data. In the case of a web application, you must include a link back to DB-IP.com on pages that
display or use results from the database"
([db-ip.com](https://db-ip.com/db/download/ip-to-country-lite)). The dashboard carries that link;
the notice (credit, licence, unmodified, no warranty) travels inside the image as
`/usr/share/roomler/geoip/README.md` and the provenance note. GeoLite2 is out because its EULA
(§6, updated 2026-02-12) forbids disclosing GeoLite data to any third party without MaxMind's
written consent, and requires old versions destroyed within 30 days of an update, which an old
public image tag can never honour. Full text and the operator recipes:
[`files/geoip/README.md`](../files/geoip/README.md).

> ⚠️ **An env var beats the image, and beats the config files.** k8s `envFrom` and compose
> `environment:` override the image's `ENV`, so a deployment that still sets
> `ROOMLER__STATS__GEOIP_MMDB` to the old `/usr/share/roomler/geoip/GeoLite2-Country.mmdb` points
> the server at a file no image carries: one boot warning, then `unknown` everywhere. **Delete the
> override** (or point it at `dbip-country-lite.mmdb`). And because `envFrom` is read only when a
> container starts, a configmap change reaches a pod with its next roll, so land it with a promote.
> `[stats] geoip_mmdb` in `config/local.toml` cannot override the image's value at all; use the
> variable.

> ⚠️ **The root-run smoke cannot see a root-only file.** `mktemp` creates files 0600 and
> Docker's `COPY` keeps the bits, so the first draft of the fetch staged a database only root
> could read (caught on its first local run, before any image). Baked in, that is invisible to a
> smoke that runs as root and fatal to any container run as another user. The fetch now
> `chmod`s it, and the smoke reads it as uid 65534.

An image's database is at most about a month old when it is built (DB-IP publishes on the 1st,
and each build takes the newest release), and it refreshes with every rebuild, which every merge
that touches the image triggers. Its accuracy is DB-IP's "Lite" grade (their own accuracy index:
81, against 93 for the commercial database): enough for a per-country breakdown, and not meant
for anything finer.

## Development stack

```bash
docker compose up -d
```

| Service | Port | Purpose |
|---|---|---|
| `mongo:7.0.45`, pinned by digest | 27019→27017 | database (dev credentials in the compose file) |
| `redis:7.4.12-alpine`, pinned by digest | 6379 | pub/sub + presence |
| `ghcr.io/gjovanov/minio` | 9000 (API) / 9001 (console) | S3-compatible file storage: Chainguard's MinIO build, mirrored and pinned by digest, since `minio/minio` is gone from Docker Hub (#2034) |
| `coturn/coturn:4.18.0-r0`, pinned by digest | host network | TURN relay (`turnserver.conf` — rotate the shared secret!) |

Then `cargo run --bin roomler-ai-api` (API :3000) and `cd ui && bun run dev`
(SPA :5000, proxying `/api` + `/ws` to :5001).

## Configuration

Everything is env-configurable with the `ROOMLER__` prefix (double underscore =
nesting), loaded via the `config` crate. The ones that matter first:

| Variable | Purpose |
|---|---|
| `ROOMLER__DATABASE__URL` | MongoDB connection string |
| `ROOMLER__JWT__SECRET` | **Must be set in production** — with `ROOMLER__APP__ENVIRONMENT=production` the server refuses to boot on the default |
| `ROOMLER__JWT__PREVIOUS_SECRETS` | Comma-separated retired secrets that still **verify** but no longer sign. See [Rotating the JWT secret](#rotating-the-jwt-secret) |
| `ROOMLER__APP__FRONTEND_URL` | Public origin (also the CORS default — unset `cors_origins` allows only this origin) |
| `ROOMLER__APP__CORS_ORIGINS` | Explicit allow-list; `"*"` = deliberate permissive mode (warns) |
| `ROOMLER__TURN__SHARED_SECRET` | coturn REST-auth secret (never committed) |
| `ROOMLER__MEDIASOUP__ANNOUNCED_IP_MAP` | `<node_ip>=<public_ip>,…` — per-pod announced IP resolution for multi-node clusters |
| `ROOMLER__STRIPE__*` / `ROOMLER__CLAUDE__*` / `ROOMLER__S3__*` / SMTP / OAuth | Integrations |
| `ROOMLER__STATS__GEOIP_MMDB` | The country database for the user analytics. **The image already sets it** to the DB-IP database it carries; set it only to use your own `.mmdb`, or to empty to turn lookups off. See [the country database](#the-country-database-the-image-carries-1896) |
| `ROOMLER__RC__GUI_WORKER_READ` | Whether the server reads a Mac's screen-worker word ([FR-157](fr/FR-157-screen-worker-on-the-row.md), `capabilities.gui_worker`): the `gui_workers` counts in the org and platform overviews, the device list's `?gui_worker=` filter and the word in the device list's rows ([api.md](api.md)). `false`, the default: the overviews carry no `gui_workers`, the rows leave the word out and the filter is answered 400 with this switch's name, so nothing a response says changes. The word is stored either way ([`settings.rs:1159`](../crates/config/src/settings.rs#L1159)). It stays off until FR-157's field cells read green |
| `ROOMLER__RC__SESSION_RESUME_SECS` | How long a live remote session may outlive its device's control socket, in seconds: 0 (the default) is off, and at most 120 s is announced. Only devices in the resume scope are told it. See [a roll and a live remote session](#a-roll-and-a-live-remote-session-fr-138) |
| `ROOMLER__RC__TUNNEL_RESUME_SECS` | How long a live quic-v1 tunnel session may outlive either device's control socket, in seconds ([FR-158](fr/FR-158-tunnel-session-outlives-control-sockets.md) P2): 0 (the default) is off, and at most 120 s is announced. Only devices in the resume scope that say `tunnel-resume` are told it. See [a roll and a live tunnel session](#a-roll-and-a-live-tunnel-session-fr-158) |
| `ROOMLER__WS__SOCKET_BUDGET` | How far a pod's socket budget goes ([FR-162](fr/FR-162-socket-budget-per-identity.md)): `off`, `shadow` (the default) or `act`. At `shadow` a pod counts the sockets each identity holds, shows the counts to a platform admin at `/api/cluster/status` (`local.sockets`) and writes one `stats_sockets` document an hour ([production-mongo-reads.md](production-mongo-reads.md) §11). No socket is refused and none is ended. At `act` a pod also ends a device's oldest socket that has said no hello, when the device holds more of them than `ROOMLER__WS__SOCKET_BUDGET_DEVICE`: it drops the socket and writes nothing to it, so a daemon that still holds one paces its next dial by its reconnect ladder. A socket that has said its hello is never ended. A tunnel client's socket that holds no session and no admitted overlay join is ended the same way, over `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT` or at the end of `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS`, and only where those are set. So is a device's relay socket that has sent no registration frame, over `ROOMLER__WS__SOCKET_BUDGET_RELAY` or at the end of `ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS`, and never the registration in place. A person's sockets are counted as seats against `ROOMLER__WS__SOCKET_BUDGET_PERSON`: with a number given, `act` ends the idle seat open longest for one page more, never a seat that carries a call or a remote-control session ([real-time.md](real-time.md#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)). No other role's socket is ended ([real-time.md](real-time.md#the-sockets-an-identity-holds-on-a-pod-fr-162)). ⚠️ Turn `act` on only after a day of `shadow` records shows `would_end_then_worked` at 0 for devices, and take the number from `shadow` hours (FR-162 AC1 and D1). At `off` nothing is counted and nothing is written. A word that names no level is read as `off`, with one warning at boot (`from_setting`, `crates/core/src/ws/budget.rs:591`). Read at boot |
| `ROOMLER__WS__SOCKET_BUDGET_DEVICE` | The number a device identity's sockets that have said no hello yet are counted against: 4 by default, and a smaller value is read as 4 (`device_waiting_at_most`, `crates/config/src/settings.rs:1910`). At `shadow` it decides which sockets the record marks as ones `act` would have ended, and at `act` which are ended |
| `ROOMLER__WS__SOCKET_BUDGET_PERSON` | The ceiling of seats a person's sockets are counted against on a pod ([FR-162](fr/FR-162-socket-budget-per-identity.md) P2): one seat for each page, and one for each socket that names no page. Unset by default, and a value under 8 is read as 8 (`person_seats_at_most`, `crates/config/src/settings.rs:1916`). With a number, at `act` one page more than it is let in and the idle seat open longest ends, never a seat that carries a call or a remote-control session, and at `shadow` the hour's record counts the seats `act` would have ended ([real-time.md](real-time.md#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)). ⚠️ Take the number from the seat peaks of a week of records, and give none before ([production-mongo-reads.md](production-mongo-reads.md#11-the-socket-hours-what-each-identity-held)). Read at boot |
| `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT` | The number a tunnel client's sockets that hold no session and no admitted overlay join are counted against on a pod ([FR-162](fr/FR-162-socket-budget-per-identity.md) P3). Unset by default: its sockets are counted against no number. A value under 8 is read as 8 (`tunnel_client_waiting_at_most`, `crates/config/src/settings.rs:1923`), since each forward and SOCKS5 process holds a socket and they all dial again at once after a roll. At `shadow` it decides which sockets the record marks, and at `act` which are ended: the oldest that still waits, dropped with nothing written, so the released client dials again by its growing wait. A socket that holds a session or whose overlay join was admitted is never ended ([real-time.md](real-time.md#the-sockets-an-identity-holds-on-a-pod-fr-162)). ⚠️ Take the number from `shadow` hours in which `would_end_then_worked` reads 0. Read at boot |
| `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS` | How long a tunnel client's socket may wait for its work, its session or an admitted overlay join, in seconds ([FR-162](fr/FR-162-socket-budget-per-identity.md) P3). Unset by default: the wait is 30 s and only counts, at every level. Set, a value under 15 is read as 15 (`tunnel_client_wait_secs`, `crates/config/src/settings.rs:1930`), the time a released client gives its open, and a socket whose wait runs out is ended at `act`, and at `shadow` taken out of its number's count. The record counts what the wait did apart from what the number did, at every level: `waited_out`, the sockets that still waited when it ran out, `waited_out_ended`, the ones it ended, and `waited_out_then_worked`, the ones work reached after. ⚠️ Set it only from `shadow` hours in which `waited_out_then_worked` reads 0 for the role. A socket that carries work is never ended by it. Read at boot |
| `ROOMLER__WS__SOCKET_BUDGET_RELAY` | The number a device's relay sockets that have sent no registration frame are counted against on a pod ([FR-162](fr/FR-162-socket-budget-per-identity.md) P3). Unset by default: its relay sockets are counted against no number. A value under 4 is read as 4 (`relay_waiting_at_most`, `crates/config/src/settings.rs:1937`), since a daemon dials its relay again 1 s to 10 s after a lost one and one network change can leave a few of its dials at the pod. At `shadow` it decides which sockets the record marks, and at `act` which are ended: the oldest that has sent no frame, dropped with nothing written. The registration in place, and a socket whose registration a newer one replaced, are never ended ([real-time.md](real-time.md#the-sockets-an-identity-holds-on-a-pod-fr-162)). ⚠️ Take the number from `shadow` hours in which `would_end_then_worked` reads 0 for the relay. Read at boot |
| `ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS` | How long a device's relay socket may wait for its registration frame, in seconds ([FR-162](fr/FR-162-socket-budget-per-identity.md) P3). Unset by default: the wait is 30 s and only counts, at every level. Set, a value under 15 is read as 15 (`relay_wait_secs`, `crates/config/src/settings.rs:1944`), and a socket whose wait runs out is ended at `act`, and at `shadow` taken out of its number's count. The record counts what the wait did apart from what the number did, at every level: `waited_out`, the sockets that still waited when it ran out, `waited_out_ended`, the ones it ended, and `waited_out_then_worked`, the ones work reached after. ⚠️ Set it only from `shadow` hours in which `waited_out_then_worked` reads 0 for the role. A socket that has registered is never ended by it. Read at boot |
| `ROOMLER__RC__CONTROL_WS_HANDOVER` | How far the server accepts a device's replacement control socket at a network change ([FR-22](fr/FR-22-time-to-first-frame.md) Part 5): `off`, `shadow` (the default) or `act`. A device that says the `ws-handover` verb is told the level after its hello and does the lower of it and its own `control_ws_handover` key. Where both say `act`, a control socket that stays silent after a network change is replaced by the second one the device opened beside it ([remote-control.md §12.1.8](remote-control.md#1218-the-control-sockets-hand-over-after-a-network-change-fr-22-part-5)). `off` is the fleet-wide switch: nothing is told, and from its next connection no device opens a second socket. A word that names no level is read as `off`, with one warning in the log. See [real-time.md](real-time.md#how-an-agent-socket-ended-3517) |

Rate limiting (per-IP governor + per-account brute-force gate) and JWT TTLs are
also settings — see `crates/config/src/settings.rs` for the full surface.

### Rotating the JWT secret

One secret signs six audiences (access, refresh, agent-enrollment, agent,
tunnel-enrollment, tunnel-client). Changing it used to invalidate every live
token at once — including every enrolled agent's **one-year** token, i.e. a
fleet-wide re-enrollment by hand. `previous_secrets` makes it a rolling change:

```bash
# 1. Both verify; only the new one signs. Restart/roll the pods.
ROOMLER__JWT__SECRET=<new>
ROOMLER__JWT__PREVIOUS_SECRETS=<old>

# 2. Wait out the longest TTL still in flight, or re-issue ahead of it:
#    access 7 d · refresh 30 d · agent + tunnel-client 1 YEAR.
#    Agent tokens are re-minted on re-enrollment; there is no bulk re-issue yet,
#    so in practice step 3 waits a year unless you re-enroll.

# 3. Drop the old key. Only now is the old secret actually powerless.
ROOMLER__JWT__PREVIOUS_SECRETS=
```

Startup logs `jwt: signing key signing_kid=… verify_keys=N`. A correct rotation
reads as **`verify_keys` 1 → 2 with a changed `signing_kid`**; a changed
`signing_kid` with `verify_keys=1` is the flag day — every live token just died.

⚠️ **This is not revocation.** Until step 3, tokens signed with the old secret
are still accepted, so a *leaked* secret is not contained by step 1 alone. What
rotation buys is that step 3 is reachable at all: an emergency cut-over can be
staged (re-issue on the new key, then drop the old) instead of being one
outage-shaped event.

⚠️ Listing the default `change-me-in-production` in `previous_secrets` is
refused under `ROOMLER__APP__ENVIRONMENT=production` — a retired secret forges
exactly as well as a current one.

⚠️ Tokens minted before `kid` shipped carry no key hint, so they are tried
against every configured key. That is what lets a year-old agent token survive
a rotation, and it is why the fallback is not an optimisation to remove.

## Health & probes

| Endpoint | Meaning |
|---|---|
| `GET /health` | Liveness/startup — cheap process-alive 200 (never flaps on dependency blips) |
| `GET /health/ready` | Readiness — Mongo ping + Redis round-trip + a live pub/sub subscription; 503 with per-check detail otherwise |

### When a pod stops answering: the stall watchdog (#1731)

The liveness probe (`/health` through the pod's nginx on :80, every 15 s, 3 s timeout, 5 failures,
then a 30 s grace) kills a process that stopped answering about **105 s** after it stopped. The
kill takes that process's state with it. A runtime that makes no progress cannot log why.
#1731 was two such kills in 9 h, with the log simply ending mid-line.

So the server watches its own runtime from outside it:

```mermaid
sequenceDiagram
    participant HB as heartbeat task (tokio, every 500 ms)
    participant WD as stall-watchdog thread (OS thread, every 1 s)
    participant F as /var/lib/roomler/diag (emptyDir)
    participant K as kubelet
    HB->>WD: stamps an atomic
    Note over HB: the runtime stops making progress
    WD->>WD: stamp older than 10 s
    WD->>F: stall-<unix ms>.txt, in stages: header → every thread's /proc line → stacks
    WD->>F: + a fresh sample every 20 s (up to 4)
    K->>K: 5 failed probes → SIGTERM → SIGKILL
    K->>F: new container, same emptyDir
    F-->>K: the new process logs a summary at boot (kubectl logs)
```

| A dump holds | Why |
|---|---|
| per thread: name, run state, kernel `wchan`, and the syscall **with its arguments** from `/proc/self/task/<tid>/syscall` | `write#1 0x1 …` on a thread in `pipe_write` means it is blocked writing stdout |
| per thread: its stack, symbolized in-process | each thread walks its own stack in a signal handler (`SIGRTMIN+5`, `crates/api/src/stall_watchdog.rs:565`), claimed per request so a late walk can't corrupt the next (`stack_of`, `:642`). The handler is installed **once per process** (`install_handler`, `:516`): a caller that arrives during the install waits for it, and every caller gets its one outcome, a foreign handler on the signal included (#3564) |
| fd 1 and fd 2: what they are, `unread_bytes`, `pipe_capacity` | `unread == capacity`: the log reader stopped reading |
| tokio `workers` / `alive_tasks` / `global_queue_depth` | `global_queue_depth` counts tasks woken from OUTSIDE the runtime (timers, I/O, other threads) that no worker has picked up |
| `VmRSS`, cgroup `memory.current/max/events`, memory/cpu/io **PSI**, `cpu.stat` | rules reclaim thrash and CPU throttling in or out |

A sample is written in **stages**, each synced before the next (`sample_process`, `:860`): the
header, then every thread's `/proc` line, then stacks one thread at a time. A sample cut short by
the kill still keeps every earlier stage. Threads in `D`/`T`/`Z` cannot run a handler, so they are
not asked; their `/proc` line is the evidence. A sample's stack walks share a 5 s budget. At most
one stall is dumped per 10 min, and the watchdog retires when its runtime shuts down.

⚠️ **The dump never goes through stdout or `tracing`.** The dump is written to a file (`DumpOut`,
`stall_watchdog.rs:229`). A copy goes to stderr from a throwaway thread (`:282`), so a blocked
pipe blocks only that thread.

### A log pipe that stops draining must not stop the server (#1731)

The server logs through a **non-blocking, lossy writer** (`crates/api/src/logging.rs`). A log call
enqueues its line (up to 16,384 lines queued) and returns. One `log-writer` thread owns stdout. If
the container's log pipe stops draining, that thread waits alone, the queue fills, and further
lines are **dropped and counted**. Once a minute, and once the pipe drains again, the log says so:
`log output was not draining: lines were dropped so the server kept serving (#1731) … total=N`.
The lines carry ANSI colour codes only when stdout is a terminal and `NO_COLOR` is unset or empty
(`crates/api/src/logging.rs:58`, #4402), so a pod's log is plain text.

Before this, the fmt layer wrote stdout **synchronously under the process-wide stdout lock**. The
server runs as many tokio workers as its CPU limit, **two** in production, so a stopped pipe froze
the whole runtime:
- one worker blocked in `write(1, …)` (on `tower_http`'s per-request DEBUG line) while holding the lock;
- the other waited on the lock;
- `/health` died with the log, at the same instant.

That's #1731's signature, reproduced on the real release binary with the log reader paused, and
captured by the watchdog:

| same lab, reader paused | synchronous stdout (before) | lossy writer (after) |
|---|---|---|
| `/health` | froze after 128 requests | 9,000 / 9,000 answered |
| watchdog dump | worker in `write#1 0x1`, `fd 1 unread 64256 / 65536`, the other in `Mutex::lock_contended` | none: the runtime never stalled |
| after the reader resumes | recovered (~11.6 s frozen) | `total=1360` dropped lines reported |

⚠️ The trade is deliberate: a stopped log pipe now costs log lines, never the pod. A crash can
lose the lines still queued. Panics are unaffected; they go straight to stderr.

**Reading one.** At boot, the next container marks each unreported dump `.reported` and then logs
a bounded **summary** of it as an ERROR (`report_previous_dumps`, `:371`):
"`stall watchdog: a previous process on this pod stalled`". The summary has the sample headers,
the fd lines, and every thread in `write` or in state `D`/`T` (`summarize`, `:346`). It runs on
its own thread after the watchdog is armed, so a log pipe that is still wedged can't hold the
boot. The whole dump stays in the file until the pod goes:

```bash
kubectl -n roomler-ai logs <pod> | grep -n 'stall watchdog'
kubectl -n roomler-ai exec <pod> -- ls /var/lib/roomler/diag
kubectl -n roomler-ai exec <pod> -- cat /var/lib/roomler/diag/stall-<ms>.txt
```

⚠️ An `emptyDir` survives a container **restart**, not a pod **delete**, and a roll deletes pods.
Before promoting, read any dump, and save `kubectl logs <pod> --previous` of any restarted pod.

⚠️ **A liveness kill with NO dump means the runtime was not frozen.** The heartbeat kept beating,
so the answer lies elsewhere: nginx, the HTTP path, or a probe timing out on something other than
the runtime. A dump that fell back to the temp dir dies with the container and is never reported.

| Setting (env) | Default | |
|---|---|---|
| `ROOMLER__DIAG__STALL_WATCHDOG` | unset: **on** when `app.environment=production`, off elsewhere | a debugger pause over the threshold would otherwise signal every thread of a dev server (and gdb stops on `SIG39` once per thread) |
| `ROOMLER__DIAG__STALL_THRESHOLD_SECS` | `10` | floor 2; well inside the ~105 s kill budget |
| `ROOMLER__DIAG__STALL_DUMP_DIR` | `/var/lib/roomler/diag` | the `diag` emptyDir in `roomler-ai-deploy`'s base deployment. Falls back to the temp dir |

## Scaling beyond one pod

The multi-pod design is settled and documented in
[multi-pod-scale-out.md](multi-pod-scale-out.md). The short version:

- WS sessions, the rc/tunnel hubs, DERP sockets, and mediasoup rooms are
  **pod-local**; chat/notifications/presence fan out via Redis.
- A live remote session's state between pods is its `remote_sessions` row: the pod a
  device's claim reaches rebuilds the session from it, so a session can outlive the pod
  that held it ([above](#a-roll-and-a-live-remote-session-fr-138)).
- The front LB keeps a tenant's users, agents, and rooms on one pod with a
  **consistent hash on the tenant id** (`/ws` and `/derp` accept a `tid=` hint);
  plain HTTP keeps per-request failover.
- Startup maintenance is leader-gated behind a Mongo lease; the online registry
  (Redis) backs offline push/email dedupe.

## Relay infrastructure

- **coturn** — TURN/STUN for remote-desktop and tunnel fallback paths. The server
  mints ephemeral HMAC credentials (`/api/turn/credentials`); multi-region
  topology is served from `/api/relay/regions`.
  - ⚠️ **TURN is IPv4-only, by design** (FR-101 AC8, the operator's decision of
    2026-10-18). Every TURN host the server hands out (`ROOMLER__TURN__URL` =
    `coturn.roomler.ai`, and the `…__WORKER_URLS` `coturn-1..3.roomler.ai`) has A records
    and no AAAA, and the coturn pods sit behind the hosts' IPv4 DNAT. A client on an
    IPv6-only network reaches TURN through its network's NAT64/DNS64, as it reaches
    `roomler.ai` itself, which has no AAAA either. Making TURN dual-stack takes AAAA
    records, ip6tables DNAT on every host and dual-stack pods. A coturn restart drops
    every relayed session, so that waits for an IPv6-only audience worth it.
- **DERP PoPs** — `cargo build -p derp-relay` produces the standalone regional
  relay: DB-free, no JWT secret, authenticates agents by server-minted Ed25519
  tickets. One small VM per region is enough; it forwards WireGuard ciphertext it
  cannot read.
  - `DERP_NETWORKS` (FR-76 P3) makes a relay serve only the overlay networks it
    lists, and answer a valid ticket for any other `403` before registering it.
    The regional PoPs leave it unset and serve every network. Set but empty or
    malformed, the relay refuses to start
    ([`scripts/relay-pop/README.md`](../scripts/relay-pop/README.md)).
  - `DERP_FLOORS_FILE` (FR-155 P1e) is where a relay keeps the generation floors
    the API pushes it, written on every change and read at the start, so a
    restart holds them before the API's first push. The PoP compose file sets
    it to a file on the host's `/opt/relay-pop/state`. Unset, the floors are
    kept in memory only, which the start logs. Every PoP rolls before the API's
    pods ([the roll](../scripts/relay-pop/README.md#generation-floors-fr-155-p1e)).
  - Its log lines are coloured only when stdout is a terminal (#3938), so what a
    PoP's container or a unit's journal stores is plain text
    ([installation.md](installation.md#console-lines-colour-only-on-a-terminal-3938)).

## Cluster hosts: the media DNAT and the host's own mesh node

A mediasoup-serving host (zeus and jupiter, `host_firewall_mediasoup_rtc: true` in
`k8s-cluster-multi`) answers for two unrelated things on **one public IP**:
- the RTC range 40000–49999, which `COTURN_DNAT` rewrites into the worker VM, where the pod's media ports are;
- its own `roomlerd` mesh node.

nat PREROUTING runs before any filter rule, so a port inside the RTC range can never
belong to the host itself. A peer's first packet to it lands in the VM.

```mermaid
flowchart LR
  P["peer's first packet<br/>to host-pub:port"] --> Q{"port inside<br/>40000–49999?"}
  Q -- yes --> VM["COTURN_DNAT → worker VM<br/>(mediasoup) — the host never sees it"]
  Q -- no --> IN["INPUT → HOST_FW_INPUT<br/>udp 21640:22415 ACCEPT"] --> R["roomlerd overlay socket"]
```

| Layer | Setting | Where it lives |
|---|---|---|
| Overlay port | `overlay_direct_port = 21640`. Its footprint is 21640–22415: the base, the +256 public-dial twin and the +512 fallback band | `/etc/roomler/config.toml` on the host |
| Host firewall | `udp 21640:22415 ACCEPT` in `HOST_FW_INPUT`. jupiter has the chain; zeus has none | `k8s-cluster-multi` host_vars, plus `rules.v4` on the host |
| Kernel | `net.ipv4.ip_local_reserved_ports = 40000-49999`. No ephemeral socket can land in the range: not the pin's fallback bind, not an RC or tunnel session socket | host-hardening sysctl, gated on `host_firewall_mediasoup_rtc` |
| Drift guard | `mediasoup-rtc-forwarding.sh check` fails when `roomlerd` listens on the public IP inside the range | `roomler-ai-deploy`, run by the weekly audit |

⚠️ **The overlay's default port band (43648–44415, derived per machine) sits inside
the RTC range.** A new serving host needs the pin, or it holds a direct path only while
it happened to open the flow itself. That was
[#1665](https://github.com/gjovanov/roomler-ai/issues/1665): after a roll, both hosts sat
on DERP. The tells:
- `roomler why <host>` shows the direct candidate at 100 % loss;
- on the host, `conntrack -L -p udp --orig-port-dst <port>` shows `[UNREPLIED]` entries
  whose reply comes from the VM (`src=10.10.x.11`).

⚠️ **Never "fix" this by carving ports out of the DNAT.** mediasoup allocates from the
whole range, so a carve-out silently breaks every media transport that lands on a
carved port. That is the zero-media failure class above, one port at a time.

## Release pipelines (native fleet)

Tag-triggered GitHub workflows build, sign, and publish the native artifacts;
the server proxies the downloads and gets a cache-bust ping
(`POST /api/releases/refresh`) on publish:

| Workflow | Tag | Artifacts |
|---|---|---|
| `release-agent.yml` | `agent-v*` | Windows MSIs (perUser + perMachine) + `roomler-desktop` companion; Linux `.deb`/tarball (x86_64 **and** aarch64); macOS `.pkg` (arm64) |
| `release-tunnel.yml` | `tunnel-v*` | `roomler` CLI: Windows zip, Linux tarball + `.deb`, macOS universal tarball |
| `release-setup.yml` | `setup-v*` — cut **automatically at every `agent-v*` commit** by `release-agent.yml`'s `dispatch-setup-release` job (FR-84 S1; repo variable `SETUP_LOCKSTEP=false` disables it) | The install wizard: Linux/macOS tarballs, signed Windows EXE zip — all three or none |

⚠️ **The server reads one page of the newest 100 releases, and recovers by tag
any family that page lacks** (`crates/modules/fleet/src/releases.rs`, #2468).
Before that recovery, a family that ships less often than ~100 of the others
fell off the page, and every route serving it 404'd. `tunnel-v0.3.0-rc.266`
(2026-07-28) was then the newest tunnel release. From about 09-07 every
tunnel-client install (the wizard's tunnel role, `install.ps1 -Role
tunnel-client`, `install.sh --role tunnel`) and `roomler self-update` failed
with `404 no release matching version=latest`, for six weeks, unnoticed. The
tell is `GET /api/tunnel/latest-release` answering `[]`. The refresh report's
`newest` read those two families by list position, not version, until the
same fix.

Every `agent-v*`, `tunnel-v*` and `setup-v*` release cut since #599, merged
2026-08-23, carries a `.sha256` and a GPG `.asc` for each artifact. Its SLSA
provenance is a GitHub attestation, not a release asset: check it with
`gh attestation verify <file> --repo gjovanov/roomler-ai`. ⚠️ Those cut
before #599 have only `.sha256`, and the tunnel lane cut nothing between
`tunnel-v0.3.0-rc.266` of 2026-07-28 and `tunnel-v0.4.149` of 2026-10-21, so
until 10-21 its newest release had no `.asc` and no provenance. Releases are
published non-prerelease so `/releases/latest` stays resolvable for the fleet's
auto-updaters. `/api/setup/{windows,linux,macos}` serve the newest `setup-v*`,
so the wizard a new install downloads is only as current as the last lockstep
roll — verify one by its tag, `git ls-remote origin 'refs/tags/setup-v<V>'`
(the agent-v<V> commit; the tag is lightweight, so a `^{}` pattern lists nothing), and `gh release view setup-v<V> --json assets`. The
recipe, the re-run after a failure, and why the release no longer records a
`targetCommitish` (#2013) are in the `ship-it` skill §6.

## Reading production Mongo

⚠️ **Never `kubectl exec -i mongodb-0 -- mongosh`.** A client started inside the
database container counts against mongod's own 2 GiB limit. Run that way, an
unbounded read OOM-killed production Mongo on 2026-10-26. Every read goes through
`scripts/prod-mongo-read.sh`, which keeps the client in a throwaway container on
the build host and reaches `mongodb-0` through a `kubectl port-forward`. It
prints the pod's restart count and cgroup memory before and after, and proves its
teardown. The method, why it was chosen over a client pod, the query bounds the
server still needs, and every reader that uses it are in
[production-mongo-reads.md](production-mongo-reads.md).
