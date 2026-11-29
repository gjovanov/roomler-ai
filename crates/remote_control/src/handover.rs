// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-22 Part 5 — how far a control socket's hand-over may go, as a word both
//! sides read.
//!
//! At a network change a device can open a second control socket beside the
//! one it has. What it does with it has three levels, and each side has its
//! own say. The device's is its `control_ws_handover` key. The server's is its
//! `rc.control_ws_handover` setting, which it tells a device after the hello
//! (`rc:agent.handover`). What happens is the lower of the two
//! ([`Level::both`]).
//!
//! A server that says nothing has accepted nothing: one older than this, a
//! self-hosted one not yet updated, or a stand-in control plane. A device then
//! opens no second socket at all, so such a server never sees a socket that
//! closes before its hello.

/// One side's say. The order is the meaning: each level allows what the one
/// before it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// No second socket. A network change is judged as before.
    Off,
    /// The second socket is opened and timed, and always closed unused
    /// ([`crate::ws_close::UNUSED_HANDOVER_PROBE`]). The device writes what it
    /// would have done.
    Shadow,
    /// The second socket may take over.
    Act,
}

impl Level {
    /// Every level, lowest first.
    pub const ALL: [Level; 3] = [Level::Off, Level::Shadow, Level::Act];

    /// Exactly what crosses the wire and what the two settings hold.
    ///
    /// ⚠️ A compatibility surface: a renamed word reads on the other side as
    /// one it does not know, which is [`Level::Off`].
    pub const fn wire(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Shadow => "shadow",
            Level::Act => "act",
        }
    }

    /// The level a word names, compared whole. `None` for anything else.
    pub fn from_wire(word: &str) -> Option<Level> {
        Self::ALL.into_iter().find(|level| level.wire() == word)
    }

    /// The level a word from the OTHER side names. A word this build does not
    /// know is [`Level::Off`]: a newer peer may name a level above
    /// [`Level::Act`], and this build cannot do what it does not know.
    pub fn heard(word: &str) -> Level {
        Self::from_wire(word).unwrap_or(Level::Off)
    }

    /// What both sides allow: the lower of the two.
    pub fn both(self, other: Level) -> Level {
        self.min(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentCaps, RETIRED_RPC_VERBS, RpcCap};
    use crate::signaling::ServerMsg;

    /// The three words are a compatibility surface.
    #[test]
    fn the_words_are_spelled_once() {
        assert_eq!(Level::Off.wire(), "off");
        assert_eq!(Level::Shadow.wire(), "shadow");
        assert_eq!(Level::Act.wire(), "act");
        for level in Level::ALL {
            assert_eq!(Level::from_wire(level.wire()), Some(level));
        }
    }

    /// A word is compared whole: no case folding, no trimming and no prefix.
    #[test]
    fn a_near_word_names_no_level() {
        for near in [
            "", "on", "OFF", "Shadow", "shadow ", " act", "acts", "sha", "true", "1",
        ] {
            assert_eq!(Level::from_wire(near), None, "{near:?}");
            assert_eq!(Level::heard(near), Level::Off, "{near:?}");
        }
    }

    /// Each side can only lower what happens.
    #[test]
    fn both_sides_allow_the_lower_level() {
        for a in Level::ALL {
            for b in Level::ALL {
                let both = a.both(b);
                assert_eq!(both, b.both(a));
                assert!(both <= a && both <= b);
                assert!(both == a || both == b);
            }
            assert_eq!(a.both(Level::Off), Level::Off);
            assert_eq!(a.both(Level::Act), a);
        }
        assert_eq!(Level::Shadow.both(Level::Act), Level::Shadow);
    }

    fn caps(rpc: &[&str]) -> AgentCaps {
        AgentCaps {
            rpc: rpc.iter().map(|word| word.to_string()).collect(),
            ..Default::default()
        }
    }

    /// The verb's spelling is a compatibility surface, and it is matched by
    /// equality: no near spelling and no other verb reads as it (the `ssh` /
    /// `ssh-consent` trap), and it is never one of the retired ones.
    #[test]
    fn the_verb_is_spelled_once_and_matched_by_equality() {
        assert_eq!(RpcCap::WsHandover.wire(), "ws-handover");
        assert_eq!(RpcCap::from_wire("ws-handover"), Some(RpcCap::WsHandover));
        assert!(RpcCap::ALL.contains(&RpcCap::WsHandover));
        assert!(!RETIRED_RPC_VERBS.contains(&"ws-handover"));
        for near in [
            "ws",
            "ws-",
            "ws-handove",
            "ws-handover ",
            "ws-handover-x",
            "WS-HANDOVER",
            "handover",
            "rc-resume",
        ] {
            assert!(
                !caps(&[near]).has_rpc(RpcCap::WsHandover),
                "{near:?} must not read as ws-handover"
            );
        }
        let both = caps(&["rc-resume", "ws-handover"]);
        assert!(both.has_rpc(RpcCap::WsHandover) && both.has_rpc(RpcCap::RcResume));
        assert!(!caps(&["ws-handover"]).has_rpc(RpcCap::RcResume));
        for cap in RpcCap::ALL.into_iter().filter(|c| *c != RpcCap::WsHandover) {
            assert!(
                !cap.wire().starts_with("ws-handover") && !"ws-handover".starts_with(cap.wire()),
                "{cap:?} and ws-handover must not be prefixes of each other"
            );
        }
    }

    /// The level travels as its word under its own tag, and a word a device
    /// does not know parses and reads as `off`.
    #[test]
    fn the_level_travels_as_its_word() {
        let level = Level::Shadow.wire().to_string();
        let said = serde_json::to_value(ServerMsg::AgentHandover { level }).unwrap();
        assert_eq!(
            said,
            serde_json::json!({ "t": "rc:agent.handover", "level": "shadow" })
        );
        let heard: ServerMsg =
            serde_json::from_str(r#"{"t":"rc:agent.handover","level":"later-word"}"#).unwrap();
        let ServerMsg::AgentHandover { level } = heard else {
            panic!("the tag names the hand-over's message");
        };
        assert_eq!(Level::heard(&level), Level::Off);
    }
}
