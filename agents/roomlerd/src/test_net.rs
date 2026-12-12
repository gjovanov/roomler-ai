// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4500 — how this crate's tests bind: on loopback.
//!
//! On Windows the first UDP bind or TCP listen a program makes on an address
//! other than loopback asks the person at the machine whether to allow it.
//! Cargo names the lib's test binary `roomlerd-<hash>.exe`, so every new
//! target dir or rebuilt hash is a program Windows has never seen, and its
//! prompt reads as if the installed daemon were asking. So a test binds
//! through this module (docs/testing.md, "How tests bind"):
//!
//! * [`setting_engine`] and [`api`]: a webrtc-rs engine whose peers gather
//!   host candidates on loopback, ask a STUN or TURN server from a socket on
//!   loopback (#4549) and open no mDNS socket
//!   (`tunnel_core::transport::webrtc_dc::confine_to_loopback`), and
//!   [`vnet_setting_engine`] for a peer on a vnet;
//! * the switches that production code passes its own values through where a
//!   test reaches it: [`rc_engine`], [`gather`], [`any_v4`] and [`any_v6`]. Outside this
//!   crate's own test build each is the identity, so a daemon on a real host
//!   binds exactly as before. A test in another crate reaches the first through
//!   the session peer's `Gather` (#4611): `OrgCtx::with_rc_gather` for the
//!   sessions a signalling loop builds, the last argument of `AgentPeer::new`
//!   for one it builds itself. Production passes `Gather::AllInterfaces`,
//!   which `rc_engine` returns the engine untouched for. It reaches the second
//!   through the tunnel peers' `Gather` (#4631): the same
//!   `OrgCtx::with_rc_gather` for the tunnel answerers a loop builds, and
//!   `TunnelClientHub::new_with` for the offerers a hub's flows build.
//!   Production's loops and hubs write `Gather::AllInterfaces`.
//!
//! A test that has to bind elsewhere (quinn-udp's GSO probe, mDNS) says why
//! in a `#[cfg_attr(windows, ignore = "...")]`: it runs on Linux CI and never
//! in a plain local run on Windows. CI holds the rest to it: the Windows lib
//! suite runs under scripts/test-binds-audit.ps1, which fails on any bind off
//! loopback.

use std::net::{Ipv4Addr, Ipv6Addr};

use tunnel_core::transport::webrtc_dc::Gather;
use webrtc::api::setting_engine::SettingEngine;

/// The remote-desktop session's engine, after production has set its own
/// filters on it, gathering where `gather` says: the session's loop passes
/// its `OrgCtx`'s value, every interface outside a test, and the engine comes
/// back as it came; a test in another crate passes `Gather::LoopbackOnly`
/// (#4611), and the engine is confined to loopback, as it is in this crate's
/// own tests whatever the caller passed. The one vnet a session's engine can
/// carry, the L0 harness's hook (`peer::l0`), is installed by an integration
/// test only, which passes `Gather::AllInterfaces` and turns the vnet's mDNS
/// off itself: a loopback filter would leave a vnet no address.
#[inline]
pub(crate) fn rc_engine(mut setting: SettingEngine, gather: Gather) -> SettingEngine {
    let gather = if cfg!(test) {
        Gather::LoopbackOnly
    } else {
        gather
    };
    match gather {
        Gather::AllInterfaces => setting,
        Gather::LoopbackOnly => {
            tunnel_core::transport::webrtc_dc::confine_to_loopback(&mut setting);
            setting
        }
    }
}

/// Where a tunnel's peer gathers: where `asked` says, and loopback in this
/// crate's own tests whatever the caller passed. The answerer passes its
/// loop's `OrgCtx` value and a flow's offerer its hub's, both
/// `Gather::AllInterfaces` outside a test; a test in another crate asks for
/// `Gather::LoopbackOnly` (#4631).
#[inline]
pub(crate) const fn gather(asked: Gather) -> Gather {
    if cfg!(test) {
        Gather::LoopbackOnly
    } else {
        asked
    }
}

/// The address production binds an IPv4 socket on when any interface will
/// do, `0.0.0.0`: `127.0.0.1` in this crate's tests.
pub(crate) const fn any_v4() -> Ipv4Addr {
    if cfg!(test) {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

/// The address production binds an IPv6 socket on when any interface will
/// do, `::`: `::1` in this crate's tests.
pub(crate) const fn any_v6() -> Ipv6Addr {
    if cfg!(test) {
        Ipv6Addr::LOCALHOST
    } else {
        Ipv6Addr::UNSPECIFIED
    }
}

/// A webrtc-rs engine for a test's own peer: host candidates on loopback,
/// no mDNS socket. On a vnet, take [`vnet_setting_engine`] instead: a
/// loopback filter leaves a vnet no address.
#[cfg(test)]
pub(crate) fn setting_engine() -> SettingEngine {
    let mut setting = SettingEngine::default();
    tunnel_core::transport::webrtc_dc::confine_to_loopback(&mut setting);
    setting
}

/// A webrtc-rs engine for a test's peer on a vnet, which the caller sets:
/// no mDNS socket, whose port is real on a vnet too, and no address filter,
/// since a vnet's addresses are virtual.
#[cfg(test)]
pub(crate) fn vnet_setting_engine() -> SettingEngine {
    let mut setting = SettingEngine::default();
    setting.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
    setting
}

/// A webrtc-rs API over [`setting_engine`], for a test peer with no media
/// engine of its own.
#[cfg(test)]
pub(crate) fn api() -> webrtc::api::API {
    webrtc::api::APIBuilder::new()
        .with_setting_engine(setting_engine())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outside a test the switches are production's own values; this build
    /// is a test, so they read loopback. The non-test half is the same
    /// expression with `cfg!(test)` false.
    #[test]
    fn in_a_test_every_switch_reads_loopback() {
        assert_eq!(any_v4(), Ipv4Addr::LOCALHOST);
        assert_eq!(any_v6(), Ipv6Addr::LOCALHOST);
        assert_eq!(gather(Gather::AllInterfaces), Gather::LoopbackOnly);
        assert_eq!(gather(Gather::LoopbackOnly), Gather::LoopbackOnly);
    }
}
