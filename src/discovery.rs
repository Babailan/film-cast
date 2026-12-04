//! Google Cast device discovery over mDNS (`_googlecast._tcp`).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent};

const SERVICE: &str = "_googlecast._tcp.local.";

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// Stable device id from the TXT record (`id`).
    pub id: String,
    /// Friendly name shown to users (`fn`).
    pub name: String,
    /// Model name (`md`), e.g. "Chromecast", "Google TV Streamer".
    pub model: String,
    pub addr: IpAddr,
    pub port: u16,
}

/// What the device can play without conversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeviceCaps {
    pub hevc: bool,
    pub hevc_10bit: bool,
    pub max_height: u32,
}

impl Device {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.addr, self.port)
    }

    /// Best guess from the model name. Older Chromecasts (1st–3rd gen) and
    /// speaker-class devices lack HEVC; everything recent (Google TV, Android
    /// TV, Chromecast Ultra, TVs with Cast built in) supports it. A wrong guess
    /// is caught by the controller's LOAD fallback to H.264.
    pub fn caps(&self) -> DeviceCaps {
        let m = self.model.to_lowercase();
        let legacy = m == "chromecast"
            || m.contains("chromecast audio")
            || m.contains("google home")
            || m.contains("nest")
            || m.contains("google cast group");
        let ultra = m.contains("ultra");
        if legacy && !ultra {
            DeviceCaps {
                hevc: false,
                hevc_10bit: false,
                max_height: 1080,
            }
        } else {
            DeviceCaps {
                hevc: true,
                hevc_10bit: true,
                max_height: 2160,
            }
        }
    }
}

/// Browse the network for `timeout` and return every Cast device found.
/// Blocking; call from a worker thread or `spawn_blocking`.
pub fn discover(timeout: Duration) -> Result<Vec<Device>> {
    let daemon = ServiceDaemon::new()?;
    let rx = daemon.browse(SERVICE)?;
    let deadline = Instant::now() + timeout;
    let mut found: HashMap<String, Device> = HashMap::new();

    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(event) = rx.recv_timeout(left) else {
            break;
        };
        if let ServiceEvent::ServiceResolved(info) = event {
            let txt = |k: &str| info.get_property_val_str(k).map(str::to_string);
            let Some(addr) = pick_address(info.get_addresses().iter().map(|a| a.to_ip_addr()))
            else {
                continue;
            };
            let id = txt("id").unwrap_or_else(|| info.get_fullname().to_string());
            let name = txt("fn").unwrap_or_else(|| {
                info.get_fullname()
                    .split('.')
                    .next()
                    .unwrap_or("Cast device")
                    .to_string()
            });
            found.insert(
                id.clone(),
                Device {
                    id,
                    name,
                    model: txt("md").unwrap_or_default(),
                    addr,
                    port: info.get_port(),
                },
            );
        }
    }
    let _ = daemon.shutdown();

    let mut devices: Vec<Device> = found.into_values().collect();
    devices.sort_by_key(|a| a.name.to_lowercase());
    Ok(devices)
}

fn pick_address(addrs: impl Iterator<Item = IpAddr>) -> Option<IpAddr> {
    let all: Vec<IpAddr> = addrs.collect();
    all.iter()
        .find(|a| a.is_ipv4())
        .or_else(|| all.first())
        .copied()
}

/// Pick a device by case-insensitive substring of its name, or the only one.
pub fn select<'a>(devices: &'a [Device], name: Option<&str>) -> Option<&'a Device> {
    match name {
        Some(n) => {
            let n = n.to_lowercase();
            devices
                .iter()
                .find(|d| d.name.to_lowercase() == n)
                .or_else(|| devices.iter().find(|d| d.name.to_lowercase().contains(&n)))
        }
        None => devices.first(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(model: &str) -> Device {
        Device {
            id: "x".into(),
            name: "TV".into(),
            model: model.into(),
            addr: [10, 0, 0, 2].into(),
            port: 8009,
        }
    }

    #[test]
    fn caps_by_model() {
        assert!(!dev("Chromecast").caps().hevc);
        assert!(dev("Chromecast Ultra").caps().hevc);
        assert!(dev("Google TV Streamer").caps().hevc);
        assert!(dev("BRAVIA 4K VH2").caps().hevc);
    }
}
