//! Small networking helpers.

use std::net::{IpAddr, UdpSocket};

/// The local address the OS would use to reach `target`. No packets are sent:
/// connecting a UDP socket only selects a route.
pub fn local_ip_towards(target: IpAddr) -> std::io::Result<IpAddr> {
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind)?;
    sock.connect((target, 9))?;
    Ok(sock.local_addr()?.ip())
}
