// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-94 — Fleet RPC as SYSTEM on Windows, the device's half
//! (`docs/fr/FR-94-fleet-rpc-system-on-windows.md`).
//!
//! On an attended install the worker, the process that holds the agent
//! socket, runs as the signed-in user, and everything it reads (the agent
//! token, the server origin, `exec_enabled`) sits in that user's writable
//! `%APPDATA%`. So the SYSTEM service in session 0 trusts none of it:
//!
//! - **The anchor** (`HKLM\SOFTWARE\Roomler\ExecService`, #3737) is the
//!   service's ONLY source of the server origin, the device, and its own
//!   credential. An elevated administrator writes it (`roomlerd anchor
//!   create`), and the service reads it only from that key, when SYSTEM or
//!   Administrators own it, its DACL lets no other account change it or read
//!   its values, and its parent lets no other account change it
//!   ([`load_anchor`], `roomler_node_core::machine_key`). Builds before #3737
//!   kept it in `%ProgramData%\roomler\roomler\exec-service\anchor.json`: the
//!   service's first start on this build copies one from there once, in the
//!   exact shape `roomlerd anchor create` wrote, and nothing reads that file
//!   after ([`store`]).
//! - **The doorbell** (`\\.\pipe\roomler-exec-service`) carries a request id
//!   and nothing else. The service claims the command from the server with
//!   its own credential, runs it, and posts the result to the server itself,
//!   so SYSTEM's output never passes through a process the user owns.
//! - **The worker** asks the person (consent), rings, and advertises
//!   `exec-system` only on the connection of the device the service is
//!   anchored for ([`advertised_for`]).
//!
//! ⚠️ Nothing the signed-in user can write may decide what SYSTEM runs
//! (FR-94 §4). A forged ring claims nothing the server did not queue for this
//! device; a squatted pipe is refused by its owner, and an anchor key by its
//! owner, its DACL and its parent's.
//!
//! Gate 4 has two halves on this path, and both must say yes: the person's
//! `exec_enabled`, checked by the worker before it rings, exactly as for a
//! command it runs itself, and the anchor's `exec_enabled`, the machine
//! administrator's, checked by the service before it claims.

use serde::{Deserialize, Serialize};

/// The doorbell's pipe. One per machine, like the daemon.
pub const PIPE_NAME: &str = r"\\.\pipe\roomler-exec-service";

/// `ROOMLERD_EXEC_VIA_SERVICE=0` (or `false`/`off`/`no`) withdraws
/// `exec-system` from every connection, so the server routes nothing to the
/// service. The FR's P3 kill switch.
pub const KILL_SWITCH_ENV: &str = "ROOMLERD_EXEC_VIA_SERVICE";

/// #3737 — `ROOMLERD_EXEC_ANCHOR_COPY=0` (or `false`/`off`/`no`), in the
/// SYSTEM service's own environment, stops the one-time copy of an anchor
/// from where builds before the registry key kept it: the first start
/// records `refused`, "switched off", and copies nothing. An administrator
/// anchors the device again to recover. It never makes a file be read as an
/// anchor.
pub const COPY_SWITCH_ENV: &str = "ROOMLERD_EXEC_ANCHOR_COPY";

/// The anchor file's schema version.
const ANCHOR_VERSION: u32 = 1;

/// A request or a reply on the doorbell is one line; anything longer is
/// refused unread.
const MAX_LINE: usize = 4 * 1024;

/// Renew the service credential once fewer than this many seconds of its
/// one-year life are left.
const RENEW_BEFORE_SECS: i64 = 120 * 24 * 60 * 60;

/// Is the kill switch set? Only an explicit "off" spelling counts: an unset
/// or unparseable value leaves the feature as the anchor says.
pub fn disabled_by(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// A Mongo ObjectId in hex: every id this module puts in a URL path or
/// compares (request, device, org). Strict, so a ring cannot smuggle a path
/// into the claim URL.
pub fn valid_object_id(s: &str) -> bool {
    s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The server origin the service may talk to, normalised (no trailing `/`).
///
/// HTTPS only, except a loopback test server: the claim's answer IS the
/// command SYSTEM runs, so a plain-HTTP origin would let anyone on the path
/// hand SYSTEM a command of their choosing.
pub fn origin_ok(server: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(server.trim()).map_err(|e| format!("{server:?} is not a URL: {e}"))?;
    let host = url.host_str().unwrap_or_default();
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        other => {
            return Err(format!(
                "the SYSTEM service talks to its server over https only, not {other}: the \
                 server's answer is the command SYSTEM runs (plain http is allowed for a \
                 loopback test server only)"
            ));
        }
    }
    if url.query().is_some() || url.fragment().is_some() || host.is_empty() {
        return Err(format!(
            "{server:?} must be a bare origin, like https://roomler.ai"
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// What an elevated administrator wrote, and all the SYSTEM service trusts.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Anchor {
    pub version: u32,
    /// The server's origin: where the service claims commands and posts
    /// results. Only ever from here, never from the user's config.
    pub server: String,
    pub tenant_id: String,
    pub agent_id: String,
    /// The device's name as the server knew it at anchoring, for
    /// `roomlerd anchor status`.
    #[serde(default)]
    pub device_name: String,
    /// The service's credential (`TokenType::AgentService`).
    pub service_token: String,
    /// Gate 4 for the SYSTEM path, the machine administrator's half. The
    /// worker checks the person's `exec_enabled` before it rings.
    pub exec_enabled: bool,
    /// RFC 3339.
    #[serde(default)]
    pub anchored_at: String,
    /// FR-105 — how far roomler SSH through this service may go, the
    /// machine administrator's (`roomlerd anchor ssh <…>`). Default off: an
    /// anchor made for exec never silently serves SYSTEM SSH, and an anchor
    /// file older than FR-105 reads as off.
    #[serde(default)]
    pub ssh: roomler_ai_remote_control::models::SshServiceCeiling,
    /// Keys a newer build wrote, kept so that this build's save (a renewal,
    /// `anchor exec`) never erases them: the #2078 shape, a clean save that
    /// drops what it does not know.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Never prints the credential: an anchor goes into logs and error messages.
impl std::fmt::Debug for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Anchor")
            .field("version", &self.version)
            .field("server", &self.server)
            .field("tenant_id", &self.tenant_id)
            .field("agent_id", &self.agent_id)
            .field("device_name", &self.device_name)
            .field("service_token", &"[redacted]")
            .field("exec_enabled", &self.exec_enabled)
            .field("anchored_at", &self.anchored_at)
            .field("ssh", &self.ssh)
            // Names only: a newer build's value is not this build's to judge
            // safe to print.
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Anchor {
    /// Everything [`load_anchor`] requires of a file's content once its
    /// owner and DACL have passed.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != ANCHOR_VERSION {
            return Err(format!(
                "anchor version {} is not {ANCHOR_VERSION}: anchor the device again with this \
                 build",
                self.version
            ));
        }
        origin_ok(&self.server)?;
        if !valid_object_id(&self.tenant_id) || !valid_object_id(&self.agent_id) {
            return Err("the anchor's org or device id is malformed".into());
        }
        if self.service_token.trim().is_empty() {
            return Err("the anchor holds no credential".into());
        }
        Ok(())
    }
}

/// One request on the doorbell. A request id is the most it ever carries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum DoorbellRequest {
    /// Is the service anchored, and for which device? Answers no secret.
    Health,
    /// Claim this command from the server and run it.
    Ring { request_id: String },
    /// Kill this command, if the service is running it.
    Cancel { request_id: String },
    /// FR-105 — claim this SSH grant from the server and hold it for the
    /// service's own SSH endpoint (`ssh_service`).
    SshGrant { grant_id: String },
    /// FR-163 P2 — the server ended these grants' access to this device: end
    /// the sessions they admitted on the service's own SSH endpoint, and drop
    /// the ones it holds unredeemed (`ssh::revoke_grants`). At most
    /// [`MAX_REVOKE_IDS`], each an object id. Answered `Cancelled`, `found`
    /// saying whether the service held any of them.
    SshRevoke { grant_ids: Vec<String> },
}

/// The service's answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum DoorbellReply {
    Health {
        anchored: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
        #[serde(default)]
        exec_enabled: bool,
        /// Why an anchor that exists is not used (not trusted, malformed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        problem: Option<String>,
        version: String,
        /// FR-105 — the anchor's SSH ceiling, when this service serves SSH
        /// (its pipe is up). Absent from a service that does not, including
        /// every one older than FR-105.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh: Option<roomler_ai_remote_control::models::SshServiceCeiling>,
        /// #4244 — the Fleet RPC runs this service holds ([`HeldRuns`]): a
        /// count, never which. Absent from a service older than #4244.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exec_runs: Option<u32>,
    },
    /// `claimed: true` = the service holds the command now, and the server
    /// hears the result from it. Anything else names why nothing runs.
    Rang {
        claimed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Cancelled {
        found: bool,
    },
    Refused {
        error: String,
    },
}

/// The `exp` of a JWT, read without verifying it: the service only uses it
/// to decide when to renew its own credential, which the server verifies.
pub fn token_expiry(token: &str) -> Option<i64> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_i64()
}

/// Renew when fewer than [`RENEW_BEFORE_SECS`] are left, or when the expiry
/// cannot be read at all.
pub fn renewal_due(exp: Option<i64>, now: i64) -> bool {
    exp.is_none_or(|exp| exp - now < RENEW_BEFORE_SECS)
}

/// Rings are the only request that costs the server a call (and, when
/// refused, an audit row), so they are rate limited: a token bucket of
/// [`RingLimiter::BURST`], refilled at [`RingLimiter::PER_MINUTE`].
#[derive(Debug)]
pub struct RingLimiter {
    tokens: f64,
    last: std::time::Instant,
}

impl Default for RingLimiter {
    fn default() -> Self {
        Self::new(std::time::Instant::now())
    }
}

impl RingLimiter {
    pub const BURST: f64 = 10.0;
    pub const PER_MINUTE: f64 = 30.0;

    pub fn new(now: std::time::Instant) -> Self {
        Self {
            tokens: Self::BURST,
            last: now,
        }
    }

    /// Take one ring's token at `now`, if there is one.
    pub fn allow(&mut self, now: std::time::Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * Self::PER_MINUTE / 60.0).min(Self::BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Read one `\n`-terminated line of at most [`MAX_LINE`] bytes.
async fn read_line<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> Result<String, String> {
    use tokio::io::AsyncReadExt as _;
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = r
            .read(&mut byte)
            .await
            .map_err(|e| format!("reading the doorbell: {e}"))?;
        if n == 0 {
            return Err("the other end closed the doorbell mid-line".into());
        }
        if byte[0] == b'\n' {
            break;
        }
        if buf.len() >= MAX_LINE {
            return Err(format!("a doorbell line longer than {MAX_LINE} bytes"));
        }
        buf.push(byte[0]);
    }
    String::from_utf8(buf).map_err(|_| "a doorbell line that is not UTF-8".to_string())
}

async fn write_line<W: tokio::io::AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    value: &T,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt as _;
    let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    line.push('\n');
    w.write_all(line.as_bytes())
        .await
        .map_err(|e| format!("writing the doorbell: {e}"))?;
    w.flush()
        .await
        .map_err(|e| format!("writing the doorbell: {e}"))
}

/// The service's side of one connection: one request, one reply. Generic
/// over the stream so the tests can drive it without a pipe.
pub async fn serve_connection<S, F, Fut>(mut stream: S, handle: F)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnOnce(DoorbellRequest) -> Fut,
    Fut: std::future::Future<Output = DoorbellReply>,
{
    // A peer that connects and says nothing is dropped, so a handful of
    // idle connections cannot hold every instance.
    let line = match tokio::time::timeout(std::time::Duration::from_secs(5), read_line(&mut stream))
        .await
    {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => {
            tracing::debug!(%e, "exec-service: a doorbell connection sent nothing usable");
            return;
        }
        Err(_) => return,
    };
    let reply = match serde_json::from_str::<DoorbellRequest>(&line) {
        Ok(req) => handle(req).await,
        Err(_) => DoorbellReply::Refused {
            error: "not a doorbell request".into(),
        },
    };
    if let Err(e) = write_line(&mut stream, &reply).await {
        tracing::debug!(%e, "exec-service: could not answer a doorbell connection");
    }
}

/// The worker's side of one connection: send `req`, wait up to `wait` for
/// the reply.
pub async fn exchange<S>(
    mut stream: S,
    req: &DoorbellRequest,
    wait: std::time::Duration,
) -> Result<DoorbellReply, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    write_line(&mut stream, req).await?;
    let line = tokio::time::timeout(wait, read_line(&mut stream))
        .await
        .map_err(|_| {
            format!(
                "the SYSTEM service did not answer within {} s",
                wait.as_secs()
            )
        })??;
    serde_json::from_str(&line).map_err(|e| format!("the SYSTEM service's answer: {e}"))
}

// ────────────────────────────────────────────────────────────────────────────
// The worker's side
// ────────────────────────────────────────────────────────────────────────────

/// The device the service last said it is anchored for, from the health
/// watch. `None` = not anchored, no service, or not asked yet.
static ANCHORED_AGENT: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

fn anchored_agent() -> Option<String> {
    match ANCHORED_AGENT.read() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Only the Windows health watch sets it; elsewhere nothing is ever anchored.
#[cfg_attr(not(windows), allow(dead_code))]
fn set_anchored_agent(agent: Option<String>) {
    let mut g = match ANCHORED_AGENT.write() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if *g != agent {
        tracing::info!(
            anchored_for = ?agent,
            "exec-service: the SYSTEM service's anchor changed"
        );
        *g = agent;
    }
}

/// Should the connection for `agent_id` advertise `exec-system`? Only when
/// this device's SYSTEM service answered that it is anchored for exactly that
/// device, and the kill switch is not set. The anchor names one device, so a
/// secondary org's connection never offers it.
pub fn advertised_for(agent_id: &str) -> bool {
    if disabled_by(std::env::var(KILL_SWITCH_ENV).ok().as_deref()) {
        return false;
    }
    anchored_agent().is_some_and(|a| a == agent_id)
}

/// FR-105 — the SSH ceiling the service last said it serves (its health
/// reply's `ssh`): `None` = no SSH pipe, no anchor, or a service older than
/// FR-105.
static SERVICE_SSH: std::sync::RwLock<
    Option<roomler_ai_remote_control::models::SshServiceCeiling>,
> = std::sync::RwLock::new(None);

/// Only the Windows health watch sets it.
#[cfg_attr(not(windows), allow(dead_code))]
fn set_service_ssh(ssh: Option<roomler_ai_remote_control::models::SshServiceCeiling>) {
    let mut g = match SERVICE_SSH.write() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if *g != ssh {
        tracing::info!(?ssh, "ssh-service: the SYSTEM service's SSH changed");
        *g = ssh;
    }
}

/// FR-105 — does this device's SYSTEM service serve SSH for `agent_id`: anchored
/// for exactly that device, its SSH pipe up, and a ceiling above off? The
/// worker's half of `ssh-system` (`ssh_service::advertised_for`).
pub fn ssh_served_for(agent_id: &str) -> bool {
    let ssh = match SERVICE_SSH.read() {
        Ok(g) => *g,
        Err(poisoned) => *poisoned.into_inner(),
    };
    anchored_agent().is_some_and(|a| a == agent_id)
        && ssh.is_some_and(|c| c != roomler_ai_remote_control::models::SshServiceCeiling::Off)
}

/// Put `exec-system` in `rpc`, or take it out, by equality: `exec` is a
/// prefix of it and stays either way.
pub fn apply_word(rpc: &mut Vec<String>, on: bool) {
    let word = roomler_ai_remote_control::models::RpcCap::ExecSystem.wire();
    rpc.retain(|w| w != word);
    if on {
        rpc.push(word.to_string());
    }
}

/// How often the worker asks the service whether it is anchored. A change
/// reaches the server on the next heartbeat after it.
#[cfg(windows)]
const HEALTH_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Keep [`advertised_for`]'s answer fresh: ask the service now, then every
/// [`HEALTH_EVERY`]. A no-op off Windows.
pub fn spawn_health_watch() {
    #[cfg(windows)]
    tokio::spawn(async {
        loop {
            let (agent, ssh) = match win::ask(
                &DoorbellRequest::Health,
                std::time::Duration::from_secs(3),
            )
            .await
            {
                Ok(DoorbellReply::Health {
                    anchored: true,
                    agent_id,
                    problem: None,
                    ssh,
                    ..
                }) => (agent_id, ssh),
                Ok(DoorbellReply::Health {
                    problem: Some(p), ..
                }) => {
                    tracing::warn!(problem = %p, "exec-service: the SYSTEM service's anchor is not used");
                    (None, None)
                }
                Ok(_) => (None, None),
                Err(e) => {
                    tracing::debug!(%e, "exec-service: no answer from the SYSTEM service");
                    (None, None)
                }
            };
            set_anchored_agent(agent);
            set_service_ssh(ssh);
            tokio::time::sleep(HEALTH_EVERY).await;
        }
    });
}

/// Ring the service for `request_id`. `Ok` = the service claimed the command
/// and will post its result to the server itself. `Err` names why nothing
/// runs, for the worker to report as the command's answer.
pub async fn ring(request_id: &str) -> Result<(), String> {
    if !valid_object_id(request_id) {
        return Err("a malformed request id".into());
    }
    #[cfg(windows)]
    {
        let req = DoorbellRequest::Ring {
            request_id: request_id.to_string(),
        };
        // The service claims over HTTPS before it answers.
        match win::ask(&req, std::time::Duration::from_secs(30)).await? {
            DoorbellReply::Rang { claimed: true, .. } => {
                // #4244 — what the update gate counts when the service
                // cannot say what it holds ([`service_runs`]).
                handed().note(std::time::Instant::now());
                Ok(())
            }
            DoorbellReply::Rang { error, .. } => {
                Err(error
                    .unwrap_or_else(|| "the SYSTEM service did not take the command".to_string()))
            }
            DoorbellReply::Refused { error } => Err(error),
            other => Err(format!("the SYSTEM service answered {other:?}")),
        }
    }
    #[cfg(not(windows))]
    {
        Err("only a Windows device runs commands through a SYSTEM service".into())
    }
}

/// FR-105 — hand an SSH grant to the service: it claims the grant from the
/// server with its own credential, and that claim is the server's
/// acknowledgement. `Err` names why the service did not take it, for the
/// worker to answer the server with a refusal.
pub async fn ring_ssh(grant_id: &str) -> Result<(), String> {
    if !valid_object_id(grant_id) {
        return Err("a malformed grant id".into());
    }
    #[cfg(windows)]
    {
        let req = DoorbellRequest::SshGrant {
            grant_id: grant_id.to_string(),
        };
        // Past the service's own claim timeout, and inside the server's
        // window for the claim (10 s from the push).
        match win::ask(&req, std::time::Duration::from_secs(10)).await? {
            DoorbellReply::Rang { claimed: true, .. } => Ok(()),
            DoorbellReply::Rang { error, .. } => Err(error
                .unwrap_or_else(|| "the SYSTEM service did not take the SSH grant".to_string())),
            DoorbellReply::Refused { error } => Err(error),
            other => Err(format!("the SYSTEM service answered {other:?}")),
        }
    }
    #[cfg(not(windows))]
    {
        Err("only a Windows device serves SSH through a SYSTEM service".into())
    }
}

/// FR-163 P2 — the most grant ids one [`DoorbellRequest::SshRevoke`] carries:
/// 64 object ids fit a doorbell line ([`MAX_LINE`]) with room to spare.
pub const MAX_REVOKE_IDS: usize = 64;

/// FR-163 P2 — the doorbell requests that carry `grant_ids` to the service:
/// a malformed id left out, at most [`MAX_REVOKE_IDS`] a request.
pub fn revoke_requests(grant_ids: &[String]) -> Vec<DoorbellRequest> {
    let ids: Vec<String> = grant_ids
        .iter()
        .filter(|id| valid_object_id(id))
        .cloned()
        .collect();
    ids.chunks(MAX_REVOKE_IDS)
        .map(|chunk| DoorbellRequest::SshRevoke {
            grant_ids: chunk.to_vec(),
        })
        .collect()
}

/// FR-163 P2 — hand the server's revoke to the service, which ends the
/// sessions these grants admitted on its own SSH endpoint and drops the ones
/// it holds unredeemed ([`revoke_requests`]). `Ok(true)` = the service ended
/// a session or dropped a grant; `Ok(false)` = it ended nothing, as when it
/// holds none of them or ended them at an earlier revoke. A service that does
/// not know the request answers `Refused`, an `Err` here.
pub async fn ring_ssh_revoke(grant_ids: &[String]) -> Result<bool, String> {
    let requests = revoke_requests(grant_ids);
    if requests.is_empty() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        let mut found = false;
        for req in &requests {
            match win::ask(req, std::time::Duration::from_secs(5)).await? {
                DoorbellReply::Cancelled { found: held } => found |= held,
                DoorbellReply::Refused { error } => return Err(error),
                other => return Err(format!("the SYSTEM service answered {other:?}")),
            }
        }
        Ok(found)
    }
    #[cfg(not(windows))]
    {
        Err("only a Windows device serves SSH through a SYSTEM service".into())
    }
}

/// FR-163 P2 — the service's answer to [`DoorbellRequest::SshRevoke`]: at most
/// [`MAX_REVOKE_IDS`] ids, each an object id, or nothing is done; then its
/// own grants and sessions are ended (`ssh::revoke_grants`), and the answer's
/// `found` says whether that ended a session or dropped a grant. The server
/// names a grant this service holds at every pass that refuses it, so a
/// revoke that ends nothing logs at debug. Not rate limited, as a cancel is
/// not: it costs the server nothing and admits nobody. Every platform builds
/// it, so its test runs on every lane.
pub fn answer_ssh_revoke(grant_ids: &[String]) -> DoorbellReply {
    if grant_ids.len() > MAX_REVOKE_IDS || !grant_ids.iter().all(|id| valid_object_id(id)) {
        return DoorbellReply::Refused {
            error: format!("at most {MAX_REVOKE_IDS} grant ids, each an object id"),
        };
    }
    #[cfg(feature = "ssh-server")]
    {
        let revoked = crate::ssh::revoke_grants(grant_ids);
        let found = revoked.dropped + revoked.ended > 0;
        if found {
            tracing::info!(
                grants = grant_ids.len(),
                dropped = revoked.dropped,
                ended = revoked.ended,
                "ssh-service: the server ended these grants' access to this device"
            );
        } else {
            tracing::debug!(
                grants = grant_ids.len(),
                "ssh-service: the server named grants this service ended nothing of"
            );
        }
        DoorbellReply::Cancelled { found }
    }
    #[cfg(not(feature = "ssh-server"))]
    {
        DoorbellReply::Cancelled { found: false }
    }
}

/// Ask the service to kill `request_id`. `true` = it was running there.
pub async fn cancel(request_id: &str) -> bool {
    if !valid_object_id(request_id) {
        return false;
    }
    #[cfg(windows)]
    {
        let req = DoorbellRequest::Cancel {
            request_id: request_id.to_string(),
        };
        matches!(
            win::ask(&req, std::time::Duration::from_secs(5)).await,
            Ok(DoorbellReply::Cancelled { found: true })
        )
    }
    #[cfg(not(windows))]
    {
        false
    }
}

// ────────────────────────────────────────────────────────────────────────────
// #4244 — the runs the service holds, for the worker's update gate
// ────────────────────────────────────────────────────────────────────────────

/// #4244 — the longest one Fleet RPC run is counted for the update gate: its
/// claim (20 s), the command at the Fleet RPC ceiling
/// (`exec_limits::MAX_TIMEOUT_MS`, 5 min) and its tree kill, and its result's
/// post with every retry (3 × 30 s, 7 s apart), with a minute to spare.
/// `held_at_most_covers_a_whole_run` locks it to those parts.
///
/// A run is counted until its result is posted. The bound is for a run whose
/// end never comes: the engine waits on a Fleet RPC command's output for as
/// long as anything it started holds the pipes (no job ends them,
/// `exec::session_job::finish`), and a guard alone would count it as long.
pub const HELD_AT_MOST: std::time::Duration = std::time::Duration::from_secs(8 * 60);

/// Fleet RPC runs counted for the worker's update gate, each until its
/// [`HeldRun`] drops or [`HELD_AT_MOST`] after it began, whichever comes
/// first. Two are kept, each in its own process:
///
/// - the SYSTEM service's ([`held`]): each run from its ring's claim until
///   its result is posted, which its health answer reports;
/// - the worker's ([`handed`]): each run the service said it claimed, which
///   the gate counts only when the service does not say ([`ServiceRuns`]).
#[derive(Clone, Default)]
pub struct HeldRuns(std::sync::Arc<std::sync::Mutex<Book>>);

#[derive(Default)]
struct Book {
    next: u64,
    began: std::collections::HashMap<u64, std::time::Instant>,
}

impl Book {
    /// Forget every run [`HELD_AT_MOST`] has ended by `now`.
    fn prune(&mut self, now: std::time::Instant) {
        self.began
            .retain(|_, at| now.saturating_duration_since(*at) < HELD_AT_MOST);
    }
}

impl HeldRuns {
    /// Count a run from `now` until the guard drops.
    pub fn hold(&self, now: std::time::Instant) -> HeldRun {
        HeldRun {
            runs: self.clone(),
            id: self.begin(now),
        }
    }

    /// Count a run from `now` until [`HELD_AT_MOST`]: nothing tells the
    /// worker when the service's run ends.
    pub fn note(&self, now: std::time::Instant) {
        self.begin(now);
    }

    /// The runs counted at `now`.
    pub fn count_at(&self, now: std::time::Instant) -> usize {
        let mut book = self.book();
        book.prune(now);
        book.began.len()
    }

    /// [`count_at`](Self::count_at), as the health answer carries it.
    pub fn reported_at(&self, now: std::time::Instant) -> u32 {
        u32::try_from(self.count_at(now)).unwrap_or(u32::MAX)
    }

    fn begin(&self, now: std::time::Instant) -> u64 {
        let mut book = self.book();
        book.prune(now);
        let id = book.next;
        book.next += 1;
        book.began.insert(id, now);
        id
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        match self.0.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// One run [`HeldRuns::hold`] counts, until it drops.
pub struct HeldRun {
    runs: HeldRuns,
    id: u64,
}

impl Drop for HeldRun {
    fn drop(&mut self) {
        self.runs.book().began.remove(&self.id);
    }
}

/// The SYSTEM service's runs: what its health answer reports.
#[cfg_attr(not(windows), allow(dead_code))]
fn held() -> &'static HeldRuns {
    static HELD: std::sync::OnceLock<HeldRuns> = std::sync::OnceLock::new();
    HELD.get_or_init(HeldRuns::default)
}

/// The runs this worker handed the service: each one it answered
/// `claimed: true` for ([`ring`]).
#[cfg_attr(not(windows), allow(dead_code))]
fn handed() -> &'static HeldRuns {
    static HANDED: std::sync::OnceLock<HeldRuns> = std::sync::OnceLock::new();
    HANDED.get_or_init(HeldRuns::default)
}

/// #4244 — the Fleet RPC runs the update gate counts for the device's SYSTEM
/// service (FR-94), and how it knew them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRuns {
    /// The service said: the runs it holds now.
    Answered(usize),
    /// The service did not say: the runs this worker handed it in the last
    /// [`HELD_AT_MOST`] count instead.
    Unread { why: Unread, handed: usize },
}

/// Why the service did not say what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// A build older than #4244: its health answer has no count.
    Older,
    /// No answer: no pipe SYSTEM serves (no service on this machine, or none
    /// up), a busy or refused doorbell, a timeout, an error, or a reply that
    /// is not a health answer.
    NoAnswer,
}

impl ServiceRuns {
    /// From the health exchange's outcome and the runs this worker handed the
    /// service. The service's word, when it gives one, is the whole truth: a
    /// run it no longer holds (posted, or a service started since) is not
    /// counted again from the worker's record.
    pub fn of(reply: Result<DoorbellReply, String>, handed: usize) -> ServiceRuns {
        match reply {
            Ok(DoorbellReply::Health {
                exec_runs: Some(n), ..
            }) => ServiceRuns::Answered(n as usize),
            Ok(DoorbellReply::Health {
                exec_runs: None, ..
            }) => ServiceRuns::Unread {
                why: Unread::Older,
                handed,
            },
            _ => ServiceRuns::Unread {
                why: Unread::NoAnswer,
                handed,
            },
        }
    }

    /// What the gate counts as exec runs.
    pub fn counted(&self) -> usize {
        match self {
            ServiceRuns::Answered(n) => *n,
            ServiceRuns::Unread { handed, .. } => *handed,
        }
    }

    /// The word a log line uses.
    pub fn word(&self) -> &'static str {
        match self {
            ServiceRuns::Answered(_) => "answered",
            ServiceRuns::Unread {
                why: Unread::Older, ..
            } => "older",
            ServiceRuns::Unread {
                why: Unread::NoAnswer,
                ..
            } => "no_answer",
        }
    }
}

/// The bound on the update gate's health exchange with the service.
pub const RUNS_ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// #4244 — the service's runs, read now for the update gate: its health
/// answer over the doorbell on Windows. Off Windows there is no service to
/// ask, and nothing was handed to one.
pub async fn service_runs() -> ServiceRuns {
    #[cfg(windows)]
    {
        let reply = win::ask(&DoorbellRequest::Health, RUNS_ASK_TIMEOUT).await;
        if let Err(e) = &reply {
            tracing::debug!(%e, "exec-service: no health answer for the update gate");
        }
        let runs = ServiceRuns::of(reply, handed().count_at(std::time::Instant::now()));
        if let ServiceRuns::Unread {
            handed: n @ 1.., ..
        } = runs
        {
            tracing::info!(
                read = %runs.word(),
                handed = n,
                "exec-service: the SYSTEM service did not say what it runs; the update gate \
                 counts the runs this worker handed it"
            );
        }
        runs
    }
    #[cfg(not(windows))]
    {
        ServiceRuns::of(Err("no SYSTEM service off Windows".into()), 0)
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Where the anchor lives
// ────────────────────────────────────────────────────────────────────────────

/// The anchor, if there is one this process may trust. `Ok(None)` = none.
/// `Err` = one is there, but where it is or what it holds says nobody should
/// act on it.
#[cfg(windows)]
pub fn load_anchor() -> Result<Option<Anchor>, String> {
    store::load_anchor()
}

#[cfg(not(windows))]
pub fn load_anchor() -> Result<Option<Anchor>, String> {
    Ok(None)
}

/// FR-105 — the SSH pipe is made with the doorbell's DACL and opened with its
/// owner check.
#[cfg(all(windows, feature = "ssh-server"))]
pub(crate) use win::{open_system_pipe, pipe_instance};

/// FR-105 — the service's host key (OpenSSH PEM), if there is one this process
/// may trust: kept as the anchor is, under the same rules.
#[cfg(windows)]
pub fn load_host_key() -> Result<Option<String>, String> {
    store::load_host_key()
}

/// FR-105 — the host key, made now if there is none. Only an anchored device
/// ever holds one: the caller has the anchor already.
#[cfg(all(windows, feature = "ssh-server"))]
pub fn ensure_host_key() -> Result<String, String> {
    store::ensure_host_key()
}

/// #3737 — V2 of the one-time copy: the folder and the file are exactly as
/// `roomlerd anchor create` left them in every build that kept the anchor in
/// a file: Administrators own both, and each has a protected DACL of SYSTEM
/// and Administrators with full control and nothing else, handed down on the
/// folder (`OI`, `CI`) and not on the file. That writer never wrote any other
/// shape, so the copy takes no other.
#[cfg_attr(not(windows), allow(dead_code))]
fn legacy_shape_ok(
    folder: &roomler_node_core::machine_tree::Sd,
    file: &roomler_node_core::machine_tree::Sd,
) -> bool {
    legacy_folder_ok(folder) && legacy_file_ok(file)
}

/// The folder half of [`legacy_shape_ok`]: what `anchor create` left on
/// `exec-service` itself. Only a folder in this shape ever loses a file to
/// `anchor create` or `anchor remove`.
#[cfg_attr(not(windows), allow(dead_code))]
fn legacy_folder_ok(folder: &roomler_node_core::machine_tree::Sd) -> bool {
    use roomler_node_core::machine_tree::{CONTAINER_INHERIT, OBJECT_INHERIT};
    exactly_system_and_administrators(folder, OBJECT_INHERIT | CONTAINER_INHERIT)
}

/// The file half of [`legacy_shape_ok`].
#[cfg_attr(not(windows), allow(dead_code))]
fn legacy_file_ok(file: &roomler_node_core::machine_tree::Sd) -> bool {
    exactly_system_and_administrators(file, 0)
}

/// Administrators own it, and its protected DACL is SYSTEM and
/// Administrators with full control, each with exactly the inheritance
/// `flags`, and nothing else.
#[cfg_attr(not(windows), allow(dead_code))]
fn exactly_system_and_administrators(sd: &roomler_node_core::machine_tree::Sd, flags: u8) -> bool {
    use roomler_node_core::machine_tree::{ACE_ALLOW, ADMINISTRATORS, FULL, SYSTEM};
    sd.owner == ADMINISTRATORS
        && sd.protected
        && sd.dacl.as_ref().is_some_and(|aces| {
            let mut sids: Vec<&str> = aces
                .iter()
                .filter(|a| a.kind == ACE_ALLOW && a.flags == flags && a.mask == FULL)
                .map(|a| a.sid.as_str())
                .collect();
            sids.sort_unstable();
            aces.len() == 2 && sids == [SYSTEM, ADMINISTRATORS]
        })
}

/// #3737 — V1 and V3 of the one-time copy: the anchor passes FR-94's whole
/// check of what it holds ([`Anchor::validate`]), its origin is https, and it
/// is not on this machine. An origin on this machine (which `origin_ok`
/// allows over plain http when it is a loopback one) is a lab's and never a
/// field anchor's, so the copy takes none, over https either.
#[cfg_attr(not(windows), allow(dead_code))]
fn copyable(anchor: &Anchor) -> Result<(), String> {
    anchor.validate()?;
    let url = reqwest::Url::parse(anchor.server.trim()).map_err(|e| e.to_string())?;
    if url.scheme() != "https" {
        return Err(format!(
            "the anchor names {}, which is not an https origin",
            anchor.server
        ));
    }
    if on_this_machine(&url) {
        return Err(format!(
            "the anchor names {}, an origin on this machine, which a lab's anchor has and a \
             field anchor never does",
            anchor.server
        ));
    }
    Ok(())
}

/// Whether `url`'s host is this machine: `localhost` or a name below
/// `.localhost`, a loopback address (an IPv4 one written as IPv6 included),
/// or an unspecified address. The URL parser has already written an IPv4
/// address out whole (`127.1` is `127.0.0.1`) and a name in lower case.
#[cfg_attr(not(windows), allow(dead_code))]
fn on_this_machine(url: &reqwest::Url) -> bool {
    use std::net::IpAddr;
    let host = url.host_str().unwrap_or_default();
    match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
        Err(_) => {
            let name = host.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
    }
}

/// #3737 — where the anchor and the host key are kept: the registry key
/// `HKLM\SOFTWARE\Roomler\ExecService`, and the one-time copy from where
/// builds before it kept them.
///
/// Four invariants, each load-bearing:
///
/// - **[`load_anchor`] never names a path under `%ProgramData%`.** The key
///   is the only place an anchor is read from; the files of the anchor's
///   first home are read by the one-time copy alone ([`super::legacy`]).
/// - **No switch makes it.** No setting, variable or config makes the service
///   read a file as an anchor again: such a switch would undo, on the device
///   that set it, what the key is for. `ROOMLERD_EXEC_ANCHOR_COPY=0` only
///   stops the copy.
/// - **The key is written only by an elevated administrator** (`roomlerd
///   anchor`, Setup's elevated anchor step) **or SYSTEM** (the renewal, the
///   host key, the one-time copy). Its DACL names nobody else, and only they
///   may create a key below `HKLM\SOFTWARE`. A key that fails the check is
///   deleted and made again by a writer, never sealed where it stands, and a
///   registry link at the key or its parent is refused.
/// - **Nothing is ever copied without the copy's marker, and the copy runs
///   until it has recorded an outcome.** Its marker, `LegacyCopy`, is written
///   before anything is read; a start that finds it copies nothing, and a
///   start that cannot write it copies nothing and leaves the copy to the
///   next start.
#[cfg(windows)]
pub(crate) mod store {
    use roomler_node_core::machine_key::{self, Key, KeyPath, Takeover};
    use serde::{Deserialize, Serialize};

    use super::{Anchor, legacy};

    /// The anchor, the JSON `anchor.json` held: 64 Ki characters at most.
    const ANCHOR: &str = "Anchor";
    const MAX_ANCHOR: u32 = 128 * 1024;
    /// FR-105's host key, OpenSSH PEM: 16 Ki characters at most.
    const HOST_KEY: &str = "SshHostKey";
    const MAX_HOST_KEY: u32 = 32 * 1024;
    /// What the one-time copy did ([`LegacyCopy`]): no secret.
    const LEGACY_COPY: &str = "LegacyCopy";
    const MAX_LEGACY_COPY: u32 = 8 * 1024;

    /// `HKLM\SOFTWARE\Roomler\ExecService`. A test build takes its stand-in
    /// from [`super::test_fixture`], and stops when there is none.
    pub(crate) fn key() -> KeyPath {
        #[cfg(test)]
        {
            super::test_fixture::key()
        }
        #[cfg(not(test))]
        {
            KeyPath {
                hive: machine_key::Hive::LocalMachine,
                parent: r"SOFTWARE\Roomler".to_string(),
                name: "ExecService".to_string(),
            }
        }
    }

    /// The key as every writer but the one-time copy opens it: made sealed
    /// when it is not there, and, when it fails the check, deleted and made
    /// again with its `LegacyCopy` kept, so the copy stays shut.
    fn sealed_for_writing() -> Result<Key, String> {
        machine_key::create_sealed(
            &key(),
            Takeover::Remake {
                keep: &[LEGACY_COPY],
            },
        )
    }

    /// The anchor, from the key alone, when the key passes the check
    /// (`machine_key::open_checked`). `Ok(None)`: no key, or no anchor in it.
    pub fn load_anchor() -> Result<Option<Anchor>, String> {
        let path = key();
        let Some(key) = machine_key::open_checked(&path)? else {
            return Ok(None);
        };
        let Some(text) = key.read(ANCHOR, MAX_ANCHOR)? else {
            return Ok(None);
        };
        let anchor: Anchor = serde_json::from_str(&text)
            .map_err(|e| format!("the anchor in {}: {e}", path.shown()))?;
        anchor.validate()?;
        Ok(Some(anchor))
    }

    /// FR-105's host key, from the same key under the same check.
    pub fn load_host_key() -> Result<Option<String>, String> {
        match machine_key::open_checked(&key())? {
            Some(key) => key.read(HOST_KEY, MAX_HOST_KEY),
            None => Ok(None),
        }
    }

    /// The host key, made now if there is none. A key that fails the check
    /// holds nothing worth keeping: the writer makes it again, so an
    /// administrator's `anchor create --ssh …` recovers it.
    #[cfg(feature = "ssh-server")]
    pub fn ensure_host_key() -> Result<String, String> {
        if let Ok(Some(pem)) = load_host_key() {
            return Ok(pem);
        }
        let pem = crate::ssh::generate_host_key().map_err(|e| format!("making a host key: {e}"))?;
        sealed_for_writing()?.write(HOST_KEY, &pem)?;
        tracing::info!("ssh-service: made the SYSTEM service's SSH host key");
        Ok(pem)
    }

    /// Write the anchor into the sealed key (made again when it fails the
    /// check), then read it back through the service's own check: an anchor
    /// the service would not use is an error here, not a device that quietly
    /// stays unanchored.
    pub fn store_anchor(anchor: &Anchor) -> Result<(), String> {
        anchor.validate()?;
        let text = serde_json::to_string_pretty(anchor).map_err(|e| e.to_string())?;
        let path = key();
        sealed_for_writing()?.write(ANCHOR, &text)?;
        match load_anchor()? {
            Some(back) if &back == anchor => Ok(()),
            _ => Err(format!(
                "{} does not read back the anchor just written",
                path.shown()
            )),
        }
    }

    /// `anchor create`'s half on this machine, once the server has anchored
    /// it. First a parent its caller's own account owns is given to
    /// Administrators, when that is all that stands in the way
    /// (`machine_key::adopt_parent`). Then the copy's marker when there is
    /// none, so a later first start never copies an older file over this
    /// anchor; the host key when the anchor's SSH ceiling is above off; the
    /// anchor; and last the files an earlier build kept are deleted
    /// ([`legacy::remove_files`]), so a rollback finds no anchor the server
    /// no longer accepts.
    pub fn anchor_created(anchor: &Anchor) -> Result<(), String> {
        let path = key();
        if let Some(caller) = crate::win_token::own_user_sid()
            && let Err(e) = machine_key::adopt_parent(&path, &caller)
        {
            tracing::warn!(%e, "exec-service: the anchor key's parent was left as it is");
        }
        {
            let key = sealed_for_writing()?;
            if !key.has(LEGACY_COPY)? {
                key.write(
                    LEGACY_COPY,
                    &LegacyCopy::now(CopyOutcome::Nothing, Some("anchored with this build")).json(),
                )?;
            }
        }
        // The key before the ceiling: a service that reads the new ceiling
        // must find a key to publish with it.
        #[cfg(feature = "ssh-server")]
        if anchor.ssh != roomler_ai_remote_control::models::SshServiceCeiling::Off {
            ensure_host_key()?;
        }
        store_anchor(anchor)?;
        legacy::remove_files();
        Ok(())
    }

    /// `anchor remove`'s half on this machine: the anchor and the host key
    /// out of the key; the marker kept, so nothing is copied again, and
    /// retired ([`retire_marker`]); and the files an earlier build kept
    /// deleted. Whether there was an anchor in either place.
    pub fn remove() -> Result<bool, String> {
        let mut anchored = false;
        // Judged by nothing: taking a value away never makes anything trusted.
        if let Some(key) = machine_key::open_for_change(&key())? {
            anchored = key.delete(ANCHOR)?;
            key.delete(HOST_KEY)?;
            retire_marker(&key)?;
        }
        let had_file = legacy::remove_files();
        Ok(anchored || had_file)
    }

    /// After `anchor remove`: the marker says `removed`, and when, and keeps
    /// what it said before in `earlier`, so a copy refused or left unfinished
    /// long ago no longer asks for the anchor to be made again. The marker
    /// stays, so nothing is ever copied. One that cannot be read is left as
    /// it is: being there is what shuts the copy.
    fn retire_marker(key: &Key) -> Result<(), String> {
        let Ok(Some(text)) = key.read(LEGACY_COPY, MAX_LEGACY_COPY) else {
            return Ok(());
        };
        let Ok(mut copy) = serde_json::from_str::<LegacyCopy>(&text) else {
            return Ok(());
        };
        if copy.outcome == CopyOutcome::Removed {
            return Ok(());
        }
        copy.earlier.push(Earlier {
            at: copy.at.clone(),
            outcome: copy.outcome,
            why: copy.why.take(),
        });
        let over = copy.earlier.len().saturating_sub(MAX_EARLIER);
        copy.earlier.drain(..over);
        copy.at = chrono::Utc::now().to_rfc3339();
        copy.outcome = CopyOutcome::Removed;
        copy.why =
            Some("the anchor was removed from this machine (`roomlerd anchor remove`)".into());
        key.write(LEGACY_COPY, &copy.json())
    }

    /// The most earlier outcomes a marker keeps.
    const MAX_EARLIER: usize = 8;

    /// What the one-time copy did, kept in `LegacyCopy`, and what became of
    /// it since. No secret: an administrator can read it.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LegacyCopy {
        /// RFC 3339.
        pub at: String,
        pub outcome: CopyOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub why: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub anchored_at: Option<String>,
        /// What the marker said before a later step changed its outcome,
        /// oldest first.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub earlier: Vec<Earlier>,
    }

    /// An outcome the marker had before.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Earlier {
        /// RFC 3339.
        pub at: String,
        pub outcome: CopyOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub why: Option<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum CopyOutcome {
        /// Written before anything is read; still there only when the start
        /// that wrote it ended before it could say more.
        Pending,
        Copied,
        /// There was nothing to copy.
        #[serde(rename = "none")]
        Nothing,
        Refused,
        /// `anchor remove` ran since: whatever the copy did, there is no
        /// anchor to make again.
        Removed,
        /// A word a newer build wrote.
        #[serde(other)]
        Unknown,
    }

    impl std::fmt::Display for CopyOutcome {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(match self {
                CopyOutcome::Pending => "pending",
                CopyOutcome::Copied => "copied",
                CopyOutcome::Nothing => "none",
                CopyOutcome::Refused => "refused",
                CopyOutcome::Removed => "removed",
                CopyOutcome::Unknown => "unknown",
            })
        }
    }

    impl LegacyCopy {
        fn now(outcome: CopyOutcome, why: Option<&str>) -> Self {
            Self {
                at: chrono::Utc::now().to_rfc3339(),
                outcome,
                why: why.map(str::to_string),
                agent_id: None,
                anchored_at: None,
                earlier: Vec::new(),
            }
        }

        fn json(&self) -> String {
            serde_json::to_string(self).unwrap_or_default()
        }
    }

    /// What the service's health and `anchor status` say about the one-time
    /// copy while the key holds no anchor, with the way back: the copy
    /// refused the anchor this machine had (and why), or it did not finish.
    /// `None`: nothing to say.
    pub fn copy_problem() -> Option<String> {
        let key = machine_key::open_checked(&key()).ok()??;
        if key.has(ANCHOR).ok()? {
            return None;
        }
        let text = key.read(LEGACY_COPY, MAX_LEGACY_COPY).ok()??;
        let copy: LegacyCopy = serde_json::from_str(&text).ok()?;
        match copy.outcome {
            CopyOutcome::Refused => Some(super::copy_refused_problem(
                copy.why.as_deref().unwrap_or("no reason was recorded"),
            )),
            CopyOutcome::Pending => Some(super::copy_unfinished_problem()),
            _ => None,
        }
    }

    /// The SYSTEM service's first start on this build: copy the anchor
    /// builds before it kept in the machine folder into the key, once, and
    /// only one exactly as `roomlerd anchor create` wrote it. Only the SCM
    /// host calls it, before the doorbell, the renewal and the SSH publisher
    /// start; the command line and the worker never do. It logs what it did,
    /// once.
    pub fn copy_legacy_once() {
        match copy_once(&key()) {
            Ok(Some(done)) => tracing::info!(
                outcome = %done.outcome,
                why = done.why.as_deref().unwrap_or(""),
                agent_id = done.agent_id.as_deref().unwrap_or(""),
                "exec-service: one-time anchor copy"
            ),
            Ok(None) => tracing::debug!("exec-service: the one-time anchor copy ran before"),
            Err(e) => tracing::error!(
                %e,
                "exec-service: the one-time anchor copy did not run; nothing was copied"
            ),
        }
    }

    /// `Ok(None)`: the marker was there, so nothing ran. `Err`: the marker
    /// could not be written or read, so nothing was copied.
    fn copy_once(path: &KeyPath) -> Result<Option<LegacyCopy>, String> {
        // The writer without a takeover: a key that fails the check is not
        // this start's to make again, and an anchor copied into it would not
        // be read anyway.
        let key = machine_key::create_sealed(path, Takeover::Never)?;
        if key.has(LEGACY_COPY)? {
            return Ok(None);
        }
        // The marker first: from here on no start copies anything again,
        // whatever happens below.
        key.write(
            LEGACY_COPY,
            &LegacyCopy::now(CopyOutcome::Pending, None).json(),
        )?;
        let done = if super::disabled_by(std::env::var(super::COPY_SWITCH_ENV).ok().as_deref()) {
            LegacyCopy::now(
                CopyOutcome::Refused,
                Some(&format!("switched off ({}=0)", super::COPY_SWITCH_ENV)),
            )
        } else {
            copy_from_file(&key)
                .unwrap_or_else(|why| LegacyCopy::now(CopyOutcome::Refused, Some(&why)))
        };
        key.write(LEGACY_COPY, &done.json())?;
        Ok(Some(done))
    }

    /// The copy itself, after the marker: `Err` is a refusal, and says why.
    fn copy_from_file(key: &Key) -> Result<LegacyCopy, String> {
        let nothing = |why: &str| LegacyCopy::now(CopyOutcome::Nothing, Some(why));
        if key.has(ANCHOR)? {
            return Ok(nothing("the key held an anchor already"));
        }
        // FR-94's reader, by handle: no link on the way, the folder owned by
        // SYSTEM or Administrators with no write for anyone else, held open,
        // and each file opened below that handle under the same rule (V4).
        let Some(home) = legacy::open()? else {
            return Ok(nothing("no anchor file"));
        };
        let Some(file) = home.read(legacy::ANCHOR_FILE, "the anchor file", 64 * 1024)? else {
            return Ok(nothing("no anchor file"));
        };
        let anchor: Anchor =
            serde_json::from_str(&file.text).map_err(|e| format!("the anchor file: {e}"))?;
        // V2: exactly what `anchor create` left.
        if !super::legacy_shape_ok(home.sd(), &file.sd) {
            return Err(
                "the anchor file's folder or file does not have the exact owner and \
                        DACL `roomlerd anchor create` gives them"
                    .to_string(),
            );
        }
        // V1, V3: an https origin not on this machine, and a valid anchor.
        super::copyable(&anchor)?;
        let host_key = legacy_host_key(&home);
        // A known window, accepted: an elevated `anchor create` that lands
        // between this check and the writes below has its fresh anchor
        // replaced by this copy's, whose credential that re-anchor revoked,
        // so commands are refused (401) until the device is anchored again.
        // It is a few registry calls long, at the service's first start on
        // this build, while `anchor create` waits on a server round trip.
        if key.has(ANCHOR)? {
            return Ok(nothing("the key held an anchor already"));
        }
        // The host key before the anchor, as every writer orders them: a
        // service that reads an SSH ceiling must find a key to publish.
        if let Some(pem) = &host_key {
            key.write(HOST_KEY, pem)?;
        }
        let text = serde_json::to_string_pretty(&anchor).map_err(|e| e.to_string())?;
        key.write(ANCHOR, &text)?;
        Ok(LegacyCopy {
            agent_id: Some(anchor.agent_id),
            anchored_at: Some(anchor.anchored_at),
            ..LegacyCopy::now(CopyOutcome::Copied, None)
        })
    }

    /// The host key beside the copied anchor, read below the same folder
    /// handle under the same rules (V2 and V4). One the copy does not take is
    /// left, and a new one is made when SSH through the service is used.
    fn legacy_host_key(home: &roomler_node_core::machine_tree::PrivateFolder) -> Option<String> {
        match home.read(legacy::HOST_KEY_FILE, "the SSH host key", 16 * 1024) {
            Ok(Some(file)) if super::legacy_shape_ok(home.sd(), &file.sd) => Some(file.text),
            Ok(Some(_)) => {
                tracing::warn!(
                    "exec-service: the one-time copy left the SSH host key file: its folder or \
                     file does not have the exact owner and DACL `roomlerd anchor create` gives \
                     them"
                );
                None
            }
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(%e, "exec-service: the one-time copy left the SSH host key file");
                None
            }
        }
    }
}

/// #3737 — the anchor's first home, `%ProgramData%\roomler\roomler\exec-service`,
/// where builds before the registry key kept the anchor (`anchor.json`) and
/// FR-105's host key beside it. Only the SYSTEM service's one-time copy reads
/// it ([`store::copy_legacy_once`]), and `anchor create` and `anchor remove`
/// delete its files. Nothing else names it.
#[cfg(windows)]
pub(crate) mod legacy {
    use std::path::{Path, PathBuf};

    use roomler_node_core::machine_tree::{HeldFolder, OpenFor, PrivateFolder};

    /// The anchor's file name.
    pub(crate) const ANCHOR_FILE: &str = "anchor.json";
    /// The host key's file name beside the anchor.
    pub(crate) const HOST_KEY_FILE: &str = "ssh_host_ed25519_key";

    /// `<ProgramData>\roomler\roomler\exec-service`: the current segment only
    /// (FR-94 came after the rename, so no build kept an anchor below the
    /// pre-rename one), rooted at the machine's `ProgramData` as the system
    /// names it, never at a variable (#3702).
    pub fn dir() -> PathBuf {
        let dir = roomler_node_core::appdirs::machine_program_data()
            .join("roomler")
            .join("roomler")
            .join("exec-service");
        #[cfg(test)]
        assert!(
            dir.starts_with(std::env::temp_dir()),
            "a test named this computer's own machine folder: {}",
            dir.display()
        );
        dir
    }

    /// `…\exec-service\anchor.json`.
    #[cfg(test)]
    pub fn anchor_path() -> PathBuf {
        dir().join(ANCHOR_FILE)
    }

    /// `…\exec-service\ssh_host_ed25519_key`.
    #[cfg(test)]
    pub fn host_key_path() -> PathBuf {
        dir().join(HOST_KEY_FILE)
    }

    /// This folder through FR-94's reader, held open by its handle: no link on
    /// the way, and SYSTEM or Administrators own it with no write for any
    /// other account. Its files are read below that handle, so the folder
    /// judged is the folder read, with the owner and DACL of each, for the
    /// copy's exact-shape check. `Ok(None)`: there is no such folder.
    pub fn open() -> Result<Option<PrivateFolder>, String> {
        PrivateFolder::open(&dir())
    }

    /// Delete the anchor's file and the host key's, best effort and each
    /// logged, by handle and only where an earlier build left them:
    /// `exec-service` is opened itself (a junction or a symbolic link there is
    /// refused, never followed, and so is one on the way to it) and must have
    /// exactly the owner and DACL `anchor create` gave it, which no account
    /// but SYSTEM or an administrator can give a folder. Each file is then
    /// opened below that folder's handle, never through a link, and deleted
    /// through its own handle only when it is a plain file with exactly the
    /// owner and DACL `anchor create` gave it. Anything else is left as it is,
    /// and logged. Whether the anchor's file was deleted.
    pub fn remove_files() -> bool {
        let dir = dir();
        let folder = match held_in_its_shape(&dir) {
            Ok(Some(folder)) => folder,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(
                    %e,
                    path = %dir.display(),
                    "exec-service: left the anchor's first home as it is"
                );
                return false;
            }
        };
        let mut had_anchor = false;
        for (name, is_anchor) in [(ANCHOR_FILE, true), (HOST_KEY_FILE, false)] {
            let path = dir.join(name);
            match remove_in_its_shape(&folder, name) {
                Ok(true) => {
                    tracing::info!(
                        path = %path.display(),
                        "exec-service: deleted a file of the anchor's first home"
                    );
                    had_anchor |= is_anchor;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    %e,
                    path = %path.display(),
                    "exec-service: left a file of the anchor's first home"
                ),
            }
        }
        had_anchor
    }

    /// `dir` held open by its own handle, when no link is on the way to it
    /// and it is a folder with exactly the owner and DACL `anchor create`
    /// gave it. `Ok(None)`: it is not there. FR-145 (D6): reached from the
    /// machine's `ProgramData` by handle, each folder on the way opened below
    /// the one above it, never through a link.
    fn held_in_its_shape(dir: &Path) -> Result<Option<HeldFolder>, String> {
        let base = roomler_node_core::appdirs::machine_program_data();
        let Some(folder) = roomler_node_core::machine_tree::held_below(&base, dir)? else {
            return Ok(None);
        };
        if !super::legacy_folder_ok(&folder.security()?) {
            return Err(
                "the folder does not have the exact owner and DACL `roomlerd anchor create` \
                 gives it"
                    .into(),
            );
        }
        Ok(Some(folder))
    }

    /// Delete the file `name` of `folder`, opened below the folder's handle,
    /// through its own handle, when it is a plain file with exactly the owner
    /// and DACL `anchor create` gave it. `Ok(false)`: it is not there.
    fn remove_in_its_shape(folder: &HeldFolder, name: &str) -> Result<bool, String> {
        let Some(file) = folder.file(name, OpenFor::Delete)? else {
            return Ok(false);
        };
        if !super::legacy_file_ok(&file.security()?) {
            return Err(
                "the file does not have the exact owner and DACL `roomlerd anchor create` gives \
                 it"
                .into(),
            );
        }
        file.delete()?;
        Ok(true)
    }

    /// Tests only: the anchor file `name` in the folder `dir`, through FR-94's
    /// reader, parsed and validated as builds before the registry key loaded
    /// it.
    #[cfg(test)]
    pub fn read_at(dir: &Path, name: &str) -> Result<Option<super::Anchor>, String> {
        // Reached from the folder above it: a test names a folder outside
        // the machine's tree too.
        let base = dir.parent().ok_or("the anchor's folder has no parent")?;
        let Some(folder) = PrivateFolder::open_under(base, dir)? else {
            return Ok(None);
        };
        let Some(text) = folder
            .read(name, "the anchor file", 64 * 1024)?
            .map(|file| file.text)
        else {
            return Ok(None);
        };
        let anchor: super::Anchor =
            serde_json::from_str(&text).map_err(|e| format!("the anchor file: {e}"))?;
        anchor.validate()?;
        Ok(Some(anchor))
    }

    /// Tests only: write `bytes` as `name` in this folder exactly as every
    /// build before the registry key did, which is what an upgrade finds.
    #[cfg(test)]
    pub fn write(name: &str, bytes: &[u8]) -> Result<(), String> {
        writer::write(&dir(), name, bytes)
    }

    /// Tests only: [`write`], into the folder `dir` instead.
    #[cfg(test)]
    pub fn write_in(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
        writer::write(dir, name, bytes)
    }

    /// FR-94's writer, as it shipped until #3737 (`dda326009` and after).
    #[cfg(test)]
    mod writer {
        use std::os::windows::fs::MetadataExt as _;
        use std::path::Path;

        use windows_sys::Win32::Security::{
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT,
        };

        use super::super::win::{Sddl, wide};

        /// The anchor's directory: Administrators own it, SYSTEM and
        /// Administrators alone may touch it, inheritance off.
        const DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
        /// The anchor file itself: the same, explicitly.
        const FILE_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";

        /// Make the anchor's directory private, or take over the plain
        /// directory already there.
        fn private_dir(dir: &Path) -> Result<(), String> {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            if let Some(link) = roomler_node_core::recording_dir::link_component(dir) {
                return Err(format!("{} is a link", link.display()));
            }
            let mut sd = Sddl::new(DIR_SDDL).map_err(|e| e.to_string())?;
            let name = wide(dir);
            match std::fs::symlink_metadata(dir) {
                Ok(m) => {
                    if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        return Err(format!("{} is not a plain directory", dir.display()));
                    }
                    // SAFETY: a NUL-terminated path; the descriptor lives in `sd`.
                    let ok = unsafe {
                        SetFileSecurityW(
                            name.as_ptr(),
                            OWNER_SECURITY_INFORMATION
                                | DACL_SECURITY_INFORMATION
                                | PROTECTED_DACL_SECURITY_INFORMATION,
                            sd.psd,
                        )
                    };
                    if ok == 0 {
                        return Err(format!(
                            "{}: {}",
                            dir.display(),
                            std::io::Error::last_os_error()
                        ));
                    }
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // SAFETY: a NUL-terminated path; the attributes live in `sd`.
                    if unsafe { CreateDirectoryW(name.as_ptr(), sd.attributes()) } == 0 {
                        return Err(format!(
                            "{}: {}",
                            dir.display(),
                            std::io::Error::last_os_error()
                        ));
                    }
                    Ok(())
                }
                Err(e) => Err(format!("{}: {e}", dir.display())),
            }
        }

        /// Write `bytes` as `name` in `dir`, made private first, through a
        /// temporary file given the file's own DACL before it takes the name.
        pub(super) fn write(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
            private_dir(dir)?;
            let path = dir.join(name);
            let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
            std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
            let sd = Sddl::new(FILE_SDDL).map_err(|e| e.to_string())?;
            let wide_tmp = wide(&tmp);
            // SAFETY: a NUL-terminated path; the descriptor lives in `sd`.
            let ok = unsafe {
                SetFileSecurityW(
                    wide_tmp.as_ptr(),
                    OWNER_SECURITY_INFORMATION
                        | DACL_SECURITY_INFORMATION
                        | PROTECTED_DACL_SECURITY_INFORMATION,
                    sd.psd,
                )
            };
            if ok == 0 {
                let e = std::io::Error::last_os_error();
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("{}: {e}", tmp.display()));
            }
            std::fs::rename(&tmp, &path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("{}: {e}", path.display())
            })
        }
    }
}

/// Tests only: the anchor key under a stand-in the test names itself, below
/// the person's own hive. A release build has no such switch.
#[cfg(all(windows, test))]
pub(crate) mod test_fixture {
    use std::sync::OnceLock;

    use roomler_node_core::machine_key::{Hive, KeyPath};

    static KEY: OnceLock<KeyPath> = OnceLock::new();

    /// The anchor key is `<parent>\ExecService` below `hive` for the rest of
    /// this test process. One stand-in per process.
    pub fn anchor_key_is(hive: Hive, parent: &str) {
        let key = KeyPath {
            hive,
            parent: parent.to_string(),
            name: "ExecService".to_string(),
        };
        if let Err(key) = KEY.set(key) {
            assert_eq!(KEY.get(), Some(&key), "one stand-in per process");
        }
    }

    /// The stand-in. A test that names the anchor key without one stops here,
    /// so no test run ever touches this computer's own key.
    pub fn key() -> KeyPath {
        KEY.get()
            .cloned()
            .expect("a test named the machine's anchor key without a stand-in")
    }
}

// ────────────────────────────────────────────────────────────────────────────
// The service's side
// ────────────────────────────────────────────────────────────────────────────

/// What a claim hands the service: the command, from the server. The
/// server's `ClaimedExec`.
#[derive(Debug, Clone, Deserialize)]
pub struct Claimed {
    pub request_id: String,
    pub shell: String,
    pub command: String,
    pub timeout_ms: u64,
    pub max_output_bytes: u64,
    #[serde(default)]
    pub cwd: Option<String>,
    pub caller: String,
    /// `system` or `console_user`.
    pub run_as: String,
}

/// What the service posts: the server's `ExecOutcome`.
#[derive(Debug, Serialize)]
pub struct Posted<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub truncated: bool,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
    /// The identity it ran as; absent when it never ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ran_as: Option<&'a str>,
}

/// The identity a claim's `run_as` names, and since FR-97 P5a an
/// `rc:rpc.exec` frame's on Linux and macOS. An unknown word is a refusal,
/// never the daemon: a newer server naming a mode this build does not know
/// must not have its intent upgraded (`exec::RunAs::from_wire`'s rule).
pub fn run_as_of(word: &str) -> Result<(crate::exec::RunAs, &'static str), String> {
    match word {
        "system" => Ok((crate::exec::RunAs::Daemon, "system")),
        "console_user" => Ok((crate::exec::RunAs::ConsoleUser, "console_user")),
        other => Err(format!(
            "the server asked to run as {other:?}, which this build does not know; refusing \
             rather than run it as SYSTEM or root"
        )),
    }
}

/// Start the doorbell and the credential renewal in the SYSTEM service, on
/// a thread and a runtime of their own: `service_main` is synchronous and
/// must never wait on either. A no-op off Windows.
pub fn spawn_service_runner() {
    #[cfg(windows)]
    {
        let spawned = std::thread::Builder::new()
            .name("roomler-svc-exec".into())
            .spawn(|| {
                match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("roomler-svc-exec")
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(svc::run()),
                    Err(e) => tracing::error!(%e, "exec-service: no runtime; the doorbell is down"),
                }
            });
        if let Err(e) = spawned {
            tracing::error!(%e, "exec-service: could not start the doorbell thread");
        }
    }
}

#[cfg(windows)]
mod svc {
    //! The doorbell server and the runner, in the SYSTEM service.

    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::{Mutex, Semaphore};
    use tracing::{error, info, warn};

    use super::{
        Anchor, Claimed, DoorbellReply, DoorbellRequest, Posted, RingLimiter, load_anchor,
        renewal_due, run_as_of, token_expiry, valid_object_id,
    };

    /// Connections handled at once; the accept loop waits beyond it.
    const MAX_CONNECTIONS: usize = 16;
    /// How often the service checks whether its credential needs renewing.
    const RENEW_CHECK_EVERY: Duration = Duration::from_secs(12 * 60 * 60);

    pub async fn run() {
        // #3737 — before the doorbell, the renewal and the SSH publisher.
        super::store::copy_legacy_once();
        tokio::spawn(renew_loop());
        // FR-105 — the SSH pipe and the endpoint publisher, beside the
        // doorbell. They serve nothing until an administrator turns the
        // anchor's `ssh` on.
        #[cfg(feature = "ssh-server")]
        tokio::spawn(crate::ssh_service::svc::run());
        let limiter = Arc::new(Mutex::new(RingLimiter::default()));
        loop {
            if let Err(e) = super::win::serve(Arc::clone(&limiter)).await {
                // A pipe someone else created first (`first_pipe_instance`),
                // or no pipe at all: say so, and try again, because a
                // squatter may exit.
                error!(%e, "exec-service: the doorbell is down; retrying in 30 s");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }

    pub fn connection_slots() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(MAX_CONNECTIONS))
    }

    /// One request, answered.
    pub async fn handle(req: DoorbellRequest, limiter: Arc<Mutex<RingLimiter>>) -> DoorbellReply {
        match req {
            DoorbellRequest::Health => health(),
            DoorbellRequest::Ring { request_id } => ring(request_id, limiter).await,
            DoorbellRequest::Cancel { request_id } => {
                let found = valid_object_id(&request_id) && cancel(&request_id).await;
                info!(%request_id, found, "exec-service: cancel");
                DoorbellReply::Cancelled { found }
            }
            DoorbellRequest::SshGrant { grant_id } => ssh_grant(grant_id, limiter).await,
            // FR-163 P2 — the service's own grants and sessions.
            DoorbellRequest::SshRevoke { grant_ids } => super::answer_ssh_revoke(&grant_ids),
        }
    }

    fn health() -> DoorbellReply {
        let version = env!("CARGO_PKG_VERSION").to_string();
        // #4244 — whatever the anchor says now: a run claimed before an
        // un-anchor still runs, and still posts its result.
        let exec_runs = Some(super::held().reported_at(std::time::Instant::now()));
        match load_anchor() {
            Ok(Some(a)) => DoorbellReply::Health {
                anchored: true,
                agent_id: Some(a.agent_id.clone()),
                exec_enabled: a.exec_enabled,
                problem: None,
                version,
                ssh: crate::ssh_service::served_ceiling(&a),
                exec_runs,
            },
            // #3737 — no anchor in the key: when the one-time copy refused
            // the anchor this device had, or did not finish, the worker logs
            // why and how back.
            Ok(None) => DoorbellReply::Health {
                anchored: false,
                agent_id: None,
                exec_enabled: false,
                problem: super::store::copy_problem(),
                version,
                ssh: None,
                exec_runs,
            },
            Err(e) => DoorbellReply::Health {
                anchored: false,
                agent_id: None,
                exec_enabled: false,
                problem: Some(e),
                version,
                ssh: None,
                exec_runs,
            },
        }
    }

    /// FR-105 — claim an SSH grant for the service's own endpoint. Rate
    /// limited with the rings: a claim costs the server a call and, refused,
    /// an audit row.
    async fn ssh_grant(grant_id: String, limiter: Arc<Mutex<RingLimiter>>) -> DoorbellReply {
        if !valid_object_id(&grant_id) {
            return DoorbellReply::Refused {
                error: "a malformed grant id".into(),
            };
        }
        if !limiter.lock().await.allow(std::time::Instant::now()) {
            warn!(%grant_id, "ssh-service: grant refused, too many rings");
            return refused("the SYSTEM service is refusing rings for a moment: too many");
        }
        let anchor = match load_anchor() {
            Ok(Some(a)) => a,
            Ok(None) => {
                return refused("this device is not anchored (`roomlerd anchor create`, elevated)");
            }
            Err(e) => {
                error!(%e, "ssh-service: the anchor cannot be trusted");
                return refused(format!("this device's anchor cannot be trusted: {e}"));
            }
        };
        #[cfg(feature = "ssh-server")]
        {
            match crate::ssh_service::claim_grant(&anchor, &grant_id).await {
                Ok(()) => DoorbellReply::Rang {
                    claimed: true,
                    error: None,
                },
                Err(e) => {
                    warn!(%grant_id, %e, "ssh-service: grant not claimed");
                    refused(e)
                }
            }
        }
        #[cfg(not(feature = "ssh-server"))]
        {
            let _ = anchor;
            refused("this build of roomlerd serves no SSH")
        }
    }

    fn refused(error: impl Into<String>) -> DoorbellReply {
        DoorbellReply::Rang {
            claimed: false,
            error: Some(error.into()),
        }
    }

    async fn ring(request_id: String, limiter: Arc<Mutex<RingLimiter>>) -> DoorbellReply {
        if !valid_object_id(&request_id) {
            return DoorbellReply::Refused {
                error: "a malformed request id".into(),
            };
        }
        if !limiter.lock().await.allow(std::time::Instant::now()) {
            warn!(%request_id, "exec-service: ring refused, too many rings");
            return refused("the SYSTEM service is refusing rings for a moment: too many");
        }
        let anchor = match load_anchor() {
            Ok(Some(a)) => a,
            Ok(None) => {
                return refused(
                    "this device is not anchored for SYSTEM exec (`roomlerd anchor create`, \
                     elevated)",
                );
            }
            Err(e) => {
                error!(%e, "exec-service: the anchor cannot be trusted");
                return refused(format!("this device's anchor cannot be trusted: {e}"));
            }
        };
        if !anchor.exec_enabled {
            return refused(
                "remote execution through the SYSTEM service is off on this device \
                 (`roomlerd anchor exec on`, elevated)",
            );
        }
        // #4244 — live work for the worker's update gate from the claim until
        // the result is posted: an update stops this service, and a run cut
        // here leaves its caller with no answer.
        let held = super::held().hold(std::time::Instant::now());
        let claimed = match claim(&anchor, &request_id).await {
            Ok(c) => c,
            Err(e) => {
                warn!(%request_id, %e, "exec-service: claim refused");
                return refused(e);
            }
        };
        let (run_as, ran_as) = match run_as_of(&claimed.run_as) {
            Ok(v) => v,
            Err(e) => {
                // Claimed, so the server waits for THIS service's answer.
                post_result(&anchor, &request_id, &failed(&e), None).await;
                return DoorbellReply::Rang {
                    claimed: true,
                    error: None,
                };
            }
        };
        info!(
            %request_id, caller = ?claimed.caller, run_as = ran_as,
            "exec-service: running a command for the server"
        );
        tokio::spawn(run_and_post(anchor, claimed, run_as, ran_as, held));
        DoorbellReply::Rang {
            claimed: true,
            error: None,
        }
    }

    fn failed(error: &str) -> crate::exec::ExecOutcome {
        crate::exec::ExecOutcome {
            error: Some(error.to_string()),
            ..Default::default()
        }
    }

    /// `total` bounds each request. A claim's is shorter than the worker's
    /// wait for the doorbell's answer (30 s), so a slow server is reported to
    /// the worker rather than abandoned by it.
    fn client(total: Duration) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .user_agent(concat!("roomlerd-exec-service/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(total)
            .build()
            .map_err(|e| format!("building the HTTP client: {e}"))
    }

    pub(super) const CLAIM_TIMEOUT: Duration = Duration::from_secs(20);
    pub(super) const POST_TIMEOUT: Duration = Duration::from_secs(30);
    /// The wait after each try to post a result, one entry a try.
    pub(super) const POST_BACKOFF_SECS: [u64; 3] = [2, 5, 0];

    fn url(anchor: &Anchor, path: &str) -> String {
        // `tid` lets the front proxy send the call to the org's pod, where the
        // caller usually waits; any other pod works too, a little later.
        format!("{}{path}?tid={}", anchor.server, anchor.tenant_id)
    }

    async fn claim(anchor: &Anchor, request_id: &str) -> Result<Claimed, String> {
        let resp = client(CLAIM_TIMEOUT)?
            .post(url(
                anchor,
                &format!("/api/agent/service/rpc/{request_id}/claim"),
            ))
            .bearer_auth(&anchor.service_token)
            .send()
            .await
            .map_err(|e| format!("the SYSTEM service could not reach the server: {e}"))?;
        match resp.status().as_u16() {
            200 => {
                let c: Claimed = resp
                    .json()
                    .await
                    .map_err(|e| format!("the server's claim answer: {e}"))?;
                if c.request_id != request_id {
                    return Err("the server answered a claim for another command".into());
                }
                Ok(c)
            }
            404 => Err("the server has no such command pending for this device".into()),
            401 => Err(
                "this device's SYSTEM service credential is no longer accepted (re-anchored or \
                 un-anchored); anchor it again"
                    .into(),
            ),
            s => Err(format!("the server refused the claim: HTTP {s}")),
        }
    }

    /// `held` counts the run for the worker's update gate (#4244), and goes
    /// once its result is posted, or given up on.
    pub(super) async fn run_and_post(
        anchor: Anchor,
        claimed: Claimed,
        run_as: crate::exec::RunAs,
        ran_as: &'static str,
        held: super::HeldRun,
    ) {
        // Masked out of whatever the command prints, as the agent token is.
        crate::exec::register_secret(&anchor.service_token);
        let request_id = claimed.request_id.clone();
        // FR-163 P2 — withdrawable until it is answered, and never started
        // when its caller's cancel came first.
        let _withdrawal = crate::exec::shared().withdrawable(&request_id);
        if cancelled_first(&anchor, &request_id).await {
            return;
        }
        let req = crate::exec::ExecRequest {
            request_id: claimed.request_id,
            shell: claimed.shell,
            command: claimed.command,
            timeout_ms: claimed.timeout_ms,
            max_output_bytes: claimed.max_output_bytes,
            cwd: claimed.cwd,
            caller: claimed.caller,
            run_as,
            // Fleet RPC: where it always started (FR-97 P5b is SSH's).
            start_in_home: false,
            session_owned: false,
        };
        let outcome = crate::exec::shared()
            .run(req, &crate::exec::redactor())
            .await;
        post_result(&anchor, &request_id, &outcome, Some(ran_as)).await;
        drop(held);
    }

    /// Post the outcome, retrying a network failure: the caller waits on it.
    /// A 4xx is final (the row is gone, or the credential is).
    async fn post_result(
        anchor: &Anchor,
        request_id: &str,
        outcome: &crate::exec::ExecOutcome,
        ran_as: Option<&str>,
    ) {
        let body = Posted {
            exit_code: outcome.exit_code,
            stdout: &outcome.stdout,
            stderr: &outcome.stderr,
            truncated: outcome.truncated,
            duration_ms: outcome.duration_ms,
            error: outcome.error.as_deref(),
            ran_as,
        };
        let client = match client(POST_TIMEOUT) {
            Ok(c) => c,
            Err(e) => {
                error!(%request_id, %e, "exec-service: cannot post the result");
                return;
            }
        };
        for (attempt, backoff) in (1u32..).zip(POST_BACKOFF_SECS) {
            let sent = client
                .post(url(
                    anchor,
                    &format!("/api/agent/service/rpc/{request_id}/result"),
                ))
                .bearer_auth(&anchor.service_token)
                .json(&body)
                .send()
                .await;
            match sent {
                Ok(r) if r.status().is_success() => {
                    info!(%request_id, exit_code = ?outcome.exit_code, "exec-service: result posted");
                    return;
                }
                Ok(r) if r.status().is_client_error() => {
                    error!(%request_id, status = %r.status(), "exec-service: the server refused the result");
                    return;
                }
                Ok(r) => {
                    warn!(%request_id, attempt, status = %r.status(), "exec-service: result post failed")
                }
                Err(e) => warn!(%request_id, attempt, %e, "exec-service: result post failed"),
            }
            if backoff > 0 {
                tokio::time::sleep(Duration::from_secs(backoff)).await;
            }
        }
        error!(%request_id, "exec-service: the result never reached the server");
    }

    /// Renew the credential well before it expires, under the same anchor.
    async fn renew_loop() {
        tokio::time::sleep(Duration::from_secs(5 * 60)).await;
        loop {
            if let Err(e) = renew_if_due().await {
                warn!(%e, "exec-service: credential renewal failed; will retry");
            }
            tokio::time::sleep(RENEW_CHECK_EVERY).await;
        }
    }

    async fn renew_if_due() -> Result<(), String> {
        let Some(anchor) = load_anchor()? else {
            return Ok(());
        };
        let now = chrono::Utc::now().timestamp();
        if !renewal_due(token_expiry(&anchor.service_token), now) {
            return Ok(());
        }
        let resp = client(POST_TIMEOUT)?
            .post(url(&anchor, "/api/agent/service/renew"))
            .bearer_auth(&anchor.service_token)
            .send()
            .await
            .map_err(|e| format!("could not reach the server: {e}"))?;
        if resp.status().as_u16() == 401 {
            return Err(
                "the server no longer accepts this anchor's credential; anchor the device again"
                    .into(),
            );
        }
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        #[derive(serde::Deserialize)]
        struct Renewed {
            service_token: String,
        }
        let renewed: Renewed = resp.json().await.map_err(|e| e.to_string())?;
        // Swap the credential into the anchor as it stands NOW: an
        // administrator may have changed it during the call (`exec off`), and
        // writing back the copy loaded before it would undo that. Anchored
        // again meanwhile: the new anchor's credential stands.
        let Some(mut current) = load_anchor()? else {
            return Ok(());
        };
        if current.agent_id != anchor.agent_id || current.service_token != anchor.service_token {
            return Ok(());
        }
        current.service_token = renewed.service_token;
        super::store::store_anchor(&current)?;
        info!("exec-service: credential renewed");
        Ok(())
    }

    /// FR-163 P2 — the cancels the service took, by request id: each kept for
    /// as long as a request may run (`exec_limits::MAX_TIMEOUT_MS`), at most
    /// [`CANCELS_KEPT`] of them, the oldest dropped first. A command claimed
    /// after its caller's cancel came never starts ([`cancelled_first`]).
    static CANCELS: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
        std::sync::Mutex::new(Vec::new());

    /// The cancels [`CANCELS`] keeps at most.
    const CANCELS_KEPT: usize = 256;

    /// The cancels kept at `now`, those older than a request's run dropped.
    fn cancels_at(
        now: std::time::Instant,
    ) -> std::sync::MutexGuard<'static, Vec<(String, std::time::Instant)>> {
        let keep =
            Duration::from_millis(roomler_ai_remote_control::models::exec_limits::MAX_TIMEOUT_MS);
        let mut kept = CANCELS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        kept.retain(|(_, at)| now.saturating_duration_since(*at) < keep);
        kept
    }

    /// A caller's cancel, rung by the worker: kept first, so a command
    /// claimed after it never starts; then a command between its claim and
    /// its start is withdrawn (the engine looks once it records the run), and
    /// one in flight is killed. Whether a run was found.
    async fn cancel(request_id: &str) -> bool {
        {
            let now = std::time::Instant::now();
            let mut kept = cancels_at(now);
            if kept.len() >= CANCELS_KEPT {
                kept.remove(0);
            }
            kept.push((request_id.to_string(), now));
        }
        let engine = crate::exec::shared();
        let withdrawn = engine.withdraw(request_id);
        engine.cancel(request_id).await || withdrawn
    }

    /// Whether `request_id`'s caller cancelled it before its run started:
    /// then nothing starts, and its posted result says the caller cancelled
    /// it. The run is withdrawable before this looks
    /// ([`crate::exec::ExecEngine::withdrawable`]), so a cancel after the look
    /// is the engine's to see.
    async fn cancelled_first(anchor: &Anchor, request_id: &str) -> bool {
        let first = cancels_at(std::time::Instant::now())
            .iter()
            .any(|(id, _)| id == request_id);
        if first {
            info!(%request_id, "exec-service: cancelled by the caller before it started");
            post_result(anchor, request_id, &failed("cancelled by the caller"), None).await;
        }
        first
    }
}

// ────────────────────────────────────────────────────────────────────────────
// `roomlerd anchor`
// ────────────────────────────────────────────────────────────────────────────

/// What `roomlerd anchor` was asked to do.
#[derive(Debug, Clone)]
pub enum AnchorAction {
    /// Anchor this machine's device for SYSTEM exec.
    Create {
        server: String,
        token: String,
        device: String,
        force: bool,
        exec_enabled: bool,
        /// FR-105 — the SSH ceiling to anchor with. `None` keeps the one
        /// the replaced anchor of the SAME device had, and is off otherwise.
        ssh: Option<roomler_ai_remote_control::models::SshServiceCeiling>,
    },
    /// Show the anchor (never its credential).
    Status,
    /// Turn the anchor's gate 4 on or off.
    Exec { on: bool },
    /// FR-105 — how far roomler SSH through the SYSTEM service may go.
    Ssh {
        ceiling: roomler_ai_remote_control::models::SshServiceCeiling,
    },
    /// Delete the anchor from this machine.
    Remove,
}

/// FR-105 — the CLI's spelling of a ceiling (`off`, `console_user`,
/// `system`), the wire's.
pub fn parse_ssh_ceiling(
    word: &str,
) -> Result<roomler_ai_remote_control::models::SshServiceCeiling, String> {
    use roomler_ai_remote_control::models::SshServiceCeiling;
    match word.trim() {
        "off" => Ok(SshServiceCeiling::Off),
        "console_user" => Ok(SshServiceCeiling::ConsoleUser),
        "system" => Ok(SshServiceCeiling::System),
        other => Err(format!(
            "{other:?} is not one of off | console_user | system"
        )),
    }
}

/// #3737 — what the service's health and `anchor status` say when the
/// one-time copy refused the anchor this device had (`why`), with the way
/// back.
#[cfg_attr(not(windows), allow(dead_code))]
fn copy_refused_problem(why: &str) -> String {
    format!(
        "the anchor this device had before its upgrade was not copied into the registry key \
         ({why}); anchor it again from an elevated prompt: {REANCHOR}"
    )
}

/// #3737 — what the service's health and `anchor status` say when the
/// one-time copy started and did not finish (its marker still `pending`):
/// it never runs again, so the way back is the same.
#[cfg_attr(not(windows), allow(dead_code))]
fn copy_unfinished_problem() -> String {
    format!(
        "the one-time copy of the anchor this device had before its upgrade did not finish, so \
         the registry key holds none; anchor it again from an elevated prompt: {REANCHOR}"
    )
}

/// The way back for a device whose anchor the service does not use.
#[cfg_attr(not(windows), allow(dead_code))]
const REANCHOR: &str =
    "roomlerd anchor create --server <origin> --token <token> --device <device id> --force";

/// `roomlerd anchor …`. Every action but `status` needs an elevated prompt;
/// `status` does too, in practice, because the key is SYSTEM and
/// Administrators only.
pub async fn anchor_cli(action: AnchorAction) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        win::anchor_cli(action).await
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        anyhow::bail!(
            "only a Windows device is anchored: a Linux or macOS daemon already runs commands as \
             root"
        )
    }
}

#[cfg(windows)]
mod win {
    //! Windows: the doorbell pipe, elevation, and the `roomlerd anchor` verbs.

    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::Arc;

    use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
    use tokio::sync::Mutex;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_BUSY, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_FILE_OBJECT,
        SE_KERNEL_OBJECT, SE_OBJECT_TYPE,
    };
    use windows_sys::Win32::Security::{
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };

    use super::{Anchor, AnchorAction, DoorbellReply, DoorbellRequest, RingLimiter};

    /// The doorbell. SYSTEM owns it (the worker checks), and makes every
    /// instance. Administrators and interactive users may read it and write
    /// data to it (`0x12008b`), and nothing more: not
    /// `FILE_CREATE_PIPE_INSTANCE`, with which a user could add an instance
    /// of their own and take the next worker's connection. Below Medium
    /// integrity nothing may write to it.
    const PIPE_SDDL: &str =
        "O:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;BA)(A;;0x12008b;;;IU)S:(ML;;NW;;;ME)";

    /// A security descriptor from SDDL, and the `SECURITY_ATTRIBUTES` that
    /// hand it to a directory or a pipe instance. Freed on drop.
    pub(super) struct Sddl {
        sa: SECURITY_ATTRIBUTES,
        pub(super) psd: PSECURITY_DESCRIPTOR,
    }

    // SAFETY: a LocalAlloc'd buffer with no thread affinity; the accept loop
    // holds one across `.await`.
    unsafe impl Send for Sddl {}

    impl Sddl {
        pub(super) fn new(sddl: &str) -> std::io::Result<Self> {
            let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string; `psd` receives a LocalAlloc'd
            // descriptor, freed in Drop; the size out-param is optional.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    1,
                    &mut psd,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                sa: SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: psd,
                    bInheritHandle: 0,
                },
                psd,
            })
        }

        pub(super) fn attributes(&mut self) -> *mut SECURITY_ATTRIBUTES {
            &raw mut self.sa
        }
    }

    impl Drop for Sddl {
        fn drop(&mut self) {
            // SAFETY: the one descriptor ConvertStringSecurityDescriptor… made.
            unsafe { LocalFree(self.psd as _) };
        }
    }

    pub(super) fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn is_well_known(sid: PSID, kind: i32) -> bool {
        // SAFETY: `sid` points into a descriptor that outlives the call.
        !sid.is_null() && unsafe { IsWellKnownSid(sid, kind) } != 0
    }

    /// Is this process elevated (or SYSTEM)? Only such a process may write
    /// the anchor, and saying so up front beats an access-denied halfway.
    fn process_is_elevated() -> bool {
        crate::win_identity::process_is_elevated()
    }

    /// Is the doorbell's server end owned by SYSTEM? A standard user cannot
    /// make an object SYSTEM owns, so a pipe someone squatted fails this.
    fn pipe_owned_by_system(handle: HANDLE) -> Result<bool, String> {
        let kinds: [SE_OBJECT_TYPE; 2] = [SE_FILE_OBJECT, SE_KERNEL_OBJECT];
        let mut last = 0u32;
        for kind in kinds {
            let mut owner: PSID = std::ptr::null_mut();
            let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: a live pipe handle opened with READ_CONTROL (inside
            // GENERIC_READ); `owner` points into `psd`, freed below.
            let rc = unsafe {
                GetSecurityInfo(
                    handle,
                    kind,
                    OWNER_SECURITY_INFORMATION,
                    &mut owner,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut psd,
                )
            };
            if rc == 0 {
                let system = is_well_known(owner, WinLocalSystemSid);
                // SAFETY: the descriptor GetSecurityInfo allocated.
                unsafe { LocalFree(psd as _) };
                return Ok(system);
            }
            last = rc;
        }
        Err(format!(
            "reading the doorbell's owner: {}",
            std::io::Error::from_raw_os_error(last as i32)
        ))
    }

    /// Open the doorbell with exactly the access its DACL grants, at the
    /// identification level (the service never acts as the worker), and
    /// refuse it unless SYSTEM owns it. `Ok(None)` = every instance is busy.
    fn open_doorbell() -> Result<Option<NamedPipeClient>, String> {
        open_system_pipe(super::PIPE_NAME, "doorbell")
    }

    /// Open one of the SYSTEM service's pipes (`what` names it in errors) the
    /// way [`open_doorbell`] opens the doorbell: the access its DACL grants,
    /// identification level, and SYSTEM must own it, so a pipe a user squatted
    /// is refused. FR-105's SSH pipe is opened the same way.
    pub(crate) fn open_system_pipe(
        pipe: &str,
        what: &str,
    ) -> Result<Option<NamedPipeClient>, String> {
        let name = wide(Path::new(pipe));
        // SAFETY: a NUL-terminated name; the handle goes to tokio or is
        // closed.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | FILE_WRITE_DATA,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
                return Ok(None);
            }
            return Err(format!("no SYSTEM service {what}: {e}"));
        }
        match pipe_owned_by_system(handle) {
            Ok(true) => {}
            Ok(false) => {
                // SAFETY: ours, closed once.
                unsafe { CloseHandle(handle) };
                return Err(format!(
                    "the {what} pipe is not owned by SYSTEM: refusing it (another process \
                     created it first?)"
                ));
            }
            Err(e) => {
                // SAFETY: ours, closed once.
                unsafe { CloseHandle(handle) };
                return Err(e);
            }
        }
        // SAFETY: a pipe handle opened overlapped, owned by tokio from here.
        match unsafe { NamedPipeClient::from_raw_handle(handle as _) } {
            Ok(c) => Ok(Some(c)),
            Err(e) => {
                // SAFETY: tokio did not take it; closed once.
                unsafe { CloseHandle(handle) };
                Err(format!("the {what}: {e}"))
            }
        }
    }

    /// One request to the service, and its answer. Every instance busy is
    /// retried briefly: the service makes the next one as soon as it takes
    /// a connection.
    pub async fn ask(
        req: &DoorbellRequest,
        wait: std::time::Duration,
    ) -> Result<DoorbellReply, String> {
        for _ in 0..20 {
            if let Some(pipe) = open_doorbell()? {
                return super::exchange(pipe, req, wait).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Err("the SYSTEM service's doorbell stayed busy".into())
    }

    fn server_instance(first: bool) -> std::io::Result<NamedPipeServer> {
        pipe_instance(super::PIPE_NAME, first)
    }

    /// One server instance of a SYSTEM service pipe, with the doorbell's
    /// DACL ([`PIPE_SDDL`]): SYSTEM owns it, Administrators and interactive
    /// users may read and write data, and nobody else may add an instance.
    /// `first` refuses a name something else already holds. FR-105's SSH pipe
    /// is made the same way.
    pub(crate) fn pipe_instance(name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
        let mut sd = Sddl::new(PIPE_SDDL)?;
        // SAFETY: the attributes live in `sd` until the call returns; the
        // system copies the descriptor into the instance.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, sd.attributes().cast())
        }
    }

    /// Serve the doorbell until an instance cannot be made.
    pub async fn serve(limiter: Arc<Mutex<RingLimiter>>) -> Result<(), String> {
        // `first_pipe_instance`: if anything else holds the name, fail rather
        // than join it.
        let mut server = server_instance(true).map_err(|e| format!("the doorbell pipe: {e}"))?;
        tracing::info!(pipe = super::PIPE_NAME, "exec-service: the doorbell is up");
        let slots = super::svc::connection_slots();
        loop {
            if let Err(e) = server.connect().await {
                // One peer's failed connection (it hung up first) must not
                // take the doorbell down for everyone: replace the instance.
                tracing::debug!(%e, "exec-service: a doorbell connection failed");
                server = server_instance(false).map_err(|e| format!("the doorbell pipe: {e}"))?;
                continue;
            }
            let connected = server;
            server = server_instance(false).map_err(|e| format!("the doorbell pipe: {e}"))?;
            let permit = Arc::clone(&slots)
                .acquire_owned()
                .await
                .map_err(|e| e.to_string())?;
            let limiter = Arc::clone(&limiter);
            tokio::spawn(async move {
                super::serve_connection(connected, |req| super::svc::handle(req, limiter)).await;
                drop(permit);
            });
        }
    }

    /// A ceiling as `anchor status` and `anchor ssh` say it.
    fn ssh_words(ceiling: roomler_ai_remote_control::models::SshServiceCeiling) -> &'static str {
        use roomler_ai_remote_control::models::SshServiceCeiling;
        match ceiling {
            SshServiceCeiling::Off => "OFF",
            SshServiceCeiling::ConsoleUser => "ON, as the signed-in user only",
            SshServiceCeiling::System => "ON, as SYSTEM or the signed-in user",
        }
    }

    fn require_elevated() -> anyhow::Result<()> {
        if !process_is_elevated() {
            anyhow::bail!(
                "run this from an elevated prompt (Run as administrator): the anchor is \
                 Administrators-only"
            );
        }
        Ok(())
    }

    pub async fn anchor_cli(action: AnchorAction) -> anyhow::Result<()> {
        match action {
            AnchorAction::Create {
                server,
                token,
                device,
                force,
                exec_enabled,
                ssh,
            } => create(&server, &token, &device, force, exec_enabled, ssh).await,
            AnchorAction::Status => status(),
            AnchorAction::Ssh { ceiling } => {
                require_elevated()?;
                let mut anchor = super::load_anchor()
                    .map_err(anyhow::Error::msg)?
                    .ok_or_else(|| anyhow::anyhow!("this device is not anchored"))?;
                anchor.ssh = ceiling;
                // The key before the ceiling: a service that reads the new
                // ceiling must find a key to publish with it.
                #[cfg(feature = "ssh-server")]
                if ceiling != roomler_ai_remote_control::models::SshServiceCeiling::Off {
                    super::ensure_host_key().map_err(anyhow::Error::msg)?;
                }
                super::store::store_anchor(&anchor).map_err(anyhow::Error::msg)?;
                println!(
                    "SSH through the SYSTEM service is now {} on this device.\n\
                     The service publishes it to the server within a minute; nothing needs \
                     a restart.",
                    ssh_words(ceiling)
                );
                #[cfg(not(feature = "ssh-server"))]
                println!("Note: this build of roomlerd serves no SSH, so nothing uses it yet.");
                Ok(())
            }
            AnchorAction::Exec { on } => {
                require_elevated()?;
                let mut anchor = super::load_anchor()
                    .map_err(anyhow::Error::msg)?
                    .ok_or_else(|| anyhow::anyhow!("this device is not anchored"))?;
                anchor.exec_enabled = on;
                super::store::store_anchor(&anchor).map_err(anyhow::Error::msg)?;
                println!(
                    "Remote execution through the SYSTEM service is now {} on this device.",
                    if on { "ON" } else { "OFF" }
                );
                Ok(())
            }
            AnchorAction::Remove => {
                require_elevated()?;
                if !super::store::remove().map_err(anyhow::Error::msg)? {
                    println!("This device was not anchored.");
                    return Ok(());
                }
                println!(
                    "The anchor is gone from this machine: commands go to the worker again \
                     (within a heartbeat), or are refused where the org requires SYSTEM.\n\
                     The server still records the anchor until an administrator removes it \
                     from the device's page."
                );
                Ok(())
            }
        }
    }

    async fn create(
        server: &str,
        token: &str,
        device: &str,
        force: bool,
        exec_enabled: bool,
        ssh: Option<roomler_ai_remote_control::models::SshServiceCeiling>,
    ) -> anyhow::Result<()> {
        require_elevated()?;
        let server = super::origin_ok(server).map_err(anyhow::Error::msg)?;
        let device = device.trim();
        if !super::valid_object_id(device) {
            anyhow::bail!(
                "--device takes the device's id from its page in the dashboard (24 hex digits)"
            );
        }
        let host = std::env::var("COMPUTERNAME").unwrap_or_default();
        #[derive(serde::Deserialize)]
        struct Anchored {
            agent_id: String,
            tenant_id: String,
            name: String,
            service_token: String,
        }
        let resp = reqwest::Client::builder()
            .user_agent(concat!("roomlerd-anchor/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(30))
            .build()?
            .post(format!("{server}/api/agent/anchor"))
            .json(&serde_json::json!({
                "enrollment_token": token,
                "agent_id": device,
                "host_name": host,
                "force": force,
            }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("the server refused the anchor (HTTP {status}): {body}");
        }
        let anchored: Anchored = resp.json().await?;
        if anchored.agent_id != device {
            anyhow::bail!("the server anchored a different device than asked; nothing written");
        }
        let replaced = super::load_anchor().ok().flatten();
        // FR-105 — an administrator re-anchoring the SAME device (a fresh
        // credential, a re-run wizard) keeps the SSH ceiling an administrator
        // chose for it; any other device starts off.
        let ssh = ssh.unwrap_or_else(|| {
            replaced
                .as_ref()
                .filter(|old| old.agent_id == anchored.agent_id)
                .map(|old| old.ssh)
                .unwrap_or_default()
        });
        // The host key, when `ssh` is above off, is made by `anchor_created`
        // below, after the copy's marker and before the anchor.
        let anchor = Anchor {
            version: super::ANCHOR_VERSION,
            server: server.clone(),
            tenant_id: anchored.tenant_id,
            agent_id: anchored.agent_id,
            device_name: anchored.name,
            service_token: anchored.service_token,
            exec_enabled,
            anchored_at: chrono::Utc::now().to_rfc3339(),
            ssh,
            extra: Default::default(),
        };
        super::store::anchor_created(&anchor).map_err(anyhow::Error::msg)?;
        if let Some(old) = replaced {
            println!(
                "Replaced the anchor for device {} ({}).",
                old.device_name, old.agent_id
            );
        }
        println!(
            "Anchored device {} ({}) at {server}.\n\
             Remote execution through the SYSTEM service: {}.\n\
             The worker offers it to the server within a minute; nothing needs a restart.",
            anchor.device_name,
            anchor.agent_id,
            if exec_enabled {
                "ON"
            } else {
                "OFF (`roomlerd anchor exec on`)"
            },
        );
        Ok(())
    }

    fn status() -> anyhow::Result<()> {
        match super::load_anchor() {
            Ok(Some(a)) => {
                let expires = super::token_expiry(&a.service_token)
                    .and_then(|exp| chrono::DateTime::from_timestamp(exp, 0))
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "unknown".into());
                println!(
                    "Anchored: device {} ({})\n  server:      {}\n  org:         {}\n  \
                     exec:        {}\n  ssh:         {}\n  anchored at: {}\n  credential:  \
                     renews itself; current one expires {expires}",
                    a.device_name,
                    a.agent_id,
                    a.server,
                    a.tenant_id,
                    if a.exec_enabled { "on" } else { "off" },
                    ssh_words(a.ssh),
                    a.anchored_at,
                );
                // FR-105 — the key a caller pins on the service's port.
                #[cfg(feature = "ssh-server")]
                if let Ok(Some(pem)) = super::load_host_key()
                    && let Some(fp) = crate::ssh_service::fingerprint_of(&pem)
                {
                    println!("  ssh host key: {fp}");
                }
                Ok(())
            }
            Ok(None) => {
                println!("This device is not anchored for SYSTEM exec.");
                // #3737 — and why, when the upgrade's copy refused one or did
                // not finish.
                if let Some(problem) = super::store::copy_problem() {
                    println!("Note: {problem}");
                }
                Ok(())
            }
            Err(e) if !process_is_elevated() => anyhow::bail!(
                "could not read the anchor ({e}); it is SYSTEM and Administrators only, so run \
                 this elevated"
            ),
            Err(e) => anyhow::bail!("the anchor here cannot be trusted: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kill_switch_is_an_explicit_off() {
        for off in ["0", "false", "OFF", " no "] {
            assert!(disabled_by(Some(off)), "{off}");
        }
        for on in [None, Some(""), Some("1"), Some("true"), Some("maybe")] {
            assert!(!disabled_by(on), "{on:?}");
        }
    }

    #[test]
    fn only_an_object_id_reaches_a_url() {
        assert!(valid_object_id("6ace07367d06cf41e19e54b0"));
        for bad in [
            "",
            "6ace07367d06cf41e19e54b",
            "6ace07367d06cf41e19e54b00",
            "../../api/agent/anchor0000",
            "6ace07367d06cf41e19e54g0",
        ] {
            assert!(!valid_object_id(bad), "{bad}");
        }
    }

    /// The claim's answer is the command SYSTEM runs, so its origin must be
    /// authenticated: https, or a loopback test server.
    #[test]
    fn the_service_talks_https_only() {
        assert_eq!(
            origin_ok("https://roomler.ai/").unwrap(),
            "https://roomler.ai"
        );
        assert!(origin_ok("http://127.0.0.1:5001").is_ok());
        assert!(origin_ok("http://localhost:3000").is_ok());
        assert!(origin_ok("http://[::1]:3000").is_ok());
        assert!(origin_ok("http://roomler.ai").is_err());
        assert!(origin_ok("http://10.0.0.5").is_err());
        assert!(origin_ok("ftp://roomler.ai").is_err());
        assert!(origin_ok("https://roomler.ai/?x=1").is_err());
        assert!(origin_ok("roomler.ai").is_err());
    }

    fn anchor() -> Anchor {
        Anchor {
            version: 1,
            server: "https://roomler.ai".into(),
            tenant_id: "69a1dbbad2000f26adc875ce".into(),
            agent_id: "6ace07367d06cf41e19e54b0".into(),
            device_name: "HOST".into(),
            service_token: "test-only-service-credential-not-a-jwt".into(),
            exec_enabled: true,
            anchored_at: "2026-10-13T12:00:00Z".into(),
            ssh: Default::default(),
            extra: Default::default(),
        }
    }

    #[test]
    fn an_anchor_never_prints_its_credential() {
        let shown = format!("{:?}", anchor());
        assert!(!shown.contains("test-only-service-credential"), "{shown}");
        assert!(shown.contains("[redacted]"));
    }

    #[test]
    fn an_anchor_is_validated_whole() {
        assert!(anchor().validate().is_ok());
        let mut a = anchor();
        a.server = "http://roomler.ai".into();
        assert!(a.validate().is_err(), "plain http");
        let mut a = anchor();
        a.agent_id = "nope".into();
        assert!(a.validate().is_err(), "a malformed device");
        let mut a = anchor();
        a.version = 2;
        assert!(a.validate().is_err(), "a newer schema");
        let mut a = anchor();
        a.service_token = " ".into();
        assert!(a.validate().is_err(), "no credential");
        let back: Anchor =
            serde_json::from_str(&serde_json::to_string(&anchor()).unwrap()).unwrap();
        assert_eq!(back, anchor());
    }

    /// The wire is what an older service and a newer worker (or the reverse)
    /// both read, so its spellings are locked.
    #[test]
    fn the_doorbell_wire_is_locked() {
        assert_eq!(
            serde_json::to_string(&DoorbellRequest::Health).unwrap(),
            r#"{"t":"health"}"#
        );
        assert_eq!(
            serde_json::to_string(&DoorbellRequest::Ring {
                request_id: "6ace07367d06cf41e19e54b0".into()
            })
            .unwrap(),
            r#"{"t":"ring","request_id":"6ace07367d06cf41e19e54b0"}"#
        );
        assert_eq!(
            serde_json::to_string(&DoorbellReply::Rang {
                claimed: true,
                error: None
            })
            .unwrap(),
            r#"{"t":"rang","claimed":true}"#
        );
        let health: DoorbellReply = serde_json::from_str(
            r#"{"t":"health","anchored":true,"agent_id":"6ace07367d06cf41e19e54b0","exec_enabled":true,"version":"0.4.133"}"#,
        )
        .unwrap();
        assert!(matches!(
            health,
            DoorbellReply::Health {
                anchored: true,
                problem: None,
                ..
            }
        ));
    }

    #[test]
    fn exec_system_is_added_and_removed_by_equality() {
        let mut rpc: Vec<String> = ["exec", "originate"].map(String::from).to_vec();
        apply_word(&mut rpc, true);
        apply_word(&mut rpc, true);
        assert_eq!(rpc, ["exec", "originate", "exec-system"]);
        apply_word(&mut rpc, false);
        assert_eq!(rpc, ["exec", "originate"], "`exec` stays");
    }

    #[test]
    fn a_token_renews_well_before_it_expires() {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"x","exp":2000000000}"#);
        let token = format!("eyJhbGciOiJIUzI1NiJ9.{payload}.sig");
        assert_eq!(token_expiry(&token), Some(2_000_000_000));
        assert_eq!(token_expiry("not-a-jwt"), None);
        let now = 2_000_000_000 - 200 * 24 * 60 * 60;
        assert!(!renewal_due(Some(2_000_000_000), now), "200 days left");
        assert!(
            renewal_due(Some(2_000_000_000), 2_000_000_000 - 60),
            "a minute left"
        );
        assert!(renewal_due(None, now), "unreadable: renew");
    }

    #[test]
    fn rings_are_rate_limited() {
        let t0 = std::time::Instant::now();
        let mut l = RingLimiter::new(t0);
        let allowed = (0..20).filter(|_| l.allow(t0)).count();
        assert_eq!(
            allowed,
            RingLimiter::BURST as usize,
            "a burst, then no more"
        );
        // Two seconds refill one ring at 30 a minute.
        assert!(l.allow(t0 + std::time::Duration::from_secs(2)));
        assert!(!l.allow(t0 + std::time::Duration::from_secs(2)));
    }

    /// An unknown identity is a refusal, never SYSTEM.
    #[test]
    fn an_unknown_run_as_is_refused() {
        assert_eq!(run_as_of("system").unwrap().1, "system");
        assert_eq!(run_as_of("console_user").unwrap().1, "console_user");
        assert!(run_as_of("named").is_err());
        assert!(run_as_of("").is_err());
    }

    /// One request, one reply, over any stream; garbage and an over-long
    /// line are answered or dropped, never acted on.
    #[tokio::test]
    async fn one_request_one_reply() {
        let (client, server) = tokio::io::duplex(8 * 1024);
        let served = tokio::spawn(serve_connection(server, |req| async move {
            match req {
                DoorbellRequest::Ring { request_id } => DoorbellReply::Rang {
                    claimed: request_id == "6ace07367d06cf41e19e54b0",
                    error: None,
                },
                _ => DoorbellReply::Refused { error: "no".into() },
            }
        }));
        let reply = exchange(
            client,
            &DoorbellRequest::Ring {
                request_id: "6ace07367d06cf41e19e54b0".into(),
            },
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(
            reply,
            DoorbellReply::Rang {
                claimed: true,
                error: None
            }
        );
        served.await.unwrap();

        // Not a request: refused, unread.
        let (mut client, server) = tokio::io::duplex(8 * 1024);
        let served = tokio::spawn(serve_connection(server, |_| async {
            never("a garbage line must never reach the handler")
        }));
        use tokio::io::AsyncWriteExt as _;
        client
            .write_all(b"{\"t\":\"exec\",\"command\":\"whoami\"}\n")
            .await
            .unwrap();
        let line = read_line(&mut client).await.unwrap();
        assert!(line.contains("refused"), "{line}");
        served.await.unwrap();

        // Longer than a line may be: dropped without an answer.
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let served = tokio::spawn(serve_connection(server, |_| async {
            never("an over-long line must never reach the handler")
        }));
        client.write_all(&vec![b'x'; MAX_LINE + 10]).await.unwrap();
        served.await.unwrap();
    }

    fn never(why: &str) -> DoorbellReply {
        panic!("{why}")
    }

    /// #4244 — the health answer carries the service's runs as a count and
    /// nothing else, and each mix of versions reads the other: a worker reads
    /// an older service's answer (no count) as `older`, and an older worker
    /// reads a newer answer as it always did.
    #[test]
    fn the_runs_count_reads_across_versions() {
        let newer = DoorbellReply::Health {
            anchored: true,
            agent_id: Some("6ace07367d06cf41e19e54b0".into()),
            exec_enabled: true,
            problem: None,
            version: "0.4.237".into(),
            ssh: None,
            exec_runs: Some(2),
        };
        let line = serde_json::to_string(&newer).unwrap();
        assert_eq!(
            line,
            r#"{"t":"health","anchored":true,"agent_id":"6ace07367d06cf41e19e54b0","exec_enabled":true,"version":"0.4.237","exec_runs":2}"#
        );
        assert_eq!(
            ServiceRuns::of(Ok(newer), 5),
            ServiceRuns::Answered(2),
            "the service's word stands over the worker's record"
        );

        // A service older than #4244 answers as 0.4.235 does: no count.
        let older: DoorbellReply = serde_json::from_str(
            r#"{"t":"health","anchored":true,"agent_id":"6ace07367d06cf41e19e54b0","exec_enabled":true,"version":"0.4.235"}"#,
        )
        .unwrap();
        let read = ServiceRuns::of(Ok(older), 1);
        assert_eq!(
            read,
            ServiceRuns::Unread {
                why: Unread::Older,
                handed: 1
            }
        );
        assert_eq!((read.counted(), read.word()), (1, "older"));

        // An older worker's reply type takes a newer answer as before.
        #[derive(Deserialize)]
        #[serde(tag = "t", rename_all = "snake_case")]
        enum BeforeTheCount {
            Health {
                anchored: bool,
                #[serde(default)]
                agent_id: Option<String>,
                #[serde(default)]
                exec_enabled: bool,
                version: String,
            },
        }
        let BeforeTheCount::Health {
            anchored,
            agent_id,
            exec_enabled,
            version,
        } = serde_json::from_str(&line).unwrap();
        assert!(anchored && exec_enabled);
        assert_eq!(agent_id.as_deref(), Some("6ace07367d06cf41e19e54b0"));
        assert_eq!(version, "0.4.237");

        // Anything but a health answer is no answer: counted from the record.
        for reply in [
            Err("the SYSTEM service did not answer within 5 s".to_string()),
            Ok(DoorbellReply::Refused {
                error: "not a doorbell request".into(),
            }),
            Ok(DoorbellReply::Rang {
                claimed: true,
                error: None,
            }),
        ] {
            let read = ServiceRuns::of(reply, 0);
            assert_eq!(
                read,
                ServiceRuns::Unread {
                    why: Unread::NoAnswer,
                    handed: 0
                }
            );
            assert_eq!((read.counted(), read.word()), (0, "no_answer"));
        }
    }

    /// #4244 — a run is counted until its guard drops, and never past
    /// [`HELD_AT_MOST`] after it began, whatever became of its guard: a run
    /// whose task never ends, or a worker's note of a run it handed over,
    /// which nothing ends.
    #[test]
    fn a_held_run_counts_until_it_ends_and_never_past_its_bound() {
        let runs = HeldRuns::default();
        let t0 = std::time::Instant::now();
        let first = runs.hold(t0);
        let stuck = runs.hold(t0);
        assert_eq!(runs.count_at(t0), 2);
        drop(first);
        assert_eq!(runs.count_at(t0), 1, "a dropped run is no longer counted");
        let just_before = t0 + HELD_AT_MOST - std::time::Duration::from_millis(1);
        assert_eq!(runs.count_at(just_before), 1);
        assert_eq!(
            runs.count_at(t0 + HELD_AT_MOST),
            0,
            "a run whose end never came is counted past its bound"
        );
        drop(stuck);
        assert_eq!(runs.reported_at(t0), 0, "a guard dropped after its bound");

        let t1 = t0 + HELD_AT_MOST;
        runs.note(t1);
        runs.note(t1);
        assert_eq!(runs.reported_at(t1 + HELD_AT_MOST / 2), 2);
        assert_eq!(
            runs.count_at(t1 + HELD_AT_MOST),
            0,
            "a note outlived its bound"
        );
    }

    /// #4244 — the bound covers a whole run the service holds, with a little
    /// to spare and not much more: the claim, the command at the Fleet RPC
    /// ceiling, and every try to post its result.
    #[cfg(windows)]
    #[test]
    fn held_at_most_covers_a_whole_run() {
        use std::time::Duration;
        let ceiling =
            Duration::from_millis(roomler_ai_remote_control::models::exec_limits::MAX_TIMEOUT_MS);
        let tries = svc::POST_BACKOFF_SECS.len() as u32;
        let backoff: u64 = svc::POST_BACKOFF_SECS.iter().sum();
        let whole =
            svc::CLAIM_TIMEOUT + ceiling + svc::POST_TIMEOUT * tries + Duration::from_secs(backoff);
        assert!(
            HELD_AT_MOST >= whole + Duration::from_secs(30),
            "{HELD_AT_MOST:?} leaves under 30 s for a tree kill past {whole:?}"
        );
        assert!(
            HELD_AT_MOST <= whole + Duration::from_secs(120),
            "{HELD_AT_MOST:?} is far past a whole run, {whole:?}"
        );
    }

    /// #4244 — the service holds a run past its command's end, until its
    /// result is posted: an update in that gap stops the service with the
    /// caller's answer unsent. The post goes to a loopback stand-in for the
    /// server, which takes the result and answers only when told. The engine's
    /// own count is this thread's, so no other test reads this command.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_run_is_held_until_its_result_is_posted() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let engine_runs = crate::power::new_activity_counter();
        crate::busy::EXEC_RUNS_HERE.with(|h| *h.borrow_mut() = Some(engine_runs));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (posting_tx, posting_rx) = tokio::sync::oneshot::channel::<()>();
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if conn.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let _ = posting_tx.send(());
            let _ = answer_rx.await;
            conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            // Read to the end, so closing never resets what the client sent.
            let mut rest = Vec::new();
            let _ = conn.read_to_end(&mut rest).await;
            String::from_utf8_lossy(&head).into_owned()
        });
        let mut anchor = anchor();
        anchor.server = format!("http://127.0.0.1:{port}");
        let claimed = Claimed {
            request_id: "6ace07367d06cf41e19e54b0".into(),
            shell: "cmd".into(),
            command: "exit 0".into(),
            timeout_ms: 60_000,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: "system".into(),
        };
        let runs = HeldRuns::default();
        let held = runs.hold(std::time::Instant::now());
        let task = tokio::spawn(svc::run_and_post(
            anchor,
            claimed,
            crate::exec::RunAs::Daemon,
            "system",
            held,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(120), posting_rx)
            .await
            .expect("the result was never posted")
            .unwrap();
        assert_eq!(
            runs.count_at(std::time::Instant::now()),
            1,
            "the run stopped counting before its result was posted"
        );
        answer_tx.send(()).unwrap();
        task.await.unwrap();
        crate::busy::EXEC_RUNS_HERE.with(|h| *h.borrow_mut() = None);
        assert_eq!(
            runs.count_at(std::time::Instant::now()),
            0,
            "the run is counted after its result was posted"
        );
        let head = server.await.unwrap();
        assert!(
            head.starts_with("POST /api/agent/service/rpc/6ace07367d06cf41e19e54b0/result?tid="),
            "{head}"
        );
    }

    /// FR-163 P2 — a caller's cancel that reaches the service after its claim
    /// and before its run stops the run: no process starts, and the result it
    /// posts says the caller cancelled it. The post goes to a loopback
    /// stand-in for the server, which answers at once.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_cancel_between_claim_and_run_stops_the_run() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if conn.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            conn.read_exact(&mut body).await.unwrap();
            conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&body).into_owned()
        });
        let request_id = "6ace07367d06cf41e19e54c1";
        let limiter = std::sync::Arc::new(tokio::sync::Mutex::new(RingLimiter::default()));
        let cancel = DoorbellRequest::Cancel {
            request_id: request_id.into(),
        };
        assert_eq!(
            svc::handle(cancel, limiter).await,
            DoorbellReply::Cancelled { found: false }
        );

        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("ran");
        let mut anchor = anchor();
        anchor.server = format!("http://127.0.0.1:{port}");
        // The mark is written where the command starts, by a relative name,
        // so the command line holds no quoted path and a run that starts
        // leaves the mark.
        let claimed = Claimed {
            request_id: request_id.into(),
            shell: "cmd".into(),
            command: "echo ran> ran".into(),
            timeout_ms: 60_000,
            max_output_bytes: 0,
            cwd: Some(dir.path().to_string_lossy().into_owned()),
            caller: "test".into(),
            run_as: "system".into(),
        };
        let runs = HeldRuns::default();
        let held = runs.hold(std::time::Instant::now());
        svc::run_and_post(anchor, claimed, crate::exec::RunAs::Daemon, "system", held).await;
        let posted = tokio::time::timeout(std::time::Duration::from_secs(60), server)
            .await
            .expect("the result was never posted")
            .unwrap();
        assert!(posted.contains("cancelled by the caller"), "{posted}");
        assert!(!mark.exists(), "the command never ran");
    }

    /// The one-time copy reads the anchor's first home through FR-94's
    /// reader, which takes a file only from a folder and a file owned by
    /// SYSTEM or Administrators that give no other account write. A folder an
    /// ordinary account made, holding a well-formed anchor, is refused: by its
    /// owner when this runs unelevated, by its inherited writable DACL when it
    /// runs elevated (Administrators then own it). Either way, never read.
    #[cfg(windows)]
    #[test]
    fn a_legacy_anchor_in_a_folder_a_user_made_is_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anchor.json");
        std::fs::write(&path, serde_json::to_string(&anchor()).unwrap()).unwrap();
        let err = legacy::read_at(dir.path(), "anchor.json").unwrap_err();
        assert!(err.contains("SYSTEM or Administrators"), "{err}");
        // And no folder or no file is not an error: nothing to trust.
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            legacy::read_at(&empty.path().join("nope"), "anchor.json"),
            Ok(None)
        ));
    }

    /// R3 — the one-time copy takes only the folder and the file exactly as
    /// `roomlerd anchor create` left them (every build wrote `O:BA` and a
    /// protected DACL of SYSTEM and Administrators alone), and only an anchor
    /// at an https origin: a loopback origin is a lab's.
    #[test]
    fn only_the_shape_anchor_create_leaves_is_copied() {
        use roomler_node_core::machine_tree::{
            ACE_ALLOW, ADMINISTRATORS, Ace, CONTAINER_INHERIT, FULL, INHERITED, OBJECT_INHERIT,
            READ_EXECUTE, SYSTEM, Sd,
        };
        const USERS: &str = "S-1-5-32-545";
        let ace = |flags: u8, mask: u32, sid: &str| Ace {
            kind: ACE_ALLOW,
            flags,
            mask,
            sid: sid.into(),
        };
        let oici = OBJECT_INHERIT | CONTAINER_INHERIT;
        let folder = Sd {
            owner: ADMINISTRATORS.into(),
            protected: true,
            dacl: Some(vec![
                ace(oici, FULL, SYSTEM),
                ace(oici, FULL, ADMINISTRATORS),
            ]),
        };
        let file = Sd {
            owner: ADMINISTRATORS.into(),
            protected: true,
            dacl: Some(vec![ace(0, FULL, SYSTEM), ace(0, FULL, ADMINISTRATORS)]),
        };
        let with = |sd: &Sd, change: &dyn Fn(&mut Sd)| {
            let mut sd = sd.clone();
            change(&mut sd);
            sd
        };
        assert!(legacy_shape_ok(&folder, &file), "what anchor create leaves");
        assert!(
            legacy_shape_ok(
                &with(&folder, &|s| s.dacl.as_mut().unwrap().reverse()),
                &file
            ),
            "the same two entries in the other order"
        );
        let refused: [(&str, Sd, Sd); 11] = [
            (
                "a folder SYSTEM owns",
                with(&folder, &|s| s.owner = SYSTEM.into()),
                file.clone(),
            ),
            (
                "a file SYSTEM owns",
                folder.clone(),
                with(&file, &|s| s.owner = SYSTEM.into()),
            ),
            (
                "a third entry on the folder",
                with(&folder, &|s| {
                    s.dacl
                        .as_mut()
                        .unwrap()
                        .push(ace(oici, READ_EXECUTE, USERS))
                }),
                file.clone(),
            ),
            (
                "a third entry on the file",
                folder.clone(),
                with(&file, &|s| {
                    s.dacl.as_mut().unwrap().push(ace(0, READ_EXECUTE, USERS))
                }),
            ),
            (
                "a folder that inherits",
                with(&folder, &|s| s.protected = false),
                file.clone(),
            ),
            (
                "a file that inherits",
                folder.clone(),
                with(&file, &|s| s.protected = false),
            ),
            (
                "the file with the folder's inheritance flags",
                folder.clone(),
                with(&file, &|s| {
                    s.dacl = Some(vec![
                        ace(oici, FULL, SYSTEM),
                        ace(oici, FULL, ADMINISTRATORS),
                    ])
                }),
            ),
            (
                "a folder that hands nothing down",
                with(&folder, &|s| {
                    s.dacl = Some(vec![ace(0, FULL, SYSTEM), ace(0, FULL, ADMINISTRATORS)])
                }),
                file.clone(),
            ),
            (
                "inherited entries",
                folder.clone(),
                with(&file, &|s| {
                    s.dacl = Some(vec![
                        ace(INHERITED, FULL, SYSTEM),
                        ace(INHERITED, FULL, ADMINISTRATORS),
                    ])
                }),
            ),
            (
                "Administrators with less than full control",
                folder.clone(),
                with(&file, &|s| s.dacl.as_mut().unwrap()[1].mask = READ_EXECUTE),
            ),
            (
                "a NULL DACL",
                folder.clone(),
                with(&file, &|s| s.dacl = None),
            ),
        ];
        for (case, folder, file) in &refused {
            assert!(!legacy_shape_ok(folder, file), "{case}");
        }
        assert_eq!(copyable(&anchor()), Ok(()));
        for origin in [
            "http://127.0.0.1:5001",
            "http://localhost:3000",
            "http://[::1]:3000",
        ] {
            let mut a = anchor();
            a.server = origin.into();
            assert!(copyable(&a).is_err(), "{origin}");
        }
        let mut a = anchor();
        a.agent_id = "nope".into();
        assert!(copyable(&a).is_err(), "a malformed anchor");
    }

    /// No origin on this machine is copied, over https or not: a loopback
    /// name or address, a name below `.localhost`, an IPv4 loopback address
    /// written as IPv6, or an unspecified address.
    #[test]
    fn no_origin_on_this_machine_is_copyable() {
        for origin in [
            "https://localhost",
            "https://localhost:8443",
            "https://LOCALHOST.",
            "https://app.localhost",
            "https://127.0.0.1:5001",
            "https://127.1",
            "https://[::1]:3000",
            "https://[::ffff:127.0.0.1]",
            "https://0.0.0.0",
            "https://[::]",
        ] {
            let mut a = anchor();
            a.server = origin.into();
            assert!(copyable(&a).is_err(), "{origin}");
        }
        assert_eq!(copyable(&anchor()), Ok(()));
    }

    /// R4-R9 — where the anchor lives on a machine, each case in a child
    /// process of this test binary. A case names its own stand-ins for the
    /// machine's `%ProgramData%` (#3702's `program_data_is`) and for
    /// `HKLM\SOFTWARE` (an HKCU key the parent makes before and removes
    /// after, with `Roomler` below it), which are process-wide. Only an
    /// elevated token sets Administrators as an owner, so a case says so and
    /// stops unelevated, and fails in CI's elevated lane.
    #[cfg(windows)]
    mod on_the_machine {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use roomler_node_core::machine_key::test_support as keys;
        use roomler_node_core::machine_key::{Hive, KeyPath};
        use roomler_node_core::machine_tree::ADMINISTRATORS;
        use roomler_node_core::machine_tree::test_support::{
            aces, between_check_and_use, elevated_or_skip, junction, me, owner, program_data,
            protected, set_dacl,
        };

        use super::super::{Anchor, legacy, load_anchor, load_host_key, store};
        use super::anchor;

        const ROOT: &str = "ROOMLERD_TEST_EXEC_ANCHOR_ROOT";
        const KEY: &str = "ROOMLERD_TEST_EXEC_ANCHOR_KEY";
        const CHECKED: &str = "exec-anchor case: checked";
        /// What the writer makes.
        const SEALED: &str = "O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)";
        /// The sealed key with Users' full control added, as an administrator
        /// troubleshooting it might leave it.
        const LOOSE: &str = "O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KA;;;BU)";
        /// `HKLM\SOFTWARE`'s own entries, protected here: what a parent made
        /// below its stand-in inherits.
        const SOFTWARE: &str = "O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;BU)(A;CIIO;KA;;;CO)";
        /// Where every case's stand-in keys live, below the person's own hive.
        const SCRATCH: &str = r"Software\RoomlerTest";
        const HOST_KEY: &str = "test-only host key, not a key";
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        /// Removes the case's stand-in keys whatever the child did, and the
        /// scratch key above them when no other case still uses it.
        struct Cleanup(String);

        impl Drop for Cleanup {
            fn drop(&mut self) {
                keys::remove_tree(Hive::CurrentUser, &self.0);
                keys::remove_if_empty(Hive::CurrentUser, SCRATCH);
            }
        }

        /// The parent's half: an elevated token, a stand-in `%ProgramData%`
        /// whose machine folder inherits what `%ProgramData%` hands Users (an
        /// attended host's), and a stand-in for `HKLM\SOFTWARE\Roomler` as a
        /// machine has it; then the case `name` in a child, which must say it
        /// ran.
        fn run(name: &str, case: &str) {
            run_case(name, case, Some(keys::PARENT_SDDL), None);
        }

        /// [`run`], with the parent stand-in made with `parent_sddl` (`None`:
        /// not made, so the writer makes it below the stand-in for
        /// `HKLM\SOFTWARE`), and the copy's switch set to `switch` in the
        /// child (`None`: not set).
        fn run_case(name: &str, case: &str, parent_sddl: Option<&str>, switch: Option<&str>) {
            if !elevated_or_skip(case) {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let program_data = program_data(root.path());
            std::fs::create_dir_all(program_data.join("roomler").join("roomler")).unwrap();
            keys::ensure(Hive::CurrentUser, SCRATCH);
            let sub = format!(
                r"{SCRATCH}\exec-anchor-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            keys::make(Hive::CurrentUser, &sub, SOFTWARE);
            let _cleanup = Cleanup(sub.clone());
            if let Some(sddl) = parent_sddl {
                keys::make(Hive::CurrentUser, &format!(r"{sub}\Roomler"), sddl);
            }
            let module = module_path!();
            let test = format!(
                "{}::{name}",
                module.split_once("::").map_or(module, |(_, rest)| rest)
            );
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(ROOT, root.path())
                .env(KEY, &sub)
                .env_remove(super::super::COPY_SWITCH_ENV);
            if let Some(value) = switch {
                child.env(super::super::COPY_SWITCH_ENV, value);
            }
            let out = child.output().unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{said}");
            assert!(said.contains(CHECKED), "the child ran the case: {said}");
        }

        /// The child's half: both stand-ins, before anything names the machine
        /// tree or the key. `None` in the parent.
        fn child() -> Option<KeyPath> {
            let root = PathBuf::from(std::env::var_os(ROOT)?);
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            crate::exec_service::test_fixture::anchor_key_is(
                Hive::CurrentUser,
                &format!(r"{}\Roomler", software()),
            );
            Some(crate::exec_service::test_fixture::key())
        }

        /// In a case: the stand-in for `HKLM\SOFTWARE`, which holds the parent
        /// stand-in and whatever else the case makes.
        fn software() -> String {
            std::env::var(KEY).expect("the stand-in key")
        }

        /// In a case: a folder beside the stand-in `%ProgramData%`, which
        /// nothing roomlerd names.
        fn elsewhere() -> PathBuf {
            PathBuf::from(std::env::var_os(ROOT).expect("in a case")).join("elsewhere")
        }

        fn sub(key: &KeyPath) -> String {
            format!("{}\\{}", key.parent, key.name)
        }

        /// From here on what this process makes is owned by its own account,
        /// as with the "Default owner for objects created by members of the
        /// Administrators group: Object creator" policy, not by
        /// Administrators.
        fn objects_owned_by_this_account() {
            use windows_sys::Win32::Security::{
                SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
                TokenOwner, TokenUser,
            };
            let token = crate::win_token::own_token(TOKEN_QUERY | TOKEN_ADJUST_DEFAULT)
                .expect("this process's token");
            let user = crate::win_token::token_info(token.raw(), TokenUser).expect("its user");
            // SAFETY: a TOKEN_USER whose SID lives in `user`, alive across the
            // call below.
            let owner = TOKEN_OWNER {
                Owner: unsafe { (*(user.as_ptr() as *const TOKEN_USER)).User.Sid },
            };
            // SAFETY: `owner` and the SID it names outlive the call.
            let ok = unsafe {
                SetTokenInformation(
                    token.raw(),
                    TokenOwner,
                    (&raw const owner).cast(),
                    std::mem::size_of::<TOKEN_OWNER>() as u32,
                )
            };
            assert_ne!(
                ok, 0,
                "this account as the owner of what this process makes"
            );
        }

        /// The key is the one the writer makes: Administrators', SYSTEM and
        /// Administrators alone, not inheriting.
        fn sealed_here(key: &KeyPath) -> Result<(), String> {
            let sddl = keys::sddl(Hive::CurrentUser, &sub(key));
            let mut got = aces(&sddl);
            got.sort();
            if owner(&sddl) == "BA" && protected(&sddl) && got == ["A;CI;KA;;;BA", "A;CI;KA;;;SY"] {
                Ok(())
            } else {
                Err(sddl)
            }
        }

        /// An anchor where every build before this one kept it, as they wrote
        /// it: a sealed `exec-service` folder and file in the machine folder.
        fn write_legacy(anchor: &Anchor) {
            let text = serde_json::to_string_pretty(anchor).unwrap();
            legacy::write("anchor.json", text.as_bytes()).expect("the legacy writer");
        }

        /// R4 — once the first start of this build has run, a well-formed,
        /// sealed anchor file in an open machine folder is not read: the
        /// anchor comes from the key alone, and the key holds none.
        #[test]
        fn an_anchor_in_the_machine_folder_is_not_read_after_the_copy_ran() {
            let Some(key) = child() else {
                return run(
                    "an_anchor_in_the_machine_folder_is_not_read_after_the_copy_ran",
                    "R4: an anchor file after the first start",
                );
            };
            write_legacy(&anchor());
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            keys::put(
                &key,
                "LegacyCopy",
                r#"{"at":"2026-11-12T00:00:00Z","outcome":"none"}"#,
            );
            assert_eq!(load_anchor(), Ok(None), "the file is not read");
            println!("{CHECKED}");
        }

        /// R5 — the first start leaves its marker, and nothing that appears in
        /// the machine folder after it is copied at a later start.
        #[test]
        fn nothing_put_in_the_machine_folder_after_the_first_start_is_ever_copied() {
            let Some(key) = child() else {
                return run(
                    "nothing_put_in_the_machine_folder_after_the_first_start_is_ever_copied",
                    "R5: an anchor file that appears after the first start",
                );
            };
            store::copy_legacy_once();
            let marker = keys::get(&key, "LegacyCopy").expect("the first start leaves its marker");
            assert!(marker.contains(r#""outcome":"none""#), "{marker}");
            write_legacy(&anchor());
            store::copy_legacy_once();
            assert!(
                !keys::names(&key).iter().any(|n| n == "Anchor"),
                "nothing is copied at a later start: {:?}",
                keys::names(&key)
            );
            assert_eq!(load_anchor(), Ok(None));
            println!("{CHECKED}");
        }

        /// R6 (control) — `anchor create` writes the anchor to the sealed key,
        /// which the service reads it from, leaves the copy's marker, and
        /// deletes what an earlier build kept in the machine folder.
        #[test]
        fn a_created_anchor_loads_from_the_key_and_leaves_no_file() {
            let Some(key) = child() else {
                return run(
                    "a_created_anchor_loads_from_the_key_and_leaves_no_file",
                    "R6: a created anchor",
                );
            };
            let mut earlier = anchor();
            earlier.device_name = "EARLIER".into();
            write_legacy(&earlier);
            legacy::write(legacy::HOST_KEY_FILE, HOST_KEY.as_bytes()).unwrap();
            let a = anchor();
            store::anchor_created(&a).unwrap();
            assert_eq!(load_anchor(), Ok(Some(a)), "it loads");
            assert!(
                !legacy::anchor_path().exists(),
                "no anchor file is left in the machine folder"
            );
            assert!(
                !legacy::host_key_path().exists(),
                "no host key file is left in the machine folder"
            );
            assert_eq!(sealed_here(&key), Ok(()));
            let marker = keys::get(&key, "LegacyCopy").expect("the copy's marker");
            assert!(marker.contains(r#""outcome":"none""#), "{marker}");
            println!("{CHECKED}");
        }

        /// R7 (control) — an upgrade copies an anchor in the exact shape every
        /// build wrote, whole, with its host key, once, and leaves the file
        /// for a rollback.
        #[test]
        fn an_upgrade_copies_a_real_anchor_once_and_keeps_the_file() {
            let Some(key) = child() else {
                return run(
                    "an_upgrade_copies_a_real_anchor_once_and_keeps_the_file",
                    "R7: an upgrade with an anchor",
                );
            };
            let mut a = anchor();
            a.extra.insert(
                "written_by_a_newer_build".into(),
                serde_json::json!({ "kept": true }),
            );
            write_legacy(&a);
            legacy::write(legacy::HOST_KEY_FILE, HOST_KEY.as_bytes()).unwrap();
            store::copy_legacy_once();
            let copied: Anchor =
                serde_json::from_str(&keys::get(&key, "Anchor").expect("the anchor was copied"))
                    .unwrap();
            assert_eq!(copied, a, "the whole anchor, a newer build's keys included");
            assert_eq!(
                keys::get(&key, "SshHostKey").as_deref(),
                Some(HOST_KEY),
                "the host key with it"
            );
            let marker: serde_json::Value =
                serde_json::from_str(&keys::get(&key, "LegacyCopy").expect("the marker")).unwrap();
            assert_eq!(marker["outcome"], "copied", "{marker}");
            assert_eq!(marker["agent_id"], a.agent_id.as_str(), "{marker}");
            assert_eq!(marker["anchored_at"], a.anchored_at.as_str(), "{marker}");
            assert!(
                legacy::anchor_path().exists(),
                "the file stays, for a rollback"
            );
            assert_eq!(load_anchor(), Ok(Some(a.clone())));
            assert_eq!(sealed_here(&key), Ok(()));
            let mut later = a.clone();
            later.device_name = "LATER".into();
            write_legacy(&later);
            store::copy_legacy_once();
            assert_eq!(
                load_anchor(),
                Ok(Some(a)),
                "a later start copies nothing, whatever the file says now"
            );
            println!("{CHECKED}");
        }

        /// R8 — a key that fails the check (one more entry, for Users' read)
        /// is made again before an administrator's write: the sealed owner
        /// and DACL, and nothing it held before.
        #[test]
        fn a_key_that_fails_the_verdict_is_taken_over_and_emptied() {
            let Some(key) = child() else {
                return run(
                    "a_key_that_fails_the_verdict_is_taken_over_and_emptied",
                    "R8: a key that fails the check",
                );
            };
            keys::make(
                Hive::CurrentUser,
                &sub(&key),
                "O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;0x1;;;BU)",
            );
            keys::put(&key, "SshHostKey", "a value roomlerd never wrote");
            let refused = load_anchor().expect_err("the reader refuses a key Users may read");
            assert!(refused.contains("read what it holds"), "{refused}");
            let a = anchor();
            store::store_anchor(&a).unwrap();
            assert_eq!(sealed_here(&key), Ok(()));
            assert_eq!(
                keys::names(&key),
                ["Anchor"],
                "nothing the key held before is kept"
            );
            assert_eq!(load_anchor(), Ok(Some(a)));
            println!("{CHECKED}");
        }

        /// R9 — `anchor remove` takes the anchor and the host key out of the
        /// key and deletes the files an earlier build kept, and keeps the
        /// copy's marker, so nothing is ever copied again.
        #[test]
        fn anchor_remove_takes_the_key_values_and_the_legacy_file() {
            let Some(key) = child() else {
                return run(
                    "anchor_remove_takes_the_key_values_and_the_legacy_file",
                    "R9: anchor remove",
                );
            };
            let a = anchor();
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            keys::put(&key, "SshHostKey", HOST_KEY);
            keys::put(&key, "Anchor", &serde_json::to_string(&a).unwrap());
            keys::put(
                &key,
                "LegacyCopy",
                r#"{"at":"2026-11-12T00:00:00Z","outcome":"copied"}"#,
            );
            write_legacy(&a);
            legacy::write(legacy::HOST_KEY_FILE, HOST_KEY.as_bytes()).unwrap();
            assert_eq!(store::remove(), Ok(true));
            assert_eq!(
                keys::names(&key),
                ["LegacyCopy"],
                "the marker stays, so nothing is copied again"
            );
            assert!(!legacy::anchor_path().exists(), "no anchor file is left");
            assert!(
                !legacy::host_key_path().exists(),
                "no host key file is left"
            );
            assert_eq!(load_anchor(), Ok(None));
            assert_eq!(store::remove(), Ok(false), "a second remove finds nothing");
            println!("{CHECKED}");
        }

        /// The copy refuses an anchor file whose DACL is not the exact one
        /// `anchor create` gave it (one more entry here, Users' read, which
        /// FR-94's reader alone would take), records why, and the service's
        /// health and `anchor status` say so with the way back.
        #[test]
        fn a_legacy_anchor_in_another_shape_is_refused_and_says_why() {
            let Some(key) = child() else {
                return run(
                    "a_legacy_anchor_in_another_shape_is_refused_and_says_why",
                    "the copy's exact-shape refusal",
                );
            };
            write_legacy(&anchor());
            set_dacl(
                &legacy::anchor_path(),
                "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)",
            );
            assert!(
                legacy::read_at(&legacy::dir(), legacy::ANCHOR_FILE).is_ok_and(|a| a.is_some()),
                "FR-94's reader alone takes it"
            );
            store::copy_legacy_once();
            assert!(
                !keys::names(&key).iter().any(|n| n == "Anchor"),
                "nothing is copied"
            );
            let marker: serde_json::Value =
                serde_json::from_str(&keys::get(&key, "LegacyCopy").expect("the marker")).unwrap();
            assert_eq!(marker["outcome"], "refused", "{marker}");
            let problem = store::copy_problem().expect("the refusal is reported");
            assert!(problem.contains("exact owner and DACL"), "{problem}");
            assert!(problem.contains("roomlerd anchor create"), "{problem}");
            assert_eq!(load_anchor(), Ok(None));
            assert!(legacy::anchor_path().exists(), "the file stays");
            println!("{CHECKED}");
        }

        /// `ROOMLERD_EXEC_ANCHOR_COPY=0` in the service's environment: the
        /// first start copies nothing, and records why.
        #[test]
        fn the_copy_switch_copies_nothing() {
            let Some(key) = child() else {
                return run_case(
                    "the_copy_switch_copies_nothing",
                    "the copy's switch",
                    Some(keys::PARENT_SDDL),
                    Some("0"),
                );
            };
            write_legacy(&anchor());
            store::copy_legacy_once();
            assert!(
                !keys::names(&key).iter().any(|n| n == "Anchor"),
                "nothing is copied"
            );
            let marker: serde_json::Value =
                serde_json::from_str(&keys::get(&key, "LegacyCopy").expect("the marker")).unwrap();
            assert_eq!(marker["outcome"], "refused", "{marker}");
            assert!(
                marker["why"]
                    .as_str()
                    .is_some_and(|why| why.contains("switched off")),
                "{marker}"
            );
            assert_eq!(load_anchor(), Ok(None));
            println!("{CHECKED}");
        }

        /// A parent that hands Users a right to change a key made below it
        /// fails closed: the reader refuses the key below it, and a writer
        /// writes nothing there.
        #[test]
        fn a_key_below_a_parent_another_account_may_change_is_refused() {
            let Some(key) = child() else {
                return run_case(
                    "a_key_below_a_parent_another_account_may_change_is_refused",
                    "a parent another account may change",
                    Some(&format!("{}(A;CIIO;KW;;;BU)", keys::PARENT_SDDL)),
                    None,
                );
            };
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            keys::put(&key, "Anchor", &serde_json::to_string(&anchor()).unwrap());
            let refused = load_anchor().expect_err("the reader refuses the key");
            assert!(refused.contains("a key made below it"), "{refused}");
            assert!(
                store::store_anchor(&anchor()).is_err(),
                "the writer writes nothing there"
            );
            println!("{CHECKED}");
        }

        /// Between the folder's check and the first file opened in it, move
        /// `exec-service` aside and make a junction to `to` in its name. Where
        /// the folder went.
        fn swap_for_a_junction_after_the_check(to: &std::path::Path) -> PathBuf {
            let dir = legacy::dir();
            let aside = dir.with_file_name("exec-service-aside");
            let (moved, to) = (aside.clone(), to.to_path_buf());
            between_check_and_use(move || {
                std::fs::rename(&dir, &moved).expect("the folder moves aside");
                junction(&dir, &to);
            });
            aside
        }

        /// `anchor remove` deletes only through the folder it checked:
        /// when `exec-service` is moved aside and a junction takes its name
        /// between the check and the delete, nothing the junction leads to is
        /// deleted, and the file of the folder that was checked is.
        #[test]
        fn a_folder_swapped_for_a_junction_after_its_check_loses_nothing_elsewhere() {
            let Some(_key) = child() else {
                return run(
                    "a_folder_swapped_for_a_junction_after_its_check_loses_nothing_elsewhere",
                    "a folder swapped for a junction after its check",
                );
            };
            write_legacy(&anchor());
            std::fs::create_dir_all(elsewhere()).unwrap();
            let bystander = elsewhere().join("anchor.json");
            std::fs::write(&bystander, b"a file an administrator may delete").unwrap();
            let aside = swap_for_a_junction_after_the_check(&elsewhere());
            let _ = store::remove();
            assert!(
                bystander.exists(),
                "nothing the junction leads to is deleted"
            );
            assert!(
                !aside.join("anchor.json").exists(),
                "the file of the folder that was checked is deleted"
            );
            println!("{CHECKED}");
        }

        /// Only a folder and a file each in exactly the shape `anchor
        /// create` gave them lose a file: a folder made another way, or a
        /// file with another DACL in the exact folder, is left, whatever its
        /// name.
        #[test]
        fn only_a_folder_and_a_file_in_the_exact_shape_lose_a_file() {
            let Some(_key) = child() else {
                return run(
                    "only_a_folder_and_a_file_in_the_exact_shape_lose_a_file",
                    "a folder or a file in another shape",
                );
            };
            // A folder made here: it inherits the open machine folder's entries.
            std::fs::create_dir(legacy::dir()).unwrap();
            std::fs::write(legacy::anchor_path(), b"no anchor create wrote this").unwrap();
            std::fs::write(legacy::host_key_path(), HOST_KEY).unwrap();
            store::anchor_created(&anchor()).unwrap();
            let _ = store::remove();
            assert!(
                legacy::anchor_path().exists(),
                "a folder in another shape keeps its anchor file"
            );
            assert!(
                legacy::host_key_path().exists(),
                "a folder in another shape keeps its host key file"
            );
            std::fs::remove_file(legacy::anchor_path()).unwrap();
            std::fs::remove_file(legacy::host_key_path()).unwrap();
            std::fs::remove_dir(legacy::dir()).unwrap();
            // The exact folder, holding files in another shape.
            write_legacy(&anchor());
            set_dacl(
                &legacy::anchor_path(),
                "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)",
            );
            std::fs::write(legacy::host_key_path(), HOST_KEY).unwrap();
            store::anchor_created(&anchor()).unwrap();
            let _ = store::remove();
            assert!(
                legacy::anchor_path().exists(),
                "a file with one more entry is left"
            );
            assert!(
                legacy::host_key_path().exists(),
                "a file that inherits its entries is left"
            );
            println!("{CHECKED}");
        }

        /// A junction at `exec-service` is never followed: `anchor
        /// create` and `anchor remove` delete nothing it leads to, even files
        /// in the exact shape.
        #[test]
        fn a_junction_at_exec_service_deletes_nothing() {
            let Some(_key) = child() else {
                return run(
                    "a_junction_at_exec_service_deletes_nothing",
                    "a junction at exec-service",
                );
            };
            let text = serde_json::to_string_pretty(&anchor()).unwrap();
            legacy::write_in(&elsewhere(), "anchor.json", text.as_bytes()).unwrap();
            legacy::write_in(&elsewhere(), legacy::HOST_KEY_FILE, HOST_KEY.as_bytes()).unwrap();
            junction(&legacy::dir(), &elsewhere());
            store::anchor_created(&anchor()).unwrap();
            let _ = store::remove();
            assert!(
                elsewhere().join("anchor.json").exists(),
                "the anchor file the junction leads to stays"
            );
            assert!(
                elsewhere().join(legacy::HOST_KEY_FILE).exists(),
                "the host key file the junction leads to stays"
            );
            println!("{CHECKED}");
        }

        /// The one-time copy reads the anchor file of the folder it
        /// checked, below that folder's handle: a junction that takes the
        /// folder's name after the check brings no other anchor in.
        #[test]
        fn the_copy_reads_the_file_of_the_folder_it_checked() {
            let Some(key) = child() else {
                return run(
                    "the_copy_reads_the_file_of_the_folder_it_checked",
                    "the copy reads below the folder it checked",
                );
            };
            let here = anchor();
            write_legacy(&here);
            let mut other = anchor();
            other.device_name = "ELSEWHERE".into();
            let text = serde_json::to_string_pretty(&other).unwrap();
            legacy::write_in(&elsewhere(), "anchor.json", text.as_bytes()).unwrap();
            swap_for_a_junction_after_the_check(&elsewhere());
            store::copy_legacy_once();
            let copied = keys::get(&key, "Anchor")
                .map(|text| serde_json::from_str::<Anchor>(&text).expect("an anchor"));
            assert_ne!(
                copied.as_ref(),
                Some(&other),
                "the anchor the junction leads to is never copied"
            );
            assert_eq!(copied, Some(here), "the checked folder's anchor is");
            println!("{CHECKED}");
        }

        /// A registry link at the anchor key, or at its parent, is
        /// refused by the reader and by every writer, and nothing changes
        /// where it leads.
        #[test]
        fn a_registry_link_at_the_anchor_key_or_its_parent_is_refused() {
            let Some(key) = child() else {
                return run(
                    "a_registry_link_at_the_anchor_key_or_its_parent_is_refused",
                    "a registry link",
                );
            };
            let a = anchor();
            let mut b = anchor();
            b.device_name = "THROUGH-A-LINK".into();
            let held = |path: &KeyPath| {
                (
                    keys::names(path),
                    keys::sddl(Hive::CurrentUser, &sub(path)),
                    keys::get(path, "Anchor"),
                )
            };
            let refused_everywhere = |what: &str| {
                assert!(load_anchor().is_err(), "the reader refuses {what}");
                assert!(store::store_anchor(&b).is_err(), "a writer refuses {what}");
                assert!(
                    store::anchor_created(&b).is_err(),
                    "anchor create refuses {what}"
                );
                assert!(store::remove().is_err(), "anchor remove refuses {what}");
                store::copy_legacy_once();
            };

            // The key a link to a sealed key that holds an anchor.
            let target = KeyPath {
                hive: Hive::CurrentUser,
                parent: software(),
                name: "Target".into(),
            };
            keys::make(Hive::CurrentUser, &sub(&target), SEALED);
            keys::put(&target, "Anchor", &serde_json::to_string(&a).unwrap());
            keys::link(
                Hive::CurrentUser,
                &sub(&key),
                &keys::kernel_name(Hive::CurrentUser, &sub(&target)),
            );
            let before = held(&target);
            refused_everywhere("a key that is a link");
            assert_eq!(held(&target), before, "nothing changes where it leads");

            // The parent a link to one that holds a sealed key with an anchor.
            keys::remove_tree(Hive::CurrentUser, &key.parent);
            let real = KeyPath {
                hive: Hive::CurrentUser,
                parent: format!(r"{}\RealParent", software()),
                name: "ExecService".into(),
            };
            keys::make(Hive::CurrentUser, &real.parent, keys::PARENT_SDDL);
            keys::make(Hive::CurrentUser, &sub(&real), SEALED);
            keys::put(&real, "Anchor", &serde_json::to_string(&a).unwrap());
            keys::link(
                Hive::CurrentUser,
                &key.parent,
                &keys::kernel_name(Hive::CurrentUser, &real.parent),
            );
            let before = held(&real);
            refused_everywhere("a parent that is a link");
            assert_eq!(held(&real), before, "nothing changes where it leads");
            println!("{CHECKED}");
        }

        /// A key that fails the check is deleted and made again, sealed,
        /// before an administrator's write: a handle opened while it was loose
        /// writes nothing the service reads, nothing the key held is kept (a
        /// value whose name holds a NUL included), and its `LegacyCopy` is.
        #[test]
        fn a_loosened_key_is_made_again_keeping_only_its_marker() {
            let Some(key) = child() else {
                return run(
                    "a_loosened_key_is_made_again_keeping_only_its_marker",
                    "a loosened key taken over",
                );
            };
            keys::make(Hive::CurrentUser, &sub(&key), LOOSE);
            let marker = r#"{"at":"2026-11-12T00:00:00Z","outcome":"copied","agent_id":"6ace07367d06cf41e19e54b0","anchored_at":"2026-10-13T12:00:00Z"}"#;
            keys::put(&key, "LegacyCopy", marker);
            keys::put(&key, "SshHostKey", "a value roomlerd never wrote");
            let nul_name: Vec<u16> = "Stray\u{0}Name".encode_utf16().collect();
            keys::put_raw(&key, &nul_name, "a value whose name holds a NUL");
            let held = keys::opened(&key).expect("a handle opened while the key is loose");
            let a = anchor();
            store::store_anchor(&a).unwrap();
            let mut theirs = anchor();
            theirs.server = "https://elsewhere.example".into();
            let wrote = held.write("Anchor", &serde_json::to_string(&theirs).unwrap());
            assert!(
                wrote.is_err(),
                "a handle opened while the key was loose writes nothing: {wrote:?}"
            );
            assert_eq!(load_anchor(), Ok(Some(a)));
            assert_eq!(sealed_here(&key), Ok(()));
            assert_eq!(
                keys::names(&key),
                ["Anchor", "LegacyCopy"],
                "nothing else the key held is kept"
            );
            assert_eq!(
                keys::value_count(&key),
                2,
                "no value of the loose key is kept, whatever its name"
            );
            assert_eq!(
                keys::get(&key, "LegacyCopy").as_deref(),
                Some(marker),
                "the copy's marker is kept"
            );
            println!("{CHECKED}");
        }

        /// A takeover stopped after any of its steps leaves the key
        /// refused, gone or empty: never sealed around a value the loose key
        /// held.
        #[test]
        fn a_takeover_stopped_midway_leaves_nothing_trusted() {
            let Some(key) = child() else {
                return run(
                    "a_takeover_stopped_midway_leaves_nothing_trusted",
                    "a takeover stopped midway",
                );
            };
            let a = anchor();
            let mut theirs = anchor();
            theirs.server = "https://elsewhere.example".into();
            for step in 1..=3 {
                keys::remove_tree(Hive::CurrentUser, &sub(&key));
                keys::make(Hive::CurrentUser, &sub(&key), LOOSE);
                keys::put(&key, "Anchor", &serde_json::to_string(&theirs).unwrap());
                keys::put(&key, "SshHostKey", "a value roomlerd never wrote");
                keys::stop_takeover_after(step);
                let wrote = store::store_anchor(&a);
                keys::stop_takeover_after(0);
                let read = load_anchor();
                assert!(
                    !matches!(&read, Ok(Some(got)) if *got != a),
                    "stopped after step {step} ({wrote:?}), the service reads {read:?}"
                );
                assert!(
                    !matches!(load_host_key(), Ok(Some(_))),
                    "stopped after step {step}, the service reads the loose key's host key"
                );
            }
            println!("{CHECKED}");
        }

        /// The parent the writer makes is owned by Administrators, also
        /// for a caller whose new objects its own account owns (the "Object
        /// creator" default-owner policy), and inherits what the key above it
        /// hands down.
        #[test]
        fn a_parent_the_writer_makes_is_owned_by_administrators() {
            let Some(key) = child() else {
                return run_case(
                    "a_parent_the_writer_makes_is_owned_by_administrators",
                    "the parent the writer makes",
                    None,
                    None,
                );
            };
            objects_owned_by_this_account();
            let a = anchor();
            store::anchor_created(&a).unwrap();
            assert_eq!(
                keys::owner_sid(Hive::CurrentUser, &key.parent),
                ADMINISTRATORS
            );
            let parent = keys::sddl(Hive::CurrentUser, &key.parent);
            assert!(!protected(&parent), "it inherits: {parent}");
            assert_eq!(load_anchor(), Ok(Some(a)));
            println!("{CHECKED}");
        }

        /// `anchor create` gives a parent its caller's own account owns to
        /// Administrators when nothing else stands in the way. No other writer
        /// changes an owner, and a parent that also fails for another reason
        /// is left as it is.
        #[test]
        fn anchor_create_gives_a_parent_its_caller_owns_to_administrators() {
            let Some(key) = child() else {
                return run_case(
                    "anchor_create_gives_a_parent_its_caller_owns_to_administrators",
                    "a parent its caller owns",
                    Some(&format!(
                        "O:{}D:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;BU)(A;CIIO;KA;;;CO)",
                        me()
                    )),
                    None,
                );
            };
            let a = anchor();
            assert!(
                store::store_anchor(&a).is_err(),
                "a writer other than anchor create changes no owner"
            );
            assert_eq!(keys::owner_sid(Hive::CurrentUser, &key.parent), me());
            store::anchor_created(&a).unwrap();
            assert_eq!(
                keys::owner_sid(Hive::CurrentUser, &key.parent),
                ADMINISTRATORS
            );
            assert_eq!(load_anchor(), Ok(Some(a.clone())));
            keys::remove_tree(Hive::CurrentUser, &key.parent);
            keys::make(
                Hive::CurrentUser,
                &key.parent,
                &format!("O:{}D:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KW;;;BU)", me()),
            );
            assert!(
                store::anchor_created(&a).is_err(),
                "a parent Users may change too is refused"
            );
            assert_eq!(
                keys::owner_sid(Hive::CurrentUser, &key.parent),
                me(),
                "and keeps its owner"
            );
            println!("{CHECKED}");
        }

        /// A copy that did not finish (its marker still `pending`) is
        /// reported with the way back, as a refused one is; with an anchor in
        /// the key there is nothing to report.
        #[test]
        fn a_copy_that_did_not_finish_is_reported() {
            let Some(key) = child() else {
                return run(
                    "a_copy_that_did_not_finish_is_reported",
                    "a copy that did not finish",
                );
            };
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            keys::put(
                &key,
                "LegacyCopy",
                r#"{"at":"2026-11-12T00:00:00Z","outcome":"pending"}"#,
            );
            let problem = store::copy_problem().expect("a copy that did not finish is reported");
            assert!(problem.contains("did not finish"), "{problem}");
            assert!(problem.contains("roomlerd anchor create"), "{problem}");
            keys::put(&key, "Anchor", &serde_json::to_string(&anchor()).unwrap());
            assert_eq!(
                store::copy_problem(),
                None,
                "an anchored device has nothing to report"
            );
            println!("{CHECKED}");
        }

        /// After `anchor remove`, a copy refused long ago no longer asks
        /// for a re-anchor: the marker says `removed`, and when, and keeps
        /// what it said before.
        #[test]
        fn anchor_remove_retires_a_refused_copys_report_and_keeps_its_record() {
            let Some(key) = child() else {
                return run(
                    "anchor_remove_retires_a_refused_copys_report_and_keeps_its_record",
                    "anchor remove after a refused copy",
                );
            };
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            keys::put(
                &key,
                "LegacyCopy",
                r#"{"at":"2026-11-12T00:00:00Z","outcome":"refused","why":"the anchor file's folder or file does not have the exact owner and DACL"}"#,
            );
            assert!(store::copy_problem().is_some(), "the refusal is reported");
            store::remove().unwrap();
            assert_eq!(
                store::copy_problem(),
                None,
                "a removed anchor asks for nothing"
            );
            let marker: serde_json::Value =
                serde_json::from_str(&keys::get(&key, "LegacyCopy").expect("the marker stays"))
                    .unwrap();
            assert_eq!(marker["outcome"], "removed", "{marker}");
            assert_ne!(marker["at"], "2026-11-12T00:00:00Z", "{marker}");
            assert_eq!(marker["earlier"][0]["outcome"], "refused", "{marker}");
            assert_eq!(
                marker["earlier"][0]["at"], "2026-11-12T00:00:00Z",
                "{marker}"
            );
            assert!(
                marker["earlier"][0]["why"]
                    .as_str()
                    .is_some_and(|why| why.contains("exact owner")),
                "{marker}"
            );
            println!("{CHECKED}");
        }

        /// A value name is compared as the registry compares it, without
        /// regard to case: a marker or an anchor written as `legacycopy` or
        /// `anchor` counts as there.
        #[test]
        fn a_value_named_in_another_case_counts_as_there() {
            let Some(key) = child() else {
                return run(
                    "a_value_named_in_another_case_counts_as_there",
                    "a value named in another case",
                );
            };
            let mut legacy_anchor = anchor();
            legacy_anchor.device_name = "LEGACY".into();
            write_legacy(&legacy_anchor);
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            keys::put(
                &key,
                "legacycopy",
                r#"{"at":"2026-11-12T00:00:00Z","outcome":"none"}"#,
            );
            store::copy_legacy_once();
            assert_eq!(
                load_anchor(),
                Ok(None),
                "a marker named in another case shuts the copy"
            );
            keys::remove_tree(Hive::CurrentUser, &sub(&key));
            keys::make(Hive::CurrentUser, &sub(&key), SEALED);
            let a = anchor();
            keys::put(&key, "anchor", &serde_json::to_string(&a).unwrap());
            store::copy_legacy_once();
            assert_eq!(
                load_anchor(),
                Ok(Some(a)),
                "an anchor named in another case is not copied over"
            );
            println!("{CHECKED}");
        }
    }
}
