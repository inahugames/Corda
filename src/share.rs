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
    /// Keyboard shortcut that opens the capture bar, e.g. "Alt+C".
    pub shortcut_enabled: bool,
    pub shortcut: String,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            touchpad_create: false,
            folder: String::new(),
            pause_game: true,
            shortcut_enabled: true,
            shortcut: DEFAULT_SHORTCUT.into(),
        }
    }
}

pub const DEFAULT_SHORTCUT: &str = "Alt+C";

/// A keyboard shortcut: modifiers plus one key (a Windows virtual-key code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: u32,
}

const NAMED_KEYS: &[(&str, u32)] = &[
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Pause", 0x13),
];

impl Shortcut {
    /// Reads "Ctrl+Shift+F9" style text. Needs Ctrl or Alt, so ordinary
    /// typing never triggers it.
    pub fn parse(text: &str) -> Option<Self> {
        let mut shortcut = Self {
            ctrl: false,
            alt: false,
            shift: false,
            key: 0,
        };
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => shortcut.ctrl = true,
                "alt" => shortcut.alt = true,
                "shift" => shortcut.shift = true,
                _ if shortcut.key != 0 => return None,
                _ => shortcut.key = key_code(part)?,
            }
        }
        (shortcut.key != 0 && (shortcut.ctrl || shortcut.alt)).then_some(shortcut)
    }

    /// From a key press: `None` for modifier keys alone or keys without a name.
    pub fn from_press(ctrl: bool, alt: bool, shift: bool, key: u32) -> Option<Self> {
        key_name(key)?;
        (ctrl || alt).then_some(Self {
            ctrl,
            alt,
            shift,
            key,
        })
    }

    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        parts.push(key_name(self.key).unwrap_or_default());
        parts.join("+")
    }
}

fn key_code(name: &str) -> Option<u32> {
    let upper = name.to_ascii_uppercase();
    let mut chars = upper.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphanumeric() {
            return Some(c as u32);
        }
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x6F + n);
        }
    }
    NAMED_KEYS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, code)| *code)
}

fn key_name(key: u32) -> Option<String> {
    match key {
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(key).map(String::from),
        0x70..=0x87 => Some(format!("F{}", key - 0x6F)),
        _ => NAMED_KEYS
            .iter()
            .find(|(_, code)| *code == key)
            .map(|(n, _)| n.to_string()),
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
    /// The bar was opened from the keyboard: pause the game through the
    /// controller, if one is bridged.
    pub pause_request: AtomicBool,
    pub settings: Mutex<Settings>,
}
pub static HUB: Hub = Hub {
    window: AtomicIsize::new(0),
    ui_window: AtomicIsize::new(0),
    bar_open: AtomicBool::new(false),
    pause_request: AtomicBool::new(false),
    settings: Mutex::new(Settings {
        enabled: true,
        touchpad_create: false,
        folder: String::new(),
        pause_game: true,
        shortcut_enabled: false,
        shortcut: String::new(),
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
    suspend_shortcut(false);
}

/// What the mouse is over in the open capture bar (layout as drawn by the
/// overlay, in monitor pixels, `s` = monitor height / 1080).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarHit {
    /// 0 = latest capture, 1.. = the actions.
    Tile(usize),
    MenuRow(usize),
    /// Somewhere on the bar or menu with nothing to click.
    Panel,
    /// Above the bar: clicking closes it.
    Outside,
}

pub fn bar_hit(w: f32, h: f32, s: f32, x: f32, y: f32, menu_rows: Option<usize>) -> BarHit {
    let inside = |l: f32, t: f32, r: f32, b: f32| x >= l && x < r && y >= t && y < b;
    let bar_h = 200. * s;
    let top = h - bar_h;
    if let Some(rows) = menu_rows {
        let (row, width, title_h) = (54. * s, 400. * s, 50. * s);
        let height = title_h + row * rows as f32 + 12. * s;
        let cx = w / 2. - 150. * s;
        let bottom = top - 18. * s;
        let (left, panel_top) = (cx - width / 2., bottom - height);
        for i in 0..rows {
            let t = panel_top + title_h + row * i as f32;
            if inside(left, t, left + width, t + row) {
                return BarHit::MenuRow(i);
            }
        }
        if inside(left, panel_top, left + width, bottom) {
            return BarHit::Panel;
        }
    }
    if y < top {
        return BarHit::Outside;
    }
    let thumb_h = 128. * s;
    let (tl, tt) = (56. * s, top + (bar_h - thumb_h) / 2.);
    if inside(tl, tt, tl + thumb_h * 16. / 9., tt + thumb_h) {
        return BarHit::Tile(0);
    }
    let cy = top + 84. * s;
    for i in 0..3 {
        let cx = w / 2. + (i as f32 - 1.) * 150. * s;
        if inside(cx - 70. * s, cy - 60. * s, cx + 70. * s, cy + 95. * s) {
            return BarHit::Tile(i + 1);
        }
    }
    BarHit::Panel
}

/// Asks the overlay to (re)register the shortcut, or to let go of it while
/// a new one is being chosen in Settings.
pub const WM_SHORTCUT: u32 = 0x8000 + 0x5A4;
pub fn suspend_shortcut(suspend: bool) {
    let hwnd = HUB.window.load(Ordering::Acquire);
    if hwnd != 0 {
        #[cfg(windows)]
        unsafe {
            winapi::um::winuser::PostMessageW(hwnd as _, WM_SHORTCUT, suspend as usize, 0);
        }
    }
}

/// Whether registering the shortcut failed (another program has it).
pub static SHORTCUT_TAKEN: AtomicBool = AtomicBool::new(false);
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
    if HUB.pause_request.swap(false, Ordering::AcqRel) && settings.pause_game {
        state.pause_until = Some(now + PAUSE_PRESS);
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
    fn bar_clicks_find_tiles_and_menu_rows() {
        let (w, h, s) = (1920., 1080., 1.);
        assert_eq!(bar_hit(w, h, s, 960., 964., None), BarHit::Tile(2));
        assert_eq!(bar_hit(w, h, s, 810., 964., None), BarHit::Tile(1));
        assert_eq!(bar_hit(w, h, s, 1110., 964., None), BarHit::Tile(3));
        assert_eq!(bar_hit(w, h, s, 100., 980., None), BarHit::Tile(0));
        assert_eq!(bar_hit(w, h, s, 1700., 980., None), BarHit::Panel);
        assert_eq!(bar_hit(w, h, s, 960., 400., None), BarHit::Outside);
        // Three clip lengths: panel bottom at 862, rows of 54 above it.
        let menu = Some(3);
        assert_eq!(
            bar_hit(w, h, s, 810., 862. - 12. - 54. * 3. + 10., menu),
            BarHit::MenuRow(0)
        );
        assert_eq!(bar_hit(w, h, s, 810., 862. - 6., menu), BarHit::Panel);
        assert_eq!(
            bar_hit(w, h, s, 810., 862. - 12. - 10., menu),
            BarHit::MenuRow(2)
        );
    }

    #[test]
    fn shortcuts_parse_and_print() {
        let s = Shortcut::parse("Alt+C").unwrap();
        assert_eq!((s.ctrl, s.alt, s.shift, s.key), (false, true, false, 0x43));
        assert_eq!(s.text(), "Alt+C");
        assert_eq!(
            Shortcut::parse("ctrl + shift + f9").unwrap().text(),
            "Ctrl+Shift+F9"
        );
        assert_eq!(Shortcut::parse("Ctrl+PageUp").unwrap().key, 0x21);
        assert!(Shortcut::parse("C").is_none()); // needs Ctrl or Alt
        assert!(Shortcut::parse("Shift+C").is_none());
        assert!(Shortcut::parse("Alt+C+D").is_none());
        assert!(Shortcut::parse("Alt+Tab").is_none());
        assert!(Shortcut::from_press(false, true, false, 0x12).is_none()); // Alt alone
        assert_eq!(
            Shortcut::from_press(true, false, false, 0x31)
                .unwrap()
                .text(),
            "Ctrl+1"
        );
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
