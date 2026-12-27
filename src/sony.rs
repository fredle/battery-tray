//! PlayStation DualSense and DualShock 4 controllers, from their HID input
//! reports (layout from Linux's `hid-playstation` driver).
//!
//! | controller | link | report | status byte |
//! |---|---|---|---|
//! | DualShock 4 | USB, Sony wireless adapter | 0x01, 64 bytes | 30 |
//! | DualShock 4 | Bluetooth | 0x11, 78 bytes | 32 |
//! | DualSense | USB | 0x01, 64 bytes | 53 |
//! | DualSense | Bluetooth | 0x31, 78 bytes | 54 |
//!
//! DualShock 4 status: low nibble the level in tens (0-10; 11 with the
//! cable in means full), bit 0x10 the USB cable. DualSense status: low
//! nibble the level in tens, high nibble 0 discharging, 1 charging, 2 full,
//! anything else an error. Levels are `Precision::Tens`.
//!
//! Over Bluetooth both controllers start in a basic mode (report 0x01,
//! without the battery) and only switch to the full reports when a program
//! asks for the calibration feature report (Steam, DS4Windows and Linux's
//! driver all do). Without that there is no level to show, and people asked
//! for one, so a controller found in basic mode is asked (and, if the
//! request fails, again after half a minute). It stays in full mode until it
//! disconnects; Windows still gets the same input from it. Basic reports
//! sent before the switch are still queued afterwards and are skipped.
//!
//! Collections are opened read-only; the feature-report read is the only
//! request made, and nothing is ever written.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::devices::{Battery, Kind, Precision, Reading, Transport};
use crate::hid::{Device, Info};

pub const VENDOR: u16 = 0x054c;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    DualShock4,
    DualSense,
}

/// The controller model and name for a product ID, and whether it is the
/// DualShock 4 wireless adapter.
pub fn model(product: u16) -> Option<(Model, &'static str, bool)> {
    match product {
        0x05c4 | 0x09cc => Some((Model::DualShock4, "DUALSHOCK 4", false)),
        0x0ba0 => Some((Model::DualShock4, "DUALSHOCK 4", true)),
        0x0ce6 => Some((Model::DualSense, "DualSense", false)),
        0x0df2 => Some((Model::DualSense, "DualSense Edge", false)),
        _ => None,
    }
}

/// What one input report says about the battery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// Level in tens of percent, and charging.
    Level(u8, bool),
    /// A basic Bluetooth report, without the battery.
    Basic,
    /// The controller reported a charging error, or a value out of range.
    Error,
    /// The adapter has no controller connected.
    NoController,
}

/// Decodes one input report; `None` if it is not one of the known ones.
pub fn parse(model: Model, bluetooth: bool, dongle: bool, report: &[u8]) -> Option<Report> {
    let id = *report.first()?;
    let at = match (model, bluetooth, id) {
        (_, true, 0x01) => return Some(Report::Basic),
        (Model::DualShock4, false, 0x01) => 30,
        (Model::DualShock4, true, 0x11) => 32,
        (Model::DualSense, false, 0x01) => 53,
        (Model::DualSense, true, 0x31) => 54,
        _ => return None,
    };
    let status = *report.get(at)?;
    let level = status & 0x0f;
    Some(match model {
        Model::DualShock4 => {
            // The second status byte's bit 0x04: the adapter has lost its controller.
            if dongle && report.get(at + 1).is_some_and(|s| s & 0x04 != 0) {
                return Some(Report::NoController);
            }
            let cable = status & 0x10 != 0;
            match (cable, level) {
                (true, 0..=10) => Report::Level(level * 10, true),
                (true, 11) => Report::Level(100, false),
                (false, 0..=10) => Report::Level(level * 10, false),
                _ => Report::Error,
            }
        }
        Model::DualSense => match (status >> 4, level) {
            (0, 0..=10) => Report::Level(level * 10, false),
            (1, 0..=10) => Report::Level(level * 10, true),
            (2, _) => Report::Level(100, false),
            _ => Report::Error,
        },
    })
}

/// How long to wait for a report from one controller. They send hundreds
/// a second, so this is only reached when one is not sending at all.
const WAIT: Duration = Duration::from_millis(150);

/// The calibration feature report, the same id and size on both controllers
/// over Bluetooth (as `hid-playstation` reads it). Asking for it is what
/// switches the controller to its full reports.
const CALIBRATION_REPORT: u8 = 0x05;
const CALIBRATION_LEN: usize = 41;

/// How long to wait for the first full report after the switch.
const SWITCH_WAIT: Duration = Duration::from_millis(400);

/// After a refused request the controller is left alone this long, so one
/// that keeps refusing is not poked on every poll. A request that worked
/// holds nothing back: a controller back in basic mode has reconnected.
const SWITCH_RETRY: Duration = Duration::from_secs(30);

/// When each controller last refused to switch, by address.
type Refusals = HashMap<String, Instant>;

/// An open controller, as far as reading its battery goes.
trait Pad {
    /// The next input report, or `None` by `until`.
    fn report(&mut self, until: Instant) -> Option<Vec<u8>>;
    /// Asks for the full reports; false if the request failed.
    fn switch(&mut self) -> bool;
}

impl Pad for Device {
    fn report(&mut self, until: Instant) -> Option<Vec<u8>> {
        self.read(until)
    }

    fn switch(&mut self) -> bool {
        self.get_feature(CALIBRATION_REPORT, CALIBRATION_LEN).is_some()
    }
}

/// The first report a controller sends that this module knows.
fn first_report(pad: &mut impl Pad, model: Model, bluetooth: bool, dongle: bool, deadline: Instant) -> Option<Report> {
    let until = (Instant::now() + WAIT).min(deadline);
    // A few reports in, in case the first is not the kind we know.
    for _ in 0..4 {
        let report = pad.report(until)?;
        if let Some(parsed) = parse(model, bluetooth, dongle, &report) {
            return Some(parsed);
        }
    }
    None
}

/// The first full report after a switch. Windows queues input reports, so
/// basic ones from before it come first and are skipped, however many.
fn full_report(pad: &mut impl Pad, model: Model, deadline: Instant) -> Option<Report> {
    let until = (Instant::now() + SWITCH_WAIT).min(deadline);
    loop {
        let report = pad.report(until)?;
        match parse(model, true, false, &report) {
            Some(Report::Basic) | None if Instant::now() < until => {}
            Some(Report::Basic) | None => return None,
            full => return full,
        }
    }
}

/// What the controller at `address` (Bluetooth only) says, switching it to
/// full reports first if need be. `Basic` or `None` mean no level this time.
fn level(
    pad: &mut impl Pad,
    model: Model,
    address: Option<&str>,
    dongle: bool,
    deadline: Instant,
    refused: &mut Refusals,
) -> Option<Report> {
    let result = first_report(pad, model, address.is_some(), dongle, deadline);
    let Some(address) = address else {
        return result;
    };
    if result != Some(Report::Basic) || refused.get(address).is_some_and(|at| at.elapsed() < SWITCH_RETRY) {
        return result;
    }
    if !pad.switch() {
        refused.insert(address.to_string(), Instant::now());
        return result;
    }
    refused.remove(address);
    full_report(pad, model, deadline)
}

pub fn read(infos: &[Info], deadline: Instant) -> Vec<Reading> {
    static REFUSED: Mutex<Option<Refusals>> = Mutex::new(None);
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    let refused = refused.get_or_insert_with(Refusals::new);
    let mut readings: Vec<Reading> = Vec::new();
    for info in infos {
        if info.vendor != VENDOR || info.usage_page != 0x01 || info.usage != 0x05 {
            continue;
        }
        let Some((model, name, dongle)) = model(info.product) else {
            continue;
        };
        let bluetooth = info.address.is_some();
        let mut result = None;
        if Instant::now() < deadline
            && let Some(mut device) = Device::open(info, false)
        {
            result = level(&mut device, model, info.address.as_deref(), dongle, deadline, refused);
        }
        if result == Some(Report::NoController) {
            continue;
        }
        let id = match &info.address {
            Some(address) => address.clone(),
            None => {
                let base = format!("sony-{:04x}", info.product);
                let same = readings.iter().filter(|r| r.id.starts_with(&base)).count();
                if same == 0 { base } else { format!("{base}-{}", same + 1) }
            }
        };
        let transport = match (bluetooth, dongle) {
            (true, _) => Transport::Bluetooth,
            (false, true) => Transport::Receiver,
            (false, false) => Transport::Usb,
        };
        let mut reading = Reading::new(id, name, Kind::Gamepad, transport);
        match result {
            Some(Report::Level(level, charging)) => {
                reading.battery = Battery::Level(level);
                reading.precision = Precision::Tens;
                reading.charging = Some(charging);
            }
            _ => reading.battery = Battery::Unreadable,
        }
        readings.push(reading);
    }
    readings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(id: u8, len: usize, at: usize, status: u8) -> Vec<u8> {
        let mut r = vec![0u8; len];
        r[0] = id;
        r[at] = status;
        r
    }

    #[test]
    fn dualsense_usb_and_bluetooth() {
        // USB, discharging, level 7.
        assert_eq!(parse(Model::DualSense, false, false, &report(0x01, 64, 53, 0x07)), Some(Report::Level(70, false)));
        // USB, charging, level 3.
        assert_eq!(parse(Model::DualSense, false, false, &report(0x01, 64, 53, 0x13)), Some(Report::Level(30, true)));
        // Full.
        assert_eq!(parse(Model::DualSense, false, false, &report(0x01, 64, 53, 0x2a)), Some(Report::Level(100, false)));
        // Bluetooth full report: status one byte later.
        assert_eq!(parse(Model::DualSense, true, false, &report(0x31, 78, 54, 0x15)), Some(Report::Level(50, true)));
        // Temperature or charging errors are not levels.
        assert_eq!(parse(Model::DualSense, false, false, &report(0x01, 64, 53, 0xa5)), Some(Report::Error));
        assert_eq!(parse(Model::DualSense, false, false, &report(0x01, 64, 53, 0xf5)), Some(Report::Error));
        assert_eq!(parse(Model::DualSense, false, false, &report(0x01, 64, 53, 0x0c)), Some(Report::Error));
    }

    #[test]
    fn dualshock4_usb_and_bluetooth() {
        // On battery, level 6.
        assert_eq!(parse(Model::DualShock4, true, false, &report(0x11, 78, 32, 0x06)), Some(Report::Level(60, false)));
        // Cable in, level 4: charging.
        assert_eq!(parse(Model::DualShock4, false, false, &report(0x01, 64, 30, 0x14)), Some(Report::Level(40, true)));
        // Cable in, 11: full.
        assert_eq!(parse(Model::DualShock4, false, false, &report(0x01, 64, 30, 0x1b)), Some(Report::Level(100, false)));
        // Cable in, 14/15: unknown.
        assert_eq!(parse(Model::DualShock4, false, false, &report(0x01, 64, 30, 0x1e)), Some(Report::Error));
        // The adapter with no controller.
        let mut lost = report(0x01, 64, 30, 0x05);
        lost[31] = 0x04;
        assert_eq!(parse(Model::DualShock4, false, true, &lost), Some(Report::NoController));
        assert_eq!(parse(Model::DualShock4, false, false, &lost), Some(Report::Level(50, false)));
    }

    /// Plays back input reports; the first `before` of them arrive before
    /// any switch request.
    struct Fake {
        reports: std::collections::VecDeque<Vec<u8>>,
        switch_works: bool,
        switches: u32,
    }

    impl Fake {
        fn new(basic: usize, switch_works: bool) -> Fake {
            let mut reports: std::collections::VecDeque<_> = (0..basic).map(|_| report(0x01, 10, 9, 0)).collect();
            reports.push_back(report(0x31, 78, 54, 0x07));
            Fake { reports, switch_works, switches: 0 }
        }
    }

    impl Pad for Fake {
        fn report(&mut self, _until: Instant) -> Option<Vec<u8>> {
            self.reports.pop_front()
        }

        fn switch(&mut self) -> bool {
            self.switches += 1;
            self.switch_works
        }
    }

    fn level_of(pad: &mut Fake, refused: &mut Refusals) -> Option<Report> {
        let deadline = Instant::now() + Duration::from_secs(5);
        level(pad, Model::DualSense, Some("aabbccddeeff"), false, deadline, refused)
    }

    #[test]
    fn queued_basic_reports_are_skipped_after_the_switch() {
        // One read before the switch, then a full queue of older basic ones.
        let mut pad = Fake::new(33, true);
        assert_eq!(level_of(&mut pad, &mut Refusals::new()), Some(Report::Level(70, false)));
        assert_eq!(pad.switches, 1);
    }

    #[test]
    fn a_switch_that_never_takes_effect_gives_no_level() {
        let mut pad = Fake::new(3, true);
        pad.reports.pop_back();
        assert_eq!(level_of(&mut pad, &mut Refusals::new()), None);
    }

    #[test]
    fn only_a_refused_switch_is_held_back() {
        let mut refused = Refusals::new();
        let mut pad = Fake::new(2, false);
        assert_eq!(level_of(&mut pad, &mut refused), Some(Report::Basic));
        assert_eq!(level_of(&mut pad, &mut refused), Some(Report::Basic));
        assert_eq!(pad.switches, 1);
        // Once the wait is over it is asked again.
        let Some(long_ago) = Instant::now().checked_sub(SWITCH_RETRY) else { return };
        refused.insert("aabbccddeeff".to_string(), long_ago);
        let mut pad = Fake::new(1, true);
        assert_eq!(level_of(&mut pad, &mut refused), Some(Report::Level(70, false)));
        // Reconnected straight after: asked again at once.
        let mut pad = Fake::new(1, true);
        assert_eq!(level_of(&mut pad, &mut refused), Some(Report::Level(70, false)));
        assert_eq!(pad.switches, 1);
    }

    #[test]
    fn basic_bluetooth_reports_and_strangers() {
        assert_eq!(parse(Model::DualSense, true, false, &report(0x01, 78, 9, 0)), Some(Report::Basic));
        assert_eq!(parse(Model::DualShock4, true, false, &report(0x01, 10, 9, 0)), Some(Report::Basic));
        assert_eq!(parse(Model::DualSense, false, false, &report(0x05, 64, 9, 0)), None);
        assert_eq!(parse(Model::DualSense, false, false, &[0x01, 0, 0]), None);
        assert_eq!(parse(Model::DualSense, false, false, &[]), None);
        assert_eq!(model(0x0ce6).unwrap().0, Model::DualSense);
        assert!(model(0x0ba0).unwrap().2);
        assert!(model(0x1234).is_none());
    }
}
