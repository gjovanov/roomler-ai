// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-129 B1 — `GET /api/setup/features`: the server's word on which install
//! paths this wizard may offer (B1-s, key design B.6):
//!
//! ```json
//! {"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": false,
//!  "wizard_unix_daemon": false, "wizard_pairing": false}
//! ```
//!
//! **One daemon switch per OS** (B1-s2): Linux can go live while macOS still
//! owes its field run. [`SetupFeatures::daemon_offered`] is the one place
//! this wizard picks its OS's switch: that OS's own key, OR
//! `wizard_unix_daemon`. A server from before the split sends only
//! `wizard_unix_daemon`, meaning both OSes; a split server sends it as
//! `wizard_linux_daemon && wizard_macos_daemon`, the answer every wizard
//! released before the split reads for both, so the OR never turns on an OS
//! whose own key that server left off.
//!
//! ⚠️ Anything but a JSON `true` reads as **false**: an older server's 400 or
//! 404, a 503 with the fleet module unmounted, a proxy's HTML error page, a
//! timeout, a string `"true"`. (The 400 is measured: a server older than B1-s
//! routes `/api/setup/features` to its `/api/setup/{platform}` download and
//! answers `{"error": "bad_request", "message": "unknown platform …"}`.)
//! Absent means "what the wizard could do before this
//! route existed" — the daemon on Windows only — and that is the safe
//! direction: a daemon card the server does not vouch for is the failure the
//! switch exists to prevent. The answer is never cached across runs, and it is
//! fetched again for the chosen server right before an install
//! ([`crate::orchestrator_unix`]): the role is picked before the server.
//!
//! FR-141 adds two keys about a Mac: `wizard_reinstall_guard` (P3), the one
//! switch that is on unless the server says a JSON `false`, and
//! `wizard_macos_one_row` (P2), the one-row form ([`crate::one_row_form`]),
//! a claim like the rest.

use std::time::Duration;

use serde::Serialize;
use wizard_shared::http::Bound;

use crate::role::HostOs;

/// How long one fetch may take, its connect phase as long as the whole. The
/// Welcome page waits on it before it can offer a daemon card, so it is short;
/// a server that does not answer in time offers no card, like a server that
/// answers nothing.
pub const FETCH_BOUND: Bound = Bound::new(Duration::from_secs(5), Duration::from_secs(5));

/// The route, under the server's origin.
pub const ROUTE: &str = "/api/setup/features";

/// The switches this wizard reads, each `false` unless the server said
/// `true`. Which daemon switch applies here is [`Self::daemon_offered`]'s,
/// never a field read on its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetupFeatures {
    /// `/api/pair/*` is mounted: the browser pairing may be offered.
    pub pairing: bool,
    /// The server said `"pairing": false` in so many words (AC10). Unlike a
    /// `false` in [`Self::pairing`], never an older server, a timeout or an
    /// error page, so this and only this takes the pairing card away.
    pub pairing_off: bool,
    /// B1-s2 — the released wizard installs the full daemon on Linux, and
    /// the operator has said so: the Linux daemon cards may appear.
    pub wizard_linux_daemon: bool,
    /// B1-s2 — the same for macOS.
    pub wizard_macos_daemon: bool,
    /// Both OSes at once: a server from before the split sends this key
    /// alone; a split server sends `wizard_linux_daemon &&
    /// wizard_macos_daemon` for the wizards released before it.
    pub wizard_unix_daemon: bool,
    /// FR-141 P3 — the server said `"wizard_reinstall_guard": false` in so
    /// many words: the operator turned the one-row guard off
    /// ([`crate::reinstall_guard`]). The guard is ON by default, the other
    /// way round from every switch above, so this and only this turns it
    /// off: an older server, a timeout, an error page or a string `"false"`
    /// leave it on, because a Mac it fails to guard ends up with three rows.
    pub reinstall_guard_off: bool,
    /// FR-141 P2 — the released wizard makes a new Mac ONE device row
    /// ([`crate::one_row_form`]). A claim like the daemon switches: only a
    /// JSON `true` turns it on, so an older server keeps FR-129 B2's two rows.
    pub wizard_macos_one_row: bool,
}

impl SetupFeatures {
    /// Does this server offer the daemon install from this wizard on `os`?
    /// THE per-OS rule (B1-s2), for every place that decides it: the Welcome
    /// cards and the Server page (`commands`), and the re-check before an
    /// install (`orchestrator_unix`). Linux reads `wizard_linux_daemon`,
    /// macOS `wizard_macos_daemon`, each OR `wizard_unix_daemon`, so a
    /// server from before the split still turns both on. No other OS has a
    /// switch: Windows offers its daemon cards without asking a server, and
    /// any other OS has no daemon role, so both read `false` here.
    pub fn daemon_offered(self, os: HostOs) -> bool {
        match os {
            HostOs::Linux => self.wizard_linux_daemon || self.wizard_unix_daemon,
            HostOs::Macos => self.wizard_macos_daemon || self.wizard_unix_daemon,
            HostOs::Windows | HostOs::Other => false,
        }
    }

    /// FR-141 P3 — is the one-row guard on? Yes unless the server turned it
    /// off ([`Self::reinstall_guard_off`]).
    pub fn reinstall_guard_on(self) -> bool {
        !self.reinstall_guard_off
    }

    /// FR-141 P2 — does this server offer the one-row form on `os`? A Mac's
    /// alone, and only on the server's JSON `true`. Whether it is OPEN on this
    /// Mac is [`crate::one_row_form`]'s, which reads this first.
    pub fn one_row_offered(self, os: HostOs) -> bool {
        os == HostOs::Macos && self.wizard_macos_one_row
    }

    /// The answer as the page binds it, for `os`: the per-OS rule applied
    /// here, so the page holds one boolean and no rule of its own.
    pub fn view(self, os: HostOs) -> FeaturesView {
        FeaturesView {
            pairing: self.pairing,
            pairing_off: self.pairing_off,
            daemon_offered: self.daemon_offered(os),
            answered: false,
            one_row_open: false,
            one_row_note: None,
        }
    }
}

/// What `cmd_setup_features` hands the page: the server's answer for THIS
/// OS. camelCase, as the SPA binds it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeaturesView {
    /// `/api/pair/*` is mounted.
    pub pairing: bool,
    /// [`SetupFeatures::pairing_off`].
    pub pairing_off: bool,
    /// [`SetupFeatures::daemon_offered`] for this OS.
    pub daemon_offered: bool,
    /// [`Asked::answered`]: `false` means nobody could say, not "off".
    pub answered: bool,
    /// FR-141 P2 — the one-row form is open on this Mac for this server
    /// ([`crate::one_row_form::read_here`]); `false` until that is read.
    pub one_row_open: bool,
    /// FR-141 P2 — why it is closed, as the page shows it
    /// ([`crate::one_row_form::Closed::note`]).
    pub one_row_note: Option<String>,
}

/// FR-129 C — what asking a server came to. "Could not ask" is not "switched
/// off": behind a TLS-inspecting box a clean machine's question fails, every
/// switch reads off, and a page that took that for the server's word would
/// preselect the tunnel client over the background service the person came for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// The switches, each off unless the answer said `true`.
    pub features: SetupFeatures,
    /// The server said something that can be read as its word: a JSON object,
    /// or an older server's "no such route" ([`older_server`]). A network
    /// error, a 5xx, or a page in place of JSON (a proxy's block page) is not.
    pub answered: bool,
}

impl Asked {
    /// The answer for THIS OS.
    pub fn view(self, os: HostOs) -> FeaturesView {
        FeaturesView {
            answered: self.answered,
            ..self.features.view(os)
        }
    }
}

/// The URL to fetch for `server`, read as the enroll reads it (a remote
/// `http://` upgraded to `https://`, loopback left alone, no trailing slash).
pub fn features_url(server: &str) -> String {
    format!("{}{ROUTE}", origin(server))
}

/// `server`'s origin as [`features_url`] reads it, without the trailing slash:
/// the key its clock reading is kept under ([`crate::server_clock`]).
pub fn origin(server: &str) -> String {
    let origin = roomler_ai_remote_control::server_url::secure(server, false).url;
    origin.trim_end_matches('/').to_string()
}

/// The answer as the switches: a 2xx whose body is a JSON object, with each
/// key the JSON boolean `true`. Everything else is `false` for that key.
pub fn parse(status: u16, body: &[u8]) -> SetupFeatures {
    if !(200..300).contains(&status) {
        return SetupFeatures::default();
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return SetupFeatures::default();
    };
    let Some(object) = value.as_object() else {
        return SetupFeatures::default();
    };
    let flag = |key: &str| object.get(key).and_then(serde_json::Value::as_bool) == Some(true);
    SetupFeatures {
        pairing: flag("pairing"),
        pairing_off: object.get("pairing").and_then(serde_json::Value::as_bool) == Some(false),
        wizard_linux_daemon: flag("wizard_linux_daemon"),
        wizard_macos_daemon: flag("wizard_macos_daemon"),
        wizard_unix_daemon: flag("wizard_unix_daemon"),
        reinstall_guard_off: object
            .get("wizard_reinstall_guard")
            .and_then(serde_json::Value::as_bool)
            == Some(false),
        wizard_macos_one_row: flag("wizard_macos_one_row"),
    }
}

/// An answer that only says the server predates the route, which is no
/// failure: a 404, or the 400 an older server's `/api/setup/{platform}`
/// answers for the unknown platform "features".
pub fn older_server(status: u16) -> bool {
    matches!(status, 400 | 404)
}

/// One answer as [`Asked`]: the switches, and whether it was the server's word.
pub fn read_answer(status: u16, body: &[u8]) -> Asked {
    Asked {
        features: parse(status, body),
        answered: an_object(status, body) || older_server(status),
    }
}

/// A 2xx whose body is a JSON object: the server's own answer to the route.
fn an_object(status: u16, body: &[u8]) -> bool {
    (200..300).contains(&status)
        && serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| v.is_object())
}

/// #3523 — whether an answer's `Date` is the configured server's clock: its
/// own answer to the route ([`an_object`]), from the origin that was asked. The
/// target of a redirect to another origin, a proxy's or a captive portal's
/// page, and an older server's 404 (an ingress's default backend answers one
/// too) are not, and leave the clock unknown, which never blocks a token.
pub fn tells_the_servers_clock(
    asked: &str,
    answered_from: &reqwest::Url,
    status: u16,
    body: &[u8],
) -> bool {
    let same_origin =
        reqwest::Url::parse(asked).is_ok_and(|asked| asked.origin() == answered_from.origin());
    same_origin && an_object(status, body)
}

/// Ask `server`. Never fails: a server that cannot be reached, answers
/// something else, or takes too long reads as every switch off and not
/// [`Asked::answered`]. An older server's answer is quiet ([`older_server`]);
/// any other failure is a warning line, so "why is there no daemon card" has an
/// answer in the log.
pub async fn ask(server: &str) -> Asked {
    let url = features_url(server);
    let client = match wizard_shared::http::builder(FETCH_BOUND)
        .user_agent(crate::proxy::USER_AGENT)
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(error = %e, "setup features: no HTTP client; reading every switch as off");
            return Asked::default();
        }
    };
    match client.get(&url).send().await {
        Ok(resp) => {
            // #3523 — the server's clock as of the moment its answer arrived,
            // kept only when the answer is the server's own.
            let at = std::time::Instant::now();
            let device_unix = crate::server_clock::device_now();
            let date = resp
                .headers()
                .get(reqwest::header::DATE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let answered_from = resp.url().clone();
            let status = resp.status().as_u16();
            let body = resp.bytes().await.unwrap_or_default();
            let asked = read_answer(status, &body);
            if tells_the_servers_clock(&url, &answered_from, status, &body) {
                crate::server_clock::record(&origin(server), date.as_deref(), at, device_unix);
            }
            if older_server(status) {
                tracing::debug!(%url, status, "setup features: an older server; every switch off");
            } else if !asked.answered {
                tracing::warn!(%url, status, "setup features: not answered; every switch read as off");
            } else {
                tracing::info!(%url, features = ?asked.features, "setup features");
            }
            asked
        }
        Err(e) => {
            tracing::warn!(%url, error = %e, "setup features: not reachable; every switch read as off");
            Asked::default()
        }
    }
}

/// #3432 — the switches, for the install that is about to run, through the
/// wizard's own client: the server's answer (an older server's reads as every
/// switch off, which the install refuses), or the failure with its cause when
/// there was no answer, so a network that is down never reads as "this server
/// does not offer it". [`ask`], for the Welcome page, still never fails.
pub async fn fetch(server: &str) -> anyhow::Result<SetupFeatures> {
    use anyhow::Context as _;
    let url = features_url(server);
    let client = wizard_shared::http::builder(FETCH_BOUND)
        .user_agent(crate::proxy::USER_AGENT)
        .build()
        .context("no HTTP client")?;
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() && !older_server(status) {
        return Err(wizard_shared::http::HttpStatus::of("GET", resp)
            .await
            .into());
    }
    let body = resp.bytes().await.with_context(|| format!("GET {url}"))?;
    Ok(parse(status, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3432 — the install's request for the switches fails with its cause
    /// when nothing answered, never as "every switch off", which read as
    /// "this server does not offer the daemon install".
    #[tokio::test]
    async fn the_install_hears_why_the_server_could_not_be_asked() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = fetch(&format!("http://127.0.0.1:{port}"))
            .await
            .expect_err("nothing listens there");
        let failure = crate::failure::Failure::build(
            crate::steps::StepId::Preflight,
            roomler_ai_remote_control::setup_diagnostics::ErrorCode::Preflight,
            false,
            &err,
        );
        assert_eq!(
            failure.kind,
            crate::failure::Kind::ConnectionRefused,
            "{failure:?}"
        );
    }

    const ON: SetupFeatures = SetupFeatures {
        pairing: true,
        pairing_off: false,
        wizard_linux_daemon: true,
        wizard_macos_daemon: true,
        wizard_unix_daemon: true,
        reinstall_guard_off: false,
        wizard_macos_one_row: false,
    };

    /// FR-141 P2 — the one-row form is offered only on a JSON `true`, and on a
    /// Mac alone: absent (every server before the key), a string, a number,
    /// an older server's 404 or an error page leave B2's two rows.
    #[test]
    fn only_a_json_true_offers_the_one_row_form_and_only_on_a_mac() {
        let on = parse(200, br#"{"wizard_macos_one_row": true}"#);
        assert!(on.one_row_offered(HostOs::Macos));
        for os in [HostOs::Linux, HostOs::Windows, HostOs::Other] {
            assert!(!on.one_row_offered(os), "{os:?}");
        }
        for body in [
            &br#"{"wizard_macos_one_row": "true"}"#[..],
            br#"{"wizard_macos_one_row": 1}"#,
            br#"{"wizard_macos_one_row": false}"#,
            ALL_ON,
            b"<html>blocked</html>",
        ] {
            assert!(!parse(200, body).one_row_offered(HostOs::Macos));
        }
        assert!(!parse(404, br#"{"wizard_macos_one_row": true}"#).one_row_offered(HostOs::Macos));
        assert!(!SetupFeatures::default().one_row_offered(HostOs::Macos));
        assert!(on.reinstall_guard_on(), "the guard is not this switch");
    }

    /// FR-141 P3 — the one-row guard is on unless the server says a JSON
    /// `false`: absent (every server before the key), a string, an error
    /// page or no answer at all keep it on.
    #[test]
    fn only_a_json_false_turns_the_one_row_guard_off() {
        assert!(parse(200, ALL_ON).reinstall_guard_on(), "absent is on");
        assert!(
            !parse(
                200,
                br#"{"pairing": true, "wizard_reinstall_guard": false}"#
            )
            .reinstall_guard_on(),
            "the operator's false"
        );
        assert!(parse(200, br#"{"wizard_reinstall_guard": true}"#).reinstall_guard_on());
        assert!(parse(200, br#"{"wizard_reinstall_guard": "false"}"#).reinstall_guard_on());
        assert!(parse(200, br#"{"wizard_reinstall_guard": 0}"#).reinstall_guard_on());
        assert!(parse(404, br#"{"wizard_reinstall_guard": false}"#).reinstall_guard_on());
        assert!(parse(200, b"<html>blocked</html>").reinstall_guard_on());
        assert!(SetupFeatures::default().reinstall_guard_on());
    }
    const ALL_ON: &[u8] = br#"{"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": true, "wizard_unix_daemon": true, "wizard_pairing": true}"#;

    /// Only a JSON `true` switches a key on.
    #[test]
    fn only_a_json_true_turns_a_switch_on() {
        assert_eq!(parse(200, ALL_ON), ON);
        assert_eq!(
            parse(
                200,
                br#"{"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": false, "wizard_unix_daemon": false}"#
            ),
            SetupFeatures {
                pairing: true,
                wizard_linux_daemon: true,
                ..SetupFeatures::default()
            }
        );
        assert_eq!(
            parse(200, br#"{"wizard_macos_daemon": true}"#),
            SetupFeatures {
                wizard_macos_daemon: true,
                ..SetupFeatures::default()
            }
        );
        // The string "true" is not true.
        assert_eq!(
            parse(
                200,
                br#"{"pairing": "true", "wizard_linux_daemon": "true", "wizard_macos_daemon": "true", "wizard_unix_daemon": "true"}"#
            ),
            SetupFeatures::default()
        );
        // 1 is not true either.
        assert_eq!(
            parse(
                200,
                br#"{"pairing": 1, "wizard_linux_daemon": 1, "wizard_macos_daemon": 1, "wizard_unix_daemon": 1}"#
            ),
            SetupFeatures::default()
        );
        // A key the server did not send is off: an older server's answer
        // carries no per-OS key at all.
        assert_eq!(
            parse(200, br#"{"pairing": true, "wizard_unix_daemon": true}"#),
            SetupFeatures {
                pairing: true,
                wizard_unix_daemon: true,
                ..SetupFeatures::default()
            }
        );
        assert_eq!(
            parse(200, br#"{"pairing": true}"#),
            SetupFeatures {
                pairing: true,
                ..SetupFeatures::default()
            }
        );
        // A key this build has never heard of is ignored, never an error.
        assert_eq!(
            parse(
                200,
                br#"{"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": true, "wizard_unix_daemon": true, "later": true}"#
            ),
            ON
        );
    }

    /// B1-s2 — the per-OS pick, against a split server and against a server
    /// from before the split, which sends `wizard_unix_daemon` alone.
    #[test]
    fn each_os_reads_its_own_switch_or_the_older_one_key() {
        let pick = |body: &[u8]| {
            let f = parse(200, body);
            (
                f.daemon_offered(HostOs::Linux),
                f.daemon_offered(HostOs::Macos),
            )
        };
        // A split server: Linux on alone, macOS on alone, both, neither.
        assert_eq!(
            pick(
                br#"{"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": false, "wizard_unix_daemon": false, "wizard_pairing": false}"#
            ),
            (true, false),
            "Linux on alone"
        );
        assert_eq!(
            pick(
                br#"{"pairing": true, "wizard_linux_daemon": false, "wizard_macos_daemon": true, "wizard_unix_daemon": false, "wizard_pairing": false}"#
            ),
            (false, true),
            "macOS on alone"
        );
        assert_eq!(pick(ALL_ON), (true, true), "both on");
        assert_eq!(
            pick(
                br#"{"pairing": true, "wizard_linux_daemon": false, "wizard_macos_daemon": false, "wizard_unix_daemon": false, "wizard_pairing": false}"#
            ),
            (false, false),
            "the defaults"
        );
        // A server from before the split: its one key is both OSes.
        assert_eq!(
            pick(br#"{"pairing": true, "wizard_unix_daemon": true, "wizard_pairing": false}"#),
            (true, true),
            "an older server, on"
        );
        assert_eq!(
            pick(br#"{"pairing": true, "wizard_unix_daemon": false, "wizard_pairing": false}"#),
            (false, false),
            "an older server, off"
        );
        // No answer at all: neither.
        assert_eq!(pick(b"Not Found"), (false, false));
        // Windows never asks a server, and no other OS has a daemon role.
        for os in [HostOs::Windows, HostOs::Other] {
            assert!(!ON.daemon_offered(os), "{os:?}");
        }
    }

    /// The page gets this OS's answer and no rule of its own.
    #[test]
    fn the_view_is_this_oss_answer() {
        let linux_only = SetupFeatures {
            pairing: true,
            wizard_linux_daemon: true,
            ..SetupFeatures::default()
        };
        assert_eq!(
            linux_only.view(HostOs::Linux),
            FeaturesView {
                pairing: true,
                pairing_off: false,
                daemon_offered: true,
                answered: false,
                ..FeaturesView::default()
            }
        );
        assert_eq!(
            linux_only.view(HostOs::Macos),
            FeaturesView {
                pairing: true,
                pairing_off: false,
                daemon_offered: false,
                answered: false,
                ..FeaturesView::default()
            }
        );
        assert_eq!(
            SetupFeatures::default().view(HostOs::Linux),
            FeaturesView::default()
        );
    }

    /// AC10 — only the server's own `false` takes the pairing card away. An
    /// answer that says nothing about pairing leaves the start to decide, so a
    /// blink of the network never hides it from a server that has it.
    #[test]
    fn only_the_server_s_own_word_turns_pairing_off() {
        assert!(parse(200, br#"{"pairing": false}"#).pairing_off);
        assert!(
            parse(200, br#"{"pairing": false}"#)
                .view(HostOs::Windows)
                .pairing_off
        );
        let not_its_word: [(u16, &[u8]); 6] = [
            (200, br#"{"pairing": true}"#),
            (200, br#"{"wizard_linux_daemon": true}"#),
            (200, br#"{"pairing": "false"}"#),
            (200, b"not json"),
            (404, br#"{"pairing": false}"#),
            (503, b""),
        ];
        for (status, body) in not_its_word {
            assert!(!parse(status, body).pairing_off, "{status}");
        }
    }

    /// Absent, unmounted, an error page, not JSON, not an object: every one
    /// reads as every switch off.
    #[test]
    fn every_other_answer_is_off() {
        assert_eq!(parse(404, b"Not Found"), SetupFeatures::default());
        assert_eq!(
            parse(503, ALL_ON),
            SetupFeatures::default(),
            "a 503 is off even with a body that says on"
        );
        assert_eq!(
            parse(200, b"<html><body>502 Bad Gateway</body></html>"),
            SetupFeatures::default()
        );
        assert_eq!(parse(200, b""), SetupFeatures::default());
        assert_eq!(parse(200, b"true"), SetupFeatures::default());
        assert_eq!(parse(200, b"[true, true]"), SetupFeatures::default());
        assert_eq!(parse(200, b"null"), SetupFeatures::default());
        assert_eq!(parse(302, ALL_ON), SetupFeatures::default());
    }

    /// FR-129 C - could not ask is not switched off: a JSON object and an older
    /// server's "no such route" are the server's word, and nothing else is.
    #[test]
    fn only_the_servers_own_word_counts_as_answered() {
        for (status, body) in [
            (200u16, ALL_ON),
            (200, br#"{"wizard_linux_daemon": false}"#),
            (200, b"{}"),
            (400, b"{\"error\":\"bad_request\"}"),
            (404, b"Not Found"),
        ] {
            assert!(read_answer(status, body).answered, "{status}");
        }
        for (status, body) in [
            (500u16, &b"{}"[..]),
            (502, b"Bad Gateway"),
            (503, ALL_ON),
            (403, b"<html>blocked by policy</html>"),
            (200, b"<html>blocked by policy</html>"),
            (200, b""),
            (200, b"[true]"),
            (302, ALL_ON),
        ] {
            assert!(!read_answer(status, body).answered, "{status}");
        }
        assert!(!Asked::default().answered, "a failed request reads as this");
        assert_eq!(read_answer(200, ALL_ON).features, ON);
        assert!(read_answer(200, ALL_ON).view(HostOs::Linux).answered);
        assert!(!Asked::default().view(HostOs::Linux).answered);
    }

    /// Production before B1-s, measured 2026-10-28: its `/api/setup/{platform}`
    /// takes "features" for a platform and answers 400 with an error object.
    /// That is an older server, read as every switch off and said nowhere
    /// but the debug log; a 5xx stays a warning.
    #[test]
    fn an_older_servers_400_is_off_and_quiet() {
        let body = br#"{"error":"bad_request","message":"unknown platform \"features\"; expected one of linux-x86_64 / linux-aarch64 / macos / windows-x86_64"}"#;
        assert_eq!(parse(400, body), SetupFeatures::default());
        assert!(older_server(400), "the pre-B1-s server's answer");
        assert!(older_server(404), "a server without the route at all");
        for status in [200, 302, 500, 502, 503] {
            assert!(
                !older_server(status),
                "{status} is not an older server's answer"
            );
        }
    }

    /// The route is read under the server's origin as the enroll would reach
    /// it: a remote `http://` becomes `https://`, loopback stays plain.
    #[test]
    fn the_url_follows_the_enroll_rule() {
        assert_eq!(
            features_url("https://roomler.ai/"),
            "https://roomler.ai/api/setup/features"
        );
        assert_eq!(
            features_url("http://roomler.ai"),
            "https://roomler.ai/api/setup/features"
        );
        assert_eq!(
            features_url("http://127.0.0.1:3000"),
            "http://127.0.0.1:3000/api/setup/features"
        );
    }

    /// The SPA binds camelCase.
    #[test]
    fn serialises_camel_case() {
        let json = serde_json::to_string(&ON.view(HostOs::Linux)).unwrap();
        assert_eq!(
            json,
            r#"{"pairing":true,"pairingOff":false,"daemonOffered":true,"answered":false,"oneRowOpen":false,"oneRowNote":null}"#
        );
    }
}
