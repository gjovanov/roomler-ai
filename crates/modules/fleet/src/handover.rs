// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-22 Part 5 — this server's say on a control socket's hand-over.
//!
//! At a network change a device can open a second control socket beside the
//! one it has. It does so only on a connection whose server said it accepts
//! that, so a server that knows nothing of it never sees a socket that closes
//! before its hello. This module is that say: the level the `rc.control_ws_handover`
//! setting names, told after the hello to a device that advertises
//! `ws-handover`.
//!
//! The setting is the fleet-wide switch. Each device also has its own key and
//! does the lower of the two levels, so the server can lower what the fleet
//! does at each device's next connection, and never raise it past a device's
//! own word.

use roomler_ai_remote_control::handover::Level;
use roomler_ai_remote_control::models::{AgentCaps, RpcCap};
use roomler_ai_remote_control::signaling::ServerMsg;
use std::sync::Once;
use tracing::warn;

/// The level the setting names. Spaces around the word and its case are the
/// operator's, and are not read. A word that names no level is `off`, and the
/// log says so once.
pub(crate) fn accepted(setting: &str) -> Level {
    let word = setting.trim().to_ascii_lowercase();
    Level::from_wire(&word).unwrap_or_else(|| {
        static SAID: Once = Once::new();
        SAID.call_once(|| {
            warn!(
                setting = %setting,
                "rc.control_ws_handover names no level (off, shadow or act): read as off, so \
                 no device is told that a hand-over is accepted"
            );
        });
        Level::Off
    })
}

/// What a connection is told after its hello, if anything.
///
/// Nothing for a device that does not advertise `ws-handover`: an older agent
/// drops a tag it does not know, and the server would then believe it had told
/// a device what the device never read. Nothing at `off` either: silence is
/// what a device reads as `off`, from this server and from one that has never
/// heard of the hand-over alike.
pub(crate) fn announcement(setting: &str, caps: &AgentCaps) -> Option<ServerMsg> {
    if !caps.has_rpc(RpcCap::WsHandover) {
        return None;
    }
    let level = accepted(setting);
    (level != Level::Off).then(|| ServerMsg::AgentHandover {
        level: level.wire().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(rpc: &[&str]) -> AgentCaps {
        AgentCaps {
            rpc: rpc.iter().map(|word| word.to_string()).collect(),
            ..Default::default()
        }
    }

    fn told(setting: &str, rpc: &[&str]) -> Option<String> {
        match announcement(setting, &caps(rpc)) {
            Some(ServerMsg::AgentHandover { level }) => Some(level),
            Some(other) => panic!("the hand-over's message, not {other:?}"),
            None => None,
        }
    }

    /// A device that advertises the verb is told the setting's level.
    #[test]
    fn a_device_that_asks_is_told_the_level() {
        assert_eq!(told("shadow", &["ws-handover"]).as_deref(), Some("shadow"));
        assert_eq!(told("act", &["ws-handover"]).as_deref(), Some("act"));
        assert_eq!(
            told("shadow", &["exec", "ws-handover", "rc-resume"]).as_deref(),
            Some("shadow")
        );
    }

    /// A device that does not advertise the verb is told nothing, whatever the
    /// setting: it would drop the tag, and no near spelling is the verb.
    #[test]
    fn a_device_that_does_not_ask_is_told_nothing() {
        for rpc in [
            &[][..],
            &["rc-resume"][..],
            &["ws"][..],
            &["ws-handover-x"][..],
            &["handover"][..],
        ] {
            for setting in ["off", "shadow", "act"] {
                assert_eq!(told(setting, rpc), None, "{rpc:?} at {setting}");
            }
        }
    }

    /// `off` is the fleet-wide switch: nothing is said, which a device reads
    /// as off.
    #[test]
    fn at_off_nothing_is_said() {
        assert_eq!(told("off", &["ws-handover"]), None);
    }

    /// The operator's spaces and case are not read, and a word that names no
    /// level is off.
    #[test]
    fn the_setting_is_read_as_a_level_word() {
        assert_eq!(accepted("shadow"), Level::Shadow);
        assert_eq!(accepted(" Shadow\n"), Level::Shadow);
        assert_eq!(accepted("ACT"), Level::Act);
        assert_eq!(accepted("off"), Level::Off);
        for other in ["", "on", "true", "1", "shadows", "sha dow"] {
            assert_eq!(accepted(other), Level::Off, "{other:?}");
            assert_eq!(told(other, &["ws-handover"]), None, "{other:?}");
        }
    }
}
