use super::*;

#[tokio::test]
async fn test_local_interfaces() -> Result<()> {
    let vnet = Arc::new(Net::new(None));
    let interfaces = vnet.get_interfaces().await;
    let ips = local_interfaces(
        &vnet,
        &None,
        &None,
        &[NetworkType::Udp4, NetworkType::Udp6],
        false,
    )
    .await;

    let ips_with_loopback = local_interfaces(
        &vnet,
        &None,
        &None,
        &[NetworkType::Udp4, NetworkType::Udp6],
        true,
    )
    .await;
    assert!(ips_with_loopback.is_superset(&ips));
    assert!(!ips.iter().any(|ip| ip.is_loopback()));
    assert!(ips_with_loopback.iter().any(|ip| ip.is_loopback()));
    log::info!(
        "interfaces: {:?}, ips: {:?}, ips_with_loopback: {:?}",
        interfaces,
        ips,
        ips_with_loopback
    );
    Ok(())
}

// Roomler patch (#4947): the cells of the Windows interface list's byte order.
// The OS's own list is read on Windows in tunnel-core's
// `transport::webrtc_dc::tests::windows_host_addresses`.

fn ip(s: &str) -> IpAddr {
    s.parse().expect("an address")
}

/// `real` as webrtc-util 0.10.0 lists it on Windows: `in6_addr`'s sixteen
/// bytes, in network order, read as eight words in the host's byte order,
/// which is little-endian on every Windows target.
fn as_windows_lists(real: &str) -> IpAddr {
    let b = real.parse::<Ipv6Addr>().expect("an IPv6 address").octets();
    let words: [u16; 8] = std::array::from_fn(|i| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]));
    IpAddr::V6(Ipv6Addr::from(words))
}

/// The overlay's ULA, `fd72:6f6f:6d6c::/96`, as a session kept off the
/// overlay judges an address (agents/roomlerd/src/rc_overlay.rs, `keeps_local`).
fn on_the_overlay_ula(a: &IpAddr) -> bool {
    matches!(a, IpAddr::V6(v6) if v6.segments()[..6] == [0xfd72, 0x6f6f, 0x6d6c, 0, 0, 0])
}

/// Every check that does not hold, by name: one run shows them all.
fn failed(checks: Vec<(bool, String)>) -> Vec<String> {
    checks
        .into_iter()
        .filter(|(held, _)| !held)
        .map(|(_, what)| what)
        .collect()
}

#[test]
fn a_windows_listed_ipv6_address_comes_back_in_host_order() {
    let mut checks = vec![];
    for (real, listed) in [
        ("fd72:6f6f:6d6c::6441:422", "72fd:6f6f:6c6d::4164:2204"),
        ("::1", "::100"),
        ("fe80::1234:5678:9abc:def0", "80fe::3412:7856:bc9a:f0de"),
        ("2001:db8::7", "120:b80d::700"),
    ] {
        checks.push((
            as_windows_lists(real) == ip(listed),
            format!("webrtc-util's Windows list holds {real} as {listed}"),
        ));
        checks.push((
            host_order(ip(listed), true) == ip(real),
            format!("{listed}, from that list, comes back as {real}"),
        ));
        checks.push((
            host_order(ip(real), false) == ip(real),
            format!("{real}, from a list read byte for byte, is left alone"),
        ));
    }
    checks.push((
        host_order(ip("192.0.2.10"), true) == ip("192.0.2.10"),
        "an IPv4 address is read right on every OS".into(),
    ));
    let failed = failed(checks);
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
fn every_rule_judges_the_address_the_host_holds() {
    let net = |a: IpAddr| Interface::convert(SocketAddr::new(a, 0), None).expect("a /128");
    let v6 = [
        "::1",
        "fe80::1234:5678:9abc:def0",
        "fd72:6f6f:6d6c::6441:422",
        "fd00::1",
        "2001:db8::7",
    ];
    let v4 = [ip("127.0.0.1"), ip("192.0.2.10")];
    let list = |v6: Vec<IpAddr>| {
        let addrs = v6.into_iter().chain(v4).map(net).collect();
        vec![Interface::new(String::new(), addrs)]
    };
    let as_listed = list(v6.iter().map(|a| as_windows_lists(a)).collect());
    let as_held = list(v6.iter().map(|a| ip(a)).collect());
    let both = [NetworkType::Udp4, NetworkType::Udp6];
    let off_the_mesh =
        || -> Option<IpFilterFn> { Some(Box::new(|a: IpAddr| !on_the_overlay_ula(&a))) };

    // A session kept off the overlay, from the list as Windows hands it over.
    let session = host_ips(
        as_listed.clone(),
        true,
        &None,
        &off_the_mesh(),
        &both,
        false,
    );
    // A test's peer: it asks for the loopback, and filters no address.
    let asked = host_ips(as_listed, true, &None, &None, &both, true);
    let in_either_order = |set: &HashSet<IpAddr>, real: &str| {
        set.contains(&ip(real)) || set.contains(&as_windows_lists(real))
    };
    let link_local = "fe80::1234:5678:9abc:def0";
    let failed = failed(vec![
        (
            !in_either_order(&session, "fd72:6f6f:6d6c::6441:422"),
            "the filter keeps the overlay's ULA out, in either byte order".into(),
        ),
        (
            !in_either_order(&session, "::1"),
            "the loopback rule keeps ::1 out, in either byte order".into(),
        ),
        (
            !in_either_order(&session, link_local) && !in_either_order(&asked, link_local),
            "no link-local address is gathered, in either byte order".into(),
        ),
        (
            session == HashSet::from([ip("fd00::1"), ip("2001:db8::7"), ip("192.0.2.10")]),
            "every other address comes back as the host holds it".into(),
        ),
        (
            host_ips(as_held, false, &None, &off_the_mesh(), &both, false) == session,
            "a list read byte for byte gives the same addresses".into(),
        ),
        (
            asked
                == HashSet::from([
                    ip("::1"),
                    ip("127.0.0.1"),
                    ip("fd72:6f6f:6d6c::6441:422"),
                    ip("fd00::1"),
                    ip("2001:db8::7"),
                    ip("192.0.2.10"),
                ]),
            "asked for, the loopback comes as the host holds it, and with no filter the ULA".into(),
        ),
    ]);
    assert!(
        failed.is_empty(),
        "{failed:#?}\nsession: {session:?}\nasked: {asked:?}"
    );
}

#[test]
fn only_the_os_list_on_windows_is_read_reversed() {
    let failed = failed(vec![
        (
            lists_groups_reversed(&Net::new(None)) == cfg!(windows),
            "the OS's list is read reversed on Windows, and on Windows alone".into(),
        ),
        (
            !lists_groups_reversed(&Net::new(Some(NetConfig::default()))),
            "a vnet's list is taken as given".into(),
        ),
    ]);
    assert!(failed.is_empty(), "{failed:#?}");
}
