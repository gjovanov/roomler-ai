// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `POST /api/tunnel-client/enroll` wrapper.
//!
//! Exchanges an admin-issued enrollment JWT for a long-lived
//! `TunnelClient` JWT, then hands the result back to the orchestrator
//! which pairs it with a config-save call so the freshly-installed
//! CLI binary finds its config on first run.
//!
//! Moved here (P4a) from the legacy tunnel wizard's enroll.rs (crate
//! retired in P4c-2). The `roomler_cli`-coupled `write_config`
//! half lives with the dep holders (the setup app's tunnel
//! orchestrator) — this crate stays free of the tunnel dep.
//! Original rationale for not calling
//! `roomler-cli`'s private `enroll_cmd`:
//!   - `enroll_cmd` is private to the CLI binary and prints to stdout
//!     with `println!` — bad for a wizard-driven flow that needs
//!     structured ProgressEvents on a channel.
//!   - The wizard sends the full request body the backend expects
//!     (`TunnelEnrollRequest` in
//!     `crates/modules/network/src/routes/tunnel.rs`), as `roomler
//!     enroll` does.
//!   - Tests mock the endpoint via `ROOMLER_TUNNEL_ENROLL_BASE_URL`.
//!
//! FR-159: the request's two ids, `machine_id` and `instance_id`, come
//! from the caller, which takes them from `roomler_cli::identity` — the
//! one function `roomler enroll` uses too.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::http::Bound;

/// Output of a successful enroll exchange. Mirrors the backend's
/// `TunnelEnrollResponse` plus the inputs the orchestrator needs to
/// emit a `config.toml` afterwards.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct EnrollResult {
    /// Hex `ObjectId` of the row in the server's `tunnel_clients`
    /// collection. Surfaced on the Done step.
    pub tunnel_client_id: String,
    /// Hex `ObjectId` of the tenant the client belongs to. Surfaced
    /// on the Done step so the operator can click straight into the
    /// admin UI.
    pub tenant_id: String,
    /// Long-lived TunnelClient JWT (`aud = tunnel-client`). Written
    /// into `config.toml` by the caller's `write_config`. NEVER
    /// logged or echoed in error messages.
    pub tunnel_client_token: String,
    /// Echoed back into config.toml so `roomler forward …`
    /// derives the same WS URL on first run.
    pub server_url: String,
    /// Echoed back into config.toml. Server-side `tunnel_clients`
    /// already has it; we keep a local copy for diagnostics.
    pub machine_name: String,
    /// FR-159 — `instance_id` or `machine_id`: the id the row is found by
    /// again. Absent from an older server, and from the answer to a request
    /// without an `instance_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyed_by: Option<String>,
}

/// Wire shape the API returns. Field names match `TunnelEnrollResponse` in
/// `crates/modules/network/src/routes/tunnel.rs`.
#[derive(Debug, Deserialize)]
struct EnrollResponse {
    tunnel_client_id: String,
    tenant_id: String,
    tunnel_client_token: String,
    #[serde(default)]
    keyed_by: Option<String>,
}

/// Convert this host's `std::env::consts::OS` into the snake_case
/// discriminant the backend's `OsKind` enum expects (`linux` /
/// `macos` / `windows`). Returns `None` for unsupported OSes so the
/// caller can surface a clear "tunnel client not supported on this
/// platform" message.
fn os_discriminant() -> Option<&'static str> {
    match std::env::consts::OS {
        "linux" => Some("linux"),
        "macos" => Some("macos"),
        "windows" => Some("windows"),
        _ => None,
    }
}

// RETIRED-NAME-ANCHOR(4): a UA string that ALREADY WENT OVER THE WIRE; the server has
// these rows.
/// POST the enrollment exchange and return the parsed result. Does
/// NOT touch the filesystem; the caller pairs this with its
/// `write_config` after surfacing `EnrollOk` to the SPA.
///
/// `machine_id` and `instance_id` are the request's two ids, from
/// `roomler_cli::identity::enroll_ids` (FR-159); `instance_id` is sent
/// only when there is one.
///
/// `user_agent` is caller-supplied so each wizard keeps its
/// historical wire-visible UA (`roomler-tunnel-installer/<v>` for the
/// legacy shim) and the unified app sends its own.
///
/// `bound` is the caller's too (#4815): the wizard gives every enroll it
/// sends, to either door, the same one.
#[allow(clippy::too_many_arguments)] // the request's seven inputs, and its bound
pub async fn enroll(
    server_url: &str,
    enrollment_token: &str,
    machine_name: &str,
    machine_id: &str,
    instance_id: Option<&str>,
    client_version: &str,
    user_agent: &str,
    bound: Bound,
) -> Result<EnrollResult> {
    // Test mocks point the wizard at an in-process mock server via
    // ROOMLER_TUNNEL_ENROLL_BASE_URL. Production: env unset, fall
    // back to the operator-provided server URL.
    let base = std::env::var("ROOMLER_TUNNEL_ENROLL_BASE_URL")
        .ok()
        .unwrap_or_else(|| server_url.to_string());
    let base = base.trim_end_matches('/');
    let url = format!("{base}/api/tunnel-client/enroll");

    let os =
        os_discriminant().ok_or_else(|| anyhow!("unsupported OS {:?}", std::env::consts::OS))?;
    let body = request_body(
        enrollment_token,
        machine_name,
        machine_id,
        instance_id,
        os,
        client_version,
    );

    let client = crate::http::builder(bound)
        .user_agent(user_agent)
        .build()
        .context("building reqwest client")?;

    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        // #3432 — the server's answer as a type: its status and what it said.
        return Err(crate::http::HttpStatus::of("POST", resp).await.into());
    }
    let parsed: EnrollResponse = resp
        .json()
        .await
        .context("parsing tunnel-client enroll response")?;

    Ok(EnrollResult {
        tunnel_client_id: parsed.tunnel_client_id,
        tenant_id: parsed.tenant_id,
        tunnel_client_token: parsed.tunnel_client_token,
        server_url: server_url.to_string(),
        machine_name: machine_name.to_string(),
        keyed_by: parsed.keyed_by,
    })
}

/// The request's body: the fields `TunnelEnrollRequest` reads, and
/// `instance_id` only when the caller has one (FR-159), so a request
/// without it is an older client's, byte for byte.
fn request_body(
    enrollment_token: &str,
    machine_name: &str,
    machine_id: &str,
    instance_id: Option<&str>,
    os: &str,
    client_version: &str,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "enrollment_token": enrollment_token,
        "machine_name": machine_name,
        "machine_id": machine_id,
        "os": os,
        "client_version": client_version,
    });
    if let Some(instance_id) = instance_id {
        body["instance_id"] = serde_json::Value::from(instance_id);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FR-159 — both ids when the caller has its own, and the older
    /// client's request, field for field, when it has none.
    #[test]
    fn the_request_carries_the_instance_id_only_when_there_is_one() {
        let id = "0123456789abcdef0123456789abcdef";
        let body = request_body("t", "lap", "354078cd", Some(id), "windows", "0.4.0");
        assert_eq!(body["instance_id"], id);
        assert_eq!(body["machine_id"], "354078cd");
        let older = request_body("t", "lap", "354078cd", None, "windows", "0.4.0");
        let mut fields: Vec<&str> = older
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "client_version",
                "enrollment_token",
                "machine_id",
                "machine_name",
                "os"
            ]
        );
    }

    /// FR-159 — an answer without `keyed_by` (an older server) parses, and
    /// one with it keeps what it says.
    #[test]
    fn keyed_by_is_read_when_the_answer_has_it() {
        let older: EnrollResponse = serde_json::from_str(
            r#"{"tunnel_client_id":"a","tenant_id":"b","tunnel_client_token":"c"}"#,
        )
        .unwrap();
        assert_eq!(older.keyed_by, None);
        let newer: EnrollResponse = serde_json::from_str(
            r#"{"tunnel_client_id":"a","tenant_id":"b","tunnel_client_token":"c","keyed_by":"instance_id"}"#,
        )
        .unwrap();
        assert_eq!(newer.keyed_by.as_deref(), Some("instance_id"));
    }

    #[test]
    fn os_discriminant_returns_known_values() {
        // Test box is Win11 dev box → "windows" — but the assertion
        // is loose so the CI matrix's Linux/macOS jobs also pass.
        match os_discriminant() {
            Some(v) => assert!(matches!(v, "linux" | "macos" | "windows")),
            None => panic!("os_discriminant should return Some on supported platforms"),
        }
    }

    #[test]
    fn enroll_result_serialises_round_trip() {
        let r = EnrollResult {
            tunnel_client_id: "507f1f77bcf86cd799439011".to_string(),
            tenant_id: "507f191e810c19729de860ea".to_string(),
            // Opaque test-only fake-token: deliberately NOT in JWT
            // shape so GitGuardian's `eyJ...` JWT-prefix scanner
            // doesn't flag this fixture as a real secret leak.
            tunnel_client_token: "fake-tunnel-token-for-tests".to_string(),
            server_url: "https://roomler.ai".to_string(),
            machine_name: "field-laptop".to_string(),
            keyed_by: Some("instance_id".to_string()),
        };
        let json = serde_json::to_string(&r).unwrap();
        let back: EnrollResult = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
    }
}
