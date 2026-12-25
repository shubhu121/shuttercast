use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;

use shuttercast_core::{DEFAULT_PORT, MEDIA_PORT_USB};

pub const PHONE_PORT: u16 = DEFAULT_PORT;
pub const BULK_PORT: u16 = MEDIA_PORT_USB;
/// Stable local ports for the two cached `adb forward`s (G33/G36).
pub const CONTROL_PORT: u16 = DEFAULT_PORT;
pub const BULK_LOCAL_PORT: u16 = MEDIA_PORT_USB;
const REQUIRED_FORWARDS: [(u16, u16); 2] =
    [(CONTROL_PORT, PHONE_PORT), (BULK_LOCAL_PORT, BULK_PORT)];

static FORWARDS: Mutex<Option<HashMap<String, UsbForwards>>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbForwards {
    pub control: u16,
    pub media: u16,
}

impl UsbForwards {
    pub fn control_addr(self) -> String {
        format!("127.0.0.1:{}", self.control)
    }

    pub fn media_addr(self) -> String {
        format!("127.0.0.1:{}", self.media)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    pub serial: String,
    pub model: String,
    /// TLS control endpoint (`127.0.0.1:<CONTROL_PORT>`).
    pub address: String,
    /// Sealed bulk media endpoint (`127.0.0.1:<BULK_LOCAL_PORT>`).
    pub media_address: String,
}

impl UsbDevice {
    /// Stable identity persisted in `Config::last_address` (G36), never an ephemeral port.
    pub fn identity(&self) -> String {
        identity(&self.serial)
    }
}

pub fn identity(serial: &str) -> String {
    format!("usb:{serial}")
}

pub fn serial_from_identity(value: &str) -> Option<&str> {
    value.strip_prefix("usb:")
}

/// Returns the two `adb forward` local/remote port pairs still missing for `serial`.
fn plan_forwards(existing: &[String], serial: &str) -> Vec<(u16, u16)> {
    REQUIRED_FORWARDS
        .into_iter()
        .filter(|(local, remote)| {
            !existing.iter().any(|line| {
                parse_forward_line(line)
                    .is_some_and(|(s, l, r)| s == serial && l == *local && r == *remote)
            })
        })
        .collect()
}

/// Parses one line of `adb forward --list`: `<serial> tcp:<local> tcp:<remote>`.
fn parse_forward_line(line: &str) -> Option<(String, u16, u16)> {
    let mut fields = line.split_whitespace();
    let serial = fields.next()?.to_string();
    let local = fields.next()?.strip_prefix("tcp:")?.parse().ok()?;
    let remote = fields.next()?.strip_prefix("tcp:")?.parse().ok()?;
    Some((serial, local, remote))
}

fn forward_list() -> Vec<String> {
    Command::new("adb")
        .args(["forward", "--list"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn run_forward(serial: &str, local: u16, remote: u16) -> bool {
    Command::new("adb")
        .args([
            "-s",
            serial,
            "forward",
            &format!("tcp:{local}"),
            &format!("tcp:{remote}"),
        ])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Ensures both cached forwards exist for `serial`, reusing existing mappings.
pub fn forward_with(existing: &[String], serial: &str) -> Option<UsbForwards> {
    if let Some(cached) = FORWARDS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|map| map.get(serial))
        && plan_forwards(existing, serial).is_empty()
    {
        return Some(*cached);
    }
    for (local, remote) in plan_forwards(existing, serial) {
        if !run_forward(serial, local, remote) {
            return None;
        }
    }
    let forwards = UsbForwards {
        control: CONTROL_PORT,
        media: BULK_LOCAL_PORT,
    };
    FORWARDS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(serial.to_string(), forwards);
    Some(forwards)
}

/// Removes the cached forwards for `serial` on teardown.
pub fn remove_forwards(serial: &str) {
    for local in [CONTROL_PORT, BULK_LOCAL_PORT] {
        let _ = Command::new("adb")
            .args(["-s", serial, "forward", "--remove", &format!("tcp:{local}")])
            .output();
    }
    if let Some(map) = FORWARDS.lock().unwrap().as_mut() {
        map.remove(serial);
    }
}

pub fn list() -> Vec<UsbDevice> {
    let Ok(output) = Command::new("adb").args(["devices", "-l"]).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let existing = forward_list();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .skip(1)
        .filter_map(parse_line)
        .filter_map(|(serial, model)| {
            let forwards = forward_with(&existing, &serial)?;
            Some(UsbDevice {
                serial,
                model,
                address: forwards.control_addr(),
                media_address: forwards.media_addr(),
            })
        })
        .collect()
}

fn parse_line(line: &str) -> Option<(String, String)> {
    let mut fields = line.split_whitespace();
    let serial = fields.next()?.to_string();
    if fields.next()? != "device" {
        return None;
    }
    let model = fields
        .find_map(|field| field.strip_prefix("model:"))
        .unwrap_or(&serial)
        .replace('_', " ");
    Some((serial, model))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lines_are_parsed() {
        let line = "1A2B3C4D       device usb:1-3 product:raven model:Pixel_6_Pro device:raven";
        assert_eq!(
            parse_line(line),
            Some(("1A2B3C4D".to_string(), "Pixel 6 Pro".to_string()))
        );
        assert_eq!(parse_line("1A2B3C4D	unauthorized usb:1-3"), None);
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("XYZ device"), Some(("XYZ".into(), "XYZ".into())));
    }

    #[test]
    fn forward_lines_are_parsed() {
        assert_eq!(
            parse_forward_line("138089913100069 tcp:4747 tcp:4747"),
            Some(("138089913100069".into(), 4747, 4747))
        );
        assert_eq!(
            parse_forward_line("138089913100069 tcp:4748 tcp:4748"),
            Some(("138089913100069".into(), 4748, 4748))
        );
        assert_eq!(parse_forward_line("138089913100069 tcp:0"), None);
    }

    #[test]
    fn repeated_forwards_reuse_the_same_ports() {
        let mut existing: Vec<String> = Vec::new();
        for iteration in 0..10 {
            let missing = plan_forwards(&existing, "SERIAL");
            if iteration == 0 {
                assert_eq!(missing, REQUIRED_FORWARDS);
            } else {
                assert!(
                    missing.is_empty(),
                    "reused cached forwards on tick {iteration}"
                );
            }
            for (local, remote) in &missing {
                existing.push(format!("SERIAL tcp:{local} tcp:{remote}"));
            }
            assert!(plan_forwards(&existing, "SERIAL").is_empty());
        }
        // Another device's forwards do not satisfy this serial.
        assert_eq!(plan_forwards(&existing, "OTHER").len(), 2);
    }

    #[test]
    fn usb_identity_is_stable() {
        let device = UsbDevice {
            serial: "138089913100069".into(),
            model: "iQOO".into(),
            address: "127.0.0.1:4747".into(),
            media_address: "127.0.0.1:4748".into(),
        };
        assert_eq!(device.identity(), "usb:138089913100069");
        assert_eq!(
            serial_from_identity(&device.identity()),
            Some("138089913100069")
        );
        assert_eq!(serial_from_identity("192.168.1.20:4747"), None);
    }

    #[test]
    fn listing_without_adb_is_empty() {
        let devices = list();
        assert!(devices.iter().all(|device| !device.address.is_empty()));
    }
}
