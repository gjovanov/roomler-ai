# Reading production Mongo — the client runs outside the database

Production Mongo is one standalone `mongo:7` pod, `mongodb-0` in namespace `roomler-ai`, and
its container may use 2 GiB. Every fleet read in this repository (`agent_logs`, `agents`,
`remote_sessions`) is a `mongosh` run against it. **Where that `mongosh` runs decides whose
memory it spends.** `kubectl exec -i mongodb-0 -- mongosh` starts it inside the database
container, so the client's heap and the database share that one 2 GiB limit. Run that way, an
unbounded read OOM-killed production Mongo on 2026-10-26. On 2026-11-10 two `$text` counts run
the same way took the container to within 2.3 MB of its limit
([#3632](https://github.com/gjovanov/roomler-ai/issues/3632)).

So every read now goes through one runner, which keeps the client in a container of its own on
the build host and reaches the database through a port-forward.

| | |
|---|---|
| The runner | `scripts/prod-mongo-read.sh` |
| From the dev box | `scripts/prod-mongo-read.sh --mars --yes SCRIPT.js` (or `-` for stdin) |
| On the build host | `scripts/prod-mongo-read.sh --kubectl --yes SCRIPT.js` |
| The path | `kubectl port-forward pod/mongodb-0 27017:27017 --address 127.0.0.1` |
| The client | a throwaway `mongo:7` container on the host network, its own 1 GiB limit |
| Refused | without `--yes` · while anything listens on port 27017 · on a host whose kubeconfig lacks the production context |
| Exit | 0 (or the script's own code) · 2 refused · 3 `mongodb-0` restarted or was OOM-killed · 5 teardown incomplete |

This page covers why the client must not run inside the database, how the runner works, what a
script sees, why this method won over a client pod, what it does not fix (the server's own
memory), every reader that uses it, and the production run that validated it.

## 1. Why the client must not run inside `mongodb-0`

A container's memory limit is one cgroup. Everything that runs in the container counts against
it, including a shell that `kubectl exec` started. mongod's own cache and mongosh's heap then
compete for the same 2 GiB. When the total cannot be reclaimed, the kernel's OOM killer acts
inside that cgroup, and on 2026-10-26 it took mongod (the container exited 137).

```mermaid
flowchart LR
    subgraph BEFORE["kubectl exec -i mongodb-0 -- mongosh"]
        direction TB
        subgraph CG1["mongodb-0's cgroup · 2 GiB"]
            M1["mongod<br/>cache + page cache"]
            S1["mongosh<br/>heap, result buffers"]
        end
    end
    subgraph AFTER["scripts/prod-mongo-read.sh"]
        direction TB
        subgraph CG2["mongodb-0's cgroup · 2 GiB"]
            M2["mongod<br/>cache + page cache"]
        end
        subgraph CG3["client container on the build host · 1 GiB"]
            S2["mongosh"]
        end
        S2 -->|"127.0.0.1:27017<br/>kubectl port-forward"| M2
    end
```

The two incidents differ, and the difference matters for what this change fixes:

| Date | What ran inside the container | What filled the cgroup | Outcome |
|---|---|---|---|
| 2026-10-26 | a version histogram written as `find({deleted_at: null}).toArray()` over every `tunnel` collection that carried a version field, which included the per-flow audit log | **the client's heap**: every document held in mongosh at once | mongod OOM-killed (exit 137), about 80 s with no database. Every database-backed request failed while `/health` stayed 200. It recovered on its own, and no data was lost |
| 2026-11-10 | two `countDocuments({$text: {$search: '"…"'}})` phrase counts over `agent_logs` | mostly **the server's page cache**: a phrase of common words pulled most of the collection through it | `memory.current` reached 2,145,165,312 of 2,147,483,648 (99.9 %). Nothing was killed, and it fell back within seconds |

Moving the client out removes the first kind entirely: a runaway client now meets its own 1 GiB
limit, in a cgroup where mongod is not. It does nothing for the second kind,
which §5 covers.

⚠️ `kubectl top pod` read the same figure before and after the 2026-11-10 spike and never
showed it. The container's own `/sys/fs/cgroup/memory.current` and `memory.events` did, which
is why the runner reads those (§2).

## 2. How the runner works

```mermaid
sequenceDiagram
    autonumber
    participant Dev as dev box
    participant Host as build host (mars)
    participant K as kube-apiserver
    participant DB as mongodb-0
    Dev->>Host: one roomler ssh, the runner + script.js as a tar on stdin
    Host->>Host: --context pinned, and refused if the kubeconfig lacks it
    Host->>DB: before: restart count, one cat of memory.current / .max / .events
    Host->>K: kubectl get secret, one key per call, decoded into mode-600 files
    Host->>K: kubectl port-forward pod/mongodb-0, bound to 127.0.0.1:27017
    Host->>Host: the listener on 27017 must be this run's forward (ss -p)
    Host->>Host: docker run mongo:7, host network, 1 GiB, mongosh preamble.js script.js
    Host-->>DB: the read, through the forward
    Host->>Host: teardown: forward stopped, port free, container gone, files gone
    Host->>DB: after: restart count and the cgroup again
    Host-->>Dev: stdout = the script's output, stderr = the runner's lines
```

| Step | What it does | Where |
|---|---|---|
| The context | Every `kubectl` carries `--context`: `$ROOMLER_KUBE_CONTEXT`, else the production cluster's context on mars. The context's existence is checked against the local kubeconfig before any call reaches a cluster | `scripts/prod-mongo-read.sh:110-121` |
| `--mars` | Packs the runner and the script into one tar and runs `--kubectl` on mars over a single `roomler ssh`. A device limits SSH requests per caller, so one call is better than several | `:160-179` |
| Before | The restart count, then `memory.current`, `memory.max` and `memory.events` in one `cat` inside `mongodb-0`. That exec reads three files and starts no client | `:186-205` |
| The port | Refused when anything already listens on 27017, because every read connects to `127.0.0.1:27017` | `:206` |
| Credentials | `kubectl get secret mongodb-secret` with a `go-template` per key. Only the key's NAME is an argument, and the value flows from the pipe into a mode-600 file in a mode-700 directory | `:240-247` |
| The preamble | Opens `db` on the app database through the forward, `directConnection=true`, `authSource=admin` | `:249-255` |
| The forward | The `kubectl` binary itself, backgrounded, so `$!` is the forward's own pid. Up when its log says `Forwarding from 127.0.0.1:27017`. The listener on the port must carry that pid | `:257-271` |
| The client | `docker run --rm --network host --memory 1g --memory-swap 1g --pids-limit 256`, the two directories mounted read-only. The container's shell reads the credential files into its own environment, so `docker inspect` does not show them | `:273-284` |
| Teardown | Once, on every exit, including an interrupted run: removes the container, stops the forward, deletes the files, and prints proof of each. An incomplete teardown exits 5 | `:217-237` |
| After | The restart count and the cgroup again. A restart or a new `oom_kill` exits 3, and the run's output counts as harm, not data | `:286-296` |

⚠️ **The cluster is named, never inherited.** A run on a machine whose current context is some
other cluster must not reach that cluster, not even to fetch credentials for it. On a host
whose kubeconfig has no production context, every entry point is refused after one local
`kubectl config get-contexts -o name`. The other readers pin their own `kubectl` calls from
`prod-mongo-read.sh --print-context` (`scripts/fr97-caps-census.sh:28`,
`scripts/fr138-roll-read.sh:172`).

## 3. What a script sees

The same as inside `mongodb-0`, so a read written for that runs unchanged:

| | Inside `mongodb-0` (before) | Through the runner |
|---|---|---|
| `process.env.MONGO_INITDB_ROOT_USERNAME` / `_PASSWORD` / `MONGO_INITDB_DATABASE` | the pod's `envFrom: mongodb-secret` | the same secret, read into the client container's environment |
| The server | `127.0.0.1:27017`, mongod itself | `127.0.0.1:27017`, the forward |
| `db` | none (`--nodb`): the script connects itself | already open on `roomler2` (`--db NAME` for another), and a script that connects itself still can |
| How mongosh takes the script | on stdin, as a REPL, line by line (the by-hand recipes), or as a file copied into the pod (the census, the shadow report) | always as a FILE (`mongosh --nodb --quiet preamble.js script.js`) |
| A setting such as `FR65_SINCE` | `env NAME=VALUE mongosh …` inside the exec | `--env NAME=VALUE` on the runner. `MONGO_*` and `PMR_*` are refused, and a value is a docker argument on mars, so never a secret |

Reading the script as a file removes a trap of the stdin recipe. mongosh fed on stdin evaluates
line by line, so a line that parses on its own runs on its own. A `.replace(…)` or `.limit()`
on the next line is then read as a REPL keyword and silently dropped, and once that left a
masking function as the identity, so raw ids reached a transcript. A file is parsed whole.

## 4. Why a port-forward, and not a client pod

| | Port-forward + a client container on the build host | A short-lived client pod in `roomler-ai` | `kubectl exec` into `mongodb-0` (retired) |
|---|---|---|---|
| Client memory counts against mongod | no | no | **yes** |
| The scripts change | not at all: they already connect to `127.0.0.1:27017` with `MONGO_INITDB_ROOT_*` | every connect line moves to the service's name | — |
| Created in the cluster | nothing | a pod, an image pull on whichever node it lands on, perhaps beside the database | nothing |
| Where the credentials go | through the build host: files mode 600 in a mode-700 directory, mounted read-only, deleted on every exit | stay in the cluster (`valueFrom: secretKeyRef`) | stay in the pod |
| Topology | `mongodb-0` is a standalone (no replica set), so a direct connection through the forward needs no discovery | the service | — |
| Cleanup to prove | forward, port, container, files: the runner proves all four | the pod | — |

The port-forward wins because the scripts run byte-for-byte as they did, and nothing is
scheduled into the cluster. Its cost is the credentials passing through the build host. They
never reach an argument list, a log or the output (§7 checked each), and they are deleted on
every exit. Either method leaves the StatefulSet, the secret and the service untouched.

## 5. The server still pays: bound every query

The runner moves the CLIENT out. The query itself, its index scan, any sort, and every page it
touches still run in mongod, inside the 2 GiB. That is the 2026-11-10 kind, and only the query
can prevent it:

- **Size a collection first.** `db.<coll>.estimatedDocumentCount()` reads metadata and scans
  nothing. `agent_logs` held 354,193 batches on 2026-11-10.
- **Start with an indexed `$match`** (`created_at`, `tenant_id`, `pairing_id`, …), then `$limit`,
  `maxTimeMS` and `allowDiskUse: false`. Fold on the server (`$group`, `$count`) and project only
  the fields you need. Never `find().toArray()` on a collection you have not sized, and never
  generalise a read over "every collection with field X": an audit log carries the same field
  names as a small collection.
- **A `$text` phrase costs as much as its commonest word.** The index scan is an OR over the
  phrase's words, and the phrase filter then runs on every document fetched. So common words
  ("session", "request", "media") pull most of `agent_logs` through the cache. Prefer an indexed
  `$match` on `created_at` and a `$filter` on `lines.msg`, as the census and the shadow report
  do (`docs/rate-control.md`).
- **A `$limit` on a sorted per-agent read can cut the window without telling you.** Slice by day
  and `countDocuments` each slice first, so a truncated day shows.

## 6. Who uses it

| Reader | What it reads | How it runs |
|---|---|---|
| `scripts/rtp-reach-read.cjs` | how far the RTP path reaches (`docs/encoders.md`, "Reading RTP's reach") | `scripts/prod-mongo-read.sh --mars --yes scripts/rtp-reach-read.cjs \| grep -o 'OUT .*'` |
| `scripts/resource-watch-read.cjs` | FR-134's hourly handle lines (`docs/resource-watch.md` §3) | the same, with `scripts/resource-watch-read.cjs` |
| `scripts/handover-shadow-read.cjs` | FR-22 Part 5's hand-over records, the shadow races and the hand-overs that were done, read against the bar (§9) | the same, with `scripts/handover-shadow-read.cjs`. `--env HANDOVER_TENANT=HEX` narrows it to one org's devices |
| `scripts/peer-close-census.cjs` | what a peer's close did, across the fleet: closes given up by a clock jump, and tunnel sweeps that held the control loop (§10) | the same, with `scripts/peer-close-census.cjs`. Paced and gated: `--env CLOSE_EXPLAIN=1` first, then one day, then the week |
| `scripts/socket-budget-read.cjs` | FR-162's socket hours: for each socket role, how many identities peaked at how many sockets, and what the budget did or would have done (§11) | the same, with `scripts/socket-budget-read.cjs`. `--env SOCKETS_HOURS=1` adds one line per hour, pod and role |
| `scripts/netchange-read.cjs` | FR-165's network changes on up to four devices, one query each: what each netstate line said, and each race set against the change that started it (§12) | the same, with `scripts/netchange-read.cjs` and the mode, the window, the org and the devices as `--env NETCHANGE_*`. `NETCHANGE_MODE=plan` first, then `read` |
| `scripts/fr65-stall-census.sh` + `.cjs` | FR-65's stall census (`docs/stall-watch.md` §7) | `--mars --yes` ships the census and the runner in one `roomler ssh`. `--kubectl` hands the census to the runner (`scripts/fr65-stall-census.sh:93`) |
| `scripts/rc-shadow-report.sh` + `.cjs` | FR-63's shadow report and its verdict: the flip criterion's agreement, and FR-148's under-drive clause (per class, spent ≤ 1.25 × shadow in ≥ 90 % of the clean windows at the class's gate, 2 Mbit/s direct and 0.5 Mbit/s constrained, over ≥ 20 sessions), whose thresholds were published on 2026-11-02, before the seven-day read (`docs/rate-control.md`) | the same shape (`scripts/rc-shadow-report.sh:142`) |
| `scripts/fr97-caps-census.sh` | FR-97's capability words by OS | on mars. The aggregation goes to the runner on stdin with `--db` (`scripts/fr97-caps-census.sh:78`). It no longer reads the app's database URL, which holds the password, from `roomler2` |
| `scripts/fr138-roll-read.sh` | FR-138's roll read | the same (`scripts/fr138-roll-read.sh:539`). `--mars` ships itself and the runner in one `roomler ssh` |
| `scripts/rc-path-report.sh` + `.cjs` | FR-148's path report: what a session opened at beside what its pair had carried (§8). With `--timeline`, `scripts/rc-path-timeline.cjs`: one device's window, line by line (§8a) | the same shape (`scripts/rc-path-report.sh:236`). `--mars` ships both files and the runner in one `roomler ssh` |
| By hand | the growth-observability field check, the `rc.connect` mining in `docs/remote-control.md`, the pairing audit in `docs/device-pairing.md` | `scripts/prod-mongo-read.sh --mars --yes - <<'JS'` … `JS`, with `db` already open |

```bash
# A by-hand read: size first, then a bounded, indexed query. `db` is open on roomler2.
scripts/prod-mongo-read.sh --mars --yes - <<'JS'
print('OUT agent_logs ~' + db.agent_logs.estimatedDocumentCount());
db.agent_logs.aggregate([
  { $match: { created_at: { $gte: new Date(Date.now() - 3600 * 1000) } } },
  { $limit: 5 }, { $project: { _id: 0, source: 1, n: { $size: '$lines' } } },
], { maxTimeMS: 30000, allowDiskUse: false }).forEach(r => print('OUT ' + JSON.stringify(r)));
JS
```

**What still runs inside a Mongo container, and why it stays:** `scripts/migrate-tier-policy.sh`
and `scripts/migrate-tier-policy-recover.sh`. They are a one-shot storage migration from
2026-05, and their only in-container call is a `mongorestore` into another namespace's
database. That is a write by a restore tool, run during a planned migration, not a read of
production, so it keeps its own recipe.

## 7. Validated on production, 2026-11-10

One read-only run through `--mars`, 12:27:33Z–12:28:03Z: `estimatedDocumentCount()` on
`agent_logs` and one `$match` on the last hour with `$limit` 5. Nothing else.

| Measure | Before | During | After |
|---|---|---|---|
| Result | | | `agent_logs` ~354,193 · 5 rows (7 lines) · mongosh 2.8.1 against server 7.0.30, `db` = `roomler2`, no replica set |
| `mongodb-0` `memory.current` | 1,592,307,712 (74.1 % of 2,147,483,648) | 1,592,479,744 | 1,592,475,648 (**+168 KB**) |
| `mongodb-0` restarts | 1 | | 1 |
| `memory.events` `max` / `oom` / `oom_kill` | 0 / 0 / 0 | 0 / 0 / 0 | 0 / 0 / 0 |
| The client container | | 180.3 MiB of its own 1 GiB | gone |
| The password in an argument list | | 0 of 394 processes | |
| … in `docker inspect`, the forward's log, the output | | 0 · 0 | 0 of 18 output lines |
| Teardown | | | forward stopped and port 27017 free, container gone, credential files gone: all yes |

The client held 180 MiB while the database's container grew by 168 KB. Run the old way, those
180 MiB would have counted against mongod's own limit. A positive control kept the zeros
honest: the same password grep matched the run's own credential file once.

## 8. FR-148's path report

`scripts/rc-path-report.sh` + `.cjs` read the agents' own lines in `agent_logs` and print, per
remote-desktop session, what it opened at beside what its pair had already carried, and the
plan's target beside the encoder's applied rate. Per pair, they print the trail of writes to
the rate memory, each marked inferred. They also print what the path carried while bytes waited
to be sent (the `path delivery` lines, #3968), when a session changed path, whether its picture
ever left the slow-link profile, and whether the entry it opened with was measured and was the
pair's (the P1 line, #3969). Since FR-148 P0 step 4b-9 they read the open-time train's line
too: for each session, whether the train ran before its first frame, why it did not, or that the
session wrote no line, and for each ran line its estimate, its hand-off and its window and
acknowledgements ("The open-time train", below). Three flags count the failures FR-148 fixes.
It is P0's first instrument, and AC1 reads the two reference chains through it
(`docs/fr/FR-148-path-measured-plan-follows.md` §2). What each column means, and what the lines
cannot tell, is in the script's header. This section is the read's contract with production.

| Bound | What it is | Where |
|---|---|---|
| Window | at most 8 days, read as one query per day | `scripts/rc-path-report.cjs:2611` |
| Index | pinned with `hint`: `created_at_1` for the fleet and for `--agent` alone, `tenant_id_1_agent_id_1_created_at_-1` for one agent of one `--tenant`, `tenant_id_1_source_1_created_at_-1` for any other `--tenant` read. Each returns the batches in `created_at` order, so the `$sort` is no blocking SORT stage | `scripts/rc-path-report.cjs:2641` |
| Time | `maxTimeMS` 240,000 per query | `scripts/rc-path-report.cjs:2646` |
| Memory | `allowDiskUse: false`. After the `$match`, only streaming stages: a `$project` whose `$filter` keeps the lines of the fourteen messages read (`LINES`), `$unwind`, and a `$project` of 84 named fields: the 41 `FIELDS`, the train's 41 own fields, taken from its line alone (`TRAIN_ONLY`), and the two that leave transformed | `scripts/rc-path-report.cjs:2530` |
| Cost | every batch in the window is examined once. `agent_logs` held 354,193 batches over its 7 days on 2026-11-10 (§7), so a 7-day run examines about 350,000 documents, about 50,000 per daily query, through the index | — |
| What leaves | the matching lines' named fields only. The memory key leaves as its carrier half and the controlling user as the last 6 hex of its id: no address, no host name, no person's name. The P1 line's key leaves the same way. The train's own fields leave from its line alone, through a `$cond` on the line's message: each is a number, a tuple of counts, `true` or `false`, a word of its field's closed set, or `none` | `scripts/rc-path-report.cjs:2538`, `:2536` |

The runner prints `mongodb-0`'s restart count and memory before and after the read, and a
restart fails the run (exit 3), as for every reader in §6.

The two lines added on 2026-11-17 change nothing the read examines: the `$match` is the same.
What leaves grows by one `path delivery` line per pump per 10 s, about a fifth more lines than
an FFmpeg session's heartbeats and a tenth more than a VP9-444 session's, and by at most one P1
line per pump start. Agents built before #3968 and #3969 write neither, and their sessions read
`–` in the new columns.

The fields added for FR-148 P0's standing queue change nothing the read examines either: the
`$match` and the message filter are the same, and the `$project` names three more fields,
`queued` and `standing_ms` from the `path delivery` line and `relay_transport` from the carrier
line. Each is a count, a pair of milliseconds or a word, never an address. An agent built before
them writes none, and its sessions read `standing queue: –, relay no line`.

| Term | Rule | Constant |
|---|---|---|
| Pair | the agent, the controlling user and the carrier class. The viewer's device and network are not read, because the lines carry them only as addresses (FR-148 §9 O1) | — |
| Demonstrated rate | for every run of K consecutive heartbeat windows of one pump, all with a delivered rate and all clean, the run's lowest rate; the pair's is the highest of those in the window. A lower bound on what the path carries, never its capacity | `DEMO_K`: K = 15 FFmpeg heartbeats (about 2 s each) or 30 VP9-444 ones (about 1 s), a run of about 30 s |
| Clean window | the viewer reported an age, and it sat less than 70 ms over its floor | `AGE_SLACK_MS`, which the self-test checks against `encode/ratectl.rs` |
| F1 | the opening (the first heartbeat's `target_bps`) is below 0.5 × the pair's demonstrated rate in the window. AC6's line, 0.85 ×, is counted beside it, against the window and against what the pair had shown before the session opened | `F1_RATIO`, `AC6_RATIO` |
| F2 | the target's max is at least 1.5 × its min, the session lasted at least 5 min, and the encoder's applied rate (`maxrate_bps`, and the rate-apply counters) moved 0 times | `F2_SPREAD`, `F2_MIN_SESSION_MS` |
| Backlogged max | the highest backlogged rate among the pair's `path delivery` lines in the window: a rate the path carried while the sender had more to send, a floor like the demonstrated rate and never a capacity. F1's table counts the openings against it in a row of its own, which is not F1's verdict | — |
| Change of path | the pump's relay flag turns, or a carrier line or an ICE line repeats with another value, dated from the opening at the first heartbeat on the new side. A session keeps the class of its last carrier line, so its delivery lines and demonstrated runs count only on that side, and a line whose 10 s straddle a turn counts nowhere. A VP9-444 pump has no flag, so its lines and runs are never split by side | `MAX_CHANGES`: 8 kept per session, the rest counted |
| F3 | judged on a session that opened with the slow-link profile, had a size and frame rate at its opening, and lasted at least 5 min. Raised when its plan stood above 1,000,000 bit/s for at least 60 s in a row (an open at or below that engages the profile) and no heartbeat's picture was both larger and faster than the opening: AC14 asks for both back | `SLOW_LINK_PROFILE_BPS`, checked against `rate_profile.rs`; `F3_MIN_SESSION_MS`, `F3_RUN_MS` |
| At nominal after | for a session that opened on a relay below 3,000,000 bit/s (`relay_max_bps`'s default), the first heartbeat on the relay whose target reached it, or "left the relay first" | `RELAY_NOMINAL_BPS`, checked against `encode/mod.rs` |
| Entry at the open | the entry the open was seeded with. A P1 line goes to the same agent's earliest pump start in the 5 s after it. "Opened without the pair's entry" is an FFmpeg pump that started on a relay with no entry, although the pair's last write with evidence before it, at most 7 days old, left one. It is inferred, as the trail is: the key may have differed, no key may have formed, or the daemon may have run under another user's data directory | `OPEN_LAG_MS`; `MEMORY_TTL_MS`, checked against `rate_memory.rs` with its `<=` |
| Standing queue (the session row) | `standing queue: queued <q> of <n> samples, standing <p50>/<max> ms, relay <transport>`. Over every `path delivery` line of the session that carries `queued`, whatever its side, since a queue is the path's and not the pump's flag's: q is the sum of `queued`, n the sum of the line's samples (`delivery_samples`), and p50 and max are over each line's highest standing (`standing_ms`). A sample is queued when it acknowledged enough bytes to count and its least acknowledgement delay stood 250 ms or more over the session's least ([rate-control.md § The standing queue](rate-control.md#the-standing-queue-what-a-tcp-carrier-holds)). A session with no such line reads `–`, and a line none of whose samples counted gives no standing | — |
| Relay transport | the last carrier line's `relay_transport`: what carries the agent's own TURN allocation, `udp`, `tcp` or `tls`; `none` when the agent's candidate is no relay, though the browser's may be; `unknown` when the agent could not say, and for a word this build does not know. A session whose carrier line lacks the field, or that has none, is `no line` | `RELAY_TRANSPORTS` |
| Devices: the relay transport and the standing queue | per agent, its sessions by relay transport (udp, tcp, tls, none, unknown, no line), and by carrier class the sessions with a standing queue (at least 3 queued samples) of those whose lines carried the fields. One queued sample is no standing queue | `SQ_SESSION_MIN` |

**The open-time train (FR-148 P0, step 4b).** With `ROOMLERD_PATH_PROBE=open` the agent writes
one `path train (FR-148 P0, 4b)` line a session once the train's task has ended, and a follower
writes one at each join ([The line](rate-control.md#the-line)). The report's section of that name
reads it. The line changes nothing the read examines: the `$match` is the same, the message
filter takes one more message, and the train's own fields leave from its line alone, so a field
of one of those names on any other line stays in the database. An agent before the line, or one
under `off` (the default), writes none.

| Term | Rule | Constant |
|---|---|---|
| The session's train | `ran` when the session has a ran line, whatever else it carries; `skip only` when it has skip lines alone; `no line` when it has neither: an agent before the line, `off`, or a line the read did not take. The sessions read are those with a DC-pump heartbeat or a train line. The section counts them for each agent that wrote a line, the others summed; lists each skip line and counts it under its `why`, in the code's order, a word this build does not know under its own name; and names each session with no line on the agents that wrote one. A line uploaded twice counts once | `TRAIN_LINE`, `TRAIN_NAMES`, `TRAIN_WORDS`, checked against `media_probe.rs` |
| A ran line | four tables, each field named as the line names it and printed as it wrote it: bit/s, bytes, and whole milliseconds rounded down. `none` is a value the line says does not exist, never 0, and `–` a field it does not carry. The estimate: `end`, `stop`, the edges, `min_rtt_ms`, `rounds`, `duration_ms`, `written`, and `others_bytes` with its share of `written` (over 5 % marked). The hand-off: `reset`, `reset_refusal`, `losses_after_stop`, `cwnd_at_handoff`, `first_frame_after_ms`, the gauges at the stop, the train's own losses and `span_ms`. The window and the acknowledgements: `rwnd_start`, `rwnd_min`, `ssthresh_at_start`, `acks`, `ack_gap_max_ms`, `step_gap_max_ms` and the yield: `min_rtt_ms`, `control_wait_max_ms`, `control_wait_least_ms`, the verdict, the fall and `control_found_ms`. Then the rest of the line. `first_write_ago_ms` (4b-10) is read and not printed: it places the train's span, which is the timeline's to draw (§8a). The uploader stores `ran` as a bool and `written` as a 64-bit integer, every other field as text | `TRAIN_STORED`, checked against `emit_train` and the uploader |
| The rate on the wire | on a ran line with `carrier=turn_udp`, `unit=sctp_payload_bps` and `message_len=1200`, each edge divided by FR-148 D42's 0.925: the rate on the wire, a shaper's count, that the payload reading stands for. D42 states no factor for any other carrier, so no other carrier's edge converts, nor one on another packet size or a line with no reading, and the cell says why | `D42`: its 1,200 bytes checked against the vendored SCTP's first MTU less the headers in `media_train.rs` |
| The yield against its bar | `control_wait_max_ms` against FR-148 D87's bar, exact since step 4b-10: 100 ms plus `control_wait_least_ms`, the least the rule held at the step before the one that read the longest stand, a step's gap allowed. `past` or `within` only where no rounding of the fields to whole milliseconds can turn it, and `cannot tell` in the 2 ms between. `control_wait_least_ms=none` says no SACK had set a least by that read: a stand under 100 ms reads `within`, and a longer one `no bar: before the first SACK (O29)`. A line from before 4b-10 carries no such least, and is judged as before against `min_rtt_ms`, the least at the stop, which only falls: its bar is never above the one the rule held, so `within` is certain and `past` a lead, not a miss, and each verdict on such a line carries the words `a lead: the line holds no earlier least`. Beside the verdict, the fall, `control_wait_least_ms` less `min_rtt_ms`: how far the least fell from that step to the stop. And `control_found_ms`, when the train first held the session's control channel, counted per agent in a table of its own: from the start (0), later, never (`none`), or a line from before 4b-10 that does not say. A line with no control channel read, or one from before 4b-10 with no `min_rtt_ms`, is not judged | `YIELD_AFTER_MS`, checked against `media_probe.rs`'s `YIELD_AFTER`; `TRAIN_4B10` |

**Rehearsed, not run on production.** On 2026-11-16 the self-test's invented sessions (both
reference chains and a healthy session) went into a throwaway `mongo:7` as 254 batches. The
mongosh read, the Node read of its own `--rows` output and the Node read of the fixtures agreed
exactly, in Markdown and in JSON, and both flags read RAISED. `--explain` read an index scan
with no SORT stage for all six combinations of `--tenant` and `--agent`. The rehearsal found
two faults, fixed before the first push. A heartbeat batch that reached the read after a later
one was counted as a new pump, and is now a replay. `--docker` with no other option handed
`docker exec` an empty argument as its container name.

**Rehearsed again on 2026-11-17, not run on production.** The self-test's fixtures, now with
`path delivery` lines, a change of path, the slow-link profile and a P1 line, went into a
throwaway `mongo:7` as 650 batches. The mongosh read (2,047 lines in 8 daily queries), the Node
read of its own `--rows` output and the Node read of the fixtures agreed exactly, in Markdown and
in JSON, and F1, F2 and F3 read RAISED. `--explain` read an index scan with no SORT stage for all
six combinations of `--tenant` and `--agent`. The functions that build and run the query
(`pipelineFor`, `runMongosh`, `connectDb`, `rowOut`) did not change; only the named fields and
the message filter grew. The container needs `MONGO_INITDB_ROOT_USERNAME` and `_PASSWORD` at its
start: without them the seed loads, and the read stops at "No connected database".

```bash
node scripts/rc-path-report.cjs --self-test                     # 212 cases: both chains, the rule's and the flags' edges, the path's lines, the standing queue and the relay transport, the open-time train's line (a ran line ended by each stop, a skip line for each why, a session with none, the line's names and words read from the agent's source, D42's factor, the yield's bar with O29's case and a line from before 4b-10, the fall, where control was found, its fields leaving from its line alone), privacy, the seed
node scripts/rc-path-report.cjs --fixtures > seed.ejson          # the self-test's fixtures as agent_logs batches
bash scripts/rc-path-report.sh --docker NAME --seed seed.ejson   # the rehearsal, against a mongo:7 you started with MONGO_INITDB_ROOT_* (an --env-file)
bash scripts/rc-path-report.sh --mars --yes --label HEX=CORPLAP-1 --label HEX=CORPLAP-2   # the fleet read: the last 7 days
bash scripts/rc-path-report.sh --mars --yes --rows > rows.ndjson; node scripts/rc-path-report.cjs rows.ndjson   # the same, re-read offline
```

⚠️ `agent_logs` deletes a batch 7 days after it arrives. Read a chain before its first batches
turn 7 days old.

### 8a. One device's window, line by line (`--timeline`)

The report above folds the fleet into one row per session. `--timeline` reads the other way:
one agent of one org over a window of at most 24 h, with every FR-148 line in time order, so a
target move, a pipe state, a stall, a T3-rtx expiry, the mesh relay's drops, the open-time
train's line and the path memory's close can be read in sequence (`scripts/rc-path-timeline.cjs`).
It gives field evidence for AC2 (the train's line beside the delivery lines of its span: FR-148
D86), AC3, AC4 (whether a drop on the relay path fires the mesh relay's T3-rtx expiries, and which
drop: FR-148 D52), AC6 to AC8, AC13, AC22, AC23, O10 and O11, and judges none of them. Message
texts and field names come from the call sites below, and the self-test checks each message's
text against the agent's source.

```bash
node scripts/rc-path-timeline.cjs --self-test     # 359 cases: every line kind, the counters, the relay transport and the standing queue, the model row's measured source (its own row when it changes), why the target moved (every cause, its words read from the agent's source; a heartbeat's count; an older agent's lines with neither), the T3 lines (by the count; a one-packet window with no T3 in its line, the train's or a stall's, apart; an older agent's line by its window; the rule's premises read from the vendored SCTP's and the agent's source) and the /derp lines (their messages and fields read from derp.rs, 1,228 bytes and 25 s from the source, the pairing inside 25 s, outside it, before the line and across a reconnect, an older agent's line printing -), the drop line and the shed line it replaced, each cause, the viewer node's lines and a T3 line across which no count moved ("none moved"), the relay kept in the database (synthetic lines through the server's projection, evaluated, then --rows and the report; each layer alone; a leaky read caught; both nodes' reads), both generations of the memory lines, the open-time train's line (its two forms' fields in emit_train's order, the budget fields as the delivery line writes them and where the span lies, all read from the agent's source; the agent test's own lines, a ran line ended by each stop, a skip line for each why and a word this build does not know, each printed as written; the span placed from first_write_ago_ms, and at or before its line on a line from before 4b-10, the budget rows beside it, a verdict outside it flagged, a ran line with no span_ms; the session and device rows; --rows), masking (in --rows too, and one last 4 hex taken twice), TRUNCATED, the query's shape, a field added in one place, the window's forms, the wrapper's refusals
bash scripts/rc-path-report.sh --timeline --mars --yes --tenant HEX --agent HEX \
     --from 2026-11-18T07:00:00Z --to 2026-11-18T18:15:00Z         # one device, one window
bash scripts/rc-path-report.sh --timeline --mars --yes --tenant HEX --agent HEX \
     --from ISO --to ISO --viewer-agent HEX [--viewer-tenant HEX]   # and the viewer node's /derp lines
bash scripts/rc-path-report.sh --timeline --mars --yes --tenant HEX --agent HEX \
     --from ISO --to ISO --rows > rows.ndjson
node scripts/rc-path-timeline.cjs --intervals rows.ndjson          # the same rows offline, every heartbeat interval
bash scripts/rc-path-report.sh --timeline --docker NAME --seed seed.ejson --tenant HEX --agent HEX --from ISO --to ISO   # a rehearsal on §8's seed
```

| Section | Lines read | What it prints | Serves |
|---|---|---|---|
| Carrier | `session carrier recorded (FR-102 P9c)` (`agents/roomlerd/src/session_carrier.rs:947`), `per-session ICE path detected` (`agents/roomlerd/src/carrier_rank.rs:282`), `rc ICE: overlay …` (`agents/roomlerd/src/peer.rs:522`), `rc ICE: carrier rank (FR-148 P4)` and its 10 s line (`agents/roomlerd/src/rc_overlay.rs:359`, `:752`) | each line at its time, the carrier line with its `relay_transport`: what carries the agent's own TURN allocation (FR-148 P0); when the carrier was recorded, counted from the session's first line | AC22, AC23, O11 |
| Encoder | `ffmpeg encoder opened (…)` (`agents/roomlerd/src/encode/ffmpeg/encoder.rs:1702`), `FR-148: the QSV encoder opened at QVBR…` (`:3597`), `ffmpeg open_as_with rejected the quality options…` (`:2025`) | every open with its size, frame rate and cap, a later open as `REOPEN`, the QVBR open's rate and cap, each rejected option set | AC13 |
| Rate | `FFmpeg DC pump heartbeat` and `VP9-444 DC pump heartbeat` (`agents/roomlerd/src/peer.rs:10699`, `:5573`) | the sent bit rate and frame rate from the cumulative `bytes_written` and `frames_sent`, per minute (each interval with `--intervals`). A counter that drops is a new pump or a reopen, and the interval across it is not rated. Every change of `pipe_state`, `readings_refuted` or `link_unoffered` is its own row, with `pipe_measured` | AC6, AC8 (the opening), AC22 (transit-stalled windows) |
| Target | `VP9-444 set_bitrate (AIMD)` and `VP9-444 AIMD decrease (DC buffer over high watermark)` (`agents/roomlerd/src/peer.rs:5188`, `:5377`), `FFmpeg DC pump set_bitrate (AIMD)` (`:9893`), the two lines where a held FFmpeg target goes to the encoder once the scene is quiet, `FFmpeg DC pump: deferred bitrate scheduled (background rebuild)` and `FFmpeg DC pump: deferred bitrate applied at quiet` (`:9933`, `:9946`), and each heartbeat's `target_moves` (`:5513`, `:10496`) | each move a target line hands out as its own row, `a -> b bps why=…`, with `why` as the line carries it ([Why the target moved](rate-control.md#why-the-target-moved-fr-148-p0--every-move-of-the-live-target-says-why)) and the FFmpeg line's `deferred`. A line from an agent before 0.4.230 carries no `why` and prints "(reason: not logged)". A change a heartbeat shows with no target line is its own row, with that heartbeat's `target_moves`; a held target landing prints as `held b bps …` with its `why`, and is no new move | FR-148 P0's move causes (#4161) |
| Delivery | `path delivery (FR-148 P0, shadow, ≈10s)` and `path model (…)` (`agents/roomlerd/src/media_delivery.rs:94`, `:1960`) | each window with stalled time as a row, and each window with a queued sample as a `queue` row with its `queued`, `standing_ms`, `inflight`, `cwnd`, `rwnd_low` and `ack_ms` (`:1896`); each window with an SCTP loss or a one-packet window as a `loss` row with its `span_ms`, `stalled_ms`, `acked_bytes`, `loss` (fast retransmissions, T3-rtx expiries), `cwnd` and `pending_high` (`:1889`, `:1904`, `:1903`), with `; T3` when `loss` counts a T3-rtx expiry, and on a line without `loss` (an agent before 0.4.227) when `cwnd`'s low is one packet: 1,228 bytes, the vendored SCTP's MTU (`crates/vendored/webrtc-sctp/src/association/mod.rs:62`), the window an expiry sets (`association_internal.rs:2642`). A line whose `loss` counts no T3 with a one-packet window prints `; one packet, no T3` and is no T3 line (FR-148 O26): that window outlives its expiry while no SACK grows it (`association_internal.rs:1471`), and the open-time train's window handle writes it from a snapshot, or onto a window, an expiry left (`crates/vendored/webrtc-sctp/src/association/windows.rs:159`, `:191`); the windows, the stalled ones, their share and the longest stall; the windows with a queued sample, the windows that carry the standing queue's fields, and the highest standing; `viewer_rx_bps` with its basis and age, `model_capacity_bps` with its basis, `model_floor_push_back`, `model_rule` (`agents/roomlerd/src/media_delivery.rs:2039`, `:2044`), `model_fell` (FR-148 D50, #4231) and `pipe_measured_by` (the measured reading's source: `goodput`, `budget` or `arrival`; FR-148 D51 B4g), as a row where a basis, the push-back, the rule, the fall or the source changes, or a rule or a fall starts anew (its start, the line's time less its age, moves over 1 s) | AC3, AC4, AC22, O11 |
| /derp | `overlay derp: carrier frames dropped (stale, full, backpressure, unrouted)` (`agents/roomlerd/src/derp.rs:255`, FR-148 D52), which the /derp WS owner's keepalive tick writes when any of its four counts moved (`DropLine::due`, `:232`; every 25 s from the connect: `:56`, `:462`, `:527`), and the line it replaced, `overlay derp: shed stale carrier frames (queue age bound)`, which an agent before D52 writes when its one count moved; the owner's lifecycle lines: `/derp WS connected + registered` (`:460`), `registration send failed` (`:446`), `suspend/resume detected` (`:489`), `no inbound frames within the RX deadline` with the agent itself frozen (`:504`) or the WS half-open (`:512`), `keepalive ping failed` (`:533`), `/derp WS closed` (`:607`), `/derp connect failed` (`:615`), `the load balancer has no pod for this org yet` (`:623`) and `/derp connect timed out` (`:629`) | each drop line as a `drops` row with the four counts, each the relay node's drops since its mux started (`dropped_stale`, `dropped_full`, `dropped_backpressure`, `dropped_unrouted`), and each count's move since the line before (`since_last` the stale count's, as on the shed line, then `full_since_last`, `backpressure_since_last` and `unrouted_since_last`); each shed line as a `shed` row with `dropped_stale` and `since_last`; each lifecycle line as a `derp` row with a state word (`connected`, `registration-failed`, `suspend-resume`, `frozen`, `half-open`, `ping-failed`, `closed`, `connect-failed`, `lb-no-pod`, `connect-timed-out`) and the counts it carries (`napped_s`, `silent_s`, `paused_s`, `lived_ms`, `wait_ms`, `left`; the closed line's `lived_ms` and `wait_ms` are its session's life and the wait before the next dial, #4802). The lines name no session, so each prints in the session its time falls in. On the mesh relay (carrier `derp`) each T3 row says, for each node read, which line that told a move (a drop line with a count moved, or a shed line with `since_last` above 0) comes nearest: within 25 s after it, only before it inside its span, or `none moved`; which causes moved in it (`stale`, `full`, `backpressure`, `unrouted`); and whether a lifecycle line falls between. With `--viewer-agent` the viewer's node, the other end of the mesh relay pair, is read over the same window for its /derp lines only, and its rows print as `v.drops`, `v.shed` and `v.derp`; a T3 row across which no count moved on either node ends `no count moved on either node: a hold, or a loss below the overlay`. The relay node's name and a failed connect's error stay in the database (What leaves, below) | AC4 |
| Open path | `path open (FR-148 P0, O10)` (`agents/roomlerd/src/media_delivery.rs:2074`), once a pump at its first media write (`agents/roomlerd/src/peer.rs:5414`, `:10237`) | each line at its time with every field it carries; the session's first one in its summary, and the device's sessions counted by `open_path` | O10 |
| Path memory | `FR-148 P1 path memory: the pair's entry at the open` and `…: what the close wrote` (`agents/roomlerd/src/media_pair_memory.rs:48`, `:50`), `FR-148 P1 rate memory: …` (`agents/roomlerd/src/encode/rate_memory.rs:182`) | every field the line carries, as it is, so a field or a `why` value added later prints too. Both generations read. Release 0.4.225's close carries `samples_not_counted` only; #4029 adds the counted and set-aside counts and `taken_why`, and FR-148 D46 B2 `samples_counted_p1` and `samples_counted_p3` (`CLOSE_FIELDS`, `agents/roomlerd/src/media_pair_memory.rs:1396`) | AC7, O7 |
| Keepalive | the heartbeat's `frames_keepalive` and `keepalive_bytes`, counted per window (`agents/roomlerd/src/media_window.rs:333` resets them) | frames, bytes, and bytes per frame beside `maxrate ÷ fps ÷ 8` | AC13 |
| Train | `path train (FR-148 P0, 4b)` (`agents/roomlerd/src/media_probe.rs:2038`), written by `emit_train` (`:2305`) under `ROOMLERD_PATH_PROBE=open`, and the delivery line's budget fields `train_held`, `budget_held`, `budget_rate_bps` and `budget_still` (`agents/roomlerd/src/media_delivery.rs:1909`, `:1912`), which it writes when the budget is not `off`, `train_held` only in a session that holds the train's state (`:1875`) | each line at its time as a `train` row, its fields named as the line names them and printed as it wrote them. A ran line prints `pump`, `entry`, `ran`, `end`, `stop`, `low_bps`, `high_bps`, `carrier`, `duration_ms`, `written`, `t3_expiries`, `losses_after_stop`, `cwnd_at_handoff`, `reset`, `reset_refusal`, `first_frame_after_ms`, `budget`, `lane`, `span_ms` and `first_write_ago_ms`, and where its span lies. Since step 4b-10 the line carries `first_write_ago_ms`, the time from the train's first write to the line's build (`TrainLine::of`, `agents/roomlerd/src/media_probe.rs:2292`), which `train_then_line` writes with no wait between (`:2667`): its first write lies at the line's time less `first_write_ago_ms`, and its span ends `span_ms` after that. A line from before 4b-10 prints `first_write_ago_ms=-` and is placed as before: it is built once the task's `run` has returned (`TrainLine::of`, `:2243`), after the span closed (`close_span`, `:1126`) and the restore's follow, bounded at 5 s after the stop (`RESTORE_FOR`, `:106`), ended. So its span ended at or before the line and at most 5 s before it, and its first write lies between the line's time less `span_ms` and 5 s, and the line's time less `span_ms`. A ran line with `span_ms=none` places no span. A skip line prints `pump`, `entry`, `ran`, `why`, `carrier`, `budget` and `lane`. Each delivery line that carries a budget field and whose window can meet a placed span prints them as a `budget` row (FR-148 D86: the span's acknowledged bytes in `budget_rate_bps`, its verdicts in `train_held` and its `budget_still`), and so does one whose `train_held` counts a verdict wherever it lies, ending `train_held counts a verdict, and its window meets no span placed` or `…, and no span is placed` | AC2, D86, O26 |

A field a line does not carry prints `-`, never 0. The heartbeat is matched at the start of its
message. The capture-timing line `system-context capture: worker-side scrap frame() timing
(compare to pump heartbeat …)` (`agents/roomlerd/src/system_context/capture_pump.rs:612`) names
"pump heartbeat" in its text but carries none of the heartbeat's fields. It is counted apart, and
the code gives it no byte count. A query that matched "pump heartbeat" anywhere in the message
printed `undefined` and NaN for it.

| Summary | Numbers |
|---|---|
| Per session | start, end and duration; the sent rate over the whole session, after its first 30 s and over its last 60 s; the frame rate; the opening target; the highest target; the share of time at the encoder's cap (`target_bps` equal to the heartbeat's `maxrate_bps`) and at 3 Mbit/s or more; the moves on the target lines by `why` (`moves 4: increase(app-limited) 2, open 1, decrease(stall)+ceiling(plan) 1`), beside every move the heartbeats counted (`target_moves`) by `why` with the heartbeats that carry it, and the held targets landing beside the changes a heartbeat showed with no target line (FR-148 P0); the heartbeat windows by pipe state; the delivery windows with a queued sample, beside those that carry the standing queue's fields, and the highest standing (FR-148 P0); the open path, `ssthresh` and `rwnd` at the first write, from the session's first open line (a session with more says how many); on the mesh relay (carrier `derp`, FR-148 AC4): the delivery lines with a T3 and the T3 expiries counted, beside the lines that carry `loss`; the stalled lines with a T3, with no T3 but a one-packet window (FR-148 O26), with neither, and carrying neither `loss` nor `cwnd`; and the T3 lines by each node's nearest drop line with a count moved (or shed line with `since_last` above 0): within 25 s after, only before inside the line's span, or none moved, each with how many had a /derp lifecycle line between; the causes that moved in those lines, by node; and, with `--viewer-agent`, the T3 lines across which no count moved on either node; the open-time train (FR-148 P0, step 4b): its lines, the ran ones and the skip lines by `why`, then the delivery lines beside a span placed (`-` when none is placed), those whose `train_held` counts a verdict, and of those the ones beside no span placed |
| Per device and window | sessions; sessions by carrier, from the agent's lines and from the server's record (`remote_sessions.carrier`); sessions with the carrier rank on that rode `turn` (AC22's "N of N"); stalled delivery windows and `transit-stalled` heartbeat windows over all sessions; path-memory closes by `wrote` and `why`; O7's counted samples by window state and each set-aside count, summed over the closes that carry them, beside the number of closes that do not; sessions by open path (O10): `cookie_echo`, `init_ack`, `unknown` and `unread`, beside the sessions with no open line; the same mesh-relay counts over every session on the mesh relay, with their delivery lines, their stalled ones and their `transit-stalled` heartbeat windows (FR-148 AC4); the /derp lines of every relay node, the agent's and the viewer node's apart: the drop and shed lines with each cause's moves summed, and the lifecycle lines by state; sessions by the open-time train's line: ran (a ran line, whatever else), skip lines only, and no line, with the skip lines by `why` |

| Bound | What it is | Where |
|---|---|---|
| Scope | one `--tenant` and exactly one `--agent`, and both ends of the window. With `--viewer-agent`, one more agent, the viewer's node, read for its /derp lines only, under `--viewer-tenant`'s org or else `--tenant`'s (a node uploads its lines under its primary enrollment). The wrapper refuses anything else, and `--json`, before it looks at the target: an option given twice, a `--viewer-agent` or `--viewer-tenant` that is not a 24-hex id, either one without `--timeline`, a `--viewer-tenant` without `--viewer-agent`, and a window end that is not `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS[.sss]]` with `Z` or `+HH:MM` (JavaScript would read a time without a zone in the zone of the machine running the read). The read checks the same, and refuses a viewer agent that is `--agent`, and every value bound for `--mars`'s remote command line is plain characters only | `scripts/rc-path-report.sh:176`, `:132`, `:187`, `:158`, `:179`, `:181`, `scripts/rc-path-timeline.cjs:1743` |
| Window | at most 24 h from `--from` to `--to`. A longer day is read in parts | `scripts/rc-path-timeline.cjs:1756` |
| Index | `tenant_id_1_agent_id_1_created_at_-1` (`crates/modules/fleet/src/lib.rs:945`), pinned with `hint`. Both leading keys are equalities, so the index serves the `$sort` on `created_at`. The viewer node's read is the same pipeline on its own org and agent, with the same hint, and `--explain` prints its plan apart | `scripts/rc-path-timeline.cjs:1601`, `:1792` |
| Match | `tenant_id`, `agent_id`, and `created_at` from 10 min before the window to 10 min after it (a batch is stored after its lines). Each line's `ts` is then compared as a BSON Date. A line whose batch was stored outside that range, uploaded over 10 min late or stamped by a clock over 10 min fast, is not read and leaves no mark, so the report's header prints the range read (`batches read: stored … -> …`) | `scripts/rc-path-timeline.cjs:1552`, `:1566`, `:1414` |
| Memory | `allowDiskUse: false`. After the match only streaming stages run (`$project` with `$filter`, `$unwind`, `$project`, `$limit`), with no `$group`. The second `$project` picks each line's fields by its kind, a `$switch` on its message, one row at a time; the viewer node's read keeps only the /derp kinds in both | `scripts/rc-path-timeline.cjs:1538`, `:1543` |
| Time | `maxTimeMS` 240,000, each read | `scripts/rc-path-timeline.cjs:1601` |
| Rows | `$limit` of 60,000 + 1 by default (`--limit` up to 200,000, one bound in the wrapper and the read). A read that reaches it prints `TRUNCATED` at the top and bottom of the report, and in `--rows`. Rows come in the order their batches were stored, so the cut misses every batch stored after the last one read, and some of their lines can be older than the last time printed: narrow the window or raise `--limit`. The viewer node's read has the same `$limit` of its own, and its own `TRUNCATED` | `scripts/rc-path-timeline.cjs:1597`, `:1403`, `:1667` |
| What leaves | a line's own kind's named fields only (`FIELDS`, by the row that prints them: a field added to a line kind is one entry there; `fieldsOf` adds the session's id). The read picks a line's fields by its message, as the fold picks its kind, so a field named for one kind never leaves from another kind's line. The /derp lines' `relay` (the drop line's, the shed line's and the lifecycle lines') names the relay node, a host, and a failed connect's `e` is an error text that can name the relay's address: both stay in the database (`KEPT`). The read is not built if either is named, every /derp field leaves only as a number, `--rows` keeps a line to its kind's fields again, and the self-test fails on each of these, and on a /derp line the agent writes with a field the reader neither names nor keeps. The viewer node's read takes its /derp lines only (`DERP_KINDS`), through the same projection, and `--rows` keeps its rows to those kinds again. The ICE line's `relay` leaves: it is a yes or no. The two path-memory lines leave their fields minus every key that could name an address, a host or a person. `viewers` leaves only as a number: the rank line's count, never the overlay-auto line's list of viewer addresses. `why` and `target_moves` leave as written: the agent builds both from fixed words and counts only (`agents/roomlerd/src/encode/aimd.rs:211`, `agents/roomlerd/src/encode/governor.rs:94`, `:141`), never an id, an address or free text, and the self-test fails when a line the timeline reads writes any other `why`. The train's line leaves the fields its row names (`FIELDS.train`) as written: past the session's id, each is a number, a tuple of counts, `true` or `false`, `none`, or a word an enum of the agent's returns (`emit_train`, `agents/roomlerd/src/media_probe.rs:2305`); the delivery line's budget fields are numbers and tuples of numbers. Ids and the memory's `key_id` print as their last 4 hex, in the report and in `--rows` alike; an id whose last 4 hex another id took earlier in the same read prints with `~2` after them, so two sessions never merge. Every printed line, and every string `--rows` prints, is scrubbed of addresses and 24-hex ids. So `--rows` carries the named fields masked and scrubbed, plus the window, the agent's last 4 hex, the limit and the server's carrier record, and its offline re-read renders byte for byte as the direct read | `scripts/rc-path-timeline.cjs:441`, `:524`, `:423`, `:1523`, `:1525`, `:1635`, `:1588`, `:665`, `:1630`, `:682`, `:2240`, `:353` |
| Carrier record | one `$group` by `carrier` over this agent's `remote_sessions` created in the window, on `agent_id_1_created_at_-1` (`crates/modules/remote/src/lib.rs:309`), `maxTimeMS` 30,000. That is tens of rows a day | `scripts/rc-path-timeline.cjs:1611`, `:1618` |

The estimate is for a ten-hour window with eight hours of FFmpeg sessions. That is about 14,400
heartbeats (one every 2 s), 2,880 delivery and 2,880 model lines (one each every 10 s), 960
capture-timing lines (one every 30 s of capture) and a few dozen other lines a session: about
21,200 rows. That is about 11 MB through `--rows` (about 600 bytes a heartbeat, 300 for the
others), and a report of a few thousand lines. The documents examined are this agent's batches in
the window, about 6,000 at ten a minute while a session runs, all through the index. A VP9-444
pump doubles the heartbeats. The target lines add one for each move a pump writes a line for: an
increase at most every 5 s, a ×0.85 at most every 500 ms and only while congested above the floor
(`agents/roomlerd/src/encode/aimd.rs:96`, `:93`), and a bound's move when its number crosses the
target, which a measured bound does at most once a window of about 1 s. A session that climbs and
backs off writes a few a minute; even one a second for all eight hours adds 28,800 rows of about
200 bytes, about 50,000 rows in all, under the default limit. The /derp lines add a drop line at
most every 25 s per relay node while it drops (`agents/roomlerd/src/derp.rs:56`): 1,440 in the
ten hours if it never stops, about 300 bytes each, and a few lifecycle lines a reconnect, about
150 bytes each. That is about 51,500 rows with one relay node, still under the default limit.
The train's line adds one row a session under `ROOMLERD_PATH_PROBE=open`, and a follower's one
at each join: under 1,024 bytes a ran line and about 200 a skip line, as the agent writes them.
Picking a line's fields by its kind runs on the rows read, never on the documents examined, which
do not change. `--viewer-agent` adds one more read, bounded the same way: that agent's batches in
the window through the same index, its drop and lifecycle lines only, at most 1,440 a relay node
in ten hours and a few a reconnect.

What the lines cannot tell:

- **Why a target moved, on an agent before 0.4.230.** Its target lines carry no `why` and its
  heartbeats no `target_moves`, so its moves print "(reason: not logged)". From 0.4.230 each
  target line says why ([Why the target moved](rate-control.md#why-the-target-moved-fr-148-p0--every-move-of-the-live-target-says-why)),
  and each heartbeat counts every move the governor handed out since the heartbeat before it
  (`record_applied`, `agents/roomlerd/src/encode/governor.rs:2318`; `take_moves`, `:2255`).
- **When a move with no target line happened.** The pumps write a target line for only some
  moves: the FFmpeg pump only when the number changed and not for the tick a rebuild's open runs
  first, neither pump at the gate's skip, the FFmpeg pump not at a send overflow, and the VP9-444
  pump writes a re-apply only with a quality change. Such a move is in the next heartbeat's
  `target_moves`, with its `why` but not its time, and prints at that heartbeat when the target
  there differs. So over a session read whole, the moves on its target lines are at most the
  heartbeats' total, plus the moves after a pump's last heartbeat, unless a heartbeat line was
  lost on upload.
- **Which session owns a line that names none.** The encoder lines and the rate-memory line carry
  no session id. Such a line goes to the session whose lines span its time, from 10 s before the
  session's first line to 30 s after its last; when two sessions qualify, the later-started one
  wins. Otherwise it is counted as being in no session.
- **Whether a session ended.** A session whose last line falls within 30 s of the window's end
  prints as open at the window's end.
- **Which relay node a /derp line came from.** Its `relay` names the node (`central`, or a
  regional relay's host) and stays in the database, so the lines of a device on two nodes read as
  one device's, while each node counts and ticks its own drops.
- **Whether a drop fired a T3.** A drop line tells the drops since the line before at the
  keepalive tick after them: every 25 s from the /derp WS's connect, later when a blocked send
  holds the tick up. A delivery line counts the T3 expiries of its ≈10 s. So the pairing says only
  that a drop could have come first. A tick that falls between a drop and the delivery line's
  write tells the drop before the line, and such a T3 line counts as "only before, inside the
  line's span", apart from the 25 s after. The relay server's own drops (a frame for an
  unregistered destination, or one a full destination queue refused) are in the relay's log,
  the central relay's or a regional relay's
  ([every drop on the relay path](overlay-communication.md#every-drop-on-the-relay-path-and-where-it-reports-fr-148-d52)),
  and a lost SACK and a loss below the overlay are in no line.
- **The viewer node's drops, without `--viewer-agent`.** An inbound drop on the viewer's node
  (`backpressure`, `unrouted`), or an outbound one on its way back, is in no line the agent writes.
  The viewer's node uploads its lines under its primary enrollment, so a node in another org than
  the agent's is read with `--viewer-tenant`. An agent before D52 writes the shed line only: its
  `full`, `backpressure` and `unrouted` drops are in no line.
- **A T3 count, on an agent before 0.4.227.** Its delivery lines carry no `loss`, so its T3 lines
  show only by the one-packet window, and their count prints `-`; a stall that outlives its
  expiry's line reads as a T3 line again in each line it spans. A line whose samples were read
  without SCTP's gauges carries neither `loss` nor `cwnd`, and its stall counts apart.
- **Where a one-packet window with no T3 in its line came from.** An expiry in a line before it (a
  stall the timer's backoff stretches past the line, or a quiet stretch: the window grows only
  with chunks waiting to be sent), an expiry no sample held (before the session's first sample, or
  inside the open-time train's span, whose samples FR-148 D86 drops), or the train's own write
  (FR-148 O26). The train's line, `path train (FR-148 P0, 4b)`, counts the expiries of its train
  and its span (`t3_expiries`, `losses_after_stop`) and says its `reset` and the window at the
  first frame's release (`cwnd_at_handoff`), but not the window it wrote. The timeline prints
  those on the train's row, in the same session, and ties no delivery line's one-packet window to
  them: the line does not say the window it wrote, and one from before step 4b-10 places its span
  only to within 5 s.
- **When the train's span began, on a line from before step 4b-10.** Such a line carries
  `span_ms` and its own time, and no time of the span's. The timeline places the span back from
  the line's time (Train, above), on the premise that the line is written once the task's `run`
  has returned; a line written later puts the span earlier than placed. Since 4b-10 the line's
  `first_write_ago_ms` places the span to the millisecond, on the agent's own clock. The age is monotonic and the line's time is the wall clock's, so a wall-clock step between the first write and the line moves the span by that step (FR-148 D93). A delivery
  line whose `train_held` counts a verdict outside every span placed says so on its `budget` row,
  and the session's summary counts it.
- **The model's push-back, rule and fall, on an agent before FR-148 D46 B2, D48 (#4191) and D50
  (#4231), and the measured reading's source before D51 B4g.** Its model lines carry no
  `model_floor_push_back`, `model_rule`, `model_fell` or `pipe_measured_by`, which print `-`, as the
  agent's own `-` (none yet) does.

**Rehearsed, not run on production.** On 2026-11-18 a throwaway `mongo:7.0.45` held 624 invented
batches (2,219 lines), with the indexes the fleet and remote modules declare on `agent_logs` and
`remote_sessions`. The seed put two sessions of one device in the window, and lines of another
device, of the same agent id under another org, of another day, and one stored 25 min after its
time. `--explain`, and an `executionStats` explain of both pipelines, read an index scan on the
hinted index, with no COLLSCAN, no SORT stage and no rejected plan. The read printed the 1,613
lines the seed put in the window and none of the others, the late-stored line included.
`--limit 100` printed `TRUNCATED` at the top and the bottom, a window with nothing in it printed
0 rows, and `--rows`, with and without `--limit 100`, rendered offline byte for byte as the direct
read, with no address and no 24-hex id in it. The seed was loaded with mongosh, not through
`--seed`. The `--mars` branch has not run against production.

**The kind-aware read, rehearsed on a real server (FR-148 AC4, 2026-11-21).** The self-test
evaluates the read's two `$project` stages as the server would (`serverRows`,
`scripts/rc-path-timeline.cjs:1978`) on synthetic agent lines, the /derp lines among them with a
relay host, an IPv4 and an IPv6 relay address and a failed connect's error, and renders what comes
back through `--rows` and the report. The same lines, with two lines the read must not take, went
as 8 batches through `--seed` into a throwaway local mongo:7 (7.0.40). The server's rows, read
before any cut of the client's, equal the self-test's evaluation row for row and field for field
(11 rows). No relay host, address or error text was in them, in `--rows` or in the report, and
`--explain` printed `PROJECTION_SIMPLE <- FETCH <- IXSCAN(tenant_id_1_agent_id_1_created_at_-1)`
with no blocking SORT stage. That seed was written for the rehearsal: §8's seed
(`rc-path-report.cjs --fixtures`) still has no /derp line and no `loss`, so a re-run needs them
added to it. This read has not run against production.

## 9. FR-22's hand-over records, read against the bar

At a MAJOR network change a daemon also dials a replacement control socket, times it against
the old one's answer, and closes it unused
([real-time.md](real-time.md#the-control-socket-at-a-network-change-fr-22-part-5)). Each race
leaves one line in `agent_logs`. `scripts/handover-shadow-read.cjs` reads up to 7 days of
them and judges the bar of FR-22 P5a, which decides whether the hand-over may go on to act
([the spec](fr/FR-22-time-to-first-frame.md)).

At `act` (P5b) a race hands over where the old socket is still silent at the rule's moment, and
the same line records it, with three fields more. A loop whose hand-overs keep going wrong is
held, and the hold writes a WARN line of its own. The read takes both lines, so one pass reads a
fleet of mixed versions and levels, and for a host at `act` it is P5b's acceptance read too
(**Reading a host at `act`**, below).

```bash
scripts/prod-mongo-read.sh --mars --yes --env HANDOVER_EXPLAIN=1 scripts/handover-shadow-read.cjs | grep -o 'OUT .*'   # one day's plan; reads nothing
scripts/prod-mongo-read.sh --mars --yes scripts/handover-shadow-read.cjs | grep -o 'OUT .*'
node scripts/handover-shadow-read.cjs --self-test          # the fold, the query's shape, index and plan, and the window, on invented races and holds (75 checks)
node scripts/handover-shadow-read.cjs --fixtures           # those races and a hold as `agent_logs` batches: a rehearsal's seed
node scripts/handover-shadow-read.cjs --fixtures-agents    # and their devices' rows
```

**The query is the stall census's** (`scripts/fr65-stall-census.cjs:850`), with
another pattern and other fields (`pipelineFor`, `scripts/handover-shadow-read.cjs:254`).
Unlike the census it pins its index (`hintFor`, `scripts/handover-shadow-read.cjs:280`), as
`scripts/rc-path-report.cjs` pins its own (§8). And it matches only the batches a daemon
uploads (`source: agent`): the record is the daemon's own line.

```mermaid
flowchart LR
    W["the window<br/>8 days at most"] --> D["one query a day<br/>maxTimeMS 240 s, no disk use"]
    D --> M["match and sort on created_at<br/>over a pinned index"]
    M --> F["filter: the lines whose msg<br/>starts with either phrase"]
    F --> P["project: the record's<br/>19 fields and a hold's mark"]
    P --> K["limit: one race past<br/>the day's cap"]
    K --> C["the client folds and judges,<br/>or refuses a day over the cap"]
```

**Which index a read is pinned to.** Every key before `created_at` is an equality of the
match, so each index returns a day in store-time order and the `$sort` never blocks. All
three are the fleet module's (`crates/modules/fleet/src/lib.rs:942`).

| The read | Its index |
|---|---|
| the fleet (no `HANDOVER_TENANT`), with or without `HANDOVER_AGENTS` | `created_at_1`, the collection's TTL index |
| one org | `tenant_id_1_source_1_created_at_-1` |
| one device of one org | `tenant_id_1_agent_id_1_created_at_-1` |
| several devices of one org | the org's: on the device index they would need a merge |

A hint the server does not hold fails the read with an error and no verdict. That is the
wanted end: on another index the day would be sorted in memory.

**The plan before the read.** `HANDOVER_EXPLAIN=1` prints the collection's size and the plan
the server chooses for the window's first day, and reads nothing (`queryPlanner`). The
wanted answer is an `IXSCAN` on the pinned index and `OUT blocking-sort none`. A first read
of production, and any read after an index change, starts with it. `HANDOVER_EXPLAIN=stats`
also runs that one day and prints what it examined. It is refused without `HANDOVER_URI`, so
it is a rehearsal's and never production's.

⚠️ **Never a `$text` phrase here.** Its index scan is an OR over the phrase's words (§5), and
"control" alone is in enough lines to pull most of the collection through the cache. The
self-test fails a pipeline that holds `$text`.

⚠️ **A day over the cap is refused, never read short.** A day's pipeline ends one race past
`MAX_RACES_A_DAY` (`scripts/handover-shadow-read.cjs:88`; 100 000: a loop starts one race a minute at the most, so this is some
seventy loops racing through a whole day). When a day returns more, the read prints
`OUT STOPPED day …` and ends with an error and no verdict. A daemon that writes records
without end is a finding of its own, and a day cut at the cap would be a verdict over part
of it. Narrow the read with `HANDOVER_TENANT` or `HANDOVER_AGENTS` to find what writes them.
The devices' rows are read 500 at a time.

| Setting (`--env NAME=VALUE`) | What it does |
|---|---|
| `HANDOVER_SINCE`, `HANDOVER_UNTIL` | the window, by the batches' store time (ISO 8601). Default: the last 7 days. Over 8 days is refused (`windowOf`, `scripts/handover-shadow-read.cjs:324`) |
| `HANDOVER_TENANT`, `HANDOVER_AGENTS` | one org (hex), and devices of it (hex, comma-separated): a lab cell's read |
| `HANDOVER_URI`, `HANDOVER_DB` | another server and database: a rehearsal's. Never a production address, which holds a password and would sit in an argument list |
| `HANDOVER_EXPLAIN` | `1`: the plan of the window's first day, and no read. `stats`: that day is also run and what it examined is printed; refused without `HANDOVER_URI` |

| Line | What it says |
|---|---|
| `OUT est-batches …` | the collection's size, from its metadata |
| `OUT plan …` | with `HANDOVER_EXPLAIN`: the stages of one day's query, the outermost first |
| `OUT blocking-sort …` | with `HANDOVER_EXPLAIN`: `none`, or `YES` for a `SORT` stage in the plan or a `$sort` the server left in the pipeline. `YES` is a finding: the read is not run |
| `OUT examined …` | with `HANDOVER_EXPLAIN=stats`: the index keys and the batches that one day's plan examined, and how many it handed on (batches, where the plan ends before the pipeline's own stages) |
| `OUT day …` | one day's query: how many races it returned, and how many holds when there were any, and how long it took |
| `OUT STOPPED day …` | a day over the cap: nothing is judged, and the read ends with an error |
| `OUT race …` | one race: its line's time, its device's id, the daemon's version, the device's class, then the record's own fields |
| `OUT races … devices … stored …` | the window's size |
| `OUT dial …` | how the replacements' dials ended, a failed one by its kind and an HTTP answer by its status |
| `OUT dial_ms …` | `T`, over the dials that were ready |
| `OUT old …` | what the old sockets did first |
| `OUT hand-overs … wrong … cut-short … keeps …` | the races the rule handed over or would have; how many of those the old socket answered after; how many were watched for less than the bar's 15 s; and how many had a session to keep |
| `OUT acted … wrong … bye …` | P5b: the hand-overs that were done; how many of those the old socket answered after (bar 1 counts them with the rest); and after how many the server's goodbye to the replaced connection reached the old socket, which is never an answer. `\| not acted by …` follows when a race at `act` that the rule decided for did no hand-over: how many, by the daemon's word for why |
| `OUT holds …` | how many times a loop's hand-overs were held in the window: every hold, and none of them counted as a race |
| `OUT hold …` | one hold, the oldest first and 10 at the most: its line's time, its device's id, the daemon's version, the device's class and the loop's org |
| `OUT saved_ms …` | the old connection's end less the look: how much sooner than today's rule a hand-over would have come. A hand-over that was done is left out: its connection ended by the hand-over |
| `OUT bar-1 …` | the first verdict |
| `OUT bar-2 …` | the second verdict, with the loop and the window that read highest |
| `OUT by-device …` | the same count over a whole device, all its loops |
| `OUT class …` | the first bar again, for each class of device |
| `OUT version …` | the counts for each daemon version |

A query that runs out of its `maxTimeMS` throws, and the read ends with no verdict. It never
returns a part of a day as the whole.

**The verdicts** (`verdictWrong`, `scripts/handover-shadow-read.cjs:134`).

| Word | When |
|---|---|
| `HOLDS` | bar 1: 20 hand-overs or more, and at most 1 in 20 of them wrong. Bar 2: no loop over 3 hand-overs in the window |
| `FAILS` | bar 1: more than 1 in 20 wrong, on any count. Bar 2: a loop over 3 |
| `THIN` | bar 1 only: fewer than 20 hand-overs, none of them wrong. Too few to judge a 1-in-20 bar either way |
| `NO VERDICT` | no hand-over in the window |

**How it reads the bar, where the bar's words leave room.**

- **Bar 2 counts a loop, not a device.** A device in several orgs runs one control loop per
  org, and each races on its own, so one network change on a device in four orgs is four
  hand-overs. `bar-2` counts a loop (the device's row and the record's `org`; `keyOf`, `:75`), and
  `by-device` prints the count over all of a device's loops beside it. A daemon uploads its
  whole log on one row, its first enrollment's, so the row names the device. The host
  name's hash is used only for a batch that names no row: two devices that share a host
  name, clones or an image's default, would otherwise read as one loop.
- **The window is 635 s, not 600** (`busiest`, `scripts/handover-shadow-read.cjs:121`).
  A record's time is its line's, written when the race settled: within 35 s of its probe (the
  30 s watch and one pong's 5 s grace). Hand-overs that lie inside 10 minutes can so have
  lines up to 635 s apart. The read takes the wider window, and its count can only overstate.
- **A class is what a device's row records:** its OS, and `+ephemeral` for a throwaway node. A
  device whose row is gone reads `unknown`. A corporate desktop, a VM and a laptop behind a
  full-tunnel VPN are not on a row, so the `race` lines name each device for a reader who
  knows the fleet.
- **`cut-short` is the bar's blind spot, counted.** In shadow the old socket still ends by
  today's rule at about 20 s, so a look later than 5 s leaves less than 15 s to see an answer
  in, and a wrong hand-over among those can read as right. A high `cut-short` beside a low
  `wrong` is weak evidence. A hand-over that was done is never cut short: after it the old
  socket is read the whole 15 s past the rule's moment.
- **The window is by store time.** A device that was offline uploads its lines when it is back,
  so a record can be stored well after its race. Its line's own time is what `race` prints and
  what bar 2 counts by.

**Reading a host at `act`.** A race that handed over writes the same line as one that would
have, with `acted=true`, so both bars count it like any other: `wrong` has one meaning at both
levels, a frame on the old socket within 15 s of the rule's moment. `OUT acted …` says how many
of the window's hand-overs were done and how many of those were wrong. Its `bye` is how often
the server's goodbye to the replaced connection still reached the old socket: the hand-over's
own echo, which shows only that the path delivers to the device, and after a route change a
socket is often dead one way only, so it is never read as an answer. `not acted by` gives the
daemon's word for each race at `act` that the rule decided for and that did not hand over:
`held` (the loop is held), `no_window` (the connection keeps no session through its loss, so it
never hands over), `answered` (the old socket spoke between the rule's look and the loop's),
`token` (the device's token changed after the dial), `ended` (the connection ended first) or
`untaken` (the loop never came for the replacement).

**Holds, and P5b's acceptance read.** Three wrong hand-overs of one loop
inside 600 s hold that loop's hand-overs for an hour, in the daemon's memory only (a restart
forgets it), and the hold writes one WARN line. A held loop races as at `shadow`, and its records
say `why=held`. The read never counts a hold as a race: `OUT holds …` counts every one in the
window, and `OUT hold …` names the oldest 10 by device, version, class and org. For a host at
`act` the acceptance read is `OUT holds 0` over at least 20 MAJOR changes in that host's records
(`HANDOVER_TENANT` and `HANDOVER_AGENTS`, a window given both its ends), together with
`OUT bar-1 …`.

**Held to the daemon by a test.** The read finds a record by the start of its message and
reads it by its fields' names. A rename in the daemon alone would leave it with no race, and a
verdict over nothing. `the_reader_reads_the_record_the_daemon_writes`
(`agents/roomlerd/src/handover.rs:2509`) includes this script and fails unless its
phrase starts the daemon's message, its hold phrase starts the hold's, its field names are the
record's in a line's order, and its three times are the rule's.

**Rehearsed on a server, and run on production once for its before side (2026-11-29).** The
fold passes its checks on invented races: a wrong hand-over, a look too late for the bar's
15 s, a failed and a timed-out dial, one loop with four hand-overs in ten minutes, the
window's edge at 634 s and 635 s, and an empty window. A rehearsal against a throwaway
`mongo:7` that holds the fleet module's indexes and the seed
(`HANDOVER_URI=mongodb://127.0.0.1:PORT mongosh --nodb --quiet --file scripts/handover-shadow-read.cjs`)
read an index scan on the pinned index and `blocking-sort none` in each of the four shapes
of read, and its reads gave the seed's counts (25 checks). On production, before any release
wrote the record: `HANDOVER_EXPLAIN=1` read `created_at_1` with no sort stage, and one day
(2026-11-28) held 0 records, read in 313 ms. Both bars read `NO VERDICT (no hand-over)`. The
7-day read against the bar waits for the release and the image that carry Part 5a. Give a
hand-picked window both of its ends: the reader has no rest between its day queries, and a
window given by its start alone gets one more short query for its tail.

**Changed for P5b, and rehearsed again on 2026-11-30.** The rehearsal above read
the P5a script. This one's filter also takes the hold's phrase, its last `$project` adds the
`held` mark, its fold counts holds apart, and its seed adds four races at `act` and a hold
(16 batches, and 4 rows from `--fixtures-agents`). It ran on a throwaway `mongo:7` (server
7.0.31) that held the fleet module's indexes and the new seed, and each of its 39 checks
held. `HANDOVER_EXPLAIN=1` and `stats` read the pinned index with `blocking-sort none` and no
collection scan in each of the four shapes of read (the fleet, an org, a device, several
devices), and the plan mode ran no read. The reads of the seed gave every wanted line: 19
for the fleet and for an org, 14 and 15 for two devices, and 12 for a day that holds no
record. A read that asks for more than 8 days was refused ahead of any query. A later change
to the filter, to the last `$project` or to the seed owes the same rehearsal first. The
fold's counts over that seed are
`OUT races 15 devices 5 …`, `OUT acted 2 wrong 1 bye 1 | not acted by held=1 no_window=1` and
`OUT holds 1`.

**A rehearsal is fenced from production.** Its seed step writes, and the host it runs on may
hold a way into production: a cluster context, or the port-forward another read has open on
the loopback address. So the rehearsal's server is a container named for the run, with that
name as its hostname, on a port Docker picks, bound to 127.0.0.1. Ahead of the seed, the
server the URI reaches must report that hostname (`db.hostInfo().system.hostname`) and hold
no database of its own, and the call runs with `KUBECONFIG=/dev/null`. The container is
removed with its volumes (`docker rm -fv`): the `mongo` image declares two, and a removal
with no `-v` leaves both on the host.

## 10. The close census: what a peer's close did, across the fleet

A WebRTC peer's close that stalls, or that is given up, shows on no test host: it needs a path
that died under a live peer, or a computer that slept with one. The fleet meets both every
day, and every daemon uploads its lines with the batch's `agent_version` beside them.
`scripts/peer-close-census.cjs` reads up to 8 days of those lines and answers three questions.
The first two are asked of the builds before a fix and of the builds that carry it. The third
can be asked only of the builds that carry its fix.

| Question | The lines it reads | What it counts |
|---|---|---|
| **1. Was a close given up by a clock jump?** (#4593) A close has a 5 s budget and a 60 s ceiling. Awake, a session's two lines lie 55 s apart. Where the clock counts a sleep, both timers are spent while the computer sleeps, so the lines come together at the wake. Where the wake reads the ceiling first, the budget line is never written: the ceiling line stands alone, with its sweep's line right behind it | `peer close overran its budget`, `peer close did not finish within its ceiling`, and the line of a close that finished late | ceiling lines that ran their minute, and those a jump cut. On a build that counts the ceiling in 1 s steps: the closes that met a jump and still finished |
| **2. Did a tunnel sweep hold the control loop?** (FR-22 P5-0, #4586) At a control connection's end the daemon closes that connection's tunnel peers. Before P5-0 the loop waited for each close in turn. Since then the closes run on tasks of their own | `torn down agent tunnel peers on ws disconnect`, and the same device's connection lines near it | slow sweeps that `held` the loop, those that left it `free`, and the waits that are by design: a shutdown, a goodbye, and the closes before a sleep |
| **3. Did a connection end without its exit arm?** (#4592) A control connection ends through one of its exits, and each exit closes that connection's tunnel peers. A connection can also end on an error on its way out, past every exit. Since #4647 the org's loop owns the two maps of tunnel peers and closes what such an end leaves in them | `a connection ended without its exit arm` | those lines, the devices that wrote them, and the WebRTC and QUIC peers they name. A build before #4647 dropped the maps without a line, so it has no count: a zero speaks only for the builds with that net, and how many devices ran those is the server's to say |

```bash
scripts/prod-mongo-read.sh --mars --yes --env CLOSE_EXPLAIN=1 scripts/peer-close-census.cjs | grep -o 'OUT .*'       # both plans; reads nothing
scripts/prod-mongo-read.sh --mars --yes --env CLOSE_SINCE=2026-11-28T00:00:00Z --env CLOSE_UNTIL=2026-11-29T00:00:00Z scripts/peer-close-census.cjs | grep -o 'OUT .*' | grep -v '^OUT worst '   # one day first, both ends given
scripts/prod-mongo-read.sh --mars --yes scripts/peer-close-census.cjs | grep -o 'OUT .*' | grep -v '^OUT worst '     # the last 7 days
node scripts/peer-close-census.cjs --self-test             # the classifier, the fold, both queries, the plan gate and the pace (104 checks)
node scripts/peer-close-census.cjs --from-logs --version 0.4.240 --class windows FILE...   # a host's rolling log text, through the same classifier
node scripts/peer-close-census.cjs --fixtures              # invented lines as `agent_logs` batches: a rehearsal's seed
node scripts/peer-close-census.cjs --fixtures-agents       # and their devices' rows
node scripts/peer-close-census.cjs --want                  # the report those fixtures must give
```

```mermaid
flowchart TD
    G["the plan of the window's first day<br/>queryPlanner: nothing is read"]
    G -->|"it sorts, scans no index,<br/>or reads another index"| X["OUT STOPPED: nothing read"]
    G -->|"the pinned index, no sort"| C["a day: its batches,<br/>counted on the index alone"]
    C --> D["the day's query<br/>60 s at most, no disk use"]
    D -->|"over 60 s, or over<br/>200 000 lines"| Y["OUT STOPPED day: no count"]
    D -->|"30 s of rest,<br/>then the next day"| C
    D --> N["each slow sweep: its device's batches<br/>3 min before to 15 min after"]
    N --> A["the devices' rows,<br/>500 a read: the OS class"]
    A --> F["the fold: counts by build<br/>and by class"]
```

**The day query is §9's, with other patterns.** It matches a day of daemon batches by store
time, keeps the batches that hold one of six rare lines, and returns each such line as its
time, its first 64 characters and ten named fields (`pipelineFor`,
`scripts/peer-close-census.cjs:410`). It pins the same three indexes as §9, by the same rule
(`hintFor`, `scripts/peer-close-census.cjs:450`). A second read then fetches, for each slow
sweep, the connection lines of that sweep's device from the batches stored near the sweep's
own. A daemon uploads a batch every 5 s, so the line that ended the connection is seldom in
the sweep's batch. That read goes through the index that leads with the org and the device
(`NEAR_HINT`, `scripts/peer-close-census.cjs:435`).

**Gated before it reads.** Before the first day, the script asks the server for that day's
plan and prints it. It reads nothing when the plan sorts in memory, scans no index, or scans
another index than the pinned one (`planFault`, `scripts/peer-close-census.cjs:484`). It
prints `OUT STOPPED <the fault>: nothing read` and ends with an error. A pinned index the
server does not hold fails earlier, at the plan itself.

**Paced on production.** One query is in flight at a time, and the server rests between
them. A rehearsal (`CLOSE_URI`) runs without the pauses unless `CLOSE_PACE=1` asks for them.

| Bound | Value | Constant |
|---|---|---|
| a day's query | 60 s, no disk use. Over it, the read ends with `OUT STOPPED day … took over 60 s` | `DAY_MAX_MS`, `scripts/peer-close-census.cjs:135` |
| the lines of one day | 200 000. Over it, the read ends with `OUT STOPPED day … holds over 200000 lines` | `MAX_LINES_A_DAY`, `scripts/peer-close-census.cjs:122` |
| between two day queries | 30 s | `DAY_PAUSE_MS`, `scripts/peer-close-census.cjs:133` |
| before each small read (a day's count, a read near a sweep, the device rows) | 1 s | `SMALL_PAUSE_MS`, `scripts/peer-close-census.cjs:134` |
| the reads near slow sweeps | 400 reads, 4 000 lines a read, 60 s a read | `NEAR_READS`, `scripts/peer-close-census.cjs:129` |
| the window | 8 days | `MAX_WINDOW_DAYS`, `scripts/peer-close-census.cjs:110` |
| the device rows | 500 a read | `AGENT_ROWS_A_READ`, `scripts/peer-close-census.cjs:123` |

⚠️ **Never beside another read of production.** The pace holds one query in flight only for
this script. Two readers started together are two queries.

**A day says what it cost.** Each day prints
`OUT day <start> <n> lines in <ms> ms, of <b> batches in its range`. The batches are what the
day's query walks on its index. They are counted on the index's own keys, so the server
answers from the index and fetches no document (`countFilterFor`,
`scripts/peer-close-census.cjs:458`). A first read of production goes in this order:
`CLOSE_EXPLAIN=1`, then one day, then the 7 days. Read the one day's seconds and batches
before the week is started. Give the one day both of its ends, 24 hours apart: a window
given by `CLOSE_SINCE` alone ends when the script starts, a little later than the start was
worked out, and that tail becomes one more short day query with its own 30 s rest. The
week lasts several minutes by design: six rests of 30 s, and a rest of 1 s before each of
up to 400 small reads.

**What it prints, and what it never prints.** Counts by build and by the device's class (its
OS, as the device's row says it), and times in milliseconds. Never a line's text, a session's
id or a device's name. Only the `worst` lines name a device, by its row id: they stay on the
host that ran the read, and no public text carries them.

| Line | What it says |
|---|---|
| `est-batches N` | the collection's size, from its metadata |
| `plan …`, `blocking-sort …` | the plan of the window's first day: the index it scans, and whether a stage sorts in memory |
| `day <start> <n> lines in <ms> ms, of <b> batches in its range` | one day: the rare lines found, the query's time, and the batches its index holds in the day's range |
| `near reads R lines L sweeps not read U` | the second read: how many reads it made, the connection lines they returned, and the sweeps a bound left unread |
| `lines N devices D stored <since> to <until>` | the size of what was read |
| `budget <build> class=<c> <why>=<n> …` | the closes that overran their 5 s budget, by the reason their caller gave |
| `ceiling <build> class=<c> …` | the closes that met their 60 s ceiling: `ran` their minute, cut by a `jump` (the session's two lines are not 55 s apart), cut by a jump as `jump_alone` (no budget line of the session, and a sweep's line within 2 s behind the ceiling line), or `unpaired` (no budget line and no such sweep line). On a build with the step count: `steps_awake` and `steps_after_jump` |
| `late <build> class=<c> …` | the closes that finished late: `awake` or `after_jump`. On a build without the step count they are `old`, and `old_past_ceiling` where one took longer than its ceiling |
| `sweep <build> class=<c> …` | the tunnel sweeps: `quick`, and the slow ones as `held`, `free`, `waits` (by design) or `unpaired` |
| `net <build> class=<c> …` | the connections that ended without their exit arm (#4592), by the maps that still held a peer: `webrtc`, `quic` or `both` |
| `q1 …`, `q2 …` | the first two answers, each once for the builds before the fix and once for the builds with it. `q2` also gives the time from a sweep to the next dial |
| `q3 …` | the third answer, for the builds with the net: the connections that ended without their exit arm, the devices that wrote the line, and the peers the two maps still held |
| `worst <row id> …` | the devices with the most cut closes and held sweeps. Kept where the read ran |

**What it cannot see.** A sweep's connection lines are looked for in its device's batches from
3 min before the sweep's batch to 15 min after it. A sweep with no end line there, or with one
on both sides, counts as `unpaired`. One whose batches were not read (over the bound of reads,
or of lines in one read, or a batch that names no device row) counts as `not read`. Neither is
guessed. A daemon that could not upload, because its path was dead and the lines aged out of
its queue, is missing altogether. So every count is a floor.

| Setting (`--env NAME=VALUE`) | What it does |
|---|---|
| `CLOSE_SINCE`, `CLOSE_UNTIL` | the window, by the batches' store time (ISO 8601). Default: the last 7 days. Give both for a hand-picked window. Over 8 days is refused (`windowOf`, `scripts/peer-close-census.cjs:535`) |
| `CLOSE_TENANT`, `CLOSE_AGENTS` | one org (hex), and devices of it (hex, comma-separated): a lab cell's read |
| `CLOSE_URI`, `CLOSE_DB` | another server and database: a rehearsal's. Never a production address, which holds a password and would sit in an argument list |
| `CLOSE_EXPLAIN` | `1`: both plans and the gate's verdict (`OUT plan-verdict …`), and no read. `stats`: the first day is also run and what it examined is printed; refused without `CLOSE_URI` |
| `CLOSE_PACE` | `1`: a rehearsal keeps production's pauses |

**Held to the daemon by three tests.** The census finds a line by the start of its message,
reads a sweep by its fields' names, and tells a wait by design by the `exit` its line names. A
change in the daemon alone would leave it counting nothing, or counting on the wrong side.
Three tests read this script (`census_names`, `agents/roomlerd/src/signaling.rs:13314`):

| Test | It fails unless |
|---|---|
| `the_census_names_the_exits_whose_sweep_waits_by_design` | the census's waits by design are the exits whose closes `tunnel_sweep_at` (`agents/roomlerd/src/signaling.rs:7925`) does not send off together, and the word of the net's own sweep (`connection_ended`) is none of them |
| `the_census_looks_for_lines_the_daemon_writes` | each of its ten phrases starts a message the daemon writes |
| `the_census_reads_a_sweep_by_the_fields_its_lines_carry` | a sweep that met a slow close writes both of its lines with the reason and the fields the census reads them by, and the net's line carries its two counts |

**Rehearsed on a server and run on production once (2026-11-29).** The classifier, the
fold, both queries' shape, the plan gate and the pace pass 104 checks on invented lines, and
each of 58 one-line changes to the script fails at least one of them. A rehearsal against a
throwaway `mongo:7` that holds the fleet module's indexes and the seed read an index scan on
the pinned index and `blocking-sort none` in each shape of read, and its reads' report
equalled `--want` line for line (51 checks). On production, in the order above: the plan
(`created_at_1` with no sort stage; the second read's plan
`tenant_id_1_agent_id_1_created_at_-1`, with no sort stage), one day (493 ms for the 74,396
batches in its range), then the 7 days (0.3 s to 1.6 s a day, for 54,703 to 100,769 batches
a day). It found 76 lines on 10 devices, every one the sleep goodbye, and no budget,
ceiling, late-close or sweep line on any build: neither question had a case in that week.
So the second read, the lines near a slow sweep, has not run on production yet: only its
plan was read there, and its reads ran at the rehearsal.

**The third question is newer than that rehearsal and that read.** It adds one phrase to the
day query's pattern and two named fields. Its seven checks and its ten one-line changes are
among the numbers above. Its report has not been read from a server yet: the rehearsal's 51
checks compared the report as it was before. A rehearsal against `--want` comes before its
first read of production, and that read can count nothing until a build with #4647 is on
devices.

**An invented line must lie inside the fixtures' lead.** `--fixtures` stamps the invented
lines from 5 h before the moment it runs (`FIXTURE_LEAD_MS`), so a line laid later than
that is stored in the server's future, where no read's window holds it. The self-test
would still pass, because it folds the lines without a server. Two of the lines added for
the third question were laid that late, and a dry run of the server path caught it before
any rehearsal. They lie earlier now, and one check holds every invented line inside the
lead.

**The lone ceiling line is newer too, and it comes from a read.** In two lab cells of
2026-11-29 a daemon on 0.4.240 was stopped for 90 s, 2 s into a sweep's close. One wake wrote
the budget line and the ceiling line together. The other wrote the ceiling line alone, with
the sweep's line 113 µs behind it, and the census counted that close as `unpaired`. It now
counts such a line as `jump_alone`, and through `--from-logs` the two cells' own log files
read as 2 ceiling lines, both cut by a jump. Its three checks and its ten one-line changes
are among the numbers above. The class is an inference from the order of two lines: awake, a
sweep leaves a close at its 5 s budget, 55 s before the ceiling. So the `ceiling` row keeps
`jump_alone` apart from `jump`, and the answer `q1` counts both as cut by a jump. It changes
no query: the week read on production held no ceiling line at all.

## 11. The socket hours: what each identity held

A pod counts the sockets each identity holds
([FR-162](fr/FR-162-socket-budget-per-identity.md)). As each hour of the clock ends it writes
one document of `stats_sockets`: for each socket role, how many identities peaked at how many
sockets, and what the socket budget did or, at `shadow`, would have done (`hour_document`,
`crates/core/src/ws/budget_record.rs:111`). A record holds counts and no identity.
`scripts/socket-budget-read.cjs` reads a window of those records and folds it into what a
role's number is chosen from.

⚠️ **A read that spans the roll to a build with FR-162 P1 holds two measures of a device's
sockets with no work yet, and the record does not say which.** Before P1 such a socket waited
until it had registered. From P1 on it waits until its hello is read, so the same traffic
reads lower peaks, and a number chosen from the earlier hours is the larger one: the careful
side. The count of marked sockets that went on to carry work is not the same on both sides
either. From P1 on it also holds one whose registration was then refused, and it does not
hold one marked while it registered, which is at work by then. So the two kinds of hours are
read apart. The measure changes at the roll's hour, and a pod's line says how many processes
it had: read the hours before the roll and those after it in two reads (`SOCKETS_SINCE`,
`SOCKETS_UNTIL`). The roll's own hour holds both measures, so it belongs in neither read.

```bash
scripts/prod-mongo-read.sh --mars --yes scripts/socket-budget-read.cjs | grep -o 'OUT .*'                        # the last 7 days
scripts/prod-mongo-read.sh --mars --yes --env SOCKETS_HOURS=1 scripts/socket-budget-read.cjs | grep -o 'OUT .*'    # and one line per hour, pod and role
node scripts/socket-budget-read.cjs --self-test    # the fold, the stops and the bounds, on invented records (63 checks)
node scripts/socket-budget-read.cjs --fixtures     # those records as `stats_sockets` documents, stamped into the last hours: a rehearsal's seed
node scripts/socket-budget-read.cjs --want         # the lines a read of that seed prints, the window's own line aside (`--want-hours`: with `SOCKETS_HOURS=1`)
```

**What bounds it.** The collection is small by construction: one document per pod, process and
hour, kept 90 days. Two pods write 48 a day, and a restarted pod adds one short record. The
reader sizes the collection first (`estimatedDocumentCount`), then runs one `find` on the `ts`
index, sorted by it (`mongoMain`, `scripts/socket-budget-read.cjs:293`).

| Bound | Value | Where |
|---|---|---|
| the window | 31 days. Over it the read is refused before any query | `MAX_WINDOW_DAYS`, `scripts/socket-budget-read.cjs:66` |
| the records of a window | 10 000. Over it the read ends with `OUT STOPPED the window holds over 10000 records` and folds nothing, because a window folded in part would read as a quiet one | `MAX_RECORDS`, `scripts/socket-budget-read.cjs:67` |
| the query | 30 s (`maxTimeMS`), on the `ts` index by hint | `mongoMain`, `scripts/socket-budget-read.cjs:293` |

**What it prints**, each line behind `OUT ` (`fold`, `scripts/socket-budget-read.cjs:180`):

| Line | What it says |
|---|---|
| `window`, `records` | the window, how many records from how many pods and processes, and the level they were written at |
| `pod-N: … of … hour(s)` | the hours on record between that pod's first record and its last, and how many are missing. A missing hour is a pod that was down, stats that were off, or a write that failed. It is said, and never read as zero. A pod is named by its order in the window, because its id is its host's address |
| `<role>: … identity-hours; peak …` | identity-hours by the most sockets held at once, in the record's buckets (1, 2, 3 to 4, 5 to 8, 9 to 16, over 16), and the most that one identity held |
| `<role>: identity-hours over a number of … (all its sockets)` | in how many identity-hours a number of 1, 2, 4, 8 or 16 would have been passed, counting every socket the identity held. Those numbers are the buckets' tops, so each count is exact |
| `<role>: with no work yet, peak …` | the same peaks for sockets that had carried no work yet: a device's before its hello. A device's number is measured against these |
| `<role>: identity-hours over a number of … (sockets with no work yet)` | the same count against those peaks |
| `<role>: the least of those numbers no identity passed with no work yet` | the smallest of the five that no identity passed in the window |
| `<role>: no socket was held with no work yet` | no socket of the role waited in the records read: a person's sockets carry work from their first frame, so the three lines above have nothing to say |
| `<role>: number in force …` | the number the role's owner gave the budget, by records, and what the budget counted under it: the sockets it would have ended, how many of those went on to carry work, the sockets it ended, and the youngest socket it ended or marked. These are the number's counts alone |
| `<role>: wait ran out …, then worked …; ended … (in … of … record(s) with the role)` | the wait's own counts (FR-162 P3), summed over the records that carry them: the sockets that still waited when their wait ran out, how many of those went on to carry work, and how many the budget ended at `act`. A record written before these counts holds none, and the line says in how many records with the role they are counted. ⚠️ A wait is set only where `then worked` reads 0 through the role's `shadow` hours, as a number is given only where the number's own `then worked` does. With `SOCKETS_HOURS=1` each hour's line carries them too, as `waited_out=`, `waited_out_ended=` and `waited_out_then_worked=` |
| `NOTE … at act` | some hours in the window were written at `act`. There the budget ends the socket over the number, so no peak passes the number in force by more than one, and a larger number reads as never passed. A number is read from `shadow` hours |
| `person: seats counted in … of … record(s) with a person; peak …; most …` | person-hours by the most seats held at once, in the same buckets, and the most one person held: one seat for each page, and one for each socket that names no page. Only the records of a pod that counts seats carry them (FR-162 P2), and the line says how many do |
| `person: person-hours over a ceiling of … (seats)` | in how many person-hours a ceiling of 1, 2, 4, 8 or 16 seats would have been passed. A person's ceiling is read from this line |
| `person: sockets that named no page …` | what the seat rules counted: sockets that named no page, replaced sockets still held when their 90 s had passed (each counted once no call and no session runs on it) or that a seat held beyond the sixteen it keeps, newest pages told because every seat carried work, and dials answered at the ceiling. With no ceiling in force the last two stay 0 |
| `NOTE person: … at act` | some records carry a ceiling that was acted on. There a peak of seats is at most the ceiling, so a ceiling is read from the other hours |
| `STOPPED … another shape` | a record of another version is in the window, and nothing is folded |
| `NO RECORD` | the window holds none: the budget is off, stats are off, or no hour has ended since the pods started |

An identity-hour is one identity on one pod in one record. An identity on both pods in one
hour is two, because each pod's budget is its own.

⚠️ **The seats a pod counts while it ends none are not the seats `act` would show.** A page
`act` would have told waits for its person. Where seats are only counted that page stays
connected and dials again by itself, so with a ceiling given the counts under it
(`would_end` under `person`, and the seat rules' line) run higher than `act`'s would. A
ceiling is chosen from the peaks. They hold what each person held, whatever number was in
force, and they are the same with a ceiling given and with none.

| Setting (`--env NAME=VALUE`) | What it does |
|---|---|
| `SOCKETS_SINCE`, `SOCKETS_UNTIL` | the window, by the records' hour (ISO 8601). Default: the last 7 days. Over 31 days is refused (`windowOf`, `scripts/socket-budget-read.cjs:277`) |
| `SOCKETS_HOURS=1` | also one line per hour, pod and role |
| `SOCKETS_URI`, `SOCKETS_DB` | another server and database: a rehearsal's |

**One test holds the reader to the writer.** `the_reader_reads_the_record_the_pod_writes`
(`crates/core/src/ws/budget_record.rs:420`) reads this script's collection, version, hour,
roles, buckets and field lists and compares them with the document a pod writes. A field
renamed on one side alone fails it, and so does a bucket whose top moved.

**Rehearsed, then read on production.** On 2026-11-29 the reader ran once against a
throwaway `mongo:7` (server 7.0.31) on a host of its own, seeded with `--fixtures` and pointed
at by `SOCKETS_URI` and `SOCKETS_DB`, as §9's reader had been. The seed's database had the
one index the pods give the collection (`ts`, with the 90-day expiry).

| What was read | What the real server gave |
|---|---|
| the default window | `est-records 6`, a window of 168 h, and every line of `--want` (18 lines) |
| the same with `SOCKETS_HOURS=1` | every line of `--want-hours` (26 lines) |
| a window that holds no record | `records 0 from 0 pod(s)` and `NO RECORD in the window`, and no role line |
| a window of 40 days | refused with `the window is over 31 days` before the server was asked anything |
| the seed in a collection with no index | the server refused the read at the hint (`hint provided does not correspond to an existing index`), and nothing was folded |
| a window of 10 001 records | `est-records 10001`, then `STOPPED the window holds over 10000 records`, and nothing folded |
| the seed plus one record of `v: 2` | `STOPPED 1 record(s) of another shape (v=2)`, and no role line |

The reader ran this rehearsal again each time its lines changed: on 2026-11-30 with a
person's seats (23 checks) and with the wait's counts (25 checks), each on a throwaway
`mongo:7` on a host of its own. A change to the reader's query or to the record's shape owes
a new rehearsal first.

**First read on production, 2026-11-30 00:02Z.** It read the one clock hour each pod had
written by then: 2 records from 2 pods, with no hour missing. The plan read the index `ts_1`
with no sort stage and no collection scan. The counts are in FR-162's field log
(`docs/fr/FR-162-socket-budget-per-identity.md`).

## 12. FR-165's network changes: what a change starts on one device

Each published MAJOR network change makes every control loop of the daemon probe its control
socket and, where FR-22's race runs, dial a replacement beside it. netstate calls a change
MAJOR when any address was lost, so a container's interface or a WSL switch that ends is one,
with `control_path=false` ([FR-165](fr/FR-165-off-path-changes.md), "P0"). A device uploads
its own log as `agent` batches, and `scripts/netchange-read.cjs` reads the window of up to four
devices, one query each. It reads six kinds of line: netstate's two lines, the probe line, the
race's record and its hold, and the uploader's note of the lines it dropped. It sets each race
against the netstate line that started it, so it shows whether a device's races follow
changes that moved nothing on its control path.

**How a race finds the change that started it.** A race starts as its probe's ping goes out
and writes its record once its facts settle it, so the record comes as long after the probe as
the race ran: 0.2 s when the old socket's pong answers at once, 17 s after a hand-over at 2 s, 30 s
when the old socket stays silent. The read takes that time from the record's own fields
(`dial_ms`, `answer_ms`, `pong_ms`, `end_ms`, `at_ms`, `acted`) with FR-22's rule, as
`Facts::settles_at` decides it (`raceRanMs`, `scripts/netchange-read.cjs:326`). It
pairs the race with the probe nearest the start that gives, from 2 s before it to 0.25 s after
it, the nearest pairs first. That start is the record's time less a run timed by the race's own
clock, both to the millisecond, so it can come a moment before the race's own probe; a probe
written more than 0.25 s after it is another change's, and never this race's. A probe pairs with
one race at most: a device in two orgs probes and races once in each loop, and a probe written
while a race runs starts none. The probe's field `change` is the summary of the published Major
that started it, and the read joins the probe to the netstate line with that summary, at most
40 s before it. No other Major stands in for the one a probe names, so each race and each probe
falls in one of four classes:

| Class | What it means |
|---|---|
| `with control_path=false` | it followed a published Major that moved nothing on the device's control path |
| `with control_path=true` | it followed one that moved it |
| `control_path unsaid` | it followed a Major of a build before 0.4.243, which writes no `control_path` |
| `missing` | its probe line, or the netstate line its probe names, is not in the read: dropped on upload, or stored outside the window |

AC1 for a device is its `races` line: how many of its races followed a change off the control
path. A `missing` race is evidence of neither class. The `dropped` line, and `dropped=` on the
`hour` lines, say whether the uploader dropped lines then. A probe line with no `change` field,
which no build writes, would take the latest published Major within 40 s, and its `pair` line
would say `by time`.

⚠️ **A race is `missing` where the read cannot see its start.** Its probe line is written
before the ping goes out, and the race starts once it has: a send that took over 2 s (a socket
whose send buffer is full) leaves its race `missing`, or paired with another change's probe when
one was written in the 2 s before the race began, and the read cannot tell the two apart. So a
race whose own probe line was dropped on upload can pair with such a probe too: read its hour's
`dropped=`. A race at the window's start whose probe was stored before it is `missing`; start
the window a minute early to read it.

⚠️ **The drop note counts only the lines the uploader's channel dropped.** A batch the server
refused with 401 or 403, and the older half of a full buffer shed after failed uploads, leave
no note (`crates/agent-core/src/logs_upload.rs:381`, `:459`).

⚠️ **The summary is stored under the field name `delta.summary`**, a name with a dot in it.
A path reads it as `delta`, then `summary`, and finds nothing, so the read takes it with
`$getField` (`pipelineFor`, `scripts/netchange-read.cjs:549`).

⚠️ **A line's time is the device's clock, and a batch's is the server's.** The window is by
the batches' store time. The `hour` lines count a line in the hour of its own time and a batch
in the hour it was stored. A line written before the window's hours and uploaded inside them
is counted on `device` as `outside-the-hours`. A step of the device's wall clock while a race
runs (rare, but it comes at boot and on resume, when a laptop's network also changes) moves the
race's start, its record's time less a run timed by the daemon's own clock, by the step: back
more than 0.25 s and the race misses its own probe, forward and it can pair with a probe
written while it ran.

From the build that carries #4908 (FR-165 P1) the netstate line also says `real_move`, and its
summary ends with ` lost=<iface>[,<iface>][,+n]`, before a demotion's suffix. The read prints
both where they are present, and `-` where an older build did not write them.

P0's fourth line, `agent WS closed before its hello: an unused hand-over probe`, is in the
server pods' logs and not in this collection. `kubectl logs` returns only a pod's current log
file, so a count read there states the time it covers.

```bash
scripts/prod-mongo-read.sh --mars --yes --env NETCHANGE_MODE=plan --env NETCHANGE_TENANT=HEX --env NETCHANGE_AGENTS=HEX \
  --env NETCHANGE_SINCE=ISO --env NETCHANGE_UNTIL=ISO scripts/netchange-read.cjs | grep -o 'OUT .*'   # each device's plan, and nothing read
# the same with --env NETCHANGE_MODE=read: the read
node scripts/netchange-read.cjs --self-test                   # the fold, the joins, the plan lines, the bounds and the masking, on invented lines and the cases its two reviews raised (173 checks)
node scripts/netchange-read.cjs --fixtures --base ISO         # four invented devices' lines as `agent_logs` batches: a rehearsal's seed
node scripts/netchange-read.cjs --window --base ISO --uri URI # the settings that read that seed on the rehearsal's server (never loopback's port 27017)
node scripts/netchange-read.cjs --want --base ISO             # the lines a read of that seed prints, the timed ones aside
```

One `--base` for all three: without it each takes the hour of its own clock.

**What bounds it.** One query a device, matched on its org, its row and the window, over the
device's own index by hint. Every key of that index before `created_at` is an equality of the
match, so the sort is the index walked backward and never a SORT stage. Only the matching
lines and the fields the read uses leave the server. A batch with no matching line leaves as
one row with no line, so the read can say in which hours the device uploaded at all. The
script has no plan gate of its own: a read outside the kit runs its `plan` step first.

| Bound | Value | Where |
|---|---|---|
| the window | 24 h, both ends in the past. Anything else is refused before any query | `settingsOf`, `scripts/netchange-read.cjs:691` |
| the devices | 4 at most, one query each | `MAX_DEVICES`, `scripts/netchange-read.cjs:89` |
| a device's rows | 100 000: one for each matching line and one for each batch with none. Over it the read ends with `OUT STOPPED`: the devices before it are folded, and that device and the ones after it are not | `MAX_ROWS`, `scripts/netchange-read.cjs:92` |
| the query | 120 s (`maxTimeMS`), `allowDiskUse: false`, on `tenant_id_1_agent_id_1_created_at_-1` by hint, never a `$text` phrase | `mongoMain`, `scripts/netchange-read.cjs:722` |
| `stats` | only with `NETCHANGE_URI`, and never on loopback's port 27017, where the runner forwards production: loopback in any spelling a resolver takes (a name, a short or numeric IPv4 address, IPv4 in IPv6, `::`, percent-encoded), a socket path and an SRV name are refused | `namesTheForward`, `scripts/netchange-read.cjs:670` |

**What it prints**, each line behind `OUT ` and scrubbed. What leaves, and what it leaves as:

| In the lines | Prints as |
|---|---|
| a 24-hex id (a device, an org, a batch) | `…` and its last 4 |
| an IPv4 or IPv6 address, with a port or a prefix | `<ip>` |
| a race's org | its loop's order on the device, `loop1`, `loop2` |
| an interface's name, in `lost=` and `v4_default=` | its kind, read off the name: `wsl` (a Hyper-V switch, `vEthernet …`), `container` (a veth, a bridge, a CNI's or a VM's interface), `tunnel`, `wifi`, `wired`, `other` (`kindOf`, `scripts/netchange-read.cjs:220`). A kind is a guess from the name: a Mac names its Wi-Fi `en0`, and on Windows a hotspot's or Wi-Fi Direct's adapter (`Local Area Connection* N`) and a TAP VPN adapter that kept its default name read `wired` too |
| an interface index (Windows) | as it is: a number names no one |
| the summary's server and capture notes | `server=yes`, `lan_capture=on` or `clear` |

A Windows interface's name is set by a user, an admin or a VPN client and can name a person or
an employer, so no name leaves, and the summary itself is never printed.

| Line | What it says |
|---|---|
| `est-batches`, `window` | the collection's size from its metadata, then the window, its length, the devices and the mode |
| `plan`, `blocking-sort`, `plan-index` | with `NETCHANGE_MODE=plan` or `stats`, each device's plan, by device: the index it scans, and whether it holds a SORT stage or a collection scan. `plan-ran nothing` ends a `plan` |
| `examined` | with `NETCHANGE_MODE=stats`, what one run examined and returned |
| `query` | each device's rows and the time its query took |
| `NO BATCH` | the device stored nothing in the window: offline, uploads off, or not the org, device or database meant. Nothing else is printed for it |
| `device` | the batches read, by version, the lines of each kind (`drop_notes` for the uploader's notes), the race's loops, and the lines outside the window's hours |
| `races` | FR-165's AC1: the races in each class; how many were joined by summary and by time; and `real_move` where the build says it |
| `probes` | the probes in each class, and how many a race followed |
| `holds`, `dropped` | the holds, and the lines the uploader dropped with the notes that said so |
| `gaps` | the seconds between published Majors off the control path |
| `shape` | the netstate lines by what they said, the commonest first, at most 25 |
| `lost` | the interfaces that `lost=` names, by kind |
| `absorbed` | the changes each netstate line absorbed |
| `hour` | each clock hour: batches stored, netstate lines by severity and class, demoted ones, the route, probe, race and hold lines, and the lines dropped |
| `pair` | each race: its loop, what it did, how long it ran, its probe, and the Major that started it with the time between them, or why it is `missing` |
| `nc`, `route` | each netstate line |
| `listed` | a device's races or netstate lines past the 400 listed one by one: each is counted all the same |
| `STOPPED` | a device's rows passed the cap, and the read ended |

| Setting (`--env NAME=VALUE`) | What it does |
|---|---|
| `NETCHANGE_MODE` | `plan`: the plan of each device's query, and nothing read. `read`: the read. `stats`: the plan and what one run examined, on a rehearsal's server only |
| `NETCHANGE_SINCE`, `NETCHANGE_UNTIL` | the window, by store time (ISO 8601 with a zone) |
| `NETCHANGE_TENANT` | the org the devices upload on |
| `NETCHANGE_AGENTS` | the devices, comma-separated, at most 4 |
| `NETCHANGE_URI`, `NETCHANGE_DB` | another server and database: a rehearsal's |

**The daemon's words are pinned in CI.** Tests in the files that write them include the reader
and fail when a word moves on one side alone: the race's and the hold's lines, the race's fields
and the rule's times it times a race by (`agents/roomlerd/src/handover.rs:2562`, `:2614`),
the probe's line, its `change` and the arm that starts the race
(`agents/roomlerd/src/signaling.rs:13455`), the drop note
(`crates/agent-core/src/logs_upload.rs:621`), and netstate's two lines
(`crates/tunnel-core/src/overlay/netstate.rs:4439`). netstate's test runs the monitor through
three changes and reads each line as the uploader stores it: its message, each field the read
reads (the flags as bools, `real_move` among them), a published Major's word, and the summary,
word for word as the read holds it in `SUMMARY_LOST`, `SUMMARY_DEMOTED` and `SUMMARY_ROUTE`
(`lost=` naming two and counting the rest, before a demotion's suffix), the summary of the delta
the monitor published. The self-test parses those three, and reads the same words from the
daemon's source when it runs inside the repository (`sourcePins`,
`scripts/netchange-read.cjs:1646`).

**Rehearsed, then run once on production (2026-12-09).** The self-test evaluates the read's own
pipeline in process, with an evaluator that refuses any stage or operator it does not know
(`serverRows`, `scripts/netchange-read.cjs:979`), and runs its reviews' cases through
`mongoMain` against a stand-in of mongosh. The rehearsal's throwaway `mongo:7` (7.0.31) held
`--fixtures`' 43 batches under the six `agent_logs` indexes: each device's plan was a backward
index scan on `tenant_id_1_agent_id_1_created_at_-1` with no SORT stage, `stats` examined as
many keys as documents, `read` equalled `--want` line for line, and `stats` refused loopback's
27017 in both forms. On production, over the 24 h to 2026-12-09 15:59Z, the plan step showed
the same scan, and its four reads took 985 to 7558 batches a device; FR-165's field log has
the result. The pipeline has the six stages it had before its first review. Two changed after
it, both after the fetch (the drop note is kept, then named `dropped`, with six fields more).
Neither changes the index use, and the second review changed no stage.
