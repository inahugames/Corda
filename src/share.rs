//! Create ("Share") button handling.
//!
//! The bridge thread runs every controller report through [`ShareFilter`]. The
//! Create button never reaches the game: a short press opens the capture bar, a
//! long press takes a screenshot. While the bar is open the game receives an idle
//! controller and the pad's input drives the bar instead.
use crate::report::buttons;
use std::sync::{
    atomic::{AtomicBool, AtomicIsize, Ordering},
    Mutex,
};
use std::time::Duration;

/// Holding Create at least this long takes a screenshot instead of opening the bar.
pub const LONG_PRESS: Duration = Duration::from_millis(700);
/// Half of the DualSense touchpad's horizontal resolution (0..1919).
const TOUCHPAD_MIDDLE: u16 = 960;
/// Stick deflection (from centre, 0..128) that counts as a direction press.
const STICK_PRESS: u8 = 80;
/// Deflection below which a held stick direction counts as released.
const STICK_RELEASE: u8 = 40;

/// Messages posted to the overlay window. The value is the `WPARAM`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Event {
    OpenBar = 1,
    CloseBar = 2,
    Screenshot = 3,
    Left = 4,
    Right = 5,
    Up = 6,
    Down = 7,
    Confirm = 8,
    Back = 9,
}
impl Event {
    pub fn from_raw(value: usize) -> Option<Self> {
        Some(match value {
            1 => Self::OpenBar,
            2 => Self::CloseBar,
            3 => Self::Screenshot,
            4 => Self::Left,
            5 => Self::Right,
            6 => Self::Up,
            7 => Self::Down,
            8 => Self::Confirm,
            9 => Self::Back,
            _ => return None,
        })
    }
}

/// Settings taken from the configuration when a bridge session starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// Clicking the left half of the touchpad sends Create to the game.
    pub touchpad_create: bool,
    /// Empty means the default folders (Pictures / Videos).
    pub folder: String,
    /// Press Options (pause) in the game when the capture bar opens.
    pub pause_game: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            touchpad_create: false,
            folder: String::new(),
            pause_game: true,
        }
    }
}

/// State shared between the bridge thread and the overlay thread.
pub struct Hub {
    /// Overlay window handle, 0 while the overlay is not running.
    pub window: AtomicIsize,
    /// Main (console-style) window; gets D-pad/stick/Cross/Circle while focused.
    pub ui_window: AtomicIsize,
    /// True from the moment the bridge asks for the bar until the overlay hides it.
    pub bar_open: AtomicBool,
    pub settings: Mutex<Settings>,
}
pub static HUB: Hub = Hub {
    window: AtomicIsize::new(0),
    ui_window: AtomicIsize::new(0),
    bar_open: AtomicBool::new(false),
    settings: Mutex::new(Settings {
        enabled: true,
        touchpad_create: false,
        folder: String::new(),
        pause_game: true,
    }),
};
/// Registered window message carrying [`Event`] in `WPARAM`.
pub const WM_SHARE: u32 = 0x8000 + 0x5A1; // WM_APP + 0x5A1
/// Navigation for the main window; same value as `console_ui::WM_UI_NAV`.
pub const WM_UI_NAV: u32 = 0x8000 + 0x5A3;

pub fn configure(settings: Settings) {
    if let Ok(mut s) = HUB.settings.lock() {
        *s = settings;
    }
}
pub fn settings() -> Settings {
    HUB.settings.lock().map(|s| s.clone()).unwrap_or_default()
}

/// Sends an event to the overlay. Returns false when the overlay is not running.
pub fn post(event: Event) -> bool {
    let hwnd = HUB.window.load(Ordering::Acquire);
    if hwnd == 0 {
        return false;
    }
    #[cfg(windows)]
    unsafe {
        winapi::um::winuser::PostMessageW(hwnd as _, WM_SHARE, event as usize, 0) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = event;
        false
    }
}

/// Reads the first touch point from a 64-byte USB input report.
fn first_touch_x(usb: &[u8; 64]) -> Option<u16> {
    if usb[33] & 0x80 != 0 {
        return None;
    }
    Some(usb[34] as u16 | ((usb[35] as u16 & 0x0F) << 8))
}

/// Releases every control in a 64-byte USB report but keeps the sequence
/// counter, motion data, timestamps, battery and connection bytes, so games keep
/// seeing a live controller.
pub fn neutralize(usb: &mut [u8; 64]) {
    usb[1..5].fill(128);
    usb[5] = 0;
    usb[6] = 0;
    usb[8] = buttons::DPAD_NEUTRAL;
    usb[9] = 0;
    usb[10] &= !(buttons::PS | buttons::TOUCHPAD | buttons::MUTE);
    usb[33] |= 0x80;
    usb[37] |= 0x80;
}

#[derive(Default)]
struct Navigation {
    dpad: u8,
    face: u8,
    ps: bool,
    stick: Option<Event>,
}
impl Navigation {
    fn reset(&mut self, usb: &[u8; 64]) {
        // Anything already held when the bar opens must be released first.
        self.dpad = usb[8] & buttons::DPAD_MASK;
        self.face = usb[8] & (buttons::CROSS | buttons::CIRCLE);
        self.ps = usb[10] & buttons::PS != 0;
        self.stick = stick_direction(usb[1], usb[2], None);
    }
    fn events(&mut self, usb: &[u8; 64], out: &mut Vec<Event>) {
        let dpad = usb[8] & buttons::DPAD_MASK;
        if dpad != self.dpad {
            // 0 = up, 2 = right, 4 = down, 6 = left; diagonals are ignored.
            match dpad {
                0 => out.push(Event::Up),
                2 => out.push(Event::Right),
                4 => out.push(Event::Down),
                6 => out.push(Event::Left),
                _ => {}
            }
            self.dpad = dpad;
        }
        let face = usb[8] & (buttons::CROSS | buttons::CIRCLE);
        let pressed = face & !self.face;
        if pressed & buttons::CROSS != 0 {
            out.push(Event::Confirm);
        }
        if pressed & buttons::CIRCLE != 0 {
            out.push(Event::Back);
        }
        self.face = face;
        let ps = usb[10] & buttons::PS != 0;
        if ps && !self.ps {
            out.push(Event::CloseBar);
        }
        self.ps = ps;
        let stick = stick_direction(usb[1], usb[2], self.stick);
        if stick != self.stick {
            if let Some(direction) = stick {
                out.push(direction);
            }
            self.stick = stick;
        }
    }
}

/// Maps the left stick to a direction with hysteresis around the held one.
fn stick_direction(x: u8, y: u8, held: Option<Event>) -> Option<Event> {
    let dx = x as i16 - 128;
    let dy = y as i16 - 128;
    let (axis, negative, positive) = if dx.abs() >= dy.abs() {
        (dx, Event::Left, Event::Right)
    } else {
        (dy, Event::Up, Event::Down)
    };
    let magnitude = axis.unsigned_abs() as u8;
    let direction = if axis < 0 { negative } else { positive };
    if held == Some(direction) && magnitude >= STICK_RELEASE {
        return held;
    }
    (magnitude >= STICK_PRESS).then_some(direction)
}

/// Per-session input state. Lives on the bridge thread.
#[derive(Default)]
pub struct ShareFilter {
    create_down: Option<Duration>,
    long_fired: bool,
    touchpad_held: bool,
    touchpad_create: bool,
    bar_was_open: bool,
    /// Buttons that were held when the bar closed (buttons0 without the D-pad,
    /// buttons1, buttons2). They stay hidden from the game until released.
    held_after_close: [u8; 3],
    dpad_held_after_close: bool,
    navigation: Navigation,
    pending: Vec<Event>,
    ui_navigation: Navigation,
    ui_active: bool,
    /// Options is held for the game until then, to pause it.
    pause_until: Option<Duration>,
}

/// How long the pause press lasts: long enough for any game's frame to see it.
const PAUSE_PRESS: Duration = Duration::from_millis(120);

impl ShareFilter {
    /// Rewrites `usb` before it reaches the game and returns the overlay events
    /// it produced. `now` is any monotonic clock.
    pub fn apply(
        &mut self,
        usb: &mut [u8; 64],
        now: Duration,
        settings: &Settings,
        bar_open: bool,
    ) -> &[Event] {
        self.pending.clear();
        if !settings.enabled {
            self.create_down = None;
            return &self.pending;
        }
        let create = usb[9] & buttons::CREATE != 0;
        usb[9] &= !buttons::CREATE;

        // Optional replacement: the left half of the touchpad clicks Create.
        let click = usb[10] & buttons::TOUCHPAD != 0;
        if !click {
            self.touchpad_create = false;
        } else if !self.touchpad_held {
            self.touchpad_create =
                settings.touchpad_create && first_touch_x(usb).is_some_and(|x| x < TOUCHPAD_MIDDLE);
        }
        self.touchpad_held = click;
        if self.touchpad_create {
            usb[10] &= !buttons::TOUCHPAD;
            usb[9] |= buttons::CREATE;
        }

        match (create, self.create_down) {
            (true, None) => {
                self.create_down = Some(now);
                self.long_fired = false;
            }
            (true, Some(since)) => {
                if !self.long_fired && !bar_open && now.saturating_sub(since) >= LONG_PRESS {
                    self.long_fired = true;
                    self.pending.push(Event::Screenshot);
                }
            }
            (false, Some(_)) => {
                self.create_down = None;
                if !self.long_fired {
                    self.pending.push(if bar_open {
                        Event::CloseBar
                    } else {
                        Event::OpenBar
                    });
                }
            }
            (false, None) => {}
        }

        if bar_open {
            if !self.bar_was_open {
                self.navigation.reset(usb);
            } else {
                let mut events = Vec::new();
                self.navigation.events(usb, &mut events);
                self.pending.extend(events);
            }
            neutralize(usb);
        } else {
            if self.bar_was_open {
                // The press that closed the bar (Circle, Cross, PS…) must not
                // reach the game as a new press.
                self.held_after_close = [usb[8] & !buttons::DPAD_MASK, usb[9], usb[10] & 0x07];
                self.dpad_held_after_close = usb[8] & buttons::DPAD_MASK != buttons::DPAD_NEUTRAL;
            }
            for (held, byte) in self.held_after_close.iter_mut().zip([8, 9, 10]) {
                *held &= usb[byte];
                usb[byte] &= !*held;
            }
            if self.dpad_held_after_close {
                if usb[8] & buttons::DPAD_MASK == buttons::DPAD_NEUTRAL {
                    self.dpad_held_after_close = false;
                } else {
                    usb[8] = (usb[8] & !buttons::DPAD_MASK) | buttons::DPAD_NEUTRAL;
                }
            }
        }
        self.bar_was_open = bar_open;
        &self.pending
    }
}

/// Bridge-side entry point: filters the report and forwards events to the overlay.
/// Settings are read on every report so changes in the settings window apply
/// immediately.
pub fn filter(state: &mut ShareFilter, usb: &mut [u8; 64], now: Duration) {
    let bar_open = HUB.bar_open.load(Ordering::Acquire);
    let settings = match HUB.settings.lock() {
        Ok(s) => s.clone(),
        Err(_) => return,
    };
    // While the main window has focus, the pad also navigates it.
    let ui = HUB.ui_window.load(Ordering::Acquire);
    #[cfg(windows)]
    let focused = ui != 0 && unsafe { winapi::um::winuser::GetForegroundWindow() } as isize == ui;
    #[cfg(not(windows))]
    let focused = false;
    if focused && !bar_open {
        if state.ui_active {
            let mut ui_events = Vec::new();
            state.ui_navigation.events(usb, &mut ui_events);
            for event in ui_events {
                if event != Event::CloseBar {
                    #[cfg(windows)]
                    unsafe {
                        winapi::um::winuser::PostMessageW(ui as _, WM_UI_NAV, event as usize, 0);
                    }
                }
            }
        } else {
            state.ui_navigation.reset(usb);
            state.ui_active = true;
        }
    } else {
        state.ui_active = false;
    }
    let events: Vec<Event> = state.apply(usb, now, &settings, bar_open).to_vec();
    for event in events {
        if event == Event::OpenBar {
            // Mark it open now so the very next report is already neutral.
            if HUB.window.load(Ordering::Acquire) == 0 {
                continue;
            }
            HUB.bar_open.store(true, Ordering::Release);
            if settings.pause_game {
                state.pause_until = Some(now + PAUSE_PRESS);
            }
        }
        post(event);
    }
    press_pause(state, usb, now);
}

/// Adds the pause press to the report while it is due (over the neutral
/// report the open bar sends).
fn press_pause(state: &mut ShareFilter, usb: &mut [u8; 64], now: Duration) {
    match state.pause_until {
        Some(until) if now < until => usb[9] |= buttons::OPTIONS,
        Some(_) => state.pause_until = None,
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::neutral_usb_report;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }
    fn run(f: &mut ShareFilter, usb: &mut [u8; 64], t: u64, open: bool) -> Vec<Event> {
        f.apply(usb, ms(t), &Settings::default(), open).to_vec()
    }

    #[test]
    fn create_never_reaches_the_game_and_short_press_opens_the_bar() {
        let mut f = ShareFilter::default();
        let mut usb = neutral_usb_report();
        usb[9] |= buttons::CREATE;
        assert!(run(&mut f, &mut usb, 0, false).is_empty());
        assert_eq!(usb[9] & buttons::CREATE, 0);
        let mut usb = neutral_usb_report();
        assert_eq!(run(&mut f, &mut usb, 200, false), vec![Event::OpenBar]);
    }

    #[test]
    fn pause_press_is_held_briefly() {
        let mut f = ShareFilter {
            pause_until: Some(ms(220)),
            ..Default::default()
        };
        let mut usb = neutral_usb_report();
        press_pause(&mut f, &mut usb, ms(100));
        assert_ne!(usb[9] & buttons::OPTIONS, 0);
        let mut usb = neutral_usb_report();
        press_pause(&mut f, &mut usb, ms(220));
        assert_eq!(usb[9] & buttons::OPTIONS, 0);
        assert!(f.pause_until.is_none());
    }

    #[test]
    fn long_press_takes_one_screenshot_and_no_bar() {
        let mut f = ShareFilter::default();
        let held = {
            let mut u = neutral_usb_report();
            u[9] |= buttons::CREATE;
            u
        };
        assert!(run(&mut f, &mut held.clone(), 0, false).is_empty());
        assert_eq!(
            run(&mut f, &mut held.clone(), 700, false),
            vec![Event::Screenshot]
        );
        assert!(run(&mut f, &mut held.clone(), 900, false).is_empty());
        assert!(run(&mut f, &mut neutral_usb_report(), 950, false).is_empty());
    }

    #[test]
    fn short_press_while_open_closes_the_bar() {
        let mut f = ShareFilter::default();
        let mut usb = neutral_usb_report();
        usb[9] |= buttons::CREATE;
        run(&mut f, &mut usb, 0, true);
        assert_eq!(
            run(&mut f, &mut neutral_usb_report(), 100, true),
            vec![Event::CloseBar]
        );
    }

    #[test]
    fn open_bar_hides_input_and_navigates() {
        let mut f = ShareFilter::default();
        let mut usb = neutral_usb_report();
        usb[8] = (usb[8] & !buttons::DPAD_MASK) | 2; // right held while opening
        usb[1] = 0;
        usb[9] |= buttons::R1;
        assert!(run(&mut f, &mut usb, 0, true).is_empty());
        assert_eq!(usb[8], buttons::DPAD_NEUTRAL);
        assert_eq!(usb[1], 128);
        assert_eq!(usb[9], 0);
        // Still holding right: no repeat. Release then press left.
        let mut usb = neutral_usb_report();
        usb[8] = (usb[8] & !buttons::DPAD_MASK) | 2;
        assert!(run(&mut f, &mut usb, 10, true).is_empty());
        let mut usb = neutral_usb_report();
        usb[8] = (usb[8] & !buttons::DPAD_MASK) | 6;
        assert_eq!(run(&mut f, &mut usb, 20, true), vec![Event::Left]);
        let mut usb = neutral_usb_report();
        usb[8] |= buttons::CROSS;
        assert_eq!(run(&mut f, &mut usb, 30, true), vec![Event::Confirm]);
        let mut usb = neutral_usb_report();
        usb[8] |= buttons::CIRCLE;
        assert_eq!(run(&mut f, &mut usb, 40, true), vec![Event::Back]);
        let mut usb = neutral_usb_report();
        usb[1] = 255;
        assert_eq!(run(&mut f, &mut usb, 50, true), vec![Event::Right]);
        let mut usb = neutral_usb_report();
        usb[1] = 200; // still past the release threshold
        assert!(run(&mut f, &mut usb, 60, true).is_empty());
    }

    #[test]
    fn button_that_closed_the_bar_stays_hidden_until_released() {
        let mut f = ShareFilter::default();
        let circle = || {
            let mut u = neutral_usb_report();
            u[8] |= buttons::CIRCLE;
            u
        };
        run(&mut f, &mut neutral_usb_report(), 0, true);
        assert_eq!(run(&mut f, &mut circle(), 10, true), vec![Event::Back]);
        // The overlay has closed the bar; Circle is still held.
        let mut usb = circle();
        run(&mut f, &mut usb, 20, false);
        assert_eq!(usb[8] & buttons::CIRCLE, 0);
        let mut usb = circle();
        run(&mut f, &mut usb, 30, false);
        assert_eq!(usb[8] & buttons::CIRCLE, 0);
        // Released, then pressed again: now the game sees it.
        run(&mut f, &mut neutral_usb_report(), 40, false);
        let mut usb = circle();
        run(&mut f, &mut usb, 50, false);
        assert_eq!(usb[8] & buttons::CIRCLE, buttons::CIRCLE);
    }

    #[test]
    fn left_touchpad_click_becomes_create_only_when_enabled() {
        let settings = Settings {
            touchpad_create: true,
            ..Settings::default()
        };
        let touch = |x: u16| {
            let mut u = neutral_usb_report();
            u[10] |= buttons::TOUCHPAD;
            u[33] = 1;
            u[34] = (x & 0xFF) as u8;
            u[35] = (x >> 8) as u8;
            u
        };
        let mut f = ShareFilter::default();
        let mut usb = touch(300);
        assert!(f.apply(&mut usb, ms(0), &settings, false).is_empty());
        assert_eq!(usb[9] & buttons::CREATE, buttons::CREATE);
        assert_eq!(usb[10] & buttons::TOUCHPAD, 0);
        // Releasing it does not open the bar.
        let mut usb = neutral_usb_report();
        assert!(f.apply(&mut usb, ms(50), &settings, false).is_empty());
        let mut usb = touch(1500);
        f.apply(&mut usb, ms(100), &settings, false);
        assert_eq!(usb[9] & buttons::CREATE, 0);
        assert_eq!(usb[10] & buttons::TOUCHPAD, buttons::TOUCHPAD);
        let mut f = ShareFilter::default();
        let mut usb = touch(300);
        f.apply(&mut usb, ms(0), &Settings::default(), false);
        assert_eq!(usb[9] & buttons::CREATE, 0);
    }

    #[test]
    fn disabled_feature_passes_create_through() {
        let settings = Settings {
            enabled: false,
            ..Settings::default()
        };
        let mut f = ShareFilter::default();
        let mut usb = neutral_usb_report();
        usb[9] |= buttons::CREATE;
        assert!(f.apply(&mut usb, ms(0), &settings, false).is_empty());
        assert_eq!(usb[9] & buttons::CREATE, buttons::CREATE);
    }
}
