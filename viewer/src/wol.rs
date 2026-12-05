//! Wake-on-LAN: parse MAC addresses, send UDP magic packets across all LAN interfaces,
//! and learn a connected host's hardware MAC address from the OS ARP table.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// Parse a MAC address in `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, or `AABBCCDDEEFF` form.
pub fn parse_mac(input: &str) -> Result<[u8; 6], String> {
    let trimmed = input.trim();
    let bytes: Vec<u8> = if trimmed.contains(':') || trimmed.contains('-') {
        let sep = if trimmed.contains(':') { ':' } else { '-' };
        let parts: Vec<&str> = trimmed.split(sep).collect();
        if parts.len() != 6 {
            return Err("MAC address must have 6 hex pairs (e.g. AA:BB:CC:DD:EE:FF).".into());
        }
        let mut out = Vec::with_capacity(6);
        for p in parts {
            if p.is_empty() || p.len() > 2 {
                return Err("Invalid MAC address format.".into());
            }
            let b = u8::from_str_radix(p, 16).map_err(|_| "Invalid hex byte in MAC address.".to_string())?;
            out.push(b);
        }
        out
    } else if trimmed.len() == 12 {
        let mut out = Vec::with_capacity(6);
        for i in (0..12).step_by(2) {
            let b = u8::from_str_radix(&trimmed[i..i + 2], 16)
                .map_err(|_| "Invalid hex byte in MAC address.".to_string())?;
            out.push(b);
        }
        out
    } else {
        return Err("Enter a MAC address like AA:BB:CC:DD:EE:FF.".into());
    };

    let arr: [u8; 6] = bytes.try_into().unwrap();
    if arr == [0; 6] || arr == [0xFF; 6] {
        return Err("MAC address cannot be all zeros or all FF.".into());
    }
    Ok(arr)
}

pub fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

pub fn normalize_mac(input: &str) -> Result<String, String> {
    parse_mac(input).map(format_mac)
}

/// Build the 102-byte Wake-on-LAN magic packet: 6 x 0xFF followed by 16 x MAC.
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[..6].fill(0xFF);
    for i in 0..16 {
        let off = 6 + i * 6;
        pkt[off..off + 6].copy_from_slice(&mac);
    }
    pkt
}

fn is_tailscale(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64
}

fn extract_ipv4(addr: &str) -> Option<Ipv4Addr> {
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return match sa.ip() {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(v6) => v6.to_ipv4_mapped(),
        };
    }
    let host = addr
        .strip_prefix('[')
        .and_then(|s| s.split(']').next())
        .or_else(|| addr.rsplit_once(':').map(|(h, _)| h))
        .unwrap_or(addr);
    let host = host.strip_prefix("::ffff:").unwrap_or(host);
    host.parse::<Ipv4Addr>().ok()
}

/// Send Wake-on-LAN magic packets to `mac_str` across global broadcast and every local IPv4 subnet.
pub fn send_wake(mac_str: &str, last_address: Option<&str>) -> Result<String, String> {
    let mac = parse_mac(mac_str)?;
    let canon = format_mac(mac);
    let pkt = magic_packet(mac);
    let mut sent = 0usize;

    // 1. Send via every local LAN IPv4 interface to its directed subnet broadcast + 255.255.255.255.
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                if ip.is_loopback() || ip.is_link_local() || is_tailscale(ip) {
                    continue;
                }
                if let Ok(sock) = UdpSocket::bind((ip, 0)) {
                    let _ = sock.set_broadcast(true);
                    let bcast = v4.broadcast.unwrap_or_else(|| {
                        let ip_u = u32::from(ip);
                        let mask_u = u32::from(v4.netmask);
                        Ipv4Addr::from(ip_u | !mask_u)
                    });
                    for port in [9u16, 7u16] {
                        if sock.send_to(&pkt, (bcast, port)).is_ok() {
                            sent += 1;
                        }
                        if sock.send_to(&pkt, (Ipv4Addr::BROADCAST, port)).is_ok() {
                            sent += 1;
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback / extra target from default route and last known IPv4 address.
    if let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        let _ = sock.set_broadcast(true);
        for port in [9u16, 7u16] {
            if sock.send_to(&pkt, (Ipv4Addr::BROADCAST, port)).is_ok() {
                sent += 1;
            }
        }
        if let Some(ip) = last_address.and_then(extract_ipv4) {
            if !ip.is_loopback() && !is_tailscale(ip) {
                let o = ip.octets();
                let bcast24 = Ipv4Addr::new(o[0], o[1], o[2], 255);
                if sock.send_to(&pkt, (bcast24, 9)).is_ok() {
                    sent += 1;
                }
                if sock.send_to(&pkt, (ip, 9)).is_ok() {
                    sent += 1;
                }
            }
        }
    }

    if sent == 0 {
        return Err("Could not send Wake-on-LAN packet on any network interface.".into());
    }
    log::info!("sent Wake-on-LAN magic packet for {canon} ({sent} UDP datagrams)");
    Ok(canon)
}

/// Look up the peer's Ethernet/Wi-Fi MAC address in the OS ARP cache after connecting on the LAN.
pub fn lookup_arp_mac(peer_addr: &str) -> Option<String> {
    let ip = extract_ipv4(peer_addr)?;
    if ip.is_loopback() || is_tailscale(ip) {
        return None;
    }
    let ip_s = ip.to_string();

    #[cfg(target_os = "linux")]
    {
        let table = std::fs::read_to_string("/proc/net/arp").ok()?;
        parse_linux_arp(&table, &ip_s)
    }

    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/arp")
            .args(["-n", &ip_s])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_arp_output(&String::from_utf8_lossy(&out.stdout), &ip_s)
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("arp")
            .args(["-a", &ip_s])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_arp_output(&String::from_utf8_lossy(&out.stdout), &ip_s)
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_arp(contents: &str, ip: &str) -> Option<String> {
    for line in contents.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 && cols[0] == ip {
            if let Ok(m) = normalize_mac(cols[3]) {
                return Some(m);
            }
        }
    }
    None
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn parse_arp_output(output: &str, ip: &str) -> Option<String> {
    for line in output.lines() {
        if !line.contains(ip) {
            continue;
        }
        for tok in line.split_whitespace() {
            let clean = tok.trim_matches(|c: char| !c.is_ascii_hexdigit() && c != ':' && c != '-');
            if clean.matches(':').count() == 5 || clean.matches('-').count() == 5 {
                if let Ok(m) = normalize_mac(clean) {
                    return Some(m);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_mac() {
        assert_eq!(normalize_mac("aa:bb:cc:dd:ee:ff").unwrap(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(normalize_mac("a-b-c-d-e-f").unwrap(), "0A:0B:0C:0D:0E:0F");
        assert_eq!(normalize_mac("112233445566").unwrap(), "11:22:33:44:55:66");
        assert!(parse_mac("00:00:00:00:00:00").is_err());
        assert!(parse_mac("FF:FF:FF:FF:FF:FF").is_err());
        assert!(parse_mac("not-a-mac").is_err());
    }

    #[test]
    fn builds_valid_magic_packet() {
        let mac = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
        let pkt = magic_packet(mac);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..12 + i * 6], &mac);
        }
    }

    #[test]
    fn parses_arp_tables() {
        let linux = "IP address       HW type     Flags       HW address            Mask     Device\n\
                     192.168.1.42     0x1         0x2         aa:bb:cc:dd:ee:01     *        eth0\n";
        assert_eq!(parse_linux_arp(linux, "192.168.1.42").as_deref(), Some("AA:BB:CC:DD:EE:01"));

        let macos = "? (192.168.1.42) at a:1b:2:3c:4:5d on en0 ifscope [ethernet]";
        assert_eq!(parse_arp_output(macos, "192.168.1.42").as_deref(), Some("0A:1B:02:3C:04:5D"));

        let win = "Interface: 192.168.1.10 --- 0x8\n\
                   Internet Address      Physical Address      Type\n\
                   192.168.1.42          14-ab-c5-01-22-33     dynamic\n";
        assert_eq!(parse_arp_output(win, "192.168.1.42").as_deref(), Some("14:AB:C5:01:22:33"));
    }
}
