#[cfg(test)]
mod util_test;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use stun::agent::*;
use stun::attributes::*;
use stun::integrity::*;
use stun::message::*;
use stun::textattrs::*;
use stun::xoraddr::*;
use tokio::time::Duration;
use util::vnet::interface::Interface;
use util::vnet::net::*;
use util::Conn;

use crate::agent::agent_config::{InterfaceFilterFn, IpFilterFn};
use crate::error::*;
use crate::network_type::*;

pub fn create_addr(_network: NetworkType, ip: IpAddr, port: u16) -> SocketAddr {
    /*if network.is_tcp(){
        return &net.TCPAddr{IP: ip, Port: port}
    default:
        return &net.UDPAddr{IP: ip, Port: port}
    }*/
    SocketAddr::new(ip, port)
}

pub fn assert_inbound_username(m: &Message, expected_username: &str) -> Result<()> {
    let mut username = Username::new(ATTR_USERNAME, String::new());
    username.get_from(m)?;

    if username.to_string() != expected_username {
        return Err(Error::Other(format!(
            "{:?} expected({}) actual({})",
            Error::ErrMismatchUsername,
            expected_username,
            username,
        )));
    }

    Ok(())
}

pub fn assert_inbound_message_integrity(m: &mut Message, key: &[u8]) -> Result<()> {
    let message_integrity_attr = MessageIntegrity(key.to_vec());
    Ok(message_integrity_attr.check(m)?)
}

/// Initiates a stun requests to `server_addr` using conn, reads the response and returns the
/// `XORMappedAddress` returned by the stun server.
/// Adapted from stun v0.2.
pub async fn get_xormapped_addr(
    conn: &Arc<dyn Conn + Send + Sync>,
    server_addr: SocketAddr,
    deadline: Duration,
) -> Result<XorMappedAddress> {
    let resp = stun_request(conn, server_addr, deadline).await?;
    let mut addr = XorMappedAddress::default();
    addr.get_from(&resp)?;
    Ok(addr)
}

const MAX_MESSAGE_SIZE: usize = 1280;

pub async fn stun_request(
    conn: &Arc<dyn Conn + Send + Sync>,
    server_addr: SocketAddr,
    deadline: Duration,
) -> Result<Message> {
    let mut request = Message::new();
    request.build(&[Box::new(BINDING_REQUEST), Box::new(TransactionId::new())])?;

    conn.send_to(&request.raw, server_addr).await?;
    let mut bs = vec![0_u8; MAX_MESSAGE_SIZE];
    let (n, _) = if deadline > Duration::from_secs(0) {
        match tokio::time::timeout(deadline, conn.recv_from(&mut bs)).await {
            Ok(result) => match result {
                Ok((n, addr)) => (n, addr),
                Err(err) => return Err(Error::Other(err.to_string())),
            },
            Err(err) => return Err(Error::Other(err.to_string())),
        }
    } else {
        conn.recv_from(&mut bs).await?
    };

    let mut res = Message::new();
    res.raw = bs[..n].to_vec();
    res.decode()?;

    Ok(res)
}

pub async fn local_interfaces(
    vnet: &Arc<Net>,
    interface_filter: &Option<InterfaceFilterFn>,
    ip_filter: &Option<IpFilterFn>,
    network_types: &[NetworkType],
    include_loopback: bool,
) -> HashSet<IpAddr> {
    host_ips(
        vnet.get_interfaces().await,
        lists_groups_reversed(vnet),
        interface_filter,
        ip_filter,
        network_types,
        include_loopback,
    )
}

/// Roomler patch (#4947): does `vnet`'s interface list hold each IPv6 address
/// with the two bytes of every 16-bit group swapped? The OS's list on Windows
/// does. webrtc-util 0.10.0 builds each IPv6 address there from `in6_addr`
/// read as eight words in the host's byte order
/// (`(*in6_addr.sin6_addr.u.Word()).into()`, `src/ifaces/ffi/windows/mod.rs:267`),
/// and Windows is little-endian: `::1` is listed as `::100`, `fe80::…` as
/// `80fe::…`, the overlay's `fd72:6f6f:6d6c::…` as `72fd:6f6f:6c6d::…`. No
/// such address is the host's, so every IPv6 bind failed with 10049
/// (WSAEADDRNOTAVAIL) and a Windows agent gathered no IPv6 host candidate,
/// while the loopback rule and the address filters judged an address the
/// host does not hold. A vnet's list holds its addresses as they were given,
/// and Linux and macOS read `getifaddrs`, byte for byte.
pub(crate) fn lists_groups_reversed(vnet: &Net) -> bool {
    cfg!(all(windows, target_endian = "little")) && !vnet.is_virtual()
}

/// Roomler patch (#4947): `ip` as the host holds it, read from a list that
/// [`lists_groups_reversed`]: each 16-bit group of an IPv6 address gets its
/// two bytes back in order. An IPv4 address is read right on every OS.
pub(crate) fn host_order(ip: IpAddr, groups_reversed: bool) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if groups_reversed => {
            IpAddr::V6(Ipv6Addr::from(v6.segments().map(u16::swap_bytes)))
        }
        ip => ip,
    }
}

/// Roomler patch (#4947): a link-local IPv6 address (`fe80::/10`) gets no host
/// candidate, on any OS. The list drops its scope, so it would be bound with
/// none, which Linux refuses (EINVAL); RFC 8445 §5.1.1.1 leaves it out next
/// to a privacy address, and browsers do not offer one.
fn is_ipv6_link_local(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80)
}

/// Roomler patch (#4947): [`local_interfaces`] over a list already read. Each
/// address is put in the host's byte order before the loopback rule, the
/// link-local rule and the filters judge it.
pub(crate) fn host_ips(
    interfaces: Vec<Interface>,
    groups_reversed: bool,
    interface_filter: &Option<InterfaceFilterFn>,
    ip_filter: &Option<IpFilterFn>,
    network_types: &[NetworkType],
    include_loopback: bool,
) -> HashSet<IpAddr> {
    let mut ips = HashSet::new();

    let (mut ipv4requested, mut ipv6requested) = (false, false);
    for typ in network_types {
        if typ.is_ipv4() {
            ipv4requested = true;
        }
        if typ.is_ipv6() {
            ipv6requested = true;
        }
    }

    for iface in interfaces {
        if let Some(filter) = interface_filter {
            if !filter(iface.name()) {
                continue;
            }
        }

        for ipnet in iface.addrs() {
            let ipaddr = host_order(ipnet.addr(), groups_reversed);

            if (!ipaddr.is_loopback() || include_loopback)
                && !is_ipv6_link_local(&ipaddr)
                && ((ipv4requested && ipaddr.is_ipv4()) || (ipv6requested && ipaddr.is_ipv6()))
                && ip_filter
                    .as_ref()
                    .map(|filter| filter(ipaddr))
                    .unwrap_or(true)
            {
                ips.insert(ipaddr);
            }
        }
    }

    ips
}

pub async fn listen_udp_in_port_range(
    vnet: &Arc<Net>,
    port_max: u16,
    port_min: u16,
    laddr: SocketAddr,
) -> Result<Arc<dyn Conn + Send + Sync>> {
    if laddr.port() != 0 || (port_min == 0 && port_max == 0) {
        return Ok(vnet.bind(laddr).await?);
    }
    let i = if port_min == 0 { 1 } else { port_min };
    let j = if port_max == 0 { 0xFFFF } else { port_max };
    if i > j {
        return Err(Error::ErrPort);
    }

    let port_start = rand::random::<u16>() % (j - i + 1) + i;
    let mut port_current = port_start;
    loop {
        let laddr = SocketAddr::new(laddr.ip(), port_current);
        match vnet.bind(laddr).await {
            Ok(c) => return Ok(c),
            Err(err) => log::debug!("failed to listen {}: {}", laddr, err),
        };

        port_current += 1;
        if port_current > j {
            port_current = i;
        }
        if port_current == port_start {
            break;
        }
    }

    Err(Error::ErrPort)
}
