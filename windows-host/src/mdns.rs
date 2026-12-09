//! Bonjour advertisement (_sill._tcp.local.) and local address discovery.

use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::collections::HashMap;
use std::net::IpAddr;

/// Return this computer's LAN / VPN addresses, best first (Tailscale 100.64/10, then IPv4, then global IPv6).
pub fn local_addresses() -> Vec<String> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut ranked: Vec<(u8, String)> = Vec::new();
    for iface in ifaces {
        let lower = iface.name.to_lowercase();
        if lower.contains("loopback")
            || lower.contains("vethernet")
            || lower.contains("wsl")
            || lower.contains("docker")
            || lower.contains("virtualbox")
            || lower.contains("vmware")
        {
            continue;
        }
        let ip = iface.ip();
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        match ip {
            IpAddr::V4(v4) => {
                let oct = v4.octets();
                if oct[0] == 169 && oct[1] == 254 {
                    continue; // link-local APIPA
                }
                let is_tailscale = lower.contains("tailscale") || (oct[0] == 100 && (oct[1] & 0xC0) == 64);
                let rank = if is_tailscale { 0 } else { 1 };
                ranked.push((rank, v4.to_string()));
            }
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                if (seg0 & 0xffc0) == 0xfe80 || (seg0 & 0xff00) == 0xff00 {
                    continue; // link-local or multicast
                }
                ranked.push((2, v6.to_string()));
            }
        }
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.dedup_by(|a, b| a.1 == b.1);
    ranked.into_iter().map(|(_, ip)| ip).collect()
}

/// Primary physical Ethernet/Wi-Fi MAC address (`AA:BB:CC:DD:EE:FF`) for Wake-on-LAN.
pub fn primary_mac() -> Option<String> {
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::AF_UNSPEC;

    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buf: Vec<u8> = vec![0u8; size as usize];

    unsafe {
        let mut ret = GetAdaptersAddresses(
            AF_UNSPEC.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut size,
        );
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(size as usize, 0);
            ret = GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
        }
        if ret != 0 {
            return None;
        }

        let mut candidates: Vec<(u8, String)> = Vec::new();
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = &*cur;
            if a.OperStatus == IfOperStatusUp
                && a.PhysicalAddressLength == 6
                && (a.IfType == IF_TYPE_ETHERNET_CSMACD || a.IfType == IF_TYPE_IEEE80211)
            {
                let friendly = a.FriendlyName.to_string().unwrap_or_default().to_lowercase();
                let desc = a.Description.to_string().unwrap_or_default().to_lowercase();
                let skip = friendly.contains("vethernet")
                    || friendly.contains("wsl")
                    || friendly.contains("tailscale")
                    || friendly.contains("loopback")
                    || desc.contains("virtual")
                    || desc.contains("hyper-v")
                    || desc.contains("vmware")
                    || desc.contains("virtualbox")
                    || desc.contains("tailscale")
                    || desc.contains("tap-windows");
                let mac = &a.PhysicalAddress[..6];
                let valid = mac != [0; 6] && mac != [0xFF; 6];
                if !skip && valid {
                    let rank = if a.IfType == IF_TYPE_ETHERNET_CSMACD { 0 } else { 1 };
                    let s = format!(
                        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                    );
                    candidates.push((rank, s));
                }
            }
            cur = a.Next;
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        candidates.into_iter().next().map(|(_, m)| m)
    }
}

pub struct Advertiser {
    daemon: Option<ServiceDaemon>,
    fullname: Option<String>,
    name: String,
    host_name: String,
    port: u16,
}

impl Advertiser {
    pub fn start(name: &str, port: u16, txt: HashMap<String, String>) -> Self {
        let host_raw = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".into());
        let host_clean: String = host_raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let host_name = format!("{}.local.", if host_clean.is_empty() { "windows" } else { &host_clean });

        let daemon = match ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => {
                log::error!("mDNS unavailable ({e}); devices will not discover this computer automatically");
                return Self {
                    daemon: None,
                    fullname: None,
                    name: name.to_string(),
                    host_name,
                    port,
                };
            }
        };

        let mut adv = Self {
            daemon: Some(daemon),
            fullname: None,
            name: name.to_string(),
            host_name,
            port,
        };
        adv.register(txt);
        adv
    }

    fn register(&mut self, txt: HashMap<String, String>) {
        let Some(ref daemon) = self.daemon else { return };
        let addrs: Vec<IpAddr> = local_addresses()
            .into_iter()
            .filter_map(|s| s.parse::<IpAddr>().ok())
            .collect();
        let props: Vec<(&str, &str)> = txt.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let info = match ServiceInfo::new(
            "_sill._tcp.local.",
            &self.name,
            &self.host_name,
            addrs.as_slice(),
            self.port,
            props.as_slice(),
        ) {
            Ok(i) => i.enable_addr_auto(),
            Err(e) => {
                log::error!("mDNS ServiceInfo error: {e}");
                return;
            }
        };
        let fullname = info.get_fullname().to_string();
        match daemon.register(info) {
            Ok(()) => {
                log::info!("advertising \"{}\" (_sill._tcp) on port {}", self.name, self.port);
                self.fullname = Some(fullname);
            }
            Err(e) => log::error!("mDNS register failed: {e}"),
        }
    }

    #[allow(dead_code)]
    pub fn refresh(&mut self, txt: HashMap<String, String>) {
        self.register(txt);
    }

    pub fn stop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            if let Some(fullname) = self.fullname.take() {
                let _ = daemon.unregister(&fullname);
            }
            let _ = daemon.shutdown();
        }
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        self.stop();
    }
}
