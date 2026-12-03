//! The controller's Mute button and its light, PS5-style.
//!
//! The mic starts muted every time the bridge starts. The Mute button
//! toggles it (only when the Microphone setting is on) and is hidden from
//! games. The light is on while muted, off while live, and can pulse while
//! the battery is low.
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// DualSense mute light modes (output report byte 8).
pub const LED_OFF: u8 = 0;
pub const LED_ON: u8 = 1;
pub const LED_PULSE: u8 = 2;

const MUTE_BUTTON: u8 = 0x04; // USB input report byte 10

static MUTED: AtomicBool = AtomicBool::new(true);
static LED: AtomicU8 = AtomicU8::new(LED_ON);
static BLINK_ON_LOW_BATTERY: AtomicBool = AtomicBool::new(true);
static BATTERY_THRESHOLD: AtomicU8 = AtomicU8::new(20);

/// Settings that can change while the bridge runs.
pub fn configure(blink_on_low_battery: bool, battery_threshold: u8) {
    BLINK_ON_LOW_BATTERY.store(blink_on_low_battery, Ordering::Relaxed);
    BATTERY_THRESHOLD.store(battery_threshold, Ordering::Relaxed);
}

pub fn muted() -> bool {
    MUTED.load(Ordering::Relaxed)
}

/// The light Corda currently wants; applied over whatever a game asks for.
pub fn led() -> u8 {
    LED.load(Ordering::Relaxed)
}

/// Writes the light into a 47-byte output payload.
pub fn apply(payload: &mut [u8; 47]) {
    payload[1] |= 1; // ALLOW_MUTE_LIGHT
    payload[8] = led();
}

pub fn led_mode(muted: bool, low_battery: bool, blink: bool) -> u8 {
    if low_battery && blink {
        LED_PULSE
    } else if muted {
        LED_ON
    } else {
        LED_OFF
    }
}

/// Per-bridge state: button edge detection and the last light sent.
pub struct Mute {
    held: bool,
    sent: Option<u8>,
}

impl Mute {
    /// Starts a bridge session: always muted.
    pub fn start() -> Self {
        MUTED.store(true, Ordering::Relaxed);
        LED.store(LED_ON, Ordering::Relaxed);
        Self {
            held: false,
            sent: None,
        }
    }

    /// Handles one USB input report: hides the button from games and
    /// toggles mute on each press (only if the mic can be used at all).
    pub fn filter(&mut self, usb: &mut [u8], mic_available: bool) {
        let Some(byte) = usb.get_mut(10) else { return };
        let down = *byte & MUTE_BUTTON != 0;
        *byte &= !MUTE_BUTTON;
        if down && !self.held && mic_available {
            MUTED.fetch_xor(true, Ordering::Relaxed);
        }
        self.held = down;
    }

    /// Works out the light from the mute state and the battery. Returns the
    /// mode when it changed and should be sent to the controller.
    pub fn update(&mut self, battery_percent: Option<u8>, discharging: bool) -> Option<u8> {
        let threshold = BATTERY_THRESHOLD.load(Ordering::Relaxed);
        let low = discharging && threshold > 0 && battery_percent.is_some_and(|p| p <= threshold);
        let mode = led_mode(muted(), low, BLINK_ON_LOW_BATTERY.load(Ordering::Relaxed));
        LED.store(mode, Ordering::Relaxed);
        (self.sent != Some(mode)).then(|| {
            self.sent = Some(mode);
            mode
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_and_light() {
        let mut m = Mute::start();
        let mut usb = [0u8; 64];
        usb[10] = MUTE_BUTTON | 0x01;
        m.filter(&mut usb, true);
        assert_eq!(usb[10], 0x01);
        assert!(!muted());
        usb[10] = MUTE_BUTTON;
        m.filter(&mut usb, true); // still held
        assert!(!muted());
        usb[10] = 0;
        m.filter(&mut usb, true);
        usb[10] = MUTE_BUTTON;
        m.filter(&mut usb, true);
        assert!(muted());
        // Without a usable mic it stays muted.
        let mut m = Mute::start();
        usb[10] = MUTE_BUTTON;
        m.filter(&mut usb, false);
        assert!(muted());
        assert_eq!(usb[10], 0);

        // The light follows mute and pulses on low battery. (One test: the
        // state is global.)
        assert_eq!(led_mode(true, false, true), LED_ON);
        assert_eq!(led_mode(false, false, true), LED_OFF);
        assert_eq!(led_mode(false, true, true), LED_PULSE);
        assert_eq!(led_mode(true, true, false), LED_ON);
        configure(true, 20);
        let mut m = Mute::start();
        assert_eq!(m.update(Some(50), true), Some(LED_ON));
        assert_eq!(m.update(Some(50), true), None);
        assert_eq!(m.update(Some(20), true), Some(LED_PULSE));
        assert_eq!(m.update(Some(20), false), Some(LED_ON)); // charging
    }
}
