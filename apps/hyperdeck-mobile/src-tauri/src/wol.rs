use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

pub fn parse_mac(mac: &str) -> Option<[u8; 6]> {
    let hex: String = mac
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    if hex.len() != 12 {
        return None;
    }
    let mut out = [0u8; 6];
    for i in 0..6 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    if out.iter().all(|&b| b == 0) {
        return None;
    }
    Some(out)
}

pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0xffu8; 102];
    for i in 0..16 {
        let start = 6 + i * 6;
        pkt[start..start + 6].copy_from_slice(&mac);
    }
    pkt
}

pub fn send_wake_burst(macs: &[String], host_hints: &[String]) -> bool {
    let parsed: Vec<[u8; 6]> = macs.iter().filter_map(|m| parse_mac(m)).collect();
    if parsed.is_empty() {
        return false;
    }
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return false;
    };
    if sock.set_broadcast(true).is_err() {
        return false;
    }

    let mut targets: Vec<Ipv4Addr> = vec![Ipv4Addr::BROADCAST];
    for h in host_hints {
        if let Ok(ip) = h.trim().parse::<Ipv4Addr>() {
            let oct = ip.octets();
            if oct[0] != 127 {
                let subnet_bcast = Ipv4Addr::new(oct[0], oct[1], oct[2], 255);
                if !targets.contains(&subnet_bcast) {
                    targets.push(subnet_bcast);
                }
            }
        }
    }

    let mut sent_any = false;
    for mac in parsed {
        let pkt = build_magic_packet(mac);
        for ip in &targets {
            for port in [9u16, 7u16] {
                if sock.send_to(&pkt, SocketAddr::from((*ip, port))).is_ok() {
                    sent_any = true;
                }
            }
        }
    }
    sent_any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_magic_packet() {
        let mac = parse_mac("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(mac, [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        let pkt = build_magic_packet(mac);
        assert_eq!(&pkt[0..6], &[0xff; 6]);
        assert_eq!(&pkt[6..12], &mac);
        assert_eq!(&pkt[96..102], &mac);
    }
}
