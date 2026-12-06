//! Notices when a DualSense connects over Bluetooth, so the bridge can start
//! by itself. Only device paths are listed; nothing is opened.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::time::Duration;

static PRESENT: AtomicBool = AtomicBool::new(false);
static START: Once = Once::new();

/// True when the path names a Sony DualSense (or Edge) HID interface over
/// Bluetooth. Bluetooth HID paths carry the HID service UUID 00001124.
pub fn is_bluetooth_dualsense(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("00001124-0000-1000-8000-00805f9b34fb")
        && p.contains("054c")
        && (p.contains("pid&0ce6") || p.contains("pid&0df2"))
}

static WIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a wired DualSense counts too (the "Wired controllers too" option).
pub fn set_wired(on: bool) {
    WIRED.store(on, Ordering::Release);
}

/// Starts the background check once (every two seconds).
pub fn start() {
    START.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("controller-watch".into())
            .spawn(|| loop {
                let paths = crate::hid::HidDevice::enum_paths();
                let present = paths.iter().any(|p| is_bluetooth_dualsense(p))
                    || (WIRED.load(Ordering::Acquire)
                        && crate::wired::real_usb_dualsense_present(&paths));
                PRESENT.store(present, Ordering::Release);
                std::thread::sleep(Duration::from_secs(2));
            });
    });
}

pub fn controller_present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// Decides when to start the bridge. A bridge that stopped while the
/// controller was connected (by hand or by an error) is not restarted until
/// the controller disconnects and connects again.
#[derive(Default)]
pub struct Gate {
    was_running: bool,
    held: bool,
}
impl Gate {
    pub fn should_start(&mut self, enabled: bool, present: bool, running: bool) -> bool {
        if self.was_running && !running && present {
            self.held = true;
        }
        if !present {
            self.held = false;
        }
        self.was_running = running;
        let start = enabled && present && !running && !self.held;
        if start {
            // One attempt per connection; a failed start is not retried in a loop.
            self.held = true;
        }
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_bluetooth_dualsense_paths() {
        assert!(is_bluetooth_dualsense(
            r"\\?\HID#{00001124-0000-1000-8000-00805f9b34fb}_VID&0002054c_PID&0ce6#9&2c2b3a5&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
        ));
        assert!(!is_bluetooth_dualsense(
            r"\\?\hid#vid_054c&pid_0ce6&mi_03#7&1"
        ));
        assert!(!is_bluetooth_dualsense(
            r"\\?\HID#{00001124-0000-1000-8000-00805f9b34fb}_VID&0002045e_PID&0b13#9"
        ));
    }

    #[test]
    fn manual_stop_is_respected_until_reconnect() {
        let mut g = Gate::default();
        assert!(!g.should_start(true, false, false));
        assert!(g.should_start(true, true, false));
        assert!(!g.should_start(true, true, true));
        // Stopped while connected: hold.
        assert!(!g.should_start(true, true, false));
        assert!(!g.should_start(true, true, false));
        // Controller off and on again: start.
        assert!(!g.should_start(true, false, false));
        assert!(g.should_start(true, true, false));
        assert!(!g.should_start(false, true, false));
    }
}
