//! Battery level of Apple Magic Keyboards over Bluetooth.
//!
//! EXPERIMENTAL: written from public sources, never run against a keyboard.
//! The keyboard has a vendor-defined HID collection (usage page 0xFF00) that
//! answers a request for input report 0x90 with `[0x90, status, percent]`.
//! Windows does not turn it into a battery level, so it is asked for here.
//! Sources: Linux `hid-magicmouse` (report 0x90) and the Windows tools
//! fixtan/MagicKeyBattery, HungUnicorn/apple-magic-battery-windows and
//! LesleyMurfin/magic-tray.
//!
//! Keyboards only; Magic Mouse and Trackpad are not read.

use std::time::Instant;

use crate::devices::{Battery, Kind, Reading, Transport};
use crate::hid::{self, Info};

/// Apple's vendor ID over Bluetooth, and its USB one (which older keyboards
/// also use over Bluetooth).
pub const VENDORS: [u16; 2] = [0x004c, 0x05ac];

/// Magic Keyboard models (2015, 2021, 2024).
const KEYBOARDS: [u16; 8] = [0x0267, 0x026c, 0x029a, 0x029c, 0x029f, 0x0320, 0x0321, 0x0322];

const USAGE_PAGE: u16 = 0xff00;
const REPORT_ID: u8 = 0x90;

fn is_battery_collection(info: &Info) -> bool {
    VENDORS.contains(&info.vendor)
        && KEYBOARDS.contains(&info.product)
        && info.usage_page == USAGE_PAGE
        && info.address.is_some()
}

/// The percentage in report 0x90. Zero is what a device that has nothing to
/// say answers, so it counts as no level.
fn level(report: &[u8]) -> Option<u8> {
    match report {
        [REPORT_ID, _status, percent, ..] if (1..=100).contains(percent) => Some(*percent),
        _ => None,
    }
}

/// A reading for a keyboard that gave a level, and nothing otherwise. A
/// collection can be listed while its keyboard is off, and a reading without a
/// level would mark it connected: the Bluetooth list stays in charge then.
fn reading(address: String, level: Option<u8>) -> Option<Reading> {
    // No name: the Bluetooth list has it.
    let mut reading = Reading::new(address, "", Kind::Keyboard, Transport::Bluetooth);
    reading.battery = Battery::Level(level?);
    Some(reading)
}

pub fn read(infos: &[Info], deadline: Instant) -> Vec<Reading> {
    infos
        .iter()
        .filter(|info| is_battery_collection(info))
        .filter_map(|info| {
            if Instant::now() >= deadline {
                return None;
            }
            let level = hid::input_report(info, REPORT_ID).and_then(|report| level(&report));
            reading(info.address.clone()?, level)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_percentage_is_the_third_byte() {
        assert_eq!(level(&[0x90, 0x00, 85]), Some(85));
        assert_eq!(level(&[0x90, 0x04, 46, 0, 0]), Some(46));
        assert_eq!(level(&[0x90, 0x00, 0]), None);
        assert_eq!(level(&[0x90, 0x00, 101]), None);
        assert_eq!(level(&[0x90, 85]), None);
        assert_eq!(level(&[0x47, 0x00, 85]), None);
    }

    #[test]
    fn no_level_means_no_reading() {
        assert!(reading("aabbccddeeff".into(), None).is_none());
        let read = reading("aabbccddeeff".into(), Some(62)).unwrap();
        assert_eq!(read.battery, Battery::Level(62));
    }

    #[test]
    fn only_bluetooth_keyboards_are_asked() {
        let info = |product, usage_page, address: Option<&str>| Info {
            path: vec![0],
            vendor: 0x004c,
            product,
            usage_page,
            usage: 0x0014,
            input_len: 3,
            output_len: 0,
            parent: 0,
            address: address.map(str::to_owned),
        };
        assert!(is_battery_collection(&info(0x0267, 0xff00, Some("aabbccddeeff"))));
        assert!(!is_battery_collection(&info(0x0267, 0x0001, Some("aabbccddeeff"))));
        assert!(!is_battery_collection(&info(0x0267, 0xff00, None)));
        assert!(!is_battery_collection(&info(0x0323, 0xff00, Some("aabbccddeeff"))));
    }
}
