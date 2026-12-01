// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Applying a pushed desired-config (`docs/remote-config.md` step 4).
//!
//! Rides into `signaling::run` as one value rather than three loose
//! parameters, the same way `ssh::SessionServices` rides through
//! `overlay::maybe_start` — and for the same reason: "no services ⇒ cannot
//! apply" should be unrepresentable rather than a `None` check somebody
//! forgets.
//!
//! # Why `exec_enabled` is live and `ssh_enabled` is not
//!
//! `signaling::run` takes an OWNED `AgentConfig` snapshot at startup, so a key
//! read from it can never change in a running daemon. Persisting to disk alone
//! would leave the dashboard reporting a change that does nothing until
//! somebody restarts the box — worse than not shipping, because it reads as
//! applied.
//!
//! `exec_enabled` escapes that: it has exactly ONE read site (the `rc:rpc.exec`
//! gate, checked per request), so routing it through an `AtomicBool` makes it
//! genuinely live. Flipping it takes effect on the next command, with no
//! restart and therefore no risk of taking a host offline.
//!
//! `ssh_enabled` does NOT escape it. The SSH server is spliced into the packet
//! path at overlay-runtime build time (`ssh::maybe_intercept` → `SplitTun`),
//! and `overlay::RuntimeFingerprint` — which decides whether a respawned
//! runtime re-attaches or rebuilds — has no SSH field, so a flipped value does
//! not even trigger a rebuild. It is persisted here and honestly reported as
//! needing a restart, rather than pretended into effect.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use roomler_ai_remote_control::models::DesiredConfig;

/// What applying a desired-config actually achieved. Split because the two
/// halves are genuinely different and an operator needs to know which they
/// got: one is in force now, the other is written down and waiting.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Keys that changed and are ALREADY in force.
    pub live: Vec<&'static str>,
    /// Keys on disk that need a daemon restart to take effect: the ones this
    /// process does not run, or with no process to speak for
    /// ([`RemoteConfigServices::running_on`]) the ones this frame changed.
    pub needs_restart: Vec<&'static str>,
    /// This frame changed the file. The lists cannot say so on their own: a key
    /// written back to the value this process runs leaves nothing waiting, and
    /// that is not the `noop` of a device that already matched.
    pub wrote: bool,
}

impl Applied {
    pub fn is_noop(&self) -> bool {
        !self.wrote && self.live.is_empty() && self.needs_restart.is_empty()
    }
}

/// FR-132 P1c — the keys the daemon reads once per process, as THIS process
/// read them. It is what separates "written" from "in force": a key the file
/// holds and this process does not is waiting on a restart, however many
/// reconnects have since found the file already matching.
#[derive(Debug, PartialEq, Eq)]
struct RunningKeys {
    ssh_enabled: bool,
    ssh_authorized_keys: Vec<String>,
    ssh_account_mode: Option<String>,
    ssh_port: Option<u16>,
    encoder_cells_deny: Option<String>,
    fps_deny: Option<String>,
    color_description: Option<bool>,
    zero_copy_deny: Option<String>,
}

impl RunningKeys {
    fn of(cfg: &crate::config::AgentConfig) -> Self {
        Self {
            // #3353 — what the process serves, not the file's value: a start
            // that could not mint the host key runs SSH off while the file
            // keeps the owner's `true`, so a pushed `true` waits on a restart.
            ssh_enabled: cfg.ssh_on_this_run(),
            ssh_authorized_keys: cfg.ssh_authorized_keys.clone(),
            ssh_account_mode: cfg.ssh_account_mode.clone(),
            ssh_port: cfg.ssh_port,
            encoder_cells_deny: cfg.encoder_cells_deny.clone(),
            fps_deny: cfg.fps_deny.clone(),
            color_description: cfg.color_description,
            zero_copy_deny: cfg.zero_copy_deny.clone(),
        }
    }

    /// The keys `desired` manages whose value in `cfg`, the file, this process
    /// is not running. A key nobody pushed is left out: a local edit waiting
    /// on a restart is the owner's, and this report is about the push.
    fn waiting_on_restart(
        &self,
        desired: &DesiredConfig,
        cfg: &crate::config::AgentConfig,
    ) -> Vec<&'static str> {
        // Destructured EXHAUSTIVELY, as `DesiredConfig::same_ssh_as` is: a new
        // pushable key must say here whether it is read once before this
        // compiles. One that fell outside the list would read `applied` while
        // the daemon still ran the old value.
        let DesiredConfig {
            // Live: `apply` puts it in force itself.
            exec_enabled: _,
            // FR-135 — live as well: each session's open reads it.
            rc_media_legacy: _,
            ssh_enabled,
            ssh_authorized_keys,
            ssh_account_mode,
            ssh_port,
            encoder_cells_deny,
            fps_deny,
            color_description,
            zero_copy_deny,
            revision: _,
            updated_by: _,
            updated_at: _,
        } = desired;
        [
            (
                "ssh_enabled",
                ssh_enabled.is_some(),
                cfg.ssh_enabled != self.ssh_enabled,
            ),
            (
                "ssh_authorized_keys",
                ssh_authorized_keys.is_some(),
                cfg.ssh_authorized_keys != self.ssh_authorized_keys,
            ),
            (
                "ssh_account_mode",
                ssh_account_mode.is_some(),
                cfg.ssh_account_mode != self.ssh_account_mode,
            ),
            (
                "ssh_port",
                ssh_port.is_some(),
                cfg.ssh_port != self.ssh_port,
            ),
            (
                "encoder_cells_deny",
                encoder_cells_deny.is_some(),
                cfg.encoder_cells_deny != self.encoder_cells_deny,
            ),
            (
                "fps_deny",
                fps_deny.is_some(),
                cfg.fps_deny != self.fps_deny,
            ),
            (
                "color_description",
                color_description.is_some(),
                cfg.color_description != self.color_description,
            ),
            (
                "zero_copy_deny",
                zero_copy_deny.is_some(),
                cfg.zero_copy_deny != self.zero_copy_deny,
            ),
        ]
        .into_iter()
        .filter(|(_, managed, differs)| *managed && *differs)
        .map(|(key, _, _)| key)
        .collect()
    }
}

#[derive(Clone)]
pub struct RemoteConfigServices {
    path: PathBuf,
    lock: crate::config::WriteLock,
    /// FR-155 P3b — the run's one-row gate: each writer below is handed a
    /// permit from it by its entry point, taken before `lock`.
    write_gate: crate::one_row::write::Gate,
    /// FR-155 P3b (W13) — the newest push that differs from the file while
    /// another run holds the one-row lock, written and answered once it is
    /// free (`signaling::answer_config_push`). Each push's answer runs
    /// inside this lock, the parked push's write too.
    parked_push: Arc<tokio::sync::Mutex<ParkedPushes>>,
    /// FR-132 P1c — what this process started on ([`Self::running_on`]).
    running: Option<Arc<RunningKeys>>,
    /// #3353 — this run's start could not mint the SSH host key
    /// (`AgentConfig::ssh_off_this_run`), recorded by [`Self::running_on`] and
    /// put on every loop's config by [`Self::carry_run_state`].
    ssh_off_this_run: bool,
    /// The LIVE `exec_enabled`, read by the `rc:rpc.exec` gate. Seeded from
    /// the startup config and the only copy that decides anything.
    exec_enabled: Arc<AtomicBool>,
    /// The LIVE opt-in, read by the `rc:agent.config` handler.
    ///
    /// Live for a reason that is the whole point of the key: it is how the
    /// person holding the machine REVOKES the delegation. A revocation that
    /// only took effect after a service restart — while the control plane's
    /// assertions took effect immediately — would be a strange kind of last
    /// word. The server can never write this; only [`Self::adopt_local`] can.
    remote_config_enabled: Arc<AtomicBool>,
    /// FR-52 P3 — the device's external-login state: guess budget, in-flight
    /// logins, verified grants.
    ///
    /// Here because this struct is built ONCE per daemon (`app.rs`) and cloned
    /// into every org's control loop and the LocalAPI: the budget has to be the
    /// DEVICE's, and one per loop would hand an attacker a separate budget for
    /// every org the device belongs to. It is NOT a process-wide static — that
    /// would be device-global too, but the integration tests run many agents in
    /// one process, and a shared static would make one test's wrong passwords
    /// throttle another's.
    #[cfg(feature = "external-access")]
    external_logins: Arc<crate::external_logins::ExternalLogins>,
    /// FR-100 P1b — what signing each session's answer needs, gathered as its
    /// frames pass through the daemon. Here for `external_logins`' reason:
    /// one per daemon, never a static the integration tests' agents share.
    peer_auth_offers: Arc<crate::peer_auth::PendingOffers>,
    /// FR-100 P1c — the LIVE `peer_auth` policy, read at every offer. `audit`
    /// until [`Self::adopt_local`] seeds the configured value; only the
    /// person at the console can change it, and never the server.
    peer_auth_policy: Arc<std::sync::atomic::AtomicU8>,
    /// FR-22 Part 5 — the LIVE `control_ws_handover`: the device's own say on
    /// the hand-over of its control socket, read at every MAJOR network
    /// change and at each connection's hello. `shadow` until
    /// [`Self::adopt_local`] seeds the configured value. The server can never
    /// write it: its own say travels on the socket (`rc:agent.handover`).
    control_ws_handover: Arc<std::sync::atomic::AtomicU8>,
    /// FR-135 §7.1 — `rc_media_legacy` and `rc_media_canary` as the file holds
    /// them. Live for `exec_enabled`'s reason: one read site, each session's
    /// open ([`Self::media_paths`]). [`Self::adopt_local`] seeds both, and
    /// [`Self::apply`] writes the pushable one after the durable save.
    media_keys: Arc<std::sync::RwLock<MediaKeys>>,
}

/// FR-135 §7.1 — the two media-path keys, unparsed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MediaKeys {
    legacy: Option<String>,
    canary: Option<String>,
}

/// FR-22 Part 5 — the hand-over level in an atomic: `0` off, `1` shadow,
/// `2` act.
fn handover_bits(level: roomler_ai_remote_control::handover::Level) -> u8 {
    use roomler_ai_remote_control::handover::Level;
    match level {
        Level::Off => 0,
        Level::Shadow => 1,
        Level::Act => 2,
    }
}

/// FR-100 P1c — the policy in an atomic: `0` off, `1` audit.
fn policy_bits(p: crate::peer_auth::PeerAuthPolicy) -> u8 {
    match p {
        crate::peer_auth::PeerAuthPolicy::Off => 0,
        crate::peer_auth::PeerAuthPolicy::Audit => 1,
    }
}

/// FR-52 P4 — the device's own terms for an external session, as stored.
/// See [`RemoteConfigServices::external_session_live`].
#[cfg(feature = "external-access")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalSessionConfig {
    /// `external_consent_mode`, unparsed. `None` = `prompt`.
    pub consent_mode: Option<String>,
    /// `external_max_permissions`, unparsed. `None` = defer to the org.
    pub max_permissions: Option<String>,
}

impl RemoteConfigServices {
    pub fn new(
        path: PathBuf,
        lock: crate::config::WriteLock,
        exec_enabled: bool,
        remote_config_enabled: bool,
    ) -> Self {
        Self {
            path,
            lock,
            write_gate: crate::one_row::write::Gate::off(),
            parked_push: Arc::default(),
            running: None,
            ssh_off_this_run: false,
            exec_enabled: Arc::new(AtomicBool::new(exec_enabled)),
            remote_config_enabled: Arc::new(AtomicBool::new(remote_config_enabled)),
            #[cfg(feature = "external-access")]
            external_logins: Arc::new(crate::external_logins::ExternalLogins::new()),
            peer_auth_offers: Arc::new(crate::peer_auth::PendingOffers::default()),
            peer_auth_policy: Arc::new(std::sync::atomic::AtomicU8::new(policy_bits(
                crate::peer_auth::PeerAuthPolicy::Audit,
            ))),
            control_ws_handover: Arc::new(std::sync::atomic::AtomicU8::new(handover_bits(
                crate::handover::device_level(None),
            ))),
            media_keys: Arc::new(std::sync::RwLock::new(MediaKeys::default())),
        }
    }

    /// FR-155 P3b — the run's one-row gate (`app.rs` makes one a run).
    pub fn with_write_gate(mut self, gate: crate::one_row::write::Gate) -> Self {
        self.write_gate = gate;
        self
    }

    /// FR-155 P3b — the gate the writers' entry points take a permit from.
    pub fn write_gate(&self) -> &crate::one_row::write::Gate {
        &self.write_gate
    }

    /// FR-155 P3b (W13) — the parked push's slot, shared by every clone.
    pub(crate) async fn parked_pushes(&self) -> tokio::sync::MutexGuard<'_, ParkedPushes> {
        self.parked_push.lock().await
    }

    /// FR-135 §7.1 — what the session opening now runs, path by path. The ONE
    /// read site of `rc_media_legacy` and `rc_media_canary`, so a session never
    /// changes path mid-flight and a push applies from the next session.
    ///
    /// R2's `ROOMLERD_MEDIA_PLAN=0` folds in here as a `media_plan` entry of
    /// the legacy list, so the switch it always was keeps working beside the
    /// pushable one.
    pub fn media_paths(&self) -> crate::media_paths::MediaPaths {
        self.media_paths_with(None)
    }

    /// [`Self::media_paths`], with the legacy entries a delegating daemon sent
    /// along with the session (`SessionParams::media_legacy`) added to this
    /// process's own. On a supervised Mac the GUI worker builds the peer from
    /// its own file, which a push to the root's row never reaches; the
    /// daemon's entries can only send a path back, so adding them can never
    /// turn new code on.
    pub fn media_paths_with(&self, delegated: Option<&str>) -> crate::media_paths::MediaPaths {
        use crate::media_paths::{parse, resolve};
        let keys = self
            .media_keys
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut legacy = Self::legacy_entries(&keys);
        for p in parse(delegated).paths {
            if !legacy.paths.contains(&p) {
                legacy.paths.push(p);
            }
        }
        resolve(&legacy, &parse(keys.canary.as_deref()))
    }

    /// This process's legacy entries: its key, and R2's env switch folded in
    /// as a `media_plan` entry marked as the environment's.
    fn legacy_entries(keys: &MediaKeys) -> crate::media_paths::Entries {
        use crate::media_paths::{MediaPath, parse};
        let mut legacy = parse(keys.legacy.as_deref());
        if !crate::media_plan::enabled() && !legacy.paths.contains(&MediaPath::MediaPlan) {
            legacy.paths.push(MediaPath::MediaPlan);
            legacy.from_env.push(MediaPath::MediaPlan);
        }
        legacy
    }

    /// FR-135 §7.1 — the legacy entries a delegated session carries to the
    /// macOS GUI worker (`SessionParams::media_legacy`): this daemon's own, the
    /// env fold included, by name. `None` when there are none, so an idle key
    /// adds nothing to the frame.
    pub fn media_legacy_for_delegate(&self) -> Option<String> {
        let keys = self
            .media_keys
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let legacy = Self::legacy_entries(&keys);
        (!legacy.paths.is_empty()).then(|| {
            legacy
                .paths
                .iter()
                .map(|p| p.wire())
                .collect::<Vec<_>>()
                .join(",")
        })
    }

    /// FR-132 P1c — record what this process started on, from the config it
    /// loaded. Called once, where the daemon starts, and deliberately not by
    /// [`Self::adopt_local`]: a local save writes a value this process still
    /// does not run. Without it there is no process to speak for, and
    /// `needs_restart` says only that the file changed.
    pub fn running_on(mut self, cfg: &crate::config::AgentConfig) -> Self {
        self.running = Some(Arc::new(RunningKeys::of(cfg)));
        self.ssh_off_this_run = cfg.ssh_off_this_run;
        self
    }

    /// #3353 — put this run's own SSH state on `cfg`, the config a control
    /// loop is about to run on. A config reloaded from the file (a runtime
    /// `org join`) holds the owner's `ssh_enabled` and not that this run's
    /// start could not mint the host key, and the loop on it would serve SSH
    /// that the rest of the process does not. It can only turn SSH off.
    pub fn carry_run_state(&self, cfg: &mut crate::config::AgentConfig) {
        cfg.ssh_off_this_run |= self.ssh_off_this_run;
    }

    /// FR-100 P1c — the device's `peer_auth` policy at this moment.
    pub fn peer_auth_policy(&self) -> crate::peer_auth::PeerAuthPolicy {
        match self.peer_auth_policy.load(Ordering::Relaxed) {
            0 => crate::peer_auth::PeerAuthPolicy::Off,
            _ => crate::peer_auth::PeerAuthPolicy::Audit,
        }
    }

    /// FR-22 Part 5 — the device's own hand-over level at this moment
    /// ([`crate::handover::device_level`]).
    pub fn control_ws_handover(&self) -> roomler_ai_remote_control::handover::Level {
        use roomler_ai_remote_control::handover::Level;
        match self.control_ws_handover.load(Ordering::Relaxed) {
            1 => Level::Shadow,
            2 => Level::Act,
            _ => Level::Off,
        }
    }

    /// FR-100 P1b — the daemon's table of what each session's answer will be
    /// signed against (see the field).
    pub fn peer_auth_offers(&self) -> &crate::peer_auth::PendingOffers {
        &self.peer_auth_offers
    }

    /// The config file this daemon runs from. #2293 — the removal's sentinel
    /// names the restart that fits its install.
    pub fn config_path(&self) -> &std::path::Path {
        &self.path
    }

    /// FR-52 P3 — the device's one external-login state (see the field).
    #[cfg(feature = "external-access")]
    pub fn external_logins(&self) -> &crate::external_logins::ExternalLogins {
        &self.external_logins
    }

    /// Gate 4 for Fleet RPC, read per request.
    pub fn exec_enabled(&self) -> bool {
        self.exec_enabled.load(Ordering::Relaxed)
    }

    /// Does this device accept pushed config at all? Read per push.
    pub fn remote_config_enabled(&self) -> bool {
        self.remote_config_enabled.load(Ordering::Relaxed)
    }

    /// FR-52 P3 — gate 3 and the gate-4 record, read from the config FILE at
    /// the moment an outsider knocks.
    ///
    /// Live for the reason `exec_enabled` is live: `roomler rc password clear`
    /// and `config set external_access_enabled false` are how the person at the
    /// machine REVOKES cross-org access. A revocation that took effect only at
    /// the next restart would leave an outsider able to log in after the owner
    /// believed they had shut them out — the one direction in which "stale"
    /// cannot be allowed.
    ///
    /// `None` = gate 3 is shut, or no complete record is stored: the device is
    /// not accepting external logins. An unreadable file is the same answer —
    /// failing closed is the only safe reading of "cannot tell".
    #[cfg(feature = "external-access")]
    pub async fn external_access_live(&self) -> Option<crate::external_access::Credential> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            // FR-155 P3b — a read writes nothing.
            let cfg = crate::config::load_without_writing(&path).ok()?;
            if !cfg.external_access_enabled {
                return None;
            }
            Some(crate::external_access::Credential {
                setup: cfg.external_access_setup?,
                verifier: cfg.external_access_verifier?,
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// FR-52 P4 — what an external SESSION is admitted under, read from the
    /// FILE when its `Request` arrives: live for the reason
    /// [`Self::external_access_live`] is, and one read so the session is
    /// judged on one consistent config.
    ///
    /// `None` exactly where `external_access_live` would say `None` — gate 3
    /// shut, no complete password record, or an unreadable file. The consent
    /// mode and the ceiling come back RAW: parsing them is the caller's, so
    /// that a value it cannot read is a refusal it can name.
    #[cfg(feature = "external-access")]
    pub async fn external_session_live(&self) -> Option<ExternalSessionConfig> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            // FR-155 P3b — a read writes nothing.
            let cfg = crate::config::load_without_writing(&path).ok()?;
            let password_set =
                cfg.external_access_setup.is_some() && cfg.external_access_verifier.is_some();
            (cfg.external_access_enabled && password_set).then_some(ExternalSessionConfig {
                consent_mode: cfg.external_consent_mode,
                max_permissions: cfg.external_max_permissions,
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// Re-seed the live flags from a config the LOCAL owner just wrote.
    ///
    /// Called by the LocalAPI's `ConfigSet` (the desktop companion, `roomler
    /// config set`) after a successful save, and it closes a genuine inversion:
    /// [`Self::apply`] made a SERVER push to `exec_enabled` take effect
    /// immediately, while an owner's own edit sat in the file until the daemon
    /// restarted. Gate 4 exists so the person holding the machine has the last
    /// word — it cannot be the slower of the two.
    ///
    /// ⚠️ This does NOT stop the next reconnect from re-applying a standing
    /// `desired_config`, and it should not: a device with
    /// `remote_config_enabled = true` has delegated the key, which is the
    /// documented bargain (`docs/remote-config.md` §2). The owner's real
    /// remedy is to turn the OPT-IN off — which is exactly why that one is
    /// live here too, and why turning it off takes effect before the next push
    /// rather than after a restart.
    ///
    /// The caller already holds the write lock, so this reads a config that
    /// cannot be mid-write.
    pub fn adopt_local(&self, cfg: &crate::config::AgentConfig) {
        self.exec_enabled.store(cfg.exec_enabled, Ordering::Relaxed);
        self.remote_config_enabled
            .store(cfg.remote_config_enabled, Ordering::Relaxed);
        // FR-100 P1c — the next offer is judged under the owner's new word.
        self.peer_auth_policy
            .store(policy_bits(cfg.peer_auth), Ordering::Relaxed);
        // FR-22 Part 5 — and the next network change is raced, or not, under
        // the owner's new word.
        self.control_ws_handover.store(
            handover_bits(crate::handover::device_level(
                cfg.control_ws_handover.as_deref(),
            )),
            Ordering::Relaxed,
        );
        // FR-135 §7.1 — and the next session opens under the owner's lists.
        *self.media_keys.write().unwrap_or_else(|p| p.into_inner()) = MediaKeys {
            legacy: cfg.rc_media_legacy.clone(),
            canary: cfg.rc_media_canary.clone(),
        };
    }

    /// Reconcile the on-disk config against `desired`, persist, and put the
    /// live keys into force.
    ///
    /// Idempotent by construction: a desired state that already matches writes
    /// NOTHING. That matters more than it looks — delivery is
    /// reconcile-on-connect, so this runs on every single reconnect, and a
    /// version that wrote unconditionally would rewrite config.toml (and later,
    /// restart the daemon) every time a flaky link bounced.
    ///
    /// A matching FILE is not yet a matching daemon, though: until this process
    /// runs a key, the key stays in `needs_restart`, so a reconnect cannot turn
    /// a device waiting on a restart into one that reports itself converged
    /// (FR-132 P1c). The returned [`Applied`] is empty only when both match.
    ///
    /// Reloads from DISK rather than mutating the startup snapshot: another
    /// writer (the CLI, the desktop companion) may have changed the file since
    /// this process started, and clobbering their edit is not ours to do.
    ///
    /// FR-155 P3b — written inside the caller's hold of the one-row lock
    /// (`_permit`, taken before the write lock).
    pub async fn apply_under(
        &self,
        desired: &DesiredConfig,
        _permit: &crate::one_row::WritePermit,
    ) -> Result<Applied, String> {
        self.reconcile(desired, true)
            .await
            .map(|applied| applied.unwrap_or_default())
    }

    /// FR-155 P3b (W13) — [`Self::apply_under`] while another run holds the
    /// one-row lock: the push answered as it is when it writes nothing (the
    /// file already matches; a live flag may still move), and `None`, with
    /// nothing written and no flag moved, when it would write.
    pub async fn apply_if_no_write(
        &self,
        desired: &DesiredConfig,
    ) -> Result<Option<Applied>, String> {
        self.reconcile(desired, false).await
    }

    /// The tests' [`Self::apply_under`], with a permit of no lock.
    #[cfg(test)]
    pub async fn apply(&self, desired: &DesiredConfig) -> Result<Applied, String> {
        let permit = crate::one_row::write::Gate::off()
            .try_take()
            .map_err(|_| "a gate that is off is never held".to_string())?;
        self.apply_under(desired, &permit).await
    }

    /// The pushed document on the file: `None` when `may_write` is false
    /// and the push would write.
    async fn reconcile(
        &self,
        desired: &DesiredConfig,
        may_write: bool,
    ) -> Result<Option<Applied>, String> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        let desired = desired.clone();
        let exec_flag = self.exec_enabled.clone();
        let media_keys = self.media_keys.clone();
        let running = self.running.clone();

        tokio::task::spawn_blocking(move || {
            let loaded = if may_write {
                crate::config::load(&path)
            } else {
                crate::config::load_without_writing(&path)
            };
            let mut cfg = loaded.map_err(|e| format!("loading config: {e:#}"))?;
            let mut applied = Applied::default();

            if let Some(want) = desired.exec_enabled
                && cfg.exec_enabled != want
            {
                cfg.exec_enabled = want;
                applied.live.push("exec_enabled");
            }
            if let Some(want) = desired.ssh_enabled
                && cfg.ssh_enabled != want
            {
                cfg.ssh_enabled = want;
                applied.needs_restart.push("ssh_enabled");
            }
            if let Some(want) = desired.ssh_authorized_keys.as_ref()
                && &cfg.ssh_authorized_keys != want
            {
                cfg.ssh_authorized_keys = want.clone();
                applied.needs_restart.push("ssh_authorized_keys");
            }
            if let Some(want) = desired.ssh_account_mode.as_ref()
                && cfg.ssh_account_mode.as_ref() != Some(want)
            {
                cfg.ssh_account_mode = Some(want.clone());
                applied.needs_restart.push("ssh_account_mode");
            }
            if let Some(want) = desired.ssh_port
                && cfg.ssh_port != Some(want)
            {
                cfg.ssh_port = Some(want);
                applied.needs_restart.push("ssh_port");
            }
            // FR-77 P3 — the cell denylist. A blank push clears the key back
            // to the built-in list; `none` denies nothing. Read once per
            // process by the probe child, hence `needs_restart`.
            if let Some(want) = desired.encoder_cells_deny.as_deref() {
                let next = Some(want.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if cfg.encoder_cells_deny != next {
                    cfg.encoder_cells_deny = next;
                    applied.needs_restart.push("encoder_cells_deny");
                }
            }
            // FR-119 P2b — the frame-rate denylist, the same shape: a blank
            // push clears it (deny nothing). It reaches the pump through the
            // config fallbacks, registered once per process, hence
            // `needs_restart`.
            if let Some(want) = desired.fps_deny.as_deref() {
                let next = Some(want.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if cfg.fps_deny != next {
                    cfg.fps_deny = next;
                    applied.needs_restart.push("fps_deny");
                }
            }
            // FR-130 P1b — the colour-description switch, a tribool pushed as
            // a word: `off` / `on` set it, a blank push clears it back to the
            // built-in default (on). It reaches the encoders through the
            // config fallbacks, registered once per process, hence
            // `needs_restart`. A word this build cannot read leaves the key
            // as it is and never fails the keys beside it; the server
            // refuses such a word, so only another server could send one.
            if let Some(want) = desired.color_description.as_deref() {
                match roomler_ai_remote_control::models::parse_pushed_tribool(want) {
                    Ok(next) => {
                        if cfg.color_description != next {
                            cfg.color_description = next;
                            applied.needs_restart.push("color_description");
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "rc:agent.config — color_description left as it is"
                    ),
                }
            }
            // FR-132 P1 — the GPU-input denylist, FR-118's kill switch, the
            // shape of the two above: a blank push clears it (deny nothing),
            // `none` denies nothing, and an entry the gate cannot read denies
            // nothing either (`cells::parse_denylist` keeps it, `is_denied`
            // never matches it). The probe reads it once per process and the
            // encoders through the config fallbacks, registered once per
            // process, hence `needs_restart`.
            if let Some(want) = desired.zero_copy_deny.as_deref() {
                let next = Some(want.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if cfg.zero_copy_deny != next {
                    cfg.zero_copy_deny = next;
                    applied.needs_restart.push("zero_copy_deny");
                }
            }
            // FR-135 §7.1 — `rc_media_legacy`, LIVE: each session's open reads
            // it, so the next session runs the pushed value and no restart is
            // owed. Blank clears the device's key; `none` keeps it managed with
            // no entries. A name this build does not know stays in the file,
            // read as nothing, so a newer phase's push survives an older agent.
            if let Some(want) = desired.rc_media_legacy.as_deref() {
                let next = Some(want.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if cfg.rc_media_legacy != next {
                    cfg.rc_media_legacy = next;
                    applied.live.push("rc_media_legacy");
                }
            }

            applied.wrote = !applied.live.is_empty() || !applied.needs_restart.is_empty();
            if applied.wrote && !may_write {
                // Nothing written, and no live flag moved for a file that
                // does not say so yet.
                return Ok(None);
            }
            if applied.wrote {
                crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
            }
            // AFTER the durable write, never before: a live flag that is on
            // while the file says off would survive a crash as a device
            // running exec that its own config denies. And whenever the
            // document manages the key, not only on a change: a file edited by
            // hand already matches, and the gate would stay on what this
            // process started with while the report read `noop`. A gate that
            // moves is always in `live`, so the report and the log say it did.
            if let Some(want) = desired.exec_enabled
                && exec_flag.swap(want, Ordering::Relaxed) != want
                && !applied.live.contains(&"exec_enabled")
            {
                applied.live.push("exec_enabled");
            }
            // FR-135 §7.1 — the same rule for the media paths: after the
            // write, and whenever the document manages the key, so a file
            // edited by hand to match still moves the sessions to come.
            if desired.rc_media_legacy.is_some() {
                let mut keys = media_keys.write().unwrap_or_else(|p| p.into_inner());
                if keys.legacy != cfg.rc_media_legacy {
                    keys.legacy = cfg.rc_media_legacy.clone();
                    if !applied.live.contains(&"rc_media_legacy") {
                        applied.live.push("rc_media_legacy");
                    }
                }
            }
            // FR-132 P1c — the lists above say what changed in the FILE, and
            // the report means what this process does not run yet. On a later
            // frame nothing changes, and the report used to go out as `noop`,
            // which reads `applied` while the daemon still runs the old value;
            // a pod roll did that to every such device at once. A key written
            // back to the value this process runs is the other way round: it
            // changed, and nothing is waiting on it.
            if let Some(running) = running.as_deref() {
                applied.needs_restart = running.waiting_on_restart(&desired, &cfg);
            }
            Ok(Some(applied))
        })
        .await
        .unwrap_or_else(|e| Err(format!("config apply task join: {e}")))
    }

    /// FR-40 — persist a freshly minted overlay key for ONE enrollment and
    /// bump its epoch, under the daemon-wide write lock, through the same
    /// atomic `config::save` as everything else (fsync + `.prev` + 0600/ACL).
    ///
    /// `is_primary` selects the config's scalar identity; otherwise the
    /// `[[orgs]]` entry whose `tenant_id` matches. Returns the new epoch.
    /// The caller adopts the key in memory ONLY after this succeeds — a key
    /// that is not written down would be lost at the next restart, and the
    /// device would come back as the identity it just retired.
    ///
    /// FR-155 P3b — inside the caller's hold of the one-row lock (`_permit`).
    pub async fn rotate_overlay_key(
        &self,
        _permit: &crate::one_row::WritePermit,
        is_primary: bool,
        tenant_id: &str,
        new_secret: String,
    ) -> Result<u32, String> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        let tenant_id = tenant_id.to_string();

        tokio::task::spawn_blocking(move || {
            let mut cfg =
                crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
            let epoch = if is_primary {
                cfg.overlay_wg_secret_key = Some(new_secret);
                cfg.overlay_wg_key_epoch = cfg.overlay_wg_key_epoch.wrapping_add(1);
                cfg.overlay_wg_key_epoch
            } else {
                let org = cfg
                    .orgs
                    .iter_mut()
                    .find(|o| o.tenant_id == tenant_id)
                    .ok_or_else(|| format!("no [[orgs]] entry for tenant {tenant_id}"))?;
                org.overlay_wg_secret_key = Some(new_secret);
                org.overlay_wg_key_epoch = org.overlay_wg_key_epoch.wrapping_add(1);
                org.overlay_wg_key_epoch
            };
            crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
            Ok(epoch)
        })
        .await
        .unwrap_or_else(|e| Err(format!("key rotation task join: {e}")))
    }

    /// FR-103 — save a renewed agent token for ONE enrollment, under the
    /// daemon-wide write lock, through the same atomic `config::save` as
    /// [`Self::rotate_overlay_key`].
    ///
    /// The enrollment is found by its identity, `(server_url, tenant_id)`, in
    /// the scalar primary or an `[[orgs]]` entry, wherever it is NOW: an
    /// `org promote` since this process started moves it between the two.
    ///
    /// The write is a compare-and-swap on the token that was renewed. A file
    /// that already holds a DIFFERENT token for this device was re-enrolled
    /// while the renewal was in flight, and that newer token wins
    /// ([`TokenWrite::Superseded`]). A file naming ANOTHER device for this
    /// enrollment is refused with nothing written: the renewed token belongs
    /// to this one, and saving it there would pair one device's token with
    /// another's id.
    ///
    /// FR-155 P3b — inside the caller's hold of the one-row lock (`_permit`).
    pub async fn persist_agent_token(
        &self,
        _permit: &crate::one_row::WritePermit,
        server_url: &str,
        tenant_id: &str,
        agent_id: &str,
        renewed_from: &str,
        new_token: String,
    ) -> Result<TokenWrite, String> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        let (server_url, tenant_id) = (server_url.to_string(), tenant_id.to_string());
        let (agent_id, renewed_from) = (agent_id.to_string(), renewed_from.to_string());

        tokio::task::spawn_blocking(move || {
            let mut cfg =
                crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
            let (token, stored_id) = if cfg.is_primary_identity(&server_url, &tenant_id) {
                (&mut cfg.agent_token, &cfg.agent_id)
            } else {
                let org = cfg
                    .find_org_by_identity_mut(&server_url, &tenant_id)
                    .ok_or_else(|| format!("no enrollment for tenant {tenant_id} in the config"))?;
                (&mut org.agent_token, &org.agent_id)
            };
            if *stored_id != agent_id {
                return Err(format!(
                    "the config now holds another device ({stored_id}) for tenant {tenant_id}"
                ));
            }
            if *token != renewed_from {
                return Ok(TokenWrite::Superseded(token.clone()));
            }
            *token = new_token;
            crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
            Ok(TokenWrite::Saved)
        })
        .await
        .unwrap_or_else(|e| Err(format!("token save task join: {e}")))
    }

    /// FR-103 — the agent token the config file holds for this device's
    /// enrollment, found as [`Self::persist_agent_token`] finds it. `None`
    /// when neither the file nor its last good copy can be read, or when the
    /// one read has no such enrollment or now names another device for it.
    /// FR-155 P3b — read without writing: a file that does not load is
    /// answered from its last good copy and is not put back.
    ///
    /// Read under the write lock so it never sees a save half-applied.
    pub async fn stored_agent_token(
        &self,
        server_url: &str,
        tenant_id: &str,
        agent_id: &str,
    ) -> Option<String> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        let (server_url, tenant_id) = (server_url.to_string(), tenant_id.to_string());
        let agent_id = agent_id.to_string();

        tokio::task::spawn_blocking(move || {
            // FR-155 P3b — a read writes nothing.
            let mut cfg = match crate::config::load_without_writing(&path) {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!(error = %format!("{e:#}"), "token: config unreadable");
                    return None;
                }
            };
            let (token, stored_id) = if cfg.is_primary_identity(&server_url, &tenant_id) {
                (cfg.agent_token, cfg.agent_id)
            } else {
                let org = cfg.find_org_by_identity_mut(&server_url, &tenant_id)?;
                (std::mem::take(&mut org.agent_token), org.agent_id.clone())
            };
            (stored_id == agent_id).then_some(token)
        })
        .await
        .ok()
        .flatten()
    }

    /// FR-155 P3-2 — the agent token the config file holds for the
    /// `[[orgs]]` entry `label`, where that entry is the enrollment of
    /// `(server_url, tenant_id)` and of device `agent_id`. `Ok(None)` when the
    /// file holds no such entry: another label, another identity or another
    /// device. `Err` when the file cannot be read.
    ///
    /// Read under the write lock so it never sees a save half-applied.
    pub async fn held_agent_token(
        &self,
        label: &str,
        server_url: &str,
        tenant_id: &str,
        agent_id: &str,
    ) -> Result<Option<String>, String> {
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        let (label, server_url) = (label.to_string(), server_url.to_string());
        let (tenant_id, agent_id) = (tenant_id.to_string(), agent_id.to_string());

        tokio::task::spawn_blocking(move || {
            // FR-155 P3b — a read writes nothing.
            let cfg = crate::config::load_without_writing(&path)
                .map_err(|e| format!("loading config: {e:#}"))?;
            Ok(cfg
                .find_org(&label)
                .filter(|o| {
                    o.server_url == server_url && o.tenant_id == tenant_id && o.agent_id == agent_id
                })
                .map(|o| o.agent_token.clone()))
        })
        .await
        .unwrap_or_else(|e| Err(format!("token read task join: {e}")))
    }

    /// FR-155 P3-2 — save `new_token`, the next generation's token of the
    /// enrollment `(server_url, tenant_id)` of device `agent_id`, wherever
    /// the file holds it now (as [`Self::persist_agent_token`] finds it),
    /// under the same write lock and the same atomic `config::save`.
    ///
    /// Generations are compared, never bytes: a file that already holds a
    /// token of this generation or a later one keeps it, and that token is
    /// returned ([`Saved::Kept`]). A renewal saved meanwhile changed the
    /// file's bytes at the earlier generation, so it is written over. A file
    /// with no such enrollment, or one of another device, writes nothing
    /// ([`Saved::NotHeld`]).
    ///
    /// The re-key saves only under the one-row lock: `_permit` is the proof
    /// that this process holds it ([`crate::one_row::WritePermit`]).
    ///
    /// [`Saved::Kept`]: crate::credential_rotation::Saved::Kept
    /// [`Saved::NotHeld`]: crate::credential_rotation::Saved::NotHeld
    pub async fn persist_rotated_token(
        &self,
        _permit: &crate::one_row::WritePermit,
        server_url: &str,
        tenant_id: &str,
        agent_id: &str,
        new_token: String,
    ) -> Result<crate::credential_rotation::Saved, String> {
        use crate::credential_rotation::Saved;
        let _guard = self.lock.lock().await;
        let path = self.path.clone();
        let (server_url, tenant_id) = (server_url.to_string(), tenant_id.to_string());
        let agent_id = agent_id.to_string();

        tokio::task::spawn_blocking(move || {
            let mut cfg =
                crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
            let (token, stored_id) = if cfg.is_primary_identity(&server_url, &tenant_id) {
                (&mut cfg.agent_token, &cfg.agent_id)
            } else {
                match cfg.find_org_by_identity_mut(&server_url, &tenant_id) {
                    Some(org) => (&mut org.agent_token, &org.agent_id),
                    None => return Ok(Saved::NotHeld),
                }
            };
            if *stored_id != agent_id {
                return Ok(Saved::NotHeld);
            }
            let held = crate::jwt_introspect::generation(token);
            let new = crate::jwt_introspect::generation(&new_token);
            if let (Some(held), Some(new)) = (held, new)
                && held >= new
            {
                return Ok(Saved::Kept(token.clone()));
            }
            *token = new_token;
            crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
            Ok(Saved::Saved)
        })
        .await
        .unwrap_or_else(|e| Err(format!("token save task join: {e}")))
    }
}

/// FR-155 P3b (W13) — a push kept while another run holds the one-row lock.
pub(crate) struct ParkedPush {
    pub(crate) revision: u64,
    pub(crate) desired: DesiredConfig,
    /// The connection to answer on; closed, the push is dropped.
    pub(crate) outbound: tokio::sync::mpsc::Sender<roomler_ai_remote_control::signaling::ClientMsg>,
}

/// FR-155 P3b (W13) — the newest parked push, and whether a task waits for
/// the lock on its behalf.
#[derive(Default)]
pub(crate) struct ParkedPushes {
    pub(crate) newest: Option<ParkedPush>,
    pub(crate) waiter: bool,
}

/// FR-103 — what [`RemoteConfigServices::persist_agent_token`] did.
#[derive(PartialEq, Eq)]
pub enum TokenWrite {
    /// The renewed token is on disk.
    Saved,
    /// The file already held this newer token for the device; nothing was
    /// written.
    Superseded(String),
}

/// Hand-written so that logging an outcome can never print a token.
impl std::fmt::Debug for TokenWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Saved => f.write_str("Saved"),
            Self::Superseded(_) => f.write_str("Superseded(<redacted>)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A permit of no lock, for the writers' cells that are not about it.
    fn no_lock() -> crate::one_row::WritePermit {
        crate::one_row::write::Gate::off()
            .try_take()
            .expect("a gate that is off is never held")
    }

    fn svc(exec: bool) -> RemoteConfigServices {
        svc_with(exec, true)
    }

    fn svc_with(exec: bool, opted_in: bool) -> RemoteConfigServices {
        RemoteConfigServices::new(
            PathBuf::from("unused-in-this-test.toml"),
            Arc::new(tokio::sync::Mutex::new(())),
            exec,
            opted_in,
        )
    }

    /// FR-52 — a compromised server can put anything it likes in a frame, so
    /// what stops an `external_*` key is THIS side: the frame's type cannot hold
    /// one. The raw frame goes through the real decode and the real `apply`. The
    /// key beside them lands, so a frame that was dropped whole cannot pass, and
    /// gate 3 and every other `external_*` value stay as the owner left them.
    #[tokio::test]
    async fn a_pushed_external_key_never_reaches_the_device() {
        let dir = std::env::temp_dir().join(format!("fr52-push-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );
        let frame = r#"{"t":"rc:agent.config","revision":9,"desired":{
            "fps_deny":"hevc_qsv:120",
            "external_access_enabled":true,
            "external_access_setup":"fr52-pushed-marker",
            "external_access_verifier":"fr52-pushed-marker",
            "external_consent_mode":"auto",
            "external_max_permissions":"VIEW | INPUT | FILES",
            "external_added_next_year":true
        }}"#;
        let roomler_ai_remote_control::signaling::ServerMsg::ConfigPush { desired, .. } =
            serde_json::from_str(frame).expect("an unknown key must not fail the frame")
        else {
            panic!("the frame decoded as something else");
        };
        let applied = svc.apply(&desired).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["fps_deny"]);
        assert!(applied.live.is_empty());

        let cfg = crate::config::load(&path).unwrap();
        assert_eq!(cfg.fps_deny.as_deref(), Some("hevc_qsv:120"));
        assert!(!cfg.external_access_enabled, "gate 3 is the owner's");
        assert_eq!(cfg.external_access_setup, None);
        assert_eq!(cfg.external_access_verifier, None);
        assert_eq!(cfg.external_consent_mode, None);
        assert_eq!(cfg.external_max_permissions, None);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("fr52-pushed-marker"), "{raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-119 P2b — a pushed frame-rate denylist is written and reported as
    /// needing a restart; the same push again changes nothing; a blank push
    /// clears it.
    #[tokio::test]
    async fn a_pushed_frame_rate_denylist_is_written_and_a_blank_clears_it() {
        let dir = std::env::temp_dir().join(format!("fr119-fps-deny-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );
        let push = |v: &str| DesiredConfig {
            fps_deny: Some(v.to_string()),
            ..Default::default()
        };
        let applied = svc.apply(&push(" hevc_qsv:120 ")).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["fps_deny"]);
        let back = crate::config::load(&path).unwrap();
        assert_eq!(back.fps_deny.as_deref(), Some("hevc_qsv:120"));
        assert!(svc.apply(&push("hevc_qsv:120")).await.unwrap().is_noop());
        svc.apply(&push("")).await.unwrap();
        assert_eq!(crate::config::load(&path).unwrap().fps_deny, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-130 P1b — a pushed `color_description` is written and reported as
    /// needing a restart, and the same push again changes nothing. Leaving
    /// the key unmanaged keeps what the device has (it is not a revert); a
    /// blank push is the revert, back to the built-in default; a word this
    /// build cannot read leaves the key as it is and does not stop a key
    /// beside it.
    #[tokio::test]
    async fn a_pushed_colour_description_is_written_and_a_blank_clears_it() {
        let dir = std::env::temp_dir().join(format!("fr130-color-desc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );
        let push = |v: &str| DesiredConfig {
            color_description: Some(v.to_string()),
            ..Default::default()
        };
        let on_disk = || crate::config::load(&path).unwrap().color_description;
        assert_eq!(on_disk(), None, "the fixture leaves the key unset");

        let applied = svc.apply(&push("off")).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["color_description"]);
        assert!(applied.live.is_empty(), "read once per process: never live");
        assert_eq!(on_disk(), Some(false));
        assert!(svc.apply(&push("off")).await.unwrap().is_noop());

        // Not managed: the device keeps its `off`.
        assert!(
            svc.apply(&DesiredConfig::default())
                .await
                .unwrap()
                .is_noop()
        );
        assert_eq!(on_disk(), Some(false), "unmanaged is not a revert");

        // A word it cannot read: the key stays, and the key beside it lands.
        let mixed = DesiredConfig {
            color_description: Some("maybe".into()),
            fps_deny: Some("hevc_qsv:120".into()),
            ..Default::default()
        };
        assert_eq!(
            svc.apply(&mixed).await.unwrap().needs_restart,
            vec!["fps_deny"]
        );
        assert_eq!(on_disk(), Some(false), "never guessed");

        let applied = svc.apply(&push("on")).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["color_description"]);
        assert_eq!(on_disk(), Some(true));

        // The revert: cleared, so the built-in default (on) decides again.
        let applied = svc.apply(&push("")).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["color_description"]);
        assert_eq!(on_disk(), None);
        assert!(svc.apply(&push("")).await.unwrap().is_noop());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-135 §7.1 — a pushed `rc_media_legacy` is LIVE: written, in force for
    /// the next session with no restart, and reported under `live`, never
    /// `needs_restart`, even on a daemon that knows what it started on. The same
    /// push again changes nothing, `none` keeps the key managed with no entries,
    /// and a blank push clears it.
    #[tokio::test]
    async fn a_pushed_media_legacy_list_is_live_for_the_next_session_and_a_blank_clears_it() {
        use crate::media_paths::MediaPath;
        let dir = std::env::temp_dir().join(format!("fr135-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let started = crate::config::test_fixture();
        crate::config::save(&path, &started).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        )
        .running_on(&started);
        svc.adopt_local(&started);
        let push = |v: &str| DesiredConfig {
            rc_media_legacy: Some(v.to_string()),
            ..Default::default()
        };
        let on_disk = || crate::config::load(&path).unwrap().rc_media_legacy;
        assert!(
            svc.media_paths().is_new(MediaPath::MediaPlan),
            "the default"
        );

        let applied = svc.apply(&push(" media_plan, later_phase ")).await.unwrap();
        assert_eq!(applied.live, vec!["rc_media_legacy"]);
        assert!(applied.needs_restart.is_empty(), "{applied:?}");
        assert_eq!(on_disk().as_deref(), Some("media_plan, later_phase"));
        let next = svc.media_paths();
        assert!(
            !next.is_new(MediaPath::MediaPlan),
            "the next session's plan is off"
        );
        assert_eq!(next.legacy_wire(), vec!["media_plan"]);
        assert!(
            svc.apply(&push("media_plan, later_phase"))
                .await
                .unwrap()
                .is_noop()
        );

        let applied = svc.apply(&push("none")).await.unwrap();
        assert_eq!(applied.live, vec!["rc_media_legacy"]);
        assert_eq!(on_disk().as_deref(), Some("none"), "managed, no entries");
        assert!(svc.media_paths().is_new(MediaPath::MediaPlan));

        svc.apply(&push("media_plan")).await.unwrap();
        let applied = svc.apply(&push("")).await.unwrap();
        assert_eq!(applied.live, vec!["rc_media_legacy"]);
        assert_eq!(on_disk(), None, "a blank push clears the device's key");
        assert!(svc.media_paths().is_new(MediaPath::MediaPlan));
        assert!(svc.apply(&push("")).await.unwrap().is_noop());

        // A file edited to match by hand still moves the sessions to come.
        let mut cfg = crate::config::load(&path).unwrap();
        cfg.rc_media_legacy = Some("media_plan".into());
        crate::config::save(&path, &cfg).unwrap();
        assert!(
            svc.media_paths().is_new(MediaPath::MediaPlan),
            "not seen yet"
        );
        let applied = svc.apply(&push("media_plan")).await.unwrap();
        assert_eq!(applied.live, vec!["rc_media_legacy"], "the holder moved");
        assert!(!svc.media_paths().is_new(MediaPath::MediaPlan));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-135 §7.1 — the owner's own lists are in force from their save, as
    /// `exec_enabled` is: `adopt_local` seeds both keys, the local-only canary
    /// included, and legacy still beats it.
    #[test]
    fn adopt_local_puts_both_media_lists_in_force() {
        use crate::media_paths::MediaPath;
        let svc = RemoteConfigServices::new(
            std::env::temp_dir().join("fr135-adopt-unused.toml"),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            false,
        );
        let mut cfg = crate::config::test_fixture();
        cfg.rc_media_legacy = Some("media_plan".into());
        cfg.rc_media_canary = Some("media_plan,encode_stage".into());
        svc.adopt_local(&cfg);
        let s = svc.media_paths();
        assert!(!s.is_new(MediaPath::MediaPlan), "legacy beats canary");
        assert_eq!(
            s.refused_wire(),
            vec!["media_plan:legacy", "encode_stage:not_built"]
        );
        cfg.rc_media_legacy = None;
        cfg.rc_media_canary = None;
        svc.adopt_local(&cfg);
        assert_eq!(svc.media_paths(), crate::media_paths::MediaPaths::default());
    }

    /// FR-22 Part 5 — the device's say on the hand-over is in force from the
    /// owner's save, in both directions, and unset is `shadow`.
    #[test]
    fn adopt_local_puts_the_hand_over_level_in_force() {
        use roomler_ai_remote_control::handover::Level;
        let svc = RemoteConfigServices::new(
            std::env::temp_dir().join("fr22-adopt-unused.toml"),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            false,
        );
        assert_eq!(svc.control_ws_handover(), Level::Shadow, "before any seed");
        let mut cfg = crate::config::test_fixture();
        cfg.control_ws_handover = Some("off".into());
        svc.adopt_local(&cfg);
        assert_eq!(svc.control_ws_handover(), Level::Off);
        cfg.control_ws_handover = None;
        svc.adopt_local(&cfg);
        assert_eq!(svc.control_ws_handover(), Level::Shadow);
        // Every level survives the atomic.
        for level in Level::ALL {
            svc.control_ws_handover
                .store(handover_bits(level), Ordering::Relaxed);
            assert_eq!(svc.control_ws_handover(), level);
        }
    }

    /// FR-135 §7.1, the review's bug on a supervised Mac: a push to the root's
    /// row reaches the daemon's holder, while the GUI worker builds the peer
    /// from its own file. So a delegated session carries the daemon's entries
    /// (`media_legacy_for_delegate`), and the worker adds them to its own
    /// (`media_paths_with`). Adding them only ever sends a path back: a
    /// worker's own canary loses to them, and nothing in them turns code on.
    #[test]
    fn a_delegated_session_carries_the_daemons_legacy_entries_to_the_worker() {
        use crate::media_paths::MediaPath;
        let new_svc = || {
            RemoteConfigServices::new(
                std::env::temp_dir().join("fr135-delegate-unused.toml"),
                Arc::new(tokio::sync::Mutex::new(())),
                false,
                false,
            )
        };
        let daemon = new_svc();
        let worker = new_svc();
        assert_eq!(daemon.media_legacy_for_delegate(), None, "nothing to carry");

        let mut root_cfg = crate::config::test_fixture();
        root_cfg.rc_media_legacy = Some("media_plan, later_phase".into());
        daemon.adopt_local(&root_cfg);
        assert_eq!(
            daemon.media_legacy_for_delegate().as_deref(),
            Some("media_plan"),
            "by name, the names this build knows"
        );

        // The worker's own file is the person's, and says nothing.
        assert!(worker.media_paths().is_new(MediaPath::MediaPlan));
        let carried = daemon.media_legacy_for_delegate();
        let s = worker.media_paths_with(carried.as_deref());
        assert!(
            !s.is_new(MediaPath::MediaPlan),
            "the root's push reaches the session"
        );

        // Its own canary for the same path loses to the daemon's legacy.
        let mut person_cfg = crate::config::test_fixture();
        person_cfg.rc_media_canary = Some("media_plan".into());
        worker.adopt_local(&person_cfg);
        let s = worker.media_paths_with(carried.as_deref());
        assert!(!s.is_new(MediaPath::MediaPlan));
        assert_eq!(s.refused_wire(), vec!["media_plan:legacy"]);

        // And a frame that carries nothing (an older daemon) changes nothing.
        assert_eq!(worker.media_paths_with(None), worker.media_paths());
    }

    /// FR-132 P1 — a pushed GPU-input denylist is written and reported as
    /// needing a restart, the same push again changes nothing, an unmanaged
    /// key is left alone, and a blank push clears it. And it reaches the gate:
    /// the restarted daemon's config fallbacks carry it as
    /// `ROOMLERD_ZERO_COPY_DENY`, which parses to the exact `name:gpu` entry
    /// `gpu_hint::is_denied` matches — the step AC2's field read takes after
    /// the restart (`input_reason=denied`).
    #[tokio::test]
    async fn a_pushed_gpu_input_denylist_is_written_reaches_the_gate_and_a_blank_clears_it() {
        let dir = std::env::temp_dir().join(format!("fr132-zc-deny-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );
        let push = |v: &str| DesiredConfig {
            zero_copy_deny: Some(v.to_string()),
            ..Default::default()
        };
        let on_disk = || crate::config::load(&path).unwrap().zero_copy_deny;
        assert_eq!(on_disk(), None, "the fixture denies nothing");

        let applied = svc
            .apply(&push(" hevc_qsv:gpu, av1_nvenc:gpu "))
            .await
            .unwrap();
        assert_eq!(applied.needs_restart, vec!["zero_copy_deny"]);
        assert!(applied.live.is_empty(), "read once per process: never live");
        assert_eq!(on_disk().as_deref(), Some("hevc_qsv:gpu, av1_nvenc:gpu"));
        assert!(
            svc.apply(&push("hevc_qsv:gpu, av1_nvenc:gpu"))
                .await
                .unwrap()
                .is_noop()
        );

        // What the next process reads: the fallback, then the gate's parse.
        let restarted = crate::config::load(&path).unwrap();
        let fallbacks = crate::config::env_fallbacks(&restarted);
        let raw = fallbacks
            .get("ZERO_COPY_DENY")
            .expect("the pushed denylist rides the config fallbacks");
        let deny = crate::encode::cells::parse_denylist(raw);
        assert!(deny.iter().any(|d| d == "hevc_qsv:gpu"), "{deny:?}");
        assert!(deny.iter().any(|d| d == "av1_nvenc:gpu"), "{deny:?}");
        #[cfg(feature = "ffmpeg-encoder")]
        {
            use crate::encode::ffmpeg::gpu_hint::is_denied;
            assert!(is_denied(&deny, "hevc_qsv") && is_denied(&deny, "av1_nvenc"));
            assert!(!is_denied(&deny, "h264_qsv"), "only the named cells");
        }

        // Not managed: the device keeps its list.
        assert!(
            svc.apply(&DesiredConfig::default())
                .await
                .unwrap()
                .is_noop()
        );
        assert_eq!(on_disk().as_deref(), Some("hevc_qsv:gpu, av1_nvenc:gpu"));

        // `none` is stored as written (the gate reads it as deny nothing)...
        let applied = svc.apply(&push("none")).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["zero_copy_deny"]);
        assert_eq!(on_disk().as_deref(), Some("none"));
        assert!(crate::encode::cells::parse_denylist("none").is_empty());

        // ...and a blank clears the key.
        let applied = svc.apply(&push("  ")).await.unwrap();
        assert_eq!(applied.needs_restart, vec!["zero_copy_deny"]);
        assert_eq!(on_disk(), None);
        assert!(svc.apply(&push("")).await.unwrap().is_noop());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-132 P1c — `needs_restart` says the daemon is not on the value, and a
    /// reconnect does not change that. The document is re-delivered on every
    /// connect, the file already matches, and this used to read as nothing to
    /// do: the row went from `needs_restart` to `applied` while the daemon
    /// still ran the old value. For a kill switch that is the wrong way to be
    /// wrong, and a pod roll did it to every such device at once.
    #[tokio::test]
    async fn a_pushed_key_waits_for_a_restart_across_reconnects() {
        let dir = std::env::temp_dir().join(format!("fr132-p1c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let started = crate::config::test_fixture();
        crate::config::save(&path, &started).unwrap();
        let process = |cfg: &crate::config::AgentConfig| {
            RemoteConfigServices::new(
                path.clone(),
                Arc::new(tokio::sync::Mutex::new(())),
                false,
                true,
            )
            .running_on(cfg)
        };
        let svc = process(&started);
        let deny = DesiredConfig {
            zero_copy_deny: Some("hevc_qsv:gpu".to_string()),
            ..Default::default()
        };

        let delivered = svc.apply(&deny).await.unwrap();
        assert_eq!(delivered.needs_restart, vec!["zero_copy_deny"]);
        let written = std::fs::read(&path).unwrap();

        // A reconnect: the same document to the same process.
        let reconnect = svc.apply(&deny).await.unwrap();
        assert_eq!(
            reconnect.needs_restart,
            vec!["zero_copy_deny"],
            "the file matches, the daemon does not"
        );
        assert!(reconnect.live.is_empty());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            written,
            "and a reconnect still writes nothing"
        );

        // A key the document stopped managing is not this report's to raise.
        assert!(
            svc.apply(&DesiredConfig::default())
                .await
                .unwrap()
                .is_noop()
        );

        // The restart: a process that loaded the file.
        let restarted = process(&crate::config::load(&path).unwrap());
        assert!(
            restarted.apply(&deny).await.unwrap().is_noop(),
            "in force now, so nothing is waiting"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every key `apply` calls `needs_restart` is one this process tracks, in
    /// the order `apply` lists them, so the first report and a reconnect's
    /// read the same. `exec_enabled` is live: once in force it is not waiting.
    #[tokio::test]
    async fn every_read_once_key_waits_and_a_live_key_does_not() {
        let dir = std::env::temp_dir().join(format!("fr132-p1c-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let started = crate::config::test_fixture();
        crate::config::save(&path, &started).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            started.exec_enabled,
            true,
        )
        .running_on(&started);
        let desired = DesiredConfig {
            exec_enabled: Some(!started.exec_enabled),
            ssh_enabled: Some(!started.ssh_enabled),
            ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA test".to_string()]),
            ssh_account_mode: Some("console_user".to_string()),
            ssh_port: Some(2222),
            encoder_cells_deny: Some("hevc_qsv:yuv444".to_string()),
            fps_deny: Some("hevc_qsv:120".to_string()),
            color_description: Some("off".to_string()),
            zero_copy_deny: Some("hevc_qsv:gpu".to_string()),
            ..Default::default()
        };
        let every_key = vec![
            "ssh_enabled",
            "ssh_authorized_keys",
            "ssh_account_mode",
            "ssh_port",
            "encoder_cells_deny",
            "fps_deny",
            "color_description",
            "zero_copy_deny",
        ];

        let first = svc.apply(&desired).await.unwrap();
        assert_eq!(first.needs_restart, every_key);
        assert_eq!(first.live, vec!["exec_enabled"]);

        let reconnect = svc.apply(&desired).await.unwrap();
        assert_eq!(reconnect.needs_restart, every_key);
        assert!(reconnect.live.is_empty(), "exec is in force, not waiting");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A deny lifted before the restart that would have applied it: the file
    /// moves back to what this process runs, so nothing is waiting and a restart
    /// would change nothing. The file did change, so it is no `noop` either, and
    /// a key still off the running value keeps its place in the list.
    #[tokio::test]
    async fn a_save_back_to_the_running_value_leaves_nothing_waiting() {
        let dir = std::env::temp_dir().join(format!("fr132-p1c-back-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut started = crate::config::test_fixture();
        started.zero_copy_deny = Some("none".to_string());
        crate::config::save(&path, &started).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        )
        .running_on(&started);
        let deny = |value: &str| DesiredConfig {
            zero_copy_deny: Some(value.to_string()),
            ..Default::default()
        };

        let denied = svc.apply(&deny("hevc_qsv:gpu")).await.unwrap();
        assert_eq!(denied.needs_restart, vec!["zero_copy_deny"]);

        let lifted = svc.apply(&deny("none")).await.unwrap();
        assert_eq!(
            lifted,
            Applied {
                wrote: true,
                ..Applied::default()
            },
            "written, and nothing waits on it"
        );
        assert!(!lifted.is_noop(), "the file changed");
        assert_eq!(
            crate::config::load(&path)
                .unwrap()
                .zero_copy_deny
                .as_deref(),
            Some("none")
        );

        // A reconnect after that: this time nothing changes at all.
        assert!(svc.apply(&deny("none")).await.unwrap().is_noop());

        // One key back on the running value, one still off it.
        let mixed = svc
            .apply(&DesiredConfig {
                zero_copy_deny: Some("none".to_string()),
                fps_deny: Some("hevc_qsv:120".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(mixed.needs_restart, vec!["fps_deny"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The live gate follows the document even when the file needs no write. A
    /// hand edit changed the file and this process still ran the old value, so
    /// a push saying the same found the file matching. Before, the report read
    /// `noop`, the row read `applied`, and the gate stayed where it was. A gate
    /// that moves is in `live` either way, because this one grants root.
    #[tokio::test]
    async fn a_push_moves_the_exec_gate_when_the_file_already_matches_and_says_so() {
        let dir = std::env::temp_dir().join(format!("fr132-p1c-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut started = crate::config::test_fixture();
        started.exec_enabled = true;
        crate::config::save(&path, &started).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            true,
            true,
        )
        .running_on(&started);

        let hand_edit = |value: bool| {
            let mut edited = started.clone();
            edited.exec_enabled = value;
            crate::config::save(&path, &edited).unwrap();
        };
        let exec = |value: bool| DesiredConfig {
            exec_enabled: Some(value),
            ..Default::default()
        };

        // Closing.
        hand_edit(false);
        assert!(svc.exec_enabled(), "a hand edit is not in force yet");
        let closed = svc.apply(&exec(false)).await.unwrap();
        assert_eq!(closed.live, vec!["exec_enabled"], "the gate moved");
        assert!(!closed.wrote, "the file already said so");
        assert!(!svc.exec_enabled());
        assert!(svc.apply(&exec(false)).await.unwrap().is_noop());

        // Opening, which is the direction a reader of the log cares about.
        hand_edit(true);
        assert!(!svc.exec_enabled());
        let opened = svc.apply(&exec(true)).await.unwrap();
        assert_eq!(opened.live, vec!["exec_enabled"], "the gate moved");
        assert!(!opened.wrote);
        assert!(svc.exec_enabled());
        assert!(svc.apply(&exec(true)).await.unwrap().is_noop());

        // A document that does not manage the key leaves the gate alone.
        hand_edit(false);
        assert!(
            svc.apply(&DesiredConfig::default())
                .await
                .unwrap()
                .is_noop()
        );
        assert!(svc.exec_enabled(), "not this document's to move");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-40 — a rotation writes ONE enrollment's key + epoch through the
    /// atomic save and leaves the other identity on disk untouched; an
    /// unknown org is refused with nothing written.
    #[tokio::test]
    async fn rotate_overlay_key_moves_one_identity_and_bumps_its_epoch() {
        let dir = std::env::temp_dir().join(format!("fr40-rotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.overlay_wg_secret_key = Some("PRIMARY-OLD".into());
        cfg.overlay_wg_key_epoch = 4;
        cfg.orgs.push(crate::config::OrgEntry {
            label: "beta".into(),
            server_url: cfg.server_url.clone(),
            ws_url: None,
            agent_token: "tok-beta".into(),
            agent_id: "aid-beta".into(),
            tenant_id: "tid-beta".into(),
            enabled: true,
            overlay_mode: crate::config::OrgOverlayMode::Off,
            overlay_wg_secret_key: Some("BETA-OLD".into()),
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        });
        crate::config::save(&path, &cfg).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );

        // A secondary org: only its entry moves.
        let epoch = svc
            .rotate_overlay_key(&no_lock(), false, "tid-beta", "BETA-NEW".into())
            .await
            .unwrap();
        assert_eq!(epoch, 1);
        let back = crate::config::load(&path).unwrap();
        assert_eq!(
            back.orgs[0].overlay_wg_secret_key.as_deref(),
            Some("BETA-NEW")
        );
        assert_eq!(back.orgs[0].overlay_wg_key_epoch, 1);
        assert_eq!(back.overlay_wg_secret_key.as_deref(), Some("PRIMARY-OLD"));
        assert_eq!(back.overlay_wg_key_epoch, 4);

        // The primary: the scalar moves, the org stays.
        let epoch = svc
            .rotate_overlay_key(&no_lock(), true, "tid-primary", "PRIMARY-NEW".into())
            .await
            .unwrap();
        assert_eq!(epoch, 5);
        let back = crate::config::load(&path).unwrap();
        assert_eq!(back.overlay_wg_secret_key.as_deref(), Some("PRIMARY-NEW"));
        assert_eq!(back.overlay_wg_key_epoch, 5);
        assert_eq!(
            back.orgs[0].overlay_wg_secret_key.as_deref(),
            Some("BETA-NEW")
        );

        // An org this device is not enrolled in: refused, nothing written.
        assert!(
            svc.rotate_overlay_key(&no_lock(), false, "tid-nope", "X".into())
                .await
                .is_err()
        );
        let back = crate::config::load(&path).unwrap();
        assert_eq!(back.overlay_wg_key_epoch, 5);
        assert_eq!(back.orgs[0].overlay_wg_key_epoch, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-155 M16 — what P3 rests on: a key order on an `[[orgs]]` entry whose
    /// overlay is off, with the secret handed in, bumps that entry's epoch by
    /// one and saves it, the overlay still off, and leaves every other
    /// identity as it was.
    #[tokio::test]
    async fn a_key_order_changes_an_overlay_off_orgs_entry() {
        let dir = std::env::temp_dir().join(format!("fr155-m16-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.overlay_wg_secret_key = Some("PRIMARY-KEY".into());
        cfg.overlay_wg_key_epoch = 2;
        for (label, epoch) in [("moved", 6), ("other", 3)] {
            cfg.orgs.push(crate::config::OrgEntry {
                label: label.into(),
                server_url: cfg.server_url.clone(),
                ws_url: None,
                agent_token: format!("tok-{label}"),
                agent_id: format!("aid-{label}"),
                tenant_id: format!("tid-{label}"),
                enabled: true,
                overlay_mode: crate::config::OrgOverlayMode::Off,
                overlay_wg_secret_key: Some(format!("{label}-KEY")),
                overlay_wg_key_epoch: epoch,
                overlay_advertised_routes: Vec::new(),
                overlay_exit_node_enabled: false,
                advertise_routes: Vec::new(),
                netstack_socks_port: None,
            });
        }
        assert!(
            !cfg.for_org(&cfg.orgs[0]).overlay_enabled,
            "the entry's overlay is off"
        );
        crate::config::save(&path, &cfg).unwrap();
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );

        let epoch = svc
            .rotate_overlay_key(&no_lock(), false, "tid-moved", "moved-NEW".into())
            .await
            .unwrap();
        assert_eq!(epoch, 7, "the epoch + 1");
        let back = crate::config::load(&path).unwrap();
        let entry = |tenant: &str| {
            back.orgs
                .iter()
                .find(|o| o.tenant_id == tenant)
                .unwrap()
                .clone()
        };
        let moved = entry("tid-moved");
        assert_eq!(moved.overlay_wg_secret_key.as_deref(), Some("moved-NEW"));
        assert_eq!(moved.overlay_wg_key_epoch, 7, "saved");
        assert_eq!(moved.overlay_mode, crate::config::OrgOverlayMode::Off);
        let other = entry("tid-other");
        assert_eq!(other.overlay_wg_secret_key.as_deref(), Some("other-KEY"));
        assert_eq!(other.overlay_wg_key_epoch, 3);
        assert_eq!(back.overlay_wg_secret_key.as_deref(), Some("PRIMARY-KEY"));
        assert_eq!(back.overlay_wg_key_epoch, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_live_flag_is_what_the_gate_reads() {
        assert!(!svc(false).exec_enabled());
        assert!(svc(true).exec_enabled());
    }

    #[test]
    fn the_opt_in_is_seeded_from_the_config_this_daemon_loaded() {
        assert!(!svc_with(false, false).remote_config_enabled());
        assert!(svc_with(false, true).remote_config_enabled());
    }

    /// The inversion this closes.
    ///
    /// `apply` (a SERVER push) puts `exec_enabled` into force immediately. If
    /// the owner's own edit only reached the file, their "off" would wait for a
    /// service restart while the control plane's "on" did not — and gate 4
    /// exists precisely so the person holding the machine has the last word.
    /// It cannot be the slower of the two.
    #[test]
    fn an_owners_local_edit_is_at_least_as_live_as_a_pushed_one() {
        let svc = svc_with(true, true);
        assert!(svc.exec_enabled());

        let mut cfg = crate::config::test_fixture();
        cfg.exec_enabled = false;
        cfg.remote_config_enabled = false;
        svc.adopt_local(&cfg);

        assert!(!svc.exec_enabled(), "the owner turned exec off; it is off");
        assert!(
            !svc.remote_config_enabled(),
            "revoking the delegation must not wait for a restart either — \
             otherwise the server keeps pushing over a decision already made"
        );
    }

    #[test]
    fn an_empty_applied_is_a_noop() {
        assert!(Applied::default().is_noop());
        assert!(
            !Applied {
                live: vec!["exec_enabled"],
                ..Default::default()
            }
            .is_noop()
        );
        assert!(
            !Applied {
                needs_restart: vec!["ssh_enabled"],
                ..Default::default()
            }
            .is_noop()
        );
    }

    /// The split is the honest part of this module: an operator has to be able
    /// to tell "in force now" from "written down, waiting for a restart".
    /// Collapsing them would let the dashboard claim SSH is on when the daemon
    /// has not re-spliced the packet path.
    #[test]
    fn live_and_restart_required_keys_stay_separate() {
        let applied = Applied {
            live: vec!["exec_enabled"],
            needs_restart: vec!["ssh_enabled"],
            wrote: true,
        };
        assert!(!applied.is_noop());
        assert!(!applied.live.contains(&"ssh_enabled"));
        assert!(!applied.needs_restart.contains(&"exec_enabled"));
    }
    /// M68, the daemon's part — the token reads (the recovery's, the re-key
    /// look's) of a file that is unreadable answer from its copy, and write
    /// neither file.
    #[tokio::test]
    async fn a_read_of_roots_file_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.orgs.push(crate::config::OrgEntry {
            label: "acme".into(),
            server_url: cfg.server_url.clone(),
            ws_url: None,
            agent_token: "acme-token".into(),
            agent_id: "aid-acme".into(),
            tenant_id: "tid-acme".into(),
            enabled: true,
            overlay_mode: crate::config::OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        });
        crate::config::save(&path, &cfg).unwrap();
        crate::config::save(&path, &cfg).unwrap();
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        let prev = crate::config::prev_path(&path);
        let (live, copy) = (std::fs::read(&path).unwrap(), std::fs::read(&prev).unwrap());
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        );

        assert_eq!(
            svc.stored_agent_token(&cfg.server_url, &cfg.tenant_id, &cfg.agent_id)
                .await,
            Some(cfg.agent_token.clone()),
            "answered from the copy, which holds the token in use"
        );
        assert_eq!(
            svc.held_agent_token("acme", &cfg.server_url, "tid-acme", "aid-acme")
                .await,
            Ok(Some("acme-token".to_string())),
            "the re-key look's read, answered from the copy"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            live,
            "the live file as it was"
        );
        assert_eq!(std::fs::read(&prev).unwrap(), copy, "the copy as it was");
    }

    /// M60, the remote config's part — each writer here takes the one-row
    /// lock before the daemon's config write lock, and lets go of it after:
    /// with the write lock held elsewhere, a writer waiting for it already
    /// holds the one-row lock.
    #[tokio::test]
    async fn the_one_row_lock_comes_before_the_config_lock() {
        use crate::one_row::write::testing::{FakeLock, gate};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = crate::config::test_fixture();
        crate::config::save(&path, &cfg).unwrap();
        let l2 = Arc::new(tokio::sync::Mutex::new(()));
        let lock = FakeLock::new();
        let svc = RemoteConfigServices::new(path.clone(), l2.clone(), false, true)
            .with_write_gate(gate(&lock));
        let push = DesiredConfig {
            exec_enabled: Some(!cfg.exec_enabled),
            ..DesiredConfig::default()
        };

        let held = l2.lock().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let svc2 = svc.clone();
        let writing = tokio::spawn(async move {
            crate::signaling::answer_config_push(&svc2, 1, &push, &tx).await;
        });
        for _ in 0..200 {
            if lock.alive.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            lock.events(),
            ["take"],
            "the one-row lock is held while the writer waits for the config lock"
        );
        drop(held);
        writing.await.unwrap();
        assert_eq!(lock.events(), ["take", "let go"], "let go after the save");
        assert_eq!(
            crate::config::load(&path).unwrap().exec_enabled,
            !cfg.exec_enabled
        );
    }
    /// M42 — the look's save inside its own hold of the one-row lock opens
    /// the lock no second time and lands: it is handed the look's permit and
    /// writes under the config write lock alone. (A second take in the same
    /// process would be refused, as a second open's `flock` is.)
    #[tokio::test]
    async fn a_save_inside_the_look_takes_no_second_lock() {
        use crate::one_row::write::testing::{FakeLock, gate};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = crate::config::test_fixture();
        crate::config::save(&path, &cfg).unwrap();
        let lock = FakeLock::new();
        let gate = gate(&lock);
        let svc = RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        )
        .with_write_gate(gate.clone());
        let looks = gate.try_take().expect("the look's take");
        let opened = lock.opens();
        let saved = svc
            .persist_rotated_token(
                &looks,
                &cfg.server_url,
                &cfg.tenant_id,
                &cfg.agent_id,
                "rotated-token-0123456789".into(),
            )
            .await;
        assert!(saved.is_ok(), "{saved:?}");
        assert_eq!(lock.opens(), opened, "no second open of the lock");
        assert_eq!(
            crate::config::load(&path).unwrap().agent_token,
            "rotated-token-0123456789"
        );
        drop(looks);
        assert_eq!(lock.events(), ["take", "let go"]);
    }
}

/// #3353 — P1c on a device whose start could not mint its SSH host key: the
/// file keeps the owner's `ssh_enabled`, and this process runs SSH off.
#[cfg(all(test, feature = "ssh-server"))]
mod failed_mint_tests {
    use super::*;

    /// A start whose mint failed, up to the crash bookkeeping's save: the
    /// config it runs on, from a file whose owner turned SSH on.
    fn a_start_whose_mint_failed(path: &PathBuf) -> crate::config::AgentConfig {
        let mut owners = crate::config::test_fixture();
        owners.ssh_enabled = true;
        owners.ssh_host_key = None;
        crate::config::save(path, &owners).unwrap();

        let mut cfg = crate::config::load(path).unwrap();
        let mut writes = crate::config::StartupWrites::after_load(path);
        let mint = crate::ssh_mint::at_start(
            &mut cfg,
            || Err(anyhow::anyhow!("no entropy")),
            |c| writes.save(c),
        );
        assert_eq!(mint, crate::ssh_mint::Mint::OffThisRun);
        crate::config::mark_run_starting(&mut cfg);
        writes.save(&cfg).unwrap();
        cfg
    }

    fn services_on(path: &std::path::Path) -> RemoteConfigServices {
        RemoteConfigServices::new(
            path.to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        )
    }

    /// AC 5, the constraint from P1c: a pushed `ssh_enabled = true` finds the
    /// owner's `true` in the file and nothing to write, and it waits on a
    /// restart, because this process runs SSH off. Reported `applied`, it
    /// would tell the dashboard SSH is on while no server runs until the
    /// daemon restarts. A reconnect reads the same.
    #[tokio::test]
    async fn after_a_failed_mint_a_pushed_ssh_enabled_waits_on_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = a_start_whose_mint_failed(&path);
        let svc = services_on(&path).running_on(&cfg);
        let push = DesiredConfig {
            ssh_enabled: Some(true),
            ..Default::default()
        };

        let applied = svc.apply(&push).await.unwrap();
        assert!(
            !applied.wrote,
            "the file already holds the owner's true, so the push writes nothing: {applied:?}"
        );
        assert_eq!(
            applied.needs_restart,
            vec!["ssh_enabled"],
            "SSH is off in this run, so the push waits on a restart: {applied:?}"
        );
        assert!(!applied.live.contains(&"ssh_enabled"));
        assert!(!applied.is_noop());

        let reconnect = svc.apply(&push).await.unwrap();
        assert_eq!(reconnect.needs_restart, vec!["ssh_enabled"]);
    }

    /// A loop started on a config reloaded from the file, as a runtime `org
    /// join` starts one, runs SSH off as the rest of this process does, and
    /// the config keeps the owner's value. A run whose mint did not fail turns
    /// nothing off.
    #[test]
    fn a_loop_on_a_reloaded_config_runs_ssh_as_this_process_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = a_start_whose_mint_failed(&path);
        let svc = services_on(&path).running_on(&cfg);

        let mut reloaded = crate::config::load(&path).unwrap();
        assert!(
            reloaded.ssh_on_this_run(),
            "the file holds the owner's true"
        );
        svc.carry_run_state(&mut reloaded);
        assert!(!reloaded.ssh_on_this_run(), "this run serves no SSH");
        assert!(reloaded.ssh_enabled, "and the owner's value stays");

        let fine = services_on(&path).running_on(&crate::config::load(&path).unwrap());
        let mut reloaded = crate::config::load(&path).unwrap();
        fine.carry_run_state(&mut reloaded);
        assert!(
            reloaded.ssh_on_this_run(),
            "a run that did not fail serves SSH"
        );
    }
}
