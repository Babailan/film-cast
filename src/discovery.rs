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

/// Find every Cast device on the network within about `timeout`.
/// Blocking; call from a worker thread or `spawn_blocking`.
///
/// Two methods run side by side and are merged by address:
/// - mDNS (`_googlecast._tcp`), the standard way, which gives the model name;
/// - a scan of the local /24 for the Cast port, which needs only outgoing
///   connections. It finds devices whose mDNS replies never arrive: Windows
///   Firewall drops them when the Wi-Fi is set to Public and the program has
///   no rule for that profile, and some TVs stop answering mDNS for a while.
pub fn discover(timeout: Duration) -> Result<Vec<Device>> {
    let started = std::time::Instant::now();
    let scan = std::thread::spawn(scan_subnet);
    let mut devices = match discover_mdns(timeout) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("mDNS discovery failed: {e:#}");
            Vec::new()
        }
    };
    for d in scan.join().unwrap_or_default() {
        if !devices.iter().any(|m| m.addr == d.addr) {
            tracing::debug!("found by port scan only: {} at {}", d.name, d.addr);
            devices.push(d);
        }
    }
    devices.sort_by_key(|a| a.name.to_lowercase());
    let list: Vec<String> = devices
        .iter()
        .map(|d| format!("{} ({}, {})", d.name, d.addr, d.model))
        .collect();
    tracing::info!(
        "found {} Cast device(s) in {:.1}s: {}",
        devices.len(),
        started.elapsed().as_secs_f64(),
        list.join(", ")
    );
    Ok(devices)
}

const CAST_PORT: u16 = 8009;
/// Unauthenticated device-info endpoint every Cast receiver serves.
const INFO_PORT: u16 = 8008;

/// Cast devices on this computer's /24 network (the network of the default
/// route). Connects to port 8009 on every address, then asks the ones that
/// answer for their name. Takes about a second.
fn scan_subnet() -> Vec<Device> {
    let Ok(IpAddr::V4(me)) = crate::net::local_ip_towards(IpAddr::from([8, 8, 8, 8])) else {
        return Vec::new();
    };
    let [a, b, c, _] = me.octets();
    let hosts: Vec<std::net::Ipv4Addr> = (1..=254u8)
        .map(|d| std::net::Ipv4Addr::new(a, b, c, d))
        .filter(|ip| *ip != me)
        .collect();

    let open: Vec<IpAddr> = std::thread::scope(|s| {
        let workers: Vec<_> = hosts
            .chunks(16)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .filter(|ip| {
                            let addr = SocketAddr::new(IpAddr::V4(**ip), CAST_PORT);
                            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(400))
                                .is_ok()
                        })
                        .map(|ip| IpAddr::V4(*ip))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });

    open.into_iter()
        .map(|addr| {
            let info = device_info(addr);
            let get = |k: &str| {
                info.as_ref()
                    .and_then(|v| v.get(k))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            };
            Device {
                // mDNS ids are the SSDP UDN without dashes.
                id: get("ssdp_udn")
                    .map(|u| u.replace('-', ""))
                    .unwrap_or_else(|| addr.to_string()),
                name: get("name").unwrap_or_else(|| format!("Cast device {addr}")),
                // Not in eureka_info; empty means "modern device" in caps().
                model: String::new(),
                addr,
                port: CAST_PORT,
            }
        })
        .collect()
}

/// `GET http://addr:8008/setup/eureka_info` as JSON.
fn device_info(addr: IpAddr) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    let timeout = Duration::from_millis(1500);
    let mut s =
        std::net::TcpStream::connect_timeout(&SocketAddr::new(addr, INFO_PORT), timeout).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    // HTTP/1.1: receivers drop HTTP/1.0 requests unanswered, and keep the
    // connection open despite `Connection: close`, so read Content-Length bytes.
    write!(
        s,
        "GET /setup/eureka_info?params=name,ssdp_udn HTTP/1.1\r\nHost: {addr}:{INFO_PORT}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(body) = http_body(&data) {
            return serde_json::from_slice(body).ok();
        }
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) if data.len() + n <= 256 * 1024 => data.extend_from_slice(&buf[..n]),
            Ok(_) => return None,
        }
    }
    serde_json::from_slice(&data[find(&data, b"\r\n\r\n")? + 4..]).ok()
}

/// The body of a complete HTTP response with Content-Length, or None while
/// more bytes are needed.
fn http_body(data: &[u8]) -> Option<&[u8]> {
    let end = find(data, b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))?
        .trim()
        .parse()
        .ok()?;
    data.get(end..end + len)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn discover_mdns(timeout: Duration) -> Result<Vec<Device>> {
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
    Ok(found.into_values().collect())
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
    fn http_body_waits_for_content_length() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length:13\r\nContent-Type:application/json\r\n\r\n";
        let mut r = head.to_vec();
        r.extend_from_slice(b"{\"name\":\"TV");
        assert_eq!(http_body(&r), None);
        r.extend_from_slice(b"\"}");
        assert_eq!(http_body(&r), Some(&b"{\"name\":\"TV\"}"[..]));
    }

    #[test]
    fn caps_by_model() {
        assert!(!dev("Chromecast").caps().hevc);
        assert!(dev("Chromecast Ultra").caps().hevc);
        assert!(dev("Google TV Streamer").caps().hevc);
        assert!(dev("BRAVIA 4K VH2").caps().hevc);
    }
}
