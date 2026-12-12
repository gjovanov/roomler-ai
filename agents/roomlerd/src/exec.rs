// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Fleet RPC — the agent-side execution engine.
//!
//! Runs ONE bounded shell command on behalf of a `rc:rpc.exec` frame the
//! server has already gated (org kill-switch, caller permission, the device's
//! `ExecPolicy`) and answers with a `rc:rpc.result`.
//!
//! ## What this module is responsible for
//!
//! The server owns *who may ask*. This module owns *what actually happens on
//! the box*, which is four things the server cannot enforce from a distance:
//!
//! * **Gate 4** — the agent's own `exec_enabled` config key. A device owner
//!   can refuse execution even when the server says yes, and that refusal
//!   survives a compromised control plane. Checked by the caller in
//!   `signaling.rs` before we are reached.
//! * **Bounds** — wall-clock timeout, a combined stdout+stderr ceiling, and a
//!   concurrency cap. Re-enforced here rather than trusted from the wire, so
//!   a forged or replayed frame can't ask for an unbounded run.
//! * **Redaction** — output is swept for the agent token, `Bearer …` headers
//!   and JWT-shaped strings BEFORE it leaves the host. Command output is
//!   persisted in `exec_audit`, so a secret a command happens to echo would
//!   otherwise outlive the session by 90 days.
//! * **Process-tree kill** — a timeout or cancel must not leave orphans. On
//!   Windows that's `taskkill /T /F`; on Unix the child leads its own process
//!   group and we signal the group.
//!
//! ## Injection
//!
//! The command is passed as a SINGLE argv element to the shell
//! (`pwsh -Command <cmd>`, `bash -c <cmd>`). There is no string concatenation
//! at the spawn boundary, so nothing the caller writes can escape into the
//! agent's own argv — the shell then interprets it, which is the whole point
//! of the feature.
//!
//! ## Privilege
//!
//! Under systemd the daemon runs as root, and commands inherit that. On Windows
//! a command runs as SYSTEM in session 0, through the device's service, once an
//! administrator anchored the device (FR-94, `crate::exec_service`). Otherwise
//! it runs as the console-session WORKER, which holds the agent socket: the
//! signed-in user on an attended install (elevated if an admin), SYSTEM in
//! SystemContext mode. Root/SYSTEM is the intent and it is deliberate —
//! `Get-NetFirewallRule`, `netsh`, route tables and service state are exactly
//! what remote diagnosis needs — and is surfaced in the admin UI's opt-in copy.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, Semaphore, oneshot};
use tracing::{info, warn};

use roomler_ai_remote_control::models::exec_limits;

/// Bytes for a command's stdin, in order; dropping the sender is end-of-input.
/// Roomler SSH feeds a client's stdin through this. Fleet RPC passes none, so
/// its commands keep reading NUL / `/dev/null` exactly as before.
pub type StdinFeed = tokio::sync::mpsc::Receiver<Vec<u8>>;

// ─── Streaming (FR-89) ──────────────────────────────────────────────────────
//
// Roomler SSH's `ssh <node> 'cmd'` wants a command's output AS IT IS PRODUCED,
// with no ceiling: `cat bigfile`, `tar c`, `journalctl -f`. Fleet RPC wants
// the opposite — one bounded answer it can persist. Both go through the same
// spawn, identity model, concurrency cap, redaction and tree kill; only the
// shape of the output differs, which is why the output mode is ONE enum on
// the shared spawn path rather than a second engine.

/// Which of a command's two output streams a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutStream {
    Stdout,
    Stderr,
}

/// One piece of a streamed command's output, redacted. Chunks of ONE stream
/// arrive in the order the command wrote them; the two streams interleave in
/// the order they were read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub stream: OutStream,
    pub bytes: Vec<u8>,
}

/// Where a streamed run's output goes. BOUNDED on purpose: a consumer that
/// stops taking chunks stops the command — the readers stop reading, the OS
/// pipe fills, the child blocks on `write` — instead of growing the daemon's
/// memory. See [`ExecEngine::run_streamed`].
pub type ChunkSink = tokio::sync::mpsc::Sender<Chunk>;

/// What a streamed run reports once the command is gone. Its output went to
/// the sink; nothing of it is retained here.
#[derive(Debug, Clone, Default)]
pub struct StreamedOutcome {
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// Bytes handed to the sink, both streams, after redaction.
    pub bytes: u64,
    /// Set when the command never ran, or was cancelled.
    pub error: Option<String>,
}

impl StreamedOutcome {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Default::default()
        }
    }
}

/// One execution request, already clamped by the server and re-clamped here.
#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub request_id: String,
    /// `pwsh` | `powershell` | `cmd` | `bash` | `sh`, or empty for the host
    /// default.
    pub shell: String,
    pub command: String,
    pub timeout_ms: u64,
    pub max_output_bytes: u64,
    pub cwd: Option<String>,
    /// Display name of the acting principal, for the local log.
    pub caller: String,
    /// Which local account to run as.
    ///
    /// Fleet RPC leaves this [`RunAs::Daemon`] — its whole purpose is
    /// privileged diagnostics — unless the device's policy names the person
    /// at the screen, which the frame's `run_as` says (FR-97 P5a, Linux and
    /// macOS). Roomler SSH sets it from the device's policy.
    #[allow(dead_code)]
    pub run_as: RunAs,
    /// FR-97 P5b — with no [`Self::cwd`], start in the account's home, as
    /// sshd starts a session. Roomler SSH's exec channel sets it; Fleet RPC
    /// never does, so its commands start where they always have. Only a
    /// person's identity has a home to start in ([`apply_run_as_at_home`]).
    pub start_in_home: bool,
    /// #3303 — the command belongs to a Roomler SSH session and ends with it.
    /// On Windows it runs in a kill-on-close job, so that holds whichever way
    /// this process leaves (`session_job`). On Linux and macOS its container is
    /// the process group it leads (#3361): a client gone ends that, the
    /// command's exit included, and the daemon's leaving ends it only as far
    /// as the service manager does. Roomler SSH's exec channel sets it; Fleet
    /// RPC never does, because a command there may stop this very daemon and
    /// has to outlive it (`roomler exec … self-update`).
    pub session_owned: bool,
}

/// What came back. Mirrors `ClientMsg::RpcResult` one-for-one.
#[derive(Debug, Clone, Default)]
pub struct ExecOutcome {
    pub exit_code: Option<i32>,
    /// `stdout_bytes`, decoded for the JSON wire (fleet RPC, LocalAPI), which
    /// carries text. Lossy: a byte that is not UTF-8 becomes U+FFFD here.
    pub stdout: String,
    pub stderr: String,
    /// The output as the command wrote it, redacted the same way. A byte
    /// stream (Roomler SSH) sends THESE: decoding first turned a binary file
    /// fetched with `ssh <node> cat f > f` into U+FFFD soup (2026-10-06).
    pub stdout_bytes: Vec<u8>,
    pub stderr_bytes: Vec<u8>,
    pub truncated: bool,
    pub duration_ms: u64,
    /// Set when the command never ran, timed out, or was cancelled.
    pub error: Option<String>,
}

impl ExecOutcome {
    /// A refusal / failure that never reached a process.
    fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Default::default()
        }
    }

    /// SHA-256 over the full redacted output, so a truncated audit sample can
    /// still be tied to what actually ran.
    ///
    /// The streams are domain-separated: without the `\0`, `("one", "two")`
    /// and `("onetwo", "")` would hash identically, and two materially
    /// different runs would be indistinguishable in the audit log.
    pub fn output_sha256(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.stdout.as_bytes());
        h.update([0u8]);
        h.update(self.stderr.as_bytes());
        hex::encode(h.finalize())
    }

    /// Combined output size in bytes.
    pub fn output_bytes(&self) -> u64 {
        (self.stdout.len() + self.stderr.len()) as u64
    }
}

/// Masks secrets out of command output before it leaves the host.
///
/// Deliberately dependency-free (no `regex` in a binary that ships to the
/// fleet) and deliberately over-eager: a false positive costs a reader some
/// context, a false negative persists a credential for 90 days.
#[derive(Clone, Default)]
pub struct Redactor {
    /// Literal secrets known to this process — the agent token(s).
    literals: Vec<String>,
}

/// What a masked span is replaced with.
const MASK: &str = "[redacted]";
/// Shortest literal we'll mask. Below this, matches are noise rather than
/// secrets and blanking them would shred ordinary output.
const MIN_LITERAL_LEN: usize = 8;

impl Redactor {
    pub fn new(literals: impl IntoIterator<Item = String>) -> Self {
        Self {
            literals: literals
                .into_iter()
                .filter(|s| s.len() >= MIN_LITERAL_LEN)
                .collect(),
        }
    }

    pub fn apply(&self, input: &str) -> String {
        mask_patterns(&self.mask_literals(input))
    }

    /// The literal pass alone: every registered secret, replaced.
    fn mask_literals(&self, input: &str) -> String {
        let mut out = input.to_string();
        for lit in &self.literals {
            if out.contains(lit.as_str()) {
                out = out.replace(lit.as_str(), MASK);
            }
        }
        out
    }

    /// [`Self::apply`] over raw output: each valid UTF-8 run is redacted as
    /// text and every other byte passes through untouched, so text is masked
    /// exactly as `apply` masks it and binary output stays byte-exact. A
    /// secret is ASCII, so it can never straddle a byte that is not UTF-8.
    pub fn apply_bytes(&self, input: &[u8]) -> Vec<u8> {
        map_utf8_runs(input, |s| self.apply(s))
    }
}

/// The two pattern masks, in the order [`Redactor::apply`] runs them.
fn mask_patterns(input: &str) -> String {
    mask_jwt_shaped(&mask_bearer(input))
}

/// [`mask_patterns`] over raw bytes — see [`Redactor::apply_bytes`].
fn mask_patterns_bytes(input: &[u8]) -> Vec<u8> {
    map_utf8_runs(input, mask_patterns)
}

/// `f` over each valid UTF-8 run of `input`; every other byte passes through
/// untouched, in place.
fn map_utf8_runs(input: &[u8], f: impl Fn(&str) -> String) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for chunk in input.utf8_chunks() {
        let valid = chunk.valid();
        if !valid.is_empty() {
            out.extend_from_slice(f(valid).as_bytes());
        }
        out.extend_from_slice(chunk.invalid());
    }
    out
}

/// [`Redactor`] over a STREAM (FR-89): the same three masks, applied to
/// output that arrives in pipe-sized pieces, without ever letting a secret
/// slip through the gap between two of them.
///
/// # The rule
///
/// Every masked shape is whitespace-free — a registered literal is an agent
/// token, `mask_bearer` ends a token at whitespace, a JWT is base64url — so
/// bytes are **settled only at a word boundary**: the position right after
/// the last ASCII whitespace byte. The word in progress stays in the carry
/// until something ends it, and a token is therefore always masked whole.
/// Three refinements, each closing a hole a plain word-boundary rule leaves:
///
/// * the **literal pass runs over everything visible** (carry + new bytes)
///   before the cut, so a literal that straddles the previous cut is masked
///   the moment it is complete;
/// * a settled prefix ending in `bearer ` is **pulled back** to the word
///   boundary before it — settled alone, `Bearer ` leaves its token to the
///   next chunk, where `mask_bearer` sees no prefix and masks nothing;
/// * a literal that itself contains whitespace (none is registered today)
///   adds a hold-back of its own length.
///
/// # The bounds
///
/// A whitespace-free run longer than [`CARRY_CAP`] (`base64 -w0`, minified
/// JSON, a binary with few whitespace bytes) would grow the carry without
/// bound, so it is **force-settled**: the pattern pass runs over the whole
/// buffer first (a fully visible token straddling the cut is masked anyway),
/// then all but the last max([`FORCED_HOLD`], longest literal − 1) bytes
/// are emitted. A literal can never leak at a forced cut; a pattern token
/// leaks only if more than `FORCED_HOLD` of it is visible and it is still
/// unfinished.
///
/// A prompt with no trailing newline (`Continue? [y/N]`) would otherwise sit
/// in the carry until EOF, so the owner flushes a carry that has waited
/// ([`idle_flush`](Self::idle_flush)) — holding back only a tail that is a
/// proper prefix of a literal, and a `bearer ` context whose token is in
/// progress. A pattern token is then split only if the WRITER pauses
/// mid-token, which a secret written with one `write()` never does.
///
/// Binary passes through byte-exact: the masks run on valid-UTF-8 runs only
/// ([`map_utf8_runs`]), a multi-byte character split by a chunk boundary is
/// an invalid run on both sides, and no cut lands inside one.
pub struct StreamRedactor {
    redactor: Redactor,
    /// Bytes not yet settled: the word in progress (plus whatever a
    /// pull-back kept), already literal-masked.
    carry: Vec<u8>,
    /// Longest registered literal, for the hold-back at a forced cut.
    longest_literal: usize,
    /// Hold-back for literals that contain whitespace: such a literal could
    /// straddle a word boundary. 0 when none is registered.
    whitespace_literal_hold: usize,
    /// The carry was already offered to an idle flush and nothing more can
    /// settle without new bytes — the owner need not time it again.
    idle_settled: bool,
}

/// A whitespace-free run longer than this is settled in pieces.
const CARRY_CAP: usize = 64 * 1024;
/// How much of such a run stays unsettled at a forced cut, so a token that
/// straddles the cut is still seen whole (unless it is longer than this).
const FORCED_HOLD: usize = 8 * 1024;
/// The prefix `mask_bearer` keys on, for the pull-back.
const BEARER: &[u8] = b"bearer ";

impl StreamRedactor {
    pub fn new(redactor: &Redactor) -> Self {
        let longest_literal = redactor.literals.iter().map(|l| l.len()).max().unwrap_or(0);
        let whitespace_literal_hold = redactor
            .literals
            .iter()
            .filter(|l| l.bytes().any(|b| b.is_ascii_whitespace()))
            .map(|l| l.len() - 1)
            .max()
            .unwrap_or(0);
        Self {
            redactor: redactor.clone(),
            carry: Vec::new(),
            longest_literal,
            whitespace_literal_hold,
            idle_settled: false,
        }
    }

    /// Is something waiting for more bytes that an idle flush could release?
    pub fn is_holding(&self) -> bool {
        !self.carry.is_empty() && !self.idle_settled
    }

    /// Take the next piece of the stream; get back what can be emitted now.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        if bytes.is_empty() {
            return Vec::new();
        }
        self.idle_settled = false;
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(bytes);
        // Literals over everything visible: one that straddled the previous
        // cut is complete now; one still arriving is wholly in the carry.
        let mut buf = map_utf8_runs(&buf, |s| self.redactor.mask_literals(s));
        let p = self.settle_point(&buf);
        if buf.len() - p > CARRY_CAP {
            return self.force_settle(buf);
        }
        self.carry = buf.split_off(p);
        mask_patterns_bytes(&buf)
    }

    /// Flush a carry that has waited for more bytes long enough.
    pub fn idle_flush(&mut self) -> Vec<u8> {
        if self.carry.is_empty() {
            return Vec::new();
        }
        self.idle_settled = true;
        let mut buf = std::mem::take(&mut self.carry);
        // A tail that is a proper prefix of a literal stays: the rest of the
        // secret may be the very next thing written.
        let mut p = buf.len() - longest_literal_prefix_suffix(&self.redactor.literals, &buf);
        // A `bearer ` context whose token is in progress stays whole.
        let word_start = word_boundary_at_or_before(&buf, buf.len());
        if word_start >= BEARER.len()
            && buf[word_start - BEARER.len()..word_start].eq_ignore_ascii_case(BEARER)
        {
            p = p.min(word_boundary_at_or_before(&buf, word_start - BEARER.len()));
        }
        p = char_boundary_at_or_before(&buf, p);
        self.carry = buf.split_off(p);
        mask_patterns_bytes(&buf)
    }

    /// End of stream: everything left, masked.
    pub fn finish(&mut self) -> Vec<u8> {
        self.idle_settled = false;
        let buf = std::mem::take(&mut self.carry);
        self.redactor.apply_bytes(&buf)
    }

    /// The largest prefix of `buf` that can be emitted without cutting a
    /// token: a word boundary, pulled back past a trailing `bearer ` and
    /// past the hold-back for whitespace-bearing literals.
    fn settle_point(&self, buf: &[u8]) -> usize {
        let mut p = word_boundary_at_or_before(buf, buf.len());
        if self.whitespace_literal_hold > 0 {
            let limit = buf.len().saturating_sub(self.whitespace_literal_hold);
            if p > limit {
                p = word_boundary_at_or_before(buf, limit);
            }
        }
        while p >= BEARER.len() && buf[p - BEARER.len()..p].eq_ignore_ascii_case(BEARER) {
            p = word_boundary_at_or_before(buf, p - BEARER.len());
        }
        p
    }

    /// A whitespace-free run past [`CARRY_CAP`]: settle most of it.
    fn force_settle(&mut self, buf: Vec<u8>) -> Vec<u8> {
        // Patterns over everything visible, so a token straddling the cut is
        // masked wherever it is complete; the carry comes back through this
        // pass again later, which is harmless — `[redacted]` matches nothing.
        let mut buf = mask_patterns_bytes(&buf);
        let hold = FORCED_HOLD.max(self.longest_literal.saturating_sub(1));
        let p = char_boundary_at_or_before(&buf, buf.len().saturating_sub(hold));
        self.carry = buf.split_off(p);
        buf
    }
}

/// The largest word boundary — 0, or the position right after an ASCII
/// whitespace byte — that is ≤ `at`.
fn word_boundary_at_or_before(buf: &[u8], at: usize) -> usize {
    buf[..at]
        .iter()
        .rposition(|b| b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(0)
}

/// `at`, moved back off any UTF-8 continuation byte so a cut there never
/// splits a character.
fn char_boundary_at_or_before(buf: &[u8], mut at: usize) -> usize {
    while at > 0 && at < buf.len() && (buf[at] & 0xC0) == 0x80 {
        at -= 1;
    }
    at
}

/// Length of the longest suffix of `buf` that is a PROPER prefix of some
/// literal — the part of a secret that may already have been written.
fn longest_literal_prefix_suffix(literals: &[String], buf: &[u8]) -> usize {
    let mut best = 0;
    for lit in literals {
        let lit = lit.as_bytes();
        let max_k = lit.len().saturating_sub(1).min(buf.len());
        for k in (best + 1..=max_k).rev() {
            if buf.ends_with(&lit[..k]) {
                best = k;
                break;
            }
        }
    }
    best
}

/// Mask the token after a `Bearer ` / `bearer ` prefix, up to the next
/// whitespace.
fn mask_bearer(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let Some(pos) = find_ignore_ascii_case(rest, "bearer ") else {
            out.push_str(rest);
            return out;
        };
        let after = pos + "bearer ".len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let end = tail.find(|c: char| c.is_whitespace()).unwrap_or(tail.len());
        if end >= MIN_LITERAL_LEN {
            out.push_str(MASK);
        } else {
            out.push_str(&tail[..end]);
        }
        rest = &tail[end..];
    }
}

fn find_ignore_ascii_case(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| {
        h[i..i + n.len()]
            .iter()
            .zip(n)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

/// Mask `xxx.yyy.zzz` runs of base64url characters — the JWT shape. Three
/// segments of ≥8 base64url chars each is not a thing ordinary command output
/// produces, so this is safe to be blunt about.
fn mask_jwt_shaped(input: &str) -> String {
    const MIN_SEG: usize = 8;
    let is_b64 = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';

    let mut out = String::with_capacity(input.len());
    let bytes: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if !is_b64(bytes[i]) {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        // Try to consume seg '.' seg '.' seg starting at i.
        let start = i;
        let mut cursor = i;
        let mut segs = 0;
        let mut ok = true;
        while segs < 3 {
            let seg_start = cursor;
            while cursor < bytes.len() && is_b64(bytes[cursor]) {
                cursor += 1;
            }
            if cursor - seg_start < MIN_SEG {
                ok = false;
                break;
            }
            segs += 1;
            if segs < 3 {
                if cursor < bytes.len() && bytes[cursor] == '.' {
                    cursor += 1;
                } else {
                    ok = false;
                    break;
                }
            }
        }
        if ok && segs == 3 {
            out.push_str(MASK);
            i = cursor;
        } else {
            // Not a JWT — emit the first run verbatim and re-scan from there.
            let mut run_end = start;
            while run_end < bytes.len() && is_b64(bytes[run_end]) {
                run_end += 1;
            }
            out.extend(&bytes[start..run_end]);
            i = run_end;
        }
    }
    out
}

/// Which program + fixed args implement a shell name on this host.
///
/// The caller's command is appended as ONE further argv element — never
/// concatenated — so it cannot escape into the agent's own argv.
/// Prefix that forces a Windows shell to emit UTF-8.
///
/// PowerShell writes its pipe in the host's ANSI/OEM codepage, not UTF-8. On a
/// German-locale host `whoami` returns `nt-autorität\system`, which arrives as
/// `nt-autorit<?>t\system` after our lossy decode — field-caught on WINHOST-A,
/// 2026-08-06. Setting the console output encoding per-process is the standard
/// fix; it does not leak outside this child, and an assignment before the
/// caller's command does not affect the exit code PowerShell reports.
#[cfg(windows)]
const PS_UTF8_PREFIX: &str = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; ";
/// `cmd.exe` equivalent — switch the console codepage to UTF-8 first.
#[cfg(windows)]
const CMD_UTF8_PREFIX: &str = "chcp 65001>nul&";

/// Wrap the caller's command so the shell emits UTF-8. Still ONE argv element,
/// so the injection story is unchanged.
#[cfg(windows)]
fn utf8_wrapped(shell_program: &str, command: &str) -> String {
    if shell_program.eq_ignore_ascii_case("cmd.exe") {
        format!("{CMD_UTF8_PREFIX}{command}")
    } else {
        format!("{PS_UTF8_PREFIX}{command}")
    }
}

fn resolve_shell(requested: &str) -> Result<(&'static str, Vec<&'static str>), String> {
    let want = requested.trim().to_ascii_lowercase();
    #[cfg(windows)]
    {
        // `powershell` is the auto default: it is present on every supported
        // Windows since Vista, whereas `pwsh` is an optional install. A
        // caller who wants pwsh asks for it by name and gets a clean
        // "not installed" if it is absent.
        match want.as_str() {
            "" | "auto" | "powershell" => Ok((
                "powershell.exe",
                vec!["-NoProfile", "-NonInteractive", "-NoLogo", "-Command"],
            )),
            "pwsh" => Ok((
                "pwsh.exe",
                vec!["-NoProfile", "-NonInteractive", "-NoLogo", "-Command"],
            )),
            "cmd" => Ok(("cmd.exe", vec!["/C"])),
            other => Err(format!(
                "unsupported shell {other:?} on this device (have: powershell, pwsh, cmd)"
            )),
        }
    }
    #[cfg(not(windows))]
    {
        // `-c`, not `-lc`: a login shell sources profiles that print banners
        // into stdout and make output non-deterministic across hosts. A
        // command that needs profile PATH can source it explicitly.
        match want.as_str() {
            "" | "auto" | "bash" => Ok(("bash", vec!["-c"])),
            "sh" => Ok(("sh", vec!["-c"])),
            other => Err(format!(
                "unsupported shell {other:?} on this device (have: bash, sh)"
            )),
        }
    }
}

/// Literal secrets every exec's output is swept for. Process-wide because a
/// multi-org daemon holds one agent token PER ORG and a command's output must
/// not leak org B's token just because org A asked for it.
static SECRETS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Register a literal secret to mask out of every future exec's output. Each
/// org's signalling loop calls this with its own agent token on connect.
pub fn register_secret(secret: &str) {
    if secret.len() < MIN_LITERAL_LEN {
        return;
    }
    let mut g = match SECRETS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !g.iter().any(|s| s == secret) {
        g.push(secret.to_string());
    }
}

/// A [`Redactor`] over every secret registered so far.
pub fn redactor() -> Redactor {
    let g = match SECRETS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    Redactor::new(g.clone())
}

/// The process-wide engine. Concurrency is a property of the DEVICE, not of
/// an org's WS connection, so a multi-org daemon must not multiply its own
/// exec cap by the number of orgs it has joined.
static ENGINE: std::sync::OnceLock<ExecEngine> = std::sync::OnceLock::new();

pub fn shared() -> &'static ExecEngine {
    ENGINE.get_or_init(ExecEngine::new)
}

// ─── Outbound leg: commands THIS device asks other devices to run ────────
//
// `roomler exec <device> …` goes CLI → LocalAPI → this daemon's agent WS →
// server → target. The answer arrives asynchronously on the WS receive path,
// which has no way back to the parked LocalAPI call — hence this registry.

type PendingMap = std::sync::Mutex<HashMap<String, oneshot::Sender<ExecOutcome>>>;

fn pending() -> &'static PendingMap {
    static PENDING: std::sync::OnceLock<PendingMap> = std::sync::OnceLock::new();
    PENDING.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn lock_pending() -> std::sync::MutexGuard<'static, HashMap<String, oneshot::Sender<ExecOutcome>>> {
    match pending().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Park a slot for `request_id` before sending the request, and get the
/// receiver to await the answer on. Dropping the returned guard deregisters,
/// so a caller that times out leaves nothing behind.
pub fn expect_response(request_id: &str) -> (PendingGuard, oneshot::Receiver<ExecOutcome>) {
    let (tx, rx) = oneshot::channel();
    lock_pending().insert(request_id.to_string(), tx);
    (
        PendingGuard {
            request_id: request_id.to_string(),
        },
        rx,
    )
}

/// Deregisters its request id on drop, so an abandoned caller can't leak a
/// slot that a later id-reuse would deliver into.
pub struct PendingGuard {
    request_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock_pending().remove(&self.request_id);
    }
}

/// Hand a `rc:rpc.response` to whoever is parked on it. Returns whether a
/// waiter was found — `false` just means that caller already gave up.
pub fn deliver_response(request_id: &str, outcome: ExecOutcome) -> bool {
    match lock_pending().remove(request_id) {
        Some(tx) => tx.send(outcome).is_ok(),
        None => false,
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Privilege — which local account a command runs as
// ────────────────────────────────────────────────────────────────────────────

/// The identity a command should run under.
///
/// [`Daemon`](RunAs::Daemon) is what Fleet RPC has always done and stays the
/// default, so nothing about exec changes. Roomler SSH sets the others from
/// the device's `SshPolicy`.
///
/// # The rule this type exists to enforce
///
/// **Never silently run as something more privileged than was asked for.** A
/// policy that says `console_user` on a host where the daemon cannot obtain
/// that token must FAIL, not quietly fall back to SYSTEM. Falling back is how
/// an operator ends up believing sessions are unprivileged while they are
/// root — the worst possible outcome, because it is invisible until it isn't.
/// Every unsupported combination below returns an error that names what was
/// asked for and why it could not be done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RunAs {
    /// The daemon's own identity — root under systemd; on Windows the
    /// console-session worker's (the signed-in user on an attended install,
    /// SYSTEM in SystemContext mode; FR-94).
    #[default]
    Daemon,
    /// A named local account. Unix only: Windows has no way to become an
    /// arbitrary local user without that user's credentials.
    Named(String),
    /// The person signed in at this machine's screen. On Windows by their
    /// session token: spawned through `CreateProcessAsUserW` (`win_console`)
    /// for exec, the pty, and since FR-97 P4b the `sftp` subsystem, never
    /// configured on a `tokio::process::Command`. On Linux and macOS (FR-97
    /// P5a) the account at logind's seat0 or owning `/dev/console`, by the
    /// drop a [`Self::Named`] account takes. Refused when nobody is there
    /// (see [`apply_run_as`]).
    ConsoleUser,
}

impl RunAs {
    /// Parse the wire spelling the server sends in `rc:ssh.grant`.
    ///
    /// An unknown mode resolves to an ERROR, never to `Daemon`: a newer server
    /// naming a mode this agent does not understand must not have its
    /// intent downgraded into "run as root".
    pub fn from_wire(mode: &str, account: Option<&str>) -> Result<Self, String> {
        match mode {
            "daemon" => Ok(Self::Daemon),
            "console_user" => Ok(Self::ConsoleUser),
            "named" => match account.map(str::trim).filter(|a| !a.is_empty()) {
                Some(a) => Ok(Self::Named(a.to_string())),
                None => Err("account_mode `named` was requested without an account".into()),
            },
            other => Err(format!(
                "unknown account_mode {other:?} — refusing rather than guessing"
            )),
        }
    }

    /// A short label for logs and audit records.
    pub fn label(&self) -> String {
        match self {
            Self::Daemon => "daemon".into(),
            Self::ConsoleUser => "console_user".into(),
            Self::Named(a) => format!("named:{a}"),
        }
    }

    /// Does this ask for the daemon's own (privileged) identity?
    pub fn is_privileged(&self) -> bool {
        matches!(self, Self::Daemon)
    }
}

/// Configure `cmd` to run as `who`, or explain why it cannot.
///
/// Returns `Err` rather than silently doing something else — see [`RunAs`].
///
/// `pub(crate)` so the PTY path ([`crate::pty`]) applies the SAME rules rather
/// than growing a second identity model for interactive sessions. Every
/// refusal here — `console_user` with nobody at the screen, `named` on
/// Windows — is a refusal there too, in the same words.
///
/// #3822 — `async`: `console_user` asks who is at the screen
/// ([`console_account`]) at the same point as before, after every gate, and on
/// Linux without holding the caller's async worker. #3853 — and `named` and
/// `console_user` look their account up the same way, off the worker, 1.5 s
/// at most (`unix_priv::session_account`).
pub(crate) async fn apply_run_as(
    cmd: &mut tokio::process::Command,
    who: &RunAs,
) -> Result<(), String> {
    // Only the Unix drop path configures the command. On Windows every
    // non-daemon mode is currently a refusal, so nothing is set — which is the
    // point: refusing configures nothing and spawns nothing.
    #[cfg(not(unix))]
    let _ = &cmd;
    match who {
        RunAs::Daemon => Ok(()),

        #[cfg(unix)]
        RunAs::Named(account) => unix_priv::drop_to(cmd, account).await,
        #[cfg(not(unix))]
        RunAs::Named(account) => Err(format!(
            "cannot run as the local account {account:?}: becoming an arbitrary user on Windows \
             requires that user's credentials, which this daemon does not have and will not ask \
             for. Use account_mode `console_user` for the signed-in user, or `daemon` to accept \
             running as SYSTEM."
        )),

        // Handled before this point by the `win_console` branch in
        // `spawn_and_wait` — the token must be supplied to
        // `CreateProcessAsUserW`, so there is nothing to configure on a
        // `tokio::process::Command`. Reaching here would mean that branch was
        // removed, and running as the daemon instead is exactly the silent
        // escalation this type exists to prevent.
        #[cfg(windows)]
        RunAs::ConsoleUser => Err(
            "internal: console-user sessions must be dispatched to the CreateProcessAsUserW \
             path, not configured on a Command"
                .into(),
        ),
        // FR-97 P5a (D7) — the person at this machine's screen, by the drop a
        // named account takes. A drop, never a gain: refused when nobody is
        // there, when that person is root, and by a daemon that is neither
        // root nor them.
        #[cfg(unix)]
        RunAs::ConsoleUser => {
            unix_priv::drop_to_console(cmd, &console_account().await?, false).await
        }
        #[cfg(not(any(windows, unix)))]
        RunAs::ConsoleUser => {
            Err("account_mode `console_user` has no console to read on this platform".into())
        }
    }
}

/// FR-97 P5b — [`apply_run_as`] for an SSH session, which sshd starts in the
/// account's home: a person (`named`, `console_user`) starts there, the
/// daemon where it is, as before. The `chdir` runs in the child after the
/// drop, as the person, so their own rights decide (a root-squashed NFS home
/// refuses root), and a home they cannot enter leaves the child where it
/// was, `/`, which is sshd's fallback too. Off with
/// `ROOMLERD_SSH_START_IN_HOME=0`. Windows' `console_user` starts in the
/// profile through its own spawn (`win_console`, `pty::windows`).
pub(crate) async fn apply_run_as_at_home(
    cmd: &mut tokio::process::Command,
    who: &RunAs,
) -> Result<(), String> {
    #[cfg(unix)]
    if ssh_starts_in_home() {
        return match who {
            RunAs::Daemon => Ok(()),
            RunAs::Named(account) => unix_priv::drop_to_in(cmd, account, true).await,
            RunAs::ConsoleUser => {
                unix_priv::drop_to_console(cmd, &console_account().await?, true).await
            }
        };
    }
    apply_run_as(cmd, who).await
}

/// FR-97 P5b — does a person's SSH session start in their home? Default on;
/// `ROOMLERD_SSH_START_IN_HOME=0` keeps the old start, the daemon's own
/// directory.
pub(crate) fn ssh_starts_in_home() -> bool {
    tunnel_core::env::flag("SSH_START_IN_HOME", true)
}

/// FR-97 P5a — the account of the person at this machine's screen, for
/// `console_user` off Windows (D7): logind's seat0 on Linux, the owner of
/// `/dev/console` on macOS (`companion::console_user_name`). The error names
/// the mode and why nobody is there.
///
/// #3822 — on Linux, logind and the account database are other processes,
/// and either may not answer (a stopped logind, a stalled SSSD or LDAP). So
/// the person is asked as a received file asks: through the one seat0 lookup
/// in flight (`files::ask_seat0`, on a thread named `seat0-lookup`), awaited
/// from this task, `files::SEAT_LOOKUP_WAIT` (1.5 s) at most, never on the
/// caller's async worker. Only a person's answer is an account
/// ([`console_person`]): no answer in time, or a lookup that failed, refuses
/// with the try-again text, and nothing else ever stands in for the person.
///
/// #3853 — on macOS, who owns `/dev/console` is a `stat` child: asked through
/// one lookup in flight ([`ask_console_owner`], on a thread named
/// `console-owner`), [`ACCOUNT_LOOKUP_WAIT`] (1.5 s) at most, with the same
/// try-again text when it gives no answer ([`console_owner`]).
#[cfg(unix)]
async fn console_account() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    let who = {
        let wait = ACCOUNT_LOOKUP_WAIT;
        // A test stands the console's owner in for its own task, with a
        // lookup in flight of its own.
        #[cfg(test)]
        let asked = match mac_console_stand_in::now() {
            Some(stood) => stood.ask(wait).await,
            None => ask_console_owner(wait).await,
        };
        #[cfg(not(test))]
        let asked = ask_console_owner(wait).await;
        console_owner(asked, wait)
    };
    #[cfg(target_os = "linux")]
    let who = {
        let wait = crate::files::SEAT_LOOKUP_WAIT;
        // A test stands the lookup in for its own task, with a lookup in
        // flight of its own.
        #[cfg(test)]
        let asked = match console_stand_in::now() {
            Some(stood) => stood.ask(wait).await,
            None => crate::files::ask_seat0(wait).await,
        };
        #[cfg(not(test))]
        let asked = crate::files::ask_seat0(wait).await;
        console_person(asked, wait)
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let who: Result<String, String> = Err("this platform has no seat to read".into());
    who.map_err(|why| {
        format!(
            "account_mode `console_user` runs as the person at this machine's screen, and cannot \
             here: {why}"
        )
    })
}

/// #3822 — the account `console_user` runs as, from what the seat0 lookup
/// answered within `wait`: a person's, and nothing else.
///
/// - Nobody at the screen says why, in seat0's own words, as before.
/// - Root at the screen is refused: `console_user` never runs as root.
/// - A lookup that could not tell who is there, failed, or gave no answer in
///   time says to try again (`CANNOT_TELL_WHO_IS_AT_THE_SCREEN`, #3711's
///   words for a received file), with why. The lookup goes on, on its own
///   thread, and a retry asks again.
///
/// No arm gives another account: not root, not the daemon's own, not the
/// person a lookup found before. A seat0 name that resolves to another uid
/// than logind's session is nobody (#3688's rule, `files::seat_of`).
#[cfg(target_os = "linux")]
fn console_person(
    asked: crate::one_in_flight::Asked<crate::files::Seat>,
    wait: std::time::Duration,
) -> Result<String, String> {
    use crate::files::Seat;
    use crate::one_in_flight::Asked;
    use tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN as TRY_AGAIN;
    match asked {
        Asked::Answer(Seat::Person { account, .. }) => Ok(account.name),
        Asked::Answer(Seat::Nobody(why)) => Err(why),
        Asked::Answer(Seat::Root) => Err(
            "root is the person signed in at this machine's screen, and console_user never runs \
             as root; use account_mode `daemon` if running as root is really intended"
                .into(),
        ),
        Asked::Answer(Seat::CannotTell(why)) => {
            tracing::debug!(%why, "exec: who is at seat0 is not known — console_user is refused");
            Err(format!("{TRY_AGAIN} ({why})"))
        }
        Asked::Failed(why) => {
            warn!(%why, "exec: the seat0 lookup failed — console_user is refused, try again");
            Err(format!("{TRY_AGAIN} (the seat0 lookup failed: {why})"))
        }
        Asked::OutOfTime | Asked::Answer(Seat::OutOfTime(_)) => {
            warn!(
                ?wait,
                "exec: who is at seat0 gave no answer in time — console_user is refused, try again"
            );
            Err(format!(
                "{TRY_AGAIN} (logind and the account database gave no answer within {wait:?})"
            ))
        }
    }
}

/// #3853 — who owns `/dev/console` (`companion::console_user_name`, a `stat`
/// child) for exec's and SSH's `console_user` on a Mac, asked from an async
/// task through one lookup in flight on a thread named `console-owner`,
/// `wait` at most: a `stat` that does not return holds that one thread, never
/// the caller's async worker, and the asks that come while it hangs start no
/// other. Only a lookup that began after the question answers it. What no
/// answer means is [`console_owner`]'s to say.
#[cfg(target_os = "macos")]
async fn ask_console_owner(
    wait: std::time::Duration,
) -> crate::one_in_flight::Asked<Result<String, String>> {
    static OWNER: crate::one_in_flight::OneInFlight<Result<String, String>> =
        crate::one_in_flight::OneInFlight::new("console-owner");
    OWNER
        .ask(wait, || {
            crate::companion::console_user_name().map_err(|e| format!("{e:#}"))
        })
        .await
}

/// #3853 — the account `console_user` runs as on a Mac, from what the console
/// owner lookup answered within `wait`: a person's, and nothing else. Nobody
/// at the screen (the login window, a system account) says why, as before; no
/// answer in time, or a lookup that panicked, says to try again
/// (`CANNOT_TELL_WHO_IS_AT_THE_SCREEN`, the words #3822 gives on Linux). The
/// lookup goes on, on its own thread, and a retry asks again.
#[cfg(target_os = "macos")]
fn console_owner(
    asked: crate::one_in_flight::Asked<Result<String, String>>,
    wait: std::time::Duration,
) -> Result<String, String> {
    use crate::one_in_flight::Asked;
    use tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN as TRY_AGAIN;
    match asked {
        Asked::Answer(who) => who,
        Asked::Failed(why) => {
            warn!(%why, "exec: the console owner lookup failed — console_user is refused, try again");
            Err(format!(
                "{TRY_AGAIN} (the console owner lookup failed: {why})"
            ))
        }
        Asked::OutOfTime => {
            warn!(
                ?wait,
                "exec: who owns /dev/console gave no answer in time — console_user is refused, try again"
            );
            Err(format!(
                "{TRY_AGAIN} (`stat /dev/console` gave no answer within {wait:?})"
            ))
        }
    }
}

/// #3822 — the seat0 lookup stood in for `console_user`, for the tasks of one
/// test: what logind and the account database answer, asked where the daemon
/// asks its own. A task-local, so the tests beside it, and the daemon's own
/// lookup, are never stood in.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod console_stand_in {
    use crate::files::Seat;
    use crate::one_in_flight::{Asked, OneInFlight};
    use std::sync::Arc;

    /// A seat0 lookup stood in, with a lookup in flight of its own: one a
    /// test holds up never holds up the tests beside it, which ask the
    /// daemon's (`files::ask_seat0`).
    #[derive(Clone)]
    pub(crate) struct StandIn {
        lookup: Arc<dyn Fn() -> Seat + Send + Sync>,
        flight: Arc<OneInFlight<Seat>>,
    }

    impl StandIn {
        pub(crate) fn new(lookup: impl Fn() -> Seat + Send + Sync + 'static) -> Self {
            Self {
                lookup: Arc::new(lookup),
                flight: Arc::new(OneInFlight::new("seat0-lookup")),
            }
        }

        /// The lookup, asked as `console_account` asks the daemon's: through
        /// its own lookup in flight, `wait` at most.
        pub(super) async fn ask(&self, wait: std::time::Duration) -> Asked<Seat> {
            let lookup = self.lookup.clone();
            self.flight.ask(wait, move || lookup()).await
        }
    }

    tokio::task_local! {
        static STOOD: StandIn;
    }

    /// `run`, its `console_user` lookups asking `stood`.
    pub(crate) async fn asking<F: std::future::Future>(stood: StandIn, run: F) -> F::Output {
        STOOD.scope(stood, run).await
    }

    /// The lookup stood in for this task, if there is one.
    pub(super) fn now() -> Option<StandIn> {
        STOOD.try_with(StandIn::clone).ok()
    }
}

/// #3853 — who owns `/dev/console` (`companion::console_user_name`, a `stat`
/// child) stood in for `console_user` on a Mac, for the tasks of one test. A
/// task-local, so the tests beside it, and the daemon's own lookup, are never
/// stood in.
#[cfg(all(test, target_os = "macos"))]
pub(crate) mod mac_console_stand_in {
    use crate::one_in_flight::{Asked, OneInFlight};
    use std::sync::Arc;

    /// What the console's owner is, or why nobody is.
    type Owner = dyn Fn() -> Result<String, String> + Send + Sync;

    /// The console's owner stood in, with a lookup in flight of its own: one
    /// a test holds up never holds up the tests beside it.
    #[derive(Clone)]
    pub(crate) struct StandIn {
        owner: Arc<Owner>,
        flight: Arc<OneInFlight<Result<String, String>>>,
    }

    impl StandIn {
        pub(crate) fn new(
            owner: impl Fn() -> Result<String, String> + Send + Sync + 'static,
        ) -> Self {
            Self {
                owner: Arc::new(owner),
                flight: Arc::new(OneInFlight::new("console-owner")),
            }
        }

        /// The console's owner, asked as `console_account` asks the daemon's:
        /// through its own lookup in flight, `wait` at most.
        pub(super) async fn ask(&self, wait: std::time::Duration) -> Asked<Result<String, String>> {
            let owner = self.owner.clone();
            self.flight.ask(wait, move || owner()).await
        }
    }

    tokio::task_local! {
        static STOOD: StandIn;
    }

    /// `run`, its `console_user` lookups asking `stood`.
    pub(crate) async fn asking<F: std::future::Future>(stood: StandIn, run: F) -> F::Output {
        STOOD.scope(stood, run).await
    }

    /// The console's owner stood in for this task, if there is one.
    pub(super) fn now() -> Option<StandIn> {
        STOOD.try_with(StandIn::clone).ok()
    }
}

/// FR-97 P3d — a received file lands under the person's home: the lookup that
/// refuses uid 0 finds it.
#[cfg(target_os = "linux")]
pub(crate) use unix_priv::account_home;
/// The recorder's and received files' (FR-97 P3d).
#[cfg(target_os = "linux")]
pub(crate) use unix_priv::account_ids;

/// FR-97 P4b — run `program` itself, with no shell and no command argument, as
/// the user signed in at the console, its stdio raw: `stdin` feeds its input,
/// and both outputs reach `raw` as they are read, UNREDACTED, with no ceiling
/// and no wall clock. `abort` kills its process tree. It starts in the user's
/// profile, where OpenSSH starts it.
///
/// For Roomler SSH's `sftp` subsystem on Windows, where `tokio::process`
/// cannot take a user token. The bytes are a binary protocol, which redaction
/// (`run_streamed`'s stage) would corrupt, and the program is `sftp-server`
/// itself, which no shell may stand in front of. The token is the console
/// session's (`WTSQueryUserToken`), so this works only where the daemon is
/// SYSTEM, the SystemContext worker, and says why anywhere else.
#[cfg(all(windows, feature = "ssh-server"))]
pub(crate) async fn run_console_user_program(
    program: &str,
    stdin: StdinFeed,
    raw: ChunkSink,
    abort: tokio_util::sync::CancellationToken,
) -> ExecOutcome {
    win_console::run_program(
        program,
        Output::Streamed { raw },
        async move { abort.cancelled().await },
        Some(stdin),
    )
    .await
}

/// FR-85 P1e-unix — the recorder's identity on Linux resolves accounts here
/// too, so there is one way an account becomes ids (and uid 0 is refused).
#[cfg(all(target_os = "linux", feature = "recording"))]
pub(crate) use unix_priv::account_name;
/// #3855 — the account database stood in, for the tests of the blocking
/// callers in other modules (Remote Apps, the recorder).
#[cfg(all(test, target_os = "linux"))]
pub(crate) use unix_priv::account_stand_in;
/// Unix privilege drop.
///
/// Split into a "resolve everything first, then apply" shape for one specific
/// reason: the code that runs between `fork` and `exec` must be
/// async-signal-safe, and in a multithreaded process it must not allocate — a
/// malloc lock held by another thread at fork time never gets released in the
/// child. So `getpwnam`/`getgrouplist` (both of which allocate) happen in the
/// parent, and the child only makes bare syscalls over already-owned memory.
/// FR-45's portal helper spawns a *synchronous* child that must become the
/// console user, so the one verified drop is re-exported rather than copied.
/// Deliberately re-exported instead of widening the module: everything else in
/// here — `resolve`, `Account`, `drop_body` — stays private, so the crate has
/// exactly one way to drop privilege and no way to assemble a partial one.
///
/// #3853 — exec's and SSH's sessions resolve their account off the async
/// worker: `session_account` runs the lookup on a thread of its own, one in
/// flight per account name, 1.5 s at most. Still in the parent and still
/// before the fork, so the rule above holds as it was.
///
/// ⚠️ The cfg mirrors its ONE consumer (`capture::portal`) exactly. A helper
/// gated more loosely than the code that uses it is dead on every other lane,
/// and `-D warnings` turns that into a build failure in CI rather than here —
/// the same trap FR-36 hit when a shared helper moved out of a feature-gated
/// module and lost its implicit gate. Widen this only alongside a caller.
///
/// Widened for FR-56 P1: `apps::linux` needs it too, and `apps` is compiled on
/// every Linux build rather than behind `portal-capture` — so the gate is now
/// the platform alone. Both callers are Linux-only, so no other lane sees it.
#[cfg(target_os = "linux")]
pub(crate) use unix_priv::drop_to_std;

/// #3853 — how long an exec or an SSH session waits for the account database
/// to resolve the account it runs as (`named`, and `console_user` after the
/// seat lookup): `files::SEAT_LOOKUP_WAIT`'s 1.5 s. On a Mac it also bounds
/// `console_user`'s look at who owns `/dev/console`.
#[cfg(unix)]
pub(crate) const ACCOUNT_LOOKUP_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// #3853 — the try-again words of a refusal whose account the account
/// database did not resolve: no answer in time, or a lookup that failed.
#[cfg(unix)]
pub(crate) const ACCOUNT_LOOKUP_TRY_AGAIN: &str =
    "Could not look up the account to run as in this computer's account database. Try again.";

#[cfg(unix)]
mod unix_priv {
    use crate::one_in_flight::{Asked, OneInFlightPerKey};
    use std::ffi::CString;

    /// A resolved local account: everything the child needs, pre-computed.
    ///
    /// `Debug` is for the tests' `unwrap_err()`; nothing secret lives here —
    /// uid, gid, group list and home path are all readable from `/etc/passwd`
    /// by anyone on the box. #3853 — `Clone`: one lookup's answer is shared
    /// by every session that asked for the account while it ran.
    #[derive(Debug, Clone)]
    struct Account {
        uid: libc::uid_t,
        gid: libc::gid_t,
        groups: Vec<libc::gid_t>,
        home: String,
        name: String,
    }

    /// #3853 — why an account did not resolve.
    #[derive(Debug, Clone)]
    enum Unresolved {
        /// The account database answered, and the name is not an account a
        /// session may run as: a NUL byte, no such account, uid 0. The same
        /// words as ever; asking again gives the same answer.
        Refused(String),
        /// The lookup itself failed: the account database returned an error
        /// (`getpwnam_r` other than not found). Asking again may answer.
        Failed(String),
    }

    impl Unresolved {
        #[cfg(test)]
        fn into_text(self) -> String {
            match self {
                Self::Refused(why) | Self::Failed(why) => why,
            }
        }
    }

    /// Look up an account by name, inline: [`lookup`], its refusal in
    /// words. #3855 — the tests' only: every caller in the daemon asks
    /// through a lookup in flight ([`account_blocking`], `session_account`).
    #[cfg(test)]
    fn resolve(account: &str) -> Result<Account, String> {
        lookup(account).map_err(Unresolved::into_text)
    }

    /// #3855 — the account of a caller on a blocking thread of its own:
    /// `drop_to_std` (Remote Apps on a person's desktop, the recorder's
    /// launch, the portal's session helper, the tray's session environment)
    /// and `account_ids` / `account_home` (the recorder's and received files'
    /// identity). [`lookup`] through the same lookup in flight for the
    /// account's name as exec's and SSH's ([`ACCOUNTS`]), waited for
    /// [`super::ACCOUNT_LOOKUP_WAIT`] (1.5 s) at most, its answer or refusal
    /// as [`in_time`] gives them. While the account database hangs, the asks
    /// for an account hold that one lookup's thread, however many there are,
    /// and each caller's own thread no longer than the wait.
    #[cfg(target_os = "linux")]
    fn account_blocking(account: &str) -> Result<Account, String> {
        let wait = super::ACCOUNT_LOOKUP_WAIT;
        let name = account.to_string();
        // A test stands the account database in for its own thread, with
        // lookups in flight of its own.
        #[cfg(test)]
        let asked = match account_stand_in::here() {
            Some(stood) => stood.ask_blocking(name, wait),
            None => ACCOUNTS.ask_blocking(name.clone(), wait, move || lookup(&name)),
        };
        #[cfg(not(test))]
        let asked = ACCOUNTS.ask_blocking(name.clone(), wait, move || lookup(&name));
        in_time(asked, account, wait)
    }

    /// Look up an account by name (`getpwnam_r`, then `getgrouplist`): the
    /// account, or why not. Blocking, for as long as the account database
    /// takes: exec and SSH call it only off the async worker
    /// ([`session_account`]).
    fn lookup(account: &str) -> Result<Account, Unresolved> {
        let c_name = CString::new(account).map_err(|_| {
            Unresolved::Refused(format!("account name {account:?} contains a NUL byte"))
        })?;

        // `getpwnam_r` with a buffer we grow rather than `getpwnam`, which
        // returns a pointer into static storage another thread can overwrite.
        // `libc::c_char`, NOT `i8`: it is `u8` on aarch64 Linux, and the fleet
        // ships an aarch64 .deb. That target is only built at RELEASE-TAG
        // time, so hardcoding `i8` here would compile clean in CI and break a
        // release.
        let mut buf = vec![0 as libc::c_char; 1024];
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        loop {
            let rc = unsafe {
                libc::getpwnam_r(
                    c_name.as_ptr(),
                    &mut pwd,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut result,
                )
            };
            if rc == libc::ERANGE && buf.len() < 64 * 1024 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if rc != 0 {
                return Err(Unresolved::Failed(format!(
                    "looking up local account {account:?} failed: {}",
                    std::io::Error::from_raw_os_error(rc)
                )));
            }
            break;
        }
        if result.is_null() {
            return Err(Unresolved::Refused(format!(
                "no local account named {account:?} on this host"
            )));
        }

        let uid = pwd.pw_uid;
        let gid = pwd.pw_gid;

        // Refuse uid 0 through this path. Not because running as root is
        // impossible — `RunAs::Daemon` already is root here — but because it
        // must be an explicit choice in the policy rather than a side effect
        // of naming an account that happens to be uid 0.
        if uid == 0 {
            return Err(Unresolved::Refused(format!(
                "account {account:?} is uid 0; use account_mode `daemon` if running as root is \
                 really intended"
            )));
        }

        let home = unsafe { cstr_to_string(pwd.pw_dir) };

        // Supplementary groups, resolved HERE because getgrouplist allocates.
        let mut ngroups: libc::c_int = 32;
        let mut groups: Vec<libc::gid_t> = vec![0; ngroups as usize];
        loop {
            let rc = unsafe {
                libc::getgrouplist(
                    c_name.as_ptr(),
                    gid as _,
                    groups.as_mut_ptr() as *mut _,
                    &mut ngroups,
                )
            };
            if rc >= 0 {
                groups.truncate(ngroups.max(0) as usize);
                break;
            }
            if ngroups as usize <= groups.len() || ngroups > 4096 {
                // No progress, or an unreasonable answer: fall back to the
                // primary group alone rather than looping. A session with only
                // its primary group is degraded, not unsafe.
                groups = vec![gid];
                break;
            }
            groups.resize(ngroups as usize, 0);
        }
        // SAFETY: sysconf takes a constant and touches no memory of ours.
        let groups = within_ngroups_max(groups, unsafe { libc::sysconf(libc::_SC_NGROUPS_MAX) });

        Ok(Account {
            uid,
            gid,
            groups,
            home,
            name: account.to_string(),
        })
    }

    /// FR-90 P1h-3 — no more supplementary groups than this system's
    /// `setgroups` takes (`max`, its `NGROUPS_MAX`): it refuses the whole list
    /// when it is longer. That is 16 on macOS, where an account's list easily
    /// runs past it: a tart VM's `admin` is in 17 groups. Field-found: every
    /// agent session on a Mac failed "starting the harness: Invalid argument
    /// (os error 22)", and so would exec, SSH and the PTY as such an account.
    /// The list keeps its order (`getgrouplist` puts the primary group first)
    /// and loses its tail, so the child holds fewer groups, never more. A
    /// `max` the system did not give (sysconf's -1, or 0) changes nothing.
    fn within_ngroups_max(mut groups: Vec<libc::gid_t>, max: libc::c_long) -> Vec<libc::gid_t> {
        if let Ok(max) = usize::try_from(max)
            && max > 0
            && groups.len() > max
        {
            groups.truncate(max);
        }
        groups
    }

    /// FR-85 P1e-unix — an account's uid, primary gid and supplementary
    /// groups, resolved as [`lookup`] resolves them (uid 0 refused). #3855 —
    /// through [`account_blocking`], 1.5 s at most.
    #[cfg(target_os = "linux")]
    pub(crate) fn account_ids(
        account: &str,
    ) -> Result<(libc::uid_t, libc::gid_t, Vec<libc::gid_t>), String> {
        let a = account_blocking(account)?;
        Ok((a.uid, a.gid, a.groups))
    }

    /// FR-97 P3d — an account's home directory, resolved as [`lookup`]
    /// resolves it (uid 0 refused, so nothing is ever pointed at root's home).
    /// #3855 — through [`account_blocking`], 1.5 s at most.
    #[cfg(target_os = "linux")]
    pub(crate) fn account_home(account: &str) -> Result<std::path::PathBuf, String> {
        Ok(std::path::PathBuf::from(account_blocking(account)?.home))
    }

    /// #3855 — the recorder's uid lookups in flight, one per uid, each on a
    /// thread named `account-lookup`, as [`ACCOUNTS`] is per name.
    #[cfg(all(target_os = "linux", feature = "recording"))]
    static NAMES: OneInFlightPerKey<libc::uid_t, Result<String, Unresolved>> =
        OneInFlightPerKey::new("account-lookup");

    /// FR-85 P1e-unix — the name of the account with `uid`, for the
    /// recorder, which is handed a uid. #3855 — [`name_of`] through the one
    /// lookup in flight for that uid ([`NAMES`]), waited for
    /// [`super::ACCOUNT_LOOKUP_WAIT`] (1.5 s) at most from the caller's
    /// blocking thread; no answer in time, or an error from the account
    /// database, is refused with the try-again words.
    #[cfg(all(target_os = "linux", feature = "recording"))]
    pub(crate) fn account_name(uid: libc::uid_t) -> Result<String, String> {
        use super::ACCOUNT_LOOKUP_TRY_AGAIN as TRY_AGAIN;
        let wait = super::ACCOUNT_LOOKUP_WAIT;
        #[cfg(test)]
        let asked = match account_stand_in::here() {
            Some(stood) => stood.ask_name_blocking(uid, wait),
            None => NAMES.ask_blocking(uid, wait, move || name_of(uid)),
        };
        #[cfg(not(test))]
        let asked = NAMES.ask_blocking(uid, wait, move || name_of(uid));
        let why = match asked {
            Asked::Answer(Ok(name)) => return Ok(name),
            Asked::Answer(Err(Unresolved::Refused(why))) => return Err(why),
            Asked::Answer(Err(Unresolved::Failed(why))) => why,
            Asked::Failed(why) => format!("the account lookup failed: {why}"),
            Asked::OutOfTime => format!("the account database gave no answer within {wait:?}"),
        };
        tracing::warn!(
            uid, %why,
            "the account with this uid was not looked up — refused, try again"
        );
        Err(format!("cannot resolve uid {uid}: {TRY_AGAIN} ({why})"))
    }

    /// The name of the account with `uid` (`getpwuid_r`, the buffer grown as
    /// [`lookup`] grows its own): the lookup itself, blocking for as long as
    /// the account database takes. No such account is a refusal; an error
    /// from the account database is a failed lookup.
    #[cfg(all(target_os = "linux", feature = "recording"))]
    fn name_of(uid: libc::uid_t) -> Result<String, Unresolved> {
        let mut buf = vec![0 as libc::c_char; 1024];
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        loop {
            // SAFETY: every pointer is to memory this frame owns, sized as
            // passed; the answer points into `buf`, read before it moves.
            let rc = unsafe {
                libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result)
            };
            if rc == libc::ERANGE && buf.len() < 64 * 1024 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if rc != 0 {
                return Err(Unresolved::Failed(format!(
                    "looking up uid {uid} failed: {}",
                    std::io::Error::from_raw_os_error(rc)
                )));
            }
            break;
        }
        if result.is_null() {
            return Err(Unresolved::Refused(format!(
                "no local account has uid {uid}"
            )));
        }
        // SAFETY: `pw_name` points into `buf`, which is still alive.
        Ok(unsafe { cstr_to_string(pwd.pw_name) })
    }

    unsafe fn cstr_to_string(p: *const libc::c_char) -> String {
        if p.is_null() {
            return String::new();
        }
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    }

    /// #3853 — the account lookups of exec's and SSH's sessions in flight,
    /// one per account name, each on a thread named `account-lookup`
    /// (`/proc/<pid>/task/*/comm` shows it). #3855 — and of the callers on
    /// blocking threads ([`account_blocking`]): an ask for `ana` from an exec
    /// and one from the recorder's launch share one lookup.
    static ACCOUNTS: OneInFlightPerKey<String, Result<Account, Unresolved>> =
        OneInFlightPerKey::new("account-lookup");

    /// #3853 — the account an exec or an SSH session runs as (`named`, and
    /// `console_user` after the seat lookup), resolved off the async worker:
    /// [`lookup`] on a thread of its own, through the one lookup in flight
    /// for this account's name ([`ACCOUNTS`]), awaited from the caller's task
    /// [`super::ACCOUNT_LOOKUP_WAIT`] (1.5 s) at most.
    ///
    /// - **Keyed by the name**, exactly as it is looked up: `named:ana` and a
    ///   `console_user` session whose person is `ana` share one lookup. While
    ///   the account database hangs, the asks for an account hold one thread,
    ///   however many there are.
    /// - **Only a lookup that began after this question answers it**
    ///   (`one_in_flight`'s rule): one already running is waited out, and its
    ///   answer, older than the question, is never taken.
    /// - **Still in the parent, before the fork**: the [`Account`] crosses to
    ///   this task and the child only makes bare syscalls over memory the
    ///   drop already owns (`drop_body`), as before.
    ///
    /// What came back, or did not, becomes the account or the refusal in
    /// [`in_time`].
    async fn session_account(account: &str) -> Result<Account, String> {
        let wait = super::ACCOUNT_LOOKUP_WAIT;
        let name = account.to_string();
        // A test stands the account database in for its own task, with
        // lookups in flight of its own.
        #[cfg(test)]
        let asked = match account_stand_in::now() {
            Some(stood) => stood.ask(name, wait).await,
            None => {
                ACCOUNTS
                    .ask(name.clone(), wait, move || lookup(&name))
                    .await
            }
        };
        #[cfg(not(test))]
        let asked = ACCOUNTS
            .ask(name.clone(), wait, move || lookup(&name))
            .await;
        in_time(asked, account, wait)
    }

    /// #3853 — what the account lookup answered within `wait`, as the
    /// account a session runs as: only an account it resolved.
    ///
    /// - A name the account database refused (no such account, uid 0, a NUL
    ///   byte) is refused in the words it always had.
    /// - No answer in time, an error from the account database, or a lookup
    ///   that panicked says to try again (`ACCOUNT_LOOKUP_TRY_AGAIN`), with
    ///   why and the account's name. The lookup goes on, on its own thread,
    ///   and a retry asks again.
    ///
    /// No arm gives another account: not root, not the daemon's own, not an
    /// account a lookup resolved before the question.
    fn in_time(
        asked: Asked<Result<Account, Unresolved>>,
        account: &str,
        wait: std::time::Duration,
    ) -> Result<Account, String> {
        use super::ACCOUNT_LOOKUP_TRY_AGAIN as TRY_AGAIN;
        let why = match asked {
            Asked::Answer(Ok(acct)) => return Ok(acct),
            Asked::Answer(Err(Unresolved::Refused(why))) => return Err(why),
            Asked::Answer(Err(Unresolved::Failed(why))) => why,
            Asked::Failed(why) => format!("the account lookup failed: {why}"),
            Asked::OutOfTime => {
                format!("the account database gave no answer within {wait:?}")
            }
        };
        tracing::warn!(
            %account, %why,
            "the account to run as was not looked up — refused, try again"
        );
        Err(format!("cannot run as {account:?}: {TRY_AGAIN} ({why})"))
    }

    /// #3853 — the account database stood in for the account lookups of
    /// exec's and SSH's sessions, for the tasks of one test: before each real
    /// lookup (`getpwnam_r`, `getgrouplist`), `database` holds it (a stalled
    /// SSSD), fails it (`Err`: the account database answered with an error)
    /// or lets it run (`Ok`). A task-local, so the tests beside it, and the
    /// daemon's own lookups, are never stood in.
    #[cfg(test)]
    pub(crate) mod account_stand_in {
        use super::{Account, Unresolved, lookup};
        use crate::one_in_flight::{Asked, OneInFlightPerKey};
        use std::sync::Arc;

        /// What the account database does with a lookup of an account.
        type Database = dyn Fn(&str) -> Result<(), String> + Send + Sync;

        /// Lookups in flight, one per account name, as the daemon's.
        type Lookups = OneInFlightPerKey<String, Result<Account, Unresolved>>;

        /// #3855 — uid lookups in flight, one per uid, as the daemon's.
        #[cfg(all(target_os = "linux", feature = "recording"))]
        type Names = OneInFlightPerKey<libc::uid_t, Result<String, Unresolved>>;

        /// The account database stood in, with lookups in flight of its own:
        /// one a test holds up never holds up the tests beside it, which ask
        /// the daemon's (`ACCOUNTS`).
        #[derive(Clone)]
        pub(crate) struct StandIn {
            database: Arc<Database>,
            lookups: &'static Lookups,
            #[cfg(all(target_os = "linux", feature = "recording"))]
            names: &'static Names,
        }

        impl StandIn {
            pub(crate) fn new(
                database: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
            ) -> Self {
                Self {
                    database: Arc::new(database),
                    lookups: Box::leak(Box::new(OneInFlightPerKey::new("account-lookup"))),
                    #[cfg(all(target_os = "linux", feature = "recording"))]
                    names: Box::leak(Box::new(OneInFlightPerKey::new("account-lookup"))),
                }
            }

            /// `account` looked up as `session_account` looks it up: the
            /// account database asked first (its `Err` is a failed lookup),
            /// then the real lookup, through this stand-in's own lookups in
            /// flight, `wait` at most.
            pub(super) async fn ask(
                &self,
                account: String,
                wait: std::time::Duration,
            ) -> Asked<Result<Account, Unresolved>> {
                let database = self.database.clone();
                let key = account.clone();
                self.lookups
                    .ask(key, wait, move || {
                        database(&account).map_err(Unresolved::Failed)?;
                        lookup(&account)
                    })
                    .await
            }

            /// #3855 — [`Self::ask`] from a blocking thread
            /// (`account_blocking`), through the same lookups in flight: an
            /// ask from a blocking thread and one from a task share a lookup.
            #[cfg(target_os = "linux")]
            pub(super) fn ask_blocking(
                &self,
                account: String,
                wait: std::time::Duration,
            ) -> Asked<Result<Account, Unresolved>> {
                let database = self.database.clone();
                let key = account.clone();
                self.lookups.ask_blocking(key, wait, move || {
                    database(&account).map_err(Unresolved::Failed)?;
                    lookup(&account)
                })
            }

            /// #3855 — `account_name`'s lookup of `uid`, the account
            /// database asked about `uid N` first, through this stand-in's
            /// own uid lookups in flight, `wait` at most.
            #[cfg(all(target_os = "linux", feature = "recording"))]
            pub(super) fn ask_name_blocking(
                &self,
                uid: libc::uid_t,
                wait: std::time::Duration,
            ) -> Asked<Result<String, Unresolved>> {
                let database = self.database.clone();
                self.names.ask_blocking(uid, wait, move || {
                    database(&format!("uid {uid}")).map_err(Unresolved::Failed)?;
                    super::name_of(uid)
                })
            }
        }

        tokio::task_local! {
            static STOOD: StandIn;
        }

        /// `run`, its account lookups asking `stood`.
        pub(crate) async fn asking<F: std::future::Future>(stood: StandIn, run: F) -> F::Output {
            STOOD.scope(stood, run).await
        }

        /// The account database stood in for this task, if there is one.
        pub(super) fn now() -> Option<StandIn> {
            STOOD.try_with(StandIn::clone).ok()
        }

        #[cfg(target_os = "linux")]
        std::thread_local! {
            /// #3855 — the account database stood in for the blocking
            /// lookups of one thread ([`blocking`]).
            static HERE: std::cell::RefCell<Option<StandIn>> =
                const { std::cell::RefCell::new(None) };
        }

        /// #3855 — `run` on THIS thread, its blocking account lookups
        /// (`drop_to_std`, `account_ids`, `account_home`, `account_name`)
        /// asking `stood`. What stood here before comes back after.
        #[cfg(target_os = "linux")]
        pub(crate) fn blocking<R>(stood: &StandIn, run: impl FnOnce() -> R) -> R {
            /// Puts back what stood here before, however `run` ends.
            struct Restore(Option<StandIn>);
            impl Drop for Restore {
                fn drop(&mut self) {
                    let before = self.0.take();
                    HERE.with(|here| *here.borrow_mut() = before);
                }
            }
            let _restore = Restore(HERE.with(|here| here.replace(Some(stood.clone()))));
            run()
        }

        /// #3855 — the account database stood in for this thread, if there
        /// is one.
        #[cfg(target_os = "linux")]
        pub(super) fn here() -> Option<StandIn> {
            HERE.with(|here| here.borrow().clone())
        }
    }

    /// The drop itself, as a closure a `Command` of either flavour installs.
    ///
    /// Extracted so this body exists exactly ONCE. A second copy would be a
    /// second place to get the ordering below wrong, and — worse — a fix
    /// applied to one copy would silently miss the other, in code whose
    /// failure mode is a child that runs with more privilege than intended
    /// while looking entirely healthy.
    ///
    /// SAFETY: every statement is an async-signal-safe syscall over memory
    /// owned by the closure. No allocation, no locks — see the module docs.
    fn drop_body(acct: &Account) -> impl FnMut() -> std::io::Result<()> + Send + Sync + 'static {
        let (uid, gid) = (acct.uid, acct.gid);
        let groups = acct.groups.clone();
        move || {
            // ORDER IS LOAD-BEARING. Supplementary groups and the primary
            // gid must be set BEFORE the uid: after `setuid` the process
            // no longer has the privilege to change either, so a reversed
            // order silently leaves the child in root's groups. That is
            // the classic privilege-retention bug, and it looks like a
            // successful drop from the outside.
            // `as _` on the count: Linux takes `size_t`, macOS takes
            // `c_int`. Same release-only-build reasoning as the buffer
            // above — macOS agent builds happen at tag time, not in CI.
            if unsafe { libc::setgroups(groups.len() as _, groups.as_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if unsafe { libc::setgid(gid) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if unsafe { libc::setuid(uid) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Verify rather than assume. `setuid` can succeed partially in
            // some configurations, and a command that runs with more
            // privilege than intended must never start.
            if unsafe { libc::getuid() } != uid || unsafe { libc::geteuid() } != uid {
                return Err(std::io::Error::other("privilege drop did not take effect"));
            }
            Ok(())
        }
    }

    /// The environment a shell needs to behave as that user. Without HOME the
    /// shell writes history and dotfiles into the daemon's home — as the wrong
    /// user, usually failing, occasionally succeeding, which is worse.
    ///
    /// Two near-identical copies below rather than a generic: `tokio`'s and
    /// `std`'s `Command` share no trait, and the three lines carry no
    /// invariant. The part that DOES carry one is `drop_body`, and that is
    /// shared.
    ///
    /// Resolve `account` and arrange for the child to become it.
    /// `pre_exec` here is tokio's own inherent method on `Command`; the
    /// `CommandExt` import that `drop_to_std` needs does not affect it,
    /// because an inherent method wins over a trait method.
    ///
    /// #3853 — `async`: the account is looked up off the caller's worker,
    /// 1.5 s at most ([`session_account`]), and a refusal configures nothing.
    pub(super) async fn drop_to(
        cmd: &mut tokio::process::Command,
        account: &str,
    ) -> Result<(), String> {
        drop_to_in(cmd, account, false).await
    }

    /// [`drop_to`], and with `at_home` (FR-97 P5b) the child starts in the
    /// account's home ([`start_in_home`]).
    pub(super) async fn drop_to_in(
        cmd: &mut tokio::process::Command,
        account: &str,
        at_home: bool,
    ) -> Result<(), String> {
        let acct = session_account(account).await?;
        cmd.env("HOME", &acct.home)
            .env("USER", &acct.name)
            .env("LOGNAME", &acct.name);
        // SAFETY: see `drop_body`.
        unsafe { cmd.pre_exec(drop_body(&acct)) };
        if at_home {
            start_in_home(cmd, &acct);
        }
        Ok(())
    }

    /// FR-97 P5a — [`drop_to`] for `console_user`: `account` is the person at
    /// the screen. A root daemon drops to them. A daemon already running as
    /// them (a per-user install whose owner is at the screen) runs the
    /// command as itself, which changes no identity, and could not drop
    /// anyway: `setgroups` needs root even to keep its own groups. Any other
    /// daemon cannot become them, and says so. uid 0 is refused by
    /// [`lookup`], as for a named account. With `at_home` (P5b) the child
    /// starts in their home. #3853 — their account is looked up off the
    /// caller's worker, 1.5 s at most ([`session_account`]).
    pub(super) async fn drop_to_console(
        cmd: &mut tokio::process::Command,
        account: &str,
        at_home: bool,
    ) -> Result<(), String> {
        let acct = session_account(account).await?;
        // SAFETY: `geteuid` reads the caller's own credentials; it cannot fail.
        let must_drop = console_drop(unsafe { libc::geteuid() }, &acct)?;
        cmd.env("HOME", &acct.home)
            .env("USER", &acct.name)
            .env("LOGNAME", &acct.name);
        if must_drop {
            // SAFETY: see `drop_body`.
            unsafe { cmd.pre_exec(drop_body(&acct)) };
        }
        if at_home {
            start_in_home(cmd, &acct);
        }
        Ok(())
    }

    /// FR-97 P5b — the child starts in `acct`'s home, as sshd starts a
    /// session. Registered AFTER the drop, so it runs as the person: their
    /// own rights decide whether they may enter it (a root-squashed NFS home
    /// refuses root, and would have failed the spawn had the parent's
    /// `current_dir` tried it as root). A home they cannot enter leaves the
    /// child where it was, the daemon's directory, which is sshd's fallback
    /// too; the parent says so in the log when the home is plainly missing.
    /// Async-signal-safe: one syscall over memory the closure owns.
    fn start_in_home(cmd: &mut tokio::process::Command, acct: &Account) {
        if acct.home.is_empty() {
            return;
        }
        if !std::path::Path::new(&acct.home).is_dir() {
            tracing::warn!(
                account = %acct.name, home = %acct.home,
                "the account's home is missing: the session starts in the daemon's directory"
            );
        }
        let Ok(home) = CString::new(acct.home.as_str()) else {
            return;
        };
        // SAFETY: `chdir` over a string the closure owns; its result is
        // deliberately ignored (the fallback above).
        unsafe {
            cmd.pre_exec(move || {
                let _ = libc::chdir(home.as_ptr());
                Ok(())
            })
        };
    }

    /// The pure half of [`drop_to_console`]: must a daemon running as
    /// `daemon` drop to `acct` (`true`), or is it already them (`false`)?
    fn console_drop(daemon: libc::uid_t, acct: &Account) -> Result<bool, String> {
        if daemon == 0 {
            return Ok(true);
        }
        if daemon == acct.uid {
            return Ok(false);
        }
        Err(format!(
            "account_mode `console_user` would run as {}, the person at this machine's screen, \
             and this daemon runs as uid {daemon}, not root, so it cannot become them",
            acct.name
        ))
    }

    /// The same drop for a synchronous `std::process::Command`.
    ///
    /// FR-45's portal helper needs it: that spawn happens on the capture
    /// cascade's synchronous path, and it must reach the console user's
    /// session bus. Going through this rather than a bare `CommandExt::uid`
    /// is the whole point — `uid()` alone leaves the child holding root's
    /// supplementary groups, which is precisely the retention bug `drop_body`
    /// documents. One privilege story, as with exec / pty / sftp.
    ///
    /// #3855 — the account is looked up through [`account_blocking`], 1.5 s
    /// at most, still in the parent and before the fork: no answer in time
    /// configures nothing and says to try again.
    ///
    /// Gated to match its consumer — see the re-export above for why.
    #[cfg(target_os = "linux")]
    pub(crate) fn drop_to_std(
        cmd: &mut std::process::Command,
        account: &str,
    ) -> Result<(), String> {
        use std::os::unix::process::CommandExt as _;
        let acct = account_blocking(account)?;
        cmd.env("HOME", &acct.home)
            .env("USER", &acct.name)
            .env("LOGNAME", &acct.name);
        // SAFETY: see `drop_body`.
        unsafe { cmd.pre_exec(drop_body(&acct)) };
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// FR-97 P5b — a session's child starts in its account's home, and a
        /// home it cannot enter leaves it where it was rather than failing the
        /// spawn (sshd's fallback). The real `chdir`, in a real child.
        #[tokio::test]
        async fn a_session_starts_in_its_home_or_where_it_was() {
            async fn pwd(home: &str) -> String {
                let acct = Account {
                    uid: 0,
                    gid: 0,
                    groups: vec![],
                    home: home.into(),
                    name: "p5b".into(),
                };
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", "pwd -P"]).current_dir("/");
                start_in_home(&mut cmd, &acct);
                let out = cmd.output().await.expect("spawn");
                assert!(out.status.success(), "{out:?}");
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
            let home = std::env::temp_dir().join(format!("p5b-home-{}", std::process::id()));
            std::fs::create_dir_all(&home).unwrap();
            let real = std::fs::canonicalize(&home).unwrap();
            assert_eq!(pwd(home.to_str().unwrap()).await, real.to_str().unwrap());
            assert_eq!(
                pwd("/definitely/not/a/home-p5b").await,
                "/",
                "a home it cannot enter leaves it where it was"
            );
            std::fs::remove_dir_all(&home).ok();
        }

        /// FR-97 P5a — `console_user` is a drop, never a gain: a root daemon
        /// drops to the person at the screen, a daemon that is that person
        /// runs as itself, and any other daemon is refused in words that name
        /// the mode and the person.
        #[test]
        fn console_user_drops_from_root_runs_as_itself_and_refuses_otherwise() {
            let person = Account {
                uid: 1000,
                gid: 1000,
                groups: vec![1000, 27],
                home: "/home/ana".into(),
                name: "ana".into(),
            };
            assert_eq!(console_drop(0, &person), Ok(true), "root drops");
            assert_eq!(console_drop(1000, &person), Ok(false), "ana is ana");
            let refused = console_drop(1001, &person).unwrap_err();
            assert!(refused.contains("`console_user`"), "{refused}");
            assert!(refused.contains("would run as ana"), "{refused}");
            assert!(refused.contains("uid 1001, not root"), "{refused}");
        }

        /// FR-90 P1h-3 — a group list longer than the system's NGROUPS_MAX
        /// (16 on macOS) loses its tail, in order; a shorter one, or a limit
        /// the system did not give, is untouched; and this host's own limit
        /// is one `setgroups` takes.
        #[test]
        fn a_group_list_is_cut_to_what_setgroups_takes() {
            let seventeen: Vec<libc::gid_t> = (100..117).collect();
            assert_eq!(
                within_ngroups_max(seventeen.clone(), 16),
                (100..116).collect::<Vec<_>>()
            );
            assert_eq!(within_ngroups_max(seventeen.clone(), 65536), seventeen);
            assert_eq!(within_ngroups_max(seventeen.clone(), -1), seventeen);
            assert_eq!(within_ngroups_max(seventeen.clone(), 0), seventeen);
            assert_eq!(within_ngroups_max(vec![20], 16), vec![20]);
            // SAFETY: sysconf takes a constant and touches no memory of ours.
            let here = unsafe { libc::sysconf(libc::_SC_NGROUPS_MAX) };
            assert!(here > 0, "this host gives an NGROUPS_MAX: {here}");
            #[cfg(target_os = "macos")]
            assert_eq!(here, 16, "macOS's NGROUPS_MAX");
        }

        #[test]
        fn root_is_refused_through_the_named_path() {
            // uid 0 by any name must be an explicit `daemon`, never a side
            // effect of naming an account.
            match resolve("root") {
                Err(e) => assert!(e.contains("uid 0"), "unexpected refusal: {e}"),
                Ok(_) => panic!("resolving root as a named account must be refused"),
            }
        }

        #[test]
        fn a_missing_account_is_named_in_the_error() {
            let e = resolve("definitely-not-a-real-account-xyz").unwrap_err();
            assert!(e.contains("no local account"), "unexpected error: {e}");
        }

        #[test]
        fn an_account_with_a_nul_byte_is_refused() {
            let e = resolve("na\0me").unwrap_err();
            assert!(e.contains("NUL"), "unexpected error: {e}");
        }

        /// The primary group is always in the list handed to `setgroups`, so a
        /// child can never end up with fewer privileges than its own group.
        #[test]
        fn a_resolvable_account_carries_its_primary_group() {
            // `nobody` exists on essentially every Linux image, including the
            // CI runner. Skip rather than fail where it doesn't.
            let Ok(acct) = resolve("nobody") else {
                return;
            };
            assert!(acct.uid != 0);
            assert!(
                acct.groups.contains(&acct.gid),
                "primary gid {} missing from {:?}",
                acct.gid,
                acct.groups
            );
        }
    }
}

/// Serialises + bounds every exec on this device.
pub struct ExecEngine {
    sem: Arc<Semaphore>,
    inflight: Mutex<HashMap<String, oneshot::Sender<()>>>,
    /// FR-163 P2 — the Fleet RPC requests a cancel withdraws before they run
    /// ([`Withdrawal`]), by request id.
    withdrawals: Arc<Withdrawals>,
}

impl Default for ExecEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecEngine {
    pub fn new() -> Self {
        Self {
            sem: Arc::new(Semaphore::new(exec_limits::MAX_CONCURRENT_PER_AGENT)),
            inflight: Mutex::new(HashMap::new()),
            withdrawals: Arc::default(),
        }
    }

    /// Cancel an in-flight request. Returns whether one was found. The run
    /// itself still answers with an `ExecOutcome` carrying `error`, so a
    /// cancelled caller is never left waiting.
    pub async fn cancel(&self, request_id: &str) -> bool {
        match self.inflight.lock().await.remove(request_id) {
            Some(tx) => {
                let _ = tx.send(());
                true
            }
            None => false,
        }
    }

    /// FR-163 P2 — make the Fleet RPC request `request_id` withdrawable from
    /// now until the returned [`Withdrawal`] drops: a cancel for it
    /// ([`Self::withdraw`]) then ends it at whatever point it has reached.
    /// Taken before the device's person is asked, and held until the request
    /// is answered.
    pub fn withdrawable(&self, request_id: &str) -> Withdrawal {
        let token = tokio_util::sync::CancellationToken::new();
        self.withdrawals
            .map()
            .insert(request_id.to_string(), token.clone());
        Withdrawal {
            withdrawals: self.withdrawals.clone(),
            request_id: request_id.to_string(),
            token,
        }
    }

    /// FR-163 P2 — `rc:rpc.cancel`'s first step: withdraw `request_id` if it
    /// has not run yet. Synchronous, so it is done before anything the cancel
    /// spawns: a run that registers after the cancel looked for it still
    /// sees the withdrawal ([`Self::run_fed`]). Returns whether the request
    /// was withdrawable.
    pub fn withdraw(&self, request_id: &str) -> bool {
        match self.withdrawals.map().get(request_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Whether `request_id` was withdrawn ([`Self::withdraw`]).
    fn withdrawn(&self, request_id: &str) -> bool {
        self.withdrawals
            .map()
            .get(request_id)
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    }

    /// Run one command to completion (or timeout / cancel). Its stdin is
    /// empty (NUL / `/dev/null`), which is what Fleet RPC has always given.
    pub async fn run(&self, req: ExecRequest, redactor: &Redactor) -> ExecOutcome {
        self.run_fed(req, redactor, None).await
    }

    /// [`run`](Self::run), with the command's stdin fed from `stdin` when it
    /// is `Some`: every chunk in order, then end-of-input when the sender is
    /// dropped. Roomler SSH passes the client's stdin here, so
    /// `ssh node 'cat > f' < file` and `tar c . | ssh node 'tar x'` work.
    /// Before, the command read NUL and the client's bytes were dropped
    /// without a word.
    ///
    /// Everything else is unchanged: the same timeout, output ceiling,
    /// redaction and tree-kill. Output is still buffered, so a command that
    /// PROMPTS waits for input the caller cannot see; `ssh -n` is the answer
    /// for commands that must not read stdin.
    pub async fn run_fed(
        &self,
        req: ExecRequest,
        redactor: &Redactor,
        stdin: Option<StdinFeed>,
    ) -> ExecOutcome {
        // FR-55 — hold the machine awake for as long as this command runs.
        // Dropped on EVERY return below (timeout, refusal, spawn failure, a
        // clean exit), which is why it is a guard and not a pair of calls.
        let _awake = crate::power::ActivityGuard::new(crate::power::shared_activity());
        // Re-clamp rather than trust the wire: the server clamps too, but a
        // forged frame reaching a compromised control plane must not be able
        // to ask for an unbounded run.
        let timeout_ms = exec_limits::clamp_timeout_ms(req.timeout_ms);
        let max_output = exec_limits::clamp_output_bytes(req.max_output_bytes);

        let (program, args) = match resolve_shell(&req.shell) {
            Ok(v) => v,
            Err(e) => return ExecOutcome::failed(e),
        };

        // Refuse rather than queue: a caller blocked on a deadline would
        // rather get a fast "busy" than a slow timeout.
        let Ok(_permit) = self.sem.clone().try_acquire_owned() else {
            return ExecOutcome::failed(format!(
                "device is already running {} commands (the per-device limit)",
                exec_limits::MAX_CONCURRENT_PER_AGENT
            ));
        };

        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.inflight
            .lock()
            .await
            .insert(req.request_id.clone(), cancel_tx);
        // FR-163 P2 — a cancel that looked for the run before the insert above
        // withdrew it first ([`Self::withdraw`]): nothing starts.
        if self.withdrawn(&req.request_id) {
            self.inflight.lock().await.remove(&req.request_id);
            return ExecOutcome::failed("cancelled by the caller");
        }

        info!(
            request_id = %req.request_id,
            caller = ?req.caller,
            shell = %req.shell,
            timeout_ms,
            "fleet-rpc: running command"
        );

        let started = std::time::Instant::now();
        let cancel = async move {
            let _ = cancel_rx.await;
        };
        let mut outcome = self
            .spawn_and_wait(
                &req,
                program,
                &args,
                Some(timeout_ms),
                Output::Buffered { max_output },
                cancel,
                stdin,
            )
            .await;
        outcome.duration_ms = started.elapsed().as_millis() as u64;

        self.inflight.lock().await.remove(&req.request_id);

        // Redact the bytes, then decode once for the text wire: both views
        // stay the same output, and the byte view stays byte-exact.
        outcome.stdout_bytes = redactor.apply_bytes(&outcome.stdout_bytes);
        outcome.stderr_bytes = redactor.apply_bytes(&outcome.stderr_bytes);
        outcome.stdout = String::from_utf8_lossy(&outcome.stdout_bytes).into_owned();
        outcome.stderr = String::from_utf8_lossy(&outcome.stderr_bytes).into_owned();
        // The error string leaves the host too — it is streamed to an SSH
        // client's stderr and persisted in `exec_audit` for 90 days — so it
        // gets the same treatment as the output. It is agent-generated today
        // and unlikely to carry a secret, but "unlikely" is not a property
        // worth relying on when the redactor is already in hand: an error that
        // interpolates a command line, a path or an env value is one edit away.
        if let Some(err) = outcome.error.take() {
            outcome.error = Some(redactor.apply(&err));
        }

        info!(
            request_id = %req.request_id,
            exit_code = ?outcome.exit_code,
            duration_ms = outcome.duration_ms,
            truncated = outcome.truncated,
            error = ?outcome.error,
            "fleet-rpc: command finished"
        );
        outcome
    }

    /// FR-89 — [`run_fed`](Self::run_fed)'s streaming twin, for Roomler SSH:
    /// the command's output goes to `sink` as it is read, redacted on the
    /// way, with **no ceiling and no wall clock**. `req.timeout_ms` and
    /// `req.max_output_bytes` are ignored; what bounds the run is the caller:
    /// `abort` (the SSH channel closing, the client disconnecting) or
    /// [`cancel`](Self::cancel), either of which kills the process tree. A
    /// sink that is not drained does not end the run either — it stops the
    /// command, which blocks on a full pipe at no cost to the daemon.
    ///
    /// Everything else is `run_fed`'s: the same shell resolution, the same
    /// `RunAs` refusals, the same per-device permit (refuse, never queue), the
    /// same redaction — now over the stream — and the same tree kill. Fleet
    /// RPC never calls this; its wire is one bounded answer.
    pub async fn run_streamed(
        &self,
        req: ExecRequest,
        redactor: &Redactor,
        stdin: Option<StdinFeed>,
        sink: ChunkSink,
        abort: tokio_util::sync::CancellationToken,
    ) -> StreamedOutcome {
        // FR-55 — as in `run_fed`: held for the whole run, dropped on every
        // return below.
        let _awake = crate::power::ActivityGuard::new(crate::power::shared_activity());

        let (program, args) = match resolve_shell(&req.shell) {
            Ok(v) => v,
            Err(e) => return StreamedOutcome::failed(e),
        };
        // The caller went away while this was queued (an SSH channel closed
        // during the consent wait): a command nobody is reading must not
        // start, let alone run to completion as SYSTEM/root.
        if abort.is_cancelled() {
            return StreamedOutcome::failed("the caller went away before the command started");
        }
        let Ok(_permit) = self.sem.clone().try_acquire_owned() else {
            return StreamedOutcome::failed(format!(
                "device is already running {} commands (the per-device limit)",
                exec_limits::MAX_CONCURRENT_PER_AGENT
            ));
        };

        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.inflight
            .lock()
            .await
            .insert(req.request_id.clone(), cancel_tx);

        info!(
            request_id = %req.request_id,
            caller = ?req.caller,
            shell = %req.shell,
            "exec: streaming command"
        );

        // Readers → raw (bounded) → the redaction stage → sink (bounded, the
        // caller's). Each bound is small, so a stalled consumer stops the
        // readers within a few chunks and the child blocks on its pipe.
        let (raw_tx, raw_rx) = tokio::sync::mpsc::channel::<Chunk>(RAW_QUEUE);
        let stage = tokio::spawn(redact_stage(raw_rx, redactor.clone(), sink));
        let cancel = async move {
            tokio::select! {
                _ = cancel_rx => {}
                _ = abort.cancelled() => {}
            }
        };

        let started = std::time::Instant::now();
        let outcome = self
            .spawn_and_wait(
                &req,
                program,
                &args,
                None,
                Output::Streamed { raw: raw_tx },
                cancel,
                stdin,
            )
            .await;
        let duration_ms = started.elapsed().as_millis() as u64;
        // Every reader has returned (`spawn_and_wait` joins them) and the last
        // raw sender went with the output mode, so the stage now sees EOF,
        // flushes what it held and drops the sink. Awaited BEFORE the outcome
        // is reported: the consumer must see the last chunk before the exit
        // status.
        let bytes = stage.await.unwrap_or(0);

        self.inflight.lock().await.remove(&req.request_id);

        // The error string leaves the host — see `run_fed`.
        let error = outcome.error.map(|e| redactor.apply(&e));

        info!(
            request_id = %req.request_id,
            exit_code = ?outcome.exit_code,
            duration_ms,
            bytes,
            error = ?error,
            "exec: streamed command finished"
        );
        StreamedOutcome {
            exit_code: outcome.exit_code,
            duration_ms,
            bytes,
            error,
        }
    }

    // 8 params: the resolved shell, the bounds, the output mode, the cancel
    // and the stdin feed are each decided by the caller; a struct would only
    // rename them.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_and_wait(
        &self,
        req: &ExecRequest,
        program: &str,
        args: &[&str],
        timeout_ms: Option<u64>,
        output: Output,
        cancel: impl std::future::Future<Output = ()>,
        stdin: Option<StdinFeed>,
    ) -> ExecOutcome {
        // #3429 — a Fleet RPC run is live work the periodic update waits for,
        // until it returns; an SSH session's command is its connection's.
        let _run = crate::busy::exec_run(req);
        #[cfg(windows)]
        let command = utf8_wrapped(program, &req.command);
        #[cfg(not(windows))]
        let command = req.command.clone();

        // Console-user sessions cannot go through `tokio::process`: on Windows
        // the identity is chosen at `CreateProcessAsUserW` time, so the token
        // has to be supplied at spawn. Everything around this — the permit,
        // the cancel registration, redaction, the duration — is the caller's
        // and is unaffected; the branch only replaces the spawn, and the
        // replacement enforces the same timeout, ceiling and tree-kill.
        #[cfg(windows)]
        if matches!(req.run_as, RunAs::ConsoleUser) {
            // FR-97 P5b — an SSH session with no directory of its own starts
            // in the person's profile, as OpenSSH starts it.
            let start_in = if req.start_in_home && req.cwd.is_none() && ssh_starts_in_home() {
                win_console::StartIn::Profile
            } else {
                win_console::StartIn::Dir(req.cwd.clone())
            };
            return win_console::run(
                program,
                args,
                &command,
                start_in,
                timeout_ms,
                output,
                cancel,
                stdin,
                req.session_owned,
            )
            .await;
        }

        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            // The caller's command is ONE argv element. Nothing in it can
            // escape into our own argv.
            .arg(&command)
            // A pipe only when someone feeds it; otherwise NUL, as ever, so a
            // command that reads stdin sees end-of-input at once.
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &req.cwd {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW — the daemon may run in an interactive
            // session; a console flashing on the user's desktop for every
            // diagnostic would be its own bug report.
            let mut flags = 0x0800_0000;
            // #3303 — held at its first instruction until it is in its job
            // (`session_job`), so nothing it starts can be outside.
            if req.session_owned {
                flags |= windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
            }
            cmd.creation_flags(flags);
        }
        #[cfg(unix)]
        {
            // Lead a new process group so a timeout can signal the whole
            // tree, not just the shell that spawned it.
            cmd.process_group(0);
        }

        // Privilege LAST, so nothing configured after it could quietly undo
        // the drop, and so a refusal costs nothing that was already spawned.
        // FR-97 P5b — an SSH session with no directory of its own starts in
        // the person's home, as sshd starts it.
        let applied = if req.start_in_home && req.cwd.is_none() {
            apply_run_as_at_home(&mut cmd, &req.run_as).await
        } else {
            apply_run_as(&mut cmd, &req.run_as).await
        };
        if let Err(e) = applied {
            warn!(
                request_id = %req.request_id, caller = ?req.caller,
                run_as = ?req.run_as.label(),
                "exec: refusing to run — the requested identity is unavailable"
            );
            return ExecOutcome::failed(e);
        }
        // The command keeps its standard streams and nothing else: in the
        // child, after the drop, each descriptor above stderr is marked
        // close-on-exec. It marks and never closes, so it cannot undo the
        // drop.
        #[cfg(unix)]
        tunnel_core::child::inherit_only_stdio_async(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ExecOutcome::failed(format!(
                    "shell {program:?} is not installed on this device"
                ));
            }
            Err(e) => return ExecOutcome::failed(format!("failed to start {program:?}: {e}")),
        };
        let pid = child.id();

        // `kill_on_drop` ends a child that never ran, on the failure's return.
        // A session's container (#3303, #3361): a job on Windows, the process
        // group the command leads on Linux and macOS.
        let job = if req.session_owned {
            match session_job::start(&child) {
                Ok(job) => job,
                Err(e) => return ExecOutcome::failed(format!("failed to start {program:?}: {e}")),
            }
        } else {
            None
        };

        let feeder = stdin.map(|feed| tokio::spawn(feed_child_stdin(child.stdin.take(), feed)));

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (out_task, err_task) = match output {
            // One shared budget across both streams — "combined ceiling" is
            // what the wire promises, so per-stream caps would silently
            // double it.
            Output::Buffered { max_output } => {
                let budget = Arc::new(AtomicU64::new(max_output));
                (
                    tokio::spawn(read_capped(stdout, budget.clone())),
                    tokio::spawn(read_capped(stderr, budget)),
                )
            }
            Output::Streamed { raw } => (
                tokio::spawn(read_streamed(stdout, OutStream::Stdout, raw.clone())),
                tokio::spawn(read_streamed(stderr, OutStream::Stderr, raw)),
            ),
        };

        // No wall clock (`None`) is an arm that never fires, not a long one:
        // a streamed command's lifetime is its caller's.
        let timeout = async move {
            match timeout_ms {
                Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(timeout);
        tokio::pin!(cancel);

        // On Unix a session's shell is left uncollected here, its status
        // `None`, and collected below, after `finish` (`session_job::exited`).
        let (status, error) = tokio::select! {
            res = session_job::exited(&mut child, job.as_ref()) => match res {
                Ok(s) => (s, None),
                Err(e) => (None, Some(format!("waiting for the command failed: {e}"))),
            },
            _ = &mut timeout => {
                session_job::end(job.as_ref());
                kill_tree(&mut child, pid).await;
                (None, Some(format!("timed out after {}ms", timeout_ms.unwrap_or_default())))
            }
            _ = &mut cancel => {
                session_job::end(job.as_ref());
                kill_tree(&mut child, pid).await;
                (None, Some("cancelled by the caller".to_string()))
            }
        };
        #[cfg(unix)]
        let exited_by_itself = error.is_none();
        // The command is gone. A feeder still waiting on a client that has
        // not sent EOF has nothing left to write to: end it here rather than
        // leaving it parked until the session drops its sender.
        if let Some(feeder) = feeder {
            feeder.abort();
        }

        // #3361 — on Unix a session's readers stop when `finish` stops
        // waiting on them, past a process that left the group.
        #[cfg(unix)]
        let stop = job
            .as_ref()
            .map(|_| session_job::StopReaders([out_task.abort_handle(), err_task.abort_handle()]));
        let readers = async move {
            #[cfg(unix)]
            let _stop = stop;
            (
                out_task.await.unwrap_or_default(),
                err_task.await.unwrap_or_default(),
            )
        };
        let (readers, error) = session_job::finish(job, readers, &mut cancel, error).await;
        let ((stdout_bytes, out_trunc), (stderr_bytes, err_trunc)) = readers;
        // #3361 — the shell `exited` left uncollected, collected now that
        // nothing signals its group any more.
        #[cfg(unix)]
        let status = match status {
            None if exited_by_itself => child.wait().await.ok(),
            status => status,
        };

        // The text views are filled after redaction (`run_fed`).
        ExecOutcome {
            exit_code: status.and_then(|s| s.code()),
            stdout: String::new(),
            stderr: String::new(),
            stdout_bytes,
            stderr_bytes,
            truncated: out_trunc || err_trunc,
            duration_ms: 0,
            error,
        }
    }
}

/// FR-163 P2 — the Fleet RPC requests a cancel may still withdraw, by request
/// id: each with the token [`ExecEngine::withdraw`] fires.
#[derive(Default)]
struct Withdrawals(std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>);

impl Withdrawals {
    /// The map, held for one operation at a time, never across an await.
    fn map(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, tokio_util::sync::CancellationToken>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// FR-163 P2 — a Fleet RPC request a cancel may withdraw, from before the
/// device's person is asked until it is answered
/// ([`ExecEngine::withdrawable`]). Dropping it ends that.
pub struct Withdrawal {
    withdrawals: Arc<Withdrawals>,
    request_id: String,
    token: tokio_util::sync::CancellationToken,
}

impl Withdrawal {
    /// Whether a cancel withdrew the request.
    pub fn is_withdrawn(&self) -> bool {
        self.token.is_cancelled()
    }
}

impl Drop for Withdrawal {
    fn drop(&mut self) {
        self.withdrawals.map().remove(&self.request_id);
    }
}

/// Copy `feed` into the command's stdin, then close it (end-of-input).
///
/// A failed write means the command stopped reading (it exited, or closed its
/// stdin): the rest of the caller's bytes have nowhere to go, and are dropped
/// with the pipe. The caller aborts this task once the command is gone, so it
/// never waits on a client that never sends EOF.
async fn feed_child_stdin(sin: Option<tokio::process::ChildStdin>, mut feed: StdinFeed) {
    use tokio::io::AsyncWriteExt;
    let Some(mut sin) = sin else {
        return;
    };
    while let Some(chunk) = feed.recv().await {
        if sin.write_all(&chunk).await.is_err() {
            return;
        }
    }
    let _ = sin.flush().await;
    drop(sin);
}

/// How a run's output leaves the spawn path.
enum Output {
    /// Fleet RPC: collect both streams up to ONE combined ceiling, then hand
    /// them back in the outcome.
    Buffered { max_output: u64 },
    /// Roomler SSH (FR-89): hand each read to the redaction stage as it
    /// arrives; the outcome carries no bytes.
    Streamed {
        raw: tokio::sync::mpsc::Sender<Chunk>,
    },
}

/// One pipe read, and so one chunk at most. 32 KiB matches the sftp pump.
const STREAM_READ: usize = 32 * 1024;
/// Raw chunks, both streams, waiting for the redaction stage.
const RAW_QUEUE: usize = 4;
/// How long a held partial word waits for more bytes before the stage
/// flushes it anyway — so a prompt with no trailing newline reaches the
/// caller while the command waits for an answer.
const IDLE_FLUSH: std::time::Duration = std::time::Duration::from_millis(150);

/// Drain one pipe into the raw channel, one chunk per read, with no ceiling.
///
/// A full channel parks this reader, and that IS the backpressure: the OS
/// pipe fills and the child blocks on `write`. Once the receiver is gone the
/// rest is read and discarded, so the child can still finish — or be killed —
/// rather than hang forever on a pipe nobody drains. The return shape matches
/// [`read_capped`] so the two are interchangeable at the join.
async fn read_streamed<R>(
    reader: Option<R>,
    stream: OutStream,
    raw: tokio::sync::mpsc::Sender<Chunk>,
) -> (Vec<u8>, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return (Vec::new(), false);
    };
    let mut buf = vec![0u8; STREAM_READ];
    let mut delivering = true;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if delivering
                    && raw
                        .send(Chunk {
                            stream,
                            bytes: buf[..n].to_vec(),
                        })
                        .await
                        .is_err()
                {
                    delivering = false;
                }
            }
        }
    }
    (Vec::new(), false)
}

/// The one place a streamed run's bytes are redacted: raw chunks in, masked
/// chunks out, one [`StreamRedactor`] per stream. Returns the bytes it sent.
///
/// Sitting between the readers and the sink keeps it platform-neutral — the
/// tokio pipes and the Windows console-user drain threads feed the same
/// channel — and gives the idle flush one timer instead of one per reader.
/// Ends when the raw channel closes (every reader is done) or when the sink
/// is gone, in which case it stops at once: a consumer that left is not
/// worth masking for, and dropping the raw receiver is what tells the
/// readers to discard.
async fn redact_stage(
    mut raw: tokio::sync::mpsc::Receiver<Chunk>,
    redactor: Redactor,
    sink: ChunkSink,
) -> u64 {
    let mut out = StreamRedactor::new(&redactor);
    let mut err = StreamRedactor::new(&redactor);
    let mut sent = 0u64;
    loop {
        let next = if out.is_holding() || err.is_holding() {
            match tokio::time::timeout(IDLE_FLUSH, raw.recv()).await {
                Ok(next) => next,
                Err(_waited) => {
                    for (stream, r) in
                        [(OutStream::Stdout, &mut out), (OutStream::Stderr, &mut err)]
                    {
                        let bytes = r.idle_flush();
                        if !bytes.is_empty() {
                            sent += bytes.len() as u64;
                            if sink.send(Chunk { stream, bytes }).await.is_err() {
                                return sent;
                            }
                        }
                    }
                    continue;
                }
            }
        } else {
            raw.recv().await
        };
        match next {
            Some(Chunk { stream, bytes }) => {
                let r = match stream {
                    OutStream::Stdout => &mut out,
                    OutStream::Stderr => &mut err,
                };
                let bytes = r.push(&bytes);
                if !bytes.is_empty() {
                    sent += bytes.len() as u64;
                    if sink.send(Chunk { stream, bytes }).await.is_err() {
                        return sent;
                    }
                }
            }
            None => {
                for (stream, r) in [(OutStream::Stdout, &mut out), (OutStream::Stderr, &mut err)] {
                    let bytes = r.finish();
                    if !bytes.is_empty() {
                        sent += bytes.len() as u64;
                        if sink.send(Chunk { stream, bytes }).await.is_err() {
                            return sent;
                        }
                    }
                }
                return sent;
            }
        }
    }
}

/// Drain one pipe, stopping once the shared budget is spent. Returns
/// `(bytes, truncated)`: the bytes exactly as written, never decoded here.
async fn read_capped<R>(reader: Option<R>, budget: Arc<AtomicU64>) -> (Vec<u8>, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return (Vec::new(), false);
    };
    let mut collected: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                // Claim from the shared budget; whatever we can't claim is
                // the truncation point.
                let allowed = loop {
                    let left = budget.load(Ordering::Relaxed);
                    let take = (n as u64).min(left);
                    if budget
                        .compare_exchange_weak(
                            left,
                            left - take,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                    {
                        break take as usize;
                    }
                };
                collected.extend_from_slice(&chunk[..allowed]);
                if allowed < n {
                    truncated = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (collected, truncated)
}

/// Kill the child AND everything it spawned. A diagnostic that shells out
/// must not leave a detached process behind when it times out.
/// Kill a process tree by pid alone.
///
/// Split out of [`kill_tree`] for the console-user path, which owns a raw
/// `OwnedProcess` rather than a `tokio::process::Child` — the tree still has to
/// die, and `TerminateProcess` on the parent alone leaves grandchildren behind.
#[cfg(windows)]
async fn kill_tree_pid(pid: u32) {
    let _ = tokio::process::Command::new("taskkill.exe")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

async fn kill_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(windows)]
    {
        if let Some(pid) = pid {
            // `taskkill /T` reaches grandchildren with no job around the spawn.
            // A Fleet RPC command has none on purpose, because it may stop this
            // daemon and has to outlive it. A session's has one (`session_job`),
            // and this is the fallback if it could not be made.
            kill_tree_pid(pid).await;
        }
    }
    #[cfg(unix)]
    {
        if let Some(pid) = pid {
            // Negative pid = the process group we created with
            // `process_group(0)`.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
    #[cfg(not(any(windows, unix)))]
    let _ = pid;

    if let Err(e) = child.kill().await {
        warn!(%e, "fleet-rpc: killing the command failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> ExecEngine {
        ExecEngine::new()
    }

    // ── Privilege: the identity a command runs as ─────────────────────────

    /// The wire spellings the server sends, and the one rule that matters:
    /// anything we do not understand is an ERROR, never a downgrade to the
    /// daemon's identity.
    #[test]
    fn an_unknown_account_mode_is_refused_not_downgraded() {
        assert_eq!(RunAs::from_wire("daemon", None).unwrap(), RunAs::Daemon);
        assert_eq!(
            RunAs::from_wire("console_user", None).unwrap(),
            RunAs::ConsoleUser
        );
        assert_eq!(
            RunAs::from_wire("named", Some("casey")).unwrap(),
            RunAs::Named("casey".into())
        );

        // A newer server naming a mode this agent has never heard of must not
        // have its intent silently reinterpreted as "run as root".
        let e = RunAs::from_wire("some_future_mode", None).unwrap_err();
        assert!(e.contains("unknown account_mode"), "got {e:?}");

        // `named` with nothing to name is unsatisfiable, and says so.
        let e = RunAs::from_wire("named", None).unwrap_err();
        assert!(e.contains("without an account"), "got {e:?}");
        let e = RunAs::from_wire("named", Some("   ")).unwrap_err();
        assert!(e.contains("without an account"), "got {e:?}");
    }

    #[test]
    fn only_the_daemon_identity_reports_as_privileged() {
        assert!(RunAs::Daemon.is_privileged());
        assert!(!RunAs::Named("nobody".into()).is_privileged());
        assert!(!RunAs::ConsoleUser.is_privileged());
        assert_eq!(RunAs::Named("casey".into()).label(), "named:casey");
    }

    /// A command that cannot be run as the requested identity must FAIL, and
    /// the failure must reach the caller as an error rather than as output
    /// from a process that ran as somebody else.
    #[tokio::test]
    async fn an_unavailable_identity_refuses_instead_of_running_as_the_daemon() {
        let engine = ExecEngine::new();

        // `named` on Windows is structurally impossible. On Unix (FR-97 P5a)
        // `console_user` is impossible wherever nobody is at the screen,
        // which is every CI runner; a desktop running the tests as the
        // person at it can honour it, so there this half proves nothing and
        // says so rather than pass.
        #[cfg(unix)]
        if console_account().await.is_ok() {
            eprintln!("skipped: someone is at this machine's screen, so console_user can run");
            return;
        }
        let impossible = if cfg!(windows) {
            RunAs::Named("nobody".into())
        } else {
            RunAs::ConsoleUser
        };

        let mut r = req("echo should-never-run");
        r.run_as = impossible;
        let outcome = engine.run(r, &Redactor::default()).await;

        assert!(
            outcome.error.is_some(),
            "an unavailable identity must be an error, got {outcome:?}"
        );
        assert!(
            outcome.exit_code.is_none(),
            "nothing should have been spawned"
        );
        assert!(
            !outcome.stdout.contains("should-never-run"),
            "the command ran despite an unavailable identity — this is the silent-escalation bug"
        );
    }

    /// The default is unchanged, so Fleet RPC behaves exactly as before.
    #[tokio::test]
    async fn the_daemon_identity_still_runs_normally() {
        let engine = ExecEngine::new();
        let outcome = engine
            .run(req("echo run-as-daemon-ok"), &Redactor::default())
            .await;
        assert!(outcome.error.is_none(), "{outcome:?}");
        assert!(outcome.stdout.contains("run-as-daemon-ok"), "{outcome:?}");
    }

    /// On Unix, naming an account that does not exist must be refused BEFORE
    /// anything is spawned — not discovered as a confusing exec failure in the
    /// child.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_nonexistent_unix_account_refuses_before_spawning() {
        let engine = ExecEngine::new();
        let mut r = req("echo should-never-run");
        r.run_as = RunAs::Named("definitely-not-a-real-account-xyz".into());
        let outcome = engine.run(r, &Redactor::default()).await;

        assert!(outcome.error.is_some(), "{outcome:?}");
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("no local account"),
            "the refusal should name the problem, got {:?}",
            outcome.error
        );
        assert!(!outcome.stdout.contains("should-never-run"));
    }

    /// Naming root is refused through the `named` path even though the daemon
    /// IS root — running as root has to be the policy's explicit choice.
    #[cfg(unix)]
    #[tokio::test]
    async fn naming_root_is_refused_even_though_the_daemon_is_root() {
        let engine = ExecEngine::new();
        let mut r = req("echo should-never-run");
        r.run_as = RunAs::Named("root".into());
        let outcome = engine.run(r, &Redactor::default()).await;

        assert!(outcome.error.is_some(), "{outcome:?}");
        assert!(!outcome.stdout.contains("should-never-run"));
    }

    /// #3002 — sized for a loaded runner, because no test that takes it is
    /// about the deadline. Under the whole Windows suite, a PowerShell
    /// one-liner (the auto shell) took 8–10+ s to run on the 4-core runner.
    /// A test about timing out sets its own `timeout_ms`.
    const TEST_DEADLINE_MS: u64 = 60_000;

    fn req(command: &str) -> ExecRequest {
        ExecRequest {
            request_id: "t1".into(),
            shell: String::new(),
            command: command.into(),
            timeout_ms: TEST_DEADLINE_MS,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: RunAs::Daemon,
            start_in_home: false,
            session_owned: false,
        }
    }

    /// A command that prints `hello` on either platform's auto shell.
    fn echo_hello() -> &'static str {
        if cfg!(windows) {
            "Write-Output hello"
        } else {
            "echo hello"
        }
    }

    /// A command that prints its whole stdin, on either platform's auto shell.
    fn cat_stdin() -> &'static str {
        if cfg!(windows) {
            "[Console]::In.ReadToEnd()"
        } else {
            "cat"
        }
    }

    /// The caller's stdin reaches the command in order, and the caller's
    /// end-of-input ends it (roomler SSH's `ssh node 'cat > f' < file`).
    #[tokio::test]
    async fn a_fed_stdin_reaches_the_command_in_order() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(b"roomler-".to_vec()).await.unwrap();
        tx.send(b"stdin-ok".to_vec()).await.unwrap();
        drop(tx); // end-of-input
        let out = engine()
            .run_fed(req(cat_stdin()), &Redactor::default(), Some(rx))
            .await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert!(
            out.stdout.contains("roomler-stdin-ok"),
            "the fed bytes never reached the command: stdout {:?}",
            out.stdout
        );
    }

    /// #3429 — a Fleet RPC command is live work for as long as it runs, so the
    /// periodic update waits for it (`busy::exec_run`, taken by the engine).
    /// The command waits for its input, so it runs until the feed ends. This
    /// thread's count, so no other test's command is read here.
    #[tokio::test]
    async fn a_fleet_rpc_command_is_live_work_while_it_runs() {
        use std::time::Duration;
        let runs = crate::power::new_activity_counter();
        crate::busy::EXEC_RUNS_HERE.with(|h| *h.borrow_mut() = Some(runs.clone()));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let (engine, redactor) = (engine(), Redactor::default());
        let run = engine.run_fed(req(cat_stdin()), &redactor, Some(rx));
        tokio::pin!(run);
        let counted = async {
            while runs.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let seen = tokio::select! {
            out = &mut run => panic!("the command ended before its input did: {out:?}"),
            seen = tokio::time::timeout(Duration::from_secs(20), counted) => seen,
        };
        let during = runs.load(Ordering::Relaxed);
        drop(tx); // end-of-input: the command ends
        let out = run.await;
        crate::busy::EXEC_RUNS_HERE.with(|h| *h.borrow_mut() = None);
        assert!(seen.is_ok(), "the running command was never counted");
        assert_eq!(during, 1);
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert_eq!(runs.load(Ordering::Relaxed), 0, "counted after it ended");
    }

    /// A command keeps its standard streams and nothing else: a descriptor
    /// the daemon holds without close-on-exec does not reach it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_keeps_only_its_standard_streams() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: a NUL-terminated path; the result is checked before use.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(
            fd >= 0,
            "open /dev/null: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `fd` was just returned by open and is owned by nothing else.
        let stray = unsafe { OwnedFd::from_raw_fd(fd) };
        let n = stray.as_raw_fd();

        let out = engine()
            .run(
                req(&format!(
                    "if [ -e /dev/fd/{n} ]; then echo FD-OPEN; else echo FD-CLOSED; fi"
                )),
                &Redactor::default(),
            )
            .await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert_eq!(out.stdout.trim(), "FD-CLOSED", "the command held fd {n}");

        // Linux lists them all: 0-2, and the directory `ls` itself reads.
        #[cfg(target_os = "linux")]
        {
            let out = engine()
                .run(req("ls -l /proc/self/fd"), &Redactor::default())
                .await;
            assert_eq!(out.error, None, "stderr was: {}", out.stderr);
            let mut fds = Vec::new();
            for line in out.stdout.lines() {
                let Some((lhs, target)) = line.split_once(" -> ") else {
                    continue;
                };
                let fd: i32 = lhs
                    .rsplit(' ')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| panic!("no fd number in {line:?}"));
                if fd > 2 && !target.starts_with("/proc/") {
                    panic!("the command holds fd {fd} -> {target}:\n{}", out.stdout);
                }
                fds.push(fd);
            }
            assert!(fds.starts_with(&[0, 1, 2]), "{}", out.stdout);
        }
        drop(stray);
    }

    /// #3361 — the same for a Roomler SSH session's command, whose shell leads
    /// the session's process group and is collected only after `finish`
    /// (`session_job::exited` waits with `WNOWAIT`): its output and its own
    /// exit status still come back. The name extends the test above on
    /// purpose: the macOS lane's filter (`exec::tests::a_command_keeps_only_its_standard_streams`
    /// in ci.yml) runs both, and no other test runs this path on a Mac.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_keeps_only_its_standard_streams_in_its_session() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: a NUL-terminated path; the result is checked before use.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(
            fd >= 0,
            "open /dev/null: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `fd` was just returned by open and is owned by nothing else.
        let stray = unsafe { OwnedFd::from_raw_fd(fd) };
        let n = stray.as_raw_fd();

        let out = engine()
            .run(
                ExecRequest {
                    session_owned: true,
                    ..req(&format!(
                        "if [ -e /dev/fd/{n} ]; then echo FD-OPEN; else echo FD-CLOSED; fi; exit 7"
                    ))
                },
                &Redactor::default(),
            )
            .await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert_eq!(out.stdout.trim(), "FD-CLOSED", "the command held fd {n}");
        assert_eq!(
            out.exit_code,
            Some(7),
            "the shell's own status, collected after its group was settled"
        );
        drop(stray);
    }

    /// The control, and Fleet RPC's contract: with no feed the command reads
    /// NUL, sees end-of-input at once and prints nothing.
    #[tokio::test]
    async fn without_a_feed_the_command_reads_nothing() {
        let out = engine().run(req(cat_stdin()), &Redactor::default()).await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert_eq!(out.stdout.trim(), "", "stdout was: {:?}", out.stdout);
    }

    /// A feed whose sender stays open must not hold up a command that never
    /// reads it: the command exits and the engine returns.
    #[tokio::test]
    async fn an_open_feed_does_not_hold_up_a_command_that_ignores_it() {
        // Its own deadline, four times the others': half of 60 s was not
        // "well before" enough once, when the busy Windows runner took
        // 35.3 s to start PowerShell and echo (10-29, after #3002).
        let deadline_ms = 4 * TEST_DEADLINE_MS;
        let mut request = req(echo_hello());
        request.timeout_ms = deadline_ms;
        let (_tx, rx) = tokio::sync::mpsc::channel(4);
        let started = std::time::Instant::now();
        let out = engine()
            .run_fed(request, &Redactor::default(), Some(rx))
            .await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert!(out.stdout.contains("hello"), "stdout was: {:?}", out.stdout);
        // Waiting on the feed would run into the deadline, so returning well
        // before it is the property. A fixed 8 s was not: on a busy runner,
        // starting PowerShell alone took 8.2–8.4 s (#3002).
        assert!(
            started.elapsed() < std::time::Duration::from_millis(deadline_ms / 2),
            "the engine waited on the feed: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn runs_a_command_and_captures_stdout() {
        let out = engine().run(req(echo_hello()), &Redactor::default()).await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert_eq!(out.exit_code, Some(0));
        assert!(out.stdout.contains("hello"), "stdout was: {:?}", out.stdout);
        assert!(!out.truncated);
    }

    #[tokio::test]
    async fn reports_a_nonzero_exit_code() {
        // `exit 3` happens to be spelled the same in PowerShell and bash.
        let out = engine().run(req("exit 3"), &Redactor::default()).await;
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.error, None);
    }

    #[tokio::test]
    async fn timeout_kills_and_reports() {
        let cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let mut r = req(cmd);
        r.timeout_ms = 500;
        let out = engine().run(r, &Redactor::default()).await;
        assert_eq!(out.exit_code, None);
        assert!(
            out.error
                .as_deref()
                .unwrap_or_default()
                .contains("timed out"),
            "error was {:?}",
            out.error
        );
        // The bound is what's promised — a 30 s sleep must not have run to
        // completion.
        assert!(out.duration_ms < 10_000, "took {}ms", out.duration_ms);
    }

    #[tokio::test]
    async fn cancel_stops_an_inflight_command() {
        let cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let eng = Arc::new(engine());
        let mut r = req(cmd);
        r.request_id = "cancel-me".into();
        r.timeout_ms = 30_000;

        let runner = {
            let eng = eng.clone();
            tokio::spawn(async move { eng.run(r, &Redactor::default()).await })
        };
        // Let it get as far as registering itself.
        for _ in 0..100 {
            if eng.inflight.lock().await.contains_key("cancel-me") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(eng.cancel("cancel-me").await, "request should be in flight");

        let out = runner.await.unwrap();
        assert!(
            out.error
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled"),
            "error was {:?}",
            out.error
        );
        assert!(out.duration_ms < 10_000, "took {}ms", out.duration_ms);
        assert!(!eng.cancel("cancel-me").await, "should be deregistered");
    }

    /// FR-163 P2 — a request a cancel withdrew before its run registered
    /// never starts: the run answers that the caller cancelled it, and
    /// nothing ran. After its answer, a cancel withdraws nothing.
    #[tokio::test]
    async fn a_withdrawn_request_never_starts() {
        let eng = engine();
        let mut r = req(echo_hello());
        r.request_id = "withdrawn-first".into();
        let withdrawal = eng.withdrawable("withdrawn-first");
        assert!(eng.withdraw("withdrawn-first"));
        assert!(withdrawal.is_withdrawn());

        let out = eng.run(r, &Redactor::default()).await;
        assert_eq!(out.error.as_deref(), Some("cancelled by the caller"));
        assert!(
            out.stdout.is_empty() && out.exit_code.is_none(),
            "nothing ran: {out:?}"
        );
        assert!(
            !eng.cancel("withdrawn-first").await,
            "nothing is left in flight"
        );
        drop(withdrawal);
        assert!(
            !eng.withdraw("withdrawn-first"),
            "answered: nothing to withdraw"
        );
    }

    /// FR-163 P2 — a withdrawable request that no cancel withdrew runs as
    /// any other, and a name that is no request's withdraws nothing.
    #[tokio::test]
    async fn a_request_no_cancel_withdrew_runs() {
        let eng = engine();
        let mut r = req(echo_hello());
        r.request_id = "kept".into();
        let withdrawal = eng.withdrawable("kept");
        assert!(!eng.withdraw("someone-else"));

        let out = eng.run(r, &Redactor::default()).await;
        assert!(out.error.is_none(), "error was {:?}", out.error);
        assert!(out.stdout.contains("hello"), "stdout was {:?}", out.stdout);
        assert!(!withdrawal.is_withdrawn());
    }

    #[tokio::test]
    async fn output_is_capped_and_flagged() {
        // Emit far more than the cap allows.
        let cmd = if cfg!(windows) {
            "1..2000 | ForEach-Object { 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' }"
        } else {
            "for i in $(seq 1 2000); do echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done"
        };
        let mut r = req(cmd);
        r.max_output_bytes = 4096;
        let out = engine().run(r, &Redactor::default()).await;
        assert!(out.truncated, "expected truncation");
        assert!(
            out.output_bytes() <= 4096,
            "captured {} bytes, cap was 4096",
            out.output_bytes()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn non_ascii_output_survives_a_non_utf8_console_codepage() {
        // Field-caught on WINHOST-A (German locale): `whoami` returns
        // `nt-autorität\system`, which PowerShell wrote in the host ANSI
        // codepage and our lossy decode turned into `nt-autorit<?>t\system`.
        // A diagnostic that garbles the machine's own output is worse than
        // useless — it invites the reader to doubt the tool, not the finding.
        let out = engine()
            .run(req("Write-Output 'ä ö ü ß — 日本'"), &Redactor::default())
            .await;
        assert_eq!(out.error, None, "stderr: {}", out.stderr);
        assert!(
            out.stdout.contains("ä ö ü ß"),
            "non-ASCII was mangled: {:?}",
            out.stdout
        );
        assert!(
            !out.stdout.contains('\u{FFFD}'),
            "replacement chars in output: {:?}",
            out.stdout
        );
    }

    #[cfg(windows)]
    #[test]
    fn utf8_prefix_is_shell_appropriate() {
        assert!(utf8_wrapped("powershell.exe", "X").starts_with("[Console]::OutputEncoding"));
        assert!(utf8_wrapped("pwsh.exe", "X").starts_with("[Console]::OutputEncoding"));
        assert!(utf8_wrapped("cmd.exe", "X").starts_with("chcp 65001"));
        // The caller's command is still there, unmodified, at the end.
        assert!(utf8_wrapped("cmd.exe", "echo hi").ends_with("echo hi"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn utf8_prefix_does_not_disturb_the_exit_code() {
        // The prefix is an assignment before the caller's command; PowerShell
        // must still report the command's own exit code.
        let out = engine().run(req("exit 7"), &Redactor::default()).await;
        assert_eq!(out.exit_code, Some(7), "error: {:?}", out.error);
    }

    #[tokio::test]
    async fn unknown_shell_is_a_clean_error_not_a_panic() {
        let mut r = req("whatever");
        r.shell = "zsh-from-buildhost".into();
        let out = engine().run(r, &Redactor::default()).await;
        assert!(
            out.error
                .as_deref()
                .unwrap_or_default()
                .contains("unsupported shell"),
            "error was {:?}",
            out.error
        );
        assert_eq!(out.exit_code, None);
    }

    #[tokio::test]
    async fn concurrency_cap_refuses_rather_than_queues() {
        let cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 5"
        } else {
            "sleep 5"
        };
        let eng = Arc::new(engine());
        let mut runners = Vec::new();
        for i in 0..exec_limits::MAX_CONCURRENT_PER_AGENT {
            let eng = eng.clone();
            let mut r = req(cmd);
            r.request_id = format!("hog-{i}");
            runners.push(tokio::spawn(async move {
                eng.run(r, &Redactor::default()).await
            }));
        }
        // Wait for the slots to actually be taken.
        for _ in 0..200 {
            if eng.inflight.lock().await.len() == exec_limits::MAX_CONCURRENT_PER_AGENT {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let mut extra = req(echo_hello());
        extra.request_id = "one-too-many".into();
        let refused = eng.run(extra, &Redactor::default()).await;
        assert!(
            refused
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("already running"),
            "error was {:?}",
            refused.error
        );

        for i in 0..exec_limits::MAX_CONCURRENT_PER_AGENT {
            eng.cancel(&format!("hog-{i}")).await;
        }
        for r in runners {
            let _ = r.await;
        }
    }

    // ─── Redaction ───────────────────────────────────────────────────
    //
    // Every fixture below is ASSEMBLED AT RUNTIME rather than written as a
    // string literal. These tests are about secret-SHAPED text by definition,
    // and a secret-shaped literal in the source trips repo scanners on every
    // push — a permanently red security check trains people to ignore
    // security checks. The shape is what the tests need, never the payload.

    /// A secret-shaped string of `n` characters, built so no literal in this
    /// file ever looks like a credential.
    fn shaped(seed: &str, n: usize) -> String {
        seed.chars().cycle().take(n).collect()
    }

    #[test]
    fn apply_bytes_leaves_binary_output_byte_exact() {
        // The 2026-10-06 bug: an MP4 fetched with `ssh <node> cat f > f`
        // arrived as U+FFFD noise, because the output was decoded to text
        // before it went down the channel.
        let r = Redactor::new(["a-registered-secret".to_string()]);
        let binary: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        assert_eq!(r.apply_bytes(&binary), binary);
    }

    #[test]
    fn apply_bytes_masks_text_exactly_like_apply() {
        let r = Redactor::new(["a-registered-secret".to_string()]);
        // Built at run time, as in `redacts_jwt_shaped_strings`: a token-shaped
        // LITERAL in the source is what a secret scanner flags on every commit.
        let jwt = [
            shaped("headerpart", 20),
            shaped("payloadpart", 19),
            shaped("signaturepart", 28),
        ]
        .join(".");
        for sample in [
            "plain output".to_string(),
            "token a-registered-secret here".to_string(),
            format!("Authorization: Bearer {}", shaped("bearertoken", 24)),
            format!("token: {jwt} end"),
        ] {
            assert_eq!(
                r.apply_bytes(sample.as_bytes()),
                r.apply(&sample).into_bytes(),
                "{sample}"
            );
        }
    }

    #[test]
    fn apply_bytes_masks_a_secret_between_binary_bytes() {
        let r = Redactor::new(["a-registered-secret".to_string()]);
        let mut input = vec![0xff, 0xfe, 0x00];
        input.extend_from_slice(b"key=a-registered-secret;");
        input.extend_from_slice(&[0x80, 0xc3]);
        let mut want = vec![0xff, 0xfe, 0x00];
        want.extend_from_slice(b"key=[redacted];");
        want.extend_from_slice(&[0x80, 0xc3]);
        assert_eq!(r.apply_bytes(&input), want);
    }

    /// End to end: the byte view of a real run is what the command wrote, and
    /// the text view is its lossy decode for the JSON wire.
    #[cfg(unix)]
    #[tokio::test]
    async fn binary_output_survives_the_engine_byte_exact() {
        let engine = ExecEngine::new();
        let outcome = engine
            .run(req(r"printf '\377\000\200ok'"), &Redactor::default())
            .await;
        assert_eq!(outcome.stdout_bytes, b"\xff\x00\x80ok", "{outcome:?}");
        assert!(outcome.stdout.contains('\u{fffd}'), "{outcome:?}");
    }

    #[test]
    fn redacts_literal_secrets() {
        let token = shaped("agenttoken", 24);
        let r = Redactor::new([token.clone()]);
        let out = r.apply(&format!("token={token} trailing"));
        assert!(!out.contains(&token), "{out}");
        assert!(out.contains(MASK), "{out}");
        assert!(out.contains("trailing"), "surrounding text survives: {out}");
    }

    #[test]
    fn short_literals_are_not_masked() {
        // Masking a 3-char "secret" would shred ordinary output for no gain.
        let r = Redactor::new(["abc".to_string()]);
        assert_eq!(r.apply("abc def"), "abc def");
    }

    #[test]
    fn redacts_bearer_tokens_case_insensitively() {
        let r = Redactor::default();
        let token = shaped("bearervalue", 16);
        let out = r.apply(&format!("Authorization: Bearer {token}\nnext line"));
        assert!(!out.contains(&token), "{out}");
        assert!(out.contains("Bearer [redacted]"), "{out}");
        assert!(out.contains("next line"), "{out}");

        let out = r.apply(&format!("authorization: bearer {token}"));
        assert!(!out.contains(&token), "{out}");
    }

    #[test]
    fn redacts_jwt_shaped_strings() {
        let r = Redactor::default();
        let jwt = [
            shaped("headerpart", 20),
            shaped("payloadpart", 19),
            shaped("signaturepart", 28),
        ]
        .join(".");
        let out = r.apply(&format!("token: {jwt} end"));
        assert!(!out.contains(&jwt), "{out}");
        assert!(out.contains(MASK), "{out}");
        assert!(out.contains("end"), "{out}");
    }

    #[test]
    fn ordinary_output_survives_redaction() {
        // The redactor is over-eager by design; it still must not mangle a
        // route table or a version string.
        let r = Redactor::default();
        for sample in [
            "0.0.0.0/0 via 192.168.68.1 dev eth0",
            "roomlerd 0.3.0-rc.310",
            "Ethernet 2   Up   00-15-5D-01-02-03",
            "a.b.c",
            "file.tar.gz",
        ] {
            assert_eq!(r.apply(sample), sample, "mangled: {sample}");
        }
    }

    // ─── Streaming redaction (FR-89) ─────────────────────────────────────
    //
    // The one property that matters: a secret must not slip through the gap
    // between two chunks. So every case drives a secret through a 2-chunk
    // split at EVERY offset and through fine chunking, and asserts the
    // concatenated stream equals the whole-input redaction.

    /// Feed `input` to a fresh `StreamRedactor` in pieces of `size`, then
    /// finish; return everything it emitted.
    fn stream_in_pieces(r: &Redactor, input: &[u8], size: usize) -> Vec<u8> {
        let mut sr = StreamRedactor::new(r);
        let mut out = Vec::new();
        for piece in input.chunks(size.max(1)) {
            out.extend_from_slice(&sr.push(piece));
        }
        out.extend_from_slice(&sr.finish());
        out
    }

    /// Feed `input` as exactly two chunks split at `at`.
    fn stream_split_at(r: &Redactor, input: &[u8], at: usize) -> Vec<u8> {
        let mut sr = StreamRedactor::new(r);
        let mut out = sr.push(&input[..at]);
        out.extend_from_slice(&sr.push(&input[at..]));
        out.extend_from_slice(&sr.finish());
        out
    }

    #[test]
    fn stream_masks_a_literal_split_at_every_offset() {
        let token = shaped("agenttoken", 24);
        let r = Redactor::new([token.clone()]);
        let whole = format!("prefix {token} suffix");
        let want = r.apply_bytes(whole.as_bytes());
        assert!(!want.windows(token.len()).any(|w| w == token.as_bytes()));
        for at in 0..=whole.len() {
            assert_eq!(
                stream_split_at(&r, whole.as_bytes(), at),
                want,
                "a 2-chunk split at offset {at} leaked or mangled the secret"
            );
        }
    }

    #[test]
    fn stream_masks_a_bearer_token_split_at_every_offset() {
        let r = Redactor::default();
        let token = shaped("bearervalue", 20);
        // The space after `Bearer` is the exact boundary the pull-back
        // exists for: settled alone, the token would reach the next chunk
        // with no prefix to key on.
        let whole = format!("Authorization: Bearer {token}\r\nnext");
        let want = r.apply_bytes(whole.as_bytes());
        assert!(want.windows(token.len()).all(|w| w != token.as_bytes()));
        for at in 0..=whole.len() {
            assert_eq!(
                stream_split_at(&r, whole.as_bytes(), at),
                want,
                "bearer token leaked at split offset {at}"
            );
        }
    }

    #[test]
    fn stream_masks_a_jwt_split_at_every_offset() {
        let r = Redactor::default();
        let jwt = [
            shaped("headerpart", 20),
            shaped("payloadpart", 19),
            shaped("signaturepart", 28),
        ]
        .join(".");
        let whole = format!("token: {jwt} end");
        let want = r.apply_bytes(whole.as_bytes());
        assert!(want.windows(16).all(|w| w != &jwt.as_bytes()[..16]));
        for at in 0..=whole.len() {
            assert_eq!(
                stream_split_at(&r, whole.as_bytes(), at),
                want,
                "jwt leaked at split offset {at}"
            );
        }
        // And through 1..7-byte chunking, the worst case for a carry.
        for size in 1..=7 {
            assert_eq!(
                stream_in_pieces(&r, whole.as_bytes(), size),
                want,
                "size {size}"
            );
        }
    }

    #[test]
    fn stream_leaves_binary_byte_exact_through_a_split() {
        let r = Redactor::new([shaped("agenttoken", 16)]);
        // Every byte value, no whitespace run a cut could settle on cleanly,
        // and not valid UTF-8 — the passthrough path.
        let binary: Vec<u8> = (0u8..=255).cycle().take(5000).collect();
        let want = r.apply_bytes(&binary);
        assert_eq!(want, binary, "binary must be identity under redaction");
        for size in [1usize, 7, 64, 4096] {
            assert_eq!(
                stream_in_pieces(&r, &binary, size),
                binary,
                "binary mangled at chunk size {size}"
            );
        }
    }

    #[test]
    fn stream_force_settles_a_long_whitespace_free_run_without_leaking_a_literal() {
        // A run longer than CARRY_CAP must settle in pieces rather than grow
        // the carry forever — and a literal inside it, wherever it falls,
        // must still be masked.
        let token = shaped("agenttoken", 24);
        let r = Redactor::new([token.clone()]);
        let mut whole = vec![b'x'; CARRY_CAP + 50_000];
        // Drop the token in two places: early (settled in an early forced
        // cut) and late (still in the carry at EOF).
        whole[10_000..10_000 + token.len()].copy_from_slice(token.as_bytes());
        let tail = whole.len() - token.len();
        whole[tail..].copy_from_slice(token.as_bytes());
        let streamed = stream_in_pieces(&r, &whole, 8192);
        assert_eq!(
            streamed,
            r.apply_bytes(&whole),
            "the forced-cut path diverged from a whole-input redaction"
        );
        assert!(
            streamed.windows(token.len()).all(|w| w != token.as_bytes()),
            "a literal leaked through a forced cut"
        );
    }

    #[test]
    fn stream_holds_a_partial_literal_at_a_forced_cut() {
        // The test above never ends a forcing push mid-literal: both of its
        // tokens are complete by the time a cut happens, so the literal pass
        // masks them and the hold-back is never consulted. Here the first
        // part of a literal ENDS the push that forces the cut, at every split
        // offset. Only the hold-back keeps that part off the wire: the
        // literal pass can mask only what is complete.
        let token = shaped("agenttoken", 24);
        let r = Redactor::new([token.clone()]);
        for k in 1..token.len() {
            let mut first = vec![b'x'; CARRY_CAP + 100];
            first.extend_from_slice(&token.as_bytes()[..k]);
            let mut rest = token.as_bytes()[k..].to_vec();
            rest.extend_from_slice(b" tail\n");

            let mut sr = StreamRedactor::new(&r);
            let mut out = sr.push(&first);
            assert!(
                !out.is_empty(),
                "the push did not force a cut, so this case proves nothing"
            );
            out.extend_from_slice(&sr.push(&rest));
            out.extend_from_slice(&sr.finish());

            let mut whole = first.clone();
            whole.extend_from_slice(&rest);
            assert_eq!(out, r.apply_bytes(&whole), "split at {k}");
            assert!(
                !out.windows(token.len()).any(|w| w == token.as_bytes()),
                "the literal leaked through a forced cut split at {k}"
            );
        }
    }

    #[test]
    fn stream_idle_flush_releases_a_prompt_but_holds_a_partial_secret() {
        let token = shaped("agenttoken", 24);
        let r = Redactor::new([token.clone()]);
        let mut sr = StreamRedactor::new(&r);

        // A prompt whose last word has no trailing whitespace would sit in
        // the carry forever without the idle flush. `push` settles only up to
        // the last whitespace — here, up to and including the space after
        // "Continue?" — and holds the trailing "[y/N]"; the idle flush then
        // releases the rest, so the whole prompt reaches the caller.
        let prompt = b"Continue? [y/N]";
        let mut got = sr.push(prompt);
        assert!(
            sr.is_holding(),
            "the trailing word with no whitespace after it must wait"
        );
        got.extend_from_slice(&sr.idle_flush());
        assert_eq!(
            got,
            r.apply_bytes(prompt),
            "the prompt must reach the caller whole after an idle flush"
        );
        assert!(!sr.is_holding(), "a second idle timer would be pointless");

        // But a token still arriving is held: the first half of the literal
        // must NOT be flushed, or the second half arrives unmatched.
        let mut sr = StreamRedactor::new(&r);
        let half = &token.as_bytes()[..token.len() / 2];
        let shown = sr.push(half);
        let flushed = sr.idle_flush();
        let mut got = shown;
        got.extend_from_slice(&flushed);
        assert!(
            !got.windows(half.len()).any(|w| w == half),
            "the idle flush emitted the start of a secret: it must hold a literal prefix"
        );
        // …and it completes correctly once the rest arrives: the whole token
        // ends up masked, with no half of it left in the clear.
        let rest = &token.as_bytes()[token.len() / 2..];
        got.extend_from_slice(&sr.push(rest));
        got.extend_from_slice(&sr.finish());
        let got_text = String::from_utf8_lossy(&got);
        assert!(
            got_text.contains(MASK),
            "the completed token should have been masked: {got_text:?}"
        );
        assert!(
            !got.windows(token.len()).any(|w| w == token.as_bytes()),
            "the token leaked across the idle flush: {got_text:?}"
        );
    }

    #[test]
    fn stream_matches_apply_bytes_on_ordinary_output() {
        // The redactor is over-eager by design; streaming it must not mangle
        // a route table, a version string or a path any worse than `apply`.
        let r = Redactor::new([shaped("agenttoken", 16)]);
        for sample in [
            "0.0.0.0/0 via 192.168.68.1 dev eth0\nroomlerd 0.4.116\n".as_bytes(),
            b"a.b.c file.tar.gz\n",
            b"line one\nline two\nline three\n",
        ] {
            let want = r.apply_bytes(sample);
            for size in [1usize, 3, 13, 64] {
                assert_eq!(
                    stream_in_pieces(&r, sample, size),
                    want,
                    "ordinary output diverged at chunk size {size}"
                );
            }
        }
    }

    // ─── The streaming engine (FR-89) ────────────────────────────────────

    /// Collect a streamed run's output and outcome, with no abort.
    async fn run_streamed_collect(
        eng: &ExecEngine,
        req: ExecRequest,
    ) -> (StreamedOutcome, Vec<u8>, Vec<u8>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Chunk>(8);
        let collector = tokio::spawn(async move {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            while let Some(c) = rx.recv().await {
                match c.stream {
                    OutStream::Stdout => out.extend_from_slice(&c.bytes),
                    OutStream::Stderr => err.extend_from_slice(&c.bytes),
                }
            }
            (out, err)
        });
        let outcome = eng
            .run_streamed(
                req,
                &Redactor::default(),
                None,
                tx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let (out, err) = collector.await.unwrap();
        (outcome, out, err)
    }

    #[tokio::test]
    async fn streamed_run_delivers_stdout_and_a_zero_exit() {
        let (outcome, out, _err) = run_streamed_collect(&engine(), req(echo_hello())).await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(
            String::from_utf8_lossy(&out).contains("hello"),
            "stdout was {out:?}"
        );
        assert!(outcome.bytes > 0);
    }

    #[tokio::test]
    async fn streamed_run_ignores_the_output_ceiling() {
        // Far more than MAX_OUTPUT_BYTES: the buffered path would truncate at
        // 1 MiB, the streamed path must deliver all of it.
        let cmd = if cfg!(windows) {
            "1..40000 | ForEach-Object { 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' }"
        } else {
            "for i in $(seq 1 40000); do echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done"
        };
        let mut r = req(cmd);
        // Even a tiny requested ceiling must be ignored by the streamed path.
        r.max_output_bytes = 4096;
        let (outcome, out, _err) = run_streamed_collect(&engine(), r).await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert!(
            out.len() > 1024 * 1024,
            "streamed output was capped at {} bytes — the ceiling was not ignored",
            out.len()
        );
    }

    #[tokio::test]
    async fn streamed_run_has_no_wall_clock() {
        // A command that sleeps well past MAX_TIMEOUT_MS would be killed by
        // the buffered path; the streamed path must let it finish. (Kept
        // short in wall-clock terms — the point is that `timeout_ms` is not
        // consulted, which a 2 s sleep with a 10 ms requested timeout proves.)
        let cmd = if cfg!(windows) {
            "Start-Sleep -Milliseconds 1500; Write-Output done"
        } else {
            "sleep 1.5; echo done"
        };
        let mut r = req(cmd);
        r.timeout_ms = 10; // would kill it instantly if it were honoured
        let (outcome, out, _err) = run_streamed_collect(&engine(), r).await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(String::from_utf8_lossy(&out).contains("done"), "{out:?}");
    }

    #[tokio::test]
    async fn streamed_run_is_redacted() {
        let token = shaped("agenttoken", 24);
        let redactor = Redactor::new([token.clone()]);
        let cmd = if cfg!(windows) {
            format!("Write-Output 'tok={token} end'")
        } else {
            format!("echo 'tok={token} end'")
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Chunk>(8);
        let collector = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(c) = rx.recv().await {
                out.extend_from_slice(&c.bytes);
            }
            out
        });
        let outcome = engine()
            .run_streamed(
                req(&cmd),
                &redactor,
                None,
                tx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let out = collector.await.unwrap();
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert!(
            !out.windows(token.len()).any(|w| w == token.as_bytes()),
            "the secret reached the sink unredacted: {:?}",
            String::from_utf8_lossy(&out)
        );
        assert!(String::from_utf8_lossy(&out).contains(MASK));
    }

    #[tokio::test]
    async fn streamed_run_aborts_and_kills_the_command() {
        let cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let (tx, _rx) = tokio::sync::mpsc::channel::<Chunk>(8);
        let abort = tokio_util::sync::CancellationToken::new();
        let eng = Arc::new(engine());
        let runner = {
            let eng = eng.clone();
            let abort = abort.clone();
            tokio::spawn(async move {
                eng.run_streamed(req(cmd), &Redactor::default(), None, tx, abort)
                    .await
            })
        };
        // Let it reach the process, then abort as the SSH channel-close path
        // does.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        abort.cancel();
        let started = std::time::Instant::now();
        let outcome = runner.await.unwrap();
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled"),
            "error was {:?}",
            outcome.error
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "abort did not stop the 30 s sleep promptly ({:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_streamed_run_refuses_an_already_cancelled_caller() {
        // The SSH channel closed during the consent wait: the command must
        // not start at all.
        let (tx, _rx) = tokio::sync::mpsc::channel::<Chunk>(8);
        let abort = tokio_util::sync::CancellationToken::new();
        abort.cancel();
        let outcome = engine()
            .run_streamed(req(echo_hello()), &Redactor::default(), None, tx, abort)
            .await;
        assert!(
            outcome.error.is_some(),
            "a cancelled caller must not run the command"
        );
        assert_eq!(outcome.exit_code, None, "nothing should have been spawned");
    }

    #[tokio::test]
    async fn streamed_stdin_reaches_the_command() {
        let (sin_tx, sin_rx) = tokio::sync::mpsc::channel(4);
        sin_tx.send(b"streamed-".to_vec()).await.unwrap();
        sin_tx.send(b"stdin-ok".to_vec()).await.unwrap();
        drop(sin_tx);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Chunk>(8);
        let collector = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(c) = rx.recv().await {
                if c.stream == OutStream::Stdout {
                    out.extend_from_slice(&c.bytes);
                }
            }
            out
        });
        let outcome = engine()
            .run_streamed(
                req(cat_stdin()),
                &Redactor::default(),
                Some(sin_rx),
                tx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let out = collector.await.unwrap();
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert!(
            String::from_utf8_lossy(&out).contains("streamed-stdin-ok"),
            "fed stdin did not reach the command: {out:?}"
        );
    }

    #[test]
    fn outcome_hash_separates_the_two_streams() {
        let a = ExecOutcome {
            stdout: "one".into(),
            stderr: "two".into(),
            ..Default::default()
        };
        let b = ExecOutcome {
            stdout: "onetwo".into(),
            stderr: String::new(),
            ..Default::default()
        };
        // Identical concatenation, materially different runs: "printed two on
        // stderr" vs "printed nothing on stderr". The audit hash must tell
        // them apart.
        assert_eq!(a.output_bytes(), b.output_bytes());
        assert_ne!(a.output_sha256(), b.output_sha256());
        assert_eq!(a.output_sha256().len(), 64);
    }
}

/// Running a command as the signed-in console user (roomler SSH P5b).
///
/// Windows has no way to hand `tokio::process::Command` a token — the identity
/// is chosen at `CreateProcessAsUserW` time — so this path cannot reuse the
/// ordinary spawn. It reuses everything else: the caller has already taken the
/// concurrency permit and registered the cancel channel, and it enforces the
/// same wall-clock timeout, the same COMBINED output ceiling and the same
/// process-tree kill, so a session here is bounded exactly like Fleet RPC.
///
/// Requires the caller to be SYSTEM (`WTSQueryUserToken` returns
/// `ERROR_PRIVILEGE_NOT_HELD` otherwise): the SYSTEM service, or a
/// SystemContext worker. An attended worker runs as the signed-in user even
/// under a perMachine install (FR-94 §2), so on such a device Fleet RPC
/// reaches this through the anchored service (`crate::exec_service`). That is
/// reported as a refusal, not a fallback — see [`RunAs`].
#[cfg(windows)]
mod win_console {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use super::{Chunk, ExecOutcome, OutStream, Output};
    use crate::win_service::supervisor;

    /// Build the command line `CreateProcessAsUserW` receives.
    ///
    /// Quoting matters more here than in the ordinary path: there is no argv
    /// array, only one string the child re-parses. The command itself is
    /// wrapped in double quotes with any embedded `"` doubled, which is what
    /// both `cmd` and PowerShell expect for a single argument.
    pub(super) fn build_cmdline(program: &str, args: &[&str], command: &str) -> String {
        let mut s = String::with_capacity(program.len() + command.len() + 32);
        s.push('"');
        s.push_str(program);
        s.push('"');
        for a in args {
            s.push(' ');
            s.push_str(a);
        }
        s.push(' ');
        s.push('"');
        s.push_str(&command.replace('"', "\"\""));
        s.push('"');
        s
    }

    /// FR-97 P4b — the command line for running `program` itself: the quoted
    /// path and nothing else. No shell stands in front of it and no command
    /// argument follows, so nothing a caller sends can become an argument. A
    /// path that holds a `"` (Windows allows none) is refused rather than
    /// escaped.
    #[cfg(feature = "ssh-server")]
    pub(super) fn build_program_cmdline(program: &str) -> Option<String> {
        (!program.contains('"')).then(|| format!("\"{program}\""))
    }

    /// Where the child starts.
    pub(super) enum StartIn {
        /// The caller's directory, or (`None`) this process's own.
        Dir(Option<String>),
        /// FR-97 P4b — the console user's profile, read from the token the
        /// child runs under. OpenSSH starts `sftp-server` in the user's home,
        /// and an SFTP client resolves every relative path against wherever
        /// it started: inheriting this process's directory (System32, for a
        /// service) would send a bare `put` somewhere the user cannot write.
        /// P5b: an SSH command with no directory of its own starts there too.
        Profile,
    }

    /// The console user, as [`run_cmdline`] does for a shell command, but for
    /// `program` itself (FR-97 P4b, `sftp-server`), started in their profile.
    #[cfg(feature = "ssh-server")]
    pub(super) async fn run_program(
        program: &str,
        output: Output,
        cancel: impl std::future::Future<Output = ()>,
        stdin: Option<super::StdinFeed>,
    ) -> ExecOutcome {
        let Some(cmdline) = build_program_cmdline(program) else {
            return ExecOutcome::failed(format!("not a program path: {program}"));
        };
        // No job: `sftp-server` starts nothing, and ends on its stdin's EOF when
        // this process goes.
        run_cmdline(
            cmdline,
            StartIn::Profile,
            None,
            output,
            cancel,
            stdin,
            false,
        )
        .await
    }

    /// Spawn a shell command as the console user ([`run_cmdline`]), started
    /// in `start_in`.
    // 9 params: the same set `spawn_and_wait` hands over, one for one.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run(
        program: &str,
        args: &[&str],
        command: &str,
        start_in: StartIn,
        timeout_ms: Option<u64>,
        output: Output,
        cancel: impl std::future::Future<Output = ()>,
        stdin: Option<super::StdinFeed>,
        session_owned: bool,
    ) -> ExecOutcome {
        let cmdline = build_cmdline(program, args, command);
        run_cmdline(
            cmdline,
            start_in,
            timeout_ms,
            output,
            cancel,
            stdin,
            session_owned,
        )
        .await
    }

    /// Spawn as the console user, drain both pipes, enforce the bounds.
    ///
    /// FR-89: `output` decides the drain — to a `Vec` against the combined
    /// budget (Fleet RPC), or chunk by chunk into the redaction stage's raw
    /// channel (Roomler SSH), through the very same three pipes. The
    /// `docs/roomler-ssh.md` note that `CreateProcessAsUserW` had "no pipes
    /// variant" was outdated the day this module shipped (P5b); what was
    /// missing was a drain that hands bytes on instead of collecting them.
    // 7 params: `run`'s, past its command line.
    #[allow(clippy::too_many_arguments)]
    async fn run_cmdline(
        cmdline: String,
        start_in: StartIn,
        timeout_ms: Option<u64>,
        output: Output,
        cancel: impl std::future::Future<Output = ()>,
        stdin: Option<super::StdinFeed>,
        session_owned: bool,
    ) -> ExecOutcome {
        let with_stdin = stdin.is_some();

        let Some(session) = supervisor::active_console_session_id() else {
            return ExecOutcome::failed(
                "no user is signed in at the console, so there is no session to run as. \
                 Set the device's SSH policy to `daemon` if a SYSTEM session is intended.",
            );
        };

        let token = match supervisor::query_user_token(session) {
            Ok(Some(t)) => t,
            Ok(None) => {
                return ExecOutcome::failed(format!(
                    "console session {session} has no user token (nobody is signed in at the \
                     console); nothing to run as"
                ));
            }
            Err(e) => {
                // The overwhelmingly likely cause is this process not running
                // as SYSTEM, so say that rather than echoing a bare error
                // number — and not "install perMachine": an attended
                // perMachine worker is the signed-in user too (FR-94 §2).
                return ExecOutcome::failed(format!(
                    "cannot obtain the console user's token ({e}): only a process running as \
                     SYSTEM may. On an attended Windows install the worker runs as the signed-in \
                     user; anchor the device (`roomlerd anchor create`) so commands run through \
                     its SYSTEM service."
                ));
            }
        };

        let cwd = match start_in {
            StartIn::Dir(dir) => dir,
            // The same token, so the directory is the profile of the account
            // the child becomes even if the console changes hands meanwhile.
            // Unreadable, it starts where this process is: the child is still
            // the user, so that costs a relative path, never a privilege.
            StartIn::Profile => {
                let dir = crate::win_identity::profile_dir_of_token(token.raw());
                if dir.is_none() {
                    tracing::warn!(session, "console user's profile directory unreadable");
                }
                dir
            }
        };

        // Everything Win32 happens on ONE blocking thread that owns the child,
        // and hands back the pieces the async side needs. `spawn_blocking`
        // rather than inline: `CreateProcessAsUserW`, `ReadFile` and
        // `WaitForSingleObject` all block, and blocking the runtime here would
        // stall every other session on this device.
        let spawned = tokio::task::spawn_blocking(move || {
            // SAFETY: `token` is a live user token, alive for the call.
            let (child, job) = unsafe {
                super::session_job::spawn_as_console_user(
                    session_owned,
                    token.raw(),
                    &cmdline,
                    cwd.as_deref().map(std::path::Path::new),
                    with_stdin,
                )
            }?;
            let supervisor::CapturedChild {
                process,
                stdout,
                stderr,
                stdin: stdin_pipe,
            } = child;
            let pid = process.pid;

            // BOTH pipes must be drained concurrently. Reading one to EOF
            // first deadlocks as soon as the child fills the other's buffer —
            // the classic two-pipe hang, and it would look like a timeout.
            // Both drains return `read_pipe_to_end`'s shape; the streamed one
            // carries nothing back because it handed everything on.
            let (out_t, err_t) = match output {
                Output::Buffered { max_output } => {
                    let budget = Arc::new(AtomicU64::new(max_output));
                    let budget_err = budget.clone();
                    (
                        std::thread::spawn(move || supervisor::read_pipe_to_end(&stdout, &budget)),
                        std::thread::spawn(move || {
                            supervisor::read_pipe_to_end(&stderr, &budget_err)
                        }),
                    )
                }
                // `blocking_send` is legal here — these are plain threads,
                // not runtime workers — and it is the backpressure: a full
                // raw channel parks the thread, the pipe fills, the child
                // blocks on `WriteFile`.
                Output::Streamed { raw } => {
                    let raw_err = raw.clone();
                    (
                        std::thread::spawn(move || {
                            supervisor::read_pipe_streamed(&stdout, |bytes| {
                                raw.blocking_send(Chunk {
                                    stream: OutStream::Stdout,
                                    bytes,
                                })
                                .is_ok()
                            });
                            (Vec::new(), false)
                        }),
                        std::thread::spawn(move || {
                            supervisor::read_pipe_streamed(&stderr, |bytes| {
                                raw_err
                                    .blocking_send(Chunk {
                                        stream: OutStream::Stderr,
                                        bytes,
                                    })
                                    .is_ok()
                            });
                            (Vec::new(), false)
                        }),
                    )
                }
            };

            Ok::<_, anyhow::Error>((process, pid, out_t, err_t, stdin_pipe, job))
        })
        .await;

        let (process, pid, out_t, err_t, stdin_pipe, job) = match spawned {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return ExecOutcome::failed(format!("spawn as console user failed: {e}")),
            Err(e) => return ExecOutcome::failed(format!("spawn task panicked: {e}")),
        };

        // The caller's stdin, into the pipe the child reads. Anonymous pipes
        // are synchronous, so each write is a short blocking call; the
        // forwarder itself stays async so it can be aborted below.
        let feeder = match (stdin, stdin_pipe) {
            (Some(feed), Some(pipe)) => Some(tokio::spawn(feed_pipe(Arc::new(pipe), feed))),
            _ => None,
        };

        let process = Arc::new(process);
        let waiter = process.clone();
        // The blocking wait is a BACKSTOP, not the deadline: the `select!`
        // below owns the timeout and the cancel, and every one of its exits
        // either saw the process end or terminated it — so this thread always
        // returns, and waiting in hour-long slices only bounds how long one
        // call sits. It used to give up after ONE hour, sized against
        // `MAX_TIMEOUT_MS`; a streamed command (FR-89) has no wall clock and
        // may run longer, and a waiter that returned early would report an
        // exit that had not happened.
        let wait = tokio::task::spawn_blocking(move || {
            while !waiter.wait_for_exit(std::time::Duration::from_secs(3600)) {}
        });
        tokio::pin!(wait);

        // `None` is an arm that never fires — see `spawn_and_wait`.
        let timeout = async move {
            match timeout_ms {
                Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(timeout);
        tokio::pin!(cancel);

        let error = tokio::select! {
            _ = &mut wait => None,
            _ = &mut timeout => {
                super::session_job::end(job.as_ref());
                super::kill_tree_pid(pid).await;
                process.terminate();
                Some(format!("timed out after {}ms", timeout_ms.unwrap_or_default()))
            }
            _ = &mut cancel => {
                super::session_job::end(job.as_ref());
                super::kill_tree_pid(pid).await;
                process.terminate();
                Some("cancelled by the caller".to_string())
            }
        };
        // As on the other path: the command is gone, so a feeder still
        // waiting for the client's EOF ends here. A write in flight fails on
        // its own (the reader died) and drops the last copy of the pipe.
        if let Some(feeder) = feeder {
            feeder.abort();
        }

        // The drain threads end when the pipes hit EOF, which the kill above
        // guarantees even in the timeout path — the child's handles close when
        // it dies. Joining on a blocking pool keeps the runtime free.
        let joined = async {
            tokio::task::spawn_blocking(move || {
                let (o, ot) = out_t.join().unwrap_or_default();
                let (e, et) = err_t.join().unwrap_or_default();
                (o, ot, e, et)
            })
            .await
            .unwrap_or_default()
        };
        let (joined, error) = super::session_job::finish(job, joined, &mut cancel, error).await;
        let (out_bytes, out_trunc, err_bytes, err_trunc) = joined;

        let exit_code = match process.try_wait() {
            Ok(Some(code)) => Some(code as i32),
            _ => None,
        };

        // The text views are filled after redaction (`run_fed`).
        ExecOutcome {
            exit_code: if error.is_some() { None } else { exit_code },
            stdout: String::new(),
            stderr: String::new(),
            stdout_bytes: out_bytes,
            stderr_bytes: err_bytes,
            truncated: out_trunc || err_trunc,
            duration_ms: 0,
            error,
        }
    }

    /// Copy `feed` into the child's stdin pipe, then let the pipe close
    /// (end-of-input) when the last reference drops. Each write is its own
    /// short blocking call, so this task stays abortable.
    async fn feed_pipe(pipe: Arc<supervisor::OwnedHandle>, mut feed: super::StdinFeed) {
        while let Some(chunk) = feed.recv().await {
            let p = pipe.clone();
            let wrote =
                tokio::task::spawn_blocking(move || supervisor::write_all_to_pipe(&p, &chunk))
                    .await;
            if !matches!(wrote, Ok(Ok(()))) {
                // The child stopped reading (exited, or closed its stdin).
                return;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_command_is_one_quoted_argument() {
            let line = build_cmdline("powershell", &["-NoProfile", "-Command"], "echo hi");
            assert_eq!(line, r#""powershell" -NoProfile -Command "echo hi""#);
        }

        /// There is no argv array here — only a string the child re-parses — so
        /// an embedded quote that escaped the wrapper would let the caller's
        /// text become additional ARGUMENTS to the shell rather than its
        /// command. Doubling is what both cmd and PowerShell expect.
        #[test]
        fn embedded_quotes_cannot_break_out_of_the_argument() {
            let line = build_cmdline("cmd", &["/c"], r#"echo "a" & whoami"#);
            assert_eq!(line, r#""cmd" /c "echo ""a"" & whoami""#);
            // The payload stays inside exactly one quoted run: count the quote
            // characters after the program+flags and confirm they pair up.
            let payload = &line[line.find("/c ").unwrap() + 3..];
            assert!(payload.starts_with('"') && payload.ends_with('"'));
            assert_eq!(payload.matches('"').count() % 2, 0);
        }

        /// FR-97 P4b — `sftp-server` runs itself: its quoted path, no shell, no
        /// argument. A path with a quote in it is refused, never escaped.
        #[cfg(feature = "ssh-server")]
        #[test]
        fn a_program_runs_itself_with_nothing_after_it() {
            assert_eq!(
                build_program_cmdline(r"C:\Windows\System32\OpenSSH\sftp-server.exe").as_deref(),
                Some(r#""C:\Windows\System32\OpenSSH\sftp-server.exe""#)
            );
            assert_eq!(build_program_cmdline(r#"C:\a" -x "b.exe"#), None);
        }
    }
}

/// #3303 — a Roomler SSH command, and what it started, end with a lost session
/// on Windows: the client gone, or this daemon gone by any route.
///
/// It rests on the kernel, not on code running. A process-wide exit runs no
/// destructor (a crash, the service host's terminate, the runtime's budget in
/// `runtime_exit`), so the `kill_on_drop` and `taskkill /T` this engine has
/// otherwise cannot keep the promise, and a grandchild is out of `kill_on_drop`'s
/// reach anyway. A kill-on-close job needs neither: the kernel closes the handle
/// as this process goes, and ends every process in the job. The handle is not
/// inheritable, so no child can hold it open past the daemon.
///
/// A Fleet RPC command never gets one, because it may stop this very daemon and
/// has to outlive it (`roomler exec … self-update`).
///
/// A command that ENDS by itself lost nothing, so what it deliberately left
/// running stays, the job let go: `ssh node 'Start-Process msiexec …'` returns
/// at once, and that installer has to go on. An interactive shell's `exit` is
/// different, its session is over and its job closes (`pty/windows.rs`).
///
/// A job was never a boundary against persistence: a process in it can ask
/// another one to start something (`schtasks`, WMI, COM, a service), and that
/// one is outside. `docs/roomler-ssh.md` says what is guaranteed.
#[cfg(windows)]
mod session_job {
    use std::future::Future;
    use std::path::Path;

    use tracing::warn;
    use windows_sys::Win32::Foundation::HANDLE;

    use crate::win_service::supervisor::{self, CapturedChild, JobObject, SpawnAs};

    /// The same words as the pty's: a fleet log search finds both.
    const NO_JOB: &str =
        "ssh: could not put the session in a job object — descendants may outlive it";

    /// Put a child that `CREATE_SUSPENDED` holds at its first instruction in a
    /// job, then let it run. A session with no job loses the guarantee, not the
    /// shell: this may be the operator's one way into the box, so it says so and
    /// goes on. `Err` means it could not run, and the caller ends it.
    pub(super) fn start(child: &tokio::process::Child) -> Result<Option<JobObject>, String> {
        let (Some(process), Some(pid)) = (child.raw_handle(), child.id()) else {
            return Err("the process is gone before it ran".to_string());
        };
        let job = JobObject::kill_on_close().and_then(|job| {
            job.assign(process)?;
            Ok(job)
        });
        let job = match job {
            Ok(job) => Some(job),
            Err(e) => {
                warn!(%e, "{NO_JOB}");
                None
            }
        };
        supervisor::resume_suspended_process(pid).map_err(|e| e.to_string())?;
        Ok(job)
    }

    /// [`supervisor::spawn_in_session_captured`], in a job when `session_owned`,
    /// with [`start`]'s fallback: a process that could not join its job never
    /// ran, so starting it again has no double effect.
    ///
    /// # Safety
    /// `token` must be a live primary token, kept alive across the call.
    pub(super) unsafe fn spawn_as_console_user(
        session_owned: bool,
        token: HANDLE,
        cmdline: &str,
        cwd: Option<&Path>,
        with_stdin: bool,
    ) -> anyhow::Result<(CapturedChild, Option<JobObject>)> {
        if session_owned {
            let started = JobObject::kill_on_close().and_then(|job| {
                // SAFETY: the caller's promise about `token`.
                let child = unsafe {
                    supervisor::spawn_into_job(
                        SpawnAs::User(token),
                        cmdline,
                        cwd,
                        &[],
                        with_stdin,
                        &job,
                    )
                }?;
                Ok((child, job))
            });
            match started {
                Ok((child, job)) => return Ok((child, Some(job))),
                Err(e) => warn!(%e, "{NO_JOB}"),
            }
        }
        // SAFETY: the caller's promise about `token`.
        let child =
            unsafe { supervisor::spawn_in_session_captured(token, cmdline, cwd, with_stdin) }?;
        Ok((child, None))
    }

    /// End every process in the session. Asynchronous, as `TerminateProcess` is:
    /// the pipes reaching EOF is what says they are gone.
    pub(super) fn end(job: Option<&JobObject>) {
        if let Some(job) = job
            && let Err(e) = job.terminate(1)
        {
            warn!(%e, "ssh: could not end the session's job");
        }
    }

    /// The command's exit. A job changes nothing about collecting it; the Unix
    /// side is where it does (#3361).
    pub(super) async fn exited(
        child: &mut tokio::process::Child,
        _job: Option<&JobObject>,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        child.wait().await.map(Some)
    }

    /// The command is over: wait for its output, and settle what it left.
    ///
    /// Something it started may hold its output pipes, and the run waits on
    /// those for as long as that lives, so a client gone has to end this wait
    /// too. With no job there is nothing to end, and the wait is as it always
    /// was. A command that ended by itself has its job let go. `Drop` ends what
    /// is left in any other case, this function's own cancellation included.
    ///
    /// `cancel` is polled only with `error` empty: an `error` is a `cancel` that
    /// has already fired, or a command this run is giving up on.
    pub(super) async fn finish<T>(
        job: Option<JobObject>,
        readers: impl Future<Output = T>,
        cancel: impl Future<Output = ()>,
        error: Option<String>,
    ) -> (T, Option<String>) {
        let Some(job) = job else {
            return (readers.await, error);
        };
        if error.is_some() {
            end(Some(&job));
            return (readers.await, error);
        }
        tokio::pin!(readers);
        tokio::select! {
            out = &mut readers => {
                if let Err(e) = job.let_go() {
                    warn!(%e, "ssh: could not let go of a finished command's job");
                }
                (out, None)
            }
            _ = cancel => {
                end(Some(&job));
                (readers.await, Some("cancelled by the caller".to_string()))
            }
        }
    }
}

/// #3361 — the same lifecycle on Linux and macOS. A Roomler SSH one-shot that
/// its client leaves is ended, and the run stops waiting, even after the
/// command's own process has exited while something it started holds its
/// pipes: what Windows' job gives in its `finish`. The container is the process
/// group the command leads (`process_group(0)` in `spawn_and_wait`). What the
/// command starts stays in it unless it leaves (`setsid`), and one `killpg`
/// ends it.
///
/// What a group does not do is what the kernel does for a job: nothing ends it
/// as this daemon goes. Under systemd the unit's cgroup does; launchd and a
/// daemon nobody supervises reach no group (`docs/roomler-ssh.md` § What
/// outlives a session). A command that ENDS by itself keeps what it started, as
/// on Windows: nothing signals its group after that.
///
/// The shell is not collected while its group may still be signalled. An
/// unreaped zombie keeps its pid reserved, and the group's id with it, so a
/// `killpg` cannot land on a group the kernel has since handed to someone else
/// (the rule `virtual_desktop.rs`'s teardown keeps). [`exited`] waits without
/// collecting, and `spawn_and_wait` collects the shell after [`finish`].
#[cfg(unix)]
mod session_job {
    use std::future::Future;
    use std::time::Duration;

    use tracing::warn;

    /// Worded as Windows' `NO_JOB`, so a fleet log search finds both.
    const NO_GROUP: &str = "ssh: the session's command does not lead its own process group — descendants may outlive it";

    /// How long the output may take to reach its end once the group is ended.
    /// What was in the group is gone within milliseconds of a SIGKILL. A
    /// process that left it (`setsid`) may hold the pipes for as long as it
    /// lives, and the run stops waiting on it here.
    pub(super) const DRAIN_WITHIN: Duration = Duration::from_millis(500);

    /// The session's process group, by the id of the shell that leads it.
    pub(super) struct Group {
        pgid: i32,
    }

    /// The group the command leads. `process_group(0)` made it at the spawn; a
    /// command in any other group runs without the guarantee, as a Windows
    /// command whose job could not be made does, and says so.
    pub(super) fn start(child: &tokio::process::Child) -> Result<Option<Group>, String> {
        let Some(pid) = child.id() else {
            return Err("the process is gone before it ran".to_string());
        };
        let pid = pid as i32;
        // SAFETY: `getpgid(2)` only reads, on our own child, not yet collected.
        let pgid = unsafe { libc::getpgid(pid) };
        if pid <= 1 || pgid != pid {
            warn!(pid, pgid, "{NO_GROUP}");
            return Ok(None);
        }
        Ok(Some(Group { pgid }))
    }

    /// End every process in the group. Called only while its leader is not
    /// collected: by the arms of `spawn_and_wait`'s wait, before `kill_tree`
    /// collects the shell, and by [`finish`], while the shell is the zombie
    /// [`exited`] left.
    pub(super) fn end(group: Option<&Group>) {
        let Some(group) = group else {
            return;
        };
        // SAFETY: `killpg(2)` on the group this run's command leads. Its
        // leader is not collected yet (above), so the id is still this group's.
        if unsafe { libc::killpg(group.pgid, libc::SIGKILL) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                warn!(%e, "ssh: could not end the session's process group");
            }
        }
    }

    /// The command's exit. With a group the shell is left uncollected
    /// (`WNOWAIT`) and the answer is `Ok(None)`: `spawn_and_wait` collects it
    /// after [`finish`]. With none this is `Child::wait`, as ever.
    pub(super) async fn exited(
        child: &mut tokio::process::Child,
        group: Option<&Group>,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let Some(group) = group else {
            return child.wait().await.map(Some);
        };
        let pid = group.pgid;
        tokio::task::spawn_blocking(move || wait_exit(pid))
            .await
            .map_err(std::io::Error::other)??;
        Ok(None)
    }

    /// Block until our child `pid` has exited, and leave it waitable. The
    /// thread is the command's for its whole run, as `win_console`'s waiter
    /// is, and the per-device permit bounds how many there are.
    fn wait_exit(pid: i32) -> std::io::Result<()> {
        loop {
            // SAFETY: `siginfo_t` is plain data that `waitid` fills in;
            // all-zero is a valid value for it.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `waitid(2)` on our own child, with a live out-pointer.
            // `WNOWAIT` leaves it waitable, so `Child::wait` collects it later.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }

    /// Stops the run's two readers when the run stops waiting on them
    /// ([`drained`]). A pipe held past that point is read by nobody, as when
    /// an OpenSSH session's reader goes, and its holder's next write fails.
    pub(super) struct StopReaders(pub(super) [tokio::task::AbortHandle; 2]);

    impl Drop for StopReaders {
        fn drop(&mut self) {
            for reader in &self.0 {
                reader.abort();
            }
        }
    }

    /// The command is over: wait for its output, and settle what it left, as
    /// Windows' `finish` does with the job.
    ///
    /// A command that ended by itself, its output at its end, keeps what it
    /// left running: nothing signals its group after this. A client gone ends
    /// the group. After that the run waits for its output at most
    /// [`DRAIN_WITHIN`]: what left the group may hold the pipes past it, and
    /// is not the session's to end. With no group the wait is as it always
    /// was.
    ///
    /// `cancel` is polled only with `error` empty, as on Windows. An `error`
    /// here is a run whose wait has already ended the group (`end`, then
    /// `kill_tree`) while its leader held the id; it is not signalled again.
    pub(super) async fn finish<T: Default>(
        group: Option<Group>,
        readers: impl Future<Output = T>,
        cancel: impl Future<Output = ()>,
        error: Option<String>,
    ) -> (T, Option<String>) {
        let Some(group) = group else {
            return (readers.await, error);
        };
        if error.is_some() {
            return (drained(readers).await, error);
        }
        tokio::pin!(readers);
        tokio::select! {
            out = &mut readers => (out, None),
            _ = cancel => {
                end(Some(&group));
                (drained(readers).await, Some("cancelled by the caller".to_string()))
            }
        }
    }

    /// The output once every writer of its pipes is gone, or nothing once
    /// [`DRAIN_WITHIN`] has passed. Dropping `readers` stops the readers
    /// ([`StopReaders`]), so the run's redaction stage sees its end too.
    async fn drained<T: Default>(readers: impl Future<Output = T>) -> T {
        match tokio::time::timeout(DRAIN_WITHIN, readers).await {
            Ok(out) => out,
            Err(_) => {
                warn!(
                    "ssh: a process outside the session's process group holds its output; the run stops waiting on it"
                );
                T::default()
            }
        }
    }
}

/// #3361 — what a Roomler SSH one-shot leaves when it ends, on Linux. The
/// session's container is its process group: the engine makes the shell lead
/// one (`process_group(0)` in `spawn_and_wait`), and what the shell starts in
/// the background stays in it unless it leaves (`setsid`).
///
/// Signal safety: every group these tests signal is one the engine made for
/// the test's own command. Its id is the shell's pid, which the shell wrote
/// itself; it is never the test process's own group, nor 0 or 1; and it is
/// signalled only while a process the test watches is still in it, so the id
/// cannot have been handed to anyone else (a group's id stays reserved while
/// it has a member).
#[cfg(all(test, target_os = "linux"))]
mod session_group_tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::*;

    /// How long a command may take to start and say who it is, on a busy
    /// runner.
    const STARTS_WITHIN: Duration = Duration::from_secs(30);
    /// How long the engine is given to see its shell's exit before the
    /// client goes: the run is then in its final wait, on the pipes.
    const SETTLE: Duration = Duration::from_secs(2);
    /// AC1: how long the test waits for a run that should end at once. A run
    /// still waiting this long after its client left is the bug.
    const STILL_WAITING_AFTER: Duration = Duration::from_secs(10);
    /// AC2: how soon after its client left the run ends.
    const ENDS_WITHIN: Duration = Duration::from_secs(1);
    /// How long a process that must survive is watched for (the Windows
    /// tests' bar).
    const STILL_THERE_FOR: Duration = Duration::from_secs(3);

    /// Roomler SSH's request (`ssh.rs`): the host's own shell, in a session.
    fn session(command: String, request_id: &str) -> ExecRequest {
        ExecRequest {
            request_id: request_id.into(),
            shell: String::new(),
            command,
            timeout_ms: 300_000,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: RunAs::Daemon,
            start_in_home: false,
            session_owned: true,
        }
    }

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "roomlerd-3361-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A one-shot that starts `start` in the background, writes "<its own
    /// pid> <the background pid>" to `pids`, and exits at once.
    fn leaves(dir: &Path, start: &str) -> String {
        let tmp = dir.join("pids.tmp");
        format!(
            "{start} & echo \"$$ $!\" > '{tmp}' && mv '{tmp}' '{pids}'",
            tmp = tmp.display(),
            pids = dir.join("pids").display()
        )
    }

    /// A process, by its pid and its start time, so a recycled pid is never
    /// taken for it.
    #[derive(Debug, Clone, Copy)]
    struct Proc {
        pid: i32,
        start: u64,
    }

    /// The state letter and the start time in `/proc/<pid>/stat`.
    fn stat(pid: i32) -> Option<(char, u64)> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Past the command's name, which may hold anything but ends at the
        // last ')': the state is field 3, the start time field 22.
        let rest: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
        let state = rest.first()?.chars().next()?;
        let start = rest.get(19)?.parse().ok()?;
        Some((state, start))
    }

    impl Proc {
        fn of(pid: i32) -> Self {
            Self::seen(pid).unwrap_or_else(|| panic!("process {pid} is gone before it was watched"))
        }

        /// `None` once it has been collected: a shell that exits at once may
        /// be, before the test first looks.
        fn seen(pid: i32) -> Option<Self> {
            stat(pid).map(|(_, start)| Self { pid, start })
        }

        /// Here, the same process, and not a zombie: a zombie has exited and
        /// waits only to be collected.
        fn running(&self) -> bool {
            matches!(stat(self.pid), Some((state, start))
                if start == self.start && !matches!(state, 'Z' | 'X'))
        }

        async fn gone_within(&self, within: Duration) -> bool {
            let deadline = Instant::now() + within;
            loop {
                if !self.running() {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    fn pgid_of(pid: i32) -> Option<i32> {
        // SAFETY: `getpgid(2)` only reads; a pid that is gone answers -1.
        let g = unsafe { libc::getpgid(pid) };
        (g > 0).then_some(g)
    }

    fn own_group() -> i32 {
        // SAFETY: `getpgrp(2)` cannot fail.
        unsafe { libc::getpgrp() }
    }

    /// The group the engine made the test's shell lead, and a process of the
    /// test's in it. Whatever the verdict, what is left in it ends with the
    /// test.
    struct Group {
        leader: i32,
        member: Proc,
    }

    impl Group {
        fn new(leader: i32, member: Proc) -> Self {
            let own = own_group();
            assert!(
                leader > 1 && leader != own,
                "the shell {leader} must lead a group of its own (the test's is {own})"
            );
            assert_eq!(
                pgid_of(member.pid),
                Some(leader),
                "process {} is not in the group its shell {leader} leads",
                member.pid
            );
            Self { leader, member }
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            // While the member is in it, the group's id is still this group's.
            if self.member.running() && pgid_of(self.member.pid) == Some(self.leader) {
                // SAFETY: `killpg(2)` on the group the engine made for this
                // test's command, checked above.
                unsafe {
                    libc::killpg(self.leader, libc::SIGKILL);
                }
            }
        }
    }

    /// A process that left the session's group: `setsid` made it lead a
    /// session and a group of its own. It is ended by its own pid, and only
    /// while it is still that process.
    struct Lone(Proc);

    impl Lone {
        fn new(p: Proc) -> Self {
            // SAFETY: `getsid(2)` only reads.
            let sid = unsafe { libc::getsid(p.pid) };
            assert!(
                p.pid > 1 && sid == p.pid && pgid_of(p.pid) == Some(p.pid) && p.pid != own_group(),
                "process {} should lead a session and a group of its own (sid {sid})",
                p.pid
            );
            Self(p)
        }
    }

    impl Drop for Lone {
        fn drop(&mut self) {
            if self.0.running() {
                // SAFETY: `kill(2)` on one process the test started, checked
                // by its start time to still be that process.
                unsafe {
                    libc::kill(self.0.pid, libc::SIGKILL);
                }
            }
        }
    }

    /// The numbers the shell wrote to `file`, once it has.
    async fn said<T>(file: &Path, n: usize, run: &tokio::task::JoinHandle<T>) -> Vec<i32> {
        let deadline = Instant::now() + STARTS_WITHIN;
        loop {
            // Read the run's state first: a shell writes before it exits.
            let finished = run.is_finished();
            if let Ok(text) = std::fs::read_to_string(file) {
                let got: Vec<i32> = text
                    .split_whitespace()
                    .filter_map(|w| w.parse().ok())
                    .collect();
                if got.len() == n {
                    return got;
                }
            }
            assert!(
                !finished,
                "the run ended before its shell wrote {}",
                file.display()
            );
            assert!(
                Instant::now() < deadline,
                "nothing in {} within {STARTS_WITHIN:?}",
                file.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait for the shell to have exited, then let the engine see it.
    async fn exited<T>(shell: i32, run: &tokio::task::JoinHandle<T>) {
        if let Some(shell) = Proc::seen(shell) {
            assert!(
                shell.gone_within(STARTS_WITHIN).await,
                "the shell {} did not exit within {STARTS_WITHIN:?}",
                shell.pid
            );
        }
        tokio::time::sleep(SETTLE).await;
        assert!(
            !run.is_finished(),
            "the run ended with its shell, so nothing held its pipes: the test proves nothing"
        );
    }

    /// The run, which its client has just left: how long it took to end, and
    /// what it said.
    async fn ends<T>(run: &mut tokio::task::JoinHandle<T>) -> (Duration, T) {
        let left = Instant::now();
        match tokio::time::timeout(STILL_WAITING_AFTER, run).await {
            Ok(outcome) => (left.elapsed(), outcome.unwrap()),
            Err(_) => panic!(
                "the run was still waiting {STILL_WAITING_AFTER:?} after its client left, on a \
                 background process that holds its pipes (#3361)"
            ),
        }
    }

    /// AC1 and AC2 — `ssh node 'sleep 1000 & exit'`: the shell has exited,
    /// and what it started holds its output pipes, so the run waits on them.
    /// A client gone ends that wait, and the session's process group with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_client_gone_after_the_command_exited_ends_its_group() {
        let dir = folder();
        let (sink, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
        tokio::spawn(async move { while chunks.recv().await.is_some() {} });
        let abort = tokio_util::sync::CancellationToken::new();
        let mut run = {
            let req = session(leaves(&dir, "sleep 1000"), "t3361-streamed");
            let abort = abort.clone();
            tokio::spawn(async move {
                ExecEngine::new()
                    .run_streamed(req, &Redactor::default(), None, sink, abort)
                    .await
            })
        };
        let pids = said(&dir.join("pids"), 2, &run).await;
        let (shell, left) = (pids[0], Proc::of(pids[1]));
        let _group = Group::new(shell, left);
        exited(shell, &run).await;

        abort.cancel();
        let (took, outcome) = ends(&mut run).await;
        assert!(
            took < ENDS_WITHIN,
            "the run ended {took:?} after its client left, past {ENDS_WITHIN:?}"
        );
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled"),
            "{outcome:?}"
        );
        assert!(
            left.gone_within(ENDS_WITHIN).await,
            "the background process outlived the client"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same one-shot on the buffered path (`ssh_exec_streaming = false`,
    /// `run_fed`): its final wait hears the run's cancel too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancel_after_the_command_exited_ends_its_group_on_the_buffered_path() {
        let dir = folder();
        let eng = Arc::new(ExecEngine::new());
        let mut run = {
            let req = session(leaves(&dir, "sleep 1000"), "t3361-buffered");
            let eng = eng.clone();
            tokio::spawn(async move { eng.run_fed(req, &Redactor::default(), None).await })
        };
        let pids = said(&dir.join("pids"), 2, &run).await;
        let (shell, left) = (pids[0], Proc::of(pids[1]));
        let _group = Group::new(shell, left);
        exited(shell, &run).await;

        assert!(
            eng.cancel("t3361-buffered").await,
            "the run is not in flight"
        );
        let (took, outcome) = ends(&mut run).await;
        assert!(
            took < ENDS_WITHIN,
            "the run ended {took:?} after its cancel, past {ENDS_WITHIN:?}"
        );
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled"),
            "{outcome:?}"
        );
        assert!(
            left.gone_within(ENDS_WITHIN).await,
            "the background process outlived the cancel"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A process that left the session's group (`setsid`) is out of the
    /// session's reach, as a process another service started is out of a
    /// job's on Windows. It holds the pipes, and still does not hold the run
    /// past its client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_process_that_left_the_group_does_not_hold_the_run_past_its_client() {
        let dir = folder();
        let (tmp, away) = (dir.join("away.tmp"), dir.join("away"));
        let start = format!(
            "setsid sh -c 'echo $$ > {tmp} && mv {tmp} {away}; exec sleep 1000'",
            tmp = tmp.display(),
            away = away.display()
        );
        let (sink, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
        tokio::spawn(async move { while chunks.recv().await.is_some() {} });
        let abort = tokio_util::sync::CancellationToken::new();
        let mut run = {
            let req = session(leaves(&dir, &start), "t3361-setsid");
            let abort = abort.clone();
            tokio::spawn(async move {
                ExecEngine::new()
                    .run_streamed(req, &Redactor::default(), None, sink, abort)
                    .await
            })
        };
        let shell = said(&dir.join("pids"), 2, &run).await[0];
        let away = Proc::of(said(&away, 1, &run).await[0]);
        let _away = Lone::new(away);
        exited(shell, &run).await;

        abort.cancel();
        let (took, outcome) = ends(&mut run).await;
        // It waits out the drain by design: nothing ends what holds the pipes.
        let bound = session_job::DRAIN_WITHIN + ENDS_WITHIN;
        assert!(
            took < bound,
            "the run ended {took:?} after its client left, past {bound:?}"
        );
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled"),
            "{outcome:?}"
        );
        // What a session cannot promise (`docs/roomler-ssh.md`).
        assert!(
            away.running(),
            "a process outside the session's group ended with it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC3 — a one-shot that ENDS by itself lost nothing: what it started in
    /// the background stays, through the command's end and a client that
    /// leaves after it. The counterpart of the Windows
    /// `what_a_command_left_running_when_it_ended_stays`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_command_left_running_when_it_ended_stays() {
        let dir = folder();
        let (sink, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
        tokio::spawn(async move { while chunks.recv().await.is_some() {} });
        let abort = tokio_util::sync::CancellationToken::new();
        let mut run = {
            let req = session(leaves(&dir, "sleep 1000 > /dev/null 2>&1"), "t3361-ended");
            let abort = abort.clone();
            tokio::spawn(async move {
                ExecEngine::new()
                    .run_streamed(req, &Redactor::default(), None, sink, abort)
                    .await
            })
        };
        let pids = said(&dir.join("pids"), 2, &run).await;
        let left = Proc::of(pids[1]);
        let _group = Group::new(pids[0], left);
        let outcome = tokio::time::timeout(STARTS_WITHIN, &mut run)
            .await
            .expect(
                "a command whose background process holds none of its pipes ends with its shell",
            )
            .unwrap();
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert_eq!(outcome.exit_code, Some(0), "{outcome:?}");
        assert!(
            !left.gone_within(STILL_THERE_FOR).await,
            "it ended with the command"
        );
        abort.cancel();
        assert!(
            !left.gone_within(STILL_THERE_FOR).await,
            "it ended with a client that left after the command had ended"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other side of the line: a Fleet RPC command has no container, and
    /// its final wait is as it always was. A cancel after it exited ends
    /// nothing it left, and the run waits on the holder of its pipes, which
    /// the test then ends itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_fleet_rpc_commands_final_wait_is_as_it_was() {
        let dir = folder();
        let eng = Arc::new(ExecEngine::new());
        let mut run = {
            let mut req = session(leaves(&dir, "sleep 1000"), "t3361-fleet");
            req.session_owned = false;
            let eng = eng.clone();
            tokio::spawn(async move { eng.run_fed(req, &Redactor::default(), None).await })
        };
        let pids = said(&dir.join("pids"), 2, &run).await;
        let (shell, left) = (pids[0], Proc::of(pids[1]));
        let group = Group::new(shell, left);
        exited(shell, &run).await;

        assert!(eng.cancel("t3361-fleet").await, "the run is not in flight");
        assert!(
            !left.gone_within(STILL_THERE_FOR).await,
            "a cancel after a Fleet RPC command exited ended what it left"
        );
        assert!(
            !run.is_finished(),
            "a Fleet RPC command's final wait heard its cancel"
        );
        // Ends the holder, through the group the engine made for this command.
        drop(group);
        let outcome = tokio::time::timeout(STILL_WAITING_AFTER, &mut run)
            .await
            .expect("the run ends once the holder of its pipes is gone")
            .unwrap();
        assert_eq!(outcome.error, None, "{outcome:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// #3303 — nothing outlives a Roomler SSH session, on Windows. A daemon that
/// leaves runs none of its destructors for certain (a crash, the service host's
/// terminate, the watchdog's `exit(2)`), so these tests leave the way those do:
/// a copy of this test binary plays the daemon, starts the session, and calls
/// `exit`. What the session started is watched from outside it.
///
/// #4444 — a cell that goes red says where it stopped. Each step of its chain
/// leaves a mark in the cell's folder, the stand-in's own output goes there
/// too, and the message reads them back beside what of it still runs.
#[cfg(all(test, windows))]
pub(crate) mod session_lifetime {
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant, SystemTime};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
        WaitForSingleObject,
    };

    use super::*;

    const STAND_IN: &str = "ROOMLERD_TEST_STAND_IN_DAEMON";
    /// Under the whole Windows suite a PowerShell one-liner took 8-10+ s on the
    /// 4-core runner (#3002). It counts from the cell's [`Turn`], never from
    /// its wait for one (#4444). A green cell reports in about 1.5 s on CI, so
    /// a red at this deadline is a stall, not a slow start: its message says
    /// where.
    const COMMAND_STARTS_WITHIN: Duration = Duration::from_secs(120);
    /// How long a process of the session may take to be gone, on a loaded
    /// runner. The kernel ends a job's processes as its last handle closes.
    pub(crate) const GONE_WITHIN: Duration = Duration::from_secs(15);
    /// How long a process that must survive is watched for.
    const STILL_THERE_FOR: Duration = Duration::from_secs(3);

    /// #4444 — the marks a cell leaves in its folder. The stand-in's own
    /// output, and the lines [`said`] writes, which name its steps:
    const OWN_OUT: &str = "stand-in.out";
    const OWN_ERR: &str = "stand-in.err";
    const UP: &str = "up: the";
    pub(crate) const RUNTIME_BUILT: &str = "its runtime is built";
    pub(crate) const PTY_UP: &str = "its pty is up";
    const RUN_RETURNED: &str = "the run returned";
    /// The shell's pid, written by its first line; a nested shell's, by its.
    const SHELL_RAN: &str = "shell";
    const INNER_RAN: &str = "inner";
    /// The pids the command reports, the last thing it does.
    const STARTED: &str = "started";
    /// What the command wrote, as the session's client got it.
    const OUTPUT: &str = "output";
    /// How much of the end of each file a red shows.
    const SHOWN: usize = 4096;

    /// #4444 — one cell at a time runs a PowerShell that calls `Start-Process`.
    /// Twice on CI (2026-11-19 and 11-25) the four such cells here started
    /// theirs within 4 s of each other, and all four stalled to their deadline
    /// together, while a cmd cell beside them and the PowerShells started as
    /// they failed ran in seconds. Taking turns removes that start, and a red
    /// then names the one cell it stopped in. A cell holds its turn from before
    /// its first process to after its last look. Tokio's mutex: the tokio
    /// cells hold it across `.await`, and it does not poison, so a red leaves
    /// the next cell its turn.
    static TURNS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A cell's turn ([`TURNS`]).
    pub(crate) struct Turn {
        _held: tokio::sync::MutexGuard<'static, ()>,
    }

    impl Turn {
        /// In a plain `#[test]`, which runs no runtime: `blocking_lock` panics
        /// inside one.
        pub(crate) fn wait() -> Self {
            Self {
                _held: TURNS.blocking_lock(),
            }
        }

        /// In a tokio test.
        pub(crate) async fn wait_async() -> Self {
            Self {
                _held: TURNS.lock().await,
            }
        }
    }

    /// One process, held by a handle, so a reused pid cannot answer for it. A
    /// test leaves none running, whatever it found.
    pub(crate) struct Watched(HANDLE);

    impl Watched {
        pub(crate) fn open(pid: u32) -> Self {
            // SAFETY: a documented call; the handle is owned from here on.
            let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
            assert!(!h.is_null(), "process {pid} is gone before it was watched");
            Self(h)
        }

        pub(crate) fn gone_within(&self, within: Duration) -> bool {
            // SAFETY: a live handle opened with SYNCHRONIZE.
            unsafe { WaitForSingleObject(self.0, within.as_millis() as u32) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for Watched {
        fn drop(&mut self) {
            // SAFETY: a live handle opened with TERMINATE, closed once.
            unsafe {
                TerminateProcess(self.0, 1);
                CloseHandle(self.0);
            }
        }
    }

    /// What a stand-in was started to do, when this process is one.
    pub(crate) fn stand_in_args() -> Option<(String, PathBuf)> {
        let spec = std::env::var(STAND_IN).ok()?;
        let (mode, dir) = spec.split_once('|')?;
        Some((mode.to_string(), PathBuf::from(dir)))
    }

    /// In the stand-in: leave when told, the way a crash leaves. `exit` runs no
    /// destructor of anything a task holds.
    pub(crate) fn exit_when_told(dir: &Path) -> ! {
        while !dir.join("go").exists() {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(0)
    }

    /// In the stand-in, first: say it is up, on its stderr, with the daemon's
    /// own log beside it there (#4444).
    #[expect(
        clippy::disallowed_methods,
        reason = "a test stand-in's own stderr, read by its test (root clippy.toml, #3938)"
    )]
    pub(crate) fn up(mode: &str) {
        use tracing_subscriber::util::SubscriberInitExt as _;
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .finish()
            .try_init();
        said(&format!("{UP} {mode} stand-in, pid {}", std::process::id()));
    }

    /// In the stand-in: a line of how far it has got, on its stderr, which its
    /// cell reads back only on a red (#4444).
    pub(crate) fn said(what: &str) {
        eprintln!("{} {what}", clock(SystemTime::now()));
    }

    /// `t` as UTC `HH:MM:SS.mmm`, the clock a CI log's lines carry.
    fn clock(t: SystemTime) -> String {
        let since = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let s = since.as_secs() % 86_400;
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            s / 3600,
            s / 60 % 60,
            s % 60,
            since.subsec_millis()
        )
    }

    /// In the stand-in: what the command writes, kept in `<dir>\output` for a
    /// red to show. Holding `chunks` open, as `mem::forget` did, also keeps the
    /// run's forwarder reading: a sink nobody holds stops it.
    async fn keep_output(mut chunks: tokio::sync::mpsc::Receiver<Chunk>, dir: PathBuf) {
        use std::io::Write as _;
        let mut file = std::fs::File::create(dir.join(OUTPUT)).ok();
        while let Some(chunk) = chunks.recv().await {
            if let Some(file) = file.as_mut() {
                let _ = file.write_all(&chunk.bytes);
            }
        }
    }

    /// PowerShell that writes its pid to `<dir>\shell` with its first line, a
    /// .NET call that loads no module (#4444), then starts a long `ping` and
    /// writes this shell's pid and its to `<dir>\started`, the last thing it
    /// does before `then`. No double quote in it: the pty's command line does
    /// not quote what it is given.
    pub(crate) fn starts_a_child_then(dir: &Path, then: &str) -> String {
        format!(
            "[IO.File]::WriteAllText('{}', [string]$PID); \
             $p = Start-Process ping.exe -ArgumentList '-n','300','127.0.0.1' -WindowStyle Hidden \
             -PassThru; Set-Content -LiteralPath '{}' -Value ('{{0}} {{1}}' -f $PID, $p.Id); {then}",
            dir.join(SHELL_RAN).display(),
            dir.join(STARTED).display()
        )
    }

    /// The pids written to `path`; none while it is missing or half written.
    fn pids_in(path: &Path) -> Vec<u32> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect()
    }

    /// A live process below one of a cell's, from a snapshot of them all.
    struct Below {
        pid: u32,
        parent: u32,
        name: String,
        depth: usize,
    }

    /// Every live process below `roots`, the roots too, parents first; `None`
    /// when Windows refuses the snapshot. A parent is the pid the snapshot
    /// lists, so a process whose parent has left still shows below that pid.
    fn processes_below(roots: &[u32]) -> Option<Vec<Below>> {
        let all = crate::win_service::companion_procs::snapshot()?;
        let mut found = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut next: Vec<(u32, usize)> = roots.iter().rev().map(|&pid| (pid, 0)).collect();
        while let Some((pid, depth)) = next.pop() {
            if !seen.insert(pid) {
                continue;
            }
            if let Some(p) = all.iter().find(|p| p.pid == pid) {
                found.push(Below {
                    pid,
                    parent: p.parent,
                    name: p.name.clone(),
                    depth,
                });
            }
            next.extend(
                all.iter()
                    .filter(|p| p.parent == pid && p.pid != pid)
                    .map(|p| (p.pid, depth + 1)),
            );
        }
        Some(found)
    }

    /// The first process named `name` (any case) whose parent is `parent`.
    fn child_named(below: &[Below], parent: u32, name: &str) -> Option<u32> {
        below
            .iter()
            .find(|p| p.parent == parent && p.name.eq_ignore_ascii_case(name))
            .map(|p| p.pid)
    }

    /// How far a [`starts_a_child_then`] command got, from its marks in `dir`
    /// and what runs in `below` (#4444): its shell's start, then its first
    /// line, then `Start-Process`, then the pid file's write, then its run's
    /// return.
    fn how_far_the_command_got(dir: &Path, below: &[Below]) -> String {
        let Some(&shell) = pids_in(&dir.join(SHELL_RAN)).first() else {
            return match below
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case("powershell.exe"))
            {
                Some(p) => format!(
                    "PowerShell's start: powershell.exe {} runs, and has not run its first line",
                    p.pid
                ),
                None => "PowerShell's start: no shell ran its first line, and no powershell.exe \
                         runs below the cell's processes"
                    .to_string(),
            };
        };
        if pids_in(&dir.join(STARTED)).len() == 2 {
            return "after the report: the command reported its pids, and its run has not \
                    returned"
                .to_string();
        }
        match child_named(below, shell, "ping.exe") {
            Some(ping) => format!(
                "the pid file's write: ping.exe {ping} runs under the shell ({shell}), and \
                 `{STARTED}` was never written"
            ),
            None => format!(
                "PowerShell's Start-Process: the shell ({shell}) ran its first line, and no \
                 ping.exe runs under it"
            ),
        }
    }

    /// `dir`'s files, with their sizes and when each was last written.
    fn listing(dir: &Path) -> String {
        let mut entries: Vec<_> = match std::fs::read_dir(dir) {
            Ok(entries) => entries.flatten().collect(),
            Err(e) => return format!("  (not read: {e})\n"),
        };
        entries.sort_by_key(|e| e.file_name());
        let mut shown = String::new();
        for e in entries {
            let (size, at) = e
                .metadata()
                .map(|m| (m.len(), m.modified().ok()))
                .unwrap_or((0, None));
            let _ = writeln!(
                shown,
                "  {:<14} {size:>7} B  {}",
                e.file_name().to_string_lossy(),
                at.map(clock).unwrap_or_default()
            );
        }
        if shown.is_empty() {
            shown.push_str("  (empty)\n");
        }
        shown
    }

    /// The end of `dir\name`, indented.
    fn tail(dir: &Path, name: &str) -> String {
        match std::fs::read(dir.join(name)) {
            Ok(bytes) if bytes.is_empty() => "  (empty)\n".to_string(),
            Ok(bytes) => String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(SHOWN)..])
                .lines()
                .map(|line| format!("  {line}\n"))
                .collect(),
            Err(e) => format!("  ({e})\n"),
        }
    }

    /// `below`, one process a line, indented by depth.
    fn show(below: Option<&[Below]>) -> String {
        match below {
            None => "  (Windows refused the snapshot)\n".to_string(),
            Some([]) => "  nothing\n".to_string(),
            Some(below) => below
                .iter()
                .map(|p| {
                    format!(
                        "  {}{} {} (parent {})\n",
                        "  ".repeat(p.depth),
                        p.pid,
                        p.name,
                        p.parent
                    )
                })
                .collect(),
        }
    }

    /// #4444 — what a cell whose shell is not a stand-in's left: where its
    /// [`starts_a_child_then`] command stopped, its folder, and what runs
    /// below the shell that marked its first line. Roomler SSH's quiet-shell
    /// cells call it, which only `ssh-server` builds.
    #[cfg_attr(not(feature = "ssh-server"), allow(dead_code))]
    pub(crate) fn where_a_command_stopped(dir: &Path) -> String {
        let below = processes_below(&pids_in(&dir.join(SHELL_RAN)));
        format!(
            "where it stopped: {}\nits folder {}:\n{}what of it runs now:\n{}",
            how_far_the_command_got(dir, below.as_deref().unwrap_or_default()),
            dir.display(),
            listing(dir),
            show(below.as_deref())
        )
    }

    /// #4444 — the nested cell's red: how far its two shells got, the run's
    /// outcome when it has returned (`ran`), its folder and what of it runs.
    fn how_far_the_nested_command_got(dir: &Path, ran: Option<String>) -> String {
        let shell = pids_in(&dir.join(SHELL_RAN)).first().copied();
        let inner = pids_in(&dir.join(INNER_RAN)).first().copied();
        let roots: Vec<u32> = shell.into_iter().chain(inner).collect();
        let below = processes_below(&roots);
        let seen = below.as_deref().unwrap_or_default();
        let stopped = match (&ran, shell, inner) {
            (Some(ran), _, _) => format!("the run: it returned before the command reported: {ran}"),
            (None, None, _) => {
                "PowerShell's start: the outer shell never ran its first line".into()
            }
            (None, Some(s), None) => match child_named(seen, s, "powershell.exe") {
                Some(p) => format!(
                    "the nested PowerShell's start: powershell.exe {p} runs under the outer shell \
                     ({s}), and has not run its first line"
                ),
                None => format!(
                    "the nested PowerShell's start: the outer shell ({s}) ran its first line, and \
                     no powershell.exe runs under it"
                ),
            },
            (None, Some(_), Some(i)) => match child_named(seen, i, "ping.exe") {
                Some(ping) => format!(
                    "the pid file's write: ping.exe {ping} runs under the inner shell ({i}), and \
                     `{STARTED}` was never written"
                ),
                None => format!(
                    "PowerShell's Start-Process: the inner shell ({i}) ran its first line, and no \
                     ping.exe runs under it"
                ),
            },
        };
        format!(
            "the command reported no process (#4444)\nwhere it stopped: {stopped}\n\
             now {}\nits folder {}:\n{}what of it runs now:\n{}{OUTPUT}:\n{}",
            clock(SystemTime::now()),
            dir.display(),
            listing(dir),
            show(below.as_deref()),
            tail(dir, OUTPUT)
        )
    }

    /// A copy of this test binary, playing the daemon.
    pub(crate) struct StandIn {
        child: std::process::Child,
        dir: PathBuf,
        mode: String,
        spawned_at: SystemTime,
        spawn_took: Duration,
    }

    impl StandIn {
        /// `stand_in_test` is the full name of the test that plays the part.
        /// Its stdout and stderr go to its folder, read back only on a red
        /// (#4444). A [`Turn`] is held for it.
        pub(crate) fn start(_turn: &Turn, stand_in_test: &str, mode: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "roomlerd-3303-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let own = |name| std::fs::File::create(dir.join(name)).unwrap();
            let (out, err) = (own(OWN_OUT), own(OWN_ERR));
            let spawned_at = SystemTime::now();
            let spawning = Instant::now();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([stand_in_test, "--exact", "--nocapture", "--test-threads=1"])
                .env(STAND_IN, format!("{mode}|{}", dir.display()))
                .stdin(std::process::Stdio::null())
                .stdout(out)
                .stderr(err)
                .spawn()
                .expect("a copy of this test binary");
            Self {
                child,
                dir,
                mode: mode.to_string(),
                spawned_at,
                spawn_took: spawning.elapsed(),
            }
        }

        /// The stand-in's exit code; `None` while it runs.
        fn exit_code(&self) -> Option<u32> {
            use std::os::windows::io::AsRawHandle as _;
            let mut code = 0u32;
            // SAFETY: the child's own handle, live while `self` is; `code` is
            // a valid out-param.
            let read =
                unsafe { GetExitCodeProcess(self.child.as_raw_handle() as HANDLE, &mut code) };
            (read != 0 && code != STILL_ACTIVE as u32).then_some(code)
        }

        /// #4444 — a red's message: `what` failed, and where the stand-in and
        /// its command got to, from its folder and what of it still runs.
        /// `stopped` names the step when the caller knows it.
        fn where_it_stopped(&self, what: &str, stopped: Option<String>) -> String {
            let exit = self.exit_code();
            let said = std::fs::read_to_string(self.dir.join(OWN_ERR)).unwrap_or_default();
            let wrote = std::fs::metadata(self.dir.join(OWN_OUT)).map_or(0, |m| m.len());
            let mut roots = vec![self.child.id()];
            roots.extend(pids_in(&self.dir.join(SHELL_RAN)));
            let below = processes_below(&roots);
            let stopped = stopped.unwrap_or_else(|| {
                if let Some(code) = exit {
                    format!("the stand-in itself: it left with {code:#x} (101 is a panic)")
                } else if !said.contains(UP) && wrote == 0 {
                    "the stand-in's start: the copy of this test binary runs, and has written \
                     nothing"
                        .to_string()
                } else if !said.contains(UP) {
                    "the stand-in's harness: it never reached the stand-in test".to_string()
                } else if !said.contains(RUNTIME_BUILT) {
                    "the stand-in's runtime: it was never built".to_string()
                } else if self.mode == "pty" && !said.contains(PTY_UP) {
                    "the pty: its spawn never returned".to_string()
                } else if let Some(line) = said.lines().find(|l| l.contains(RUN_RETURNED)) {
                    format!("the run: it returned before the command reported ({line})")
                } else {
                    how_far_the_command_got(&self.dir, below.as_deref().unwrap_or_default())
                }
            });
            let mut m = format!("{what} (#4444)\nwhere it stopped: {stopped}\n");
            let _ = writeln!(
                m,
                "the {} stand-in: pid {}, {}; spawned {} (the spawn took {:?}), now {}",
                self.mode,
                self.child.id(),
                exit.map_or("still running".to_string(), |c| format!("left with {c:#x}")),
                clock(self.spawned_at),
                self.spawn_took,
                clock(SystemTime::now())
            );
            let _ = write!(
                m,
                "its folder {}:\n{}",
                self.dir.display(),
                listing(&self.dir)
            );
            let _ = write!(m, "what of it runs now:\n{}", show(below.as_deref()));
            for name in [OWN_ERR, OWN_OUT, OUTPUT] {
                let _ = write!(m, "{name}:\n{}", tail(&self.dir, name));
            }
            m
        }

        /// The shell's pid and its child's, once the session has reported them.
        /// A stand-in that has left reports nothing more, so it fails at once.
        fn reported_pids(&self) -> Vec<u32> {
            let started = self.dir.join(STARTED);
            let deadline = Instant::now() + COMMAND_STARTS_WITHIN;
            loop {
                let pids = pids_in(&started);
                if pids.len() == 2 {
                    return pids;
                }
                if Instant::now() >= deadline || self.exit_code().is_some() {
                    panic!(
                        "{}",
                        self.where_it_stopped("the session reported no processes", None)
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// The processes the session reports, watched from here.
        pub(crate) fn wait_for_its_processes(&self) -> Vec<Watched> {
            self.reported_pids()
                .into_iter()
                .map(Watched::open)
                .collect()
        }

        /// What the session's shell started, alone: a shell that ends as soon
        /// as it has reported may be gone before anyone can watch it.
        fn wait_for_what_it_started(&self) -> Watched {
            Watched::open(self.reported_pids()[1])
        }

        /// Tell the stand-in to leave, and see it gone.
        pub(crate) fn exit(self) {
            std::fs::write(self.dir.join("go"), b"").unwrap();
            let deadline = Instant::now() + GONE_WITHIN;
            while self.exit_code().is_none() {
                if Instant::now() >= deadline {
                    let stopped = "its leaving: it was told to go, and still runs".to_string();
                    panic!(
                        "{}",
                        self.where_it_stopped("the stand-in did not leave", Some(stopped))
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// `name` in the stand-in's folder. A stand-in that has left writes
        /// nothing more, so it fails at once.
        fn wait_for(&self, name: &str) {
            let deadline = Instant::now() + COMMAND_STARTS_WITHIN;
            while !self.dir.join(name).exists() {
                if Instant::now() >= deadline || self.exit_code().is_some() {
                    panic!(
                        "{}",
                        self.where_it_stopped(&format!("the stand-in never wrote {name}"), None)
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn req(command: String, session_owned: bool) -> ExecRequest {
        ExecRequest {
            request_id: "t3303".into(),
            shell: String::new(),
            command,
            timeout_ms: 300_000,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: RunAs::Daemon,
            start_in_home: false,
            session_owned,
        }
    }

    const STAND_IN_TEST: &str = "exec::session_lifetime::the_stand_in_daemon";

    /// Not a test by itself: a copy of the test binary runs it to play the
    /// daemon. An ordinary run has no stand-in to play, and passes.
    #[test]
    fn the_stand_in_daemon() {
        let Some((mode, dir)) = stand_in_args() else {
            return;
        };
        up(&mode);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        said(RUNTIME_BUILT);
        let hold = "Start-Sleep -Seconds 300";
        let redactor = Redactor::default();
        let engine = ExecEngine::new();
        match mode.as_str() {
            // Roomler SSH's path, with the session open.
            "session" => {
                let (sink, chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
                rt.spawn(keep_output(chunks, dir.clone()));
                let req = req(starts_a_child_then(&dir, hold), true);
                rt.spawn(async move {
                    let outcome = engine
                        .run_streamed(
                            req,
                            &redactor,
                            None,
                            sink,
                            tokio_util::sync::CancellationToken::new(),
                        )
                        .await;
                    said(&format!("{RUN_RETURNED}: {outcome:?}"));
                });
            }
            // Fleet RPC's path, with the command running.
            "fleet" => {
                let req = req(starts_a_child_then(&dir, hold), false);
                rt.spawn(async move {
                    let o = engine.run(req, &redactor).await;
                    said(&format!(
                        "{RUN_RETURNED}: exit {:?}, error {:?}, stdout {:?}, stderr {:?}",
                        o.exit_code, o.error, o.stdout, o.stderr
                    ));
                });
            }
            // Roomler SSH's path, a command that left a child and ended.
            "ended" => {
                let (sink, chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
                rt.spawn(keep_output(chunks, dir.clone()));
                let outcome = rt.block_on(engine.run_streamed(
                    req(starts_a_child_then(&dir, "exit 0"), true),
                    &redactor,
                    None,
                    sink,
                    tokio_util::sync::CancellationToken::new(),
                ));
                said(&format!("{RUN_RETURNED}: {outcome:?}"));
                assert_eq!(outcome.error, None);
                std::fs::write(dir.join("returned"), b"").unwrap();
            }
            other => panic!("no such stand-in: {other}"),
        }
        exit_when_told(&dir);
    }

    /// The field's orphan (#3303): the daemon goes, and the command and what it
    /// started end with it, with no code of the daemon's running to do it.
    #[test]
    fn a_sessions_command_and_what_it_started_end_with_the_daemon() {
        let turn = Turn::wait();
        let daemon = StandIn::start(&turn, STAND_IN_TEST, "session");
        let processes = daemon.wait_for_its_processes();
        daemon.exit();
        for (what, p) in ["the session's shell", "what it started"]
            .iter()
            .zip(&processes)
        {
            assert!(p.gone_within(GONE_WITHIN), "{what} outlived the daemon");
        }
    }

    /// The other side of the same line: `roomler exec … self-update` stops the
    /// daemon, and its installer and watcher must go on (#2718). Also the
    /// control for the test above: a process it says is gone would be here.
    #[test]
    fn a_fleet_rpc_command_and_what_it_started_outlive_the_daemon() {
        let turn = Turn::wait();
        let daemon = StandIn::start(&turn, STAND_IN_TEST, "fleet");
        let processes = daemon.wait_for_its_processes();
        daemon.exit();
        for (what, p) in ["the command's shell", "what it started"]
            .iter()
            .zip(&processes)
        {
            assert!(
                !p.gone_within(STILL_THERE_FOR),
                "{what} ended with the daemon"
            );
        }
    }

    /// A command that started something and ENDED lost nothing to a stop:
    /// `ssh node 'Start-Process msiexec …'` returns at once, and that installer
    /// has to go on. It stays through the command's end and the daemon's leaving.
    #[test]
    fn what_a_command_left_running_when_it_ended_stays() {
        let turn = Turn::wait();
        let daemon = StandIn::start(&turn, STAND_IN_TEST, "ended");
        let left = daemon.wait_for_what_it_started();
        daemon.wait_for("returned");
        assert!(
            !left.gone_within(STILL_THERE_FOR),
            "it ended with the command"
        );
        daemon.exit();
        assert!(
            !left.gone_within(STILL_THERE_FOR),
            "it ended with the daemon"
        );
    }

    /// A client gone ends what `taskkill /T` cannot reach: a process whose
    /// parent has already exited is in no tree the shell leads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_client_gone_ends_a_process_whose_parent_already_left() {
        let _turn = Turn::wait_async().await;
        let dir = std::env::temp_dir().join(format!(
            "roomlerd-3303-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let started = dir.join(STARTED);
        // The inner shell starts `ping` and leaves; this one stays. Each marks
        // its first line with its pid (#4444).
        let inner = format!(
            "[IO.File]::WriteAllText('{}', [string]$PID); \
             $p = Start-Process ping.exe -ArgumentList '-n','300','127.0.0.1' -WindowStyle Hidden \
             -PassThru; Set-Content -LiteralPath '{}' -Value $p.Id",
            dir.join(INNER_RAN).display(),
            started.display()
        );
        let command = format!(
            "[IO.File]::WriteAllText('{}', [string]$PID)\n$inner = @'\n{inner}\n'@\n\
             powershell.exe -NoProfile -NonInteractive -Command $inner\nStart-Sleep -Seconds 300",
            dir.join(SHELL_RAN).display()
        );
        let (sink, chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
        tokio::spawn(keep_output(chunks, dir.clone()));
        let abort = tokio_util::sync::CancellationToken::new();
        let mut run = {
            let abort = abort.clone();
            tokio::spawn(async move {
                ExecEngine::new()
                    .run_streamed(req(command, true), &Redactor::default(), None, sink, abort)
                    .await
            })
        };
        let deadline = Instant::now() + COMMAND_STARTS_WITHIN;
        let left = loop {
            if let Some(&pid) = pids_in(&started).first() {
                break Watched::open(pid);
            }
            // A run that has returned reports nothing more: it fails at once.
            if Instant::now() >= deadline || run.is_finished() {
                let ran = if run.is_finished() {
                    Some(format!("{:?}", (&mut run).await))
                } else {
                    None
                };
                panic!("{}", how_far_the_nested_command_got(&dir, ran));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        abort.cancel();
        tokio::time::timeout(GONE_WITHIN, run)
            .await
            .expect("the run ends once its client is gone")
            .unwrap();
        let gone = left.gone_within(GONE_WITHIN);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "a process whose parent had left outlived the client");
    }

    /// The shell has exited and something it started holds its output pipes, so
    /// the run waits on them. A client gone has to end that wait too: the run
    /// used to sit there, permit held, for as long as that process lived.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_client_gone_ends_a_process_holding_the_output_pipes() {
        let mut req = req("start /b ping -n 120 127.0.0.1".to_string(), true);
        req.shell = "cmd".to_string();
        let (sink, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
        let abort = tokio_util::sync::CancellationToken::new();
        let run = {
            let abort = abort.clone();
            tokio::spawn(async move {
                ExecEngine::new()
                    .run_streamed(req, &Redactor::default(), None, sink, abort)
                    .await
            })
        };
        // `ping` printing means it runs, on the pipes the shell gave it. The
        // first reply is a second in, and `cmd /C` has left by then.
        tokio::time::timeout(COMMAND_STARTS_WITHIN, chunks.recv())
            .await
            .expect("output from the process that holds the pipes")
            .expect("the run is still going");
        tokio::time::sleep(Duration::from_secs(3)).await;
        abort.cancel();
        tokio::spawn(async move { while chunks.recv().await.is_some() {} });
        tokio::time::timeout(GONE_WITHIN, run)
            .await
            .expect("the run ends once its client is gone")
            .unwrap();
    }
}

/// #3822 — `console_user` on a Linux install while who is at seat0 cannot be
/// had in time: logind stopped, or the account database stalled. The lookup
/// is stood in for each test's own tasks (`console_stand_in`); everything
/// above it is the daemon's, along the four ways a command or a session takes
/// the person's account: Fleet RPC's exec, SSH's exec, SSH's shell and SFTP.
/// Each probe runs as a task on a two-worker runtime like the daemon's and is
/// waited for from the test's own thread, so a probe that holds a worker
/// cannot also hold up its verdict (#3836's shape). As root (CI's sudo step)
/// the person is `nobody`, whom a system install drops to; as anyone else, the
/// account running the tests, which a per-user daemon whose own account is at
/// the screen runs as itself.
#[cfg(all(test, target_os = "linux"))]
mod console_lookup_tests {
    use super::console_stand_in::{StandIn, asking};
    use super::*;
    use crate::files::{SEAT_LOOKUP_WAIT, Seat};
    use std::future::Future;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex as StdMutex, PoisonError};
    use std::time::{Duration, Instant};
    use tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN;

    /// What a refusal may take past the lookup's own wait on a busy runner.
    const SLACK: Duration = Duration::from_secs(1);
    /// What a command that runs may take on a busy runner.
    const RUNS_WITHIN: Duration = Duration::from_secs(10);
    /// How late "on time" may be on a busy runner: #3836's bar.
    const AT_ONCE: Duration = Duration::from_millis(500);
    /// How long a test waits for the lookups it started to begin (#4138):
    /// far longer than a busy runner takes to schedule a thread. A count
    /// already there returns at once, so only a lookup that never begins
    /// waits this out.
    const BEGINS: Duration = Duration::from_secs(10);

    /// Lookups, counted as they begin, each held until the gate opens, as a
    /// stopped logind holds `loginctl`. One let go finds nobody at the screen,
    /// so nothing a test leaves behind ever runs a command.
    #[derive(Clone, Default)]
    struct Held(Arc<HeldState>);

    #[derive(Default)]
    struct HeldState {
        open: StdMutex<bool>,
        opened: Condvar,
        began: AtomicUsize,
    }

    impl Held {
        /// Every lookup held.
        fn lookup(&self) -> StandIn {
            self.after(0, Seat::Nobody(String::new()))
        }

        /// The first `quick` lookups answer `first` at once; every later one
        /// is held.
        fn after(&self, quick: usize, first: Seat) -> StandIn {
            let held = self.clone();
            StandIn::new(move || {
                let n = held
                    .0
                    .began
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n < quick {
                    return first.clone();
                }
                let open = held.0.open.lock().unwrap_or_else(PoisonError::into_inner);
                drop(
                    held.0
                        .opened
                        .wait_while(open, |open| !*open)
                        .unwrap_or_else(PoisonError::into_inner),
                );
                Seat::Nobody("the held lookup was let go".into())
            })
        }

        fn open(&self) {
            *self.0.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
            self.0.opened.notify_all();
        }

        fn began(&self) -> usize {
            self.0.began.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// The lookups begun, once `want` of them have, waited for `within`
        /// at most. A lookup counts when its own thread runs it, and an ask
        /// can answer before that thread has run: once its wait is out. So a
        /// count read straight after the asks can miss a lookup they started
        /// (#4138). The caller asserts the exact count, so one lookup more
        /// than `want` still fails.
        fn began_within(&self, want: usize, within: Duration) -> usize {
            let deadline = Instant::now() + within;
            loop {
                let began = self.began();
                if began >= want {
                    return began;
                }
                assert!(
                    Instant::now() < deadline,
                    "{began} of {want} lookups began within {within:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Opens the gate when dropped: a failed assertion leaves nothing held,
    /// and the runtime declared before it can shut down.
    struct OpenedAtTheEnd(Held);

    impl Drop for OpenedAtTheEnd {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    /// A runtime like the daemon's: more than one worker, timers and I/O.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// `probe`, run as a task on `rt` whose `console_user` lookups ask
    /// `stood`: its answer and how long it took, waited for `bound` at most
    /// from THIS thread.
    fn on_a_worker<T: Send + 'static>(
        rt: &tokio::runtime::Runtime,
        stood: &StandIn,
        bound: Duration,
        probe: impl Future<Output = T> + Send + 'static,
    ) -> Result<(T, Duration), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let asked = Instant::now();
        rt.spawn(asking(stood.clone(), async move {
            let answer = probe.await;
            let _ = tx.send((answer, asked.elapsed()));
        }));
        rx.recv_timeout(bound)
            .map_err(|_| format!("no answer within {bound:?}"))
    }

    /// How a command or a session takes `console_user`'s account.
    #[derive(Debug, Clone, Copy)]
    enum Way {
        /// `rc:rpc.exec`: `ExecEngine::run`.
        FleetRpcExec,
        /// SSH's exec channel: `ExecEngine::run_streamed`, in the person's
        /// home.
        SshExec,
        /// SSH's shell: `pty::PtyProcess::spawn`.
        #[cfg(feature = "ssh-server")]
        SshShell,
        /// SFTP: the account applied to the program it starts
        /// (`apply_run_as_at_home`, as `ssh.rs` applies it to `sftp-server`).
        Sftp,
    }

    /// Every way this build has: SSH's shell is `ssh-server`'s.
    #[cfg(feature = "ssh-server")]
    const WAYS: &[Way] = &[Way::FleetRpcExec, Way::SshExec, Way::SshShell, Way::Sftp];
    #[cfg(not(feature = "ssh-server"))]
    const WAYS: &[Way] = &[Way::FleetRpcExec, Way::SshExec, Way::Sftp];

    /// A command asking for `who`, as Fleet RPC's frame (`ssh` false) or
    /// SSH's exec channel (`ssh` true) hands it over.
    fn as_the_person_req(who: &RunAs, command: &str, ssh: bool) -> ExecRequest {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        ExecRequest {
            request_id: format!(
                "i3822-{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ),
            shell: String::new(),
            command: command.into(),
            timeout_ms: 30_000,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: who.clone(),
            start_in_home: ssh,
            session_owned: ssh,
        }
    }

    /// `command` asked of `way` as `console_user`: what it printed if it
    /// ran, or why it was refused. A refusal starts nothing.
    async fn as_the_person(way: Way, command: String) -> Result<String, String> {
        as_who(way, RunAs::ConsoleUser, command).await
    }

    /// #3853 — `command` asked of `way` as `who`: what it printed if it ran,
    /// or why it was refused. A refusal starts nothing.
    async fn as_who(way: Way, who: RunAs, command: String) -> Result<String, String> {
        match way {
            Way::FleetRpcExec => {
                let outcome = ExecEngine::new()
                    .run(
                        as_the_person_req(&who, &command, false),
                        &Redactor::default(),
                    )
                    .await;
                match (outcome.exit_code, outcome.error) {
                    (None, Some(refused)) => Err(refused),
                    _ => Ok(outcome.stdout),
                }
            }
            Way::SshExec => {
                let (sink, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(64);
                let outcome = ExecEngine::new()
                    .run_streamed(
                        as_the_person_req(&who, &command, true),
                        &Redactor::default(),
                        None,
                        sink,
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await;
                let mut printed = Vec::new();
                while let Ok(chunk) = chunks.try_recv() {
                    if chunk.stream == OutStream::Stdout {
                        printed.extend_from_slice(&chunk.bytes);
                    }
                }
                match (outcome.exit_code, outcome.error) {
                    (None, Some(refused)) => Err(refused),
                    _ => Ok(String::from_utf8_lossy(&printed).into_owned()),
                }
            }
            #[cfg(feature = "ssh-server")]
            Way::SshShell => {
                let mut shell = crate::pty::PtyProcess::spawn(
                    Some(command.as_str()),
                    "xterm",
                    crate::pty::WinSize { cols: 80, rows: 24 },
                    &who,
                )
                .await?;
                let mut printed = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match shell.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => printed.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = shell.wait().await;
                Ok(String::from_utf8_lossy(&printed).into_owned())
            }
            Way::Sftp => {
                let mut program = tokio::process::Command::new("/bin/sh");
                program
                    .arg("-c")
                    .arg(command)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                apply_run_as_at_home(&mut program, &who).await?;
                let ran = program
                    .output()
                    .await
                    .map_err(|e| format!("starting the stand-in for sftp-server: {e}"))?;
                Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
            }
        }
    }

    /// The person at the screen these tests stand in.
    struct Person {
        name: String,
        uid: u32,
        seat: Seat,
    }

    /// As root (CI's sudo step), `nobody`, whom a system install drops to. As
    /// anyone else, the account running the tests, which a per-user daemon
    /// whose own account is at the screen runs as itself.
    fn the_person() -> Person {
        // SAFETY: reads this process's own credentials.
        let root = unsafe { libc::geteuid() } == 0;
        if !root && std::env::var_os("ROOMLERD_TEST_REQUIRE_ROOT").is_some() {
            panic!("ROOMLERD_TEST_REQUIRE_ROOT is set and this test is not running as root");
        }
        let name = if root {
            "nobody".to_string()
        } else {
            let me = std::process::Command::new("id")
                .arg("-un")
                .output()
                .expect("id -un");
            String::from_utf8_lossy(&me.stdout).trim().to_string()
        };
        let account = crate::fs_identity::Account::by_name(&name).expect("the person's account");
        let home = account_home(&name).expect("the person's home");
        Person {
            name,
            uid: account.uid,
            seat: Seat::Person { account, home },
        }
    }

    /// A folder anyone may write in, where a command that ran leaves a mark.
    struct Marks(tempfile::TempDir);

    impl Marks {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().expect("a temp dir");
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777))
                .expect("a folder anyone may write in");
            Self(dir)
        }

        fn of(&self, way: Way) -> std::path::PathBuf {
            self.0.path().join(format!("{way:?}"))
        }

        /// What `way` is asked to run: who it runs as, then its mark.
        fn command(&self, way: Way) -> String {
            format!("id -un; : > '{}'", self.of(way).display())
        }

        /// Who left `way`'s mark, if anyone did.
        fn left_by(&self, way: Way) -> Option<u32> {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(self.of(way)).ok().map(|m| m.uid())
        }
    }

    /// #3822 — with the seat0 lookup held up (a stopped logind), every way a
    /// command or a session takes `console_user` is refused within the
    /// lookup's own wait (`files::SEAT_LOOKUP_WAIT`) with the try-again text,
    /// and runs nothing: not as root, not as the daemon, not as anyone. The
    /// hang holds one lookup, however many ask.
    ///
    /// Red before #3822: the lookup ran on the worker that asked, for as long
    /// as logind did not answer.
    #[test]
    fn a_held_seat0_lookup_refuses_every_way_within_its_wait_and_says_try_again() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let stood = held.lookup();
        let marks = Marks::new();
        for &way in WAYS {
            let (took, waited) = on_a_worker(
                &rt,
                &stood,
                SEAT_LOOKUP_WAIT + SLACK,
                as_the_person(way, marks.command(way)),
            )
            .unwrap_or_else(|e| panic!("{way:?}: {e}"));
            let refused = match took {
                Err(refused) => refused,
                Ok(printed) => panic!("{way:?} ran while the lookup was held: {printed:?}"),
            };
            assert!(
                waited >= SEAT_LOOKUP_WAIT,
                "{way:?} was refused in {waited:?}, before its wait"
            );
            assert!(
                refused.contains("account_mode `console_user`"),
                "{way:?}: the refusal names the mode: {refused:?}"
            );
            assert!(
                refused.contains(CANNOT_TELL_WHO_IS_AT_THE_SCREEN),
                "{way:?}: the refusal says to try again: {refused:?}"
            );
            assert_eq!(marks.left_by(way), None, "{way:?} ran something");
        }
        assert_eq!(
            held.began_within(1, BEGINS),
            1,
            "one lookup in flight, however many asked"
        );
    }

    /// #3822 — a held seat0 lookup holds no async worker. On a two-worker
    /// runtime, tasks asking every way for `console_user` again and again
    /// while the lookup hangs leave a 10 ms timer waking on time (the runtime
    /// canary's own measure, `runtime_canary.rs`), and the hang holds one
    /// lookup, however many ask.
    ///
    /// Red before #3822: each asker ran the lookup on its own worker, and two
    /// of them held both.
    #[test]
    fn a_held_seat0_lookup_delays_no_timer() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let stood = held.lookup();
        // Two askers a way: more than the runtime has workers.
        for &way in WAYS {
            for _ in 0..2 {
                rt.spawn(asking(stood.clone(), async move {
                    for _ in 0..1_000 {
                        let _ = as_the_person(way, "true".to_string()).await;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }));
            }
        }
        let asked = Instant::now();
        while held.began() == 0 {
            assert!(asked.elapsed() < RUNS_WITHIN, "no asker reached the lookup");
            std::thread::sleep(Duration::from_millis(1));
        }
        let tick = Duration::from_millis(10);
        let late = on_a_worker(&rt, &stood, RUNS_WITHIN, async move {
            let mut worst = Duration::ZERO;
            for _ in 0..100 {
                let asked = tokio::time::Instant::now();
                tokio::time::sleep(tick).await;
                worst = worst.max(asked.elapsed().saturating_sub(tick));
            }
            worst
        });
        let began = held.began();
        let (worst, _) = late.expect("a 10 ms timer kept waking while the seat0 lookup hung");
        assert!(
            worst < AT_ONCE,
            "a 10 ms timer woke {worst:?} late while the seat0 lookup hung"
        );
        assert_eq!(began, 1, "one lookup in flight, however many asked");
    }

    /// The control: a seat0 lookup that answers in time gives the person, and
    /// every way runs as them, as before #3822. As root (CI's sudo step) it
    /// drops to them (`nobody`); as anyone else it runs as itself, the
    /// per-user daemon whose own account is at the screen.
    #[test]
    fn a_seat0_lookup_that_answers_in_time_runs_every_way_as_the_person() {
        let rt = runtime();
        let person = the_person();
        let at_the_screen = person.seat.clone();
        let stood = StandIn::new(move || at_the_screen.clone());
        let marks = Marks::new();
        for &way in WAYS {
            let (took, _) = on_a_worker(
                &rt,
                &stood,
                RUNS_WITHIN,
                as_the_person(way, marks.command(way)),
            )
            .unwrap_or_else(|e| panic!("{way:?}: {e}"));
            let printed = took.unwrap_or_else(|refused| panic!("{way:?} was refused: {refused}"));
            assert!(
                printed.lines().any(|line| line.trim() == person.name),
                "{way:?} ran as someone other than {}: {printed:?}",
                person.name
            );
            assert_eq!(
                marks.left_by(way),
                Some(person.uid),
                "{way:?} left its mark as someone other than {}",
                person.name
            );
        }
    }

    /// #3822 — only a person's answer is an account. Whatever else the seat0
    /// lookup gives, every way refuses and nothing runs: not as root, not as
    /// the daemon, not as the person a lookup found a moment before. No answer
    /// in time, a lookup that panicked, and logind or the account database
    /// failing say to try again; nobody and root at the screen say what they
    /// are.
    ///
    /// Red before #3822: a held lookup held its worker, a lookup that panicked
    /// took its caller down with it, and a failing one did not say to try
    /// again.
    #[test]
    fn no_answer_but_a_person_runs_anything() {
        let rt = runtime();
        let person = the_person();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());

        // The person was at the screen a moment ago: the first lookup finds
        // them, and the way it served ran as them. Every later one is held.
        let found_then_held = held.after(1, person.seat.clone());
        let marks = Marks::new();
        let first = WAYS[0];
        let (took, _) = on_a_worker(
            &rt,
            &found_then_held,
            RUNS_WITHIN,
            as_the_person(first, marks.command(first)),
        )
        .unwrap_or_else(|e| panic!("{first:?}: {e}"));
        assert!(
            took.is_ok(),
            "{first:?} with the person at the screen: {took:?}"
        );
        assert_eq!(marks.left_by(first), Some(person.uid));

        let cases = [
            ("held, after the person was found", found_then_held, true),
            (
                "a lookup that panicked",
                StandIn::new(|| -> Seat { panic!("a seat0 lookup that panics") }),
                true,
            ),
            (
                "logind failed",
                StandIn::new(|| {
                    Seat::CannotTell(
                        "loginctl show-seat seat0 failed: Failed to connect to bus: Connection \
                         refused"
                            .into(),
                    )
                }),
                true,
            ),
            (
                "the account database failed",
                StandIn::new(|| {
                    Seat::CannotTell(
                        "looking up local account \"ana\" failed: Connection timed out (os \
                         error 110)"
                            .into(),
                    )
                }),
                true,
            ),
            (
                "nobody at the screen",
                StandIn::new(|| {
                    Seat::Nobody(
                        "nobody is signed in at this machine's screen (seat0 has no active \
                         session)"
                            .into(),
                    )
                }),
                false,
            ),
            ("root at the screen", StandIn::new(|| Seat::Root), false),
        ];
        for (what, stood, says_try_again) in cases {
            let marks = Marks::new();
            for &way in WAYS {
                let (took, _) = on_a_worker(
                    &rt,
                    &stood,
                    SEAT_LOOKUP_WAIT + SLACK,
                    as_the_person(way, marks.command(way)),
                )
                .unwrap_or_else(|e| panic!("{what}, {way:?}: {e}"));
                let refused = match took {
                    Err(refused) => refused,
                    Ok(printed) => panic!("{what}: {way:?} ran: {printed:?}"),
                };
                assert!(
                    refused.contains("account_mode `console_user`"),
                    "{what}, {way:?}: the refusal names the mode: {refused:?}"
                );
                assert_eq!(
                    refused.contains(CANNOT_TELL_WHO_IS_AT_THE_SCREEN),
                    says_try_again,
                    "{what}, {way:?}: {refused:?}"
                );
                assert_eq!(marks.left_by(way), None, "{what}: {way:?} ran something");
            }
        }
    }

    /// #3853 — `named` and `console_user` while the account database cannot
    /// resolve the account in time: SSSD, LDAP or Active Directory stalled
    /// behind NSS. The account lookup (`getpwnam_r`, `getgrouplist`) is
    /// stood in for each test's own tasks (`unix_priv::account_stand_in`):
    /// it holds, fails, or lets the real lookup run. `console_user`'s seat0
    /// lookup finds the person at once, so what is held is the account it
    /// named, which `drop_to_console` looks up again. Everything else is the
    /// daemon's, along the same four ways. `named` names the person's own
    /// account ([`the_person`]): `nobody` as root, in CI's sudo step.
    mod account_database {
        use super::*;
        use crate::exec::unix_priv::account_stand_in as database;

        /// How long a test waits for the lookups it started to begin (#4274):
        /// far longer than a busy runner takes to schedule a thread. A count
        /// already there returns at once, so only a lookup that never begins
        /// waits this out.
        const BEGINS: Duration = Duration::from_secs(10);

        /// The account database: every lookup recorded as it begins, by the
        /// account it is for, and held until the database is let go, as a
        /// stalled SSSD holds `getpwnam_r`. A lookup let go fails, so nothing
        /// a test leaves behind ever runs a command.
        #[derive(Clone, Default)]
        struct Stalled(Arc<StalledState>);

        #[derive(Default)]
        struct StalledState {
            gone: StdMutex<bool>,
            let_go: Condvar,
            began: StdMutex<Vec<String>>,
        }

        impl Stalled {
            /// Every lookup held.
            fn database(&self) -> database::StandIn {
                self.after(0)
            }

            /// The first `quick` lookups run at once; every later one is held.
            fn after(&self, quick: usize) -> database::StandIn {
                let stalled = self.clone();
                database::StandIn::new(move |account| {
                    let n = {
                        let mut began = stalled
                            .0
                            .began
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        began.push(account.to_string());
                        began.len()
                    };
                    if n <= quick {
                        return Ok(());
                    }
                    let gone = stalled
                        .0
                        .gone
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    drop(
                        stalled
                            .0
                            .let_go
                            .wait_while(gone, |gone| !*gone)
                            .unwrap_or_else(PoisonError::into_inner),
                    );
                    Err("the stalled account database was let go".into())
                })
            }

            fn let_go(&self) {
                *self.0.gone.lock().unwrap_or_else(PoisonError::into_inner) = true;
                self.0.let_go.notify_all();
            }

            /// Lookups begun, for every account.
            fn began(&self) -> usize {
                self.0
                    .began
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len()
            }

            /// Lookups begun for `account`.
            fn began_for(&self, account: &str) -> usize {
                self.0
                    .began
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|asked| *asked == account)
                    .count()
            }

            /// Lookups begun for `account`, once `want` of them have, waited
            /// for `within` at most. A lookup counts when its own thread runs
            /// it, and an ask can answer before that thread has run: once its
            /// wait is out. So a count read straight after the asks can miss
            /// a lookup they started (#4274). The caller asserts the exact
            /// count, so one lookup more than `want` still fails.
            fn began_for_within(&self, account: &str, want: usize, within: Duration) -> usize {
                let deadline = Instant::now() + within;
                loop {
                    let began = self.began_for(account);
                    if began >= want {
                        return began;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "{began} of {want} lookups for {account:?} began within {within:?}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        /// Lets the database go when dropped: a failed assertion leaves
        /// nothing held, and the runtime declared before it can shut down.
        struct LetGoAtTheEnd(Stalled);

        impl Drop for LetGoAtTheEnd {
            fn drop(&mut self) {
                self.0.let_go();
            }
        }

        /// The seat0 lookup, finding `person` at once.
        fn at_the_screen(person: &Person) -> StandIn {
            let seat = person.seat.clone();
            StandIn::new(move || seat.clone())
        }

        /// `probe` as a task on `rt`, its account lookups asking `database`
        /// and `console_user`'s seat0 lookup asking `seat`: its answer and
        /// how long it took, waited for `bound` at most from THIS thread.
        fn on_a_worker_asking<T: Send + 'static>(
            rt: &tokio::runtime::Runtime,
            seat: &StandIn,
            database: &database::StandIn,
            bound: Duration,
            probe: impl Future<Output = T> + Send + 'static,
        ) -> Result<(T, Duration), String> {
            on_a_worker(rt, seat, bound, database::asking(database.clone(), probe))
        }

        /// Both modes that look an account up, for the person: `named` as
        /// their account, and `console_user`, which finds them at the screen.
        fn both_modes(person: &Person) -> [RunAs; 2] {
            [RunAs::Named(person.name.clone()), RunAs::ConsoleUser]
        }

        /// #3853 — with the account database stalled, `named` and
        /// `console_user` are refused every way within the account lookup's
        /// own wait (`ACCOUNT_LOOKUP_WAIT`), with the try-again words and the
        /// account's name, and run nothing: not as the daemon, not as
        /// anyone.
        ///
        /// Red before #3853: the lookup ran on the worker that asked, for as
        /// long as the account database did not answer.
        #[test]
        fn a_stalled_account_lookup_refuses_both_modes_every_way_within_its_wait() {
            let rt = runtime();
            let person = the_person();
            let seat = at_the_screen(&person);
            let stalled = Stalled::default();
            let _let_go = LetGoAtTheEnd(stalled.clone());
            let database = stalled.database();
            for who in both_modes(&person) {
                let marks = Marks::new();
                for &way in WAYS {
                    let (took, waited) = on_a_worker_asking(
                        &rt,
                        &seat,
                        &database,
                        ACCOUNT_LOOKUP_WAIT + SLACK,
                        as_who(way, who.clone(), marks.command(way)),
                    )
                    .unwrap_or_else(|e| panic!("{who:?}, {way:?}: {e}"));
                    let refused = match took {
                        Err(refused) => refused,
                        Ok(printed) => panic!("{who:?}, {way:?} ran while stalled: {printed:?}"),
                    };
                    assert!(
                        waited >= ACCOUNT_LOOKUP_WAIT,
                        "{who:?}, {way:?} was refused in {waited:?}, before its wait"
                    );
                    assert!(
                        refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN),
                        "{who:?}, {way:?}: the refusal says to try again: {refused:?}"
                    );
                    assert!(
                        refused.contains(&format!("{:?}", person.name)),
                        "{who:?}, {way:?}: the refusal names the account: {refused:?}"
                    );
                    assert_eq!(marks.left_by(way), None, "{who:?}, {way:?} ran something");
                }
            }
        }

        /// #3853 — a stalled account lookup holds no async worker. On a
        /// two-worker runtime, tasks asking every way, as `named` and as
        /// `console_user`, again and again while the account database
        /// stalls, leave a 10 ms timer waking on time (#3836's measure), and
        /// the stall holds one lookup, however many ask.
        ///
        /// Red before #3853: each asker ran the lookup on its own worker,
        /// and two of them held both.
        #[test]
        fn a_stalled_account_lookup_delays_no_timer() {
            let rt = runtime();
            let person = the_person();
            let seat = at_the_screen(&person);
            let stalled = Stalled::default();
            let _let_go = LetGoAtTheEnd(stalled.clone());
            let database = stalled.database();
            // Two askers a way and a mode: more than the runtime has workers.
            for who in both_modes(&person) {
                for &way in WAYS {
                    for _ in 0..2 {
                        let who = who.clone();
                        let asks = async move {
                            for _ in 0..1_000 {
                                let _ = as_who(way, who.clone(), "true".to_string()).await;
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        };
                        rt.spawn(asking(
                            seat.clone(),
                            database::asking(database.clone(), asks),
                        ));
                    }
                }
            }
            let asked = Instant::now();
            while stalled.began() == 0 {
                assert!(
                    asked.elapsed() < RUNS_WITHIN,
                    "no asker reached the account lookup"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let tick = Duration::from_millis(10);
            let late = on_a_worker_asking(&rt, &seat, &database, RUNS_WITHIN, async move {
                let mut worst = Duration::ZERO;
                for _ in 0..100 {
                    let asked = tokio::time::Instant::now();
                    tokio::time::sleep(tick).await;
                    worst = worst.max(asked.elapsed().saturating_sub(tick));
                }
                worst
            });
            let began = stalled.began();
            let (worst, _) =
                late.expect("a 10 ms timer kept waking while the account lookup stalled");
            assert!(
                worst < AT_ONCE,
                "a 10 ms timer woke {worst:?} late while the account lookup stalled"
            );
            assert_eq!(began, 1, "one account lookup in flight, however many asked");
        }

        /// #3853 — while the account database stalls, asks for one account
        /// share one lookup, whichever mode and way asks: `named` and
        /// `console_user` for the person, every way, three times over, all
        /// at once. An ask for another account gets a lookup of its own.
        /// Every ask is refused with the try-again words.
        ///
        /// Red before #3853: every ask held a worker of its own.
        #[test]
        fn asks_for_one_account_share_one_lookup_and_another_account_gets_its_own() {
            let rt = runtime();
            let person = the_person();
            let seat = at_the_screen(&person);
            let stalled = Stalled::default();
            let _let_go = LetGoAtTheEnd(stalled.clone());
            let database = stalled.database();
            let another = "i3853-another-account";
            let mut whos: Vec<RunAs> = Vec::new();
            for _ in 0..3 {
                whos.extend(both_modes(&person));
            }
            whos.push(RunAs::Named(another.into()));
            let (tx, rx) = std::sync::mpsc::channel();
            let mut asks = 0;
            for who in whos {
                for &way in WAYS {
                    let tx = tx.clone();
                    let label = who.label();
                    let who = who.clone();
                    asks += 1;
                    let ask = async move {
                        let _ = tx.send((label, way, as_who(way, who, "true".into()).await));
                    };
                    rt.spawn(asking(
                        seat.clone(),
                        database::asking(database.clone(), ask),
                    ));
                }
            }
            for _ in 0..asks {
                let (label, way, took) = rx
                    .recv_timeout(RUNS_WITHIN)
                    .expect("every ask is answered while the account database stalls");
                let refused = took.expect_err("nothing runs while the account database stalls");
                assert!(
                    refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN),
                    "{label}, {way:?}: the refusal says to try again: {refused:?}"
                );
            }
            assert_eq!(
                stalled.began_for_within(&person.name, 1, BEGINS),
                1,
                "one lookup for the person's account, however many asked"
            );
            assert_eq!(
                stalled.began_for_within(another, 1, BEGINS),
                1,
                "another account's own lookup"
            );
        }

        /// The control: an account database that answers in time resolves
        /// the account, and every way drops to it as before #3853. As root
        /// (CI's sudo step) both modes run as the person (`nobody`). As
        /// anyone else `console_user` runs as itself, the per-user daemon
        /// whose own account is at the screen, and `named` is refused by the
        /// drop itself, as before: only root changes accounts.
        #[test]
        fn an_account_lookup_that_answers_in_time_drops_as_before() {
            let rt = runtime();
            let person = the_person();
            let seat = at_the_screen(&person);
            let database = database::StandIn::new(|_| Ok(()));
            // SAFETY: reads this process's own credentials.
            let root = unsafe { libc::geteuid() } == 0;
            for who in both_modes(&person) {
                let marks = Marks::new();
                for &way in WAYS {
                    let (took, _) = on_a_worker_asking(
                        &rt,
                        &seat,
                        &database,
                        RUNS_WITHIN,
                        as_who(way, who.clone(), marks.command(way)),
                    )
                    .unwrap_or_else(|e| panic!("{who:?}, {way:?}: {e}"));
                    if root || who == RunAs::ConsoleUser {
                        let printed = took.unwrap_or_else(|refused| {
                            panic!("{who:?}, {way:?} was refused: {refused}")
                        });
                        assert!(
                            printed.lines().any(|line| line.trim() == person.name),
                            "{who:?}, {way:?} ran as someone other than {}: {printed:?}",
                            person.name
                        );
                        assert_eq!(
                            marks.left_by(way),
                            Some(person.uid),
                            "{who:?}, {way:?} left its mark as someone other than {}",
                            person.name
                        );
                    } else {
                        let refused = took.expect_err("only root drops to a named account");
                        assert!(
                            !refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN),
                            "{who:?}, {way:?}: the lookup answered, the drop refused: {refused:?}"
                        );
                        assert_eq!(marks.left_by(way), None, "{who:?}, {way:?} ran something");
                    }
                }
            }
        }

        /// #3853 — only an account the lookup resolved runs anything. A
        /// lookup with no answer in time, one that panicked and one that
        /// failed are refused with the try-again words; no such account and
        /// uid 0 are refused as before, without them. In no case does
        /// anything run: not as root, not as the daemon, not as the account
        /// a lookup resolved a moment before.
        ///
        /// Red before #3853: a stalled lookup held its worker, a lookup that
        /// panicked took its caller down with it, and a failing one did not
        /// say to try again.
        #[test]
        fn no_answer_but_an_account_runs_anything() {
            let rt = runtime();
            let person = the_person();
            let seat = at_the_screen(&person);
            let stalled = Stalled::default();
            let _let_go = LetGoAtTheEnd(stalled.clone());

            // The account resolved a moment ago: the first lookup runs, and
            // the way it served ran as the person. Every later one is held.
            let resolved_then_stalled = stalled.after(1);
            let marks = Marks::new();
            let first = WAYS[0];
            let (took, _) = on_a_worker_asking(
                &rt,
                &seat,
                &resolved_then_stalled,
                RUNS_WITHIN,
                as_who(first, RunAs::ConsoleUser, marks.command(first)),
            )
            .unwrap_or_else(|e| panic!("{first:?}: {e}"));
            assert!(
                took.is_ok(),
                "{first:?} with the account resolved: {took:?}"
            );
            assert_eq!(marks.left_by(first), Some(person.uid));

            let modes = both_modes(&person).to_vec();
            let cases = [
                (
                    "stalled, after the account was resolved",
                    resolved_then_stalled,
                    modes.clone(),
                    true,
                ),
                (
                    "a lookup that panicked",
                    database::StandIn::new(|_| -> Result<(), String> {
                        panic!("an account lookup that panics")
                    }),
                    modes.clone(),
                    true,
                ),
                (
                    "the account database failed",
                    database::StandIn::new(|account| {
                        Err(format!(
                            "looking up local account {account:?} failed: Connection timed out \
                             (os error 110)"
                        ))
                    }),
                    modes,
                    true,
                ),
                (
                    "no such account",
                    database::StandIn::new(|_| Ok(())),
                    vec![RunAs::Named("i3853-no-such-account".into())],
                    false,
                ),
                (
                    "uid 0",
                    database::StandIn::new(|_| Ok(())),
                    vec![RunAs::Named("root".into())],
                    false,
                ),
            ];
            for (what, database, modes, says_try_again) in cases {
                for who in modes {
                    let marks = Marks::new();
                    for &way in WAYS {
                        let (took, _) = on_a_worker_asking(
                            &rt,
                            &seat,
                            &database,
                            ACCOUNT_LOOKUP_WAIT + SLACK,
                            as_who(way, who.clone(), marks.command(way)),
                        )
                        .unwrap_or_else(|e| panic!("{what}, {who:?}, {way:?}: {e}"));
                        let refused = match took {
                            Err(refused) => refused,
                            Ok(printed) => panic!("{what}: {who:?}, {way:?} ran: {printed:?}"),
                        };
                        assert_eq!(
                            refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN),
                            says_try_again,
                            "{what}, {who:?}, {way:?}: {refused:?}"
                        );
                        assert_eq!(
                            marks.left_by(way),
                            None,
                            "{what}: {who:?}, {way:?} ran something"
                        );
                    }
                }
            }
        }

        /// #3855 — the callers that look an account up on a blocking thread
        /// of their own: the drop of a synchronous child (`drop_to_std`:
        /// Remote Apps on a person's desktop, the recorder's launch, the
        /// portal's session helper, the tray's session environment), and an
        /// account's ids, home and name (`account_ids`, `account_home`,
        /// `account_name`: the recorder's and received files' identity).
        /// Each asks the account database stood in for its own thread
        /// (`account_stand_in::blocking`); everything above it is the
        /// daemon's.
        mod blocking {
            use super::*;

            /// A blocking caller, given the person's account name and uid:
            /// what it resolved, or why it was refused.
            type Caller = fn(&str, u32) -> Result<String, String>;

            /// Every blocking caller this build has, by name.
            fn callers() -> Vec<(&'static str, Caller)> {
                let drop_std: Caller = |name, _| {
                    let mut child = std::process::Command::new("id");
                    drop_to_std(&mut child, name).map(|()| "a drop".to_string())
                };
                let ids: Caller =
                    |name, _| account_ids(name).map(|(uid, gid, _)| format!("{uid}:{gid}"));
                let home: Caller =
                    |name, _| account_home(name).map(|home| home.display().to_string());
                let callers = vec![
                    ("drop_to_std", drop_std),
                    ("account_ids", ids),
                    ("account_home", home),
                ];
                #[cfg(feature = "recording")]
                let callers = {
                    let name_of: Caller = |_, uid| account_name(uid);
                    let mut callers = callers;
                    callers.push(("account_name", name_of));
                    callers
                };
                callers
            }

            /// `probe` on a thread of its own whose blocking account lookups
            /// ask `database`: its answer and how long it took, waited for
            /// `bound` at most from THIS thread.
            fn on_a_thread<T: Send + 'static>(
                database: &database::StandIn,
                bound: Duration,
                probe: impl FnOnce() -> T + Send + 'static,
            ) -> Result<(T, Duration), String> {
                let (tx, rx) = std::sync::mpsc::channel();
                let stood = database.clone();
                let asked = Instant::now();
                std::thread::spawn(move || {
                    let answer = database::blocking(&stood, probe);
                    let _ = tx.send((answer, asked.elapsed()));
                });
                rx.recv_timeout(bound)
                    .map_err(|_| format!("no answer within {bound:?}"))
            }

            /// #3855 — with the account database stalled, every blocking
            /// caller is refused within the account lookup's own wait
            /// (`ACCOUNT_LOOKUP_WAIT`), with the try-again words: it holds
            /// its thread no longer than that.
            ///
            /// Red before #3855: each looked the account up on its own
            /// thread, for as long as the account database did not answer.
            #[test]
            fn a_stalled_account_lookup_refuses_every_blocking_caller_within_its_wait() {
                let person = the_person();
                let stalled = Stalled::default();
                let _let_go = LetGoAtTheEnd(stalled.clone());
                let database = stalled.database();
                for (what, caller) in callers() {
                    let (name, uid) = (person.name.clone(), person.uid);
                    let (took, waited) =
                        on_a_thread(&database, ACCOUNT_LOOKUP_WAIT + SLACK, move || {
                            caller(&name, uid)
                        })
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                    let refused = match took {
                        Err(refused) => refused,
                        Ok(resolved) => panic!("{what} resolved while stalled: {resolved}"),
                    };
                    assert!(
                        waited >= ACCOUNT_LOOKUP_WAIT,
                        "{what} was refused in {waited:?}, before its wait"
                    );
                    assert!(
                        refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN),
                        "{what}: the refusal says to try again: {refused:?}"
                    );
                }
            }

            /// #3855 — while the account database stalls, the asks for one
            /// account share one lookup, from blocking threads and from an
            /// exec session alike: every blocking caller three times over,
            /// all at once, and a `named` exec as the person. Another account
            /// gets a lookup of its own. Every ask is refused with the
            /// try-again words.
            ///
            /// Red before #3855: every blocking ask held a thread of its own
            /// for as long as the account database stalled.
            #[test]
            fn blocking_asks_for_one_account_share_one_lookup() {
                let rt = runtime();
                let person = the_person();
                let seat = at_the_screen(&person);
                let stalled = Stalled::default();
                let _let_go = LetGoAtTheEnd(stalled.clone());
                let database = stalled.database();
                let another = "i3855-another-account";
                let (tx, rx) = std::sync::mpsc::channel::<(&'static str, Result<String, String>)>();
                let mut asks = 0;
                for _ in 0..3 {
                    for (what, caller) in callers() {
                        let (tx, stood) = (tx.clone(), database.clone());
                        let (name, uid) = (person.name.clone(), person.uid);
                        std::thread::spawn(move || {
                            let took = database::blocking(&stood, || caller(&name, uid));
                            let _ = tx.send((what, took));
                        });
                        asks += 1;
                    }
                }
                {
                    let (tx, stood) = (tx.clone(), database.clone());
                    std::thread::spawn(move || {
                        let took = database::blocking(&stood, || {
                            account_ids(another).map(|(uid, ..)| uid.to_string())
                        });
                        let _ = tx.send(("another account", took));
                    });
                    asks += 1;
                }
                {
                    let name = person.name.clone();
                    let ask = async move {
                        let took =
                            as_who(Way::FleetRpcExec, RunAs::Named(name), "true".into()).await;
                        let _ = tx.send(("a named exec", took));
                    };
                    rt.spawn(asking(
                        seat.clone(),
                        database::asking(database.clone(), ask),
                    ));
                    asks += 1;
                }
                for _ in 0..asks {
                    let (what, took) = rx
                        .recv_timeout(RUNS_WITHIN)
                        .expect("every ask is answered while the account database stalls");
                    let refused = match took {
                        Err(refused) => refused,
                        Ok(resolved) => panic!("{what} resolved while stalled: {resolved}"),
                    };
                    assert!(
                        refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN),
                        "{what}: the refusal says to try again: {refused:?}"
                    );
                }
                assert_eq!(
                    stalled.began_for_within(&person.name, 1, BEGINS),
                    1,
                    "one lookup for the person's account, however many asked"
                );
                assert_eq!(
                    stalled.began_for_within(another, 1, BEGINS),
                    1,
                    "another account's own lookup"
                );
                #[cfg(feature = "recording")]
                assert_eq!(
                    stalled.began_for_within(&format!("uid {}", person.uid), 1, BEGINS),
                    1,
                    "one lookup for the person's uid, however many asked"
                );
            }

            /// The control: an account database that answers in time
            /// resolves the account for every blocking caller as before
            /// #3855, its ids and home the person's, and the drop configures
            /// the child. As root (CI's sudo step) that child runs as the
            /// person (`nobody`); only root changes accounts.
            #[test]
            fn a_blocking_lookup_that_answers_in_time_resolves_as_before() {
                let person = the_person();
                let database = database::StandIn::new(|_| Ok(()));
                for (what, caller) in callers() {
                    let (name, uid) = (person.name.clone(), person.uid);
                    let (took, _) = on_a_thread(&database, RUNS_WITHIN, move || caller(&name, uid))
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                    let resolved = took.unwrap_or_else(|refused| panic!("{what}: {refused}"));
                    let home = match &person.seat {
                        Seat::Person { home, .. } => home.display().to_string(),
                        other => panic!("the person's seat: {other:?}"),
                    };
                    let want = match what {
                        "drop_to_std" => "a drop".to_string(),
                        "account_ids" => format!("{}:", person.uid),
                        "account_home" => home,
                        _ => person.name.clone(),
                    };
                    assert!(resolved.starts_with(&want), "{what}: {resolved} for {want}");
                }
                // SAFETY: reads this process's own credentials.
                if unsafe { libc::geteuid() } == 0 {
                    let name = person.name.clone();
                    let (printed, _) = on_a_thread(&database, RUNS_WITHIN, move || {
                        let mut child = std::process::Command::new("id");
                        child.arg("-un");
                        drop_to_std(&mut child, &name)?;
                        child
                            .output()
                            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                            .map_err(|e| e.to_string())
                    })
                    .expect("the drop answers");
                    assert_eq!(
                        printed,
                        Ok(person.name.clone()),
                        "the child ran as the person"
                    );
                }
            }
        }
    }
}

/// #3853 — on a Mac: `console_user` while who owns `/dev/console`
/// (`companion::console_user_name`, a `stat` child) cannot be had in time,
/// and `named` while Open Directory cannot resolve the account in time. Each
/// lookup is stood in for each test's own tasks (`mac_console_stand_in`,
/// `unix_priv::account_stand_in`); everything above it is the daemon's,
/// through the exec engine's run, as Fleet RPC's exec takes it. Each probe
/// runs as a task on a two-worker runtime and is waited for from the test's
/// own thread (#3836's shape). Runs as the runner's own account, which a
/// per-user daemon whose own account is at the screen runs as.
#[cfg(all(test, target_os = "macos"))]
mod mac_console_lookup_tests {
    use super::mac_console_stand_in::{StandIn, asking};
    use super::unix_priv::account_stand_in as database;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Condvar, Mutex as StdMutex, PoisonError};
    use std::time::{Duration, Instant};
    use tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN;

    /// What a refusal may take past its lookup's own wait on a busy runner.
    const SLACK: Duration = Duration::from_secs(1);
    /// What a command that runs may take on a busy runner.
    const RUNS_WITHIN: Duration = Duration::from_secs(10);

    /// Lookups, counted as they begin, each held until the gate opens.
    #[derive(Clone, Default)]
    struct Gate(Arc<GateState>);

    #[derive(Default)]
    struct GateState {
        open: StdMutex<bool>,
        opened: Condvar,
        began: AtomicUsize,
    }

    impl Gate {
        fn hold(&self) {
            self.0.began.fetch_add(1, SeqCst);
            let open = self.0.open.lock().unwrap_or_else(PoisonError::into_inner);
            drop(
                self.0
                    .opened
                    .wait_while(open, |open| !*open)
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }

        fn open(&self) {
            *self.0.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
            self.0.opened.notify_all();
        }

        fn began(&self) -> usize {
            self.0.began.load(SeqCst)
        }
    }

    /// Opens the gate when dropped: a failed assertion leaves nothing held.
    struct OpenedAtTheEnd(Gate);

    impl Drop for OpenedAtTheEnd {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// The account running these tests.
    fn me() -> String {
        let me = std::process::Command::new("id")
            .arg("-un")
            .output()
            .expect("id -un");
        String::from_utf8_lossy(&me.stdout).trim().to_string()
    }

    /// `id -un` run through the exec engine as `who`, as a task on `rt`
    /// asking `owner` and `database`: what it printed or why it was refused,
    /// and how long it took, waited for `bound` at most from THIS thread.
    fn run_on_a_worker(
        rt: &tokio::runtime::Runtime,
        owner: &StandIn,
        database: &database::StandIn,
        who: RunAs,
        bound: Duration,
    ) -> Result<(Result<String, String>, Duration), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let asked = Instant::now();
        let req = ExecRequest {
            request_id: "i3853-mac".into(),
            shell: String::new(),
            command: "id -un".into(),
            timeout_ms: 30_000,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: who,
            start_in_home: false,
            session_owned: false,
        };
        let run = async move {
            let outcome = ExecEngine::new().run(req, &Redactor::default()).await;
            let took = match (outcome.exit_code, outcome.error) {
                (None, Some(refused)) => Err(refused),
                _ => Ok(outcome.stdout),
            };
            let _ = tx.send((took, asked.elapsed()));
        };
        rt.spawn(asking(
            owner.clone(),
            database::asking(database.clone(), run),
        ));
        rx.recv_timeout(bound)
            .map_err(|_| format!("no answer within {bound:?}"))
    }

    /// #3853 — with the console's owner held up (a `stat` that does not
    /// return), `console_user` is refused within the lookup's own wait with
    /// the try-again words and runs nothing, while a 10 ms timer on the same
    /// two-worker runtime wakes on time and askers that come again and again
    /// share one lookup.
    ///
    /// Red before #3853: `console_user_name` ran on the worker that asked.
    #[test]
    fn a_held_console_owner_lookup_refuses_in_time_and_delays_no_timer() {
        let rt = runtime();
        let gate = Gate::default();
        let _opened = OpenedAtTheEnd(gate.clone());
        let held = {
            let gate = gate.clone();
            StandIn::new(move || {
                gate.hold();
                Err("the held lookup was let go".into())
            })
        };
        let database = database::StandIn::new(|_| Ok(()));
        // Two askers again and again: as many as the runtime has workers.
        for _ in 0..2 {
            let ask = async move {
                for _ in 0..1_000 {
                    let mut probe = tokio::process::Command::new("/usr/bin/true");
                    let _ = apply_run_as(&mut probe, &RunAs::ConsoleUser).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            rt.spawn(asking(
                held.clone(),
                database::asking(database.clone(), ask),
            ));
        }
        let asked = Instant::now();
        while gate.began() == 0 {
            assert!(asked.elapsed() < RUNS_WITHIN, "no asker reached the lookup");
            std::thread::sleep(Duration::from_millis(1));
        }
        let (took, waited) = run_on_a_worker(
            &rt,
            &held,
            &database,
            RunAs::ConsoleUser,
            ACCOUNT_LOOKUP_WAIT + SLACK,
        )
        .expect("console_user is answered while the console's owner is held up");
        let refused = took.expect_err("nothing runs while the console's owner is held up");
        assert!(
            waited >= ACCOUNT_LOOKUP_WAIT,
            "refused in {waited:?}, before its wait"
        );
        assert!(
            refused.contains("account_mode `console_user`")
                && refused.contains(CANNOT_TELL_WHO_IS_AT_THE_SCREEN),
            "the refusal names the mode and says to try again: {refused:?}"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let tick = Duration::from_millis(10);
            let mut worst = Duration::ZERO;
            for _ in 0..100 {
                let asked = tokio::time::Instant::now();
                tokio::time::sleep(tick).await;
                worst = worst.max(asked.elapsed().saturating_sub(tick));
            }
            let _ = tx.send(worst);
        });
        let worst = rx
            .recv_timeout(RUNS_WITHIN)
            .expect("a 10 ms timer kept waking while the console's owner was held up");
        assert!(worst < Duration::from_millis(500), "it woke {worst:?} late");
        assert_eq!(gate.began(), 1, "one lookup in flight, however many asked");
    }

    /// #3853 — with the account database held up (Open Directory not
    /// answering), `named` is refused within the account lookup's own wait
    /// with the try-again words and the account's name, and runs nothing.
    /// The control: with both lookups answering in time, `console_user`
    /// runs as the person at the screen, here the runner's own account.
    ///
    /// Red before #3853: the account lookup ran on the worker that asked.
    #[test]
    fn a_held_account_lookup_refuses_named_in_time_and_the_control_runs() {
        let rt = runtime();
        let gate = Gate::default();
        let _opened = OpenedAtTheEnd(gate.clone());
        let me = me();
        let owner = {
            let me = me.clone();
            StandIn::new(move || Ok(me.clone()))
        };
        let held = {
            let gate = gate.clone();
            database::StandIn::new(move |_| {
                gate.hold();
                Err("the held lookup was let go".into())
            })
        };
        let (took, waited) = run_on_a_worker(
            &rt,
            &owner,
            &held,
            RunAs::Named(me.clone()),
            ACCOUNT_LOOKUP_WAIT + SLACK,
        )
        .expect("named is answered while the account database is held up");
        let refused = took.expect_err("nothing runs while the account database is held up");
        assert!(
            waited >= ACCOUNT_LOOKUP_WAIT,
            "refused in {waited:?}, before its wait"
        );
        assert!(
            refused.contains(ACCOUNT_LOOKUP_TRY_AGAIN) && refused.contains(&format!("{me:?}")),
            "the refusal says to try again and names the account: {refused:?}"
        );

        let answers = database::StandIn::new(|_| Ok(()));
        let (took, _) = run_on_a_worker(&rt, &owner, &answers, RunAs::ConsoleUser, RUNS_WITHIN)
            .expect("console_user is answered");
        let printed = took.unwrap_or_else(|refused| panic!("console_user was refused: {refused}"));
        assert_eq!(
            printed.trim(),
            me,
            "console_user ran as the person at the screen"
        );
    }
}
