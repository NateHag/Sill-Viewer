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
        if let (Some(daemon), Some(fullname)) = (self.daemon.take(), self.fullname.take()) {
            let _ = daemon.unregister(&fullname);
            let _ = daemon.shutdown();
        }
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        self.stop();
    }
}
