# Roomler SSH

SSH into any enrolled node by its overlay address, without installing `sshd`,
without distributing `authorized_keys`, and without opening a port on the host.
The roomler answer to [Tailscale SSH](https://tailscale.com/kb/1193/tailscale-ssh)
— with one capability theirs does not have: **it works on Windows.**

Status: **the whole programme, P1 through P8, is shipped and field-proven** —
transport, server, the full four-gate authorization path, the privilege model
and interactive shells on **both** Windows and Unix, operator consent, the
audit log, host-key verification, the `roomler ssh` / `roomler proxy` clients,
SFTP/scp, port forwarding, the device-reported session-activity log, and the
admin UI for all of it.

**Field-proven on `corplap-3`** (a corp-managed laptop with no `sshd`, all
three firewall profiles enabled, and WSL holding loopback `:22`): a session
opened through the full gate chain returns `corp3net\corpuser` — the signed-in
domain user — with **no listener bound on the SSH port** and no firewall rule
added. Replaying the same grant is refused.

The feature is off at every level that is not the build
until an operator turns it on: all four release lanes build the `ssh-server`
cargo feature (`.github/workflows/release-agent.yml`), but `ssh_enabled`
defaults false, `ssh_authorized_keys` defaults empty, and every device's
`SshPolicy` defaults to `Off`.

---

## 1. Why the packets are intercepted instead of a socket being bound

The obvious implementation is a listener on `<overlay ip>:22`. Measured against
the fleet on 2026-08-19, by actually binding those addresses:

| Host | `overlay:22` | Why |
|---|---|---|
| buildhost / fleet-host-2 / fleet-host-1 | **EADDRINUSE**, on *both* orgs' addresses | `sshd` holds `0.0.0.0:22`, which covers every local address |
| devbox | **EADDRINUSE** | `sshd` is bound to `100.65.4.2:22` — the overlay address itself |
| corplap-3 | free, but useless | no `sshd` at all (`OpenSSH.Server` capability is `NotPresent`, corp-managed), WSL's `wslrelay` holds loopback `:22`, and all three firewall profiles are enabled so a new listener needs a rule an ordinary user cannot add |
| winhost-a / winhost-b | free | `sshd` installed but `Stopped/Manual` |

On four of seven hosts a bound socket is impossible. So roomler takes the
packets one layer lower, the way Tailscale does:

```
                                 ┌── dst == self_ip && tcp && dport == ssh_port
  mesh ─▶ WgDevice ─decrypt─▶ SplitTun ──┤       → Netstack (smoltcp) → SSH server
                                 └── everything else → SystemTun → OS stack
```

`bridge::run_bridge` was already device-agnostic over the `TunIo` trait, and the
netstack was already a full userspace TCP/IP stack implementing it, so
[`split_tun.rs`](../crates/tunnel-core/src/overlay/split_tun.rs) is a thin shim
between them. Consequences:

- **No port conflict.** `sshd` keeps `0.0.0.0:22`. Both serve, on different
  paths, on the same host.
- **No firewall rule.** Nothing binds. corplap's three enabled profiles are
  irrelevant.
- **Nothing for EDR to kill.** No new service and no new listening socket — the
  failure mode that parked `regal` outbound-only when Kaspersky terminated
  `sshd.exe` as a service.
- **Off-mesh unreachable by construction.** The only way in is a packet that
  already cleared WireGuard. That is a property of the topology, not a policy
  someone can misconfigure.
- **Identical on a locked-down laptop.** In netstack mode the inner device is
  itself a netstack; the split works the same, so a corp host with no winnable
  routing table behaves like a server.

The classifier is deliberately tiny and total over hostile input (an
authenticated peer is not a trusted one): IPv4 + TCP + exact destination +
first fragment only, every field bounds-checked, malformed input answered with
"not ours" rather than a panic.

### The in-process TCP stack on a lossy or policed path (#2876, #2882)

Interception has a cost: every byte a session sends leaves through smoltcp, not
the OS TCP stack. Three properties of that stack had to be fixed before roomler
SSH held up on a path that loses packets. The worst case is a path that polices
rather than queues, like the relay allowance (FR-115), which drops a network's
frames once they pass its bucket.

**It needs a congestion controller.** smoltcp ships without one by default. It
then sends the receiver's whole window at line rate and repairs every loss by
retransmission timer, whose floor is 1 s. Measured on 0.4.169, a pair held on
the DERP floor with its org over the Free allowance (a 1 Mbit/s bucket):

| transfer | throttled | unthrottled, same pair |
|---|---|---|
| `scp` over roomler SSH (sender = smoltcp) | 1 MiB in 173 s = **48.5 kbit/s** | 8 MiB in 1.01 s = 66 Mbit/s |
| HTTP (sender = kernel TCP) | 8 MiB in 77.8 s = **0.86 Mbit/s** | 8 MiB in 0.44 s = 154 Mbit/s |

Typing stayed fine throughout: keystroke echo p50 3–4 ms and p95 about 45 ms,
while a bulk transfer held the bucket full. The netstack now runs **Reno** on
every socket (`crates/tunnel-core/src/overlay/netstack.rs:613-632`,
`crates/tunnel-core/Cargo.toml:159-166`).

⚠️ Not smoltcp 0.13's Cubic. It evaluates RFC 8312's curve in bytes rather
than segments, so after each update the window sits at its 2 KiB floor for
about 11 s, and a socket's first send stalled under it.

**Its retransmission timer must back off only on a timeout.** smoltcp 0.13 had
three faults here, which compounded:
- every *fast* retransmit doubled the RTO, though RFC 6298 backs off only when
  the timer expires;
- each one resent the whole window;
- the backoff collapsed only on an RTT sample from data never sent before, and
  every retransmit aborted the sample in flight.

A policed path loses part of nearly every window, so that sample almost never
came. The timer climbed to its 60 s ceiling, and the transfer stood still for
most of a minute at a time.

```mermaid
flowchart LR
  B["a window drains the bucket"] --> L["its tail is dropped"]
  L --> F["3 duplicate ACKs: fast retransmit"]
  F -->|"0.13: RTO × 2, the whole window again"| B
  F -->|"0.14: one segment, RTO unchanged"| R["recovered in a round trip"]
```

The netstack is on smoltcp 0.14 (`crates/tunnel-core/Cargo.toml:150`). It
resends one segment, enters Reno fast recovery, and backs off only when the
timer expires. Measured on the same pair as above, held on the DERP floor with
its org over the Free allowance, each run a 1 MiB `scp` over roomler SSH:

| smoltcp | runs | result | RTO, as traced |
|---|---|---|---|
| 0.13.1 (0.4.170, and master on it) | 7 | 33–101 kbit/s; three did not finish in 150 s | doubled on every retransmit, to 60 s, and held |
| 0.14.0 | 4 | **535–805 kbit/s**, each done in 10–16 s | at most 2 s |
| 0.14.0, the published agent 0.4.171 | 3 | **538–804 kbit/s**, each done in 10–16 s | — |
| kernel TCP (HTTP), same pair | 1 | 0.86 Mbit/s | — |

⚠️ A zero-RTT test link hid this one. The old stack passed the policed test at
0.97 Mbit/s, while over a 30 ms round trip a policed copy fell to 34 kbit/s,
the field's number. The harness link carries a delay now
(`netstack.rs:1438-1472`).

⚠️ A lower RTO floor is not the fix. On that link a 200 ms floor alone
collapsed the same way (28 kbit/s, RTO at 60 s): the doubling, not the floor,
causes the stall. What is left of the gap to kernel TCP is about nine timeouts
per MiB at the 1 s floor. A later smoltcp with a configurable floor could
remove them, with no fork.

**A dropped stream must still deliver its tail.** A stream used to be aborted
the moment the app dropped it, even after a shutdown. Whatever was queued or
unacknowledged was discarded, and the far side read a clean EOF, so a
truncated stream looked complete. Now:

```mermaid
sequenceDiagram
  participant App
  participant Stack as netstack (smoltcp)
  participant Peer
  App->>Stack: write, then shutdown or drop
  Stack->>Peer: the queued data, retransmitted until acknowledged
  Peer-->>Stack: ACK of the last byte
  Stack->>Peer: FIN, only once the send queue is empty
  Note over Stack: a reset only if nothing is acknowledged for LINGER (120 s)
  Peer->>Stack: a reset instead of a FIN
  Stack-->>App: read fails with ConnectionReset, never EOF
```

- **Drop closes like `close()`.** The queue drains, then a FIN
  (`netstack.rs:889-907`). It is reset only if the close stalls, with nothing
  acknowledged for `LINGER` (`netstack.rs:93-100`). A slow close always finishes.
- **The FIN waits for the last ACK** (`netstack.rs:995-1009`). smoltcp's
  `close()` with data still unacknowledged wedged the socket under loss: it
  stopped retransmitting, with an open window, and the tail never came.
- **A reset is an error.** A connection that ends without a FIN reads as
  `ConnectionReset` (`netstack.rs:944-952`, `454-460`).

Locked by three tests that each failed on the old stack. Two stacks are
cross-linked through a bucket like the relay's, with a one-way delay
(`netstack.rs:1417-1472`):

| test | what it holds |
|---|---|
| `a_policed_path_keeps_most_of_its_rate` | 512 KiB at Free's rate, over a 30 ms round trip, arrives at about the bucket's rate (4.6–4.7 s, ideal 4.2 s). Before Reno: 479,832 B, then EOF. On smoltcp 0.13: not finished in 30 s |
| `a_dropped_stream_still_delivers_its_tail` | a drop without `shutdown` still delivers every byte. Before: the tail never came |
| `a_reset_reads_as_an_error_not_eof` | a reset is `ConnectionReset`. Before: 703,720 B, then a clean EOF |

## 2. Configuration

| Key | Default | Meaning |
|---|---|---|
| `ssh_enabled` | `false` | Serve SSH on this node's overlay address |
| `ssh_port` | `2222` | The intercepted TCP port |
| `ssh_authorized_keys` | *(empty)* | OpenSSH public keys allowed to authenticate |
| `ssh_account_mode` | *(unset)* | What those keys run as: `daemon` \| `console_user` \| `named:<account>`. **Unset = they authenticate but run nothing** |
| `ssh_max_privilege` | *(unset)* | Ceiling on what a **server-granted** session may run as: `console_user` refuses a grant asking for the daemon identity. Unset/`daemon` = no device-side limit |
| `ssh_host_key` | *(minted on first use)* | This node's host identity — **not** exposed on the config surface |

```bash
roomler config set ssh_enabled true
roomler config set ssh_authorized_keys "ssh-ed25519 AAAAC3Nz... goran@devbox"
# restart to apply, then from any peer in the org:
ssh -p 2222 roomler@100.65.4.30 -- whoami
```

**Why 2222 and not 22.** Turning interception on for a port an OS daemon already
serves changes *who answers* for mesh traffic to that address — on devbox and the
Linux boxes that would silently shadow the `sshd` the fleet SSHes into daily.
2222 lets both coexist during migration; the daemon logs a warning when it
detects an OS listener on the address and port it is taking over. Move a device
to 22 deliberately, per device.

**Host key.** Ed25519, minted on the first SSH-enabled start and stored in
`config.toml`, which already holds `agent_token` — so it inherits the atomic
write with `sync_all`, the `.prev` rotation, `0600` on Unix and the hardened ACL
on a machine-global Windows install, and adds no new secret-at-rest surface. If
it cannot be persisted, SSH stays **off** for that run rather than serving an
identity that changes every restart: a host key that rotates on every boot
trains operators to accept unknown fingerprints, which is exactly the habit that
makes host verification worthless. A failed mint, whether the key cannot be made
or cannot be saved, keeps SSH off for that run only (#3353): `ssh_enabled` keeps
its value in the file, the owner's or the pushed document's, and the next start
tries the mint again, while the failed run serves no SSH, publishes no host key
and reports a pushed `ssh_enabled = true` as waiting on a restart
(`agents/roomlerd/src/ssh_mint.rs`). The fingerprint is logged at start-up so it
can be pinned out of band.

## 3. What a session can do today

- `ssh <node> <command>` — routed through the daemon's existing
  [`exec`](fleet-rpc.md) engine's **streaming variant** (FR-89): stdout and
  stderr reach the client **as the command produces them**, with **no output
  ceiling and no wall-clock timeout** — the command lives exactly as long as
  the channel does. It keeps everything of the engine that is not about
  buffering: the `RunAs` identity model, operator consent, the per-device
  concurrency cap, secret redaction (now over the stream), process-tree kill,
  and the client's stdin. The mechanics, the lifetime table and the kill
  switch are in [One-shot commands stream](#one-shot-commands-stream-fr-89)
  below.
  **The output is byte-exact**: `ssh <node> cat f > f` lands the file as it
  is on the device, and redaction masks only text inside it. ⚠️ Until
  2026-10-06 the output was decoded to text first, so every byte that is not
  UTF-8 arrived as U+FFFD: a 4.4 MB MP4 came back as 1.9 MB of noise. ⚠️ And
  until FR-89 it was **capped at 1 MiB** (the engine's Fleet-RPC ceiling): the
  command was cut off mid-write, died of SIGPIPE, and `ssh` exited 1 — on the
  `console_user` corporate laptops, where `scp`/`sftp` refused until FR-97 P4b,
  nothing could move a file over 1 MiB.
  **The client's stdin reaches the command** ([#1747](https://github.com/gjovanov/roomler-ai/issues/1747)):
  `ssh <node> 'cat > f' < file`, `tar c . | ssh <node> 'tar x'` and
  `ssh <node> 'sh -s' < script` work, and the client's EOF ends the input.
  ⚠️ Until #1747 the command read NUL and the bytes were dropped without a
  word, so the first of those wrote an empty file and exited 0.
  A command that **prompts** now shows its prompt (the output streams); pass
  `-n` (stdin from `/dev/null`) to a command that must not read stdin.
  ⚠️ `ssh -vv` prints `read failed … Broken pipe` at the end of piped stdin.
  That is this OpenSSH client's normal EOF, not a fault: it shows up just the
  same against a stock `sshd`, and it sent #1747's diagnosis the wrong way once.
- **`ssh <node>` — a real interactive shell on a real terminal**, on both
  platforms (P4a Unix, P4b Windows ConPTY). See below.
- **`sftp` and `scp`** (P7a) — see below.
- **`ssh -L`, `-J` and `-W`** (P7b) — `direct-tcpip` channels, **default-deny**.
  See below.
- Still **refused, with the reason on stderr and exit status 1**: any other
  subsystem. A tool silently hanging is a much worse diagnostic than "not
  implemented yet", and how the reason reaches the caller is its own section,
  [A refusal ends like a program that could not start](#a-refusal-ends-like-a-program-that-could-not-start-4168).
- **`ssh -R` is not implemented** and is refused by russh's own default,
  promptly and cleanly. That is a decision, not a gap — see P7b below.

### A refusal ends like a program that could not start (#4168)

A shell or subsystem request the device will not serve, on a channel that is
already open, is answered the way a program that could not start ends. That is
every `Handler::refuse` (a shell without a terminal; `sftp` with no usable
account, with no `sftp-server`, or on Windows as a named account or under
`ROOMLERD_SFTP_AS_USER=0`; any other subsystem; the guards for a session with no
policy, which authentication never leaves), and the shell of a session whose
account mode is unusable: unset for a key-list session, above
`ssh_max_privilege`, or above the SYSTEM service's ceiling. Since #4230 a
command whose bytes are not UTF-8 is answered this way too, and since #4229 so
is `sftp` that was accepted and then could not be served
([Refused after the success](#refused-after-the-success-4229-4230), below).

| # | The device sends | What OpenSSH's client (V_10_6_P2) does with it |
|---|---|---|
| 1 | `CHANNEL_SUCCESS` | goes on. A failure would end it: it asks for a shell, a command or a subsystem with `CONFIRM_CLOSE` (`clientloop.c:2801-2816`), and a failure on the session channel is `fatal` (`clientloop.c:844-846`) |
| 2 | the reason on stderr, `roomler-ssh: …` | writes it to its own stderr |
| 3 | `exit-status` 1 | keeps it as the exit code it returns (`clientloop.c:2014-2023`) |
| 4 | `CHANNEL_EOF` | takes it as the end of the output (`nchan.c:258-264`). Stderr after it would be a protocol error that disconnects (`channels.c:3627-3633`), which is why the reason comes first |
| 5 | `CHANNEL_CLOSE` | ends, but only once the stderr it holds is written: the output side waits for it (`channels.c:1389-1395`) |

`ssh` prints the reason and exits 1. `sftp` and `scp` print it, then their own
`Connection closed`, and exit 255. Before #4168 the device sent the reason and
then `CHANNEL_FAILURE`: OpenSSH printed only `shell request failed on channel 0`
(`subsystem …` under `sftp` and `scp`) and exited 255 without writing the reason
it had already received. Exit status 1 is what sshd ends a session with when it
cannot serve it (`session.c:1607-1612`, a shell that will not start at
`session.c:1664-1666`), and what a command here that never ran ends with.

Nothing starts: the success answers the request and grants nothing. The close
goes out right behind the reason, and russh drops what a client sends on a
channel it has closed. When the client's window has no room for the reason, or
a key exchange is running, russh holds the EOF and the close back behind it.
Until they go, the handler's `refused` set answers a request on that channel
with a failure and drops its data, EOF and window changes
(`Handler::answer_refusal`, [`ssh.rs:2659`](../agents/roomlerd/src/ssh.rs#L2659)).
The log lines are as before: `ssh: refused an unsupported request` with `peer`
and `request`, and the account-mode shell's
`ssh: refusing a shell — unusable account mode`.

Tested in `ssh::tests`: `unsupported_requests_are_refused_with_a_reason`,
`sftp_is_refused_when_the_session_resolved_to_no_account`,
`a_shell_without_a_pty_is_refused_with_a_reason` and
`an_interactive_session_without_an_account_mode_gets_no_shell` read the five
messages in order, and the last three find no process started in the server's
log. `a_refused_channel_takes_nothing_more_while_its_close_waits` holds the close
back with a client window of 0: a command, a terminal and a second shell asked
for on that channel are refused, and the data and EOF sent there reach no
process. `a_shell_refused_for_its_account_mode_takes_nothing_more` does the same
for the account-mode shell: a second shell, a command and `sftp` are refused.

#### Refused after the success (#4229, #4230)

Two refusals were left out of #4168 and now end the same way.

- **A command whose bytes are not UTF-8** (#4230) is answered by
  `answer_refusal` like the requests above
  ([`ssh.rs:2166`](../agents/roomlerd/src/ssh.rs#L2166)): `roomler-ssh: the
  command is not valid UTF-8, so it was not run: …`, then exit status 1, EOF
  and close. It is
  refused rather than converted, because a command with its invalid bytes
  replaced is not the command that was sent. Before #4230 it got a bare
  `CHANNEL_FAILURE` with no reason, so `ssh` printed `exec request failed on
  channel 0` and exited 255. Its log line is as before: `ssh: exec payload is
  not valid UTF-8 — refused`.
- **`sftp` that was accepted and then cannot be served** (#4229): the person at
  the device declined, or nobody answered; the session's account could not be
  applied to `sftp-server` (`apply_run_as_at_home`); or `sftp-server` did not
  start. The success has already gone out by then. What follows is the reason
  as `roomler-ssh: …`, exit status 1, EOF and close
  (`end_accepted_refusal`,
  [`ssh.rs:2732`](../agents/roomlerd/src/ssh.rs#L2732)). Before #4229 the
  device wrote
  `roomler: …` and closed, with no exit status and no EOF: `sftp` printed the
  reason and `Connection closed`, and the `ssh` under it exited 255. On Windows
  the `console_user` spawn (FR-97 P4b) already sent the status, EOF and close
  after its error, and its reason now starts with `roomler-ssh:` as well. No
  `sftp-server` runs, and the log lines and activity rows are as before.

`sftp`'s ending goes through the session's handle, sent and awaited by the
channel's own task (`end_accepted_refusal`), never by a handler (#4620):

- **After the note**: the consent note (`waiting up to 30s for approval at
  the device…`) goes out on the `Session` with the request's answer, as the
  handler returns (§ [A consent wait runs in the channel's task](#a-consent-wait-runs-in-the-channels-task-4620)),
  so the reason, sent later through the handle, arrives after it.
- **From a task**: russh drains the handle's queue (10 messages) only between
  handlers, and only while no channel has data waiting on the client's window.
  A handler that waited on a full queue would wait for good, and so would the
  whole connection.

So the close can wait in that queue behind another channel's data while the
channel has no data of its own waiting. Until it goes out, russh still delivers
what the client sends on the channel. The channel is `taken` (one request per
channel, #4620), so a request on it is answered with a failure, and the task
drops the channel's input queue before it sends the reason, so its data reaches
nothing. `refused` keeps the channels `answer_refusal` closed for as long as
russh still holds them (their `max_packet_size` is not 0,
[`ssh.rs:2009`](../agents/roomlerd/src/ssh.rs#L2009)), not for as long as they
have data waiting.

Tested in `ssh::tests::refusal_ending_tests`, each reading the five messages in
order and finding no `sftp-server` or command started:
`sftp_the_person_declines_ends_as_a_refusal` (the note, then the reason),
`sftp_whose_account_cannot_be_applied_ends_as_a_refusal` (Unix),
`sftp_whose_server_does_not_start_ends_as_a_refusal`,
`sftp_as_the_console_user_that_cannot_start_ends_as_a_refusal` (Windows) and
`a_command_that_is_not_utf8_is_refused_with_a_reason`.
`a_refused_sftp_channel_takes_nothing_more_while_its_close_waits` holds `sftp`'s
close in the handle's queue behind a shell's reason, with a client window of 0,
and opens another channel meanwhile: a command asked for on the `sftp` channel
is refused, and does not run. It fails without the fix, and it fails with the
fix and the old rule that kept a channel only while it had data waiting. Since
#4620 the `taken` mark refuses that command.

### Several channels on one connection

One connection carries several channels at once (`ControlMaster` sessions, `scp`
beside a shell, an `-L` forward beside a command), and each channel keeps its own
state ([`ssh.rs:1032`](../agents/roomlerd/src/ssh.rs#L1032)), found by the id
russh passes to every callback. `data` feeds the process that channel started and
no other (`:2341`); a forward's bytes go to its own stream. `channel_eof` ends that
process's input alone (`:2402`). `window_change_request` resizes that channel's
terminal, and a channel without one resizes nothing (`:2362`). Since #4620 the
terminal is a slot shared with the channel's task: a window change while the
shell waits on the person records the size, and the shell starts at it.
`pty_request` is
recorded for that channel (`:2294`): only its own shell starts on it, a shell on a
channel that asked for no terminal is refused, and a second terminal on one
connection is a terminal of its own. A channel opened as a forward takes no
session request: RFC 4254 §6 gives pty-req, shell, exec, subsystem and env to
session channels, so each of them on a forward is answered with a failure and
starts nothing (`:1053`, `env_request` at `:2473`). A channel takes one shell,
command or subsystem (RFC 4254 §6.5, #4620): once one is accepted the channel is
`taken`, and a further `exec`, `shell`, `subsystem` or `pty-req` on it is
answered with a failure and starts nothing, for the channel's life. Data, EOF,
window changes and the close never read the mark, since a running shell needs
them. On a refused channel whose close waits (above) the `refused` checks run
first, so nothing more is recorded for it. The state goes when the client closes the channel (`:2424`), or, for a
channel the server closed itself, at the next channel open (`:1253`; a forward
stays while its splice runs): russh forgets a channel it closed, so the client's
answering close never reaches the handler. Tested in
`ssh::tests::channel_scope_tests`.

### One-shot commands stream (FR-89)

Spec: [`docs/fr/FR-89-ssh-exec-streaming.md`](fr/FR-89-ssh-exec-streaming.md) ·
[#1826](https://github.com/gjovanov/roomler-ai/issues/1826).

Before FR-89, `ssh <node> 'cmd'` was handed to the Fleet-RPC engine's one
bounded run (`ExecEngine::run_fed`): the whole output was collected against a
1 MiB ceiling and sent when the process ended, under a 300 s wall clock.
Correct for `roomler exec`, whose answer is one persisted audit row; wrong for
a byte stream. The engine now has a second entry point beside it,
`ExecEngine::run_streamed` (`agents/roomlerd/src/exec.rs`), and the SSH server
uses that one (`ssh.rs` `stream_to_channel`):

```mermaid
flowchart LR
    C[child process] -->|stdout pipe| R1[reader, 32 KiB reads]
    C -->|stderr pipe| R2[reader, 32 KiB reads]
    R1 -->|raw chunks, bounded 4| S[redaction stage<br/>one StreamRedactor per stream]
    R2 -->|raw chunks, bounded 4| S
    S -->|sink, bounded 8| P[ssh pump]
    P -->|handle.data / extended_data| W[russh session<br/>window-blocked ⇒ handle not polled]
    W -->|CHANNEL_DATA| K[client]
```

**Backpressure reaches the child.** `russh::server::Handle::data` is an
`await` on a bounded channel that the session loop stops polling while any
channel has window-blocked data. So: the client's window fills → the pump
blocks → the sink (8) fills → the stage blocks → the raw queue (4) fills → the
readers stop reading → the OS pipe fills → **the child blocks on `write`**. The
daemon holds at most ~13 chunks plus two small carries (≈ 0.5 MiB) per command,
however slow the client — `ssh <node> 'cat big' | (sleep 30; wc -c)` parks the
command for 30 s and then delivers everything. ⚠️ That is also why a client
that stops reading does **not** end the command: it costs nothing, and it is
exactly what OpenSSH does.

**What ends a command.** There is no wall clock, on purpose — a fixed limit is
what kills a long `tar` or a `journalctl -f`, and the pty path has run without
one since P4. The channel owns the lifetime:

| Event | What ends the command |
|---|---|
| the client closes the channel (Ctrl-C, `ssh` exiting) | `Handler::channel_close` fires the channel's abort token → `ExecEngine::cancel` → on Windows the session's job, then the process-**tree** kill (`taskkill /T` / the process group) |
| the client disconnects, or the carrier dies | the handler drops; `Drop` cancels every exec it still tracks |
| the grant's `session_secs` deadline | `arm_session_deadline` disconnects → the same `Drop` |
| the session itself vanishes under the pump | `handle.data` fails → the pump cancels the abort |
| any of the above after the command has exited, while something it started holds its output | the same abort, heard in the run's final wait (`session_job::finish`, every OS): the session's job on Windows, its process group on Linux and macOS; the run then stops waiting within 0.5 s, whoever holds the pipes (#3361) |
| the daemon leaves, by any route | on Windows the kernel ends the session's job as the process goes (§ [What outlives a session](#what-outlives-a-session-3303)) |
| a key-list (break-glass) session | unbounded, as its pty is; the 600 s inactivity timeout still reaps a dead carrier, 600 s after the last pass that was not a keepalive's (an idle session whose client answers the keepalives stays open, below) |

**Keepalives, and when a connection counts as live (FR-156 P1).** Both
servers, the worker's and the Windows SYSTEM service's, send
`keepalive@openssh.com` after each 30 s of a client's silence, and never close
a connection for want of an answer (`keepalive_max: 0`, `sshd::keep_alive` in
`agents/roomlerd/src/ssh.rs`). Any packet back is the client heard: the answer
(russh's client answers `REQUEST_SUCCESS`, OpenSSH's `REQUEST_FAILURE`), a
keystroke, a window adjustment. The transport stamps every read that returns
bytes, and an update waits for a connection only while its client was heard
within the last 90 s ([installation.md](installation.md#an-update-waits-for-live-work-3429)).
So an idle session whose client answers counts, and stays open past 600 s,
since each answer resets the inactivity timer; a connection whose client
stopped answering stops counting 90 s after its last packet, and still ends at
that timer. On Windows the stamp is the worker's, on the client's side of the
carry to the service. `ROOMLERD_LIVE_WORK_PROOF=0` gives both servers no
keepalive and counts every open connection, as before. On Windows the service
hands the switch it reads to the worker it starts as the person (FR-156 P1c:
`worker_switches` and `start_handing_on`, `crates/tunnel-core/src/env.rs:352`,
`:377`, called at the worker's spawn,
`agents/roomlerd/src/win_service/supervisor.rs:2094-2118`), so the two
servers agree, and `roomlerd set-service-env-var` sets it for both
([installation.md](installation.md#an-update-waits-for-live-work-3429)).

⚠️ russh accepts and **discards** data for a channel the client has closed —
the pump cannot tell — which is why `channel_close` is wired rather than
relying on a failed write. The abort token is minted **before** the consent
wait, so a channel closed while the operator is being asked leaves nothing to
run; the engine re-checks it before spawning. An interactive shell takes the same
abort (#3303): its pump stops on it and drops the pty, because a shell at a prompt
writes nothing that could fail.

**Redaction cannot split a secret.** Every masked shape — the registered agent
tokens, `Bearer <token>`, JWT-shaped runs — is whitespace-free, so
`StreamRedactor` settles bytes only at a **word boundary** (right after the
last ASCII whitespace); the word in progress waits in a carry and a token is
always masked whole. The literal pass runs over everything visible before the
cut, a settled prefix ending in `bearer ` is pulled back to the boundary before
it, and binary passes through byte-exact. Two bounds, both documented in the
spec: a whitespace-free run over 64 KiB is force-settled holding back
max(8 KiB, longest literal − 1) bytes, and a carry that waits 150 ms with no
new bytes is flushed (holding back a literal prefix and a `bearer ` context) so
a prompt with no trailing newline still appears. Unit tests drive every secret
kind through **every split offset** of a two-chunk split.

**Windows `console_user` streams too.** `CreateProcessAsUserW` with three
anonymous pipes (`supervisor::spawn_in_session_captured`) is what P5b always
used; its drain read each pipe to EOF into a `Vec`. `read_pipe_streamed` hands
each `ReadFile` to the raw queue with `blocking_send` from the drain thread —
and that *is* the backpressure on this platform: a full queue parks the thread,
the 4 KiB pipe fills, the child blocks on `WriteFile`.

**The kill switch** — `ssh_exec_streaming = false` (device-owned, default
**on**, read at daemon start, never server-settable) restores the pre-FR-89
path exactly: `run_fed` with the 1 MiB ceiling and the 300 s wall clock, the
output after the run, and a stderr notice when the ceiling cut it. **Fleet
RPC is unaffected either way**: `rc:rpc.exec` never calls the streaming
variant. ⚠️ With `ssh_exec_streaming = false`, a client that leaves is heard
by neither the run nor its final wait, on every OS: `buffer_to_channel` takes
no abort, and the 300 s wall clock bounds only the run (#3361).

**Exit status**: a real `0..=255` code is the SSH status; a signal-encoded or
absent one (killed, cancelled, refused) is **1**. It is sent only after the
pump delivered the last chunk, then `eof`, then `close` — the order `scp` and
scripts rely on.

### Interactive sessions (P4a Unix, P4b Windows)

`ssh <node>` allocates a terminal, runs a login shell on it, streams both ways,
and reflows when the client window changes — on **both platforms**, through one
surface: `agents/roomlerd/src/pty/{mod,unix,windows}.rs`. `ssh.rs` has a
single code path, which is deliberate: an interactive session is where a
per-platform divergence would be least visible and most annoying, and two
handlers would have grown two subtly different privilege and teardown stories.

**A pty session deliberately does not go through the exec engine.** Before
FR-89 the engine buffered a command's whole output to enforce a ceiling and
returned it at the end — the exact opposite of what an interactive session
needs, where the output *is* the interaction. One-shot commands stream through
the engine now too (above), but a terminal still needs a pty rather than pipes:
a pty merges the two streams, cooks line endings and gives the shell a tty. So
a terminal session has **no output ceiling and no wall-clock timeout**, as a
streamed command has. It keeps the parts that still apply: the same `RunAs`
identity model (via the same `exec::apply_run_as`, so every refusal is
identical and there is not a second privilege story for shells), the same
operator-consent gate, and process-group teardown.

Mechanics worth knowing:

- **A session's descriptors stay with the session.** Both ends of the pty are
  close-on-exec, so no other program the daemon starts holds either end, and
  the shell keeps its terminal on 0-2 and nothing else
  (`agents/roomlerd/src/pty/unix.rs:52`, `:94`):

  | Platform | How the ends are opened | Window in which a fork on another thread gets a copy |
  |---|---|---|
  | Linux | `posix_openpt(O_CLOEXEC)`, then the slave through `TIOCGPTPEER` with the same flags, or by its `ptsname_r` path with `O_CLOEXEC` on a kernel older than 4.13 (glibc's own `openpty` order) | none |
  | macOS | `openpty`, then both ends marked on the next line (`tunnel_core::child::set_cloexec`). macOS has no `ptsname_r`, and its `ptsname` answers in one static buffer that two sessions opening at once would share | `openpty` → the mark, covered by the sweep below |

  The macOS lane compiles this code on every PR that changes code
  (`cargo check -p roomlerd --lib --features ssh-server`). Its tests do not
  run on a Mac in CI: the Mac test build carries no `ssh-server`.
- **The shell sweeps.** In the child, after the privilege drop, every
  descriptor above stderr is marked close-on-exec
  (`tunnel_core::child::inherit_only_stdio_async`,
  `crates/tunnel-core/src/child.rs:465`; registered at
  `agents/roomlerd/src/pty/unix.rs:276`). It marks and never closes, so it
  cannot undo the drop. A one-shot command and a Fleet RPC command
  (`agents/roomlerd/src/exec.rs:2495`) and `sftp-server`
  (`agents/roomlerd/src/ssh.rs:1534`) sweep the same way. The overlay's TUN
  device is close-on-exec too ([overlay-communication.md](overlay-communication.md)).
- **The parent must close the slave** after spawning, or reads on the master
  never see EOF and a session whose shell exited would hang forever.
- **Linux reports `EIO`, not EOF**, on a master whose slave has been closed.
  Treated as end-of-session; treating it as an error would surface every normal
  shell exit as a transport failure.
- **The child `setsid`s and claims the tty**, so Ctrl-C signals the session's
  process group and not the daemon's.
- **Teardown signals the group with SIGHUP**, not just the shell — killing only
  the shell orphans whatever it was running, which keeps the pty alive.
- The terminal is allocated when the **shell starts**, not when `pty_request`
  arrives: that is when the identity is known and consent has settled, so a
  session about to be refused never gets a pty or a process.

#### Windows: ConPTY (P4b)

There is no pty pair to open. The console host owns the terminal:
`CreatePseudoConsole` returns an `HPCON`, and a process is attached to it by
passing that handle through a **process-thread attribute list**. Teardown is a
**job object** (`KILL_ON_JOB_CLOSE`) rather than a process group — Windows has
no `killpg`; § [What outlives a session](#what-outlives-a-session-3303) says
what the job guarantees. The output stream ends at `ClosePseudoConsole`, which blocks until
the host has flushed; a waiter closes it the moment the child exits, because
otherwise a reader waits forever for an EOF that the console host will never
send while the pseudoconsole lives.

Three things cost real debugging time and are commented where they live:

- ⚠️ **`STARTF_USESTDHANDLES` is required.** The pseudoconsole attribute gives
  the child a CONSOLE; it does **not** redirect its std handles. Without this
  the child inherits the *parent's* handle values, so the console attaches, the
  window title is set, `> CON` renders and the exit status is right — while
  everything the program writes to stdout goes somewhere the session never
  sees. Diagnose it in one line, inside the session:
  `echo a & echo b > CON` — if only the `CON` half comes back, it is this.
- ⚠️ **Inheritance must be BOUNDED.** `STARTF_USESTDHANDLES` needs
  `bInheritHandles=TRUE`, which alone hands the child *every* inheritable
  handle in the process — in a daemon, that is other sessions' pipes, and
  whoever inherits a write end keeps its owner's reader from ever seeing EOF.
  A second `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` attribute names exactly the two
  handles. Take both or neither.
- **The ends the daemon keeps are never inheritable.** Both pipes are created
  non-inheritable, so the input's write end and the output's read end, which
  the daemon holds for the whole session, reach no child of any spawn.
  The console's two ends are made inheritable only for the handle list, just
  before `CreateProcess*`, and are closed right after it. A process that
  another thread starts with unbounded inheritance inside that window gets
  those two, never the daemon's ends. `CreatePseudoConsole` itself needs no
  inheritable handle: it duplicates the two it is given.
- ⚠️ **The HPCON is passed BY VALUE**, not as a pointer. Get it wrong and
  `CreateProcess` *succeeds*, then the child dies instantly with `0xC0000142`
  (`STATUS_DLL_INIT_FAILED`) because its console never initialised — visible
  only as an empty session, so check the child's exit code before the pipes.

**`console_user` works here too** where the process serving SSH is SYSTEM, which
is the point on a corp-managed laptop: the same attribute list goes onto
`CreateProcessAsUserW` with the `WTSQueryUserToken` token and the user's own
environment block, so the shell is the signed-in user's, not SYSTEM's.
`WTSQueryUserToken` needs SYSTEM, and the process serving SSH is the
console-session **worker** (FR-94 §2). That is SYSTEM in SystemContext mode. On
an **attended** install, perMachine or not, the worker runs as the signed-in user,
so `console_user` is refused there with that reason rather than quietly handed a
different shell. The worker's `daemon` mode already opens shells as that user.
FR-105 serves sessions from the device's SYSTEM service once an administrator
turns that on, and there `console_user` works on attended installs too
(§ Through the device's SYSTEM service). `named:<account>` stays refused
on Windows for the same reason `exec` refuses it — becoming an arbitrary local
user needs that user's credentials.

### What outlives a session (#3303)

**A session that is lost ends what it started. A one-shot command that ends by
itself leaves what it deliberately started.** On Windows:

| How the session ends | `ssh node 'cmd'` | `ssh node` |
|---|---|---|
| the command ends by itself, or the shell `exit`s | what it left running **stays** | everything ends |
| the client goes: closed, disconnected, the carrier dead, the grant's deadline | everything ends | everything ends |
| the daemon stops | everything ends | everything ends |
| the daemon crashes or is killed | everything ends | everything ends |

"Everything" is the shell and whatever it started, at any depth, with the
exceptions under *What a job cannot promise*.

```mermaid
flowchart TD
  S["CreateProcess, suspended"] --> J["joins a kill-on-close job, then runs"]
  J --> R{"how does it end?"}
  R -->|"one-shot: the command ends and its output reaches EOF"| G["the job is let go:<br/>what it left running stays"]
  R -->|"interactive: the shell exits"| C["the job closes:<br/>everything ends"]
  R -->|"the client is gone"| T["the job is terminated:<br/>everything ends"]
  R -->|"the daemon leaves, by any route"| K["the kernel closes the job's handle:<br/>everything ends, with no code running"]
```

**It rests on the kernel, not on code running.** A process-wide exit runs no
destructor: a crash, `Stop-Process -Force`, or the runtime's budget
(`runtime_exit.rs`), which leaves a blocking read behind on purpose. So
`kill_on_drop` and `taskkill /T` cannot keep this promise, and `kill_on_drop`
never reached a grandchild anyway. A kill-on-close job needs neither: the
kernel closes the handle as the process goes, and ends every process in the
job. The handle is not inheritable, so no child can hold it open past the
daemon. The process is created suspended and joins before its first instruction,
so nothing it starts can be outside. One-shot: `session_job`
([`exec.rs`](../agents/roomlerd/src/exec.rs)). Interactive: `make_job`
([`pty/windows.rs`](../agents/roomlerd/src/pty/windows.rs)). Both nest inside the
Scheduled Task's job on a per-user daemon, and that outer job does not end them:
it has no kill-on-close limit.

**Measured on a Win11 guest** (#3303), on a candidate build of the change. Each
cell held six forms at once: a one-shot held by its shell, `ssh -tt node 'script'`,
a busy shell, a shell at a prompt, sftp, and a one-shot that had already returned
and left a child. A watcher outside every session polled the process list every
300 ms. "Gone" is every process of the five open forms, at any depth:

| Event | Per-user daemon | SYSTEM service, SystemContext, `daemon` | the same, `console_user` |
|---|---|---|---|
| the daemon stops | gone 1.7 s before the daemon's own exit | gone 3.0 s before it | gone 2.7 s before it |
| the client is killed | gone within 0.6 s; the daemon stays | within 0.9 s | within 0.6 s |
| the daemon is killed | gone in the daemon's own poll | the worker killed: in its own poll, and the service restarts it; the service killed too: in its poll | not read |
| the shell `exit`s, sftp says `bye` | its tree is gone | the same | not read |

The ended one-shot's child stayed in every cell, as designed. So the bound is: no
later than the daemon's own exit on a stop, within one 300 ms poll of it on a
crash, and under a second after the client goes. Neither shape logged
`could not put the session in a job object`. Unread: a corporate laptop with EDR,
a full-tunnel VPN, a locked screen, nobody signed in, and the sessions the SYSTEM
service serves itself (FR-105).

**Why a one-shot's end is different.** `ssh node 'Start-Process notepad'` returns
at once, and what it started is what the person asked for. Ending that would kill
it within milliseconds and say nothing. The job was never a boundary against
someone who means to leave something running (see below), so nothing is protected
by ending it. A command that ended lost nothing: its job is let go, the limit
first, so closing the handle ends nothing. A command has ended when it has exited
and its output has reached EOF, so a plain `ssh node 'msiexec /i x.msi /qn'` had
not ended when the daemon went: the session stayed open under the installer.

**Fleet RPC is the other way round, on purpose.** A command there runs in no job,
because it may stop this daemon and has to outlive it
(`roomler exec … self-update`, [`fleet-rpc.md`](fleet-rpc.md) § Bounds).
`ExecRequest::session_owned` is the switch: only `run_exec` here sets it, and
`a_fleet_rpc_command_and_what_it_started_outlive_the_daemon` locks the other side.

**What a job cannot promise.**
- A process in the job can ask another process to start something, and that one
  is outside: `schtasks`, WMI's `Win32_Process.Create`, a COM server, a service,
  an elevation through `Start-Process -Verb RunAs`, and whatever runs inside WSL.
  This is a promise about what a session leaves behind by accident, not a boundary
  against a person with a shell.
- If the session cannot join its job it still runs, because it may be the
  operator's one way into the box. The daemon's log says
  `ssh: could not put the session in a job object — descendants may outlive it`,
  and a client gone gets `taskkill /T`, as before. Search a fleet's logs for it.
  A command whose job cannot even be created runs the same way; a shell's is
  refused, as it always was. A process that cannot be resumed is ended, and a
  command says `failed to start …`.
- `sftp-server` has no job and needs none: it starts nothing and ends on its
  stdin's EOF, which a daemon leaving gives it.

**Upgrading from inside a session.** An upgrade started in a session finishes, and
the device comes back on the new version with nobody signing in, on both daemon
shapes. The session does not survive it: the stop ends the shell and the script
with the daemon. The install survives because `msiexec` in the session is only a
client. The Windows Installer service does the work, outside every session's job,
and finishes it with the client gone. Read on a Win11 guest from one candidate
build of the change to the next, both with the job:

| From inside the session | Per-user daemon | SYSTEM service, SystemContext |
|---|---|---|
| `msiexec /i x.msi /qn` typed at the prompt of `ssh node` | exit 0, back | exit 0, back |
| `ssh -tt node 'script'`, the script runs `msiexec` and waits | exit 0, back; the script ends at the stop, before it logs `msiexec`'s exit | exit 0, back, the same |
| `ssh node 'msiexec /i x.msi /qn'` | exit 0, back | not read |
| `ssh node "Start-Process msiexec …"` | not read | exit 0, back; the command returns in 1 s and its `msiexec` lives to the end |
| the client killed about a second after `msiexec` started | **1603**, rolled back: the old daemon never stopped and stayed online | not read |

From released 0.4.197, which has no job for a command, every form read ended the
same way on both shapes, except that the script outlived the stop and logged
`msiexec`'s exit: the orphan this section is about.

- **Back by itself, and nobody signs in.** The per-user daemon ran again 59 to 60 s
  after the install finished, on the guest's own clock: the installer registers
  the Scheduled Task with one-shot triggers 60, 180 and 600 s on
  (`START_AFTER_REGISTERING`, [`service.rs`](../agents/roomlerd/src/service.rs)),
  and the first starts it. The service ran again within 10 s of the upgrade's
  start, because its installer starts it.
- **The 1603 does no harm, and a retry works.** A client gone in the first seconds
  takes the nested removal of the old product with it, so the running
  `roomlerd.exe` cannot be replaced (`Error 1310`) and the installer rolls back.
  It is the "by hand with it running" case in
  [`installers.md`](../.claude/rules/installers.md). It predates the job:
  released 0.4.197 ends the tree on a client gone too, and gave the same 1603.
- **The `ssh` client is not told.** A stopping daemon sends no disconnect, so the
  client waits for its carrier to give up: 600 s in the read, then
  `roomler proxy` reports the connection reset.
- **Not read:** `roomlerd self-update` typed in a session, and
  `roomler exec … self-update`. By the code the first ends with the daemon, as
  `msiexec`'s client does, and its watcher with it, so `last-install.json` stays
  `InProgress` (#3289). The second runs in no job and outlives the daemon.

**A stop from inside a session ends the session before the script's next line.**
`Restart-Service Roomler`, or a script that stops the daemon and means to start it
again, leaves the device stopped: nothing is left to run the start. Use
`roomler restart`, which asks the daemon to restart itself and refuses unless it
can prove a supervisor (`docs/remote-config.md`).

**`ssh -t node 'cmd'` gets no terminal.** `exec_request` ignores the pty request,
so a command with `-t` or `-tt` runs in the exec engine like any one-shot.
`start_pty_session` runs only for a shell.

**Linux and macOS** (#3361). There is no job: a one-shot's container is the
process group its command leads (`process_group(0)`), and the step that settles a
finished command is the same as on Windows (`session_job::finish`,
[`exec.rs`](../agents/roomlerd/src/exec.rs)). A group is reached only by someone
who signals it, so the daemon's leaving ends it only as far as the service manager
does. Read by the Linux tests in `exec.rs` (`session_group_tests`), and **unread
on a device**:

| How the session ends | `ssh node 'cmd'` | `ssh node` |
|---|---|---|
| the command ends by itself, its output at EOF | what it left running **stays**: nothing signals its group after that (`what_a_command_left_running_when_it_ended_stays`) | the pty's master closes: hung up |
| the client goes while the command runs | its process group ends | the pump's abort drops the pty (`a_client_vanishing_ends_a_quiet_interactive_shell`) |
| the client goes after the command has exited, while something it started holds its output | its process group ends, and the run stops waiting within 1 s (`a_client_gone_after_the_command_exited_ends_its_group`). Until #3361 the run waited for as long as that process lived | not a case: the session is the shell |
| the daemon stops, or crashes | unread. By the code: under systemd no unit sets `KillMode=`, so the default `control-group` ends everything in the unit's cgroup; launchd and an unmanaged daemon reach no group, so a stop ends the command's direct child at most (`kill_on_drop`) and a crash ends nothing | unread. By the code: the pty's master closes as the process goes and hangs the shell up, with or without code running |

The shell is not collected while its group may still be signalled: an unreaped
zombie keeps its pid, and with it the group's id, reserved, so the `killpg` cannot
land on a group the kernel has handed to someone else since. `virtual_desktop.rs`'s
teardown keeps the same rule.

**What a group cannot promise.**
- A process that left the session's group is out of its reach: `setsid`, a
  `setpgid` into another group, a daemon's double fork. It does not hold the run
  either: once the group is ended, the run waits at most 0.5 s more for its output
  (`DRAIN_WITHIN`) and stops reading it
  (`a_process_that_left_the_group_does_not_hold_the_run_past_its_client`). Nobody
  reads that output after that, so the holder's next write to it fails (`SIGPIPE`),
  as when an OpenSSH session's reader goes. What the buffered path had collected by
  then is not sent.
- A command found outside a group of its own runs without the guarantee, and the
  daemon's log says `ssh: the session's command does not lead its own process group
  — descendants may outlive it`.
- Fleet RPC has no group, and its final wait is as it always was:
  `a_fleet_rpc_commands_final_wait_is_as_it_was` locks it.
- With `ssh_exec_streaming = false` a client that leaves is heard by neither the
  run nor its final wait, on every OS (the kill switch in
  § [One-shot commands stream](#one-shot-commands-stream-fr-89)).
  The buffered path's final wait hears only the engine's own cancel.

The rows a device must still give, as #3303 measured Windows: each session shape
(a one-shot held by its command, a one-shot that returned and left a process,
`ssh -tt node 'script'`, a busy shell, a shell at a prompt, sftp) against the daemon
stopping, the daemon killed with `SIGKILL`, the client killed, and the command
ending by itself, on Linux under the system unit, under the per-user unit and with
nothing supervising it, and on macOS under launchd. No lane runs the interactive
test on macOS.

### Which account a session runs as (P5a)

The device's `SshPolicy.account_mode` decides, and the agent maps it through
`RunAs`:

| Mode | Unix | Windows, the agent's own process (the worker) | Windows, through the SYSTEM service (FR-105) |
|---|---|---|---|
| `daemon` (default) | root | **the worker's identity**: SYSTEM in session 1 in SystemContext mode, the **signed-in user** on an attended install (FR-94 §2) | **SYSTEM, session 0**, on every install type |
| `named` | **drops to that account** | refused — becoming an arbitrary user needs that user's credentials | refused, the same |
| `console_user` | **drops to the person at the screen** (FR-97 P5a): logind's seat0 on Linux, `/dev/console`'s owner on macOS; refused while nobody is signed in there, and by an agent before P5a | **runs as the signed-in user** (`WTSQueryUserToken` + `CreateProcessAsUserW`) where the worker is SYSTEM (SystemContext mode); refused on an attended install, where the worker cannot ask for that token, and refused if nobody is signed in | **the signed-in user**, on every install type; refused, naming why, while nobody is signed in |

Which Windows column applies is the server's decision per grant, recorded in
`ssh_audit` as `ran_as` (`worker`, `system`, `console_user`): see
§ Through the device's SYSTEM service.

#### `console_user` on Linux and macOS (FR-97 P5a)

The mode means what it means on Windows: the person signed in at the device's own
screen, and nobody else. The agent finds them at each session, then takes the drop
a `named` account takes (`unix_priv::drop_to_console`,
[`exec.rs:1868`](../agents/roomlerd/src/exec.rs#L1868)). Exec, the pty and `sftp`
all go through `apply_run_as`
([`exec.rs:822`](../agents/roomlerd/src/exec.rs#L822)), so one rule covers all
three.

```mermaid
flowchart TD
  S["a session or command asks for console_user"] --> L{"who is at the screen?"}
  L -- "Linux: loginctl show-seat seat0 → ActiveSession,<br/>off the async worker, 1.5 s at most (#3822)" --> K{"that session's Class"}
  L -- "Linux: no answer within 1.5 s, or the lookup failed" --> X4["refused: could not tell who is there, try again"]
  L -- "macOS: stat -f %Su /dev/console,<br/>off the async worker, 1.5 s at most (#3853)" --> M{"root, empty, or _system?"}
  L -- "macOS: no answer within 1.5 s" --> X4
  L -- "no logind, no seat0, no active session" --> X1["refused: nobody is signed in"]
  K -- "greeter (the login screen), or any non-user class" --> X1
  K -- user --> A["that session's Name"]
  M -- yes --> X1
  M -- no --> A
  A --> R{"resolve the account, off the async worker,<br/>1.5 s at most (#3853)"}
  R -- "no answer within 1.5 s, or the lookup failed" --> X5["refused: could not look up the account, try again"]
  R -- "uid 0, or root's session at seat0" --> X2["refused: never root this way"]
  R -- "Linux: not the uid logind recorded for the session" --> X1
  R -- ok --> D{"the daemon runs as"}
  D -- root --> DROP["setgroups → setgid → setuid to them"]
  D -- "that same person" --> SELF["run as itself: no change of identity"]
  D -- "anyone else" --> X3["refused: cannot become them"]
```

| | Linux | macOS |
|---|---|---|
| Who is at the screen | the user of logind's `ActiveSession` on `seat0`, if its `Class` is `user` ([`companion.rs:5211`](../agents/roomlerd/src/companion.rs#L5211)) | the owner of `/dev/console`, which loginwindow hands to whoever logs in at the GUI, read as the pkg's postinstall reads it ([`companion.rs:2210`](../agents/roomlerd/src/companion.rs#L2210)) |
| Nobody, when | no logind, no `seat0`, an empty seat, a greeter (GDM's `gdm` at the login screen) | the login window (`root`), or a system account (`_mbsetupuser` during Setup Assistant) |
| A text console counts | yes: a login on the machine's own VT is a person at its screen | not applicable |

- ⚠️ **seat0, never "the first graphical session".** `graphical_session` takes the
  first active graphical session anywhere, and logind calls every seatless session
  active, so an xrdp user would read as the person at the screen. `seat0` is the
  machine's own screen by definition, and its active session is the one showing,
  as Windows' console session is.
- ⚠️ **A drop, never a gain.** A root daemon drops to the person; uid 0 is refused
  as it is for `named`. A per-user daemon whose own account is at the screen runs
  the command as itself, which changes no identity, and must not try to drop:
  `setgroups` needs root even to keep the groups it already holds. A per-user
  daemon whose owner is not at the screen is refused.
- ⚠️ **The person's account, not their desktop session.** The command gets their
  uid, groups, `HOME`, `USER` and `LOGNAME`, as a `named` account does, but not
  their graphical session's environment (`DISPLAY`, the session bus), and on macOS
  it runs outside their GUI login's launchd domain. Windows' `console_user` runs
  inside the person's session.
- ⚠️ **The server stores `console_user` off Windows only for an agent that
  advertises `console-user`** (`console_user_unsupported`,
  [`agent_ssh.rs:1127`](../crates/modules/network/src/routes/agent_ssh.rs#L1127)).
  An agent rolled back since refuses the session itself, as every agent before
  P5a did, so this half fails closed either way.

**Who is at the screen is asked off the async worker, 1.5 s at most (#3822).** On
Linux, logind and the account database are other processes, and either can stop
answering: a stopped `systemd-logind`, an SSSD or LDAP server stalled on a large
group. The agent used to run `loginctl` inline, on the async worker that applied
the account, for as long as it took. It now asks through the one seat0 lookup in
flight that a received file asks (`files::ask_seat0`, on a thread named
`seat0-lookup`, [`files.rs:1061`](../agents/roomlerd/src/files.rs#L1061)), awaited
from the session's own task, `SEAT_LOOKUP_WAIT` (1.5 s) at most
(`exec::console_account`, [`exec.rs:922`](../agents/roomlerd/src/exec.rs#L922)). It
asks at the same point as before: after every gate and the consent prompt, right
before the drop. A hung logind holds one thread for files, exec and SSH together,
and each later caller waits on that lookup within its own 1.5 s, starting none.

Only a person's answer is an account (`exec::console_person`,
[`exec.rs:975`](../agents/roomlerd/src/exec.rs#L975)):

| The lookup answers | The command or session |
|---|---|
| a person | runs as them, as before |
| nobody at the screen | refused, saying why, as before |
| nothing within 1.5 s, a lookup that failed or panicked, logind or the account database failing | refused: "Could not tell who is signed in at this computer's screen. Try again.", with why (the words a received file gets, #3711) |
| root's session at seat0 | refused, in words of its own since #3822 (before: the uid-0 check refused it) |
| a name whose account has another uid than logind recorded for the session | refused as nobody since #3822 (before: it ran as that other uid) |

The last two rows changed on purpose: a session and a received file now take one
person by one rule (#3688's `files::seat_of`). Nothing ever stands in for the
person: not root, not the daemon's own identity, not the person a lookup found
before. A refusal reaches the caller where every refusal does: the Fleet RPC
result's `error` (and so `exec_audit`), and `roomler-ssh: …` on the SSH client's
stderr for a command, a shell and `sftp` (`roomler: …` for `sftp` before #4229,
which also gave it no exit status). macOS reads
`/dev/console`'s owner off the async worker too since #3853, and the account the
person's name resolves to is looked up the same way on both
(§ The account is looked up off the async worker, below).

Tested in `exec::console_lookup_tests`, as the runner (rust-agent's "Test agent
under vp9-444") and as root (rust-recorder's #3822 step): with the lookup held up,
Fleet RPC's exec, SSH's exec, SSH's shell and SFTP are each refused within its wait
with the try-again text and run nothing; a 10 ms timer stays on time on a two-worker
runtime while they ask, and one lookup is in flight; an answer in time runs every
way as the person; and no answer but a person's runs anything.
`ssh::tests::a_console_user_refusal_reaches_the_ssh_clients_stderr` shows the
refusal on a real SSH client's stderr. Field verification is owed (a paused logind
on a Linux system install).

Field-proven 2026-10-18 on candidates (FR-97 §8). On a Linux root daemon
(Ubuntu, GDM), a command, a pty and `sftp` ran as the person signed in on seat0,
and were refused once GDM's greeter held the seat. A per-user daemon whose own
account was at the screen ran them as itself. On a Mac's root daemon they ran as
the GUI user and were refused at the login window. On the release, every one of
them had been refused as "a Windows concept".

#### The account is looked up off the async worker, 1.5 s at most (#3853)

`named` and `console_user` both end in an account lookup: `getpwnam_r`, then
`getgrouplist`, which reach the account database through NSS. On a domain-joined
Linux host that is SSSD, LDAP or Active Directory, on a Mac Open Directory, and any
of them can stop answering. The agent used to run the lookup inline, on the async
worker that applied the account, for as long as it took, so a stalled SSSD held that
worker and every socket and timer on it: the shape #3830 measured for a hung logind.

The lookup now runs on a thread of its own, named `account-lookup`, through one
lookup in flight **per account name** (`one_in_flight::OneInFlightPerKey`,
[`one_in_flight.rs:407`](../agents/roomlerd/src/one_in_flight.rs#L407); the
daemon's `ACCOUNTS`, [`exec.rs:1553`](../agents/roomlerd/src/exec.rs#L1553)). The
session's own task awaits it `ACCOUNT_LOOKUP_WAIT` (1.5 s) at most
(`unix_priv::session_account`,
[`exec.rs:1575`](../agents/roomlerd/src/exec.rs#L1575)), at the same point as
before: after every gate and the consent prompt, right before the drop.

- **Keyed by the name.** `named:ana` and a `console_user` session whose person is
  `ana` share one lookup, and another account gets its own. While the account
  database hangs, every retry for an account waits on the lookup already running
  and starts none, so the hang holds one thread per account asked, however often
  it is asked.
- **Only a lookup that began after the question answers it** (#3796's rule). A
  lookup already running is waited out, and its answer is left to the callers it
  was started for. No answer from before the question, late or remembered, ever
  names the account a command runs as.
- **The map holds only the lookups that run.** The lookup's own thread removes its
  account's entry as it ends, answered, failed or panicked.
- **Fork safety is unchanged.** The account (uid, gid, groups, home, name) is still
  resolved in the parent, now on the lookup's thread, before the fork. The child
  only calls `setgroups`, `setgid`, `setuid`, `getuid`, `geteuid` and `chdir` over
  memory the drop already owns.

What the lookup gives decides the session (`unix_priv::in_time`,
[`exec.rs:1608`](../agents/roomlerd/src/exec.rs#L1608)):

| The lookup, within 1.5 s | The command or session |
|---|---|
| resolves the account | runs as it, as before |
| no such account, uid 0, a name with a NUL byte | refused in the words it always had, with no try-again |
| gives no answer, returns an error from the account database (`getpwnam_r` failing), or panics | refused: `cannot run as "<name>": Could not look up the account to run as in this computer's account database. Try again. (<why>)`. Nothing runs, as anyone |

`console_user` asks who is at the screen first (#3822's 1.5 s on Linux; on a Mac
the owner of `/dev/console`, a `stat` child, now asked through one lookup in flight
on a thread named `console-owner`, `exec::ask_console_owner`,
[`exec.rs:1018`](../agents/roomlerd/src/exec.rs#L1018), with #3822's
try-again words when it gives no answer), then looks the person's account up as
above, so it waits 3 s at most. The refusal reaches the caller where every refusal
does: the Fleet RPC result's `error` (and `exec_audit`), and `roomler-ssh: …` on the
SSH client's stderr for a command, a shell and `sftp` (`roomler: …` for `sftp`
before #4229).

Tested, with the account database stood in for each test's own tasks:
`exec::console_lookup_tests::account_database` runs as the runner (rust-agent's
"Test agent under vp9-444", with the shell) and as root (rust-recorder's
#3822/#3853 step). With the database stalled, `named` and `console_user` are refused
every way within the wait with the try-again words and run nothing. A 10 ms timer on
a two-worker runtime stays on time while they ask, and asks for one account share
one lookup while another account gets its own. A lookup that answers in time drops
as before, and no answer but an account runs anything.
`exec::mac_console_lookup_tests` (the macOS lane) does the same for the console's
owner and for `named` on a Mac. Field verification is owed: a paused SSSD on a Linux
system install.

#### The blocking callers share the lookup, 1.5 s at most (#3855)

The other callers that drop to a person, or read an account's ids, run on blocking
threads of their own: `exec::drop_to_std` (Remote Apps on a person's desktop, the
recorder's launch, the portal's session helper and every helper it runs, the tray's
session environment) and `account_ids` / `account_home` (the recorder's and received
files' identity). Each looked the account up inline, so while the account database
hung, every ask held its blocking thread for as long as the hang lasted. They now ask
the same lookup in flight (`unix_priv::account_blocking`,
[`exec.rs:1314`](../agents/roomlerd/src/exec.rs#L1314), through
`OneInFlightPerKey::ask_blocking`,
[`one_in_flight.rs:452`](../agents/roomlerd/src/one_in_flight.rs#L452)), 1.5 s at most
from the caller's own thread. The recorder's uid is looked up through one lookup in
flight per uid (`account_name`, [`exec.rs:1479`](../agents/roomlerd/src/exec.rs#L1479)).
An ask from the recorder's launch and an exec as the same account share one lookup.
A refusal carries the try-again words above through each caller's own error:

| Caller | Its thread | The refusal |
|---|---|---|
| Remote Apps on a person's desktop (`apps::linux`, `LinuxWm::cmd`) | `spawn_blocking` for `rc:apps.*`, the caps probe's thread for the hello | `cannot_run_as`: ``cannot run `wmctrl` as <user>: cannot run as "<user>": Could not look up …`` |
| The recorder's launch (`spawn_as_account`) and its identity (`Account::by_uid`) | `spawn_blocking` | `could not launch the recorder: …`; acting as them logs `could not act as the recorder's identity` |
| The portal's session helper (`capture::portal::helper::spawn_child`): capture, detection, audio, keep busy, the notification prompt and the being-viewed notice | the capture, audio and keep-busy threads, a detection thread, `spawn_blocking` | `cannot run the portal helper as the session's owner: …` |
| The tray's session environment (the prompt's start, `docs/desktop-companion.md` §10.2; the post-install launch; the post-update restart) | `tray-start`, `spawn_blocking` | the tray starts with logind's four variables, as on any failed read |
| Received files' person (`files::seat_now`) | `seat0-lookup` | bounded by its own 1.5 s already |

Fork safety is unchanged: the account is resolved in the parent, before the fork.
Tested in `exec::console_lookup_tests::account_database::blocking` (both lanes above):
with the database stalled, each blocking caller is refused within 1.5 s with the
try-again words, and blocking asks and a `named` exec for one account share one
lookup; the control resolves as before, and as root the child runs as the person.
Remote Apps' and the recorder's own refusals are tested where they live
(`apps::linux`, `recording::launch`).

#### A session's hold on the device never waits for logind (#3871)

Every SSH session, in any account mode, asks the device to stay awake while it lives:
its handler holds the power keeper's activity count, as an exec run and a
remote-control session do (FR-55's rule 1, [`power.md` §1](power.md)). On Linux the
keeper takes a logind inhibitor for that, and logind may not answer. The keeper used
to wait for it on an async worker, which on a lab host froze the whole runtime for
20 s: every session, exec and the control connection, until the person socket's
lookup gave up at `loginctl`'s 25 s timeout. That was the SFTP stall #3822 measured;
SFTP was only the session that happened to start. The keeper now asks on a thread of
its own and never waits for the answer ([`power.md` §1.1](power.md#11-the-keeper-never-waits-for-the-os-3871)).
A session that starts while logind hangs runs as it would, and the device is held
once logind answers.

#### Where a session starts (FR-97 P5b)

A person's session starts in their home, where sshd and Windows' OpenSSH start
it: the shell, a command and `sftp`. Before P5b they started in the daemon's own
directory, `/`, so `scp f node:` aimed a relative path at a directory the person
could not write to.

| Session as | Linux and macOS | Windows |
|---|---|---|
| `daemon` | the daemon's directory, as before | the worker's directory, as before |
| `named` | the account's home | refused, as before |
| `console_user` | the person's home | the person's profile (P4b did it for `sftp`) |

- ⚠️ **The `chdir` runs in the child after the drop**, as the person
  (`unix_priv::start_in_home`). A root-squashed NFS home refuses root, so a
  parent-side `current_dir` would have failed the whole session. A home the
  person cannot enter leaves the child where it was, which is sshd's fallback too,
  and the daemon logs a missing home.
- Fleet RPC is unchanged: a command starts in its `cwd`, or where it always has.
- Kill switch: `ROOMLERD_SSH_START_IN_HOME=0` puts the old start back. On a
  SystemContext Windows device, set it in the service's environment
  (`roomlerd set-service-env-var`), as for `ROOMLERD_SFTP_AS_USER`.

Field-proven 2026-10-18 on candidates (FR-97 §8). On a Linux root daemon, `named`
and `console_user` sessions started in `/home/wlab`, where the release had started
them in `/`, and a relative `sftp put` landed there instead of failing. `nobody`,
whose home does not exist, ran from `/`. On a Windows SystemContext guest, a
`console_user` command and shell started in `C:\Users\vmtest`, not System32. The
kill switch put both back.

**Both paths obey this, and it took a fix to make that true.** A grant carries
the policy's `account_mode`. A key-list session has no policy behind it, so it
uses the device-owned `ssh_account_mode` — and while that was unset it fell
back to the daemon's own identity, meaning listing a key quietly handed out
SYSTEM/root and a policy of `console_user` was simply untrue for that path.
Unset now means the session authenticates and runs nothing: a command, a shell
or `sftp` ends with the reason on stderr and exit status 1 (since #4168 the
shell's and `sftp`'s reach the screen as well, § A refusal ends like a program
that could not start). (Authenticate-then-refuse rather than refuse-the-auth,
because it can explain itself; a bare auth failure cannot.)

The rule the whole type exists to enforce: **never silently run as something
more privileged than was asked for.** A policy that says `console_user` on a
host that cannot obtain that token FAILS the command; it does not fall back to
SYSTEM. Falling back is how an operator ends up believing sessions are
unprivileged while they are root — the worst outcome, because it is invisible
until it isn't. An account mode this agent doesn't recognise (a newer server)
is likewise an error, never a downgrade.

The Unix drop is `setgroups` → `setgid` → `setuid`, **in that order** — after
`setuid` the process can no longer change either, so a reversed order silently
leaves the child in root's supplementary groups, which is the classic
privilege-retention bug and looks like a successful drop from outside. The
result is then verified (`getuid`/`geteuid`) rather than assumed. Account and
group lookup happen in the *parent*: everything between `fork` and `exec` must
be async-signal-safe and must not allocate, since a malloc lock held by another
thread at fork time is never released in the child. Since #3853 that lookup runs
on the parent's `account-lookup` thread, 1.5 s at most, never on the async worker
(§ The account is looked up off the async worker, 1.5 s at most).

Naming an account that resolves to uid 0 is refused. Not because running as
root is impossible — `daemon` already is root there — but because it has to be
the policy's explicit choice rather than a side effect of naming an account
that happens to be uid 0.

⚠️ `daemon` is still the default, so a device whose policy has not been set
runs sessions as the **daemon's own identity**: root under systemd, and on
Windows the console-session worker's (SYSTEM in SystemContext mode, the
signed-in user on an attended install). That is the same identity Fleet RPC had
before FR-94. Listing a key in `ssh_authorized_keys` grants that identity to its
holder unless the policy says otherwise. Key-list sessions never reach the
device's SYSTEM service: its port refuses them (FR-105).

### The device's own ceiling — `ssh_max_privilege` (M5)

Everything above is decided by the **server**: the org switch, the permission
bit, the `SshPolicy`, the account mode, the consent mode. That is the right
shape for administering a fleet, and it has one consequence worth stating
plainly — a control plane that mints `account_mode = daemon` with
`consent_mode = auto` gets an **unattended root shell on every device that
answers**, with nothing on the device consulted. `ssh_account_mode` does not
help here; it governs only the key-list path.

`ssh_max_privilege` is the device's own answer, and the only gate in the list
that still holds when the server is the compromised thing:

```bash
roomler config set ssh_max_privilege console_user
```

Set to `console_user`, a grant asking for the daemon identity is **refused, not
downgraded** — a caller who asked for root and silently got a user shell has
been told something untrue about their own session, and would read every later
permission error as the command's problem rather than the device's answer. The
refusal names the setting on stderr at run time, and OpenSSH shows it for a
command, a shell and `sftp` alike (#4168).

**Unset is permissive** and changes nothing, deliberately: a device-side
ceiling that arrived switched on would revoke a working configuration in the
middle of a fleet roll, and the device you lose root SSH to is liable to be the
one you needed it for. Every SSH-enabled device that has not chosen says so in
its start-up log. `named:<account>` is not accepted as a value — a ceiling has
to be an ordering, and "is `named:svc-backup` above or below `console_user`?"
has no answer.

### Through the device's SYSTEM service (FR-105)

On an attended Windows install the agent's own process, the worker, *is* the
signed-in user. SSH there could never be SYSTEM, and `console_user` was refused.
FR-105 serves such sessions from the device's **SYSTEM service** (the one FR-94
gave Fleet RPC) once an administrator turns that on. The rule is FR-94's:
**nothing the signed-in user can write decides what SYSTEM runs.** The worker
still carries the bytes, but only ciphertext: the SSH transport ends in the
service.

**Turning it on**, elevated, on the device (from 0.4.136):

```
roomlerd anchor create --server https://roomler.ai --token <enrollment-token> --device <device id> --ssh system
roomlerd anchor ssh off|console_user|system   # an anchor that exists
roomlerd anchor status                        # "ssh: ON, …" and the service's host-key fingerprint
```

The ceiling belongs to the anchor (`HKLM\SOFTWARE\Roomler\ExecService`, SYSTEM and
Administrators only, with the service's host key beside it since #3737: [`fleet-rpc.md`](fleet-rpc.md#where-the-anchor-lives-3737)) and defaults to **off**, so every FR-94 anchor
reads as off and no device gains SYSTEM SSH by updating. `system` permits
`daemon` and `console_user` grants; `console_user` permits only that one. A
grant outside the ceiling takes the worker path, exactly as before: that is a
routing decision, not a refusal.

**How a grant gets there.** The server sends a grant to the service only when
both halves agree (`routes_ssh_via_service`,
`crates/modules/network/src/routes/agent_ssh.rs`):
- its own record: a Windows device, anchored, whose service published an
  endpoint (`PUT /api/agent/service/ssh-host-key`, with the service's own
  credential) under **this** anchor, with a ceiling that permits the mode;
- the device's live word `ssh-system`, which the worker advertises while the
  service answers its health ring with a ceiling above off and the person's
  `ssh_enabled` is on. It is matched by equality: `ssh` is its prefix.

```mermaid
sequenceDiagram
  participant C as caller (roomler ssh)
  participant S as server
  participant W as worker (signed-in user)
  participant V as SYSTEM service
  C->>S: POST …/agent/{id}/ssh
  S->>S: both halves agree, so an ssh_pending row (claimable for 10 s)
  S->>W: rc:ssh.grant {grant_id, via_service: true}
  W->>V: doorbell ring: SshGrant {grant_id}
  V->>S: POST /api/agent/service/ssh/{grant_id}/claim (service credential)
  S-->>V: the grant: caller key, account, expiry
  Note over S: the claim IS the acknowledgement, on any pod
  S-->>C: dial the overlay address on port 2223, pin the SERVICE's host key
  C->>W: TCP to port 2223 (intercepted by SplitTun, no socket bound)
  W->>V: the SSH pipe: Data frames, ciphertext only
  V-->>C: authenticated by the grant key, a shell as SYSTEM (session 0) or the console user
```

- **The pipe** is `\\.\pipe\roomler-ssh-service`: the doorbell's DACL, created
  first-instance only, at most 8 sessions, and the worker refuses one SYSTEM
  does not own. Frames are a kind byte, a big-endian `u32` length and a payload:
  `Hello`, `Data` (≤ 64 KiB), `Eof`, and `Ask`/`Answer` (≤ 4 KiB of JSON) for
  consent. Anything oversized, unknown or malformed ends the connection.
- **The grant is pulled, never relayed.** The worker pushes nothing to the
  service but a grant id; the service claims the grant from the server with
  its own credential (single use, this device only, inside the caller's wait),
  and holds it in its own table. A refused claim answers 404 and writes an
  `ssh_audit` row `claim_refused` with no person behind it.
- **Consent stays the person's.** The service asks over the pipe, and the worker
  answers with the same prompt chain its own sessions use. On the field run an
  unanswered prompt read the same on both paths.
- **Either half can refuse.** The worker refuses a via-service grant when its
  person's `ssh_enabled` is off, when `ssh_max_privilege = console_user` meets a
  `daemon` grant (M5 above), or when `ROOMLERD_SSH_VIA_SERVICE=0` is set.
- **A copy rings nothing.** The worker rings the service once per grant id. A
  copy of an id it has already handed on, or refused, is dropped with a warning
  and answers nothing, because a refusal there could undo the first copy's
  claim (#3558, [below](#a-grant-id-is-honoured-at-most-once-3558)).

What the signed-in user controls, and why none of it widens port 2223:

| The user can change | On the SYSTEM service's port |
|---|---|
| `ssh_authorized_keys` and `ssh_account_mode` in their config | the service's server has **no key list**. A key the user lists opens port 2222 as that user, and port 2223 answers `Permission denied` |
| the doorbell (a forged `SshGrant` ring) | the service claims with its own credential; the server refuses an id that is not pending for this device and audits it |
| the worker's host key (re-minted and republished) | a via-service grant returns the key the **service** published with its own credential; the worker's key pins only the worker path |
| `forward_acl` | `direct-tcpip` is refused on the service's port in v1 |
| the `ssh-system` word (a worker that lies) | the server also needs the endpoint the service published under the current anchor, and the caller pins a key only the real service holds |

**Revocation.** `roomlerd anchor ssh off` (the device withdraws `ssh-system`
within about 30 s), un-anchoring (`DELETE …/agent/{id}/exec-anchor`, immediate:
the server's half alone suffices), a re-anchor or a removal (the published
endpoint names the old anchor). Each sends grants back to the worker, and the
audit says `worker`.

**Kill switches:** the server's `rc.ssh_via_service = false`; the device's
`ROOMLERD_SSH_VIA_SERVICE=0` (the worker drops the word and stops intercepting
2223); the anchor's `ssh = off`, the default.

**`roomler proxy` needs nothing new.** It carries bytes for stock `ssh` to the
port in your ssh config, for key-list sessions, and only the worker's port
(2222) honours a key list. `roomler ssh` dials whatever port the grant names.

**The audit and the UI.** `ssh_audit.ran_as` records the server's decision. The
admin UI's *As* chip reads it together with the grant's `account_mode`, so an
attended device's `daemon` session through the worker is never shown as SYSTEM.
The SSH policy dialog says which identity each choice means on that device,
from whether it advertises `ssh-system`.

⚠️ **Not in v1:** the service owning the overlay socket and the WireGuard key
(D3). On an attended install with nobody signed in there is no worker, so the
device is offline. A SystemContext install keeps its worker at the logon screen;
there `daemon` still works through the service, and `console_user` is refused,
naming why.

Field-verified on the 0.4.136 candidate, attended and SystemContext, including
the claim landing on the other prod pod:
`docs/fr/FR-105-roomler-ssh-as-system.md` §8.

## 4. Authorization, and the gap P3 closes

| Gate | Owner | State |
|---|---|---|
| 0 — carrier identity | topology | **live.** The connection cleared WireGuard against a netmap key, so the peer is a specific enrolled node in a specific org — a cryptographic fact, not a claim |
| 1 — org kill-switch (`remote_ssh_enabled`) | server | **live.** Default off, and a *separate* switch from `remote_exec_enabled`: allowing bounded diagnostic commands is not the same decision as allowing interactive sessions |
| 2 — caller permission (`SSH_DEVICE`, `1 << 29`) | server | **live.** A *separate* bit from `EXEC_DEVICE` and, like it, deliberately **not** in `DEFAULT_ADMIN` |
| 3 — `SshPolicy` | server | **live.** `SshMode::Off` default, `can_originate` on the *originating* device, user/role allowlists, `account_mode`, consent |
| 4 — `ssh_enabled` | the device | **live.** The refusal that survives a compromised control plane. A grant needs no entry in `ssh_authorized_keys`: that list is the separate break-glass route, empty by default (#4325) |

All four are default-deny, and each is owned by a different party, so no single
compromise is sufficient.

### The API

| Route | Permission | What |
|---|---|---|
| `POST …/agent/{id}/ssh` | `SSH_DEVICE` (gate 2) | Ask for a session. 200 with where to dial — once the device has confirmed the grant (FR-83, ≤ 10 s) — or with which gate refused |
| `PUT …/agent/{id}/ssh-policy` | `MANAGE_AGENTS` | Gate 3. Deciding a device *may* be SSHed into is a management act, distinct from being allowed to do it |
| `GET`/`PUT …/ssh-settings` | `MANAGE_AGENTS` / `MANAGE_TENANT` | Gate 1. Writing needs the higher bar — one switch governs the org |

The device-originated leg (`rc:ssh.request`, for `roomler ssh` from a laptop's
LocalAPI) goes through the **same** `dispatch`, so there is exactly one place
the gates are evaluated regardless of how a request arrived.

The server's last word is the grant's **confirmation**, not the session: the
session runs over a path the server is not on. Every failure up to that point —
the server's gates, and since FR-83 the device's own answer to the grant — is
enumerated and answered before the caller dials, each naming which gate said
no; "denied" without a reason turns a five-second config fix into a support
ticket.

### How a grant works (P3a — shipped)

The caller mints an **ephemeral keypair per session** and sends only the public
half in `rc:ssh.request`. If the server authorizes, it pushes
`rc:ssh.grant` — that key, the principal's name, the account mode, an expiry —
to the **target**, waits for the target to confirm it holds it
(`rc:ssh.grant_ack`), and only then answers the caller with where to dial.

```mermaid
sequenceDiagram
    autonumber
    participant C as caller
    participant S as server
    participant D as target device
    C->>S: rc:ssh.request / POST …/ssh (session public key)
    S->>S: gates 1–3, rate limit, mint grant, park a waiter
    S-)D: rc:ssh.grant
    D->>D: gate 4 · record_grant → the key is in the table auth reads
    D-)S: rc:ssh.grant_ack { grant_id, refused? }
    alt recorded
        S->>C: address + port + host key
        C->>D: SSH over the overlay — authenticated by the grant
    else refused (gate 4, invalid, or expired from an older agent)
        S->>C: which one, by name
    else no ack within 10 s
        S->>C: grant_unconfirmed — never an address
    end
```

### The grant is confirmed before the caller dials (FR-83 — shipped)

Until FR-83 the server answered the caller as soon as the grant was **queued**
for the target, and queued is not recorded. On 2026-09-23 the FR-81 stress lane
caught a corp laptop — on DERP, behind a TLS-inspecting middlebox — recording a
grant **4.4 s after** it had refused the session that grant was for: the caller
(a VM on a fleet host, fast to the server) dialled first, the device correctly
found no grant for the key, and the user saw `Permission denied (publickey)`
about keys and policies that were all correct (#1597). It is path-dependent —
the same device passed 3/3 from a caller whose route to the server was no
faster than its own — which is the hardest shape to diagnose from a report.

Now an agent advertising **`ssh-grant-ack`** answers every grant, and does so
only after `record_grant` has put the key in the table its auth path reads — so
"acknowledged" means "a connection with this key succeeds from now". The server
holds the caller for that answer, bounded at
`ssh_limits::GRANT_ACK_TIMEOUT_SECS` (10 s: twice the worst lag measured,
inside the originating device's own 30 s wait, leaving most of the 60 s grant
life to dial in), and logs `confirmed_after_ms` on every confirmed grant.

| the device's answer | what the caller hears (`SshDenyReason`) |
|---|---|
| recorded | where to dial |
| `ssh_disabled` — gate 4 | `agent_disabled` |
| `expired` — only from an agent released before #3511: its clock read the grant's timestamp as already past, because it ran ahead of the server's | `grant_expired_on_arrival` |
| `invalid` (a key that does not parse here, or since #3558 a copy of a grant id the device has already seen), or a reason newer than the server | `grant_refused` |
| nothing within 10 s | `grant_unconfirmed` — **never an address**: the one thing known is that the device has not confirmed |

⚠️ `ssh-grant-ack` is **equality-matched** — `ssh` is its prefix exactly as it is
of `ssh-consent`, and every agent before FR-83 advertises `ssh` and never acks,
so a prefix match would make every grant to those devices wait out the bound
and then be refused. Such an agent is answered exactly as before, without
waiting.

⚠️ The capability is read from the **live connection** (the Hub entry), never
the stored agent row — after a rollback the row still promises an ack the
running agent never sends.

⚠️ An ack confirms only if it arrives on the socket of the agent the grant was
pushed to; one from any other socket confirms nothing and leaves the slot for
the real answer. Grant ids are ObjectIds — structured, not secret.

⚠️ `refused` is decoded **leniently**: an unknown spelling from a newer agent
lands on a refusal, never on "recorded" (which would send a caller to dial a
device that has just said no) and never on a parse error (which would drop the
frame and turn a clear refusal into `grant_unconfirmed` after the full wait).

The agent does not verify a signature on the grant, and does not need to: the
frame arrived over the control WebSocket it is already authenticated on, the
same trust path `rc:request` uses to open a remote-control session. No shared
secret with the server, no key distribution, nothing long-lived anywhere.

What the agent *does* enforce locally, because "the server said so" is not a
reason to accept an unbounded table or an eternal key:

- **Single use.** A redeemed grant is removed, so a captured public key cannot
  be replayed into a second session even inside its lifetime.
- **Each grant id at most once** (#3558). A copy of a grant whose id is still
  pending, or left the table in the last ten minutes (redeemed, expired or
  dropped), is refused and not recorded, so it can neither open a second
  session nor give the key a fresh window. 256 ids are remembered, the oldest
  forgotten first ([below](#a-grant-id-is-honoured-at-most-once-3558)).
- **A local deadline**: 60 s from the grant's *arrival*, on the device's
  monotonic clock (`Instant`), whatever the server's timestamp says (#3511,
  next section). A skewed clock or a compromised control plane can neither
  mint an immortal grant nor make a device refuse every grant.
- **A capped table** (16 pending), so the control plane cannot grow agent
  memory. Overflow drops the oldest, which is the one closest to expiry anyway.
- **A session lifetime** (`session_secs`, requested by the caller, clamped both
  sides; 0 = the 12 h ceiling). A granted session's deadline runs from the
  moment it authenticates ([`ssh.rs:1971`](../agents/roomlerd/src/ssh.rs#L1971)).
  Enforced at the deadline by disconnect: the terminal's process group dies
  with the pty, and an exec still in flight is bounded by the engine's own wall
  clock. Only key-list sessions are unbounded — deliberately, because the
  break-glass session must not die under whoever is fixing the control plane.
- **Gate 4 again.** A device with `ssh_enabled` off refuses to record grants at
  all rather than accumulating credentials it would never honour — and since
  FR-83 says so in its acknowledgement, so the caller is told it was gate 4.
  Before, the server sent the caller to dial a port that nothing intercepts
  when SSH is off, and the answer was a bare `Connection refused`.

Grants are tried before `ssh_authorized_keys` and take precedence; sessions
authenticated by a grant carry the roomler principal into the log and the audit
record, which a key-list session cannot.

### The device's clock does not decide a grant's window (#3511)

Until #3511 the target judged the grant's `expires_at_ms`, a reading of the
**server's** wall clock, against its **own**: the window was
`min(expires_at_ms − now, 60 s)`, and a zero window was refused as `expired`.
That measured the skew between the two machines, not the grant's age. On
2026-11-05 a Windows device whose clock ran about 73 s ahead of the server's
refused every grant (`grant_expired_on_arrival`) while remote desktop, exec and
tunnels worked on it. A device 60 s or more ahead could never take a grant, one
30–60 s ahead got a window that a slow WireGuard handshake could outlast, and
one behind the server took even a late grant for the full window.

Now the window is the TTL from **arrival**, on the device's monotonic clock:

| side | where | what it does |
|---|---|---|
| the device | `record_grant` ([`ssh.rs:3682`](../agents/roomlerd/src/ssh.rs#L3682)) | holds the grant `GRANT_TTL_SECS` (60 s) from the moment it arrives, whatever the timestamp says. It logs the timestamp's reading by its own clock as `server_expiry_in_ms` on `ssh: grant recorded`, and warns when that is already past (`:3714-3723`), so a skewed clock stays visible |
| the server | `decide` ([`agent_ssh.rs:445`](../crates/modules/network/src/routes/agent_ssh.rs#L445)) | tells the TARGET `expires_at_ms` = mint + 60 s + `DEVICE_EXPIRY_SLACK_SECS` (10 min, [`models.rs:3073`](../crates/remote_control/src/models.rs#L3073)), on `rc:ssh.grant` (`agent_ssh.rs:465`) and in the FR-105 `ssh_pending` row the service claims (`:491`). The caller's copy stays mint + 60 s |

The slack is for agents released before #3511, which still take
`min(expires_at_ms − now, 60 s)`. From the server release that carries it they
take up to ten minutes of skew, and the 60 s ceiling that every released agent
applies (it came with SSH itself, #544) still caps the window. It does not make
a grant longer: the caller's `expires_at_ms`, the row's `claim_by`
(`agent_ssh.rs:496`) and the row's TTL stay on the server's clock. The device's
daemon also measures its skew against the server's HTTP `Date` at start and
warns past 60 s (`preflight: clock skew vs server`,
`agents/roomlerd/src/preflight.rs:117`).

**What bounds a grant that arrives late.** The absolute timestamp was the guard
against a late grant, and only on a device whose clock was not behind the
server's. These bounds hold whatever the device's clock says:

1. **FR-83.** The caller is told where to dial only once the target's
   `rc:ssh.grant_ack` is back, within `GRANT_ACK_TIMEOUT_SECS` (10 s,
   `models.rs:3085`). Later than that the answer is `grant_unconfirmed`
   (`agent_ssh.rs:599`), never an address.
2. **FR-105.** The SYSTEM service can claim a via-service grant only before
   `claim_by`, mint + 10 s on the server's clock (`agent_ssh.rs:496`; the claim
   filters on it, `crates/services/src/dao/ssh_pending.rs:56`).
3. **The caller's key is single-use.** `roomler ssh` makes a fresh key for every
   session (`agents/roomler-cli/src/sshcmd.rs:46`) and drops it on any refusal
   (`:59-61`), so a grant that lands late admits a key nobody holds.
4. **A queued grant dies with its connection.** It waits on the connection's
   own queue (`crates/modules/fleet/src/hub.rs:3528`), so a reconnect drops it,
   and a connection that hears nothing for 80 s (`WS_RX_DEADLINE`,
   `agents/roomlerd/src/signaling.rs:70`, checked at `:2977`) reconnects. On a
   live connection a grant cannot be recorded much later than that.
5. **The table.** Single use, 16 pending at most
   (`agents/roomlerd/src/ssh.rs:3616`), and no window longer than 60 s from
   arrival. A copy of a grant gets no window at all: it is refused while its
   id is pending and for ten minutes after the id left the table (#3558, next
   section).

One case is left: a caller of the HTTP route who keeps a reusable key after a
`grant_unconfirmed` and dials anyway (the route takes any OpenSSH public key,
`agent_ssh.rs:1225`). On a stalled control connection, a grant that lands late
could then be redeemed up to about 165 s after mint, instead of 60 s. That
matters only if the caller's authorization was revoked in between. #3511
records that decision.

| | server before #3511 | server with #3511 |
|---|---|---|
| **agent before #3511** | refuses every grant from about 60 s ahead | takes grants up to about 10 min ahead; the window stays ≤ 60 s from arrival |
| **agent with #3511** | takes grants at any skew, 60 s from arrival | takes grants at any skew, 60 s from arrival |

### A grant id is honoured at most once (#3558)

`record_grant` used to append whatever arrived. A grant delivered twice became
two redeemable entries, and `take_grant_for` matches by key and removes one, so
two connections with that key could each redeem one. A copy that arrived after
its grant was redeemed was recorded as new, and since #3511 with a fresh 60 s
window from its own arrival. Today's server sends each grant once, on one path,
so this takes a duplicated or replayed frame. The rule it broke is the one the
table exists for: a captured key must not open a second session.

Now a process honours a grant id at most once. `record_grant` checks the id
after its prune and before the table changes
([`ssh.rs:3741-3751`](../agents/roomlerd/src/ssh.rs#L3741)), and a copy is
never recorded, so the first copy keeps its entry, its window and its
acknowledgement:

| What became of the first copy | A copy is refused | Where the id is remembered |
|---|---|---|
| pending: in the table, waiting for its connection | while it stays pending, then as below | the table itself refuses it |
| redeemed by a connection | for ten minutes after the redemption | `take_grant_for` ([`ssh.rs:3803`](../agents/roomlerd/src/ssh.rs#L3803)) |
| expired unredeemed: its 60 s ran out | for ten minutes after the prune that found it expired: a grant that timed out is burned too | `prune` ([`ssh.rs:3782`](../agents/roomlerd/src/ssh.rs#L3782)) |
| dropped from a full table (16 pending) | for ten minutes after the drop | `record_grant` ([`ssh.rs:3762`](../agents/roomlerd/src/ssh.rs#L3762)) |

`record_grant`, in order:

```mermaid
flowchart TD
    A["rc:ssh.grant arrives"] --> B{"the key parses?"}
    B -- no --> X1["refused: invalid"]
    B -- yes --> C["the window: 60 s from arrival"]
    C --> D["prune: an expired grant leaves the table,<br/>and its id is remembered"]
    D --> E{"the id is pending,<br/>or remembered?"}
    E -- yes --> X2["refused: invalid<br/>nothing recorded, the first copy untouched"]
    E -- no --> F{"16 pending?"}
    F -- yes --> G["drop the oldest,<br/>and remember its id"]
    F -- no --> H["recorded: the key is in the table auth reads"]
    G --> H
```

- **The horizon**, `GRANT_ID_HORIZON`
  ([`ssh.rs:3830`](../agents/roomlerd/src/ssh.rs#L3830)): ten minutes, ten
  windows of `GRANT_TTL_SECS`, counted from the moment the id left the table.
  While the grant is pending the table itself refuses a copy, so an id is
  refused for its whole window and ten minutes after: at least the window, by
  construction.
- **The bound**, `MAX_REMEMBERED_GRANTS`
  ([`ssh.rs:3839`](../agents/roomlerd/src/ssh.rs#L3839)): 256 ids, the oldest
  forgotten first, a few KiB. The server mints one grant per session asked for,
  so 256 inside ten minutes is a scripted loop, not a person. The pending table
  keeps its own bound of 16.
- **The memory**, `SPENT` ([`ssh.rs:3944`](../agents/roomlerd/src/ssh.rs#L3944)):
  one lock order, the pending table (`GRANTS`) before `SPENT` before the
  registry of live granted sessions (`LIVE`), and `register_live` takes `SPENT`
  then `LIVE` alone. A grant leaves the pending table only while `SPENT` is
  held too, so there is no moment at which a grant has left the table and its
  id is not yet remembered.
- **Forgotten:** an id past the horizon or pushed out by the bound, and every id
  at a restart. The memory belongs to the process, as the table does.

**The refusal** is `invalid` (`SshGrantRefusal::Invalid`,
[`ssh.rs:3653`](../agents/roomlerd/src/ssh.rs#L3653)), which the caller hears
as `grant_refused`. The wire gets no new value, so every server release reads
it. It is not `other`, a reason this build would not know, and not `expired`,
which #3511 retired. The worker logs it as it logs any refusal of
`record_grant`, `rc:ssh.grant rejected` with the grant id
([`signaling.rs:7504`](../agents/roomlerd/src/signaling.rs#L7504)), and the
error names the case: "a grant id is honoured at most once, and its first copy
was redeemed" (or is still pending, expired unredeemed, or was dropped from a
full table).

**The first copy's acknowledgement stands**, and the two paths answer a copy
differently so that it does:

| Path | A copy is | Why the first copy's answer stands |
|---|---|---|
| the worker's own table | refused, `invalid` | One loop records and acknowledges each grant in order (`handle_server_msg`, [`signaling.rs:4167`](../agents/roomlerd/src/signaling.rs#L4167)), and its answers leave on one queue ([`signaling.rs:3593`](../agents/roomlerd/src/signaling.rs#L3593)). The server reads one socket's frames in order ([`socket.rs:751-774`](../crates/modules/fleet/src/socket.rs#L751)), and the first answer removes the caller's wait ([`ssh_grant_acks.rs:108-120`](../crates/modules/network/src/ssh_grant_acks.rs#L108)). The copy's refusal finds no wait, and the server logs `ssh: grant ack with no waiter` at debug ([`agent_socket.rs:224-238`](../crates/modules/network/src/agent_socket.rs#L224)) |
| the SYSTEM service (FR-105) | dropped by the worker: no second ring and no acknowledgement, only a warning, `rc:ssh.grant already handed to the SYSTEM service (or refused); this copy is dropped, no ack` ([`signaling.rs:7404-7413`](../agents/roomlerd/src/signaling.rs#L7404)) | Here a refusal could undo the first copy. The service's claim is single use ([`ssh_pending.rs:44-68`](../crates/services/src/dao/ssh_pending.rs#L44)), so a copy's ring ends in a 404 ([`agent_ssh.rs:1275-1302`](../crates/modules/network/src/routes/agent_ssh.rs#L1275)), which the worker would answer as a refusal. The first copy's claim can land on a server instance other than the one holding the caller's wait. That wait reads the claim from the shared row every 400 ms, and until then it still takes a worker's refusal ([`ssh_grant_acks.rs:115`](../crates/modules/network/src/ssh_grant_acks.rs#L115)): its refusal arm would deny the caller ([`agent_ssh.rs:545-566`](../crates/modules/network/src/routes/agent_ssh.rs#L545)) while the service holds the grant. So the worker remembers each via-service id at first sight, before any outcome (`first_sight_via_service`, [`ssh.rs:3972`](../agents/roomlerd/src/ssh.rs#L3972)), in a memory of its own with the same horizon and bound, never the table's. A grant the worker refused is as dead as one the service took, and its first refusal already answered |

Left as they are:

- A copy delivered to both the worker and the SYSTEM service of one Windows
  device: two processes, two memories. The server sends each grant down one
  path.
- A grant the worker refused at gate 4 (`ssh_enabled` off) never enters the
  table, so its id is not remembered, and a copy that arrived after SSH was
  turned on would be recorded. The first copy was never honoured, so the id is
  still honoured once at most.
- `record_grant`'s warning that the server's expiry is already past by this
  device's clock still prints for a copy before the copy is refused. The order
  of the checks is unchanged, and the warning is a log line only.

Tested in `ssh::tests`: `the_same_grant_twice_is_held_once_and_admits_one_session`,
`a_copy_of_a_redeemed_grant_is_refused`,
`a_second_copy_does_not_extend_the_first_ones_window` and
`a_copy_of_a_grant_that_expired_unredeemed_is_refused` connect with the key,
and find the second session refused and the copy answered `invalid`. Before the
fix each second session got in. `both_tables_stay_within_their_bounds` records
320 ids, each followed by a copy, and holds the table to 16 and the memory to
256 throughout. `a_via_service_grant_is_handed_on_at_first_sight_only`,
`the_via_service_memory_stays_within_its_bound` and
`a_via_service_id_is_forgotten_after_the_horizon` hold the worker's via-service
memory to the same rule. On the server,
`a_refusal_after_a_recorded_ack_lands_nowhere`
([`ssh_grant_acks.rs:350`](../crates/modules/network/src/ssh_grant_acks.rs#L350))
pins the worker path's argument.

### A granted session ends with its person's access (FR-163)

A grant is decided again while a session it admitted lives, for the person it
was granted to, by gate 2 and gate 3's allow-lists, as a new request is: the
session ends when that person is not a member of the device's org, does not
hold `SSH_DEVICE` there, or is not on the device's SSH allow-list, by its users
or by its roles, as the device's row holds it now (`ssh_right`,
[`access.rs:130`](../crates/modules/network/src/access.rs#L130);
`ssh_allow_list`, [`access.rs:152`](../crates/modules/network/src/access.rs#L152)).
Gate 1 (`remote_ssh_enabled`), the device's mode and account, the device a
request came from (`can_originate`) and the rate limit are not decided again.
A session that a key in `ssh_authorized_keys` admitted holds no grant, so
nothing here ends it.

| What changes | Where and when the grants are decided | Which grants |
|---|---|---|
| a removal from the org | on the pod that took the removal, 750 ms after it, one pass per person and org at a time (`ssh_member_removed`, [`access.rs:388`](../crates/modules/network/src/access.rs#L388)); then every other pod that holds a socket of one of the org's devices is asked over `PodBus` (`net.access_recheck`), answers at once and runs its pass 750 ms later (`wire_recheck`, [`access.rs:451`](../crates/modules/network/src/access.rs#L451)) | the person's, on the org's devices |
| a role given or taken, a role's permissions edited, a device's allow-list or owner edited, or a device's SSH allow-list edited in its users or roles ([`agent_ssh.rs:1033`](../crates/modules/network/src/routes/agent_ssh.rs#L1033), which queues this pass alone and fires no hook of another module) | one pass per org at a time on each pod, 750 ms after the change, through one queue for all of these changes (`ssh_roles_changed`, [`access.rs:422`](../crates/modules/network/src/access.rs#L422)) | every grant on the org's devices |
| every `rc.access_recheck_secs` (60 s) | each pod's own pass, from the database (`spawn_recheck`, [`access.rs:491`](../crates/modules/network/src/access.rs#L491)) | every grant on the devices whose sockets it holds |

**Which grants a pass reads.** The granted `ssh_audit` rows of the devices
connected to this pod that advertise `ssh-revoke`
([`hub/access.rs:190`](../crates/modules/fleet/src/hub/access.rs#L190)), as
long as a session they admitted can still be live: written in the last 12 h
6 min (`MAX_SESSION_SECS`, `GRANT_TTL_SECS` and 300 s of slack, `window_floor`,
[`access.rs:99`](../crates/modules/network/src/access.rs#L99)), and with the
row's own `session_secs`, 60 s and 300 s not yet past (`in_window`,
[`access.rs:108`](../crates/modules/network/src/access.rs#L108)). A row is
written once the device holds its grant, a session authenticates at most 60 s
after its grant arrived, and the device ends it `session_secs` after it
authenticated. A pass takes its time once, before it reads a grant or a
decision ([`access.rs:272`](../crates/modules/network/src/access.rs#L272)),
and reads only the rows written before it: from the window's floor up to, and
not including, that time (`granted_on`,
[`ssh_audit.rs:199`](../crates/services/src/dao/ssh_audit.rs#L199)). A grant
written at or after it is the next pass's. The bound compares the clock of the
pod that wrote the row with the clock of the pod that runs the pass. A pass
decides each person once on each device and reads each membership, roles and
device row once (`ssh_decision_for`,
[`access.rs:184`](../crates/modules/network/src/access.rs#L184)). Every read of
a pass goes to the primary, whatever the connection string prefers: the grants
(`granted_pairs`, [`ssh_audit.rs:100`](../crates/services/src/dao/ssh_audit.rs#L100);
`granted_rows`, [`:153`](../crates/services/src/dao/ssh_audit.rs#L153)), the
person's permissions and roles (`get_member_permissions_on_the_primary`,
[`tenant.rs:808`](../crates/services/src/dao/tenant.rs#L808);
`member_live_role_ids_on_the_primary`,
[`:879`](../crates/services/src/dao/tenant.rs#L879)) and the device's row
(`find_live_in_tenant_on_the_primary`,
[`agent.rs:550`](../crates/services/src/dao/agent.rs#L550)). It decides at
most 10 000 people and devices (`MAX_PAIRS_PER_PASS`,
[`access.rs:82`](../crates/modules/network/src/access.rs#L82); reaching it is a
WARN, and the rest are decided at a later pass) and reads at most 20 000 grants
of one person on one device (`MAX_GRANTS_PER_PAIR`,
[`access.rs:88`](../crates/modules/network/src/access.rs#L88)), above the
14 520 the rate limit lets one caller ask for on one device in that window. A
read that fails decides nothing: the grants stand until the next pass, and a
WARN names it.

**The end** (`pass_here`, [`access.rs:255`](../crates/modules/network/src/access.rs#L255)):

1. Every refused grant of a device goes into one `rc:ssh.revoke {grant_ids}`,
   sent to the device's connection on this pod (`tell_ssh_revoke`,
   [`hub/access.rs:220`](../crates/modules/fleet/src/hub/access.rs#L220)). A
   grant the device's worker holds is sent once per connection: the send and
   the connection's memory of it are one step under the hub entry's lock, a
   grant whose send failed is sent at the next pass, and the device's next
   connection is told again. The memory holds 4096 grants a connection, the
   oldest forgotten first (`TOLD_PER_CONNECTION`,
   [`hub/access.rs:331`](../crates/modules/fleet/src/hub/access.rs#L331)); a
   grant sent again is taken as the first was. A grant the device's SYSTEM
   service claimed (FR-105, `ran_as` `system` or `console_user`) is sent at
   every pass that refuses it and never remembered, so it is ended within one
   re-check period (`rc.access_recheck_secs`) of the pass that refuses it,
   while the device stays connected and its SYSTEM service answers it. A
   device that does not advertise `ssh-revoke` is sent nothing, and nothing
   here ends its sessions.
2. A grant of the device's SYSTEM service (FR-105, `ran_as` `system` or
   `console_user`) that the service has not claimed has no granted row, and no
   pass names it. The first pass after its claim tells it, and so does every
   pass after that while it is refused. The device ends it through its worker
   (below).

```mermaid
sequenceDiagram
    participant P as Pod that holds the device
    participant W as Device (worker)
    participant S as The device's SYSTEM service (Windows)
    Note over P: a change of membership or rights, or the re-check
    P->>P: decide the person: member, SSH_DEVICE, the SSH allow-list
    P->>P: the refused grants: the worker's once a connection, the service's claimed ones at every pass
    P->>W: rc:ssh.revoke {grant_ids}
    W->>W: drop the named grants still pending, end the sessions they admitted
    W->>S: doorbell SshRevoke {the ids the worker holds nothing of}
    S->>S: the same, over the service's own tables
```

**On the device** (the arm, [`signaling.rs:7544`](../agents/roomlerd/src/signaling.rs#L7544);
`revoke_grants`, [`ssh.rs:4141`](../agents/roomlerd/src/ssh.rs#L4141)):

| A named grant | What the device does |
|---|---|
| pending: no session redeemed it yet | drops it from the table, writes one INFO line, `ssh: access to this device ended — dropped the grant, no session redeemed it`, and remembers its id as revoked, so a copy that arrives later is refused `invalid` ([above](#a-grant-id-is-honoured-at-most-once-3558)) |
| redeemed: a live session authenticated with it | disconnects that session with `roomler-ssh: access to this device ended`, as at its deadline, writes one INFO line, `ssh: access to this device ended — ending the session its grant admitted`, with the grant and the caller, and remembers the id as revoked |
| redeemed a moment before, its session not yet registered | the session is ended as it authenticates ([`ssh.rs:1971`](../agents/roomlerd/src/ssh.rs#L1971)) |
| one this process holds nothing of | on Windows, handed to the device's SYSTEM service through its doorbell (`DoorbellRequest::SshRevoke`, [`exec_service.rs:213`](../agents/roomlerd/src/exec_service.rs#L213); at most 64 ids a request, `MAX_REVOKE_IDS`, [`:599`](../agents/roomlerd/src/exec_service.rs#L599)), whose answer runs `revoke_grants` over the service's own tables ([`exec_service.rs:1933`](../agents/roomlerd/src/exec_service.rs#L1933)); elsewhere, nothing more |

- **The registry.** A granted session takes its place in a registry of live
  granted sessions as it authenticates (`register_live`,
  [`ssh.rs:4079`](../agents/roomlerd/src/ssh.rs#L4079)) and gives it back when
  it ends (`Drop for Handler`, [`ssh.rs:1882`](../agents/roomlerd/src/ssh.rs#L1882)).
  It holds 1024 sessions (`MAX_LIVE_GRANT_SESSIONS`,
  [`ssh.rs:4000`](../agents/roomlerd/src/ssh.rs#L4000)); a granted session past
  it is ended as it authenticates, with `roomler-ssh: this device serves no
  more granted sessions now`.
- **The remembered ids** keep #3558's horizon and bound (ten minutes, 256 ids).
  An id the process never held is not remembered, so a long list cannot push
  out the ids the memory keeps, and naming a grant again ends nothing more.
- **A grant named again.** The server names a grant the SYSTEM service holds
  at every pass that refuses it. The worker writes its `rc:ssh.revoke` line at
  INFO when it dropped a grant or ended a session, and at debug otherwise
  ([`signaling.rs:7552`](../agents/roomlerd/src/signaling.rs#L7552)). It
  writes the doorbell's answer at INFO when the service ended something, at
  debug when it ended nothing, and at WARN when a service that serves SSH for
  the device did not take the request
  ([`:7575`](../agents/roomlerd/src/signaling.rs#L7575)). The service writes
  its own line as the worker does, and answers whether it ended something
  (`answer_ssh_revoke`,
  [`exec_service.rs:653`](../agents/roomlerd/src/exec_service.rs#L653)).
- **The deadline.** A granted session's deadline runs from the moment it
  authenticates ([`ssh.rs:1971`](../agents/roomlerd/src/ssh.rs#L1971)).
- **The verb.** A build with the `ssh-server` feature advertises `ssh-revoke`
  ([`caps.rs:4999`](../agents/roomlerd/src/encode/caps.rs#L4999)), and
  `ROOMLERD_ACCESS_ENDS=0` withdraws it (`access_ends`,
  [`signaling.rs:8888`](../agents/roomlerd/src/signaling.rs#L8888);
  `apply_revoke_word`, [`:8935`](../agents/roomlerd/src/signaling.rs#L8935)).
  The device reads its switch at each announcement, and the switch changes
  only with the daemon's environment or config, so at a restart. On a Windows
  service install it is set in the service's `Environment` value, where the
  daemon's other settings go: a worker the service host starts as the person
  runs from the person's own environment, so it reads that value as well, and
  off in either is off (`service_allows_access_ends`,
  [`signaling.rs:8899`](../agents/roomlerd/src/signaling.rs#L8899); the reader,
  `switch_on_in`, [`companion.rs:633`](../agents/roomlerd/src/companion.rs#L633)).
  While the switch is off, a frame that still arrives ends nothing. The server
  reads the verb from the live connection, at registration and at each caps
  announcement ([`socket.rs:446`](../crates/modules/fleet/src/socket.rs#L446),
  [`:1056`](../crates/modules/fleet/src/socket.rs#L1056)), and matches it by
  equality: `ssh` is its prefix, as it is of `ssh-consent` and `ssh-grant-ack`.

**Within what time.** The pod that took a change runs its pass 750 ms after it
and then asks the other pods, each of which runs its own 750 ms after the ask.
A device is sent `rc:ssh.revoke` about a second after the change when its
socket is on the pod that took it, and a little later when it is on another. A
pod that missed the message sends it at its own re-check, within
`rc.access_recheck_secs` (60 s). The device ends the session when the frame
arrives. A grant the SYSTEM service claimed is named again at every pass that
refuses it, so it is ended within one re-check period of the first of them,
while the device stays connected and its SYSTEM service answers it.

Each pod writes one INFO line per grant, the first time it sends it, `rc access
ended`, with `user`, `agent`, `ssh_grant`, `cause` and `why` (`ended`,
[`access.rs:116`](../crates/modules/fleet/src/access.rs#L116)); it remembers
16 384 grants, the oldest forgotten first (`MAX_LOGGED`,
[`access.rs:92`](../crates/modules/network/src/access.rs#L92)). The grant's
`ssh_audit` row stays as it was written. `rc.device_access_ends` (default
`true`) is the kill switch: off, nothing in this section ends a session, an SSH
allow-list edit queues no pass, and no pod re-checks the grants. Who a new
request admits does not depend on it.

Tested in `crates/tests/src/access_ends_ssh_tests.rs`, on a device socket that
advertises `ssh-revoke`: a removal, a role taken, a role's mask edited, an SSH
allow-list edit, a removal through the pod that does not hold the device, and a
pod that drops the change message each bring one `rc:ssh.revoke` naming the
person's grant and no one else's within 10 s; a grant whose row is stamped
after the removal's pass began is not named by that pass
(`a_pass_ends_only_the_grants_written_before_it_began`; the filter itself is
`dao::ssh_audit::tests::a_pass_reads_only_the_grants_written_before_it_began`);
a refused grant the SYSTEM service claimed is named by the change's own pass
(`a_refused_grant_of_the_system_service_is_named_at_the_change`) and told
again at the next re-check on the same connection, while the member's grant on
a device whose worker holds it is told once
(`a_refused_grant_of_the_system_service_is_told_again_at_the_next_recheck`);
a device without the verb is sent nothing over a pass and two re-checks, and
its next grant is still confirmed; with the switch off, an SSH allow-list edit
starts no pass. On the server,
`hub::access::tests::on_one_connection_a_service_grant_is_told_at_every_call_and_a_worker_grant_once`
holds the two rules of `tell_ssh_revoke`, and the pass's reads go to the
primary under a connection string that prefers otherwise, each by its own
cell: `dao::ssh_audit::tests::an_access_pass_reads_its_people_and_devices_on_the_primary`
and `an_access_pass_reads_a_persons_grants_on_the_primary`,
`dao::tenant::tests::an_access_pass_reads_a_members_permissions_on_the_primary`,
`an_access_pass_reads_a_members_roles_on_the_primary` and
`an_access_pass_reads_the_orgs_role_rows_on_the_primary`, and
`dao::agent::tests::an_access_pass_reads_the_devices_row_on_the_primary`.
The device's end is in
`ssh::tests::access_ends_tests` (the `ssh-server` lane): a revoke ends the
session its grant admitted and no other, a revoked grant no session redeemed
is dropped and its copy refused, the doorbell carries a revoke to the service,
which answers that a grant named again ended nothing more, a session whose
grant is revoked between its redemption and its registration ends as it
authenticates
(`a_grant_revoked_between_redemption_and_registration_ends_as_it_authenticates`),
and so does a session past the registry's bound
(`past_the_registry_bound_a_session_ends_as_it_authenticates`), and a granted
session's deadline runs from the moment it authenticates.
`signaling::announce_tests::the_revoke_word_follows_the_build_and_the_switch`
locks the verb and its switch, and
`signaling::announce_tests::the_services_environment_says_whether_access_ends`
the switch as a service's `Environment` value names it.

### Operator consent (P5d — shipped)

A device's `SshPolicy.consent_mode` decides whether a human **at the device**
has to approve before anything runs. `auto` is the only value that skips the
prompt; `prompt`, `email`, `push`, and a server that said nothing at all all put
a person in the loop. Absent means ask — the fail-safe direction for a gate
whose entire purpose is human review, and the same rule Fleet RPC applies to
`rc:rpc.exec`.

**The prompt happens at redemption, not when the grant arrives.** By grant time
the server has already answered the caller with where to dial; refusing there
would surface as a connection that rejects them for no stated reason. At exec
time the session is live, so the refusal has somewhere to explain itself — and
the caller is told *before* the wait begins:

```
roomler-ssh: waiting up to 30s for approval at the device…
```

Without that line a policy of `prompt` is indistinguishable from a 30-second
hang. Denial and timeout both refuse with their own reason and exit 1. Since
#4620 the line leaves with the request's answer, and the wait runs in the
channel's own task (§ [A consent wait runs in the channel's task](#a-consent-wait-runs-in-the-channels-task-4620)).

A channel that joins a question already standing for its grant (below) waits
only for what is left of that question's window, and is told so:

```
roomler-ssh: this is being asked at the device already; waiting up to the rest of its 30s for that answer…
```

**The prompt names the caller as the grant words it** (#2815): `«name» (via
«device»)`, the way the screen-control and exec prompts word theirs. Until
#2815 it showed the session's technical identity,
`ssh:«name» (via «device»)@«overlay ip»:«port»`, which means nothing to the
person deciding. That identity still attributes every log line and activity
report (`ResolvedSessionPolicy::caller`). The prompt reads `prompt_name`, and
so does the SYSTEM service's relay to the worker. A log line holds either one
quoted and escaped, as it holds what a client sends: a line break in a name
stays inside its line (#3815,
[What an SSH client sends, and what a grant names, are escaped too](security-baseline.md#what-an-ssh-client-sends-and-what-a-grant-names-are-escaped-too-3815)).

⚠️ **The broker is threaded, not discovered.** The consent broker rides
`ssh::SessionServices` from the daemon through `overlay::maybe_start` into the
server's `Ctx`, and the field is non-optional — a server that can be
constructed at all provably has someone to ask. (It used to be a process
global, `consent::set_shared`, whose absence the server had to treat as a
denial; "no broker ⇒ deny" is now unrepresentable rather than documented.)

⚠️ **Armed before it is shown (#3442).** The device registers the question with
the broker first (`ask_here`, [`ssh.rs:2985`](../agents/roomlerd/src/ssh.rs#L2985)), then puts it up: the native panel, the
`.pending` marker the companion and `roomlerd consent --list` read, a companion
it may have to start (up to 3 s), a notification. An answer counts from the
moment anything shows the question. Until #3442 the question was armed last,
so an answer given while the surfaces went up was refused ("no active prompt"),
and the native panel went down with it, leaving the question asking with
nothing on the screen. The window still runs from the show: the prompt starts
its clock at its first look. A screen-control request and `rc:rpc.exec` arm
first the same way ([`signaling.rs:5584`](../agents/roomlerd/src/signaling.rs#L5584), [`:7178`](../agents/roomlerd/src/signaling.rs#L7178)), as the recording question does
(`docs/recording.md` §10).

**One question per grant and activity, each under an id of its own (#3442,
[`ssh.rs:2846`](../agents/roomlerd/src/ssh.rs#L2846)).** Channels of one session can ask at once: each request waits in a
task of its own (#4620), so a second channel can ask while the first waits. A channel
that asks what a question already standing for its grant asks (the same
activity: "run a command", "open an interactive shell", "transfer files over
SFTP") waits on that question, and one answer settles every channel waiting on
it. A different activity is a different question: the question names the
activity (FR-27), so an Allow given for a command never opens a shell. Each
question is filed under a fresh object id, never the grant's, and the daemon
logs the two side by side. A channel that joins a standing question logs that
question's id ([`ssh.rs:2864`](../agents/roomlerd/src/ssh.rs#L2864)), and the answer's line carries the grant ([`:3082`](../agents/roomlerd/src/ssh.rs#L3082)), so a
joiner is matched to the answer it took by id, not by timing.

**One Allow settles every channel of the grant that asks about the same
activity while the question stands,** including one that joins in the 250 ms
before the broker next looks for the answer ([`consent.rs:73`](../agents/roomlerd/src/consent.rs#L73)). That is accepted
on purpose: the prompt never shows the command text, so the person approves an
activity, not a command, and one approved command can already run anything as
the grant's identity.

| Two channels of one grant ask about… | now | before #3442 |
|---|---|---|
| the same activity | one question, and one answer runs both | two questions under the grant's id: the second withdrew the first, whose channel was refused although nobody had said no |
| different activities | two questions, two ids, each answered on its own | the same withdrawal; and on a desktop notification, which is dismissed by id, the older question's end took down the newer one's |

A grant is single-use, so every question under it belongs to one connection.
The question runs its window whoever waits on it (#4620): a task of its own
drives the shared future to the answer or the window's end, so one channel
closing does not withdraw it from the others, and the last one going does not
either. Its teardown (the panel and the marker taken down) stays in its one
place. It comes off the table when it is answered. A channel that asks in the
instant between the person's answer and the question coming off the table gets
that answer. It is the same caller asking about the same activity, so the
person could not have told the two channels apart.

**A channel's wait ends with its channel (#4620).** Until #4620 a wait outlived
its connection, and an Allow given after the client had gone still started
`sftp-server` or the shell (#3465); a command waited on, and then did not start.
Now the channel's close or the connection's end stops the
channel's wait, and nothing starts; the question still runs its window. See
[A consent wait runs in the channel's task](#a-consent-wait-runs-in-the-channels-task-4620).

The SYSTEM service (FR-105) coalesces before it relays, and the relayed
question carries its own id, which the worker checks is an object id
([`ssh_service.rs:961`](../agents/roomlerd/src/ssh_service.rs#L961)). ⚠️ **The fix needs the service, not only the worker.** A
service from before #3442 relays the grant's id for every question and does not
coalesce, so a worker behind it still has the second question withdraw the
first, until the service is updated too.

Locked by five tests in `ssh::tests`. The first four were each RED on the code
before #3442, and the fifth came with its review:

| test | what it holds |
|---|---|
| `an_answer_given_as_the_ssh_question_goes_up_counts` | an answer given the moment the marker appears, with the companion still starting (2 s), runs the command. Before: refused, "no active prompt" |
| `two_commands_asking_at_once_share_one_question` | two commands of one grant ask at once: one question, one Allow, both run. Before: the first was withdrawn |
| `a_command_and_a_shell_asking_at_once_are_two_questions` | a command and a shell ask at once: two questions, neither the grant's id, both answered and both run. Before: one id, and the command was withdrawn |
| `a_service_session_runs_once_the_worker_says_the_person_approved` | the SYSTEM service relays an object id of the question's own. Before: the grant's id |
| `one_no_refuses_every_command_waiting_on_the_question` | two commands of one grant wait on one question, and one No refuses both, each told why. A timeout reaches every waiter through the same shared answer, but no test waits out the 30 s window |

⚠️ **A denied session burns its grant.** Authentication consumes the grant
*before* the prompt runs, so a deny — or a timeout — means requesting a new
grant, not re-dialling with the same key. Correct by construction (single-use
is single-use, and a refused session must not leave a redeemable credential
behind), but surprising if you expect a simple retry.

⚠️ **Key-list sessions are deliberately exempt.** They carry no server policy,
and they exist as the break-glass route for when the control plane is the broken
thing. Gating them on a prompt would remove the emergency path exactly when it
is needed. The device owner already consented by listing the key and setting
`ssh_account_mode`.

### A consent wait runs in the channel's task (#4620)

russh 0.62.7 awaits a server handler inline in the connection's read loop, and
drains the session handle's queue (10 messages) only between handlers. Until
#4620 `sftp` and a shell on a terminal waited on the person inside their
handler, and each wait cost the whole connection:

| | before #4620 | now |
|---|---|---|
| the note (`waiting up to 30s…`) | queued on the handle behind the wait: the client read it, and the request's answer, only after the person answered | written on the `Session` behind the answer: both leave as the handler returns |
| the connection's other channels | not read for up to the 30 s window: no channel opened, no data moved | keep moving |
| the client leaving during the wait | not read either: an Allow given afterwards still started `sftp-server` or the shell (#3465) | the channel's close or the connection's end stops the wait, and nothing starts |
| a command (`exec`) | waited in a task of its own, through the question's window after its client had left | asked and waited on the way `sftp` and a shell are |

```mermaid
sequenceDiagram
    participant C as client
    participant L as russh read loop
    participant H as request handler
    participant T as channel task
    participant P as person at the device
    C->>L: subsystem sftp / shell / exec
    L->>H: the request
    H->>P: the question (ask_now)
    H-->>C: success, then the note (Session)
    H->>T: spawn (input queue, abort)
    Note over L: reads on: other channels, data, the close
    P-->>T: Allow, No, or the window ends
    T->>T: the abort fired? then nothing starts
    T-->>C: the process's output, or the refusal (handle)
```

**The split.** Each request that may ask the person returns from its handler
at once, whether the session asks or not:

| request | the handler | the channel's task |
|---|---|---|
| `subsystem sftp` (`start_sftp_session`, [`ssh.rs:1317`](../agents/roomlerd/src/ssh.rs#L1317)) | the gates and every refusal before the answer, as before; the success; the question and its note (`ask_now`, [`:2701`](../agents/roomlerd/src/ssh.rs#L2701)); the channel's input queue, abort and `taken` mark (`accept_request`, [`:1284`](../agents/roomlerd/src/ssh.rs#L1284)) | `serve_sftp` ([`:1487`](../agents/roomlerd/src/ssh.rs#L1487)): the verdict, raced with the abort; the refusal ending; `apply_run_as_at_home` and the spawn, or the Windows console-user spawn; the pumps |
| `shell` on a terminal (`start_pty_session`, [`:1409`](../agents/roomlerd/src/ssh.rs#L1409)) | the same, plus the terminal slot | `serve_pty` ([`:1732`](../agents/roomlerd/src/ssh.rs#L1732)): the verdict, raced with the abort; the refusal ending; the terminal's spawn at the slot's size; the pumps |
| `exec` (`exec_request`, [`:2142`](../agents/roomlerd/src/ssh.rs#L2142)) | the same | `run_exec` ([`:3169`](../agents/roomlerd/src/ssh.rs#L3169)): the verdict, raced with the abort, then the run as before |

**Nothing runs or reads before the grant**, and a reader sees it in the code
and in the log:

- the process is spawned only in the task, after `Ok` from the question and a
  second look at the abort (`the_persons_verdict`,
  [`ssh.rs:2771`](../agents/roomlerd/src/ssh.rs#L2771));
- the channel's input queue (64 chunks) is registered before the wait, and its
  receiving half reaches a process only after an Allow; a refusal, a timeout or
  a client gone drops it unread;
- the channel is `taken`, so no other shell, command or subsystem starts on it
  meanwhile;
- `ssh: sftp session started`, `ssh: interactive session started` and
  `exec: streaming command` never follow a refusal, a timeout or a client gone.

**A client that leaves during the wait.** The channel's close
(`channel_close`) or the connection's end (the handler's `Drop`) fires the
channel's abort. The task logs `ssh: the channel closed while it waited on the
person at the device — nothing starts`, and sends and starts nothing. The
question runs its window anyway: a task of its own drives it, so its answer is
logged and its panel and marker come down as before. An Allow given then starts
nothing and writes no start line. The records are the ones a refused request
leaves: for `sftp` and a shell the request's activity row, written at the request
as before (a command's row is written after its run, so a command that never ran
has none, as before), the consent answer's log line, and the session's open and
close rows. A command already did not start then (FR-89's look at the abort after
the answer); what changed for it is that its wait now ends at the close, not at
the question's end.

**What a handler still awaits.** No handler awaits a send on the session's
handle:

| await in a handler | why it never waits on the handle |
|---|---|
| `ChannelOpenHandle::accept` / `reject` | an unbounded priority sender: it never waits |
| `data`'s send to the channel's own input queue ([`ssh.rs:2352`](../agents/roomlerd/src/ssh.rs#L2352)) | not the handle; it waits only while the channel's 64 chunks are full (below) |
| `channel_open_direct_tcpip`'s `TcpStream::connect` | not the handle; a forward to an unreachable host holds the connection for the connect's timeout (#4641) |

The tasks' own sends (a refusal ending, the pumps) wait on the handle's
bounded queue in the task, never in the read loop, and end when the session
ends: its receiver drops, and every pending send returns at once.

⚠️ **The residual: more than 64 chunks before the grant.** russh 0.62.7 refills
every window itself, so there is no per-channel flow control to hold the client
with. The 65th chunk sent before the grant makes `data` wait, and the
connection then waits for the grant, as every connection did for every wait
before #4620. It holds only the connection of the client that sent the flood,
and never longer than before. A shell or `sftp` sends a few chunks at most
before its answer; `ssh node 'cat > f' < big` can reach it.

**One request per channel.** RFC 4254 §6.5 gives a channel one shell, command
or subsystem. The handler that accepts one marks the channel `taken`
(`ChannelState::taken`, [`ssh.rs:1063`](../agents/roomlerd/src/ssh.rs#L1063)),
for the channel's life, and `exec_request`, `shell_request`,
`subsystem_request` and `pty_request` answer a further one with a failure.
Nothing else reads the mark: data, EOF, window changes and the close keep
reaching what runs on the channel. It is the one change a client can see, and
only when it asks twice on one channel. Before it, a second `exec` was answered
with a success and started a second command whose abort replaced the first's,
so the channel's close no longer ended the first, which then outlived its
channel and its connection.

**A window change during the wait** is recorded in the channel's terminal slot
(`TerminalSlot`, [`ssh.rs:1077`](../agents/roomlerd/src/ssh.rs#L1077)), and the
shell starts at that size. ⚠️ The slot's lock is never held across the
terminal's spawn, a blocking call or an `.await`: `window_change_request` takes
it inside the read loop, so a spawn under it would hold the connection behind
the spawn, the stall this removes.

Tested in `ssh::tests::consent_wait_tests`, loopback only, with the person
played through the broker. Each RED test failed on master and passes with the
fix, and each guard passed on master and must keep passing:

| test | on master | holds |
|---|---|---|
| `sftp_reads_the_waits_note_while_the_question_stands`, `a_shell_reads_the_waits_note_while_the_question_stands` | RED: nothing within 5 s (a shell: the terminal's answer only) | the answers, then the note, while the question stands |
| `a_command_reads_the_waits_note_while_the_question_stands` | guard | the same for a command |
| `another_channel_moves_while_sftp_waits`, `another_channel_moves_while_a_shell_waits` | RED: the second channel's open stalls | another channel opens and is answered during the wait |
| `another_channel_moves_while_a_command_waits` | guard | the same beside a command |
| `an_allow_after_sftps_client_left_starts_nothing`, `an_allow_after_a_shells_client_left_starts_nothing` | RED: the late Allow starts `sftp-server` or the shell | the client drops during the wait, the server logs the stop, and a late Allow starts nothing |
| `an_allow_after_a_commands_client_left_starts_nothing` | RED: no stop before the question's end | the same for a command |
| `a_second_command_on_a_running_channel_is_refused` | RED: answered with a success, and run | a second `exec` on a channel is refused and runs nothing |
| `the_first_command_ends_at_the_channels_close` | RED: the first command left its mark after the close | the close ends the channel's command |
| `what_sftp_sends_during_the_wait_reaches_sftp_server`, `what_is_typed_during_the_wait_reaches_the_shell`, `what_a_command_is_sent_during_the_wait_reaches_it` | guard | what is sent during the wait reaches the process after the Allow |
| `a_resize_during_the_wait_is_the_shells_size` | guard | a window change during the wait is the shell's size |
| `nothing_more_starts_on_a_channel_whose_sftp_waits`, `nothing_more_starts_on_a_channel_whose_shell_waits` | not run (the requests were not read during the wait) | a command, `sftp`, a terminal and a shell asked on a waiting channel are refused, and the command does not run |

### Host-key verification, not TOFU (P6a — shipped)

A client dialling a node needs to know it reached that node. Until rc.444 the
host key existed only on the device, so the only available answer was
trust-on-first-use — which for a mesh where addresses are reassigned and
devices are re-enrolled is not much of an answer.

The agent now reports the **public** half of `ssh_host_key` on every hello;
the server keeps it on the agent row and hands it back with the grant. That
placement is deliberate: the grant response is already the one thing that says
*where to dial*, so whoever has the address has the key, with no second lookup
and no window holding one without the other. It is **not** in `AgentCaps` —
caps say what a device can do, and two devices that can do the same things
must still not be interchangeable to a client checking who it reached.

⚠️ **An absent key means "this device cannot prove itself", never "any key is
fine."** The API emits `None` rather than `""` precisely so a client cannot
compare against nothing and always match, and an empty value is omitted from
the wire so *absent* and *empty* cannot come to mean two things. A client that
gets no key should say so rather than quietly falling back to TOFU.

⚠️ **The field tracks whether a host KEY is stored — not whether SSH is on**,
and the converse does not hold. A device that ever had SSH enabled keeps
`ssh_host_key` in its config afterwards, so it keeps publishing. Field-checked
2026-08-21: fleet-host-1 reads `ssh_enabled = false` and still publishes the key
minted for the P4a test. That is harmless — a caller who dials a device that
is not serving gets a connection refusal, not a verification failure — but do
not read a non-empty value as "SSH is accepting sessions here". Whether a
session can be opened is the four-gate chain's answer, never this field's.

It is re-derived on every hello, so rotating the key on the device and
restarting moves the fleet view with it; and it is rewritten even when empty,
so a device that switches SSH off stops advertising a key it no longer holds.

### `roomler ssh <device>` (P6b — shipped)

```
roomler ssh winhost-a
roomler ssh winhost-a -- uptime
roomler ssh "Office PC"            # a dashboard display name works too
```

`<device>` is a device name or a hex agent id — the server resolves it, as for
`exec` — or a dashboard display name, which the CLI translates to the hex id
before the grant request by the rule in `docs/device-naming.md` (never over a
device name, and refused when two devices share it).

**It execs the system `ssh` rather than embedding a client.** What roomler adds
is discovery, authorization and host-key distribution — which device, may you,
where does it live, what key will answer. Once those are known, the rest (raw
mode, resize, escape sequences, agent forwarding, `scp`) is a problem OpenSSH
already solves better than a second implementation would, and embedding a
client would have meant owning a terminal stack forever. Roomler is not in the
data path, which is the same property the server has by design — and it makes
P6c a small step rather than a rewrite.

The flow: `sshcmd::run` mints an ed25519 key **in the CLI process** (so the
private half never crosses the LocalAPI socket) → LocalAPI `SshSession` → the
daemon relays `ClientMsg::SshRequest` over its authenticated WS → `dispatch`,
the same gate path the HTTP route uses → `ServerMsg::SshResponse` →
`ssh_origin::deliver` wakes the parked caller → the CLI writes the key and a
`known_hosts` into a `0700` temp directory and execs `ssh` with
`StrictHostKeyChecking=yes`.

⚠️ **`IdentitiesOnly=yes` + `IdentityAgent=none` are load-bearing, not
hygiene.** Without them `ssh` also offers every key in the agent and
`~/.ssh` — so a device with a matching `authorized_keys` entry could
authenticate a session *the grant never covered*, silently turning the
break-glass path into the normal one.

⚠️ **No host key ⇒ refuse.** If the server has no key for the device, the
command errors out instead of connecting. Falling back to trust-on-first-use
would defeat the whole point of P6a.

⚠️ `ssh-key` is pinned with `=` to the version russh resolves. Two generations
in one tree means two incompatible `PublicKey` types across the server and
client halves of the same feature.

### File transfer — `sftp` and `scp` (P7a — shipped)

The `sftp` subsystem spawns OpenSSH's **`sftp-server` as the session's
account** and splices the channel to its stdio. Modern `scp` speaks SFTP, so
one path serves both.

⚠️ **This is a privilege decision, not convenience.** Serving SFTP in-process
(e.g. with `russh-sftp`, which resolves cleanly and adds no crypto) would run
every read and write as the DAEMON — root under systemd, and on Windows the
console-session worker (SYSTEM in SystemContext mode). A session resolved to
`console_user` would silently touch files as the daemon's identity, and
file transfer is the worst subsystem to get that wrong in. `exec` and the pty
both drop privilege by handing work to a child; anything else here would be a
second, weaker privilege story for the one subsystem that exists to touch
files. Same `apply_run_as`, same consent gate, same identity — and roomler
never parses an SFTP packet.

Which spawn serves the subsystem follows from the session's resolved identity:

```mermaid
flowchart TD
  S["subsystem sftp<br/>gates passed, consent settled"] --> R{"run_as"}
  R -->|"daemon · Unix named"| T["tokio::process + apply_run_as<br/>Unix: setgroups → setgid → setuid"]
  R -->|"Windows named"| X["refused: becoming an arbitrary<br/>Windows account needs its credentials"]
  R -->|"Windows console_user"| C["exec's console-user spawn<br/>WTSQueryUserToken → CreateProcessAsUserW"]
  T --> Q["sftp-server as the session's account"]
  C --> P["sftp-server as the signed-in person<br/>path only · raw bytes · their profile"]
```

⚠️ **Windows `console_user` takes `exec`'s console-user spawn** (FR-97 P4b,
`exec::run_console_user_program`, `agents/roomlerd/src/exec.rs:1187`).
`tokio::process` cannot take a token, so the subsystem goes through
`supervisor::spawn_in_session_captured`, the piped `CreateProcessAsUserW` spawn
P5b built and FR-89 made streaming. Three details differ from a shell command
on that spawn, and each one matters:

| What | Why |
|---|---|
| The command line is the **quoted path alone**: no shell, no argument | nothing a client sends can become an argument |
| The output is **raw, never redacted** | redaction rewrites text that looks like a secret, and inside a binary SFTP stream that is corruption |
| It starts in the person's **profile** (`GetUserProfileDirectoryW`, on the token the child runs under) | OpenSSH starts it there, and a client resolves every relative path against where it started. A service starts in System32, so `scp f <node>:` would aim at a folder the person cannot write |

The client gets the exit status, then EOF, then close, in that order (`scp`
reads the status as its verdict on the whole transfer; see below). Like every
console-user spawn it needs a caller that may read the console user's token
(SYSTEM: the SystemContext worker or the service), and elsewhere it refuses
with the reason, as `exec` does. A `named` account still refuses on Windows,
because becoming an arbitrary user there needs that user's credentials.
Running the transfer as SYSTEM is never the fallback. The device still needs
OpenSSH's `sftp-server.exe`, which Windows installs with the optional OpenSSH
Server feature: two of the three corporate laptops measured on 2026-10-18 have
it, and the third has only the client. Without it the subsystem refuses as
below.

Kill switch: `ROOMLERD_SFTP_AS_USER=0` puts the pre-P4b refusal back. On a
Windows service install, set it with
`roomlerd set-service-env-var --name ROOMLERD_SFTP_AS_USER --value 0`, then
restart the service. The SystemContext worker inherits the service's
environment, so a machine-wide variable reaches it only after a reboot.
From 0.4.200 the switch stays through every update, the update into 0.4.200
included, and through a repair. An uninstall removes it with the service. Up to
0.4.199 an update dropped it with every other entry but the SystemContext switch,
silently (#3375, `docs/installation.md`,
[What the service's `Environment` keeps](installation.md#what-the-services-environment-keeps-3375)).
To check that the switch holds, try a transfer. OpenSSH's `sftp` prints the
device's reason, `roomler-ssh: SFTP as the signed-in user is switched off on
this device (ROOMLERD_SFTP_AS_USER=0).`, then `Connection closed`, and the
`ssh` under it exits 1 (#4168). An agent before #4168 shows the refusal only as
`subsystem request failed on channel 0`, without the reason it sends on stderr,
and `ssh` exits 255. The device's log has
`ssh: refused an unsupported request … request="sftp"`. An agent before #3815
writes it unquoted, `request=sftp`, as measured on a Win11 SystemContext guest
after an update (#3375).
⚠️ Never replace the service's registry `Environment` value by hand. On a
SystemContext install it already holds `ROOMLERD_ENABLE_SYSTEM_SWAP=1`.
Overwriting it turned a test device into a user-context one, whose worker,
enrolled machine-wide, exited at once with `no config found`.
`set-service-env-var` edits one entry and keeps the rest.

Until P4b this subsystem refused every Windows non-daemon account (FR-89, open
decision 3), so the `console_user` corporate laptops had no `scp`. There,
`ssh <node> 'cat f' > f` and `ssh <node> 'cat > f' < f` stream a file whole as
the signed-in user, and still work.

⚠️ **No `sftp-server` binary ⇒ refuse**, naming what to install. The probe
covers Debian/RHEL/Arch/macOS/Windows layouts; `ROOMLER_SFTP_SERVER` overrides
for an unusual host. `sftp-server`'s stderr goes to the daemon log, never the
channel — SFTP is binary and injected text corrupts a transfer. It is one
`ssh: sftp-server stderr` line a session, written when the child closes its
stderr, with the text as ONE escaped field, `msg="…"`: its first 4 KiB, and
`cut_bytes` counting the rest (#3890, `SftpStderr`,
`agents/roomlerd/src/ssh.rs:2587`). A line break or a control character in
it, or in a path it quotes from the client, stays inside that line. Up to 0.4.222
the text was logged as it came, and on Windows one line per chunk.

Field-proven 2026-08-22, buildhost → fleet-host-1: an `sftp put` landed
`-rw-r--r-- root root` (matching `ssh_account_mode = daemon`), and `scp`
round-tripped a file byte-identical in both directions.

Field-proven for Windows `console_user` 2026-10-18 (FR-97 P4b) on a throwaway
Win11 SystemContext guest, from stock OpenSSH 10 over the mesh with a key in
the device's `ssh_authorized_keys`. On 0.4.142 the key authenticated, a command
ran as the person, and `sftp` and `scp` were refused (exit 255). On P4b:

- `pwd` said `/C:/Users/vmtest`, and a relative `put` landed there;
- an 8 MiB file came back byte-identical over `sftp` and over `scp` (both exit 0);
- both files on the device were owned by the signed-in account, not SYSTEM;
- a client killed mid-upload left no `sftp-server` running (`cancelled by the caller`);
- the kill switch brought the refusal back.

⚠️ Dial roomler's port, `ssh_port` (2222 by default; 2223 is the SYSTEM
service's, FR-105). On a device that runs its own `sshd`, port 22 over the mesh
reaches that server, which offers passwords too. A "Permission denied
(publickey,password,keyboard-interactive)" is that `sshd` answering, not
roomler. The first P4b run dialled 22 and met exactly that.

### Port forwarding — `-L`, `-J`, `-W` (P7b — shipped)

`ssh -L 5432:db.intranet:5432 <node>`, `ssh -J <node> <target>` and
`ssh -W host:port <node>` all arrive as one channel type, `direct-tcpip`: the
client asks the device to connect somewhere and splice the socket to the
channel. One handler serves all three.

**The gate is the device's `forward_acl`, and it is DEFAULT-DENY here** — the
same struct the tunnel subsystem reads, deliberately read with the opposite
sense for an empty allowlist:

| | tunnel forward | SSH `direct-tcpip` |
|---|---|---|
| who authorized the destination | the **server**, before the agent ever sees it | **nobody** — roomler hands over a socket and never sees the bytes |
| `forward_acl.allowlist = []` means | "no extra local restriction" | **"nowhere"** |

That asymmetry is the whole point. A tunnel flow has already passed the
server-side ACL, so an empty local list sensibly means "trust that decision".
An SSH forward has no prior decision to trust; if empty meant "anywhere", every
SSH session would silently be an open pivot into whatever the device can reach —
which on a corp laptop is the corporate network. So the operator opts in per
destination:

```bash
roomler config set forward_acl '{"enabled":true,"allowlist":[
  {"host_pattern":{"kind":"exact","value":"db.intranet"},"port_range":{"low":5432,"high":5432},"proto":"tcp"}]}'
```

⚠️ `HostPattern` is **adjacently tagged** — `{"kind":"exact","value":…}`, not
`{"Exact":…}` — and `proto` is lower-case. Getting this wrong is a parse
error at `config set`, not a silent no-op, but the message won't tell you the
shape.

Field-proven 2026-08-22, devbox → fleet-host-2 (both rc.451), all four paths:

| attempt | result |
|---|---|
| `-L …:127.0.0.1:22`, allowlist EMPTY | refused — `administratively prohibited` |
| same, after allowlisting `127.0.0.1:22` | **`SSH-2.0-OpenSSH_9.6p1`** through the tunnel |
| `-L …:127.0.0.1:80` (not listed) | refused — `administratively prohibited` |
| `-L …:127.0.0.1:23` (listed, nothing listening) | refused — **`connect failed`** |

The last two are the pair that matters: same host, and the caller can tell a
policy decision from a dead destination. Device-side each logged its reason
with the caller attributed, e.g. `ssh: forward refused … why=127.0.0.1:80 is
not in this device's forward_acl.allowlist`. All gates reverted afterwards.

⚠️ **`-J` needs the *jump host* to allowlist the final target**, not the other
way round — the jump host is the one making the connection. Expect a confused
first attempt otherwise.

`ssh -D` (dynamic SOCKS) works too — it is `direct-tcpip` with a destination
the client picks per connection, so every one of them is checked against the
allowlist individually. It is also the reason forwards are **capped at 64
concurrent, process-wide**: a browser opens one channel per connection, and
hundreds of live sockets is a resource story the operator never agreed to when
they allowlisted one destination. The cap **refuses rather than queues**
(`ResourceShortage`), matching the exec engine — a forward that opens two
minutes late is worse than one that fails now and says so.

Refusals name a cause the client can act on: a policy denial rejects with
`AdministrativelyProhibited` ("administratively prohibited"), an unreachable
destination with `ConnectFailed` ("connect failed"). Which one it was matters —
"your operator hasn't allowed this" and "the database is down" are different
problems. The *reason string* stays in the daemon log rather than going on the
wire, because it names internal topology; the operator who can act on it is the
one reading that log.

⚠️ **No consent prompt on a forward, deliberately.** The channel is not open
yet — we are deciding whether to open it — so there is no stderr to announce a
wait on, and a silent 30 s block ending in an unexplained failure is exactly
what P5d rejected for grants. The operator's consent for a forward *is* the
allowlist entry: given in advance, naming the destination, default-deny until
they write it. That is a more considered act than a prompt, not a weaker one.

**`-R` is not implemented, and that is a decision.** Reverse forwarding asks
the *device* to bind a listening socket — the one thing this whole design
exists to avoid (§1), and the thing a corp firewall or EDR agent objects to
most. It is also largely redundant: the client is itself a mesh node, so
reaching a service on it from the device is what the tunnel subsystem already
does, server-authorized. russh's default refuses it cleanly, so `ssh -R` fails
immediately with "remote port forwarding failed" rather than hanging.

### Session activity (P8a — shipped)

`ssh_audit` records the server's **decision**. P8 adds what the device says it
**did**: `ssh_activity`, fed by `rc:ssh.activity` over the agent's existing
control WS, read at `GET …/ssh-activity` behind the same `VIEW_SSH_AUDIT` bit.

Six kinds: `session_open`, `session_close`, `exec` (with the command and its
exit code), `shell`, `sftp`, `forward` (with `host:port` and whether the
device's `forward_acl` allowed it).

**What it deliberately does NOT record is session content** — no pty byte
stream, no command output. That is not a scoping shortcut. Recording a
terminal means shipping whatever the operator typed off the host, passwords
into `sudo` and `mysql -p` included, and §1's whole claim is that the session
rides a path nobody else observes. "What was run" is answerable without
breaking that; "what was on the screen" is not.

Two properties worth understanding before relying on this log:

|  | `ssh_audit` | `ssh_activity` |
|---|---|---|
| written by | the **server**, from its own decision | the **device**, reporting on itself |
| authority | authoritative | a claim by a host that may be compromised |
| answers | who was allowed in | what they did once inside |

⚠️ **They are separate collections on purpose.** Folded together, a reader
could not tell which rows the server stands behind. Join them on `grant_id`
(`?grant_id=` on the activity route returns one session's actions in order).

⚠️ **An empty result is not evidence of inactivity.** `ssh_activity_log` is a
device config key and defaults to **off**, so a device that never opted in
reports nothing and looks exactly like an idle one. That the device gets the
last word is the same rule as `ssh_enabled` and `exec_enabled` — a server can
never force a host to describe itself honestly, so the switch says out loud
what was already true. The grant record in `ssh_audit` is what survives a
device that lies or goes quiet.

Commands are redacted with the same registered-secret redactor `exec` uses
(agent token, `Bearer …`, JWT-shaped strings) and capped at 512 chars with a
visible `…`, **on the device, before the report leaves the host**. The server
re-clamps the length, because a bound that only exists on the reporting side
is not a bound.

Reports are fire-and-forget: a full outbound queue drops the line rather than
stalling the session that produced it, and `session_close` is emitted from the
handler's `Drop` so it fires however the session ended — clean exit, dropped
client, `session_secs` deadline, consent refusal.

**The UI (P8b)** is `SshActivitySection`, directly under `SshAuditSection` in
org Settings so the two are read together. It leads with the two things a
reader would otherwise get wrong — that an empty list is not evidence of
inactivity, and that these are the device's own account of itself — because
both are properties of the design rather than caveats that go away later. A
refused row is rendered in error red, since a forward the device turned down
is the row an operator is usually hunting for.

### `roomler proxy` for stock tools (P6c — shipped)

```
# ~/.ssh/config
Host *.roomler
  ProxyCommand roomler proxy %h %p
  Port 2222

scp report.pdf corplap-3.roomler:/tmp/
```

Resolves a device **name** to its overlay address and pipes stdio. A literal
IP short-circuits the lookup, so `%h` works either way. `Port 2222` is roomler
SSH's default intercept port; without it `%p` is 22, which reaches only a
device's own `sshd`.

| `%h` as it arrives | looked up as | why it is accepted |
|---|---|---|
| `corplap-3` | `corplap-3` | the bare label — tried first, exactly as before |
| `corplap-3.roomler` | `corplap-3` | what the `Host *.roomler` pattern above always produces |
| `corplap-3.<magic domain>` | `corplap-3` | the MagicDNS name, when the daemon reports a magic domain |
| anything else | verbatim — and fails | see below |

⚠️ Until #1573 the lookup was verbatim, so the recipe this section had always
shown failed for **every** host (`no device named "zeus.roomler"`). The fix
strips only suffixes the mesh owns: stripping "everything after the first dot"
would let a `ProxyCommand` scoped wider than `*.roomler` turn `github.com`
into a lookup for a device named `github` (`localclient::mesh_label`).

⚠️ **OpenSSH applies `HostName` before it substitutes `%h`.** A host that
also has a `Host zeus / HostName <public ip>` block hands the ProxyCommand its
*public* address, and the failure is a bare `actively refused` / `timed out`
that names no device and reads exactly like a broken overlay. `scp -v` shows
it (`Executing proxy command: exec roomler proxy <public ip> 2222`), and the
proxy now says so itself when a connect to a non-overlay literal fails.

⚠️ **Transport and resolution only, and the two commands are not
interchangeable.** `ProxyCommand` hands the client a byte pipe; it cannot
supply an identity or a host key, because by the time it runs `ssh` has
already chosen which key to offer and which `known_hosts` to check. A grant is
a single-use key with a ~60 s life, so it could not live in a static
`~/.ssh/config` either.

| | what it gives you |
|---|---|
| `roomler ssh` | the grant, the policy-resolved account, host key verified **for** you |
| `roomler proxy` | reach it **by name** with keys **you** manage — its own `sshd`, or your key in `ssh_authorized_keys` |

Don't "unify" them: doing so would quietly drop verification from one path.

⚠️ An unresolvable name is an **error, never a fallthrough**. Letting the OS
resolver see a mesh name invites it to find something else — a LAN host, a
search-domain match, a wildcard DNS answer.

For rsync with the grant path, `rsync -e 'roomler ssh' src box:/dst` already
works: the trailing args reach `ssh` verbatim.

### The audit trail (P3c-1 — shipped)

Every request through `dispatch` — granted **or refused** — lands in
`ssh_audit` (90-day TTL, indexed by tenant, by device, and by user).
`GET /api/tenant/{tid}/ssh-audit` reads it, gated on `VIEW_SSH_AUDIT`
(`1 << 30`), which is in `DEFAULT_ADMIN` while `SSH_DEVICE` deliberately is
not: reviewing who held a session is a different job from being able to open
one, and an org should be able to staff them separately.

The refused rows are the load-bearing ones — without them, someone probing
which devices will let them in leaves no trace at all. So the auditing is not
bolted onto each refusal site: `decide` returns
`Result<Granted, SshDenyReason>` and `dispatch` records **both arms** in one
place, which makes "a new refusal that forgets to audit itself" unrepresentable
rather than merely discouraged.

⚠️ **A row records the DECISION, not the session.** The server hands back an
address and a grant and then steps out of the way; the session rides the
overlay directly and the server never sees it. So there is deliberately no
duration, exit status or output here, and a row means "a grant was issued",
never "a session happened" — the design that keeps the server out of the data
path is the same design that stops it from auditing the data path. What
happened *on* the device is the device's own log. `account_mode` is the field
worth reading: it is the difference between a shell as the console user and a
shell as the daemon's own identity (root; on Windows SYSTEM where the worker is
SYSTEM, the signed-in user on an attended install).

⚠️ `VIEW_SSH_AUDIT` is a new bit, so **existing** admin roles do not carry it
until their mask is rewritten — the same friction `SSH_DEVICE` has. Owner is
unaffected (it passes via the `ADMINISTRATOR` bypass).

### What parked agent sessions left behind (FR-137)

Parked FR-90 let an agent session run one command on another device: it asked
with a ticket its vault signed (`ssh_ticket` on `rc:ssh.request`), toward a
target that advertised `ssh-one-command`. That code is off master. Three things
stay, each for a reason that outlives it:

| What stays | Why | Where | It may go when |
|---|---|---|---|
| `ssh_ticket` on `ClientMsg::SshRequest`, parse-only, sent by no build | a 0.4.199 agent still sends it, and `ClientMsg` ignores a field it does not know: dropped from the wire, a ticketed request would parse as the device owner's own | `crates/remote_control/src/signaling.rs:899` | no agent at 0.4.199 or older is left (FR-137 D8) |
| a request that carries one is refused `TicketRefused` and audited, never served as the owner's | the same | bound to a refused caller at `crates/modules/network/src/agent_arms.rs:193`, refused at `crates/modules/network/src/routes/agent_ssh.rs:348`, and recorded by `dispatch` like any refusal | with the field |
| `SshDenyReason::{TicketRefused, SessionNotAllowed, TargetTooOld}` (`ticket_refused`, `session_not_allowed`, `target_too_old`) | `ssh_audit` keeps its rows for 90 days and the enum is strict, with no `#[serde(other)]`: one unknown word fails a whole listing. No build writes the last two now | `crates/remote_control/src/models.rs:5804-5814` | 90 days after P1's roll of 2026-11-04, so 2027-02-02 at the earliest (FR-137 D7); `ticket_refused` goes with the field |

A 0.4.199 SYSTEM service also still claims its grants with `one_command=true`.
`claim_service_grant` reads no query, so the word is ignored
(`crates/modules/network/src/routes/agent_ssh.rs:1245`). The verb
`ssh-one-command` is reserved with the rest of FR-90's verbs.

`a_ticketed_ssh_request_is_refused_and_audited`
(`crates/tests/src/parked_wire_tests.rs:43`), `ssh_audit_rows_written_before_p2_list`
(`:118`) and `ssh_audit_rows_written_before_p2_still_load`
(`crates/remote_control/src/models.rs:9984`) lock it. The other surfaces FR-90
left reserved are listed in
[retired-names.md](retired-names.md#reserved-after-fr-90-was-parked-fr-137).

## 5. Roadmap

| Slice | Scope | State |
|---|---|---|
| P1 | Transport seam (`SplitTun`, netstack termination) | **shipped** |
| P2 | russh server, publickey auth, `exec` via the exec engine | **shipped** |
| P3a | Wire protocol (`rc:ssh.request` / `.grant` / `.response`), `SshPolicy` + `SshMode` + `SshAccountMode` models, `SSH_DEVICE` bit, agent-side grant table + redemption, `ssh` capability | **shipped** |
| P3b | The server half: `agent_ssh.rs` (gates 1-3 + grant minting), hub push, the `ssh_policy` + org-settings API, and the `rc:ssh.request` device leg | **shipped** |
| P3c-1 | `ssh_audit` — every request persisted, granted or refused; `GET …/ssh-audit` behind the new `VIEW_SSH_AUDIT` bit | **shipped** |
| P3c-2 | Admin UI: the org switch, a per-device `SshPolicy` dialog, and the grant log | **shipped** |
| P5a | `RunAs` + the never-silently-escalate rule; Unix named-account privilege drop (setgroups→setgid→setuid, verified); every unsupported mode refused | **shipped** |
| P5b | Windows console-user sessions (`WTSQueryUserToken` + `CreateProcessAsUserW` with captured output) | **shipped** rc.418, field-proven |
| P5c | `ssh_account_mode` — key-list sessions obey an explicit identity instead of silently taking the daemon's | **shipped** rc.419, field-proven |
| P5d | `SshPolicy.consent_mode` honoured — a policy of `prompt` now prompts, and refuses when nobody can be asked | **shipped** |
| P4a | PTY / interactive shell on **Unix** (`openpty`, login shell, resize, group teardown) | **shipped** |
| P4b | The same on **Windows** — ConPTY + `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` on `CreateProcessAsUserW`. The platform that needs this most | **shipped** rc.429, field-proven on corplap |
| P6a | Devices publish their SSH host key; the server stores it and returns it with the grant, so a caller has something to verify against | **shipped** rc.444 |
| P6b | `roomler ssh <name>` — ephemeral keypair → grant → verify against the published key → hand off to the system `ssh` | **shipped** rc.446, field-proven buildhost→corplap |
| P6c | `roomler proxy` — stdio `ProxyCommand`, so stock `ssh`/`scp`/`rsync`/`git` reach devices BY NAME | **shipped** |
| P7a | SFTP subsystem — `sftp` and `scp` | **shipped** rc.450, field-proven buildhost→fleet-host-1 |
| FR-97 P4b | SFTP and `scp` as the Windows `console_user`, through `exec`'s console-user spawn: raw bytes, the person's profile | **merged** [#2438](https://github.com/gjovanov/roomler-ai/pull/2438), field-verified on a candidate |
| FR-97 P5a | `console_user` on Linux and macOS: the person at the screen (logind's seat0, `/dev/console`'s owner), by the `named` drop; refused while nobody is there | **in review** [#2082](https://github.com/gjovanov/roomler-ai/issues/2082) |
| P7b | `-L` / `-J` / `-W` via `direct-tcpip`, default-deny on `forward_acl`. **`-R` deliberately not implemented** — it would make the device bind a listening socket | **shipped** |
| P8a | Session **activity** log — commands + exit codes, shell/SFTP/forward events, device-reported into `ssh_activity`. Deliberately NOT session content | **shipped** |
| P8b | Admin UI for the activity feed — `SshActivitySection`, under the audit log in org Settings | **shipped** |
| FR-83 | `rc:ssh.grant_ack` + `ssh-grant-ack`: the caller is answered only once the target confirms the grant (≤ 10 s), and the device's refusals — gate 4, expired on arrival — reach the caller by name | **shipped** 0.4.101, field-verified — 40/40 grant-issued sessions recorded before they opened across the FR-81 matrix |
| M5 | `ssh_max_privilege` — the device refuses a server grant that asks for the daemon identity. The one gate that survives a compromised control plane | **shipped**, default unset (permissive) |
| FR-89 | One-shot commands **stream** — no 1 MiB ceiling, no 300 s wall clock, the channel owns the command's life (close/disconnect ⇒ tree kill), redaction across chunk boundaries, Windows `console_user` included; `ssh_exec_streaming` kill switch. Fleet RPC untouched | **in review** [#1826](https://github.com/gjovanov/roomler-ai/issues/1826); field verification owed |

## 6. Build

`ssh-server` is a cargo feature (it implies `overlay-netstack`). It is not a
`default` feature, but all four release lanes build it — the Windows
`full-hw` set and the three `full` sets (Linux x86_64 and arm64, macOS) in
`.github/workflows/release-agent.yml` — so every released daemon carries the
server, off until the configuration below turns it on.

Measured by building `roomlerd` both ways on x86_64-pc-windows-msvc with
`codegen-units=1`: **29.939 MiB → 31.795 MiB, +1.856 MiB (+6.2%)**. At the
MSI's measured 2.67× compression that is roughly **+0.7 MiB** on the installer.
(An isolated harness had predicted +2.57 MiB; the real binary absorbs more,
because it already links a much larger std/tokio/webrtc surface for the linker
to share against.)

Little of that sharing is crypto, though: russh 0.62 sits on the next
RustCrypto generation (`aes-gcm` 0.11 vs our 0.10, `curve25519-dalek` 5 vs 4,
`p256` 0.14 vs 0.13, `sha2` 0.11 vs 0.10), so the binary genuinely carries a
second, parallel primitive stack and the dependency graph grows by ~99 crates —
worth weighing against the P3e trend that cut the tray from 470 to 321.

Two build constraints that must not be lost:

1. **`default-features = false, features = ["ring"]`.** russh's defaults are
   `["flate2", "aws-lc-rs", "rsa"]`, and aws-lc-rs is a C/NASM build that would
   break the deliberate ring-only / no-openssl invariant `tunnel-core` maintains
   for QUIC.
2. **`rsa` stays off.** It costs ~0.32 MiB and drags a `0.10.0-rc` pre-release
   into the graph. Roomler SSH authenticates ed25519.

russh has a real CVE history — CVE-2023-28113 (insufficient DH validation) and
RUSTSEC-2026-0154 / CVE-2026-46673 (unbounded allocation, CVSS 7.5, fixed in
0.60.3) — and releases fast. Pin it, watch it, and get `cargo audit` into CI
before this ships enabled.
