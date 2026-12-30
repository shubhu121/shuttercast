use mdns_sd::{Receiver, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use crate::MDNS_SERVICE_TYPE;
use crate::error::{Error, Result};

const TXT_VERSION: &str = "2";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub id: String,
    pub name: String,
    pub code: String,
    pub codecs: Vec<String>,
    pub addresses: Vec<SocketAddr>,
    pub protocol: u16,
}

pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    pub fn start(
        id: &str,
        name: &str,
        codecs: &[String],
        address: IpAddr,
        port: u16,
    ) -> Result<Self> {
        let host = format!(
            "shuttercast-{}.local.",
            id.chars().take(12).collect::<String>()
        );
        let caps = codecs.join(",");
        let ip = address.to_string();
        let properties = txt_properties(id, name, &caps, &ip);
        let info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            name,
            &host,
            address,
            port,
            &properties[..],
        )
        .map_err(|err| Error::Protocol(format!("cannot describe the mDNS service: {err}")))?;
        let fullname = info.get_fullname().to_string();
        let daemon = ServiceDaemon::new()
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))?;
        daemon
            .register(info)
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))?;
        Ok(Self { daemon, fullname })
    }

    pub fn stop(&self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

fn txt_properties<'a>(
    id: &'a str,
    name: &'a str,
    caps: &'a str,
    ip: &'a str,
) -> [(&'a str, &'a str); 5] {
    [
        ("v", TXT_VERSION),
        ("id", id),
        ("name", name),
        ("caps", caps),
        ("ip", ip),
    ]
}

pub struct Browser {
    daemon: ServiceDaemon,
    events: Receiver<ServiceEvent>,
    devices: HashMap<String, DiscoveredDevice>,
}

impl Browser {
    pub fn start() -> Result<Self> {
        let daemon = ServiceDaemon::new()
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))?;
        let events = daemon
            .browse(MDNS_SERVICE_TYPE)
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))?;
        Ok(Self {
            daemon,
            events,
            devices: HashMap::new(),
        })
    }

    pub fn poll(&mut self) -> Vec<DiscoveredDevice> {
        while let Ok(event) = self.events.try_recv() {
            match event {
                ServiceEvent::ServiceResolved(service) => {
                    let device = describe(&service);
                    self.devices
                        .insert(service.get_fullname().to_string(), device);
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    self.devices.remove(&fullname);
                }
                _ => {}
            }
        }
        let mut devices: Vec<_> = self.devices.values().cloned().collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        devices
    }

    pub fn stop(self) {
        let _ = self.daemon.shutdown();
    }
}

fn describe(service: &ResolvedService) -> DiscoveredDevice {
    let port = service.get_port();
    let mut addresses: Vec<SocketAddr> = service
        .get_addresses()
        .iter()
        .map(|address| SocketAddr::new(address.to_ip_addr(), port))
        .collect();
    addresses.sort();
    DiscoveredDevice {
        id: service
            .get_property_val_str("id")
            .unwrap_or_default()
            .to_string(),
        name: service
            .get_property_val_str("name")
            .unwrap_or_else(|| service.get_fullname())
            .to_string(),
        // Pairing codes are intentionally never advertised over mDNS.
        code: String::new(),
        codecs: service
            .get_property_val_str("caps")
            .unwrap_or_default()
            .split(',')
            .filter(|codec| !codec.is_empty())
            .map(str::to_string)
            .collect(),
        protocol: service
            .get_property_val_str("v")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        addresses,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PROTOCOL_VERSION;
    use std::net::Ipv4Addr;

    #[test]
    fn txt_version_is_v2_and_matches_protocol_version() {
        assert_eq!(TXT_VERSION, "2");
        assert_eq!(TXT_VERSION.parse::<u16>().unwrap(), PROTOCOL_VERSION);
    }

    #[test]
    fn describe_exposes_protocol_from_txt_v() {
        let address = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));
        let ip = address.to_string();
        let properties = txt_properties("device-1", "Pixel 9", "h264", &ip);
        let info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "Pixel 9",
            "shuttercast-device.local.",
            address,
            crate::DEFAULT_PORT,
            &properties[..],
        )
        .unwrap();
        let resolved = info.as_resolved_service();
        assert_eq!(resolved.get_property_val_str("ip"), Some("192.168.1.20"));
        assert_eq!(resolved.get_property_val_str("code"), None);
        let device = describe(&resolved);
        assert_eq!(device.protocol, 2);
        assert_eq!(device.id, "device-1");
        assert_eq!(device.name, "Pixel 9");
        assert_eq!(device.code, "");
        assert_eq!(device.codecs, ["h264"]);
        assert_eq!(
            device.addresses,
            [SocketAddr::new(address, crate::DEFAULT_PORT)]
        );
    }

    #[test]
    fn txt_properties_advertise_the_ip_explicitly() {
        let properties = txt_properties("device-2", "Pixel 8", "h264,h265", "10.0.0.42");
        let info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "Pixel 8",
            "shuttercast-device-2.local.",
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 42)),
            crate::DEFAULT_PORT,
            &properties[..],
        )
        .unwrap();
        let resolved = info.as_resolved_service();
        assert_eq!(resolved.get_property_val_str("v"), Some(TXT_VERSION));
        assert_eq!(resolved.get_property_val_str("ip"), Some("10.0.0.42"));
        assert_eq!(resolved.get_property_val_str("code"), None);
    }

    #[test]
    fn missing_or_malformed_txt_version_is_zero() {
        let info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "Old",
            "shuttercast-old.local.",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 21)),
            crate::DEFAULT_PORT,
            &[("v", "not-a-number")][..],
        )
        .unwrap();
        assert_eq!(describe(&info.as_resolved_service()).protocol, 0);
    }
}
