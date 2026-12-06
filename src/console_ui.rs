//! Console-style main window: Home, Controller & audio, Captures and Settings,
//! drawn with Direct2D and driven by mouse, keyboard or the DualSense itself.
//!
//! The classic settings window stays available as "Advanced". All state is
//! owned by the UI thread; the bridge only posts navigation events here.
use crate::config::{CloseAction, Config};
use crate::share::Event;
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime},
};
use winapi::{
    ctypes::c_void,
    shared::{
        dxgiformat::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN},
        minwindef::{LPARAM, LRESULT, UINT, WPARAM},
        windef::{HWND, POINT, RECT},
        winerror::SUCCEEDED,
    },
    um::{
        d2d1::*,
        dcommon::{
            D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_UNKNOWN, D2D1_PIXEL_FORMAT,
            DWRITE_MEASURING_MODE_NATURAL,
        },
        dwrite::*,
        libloaderapi::GetModuleHandleW,
        sysinfoapi::GetLocalTime,
        unknwnbase::IUnknown,
        winuser::*,
    },
    Interface,
};

/// Logical canvas the screens are laid out on; scaled to fit the window.
const W: f32 = 1280.;
/// The band the settings rows scroll in (below the title, above the hints).
const LIST_TOP: f32 = 176.;
const LIST_BOTTOM: f32 = 726.;
const H: f32 = 800.;
const FRAME_TIMER: usize = 0xC051;
pub const WM_UI_NAV: UINT = 0x8000 + 0x5A3;
const WM_UI_THUMBS: UINT = 0x8000 + 0x5A4;

/// What the console window needs from the rest of the program.
pub trait Host {
    fn status(&self) -> Option<Status>;
    fn config(&self) -> Option<Config>;
    fn apply(&self, config: Config) -> Result<(), String>;
    fn start_bridge(&self);
    fn stop_bridge(&self);
    /// Shows the classic window on the given page.
    fn open_advanced(&self, page: u8);
    /// The user closed the window: tray, exit or ask, as configured.
    fn close(&self);
    fn start_with_windows(&self) -> bool;
    fn set_start_with_windows(&self, on: bool) -> Result<(), String>;
    fn choose_folder(&self, current: &str) -> Option<String>;
    fn choose_sound(&self, current: &str) -> Option<String>;
    fn error(&self, message: String);
}

#[derive(Clone, Default)]
pub struct Status {
    pub running: bool,
    pub stopping: bool,
    pub connected: bool,
    pub phase: String,
    pub battery: crate::battery::View,
    pub frames_in: u64,
}

// ---------------------------------------------------------------- Direct2D

struct Com<T>(*mut T);
impl<T> Com<T> {
    fn null() -> Self {
        Self(null_mut())
    }
    fn out(&mut self) -> *mut *mut T {
        &mut self.0
    }
    fn get(&self) -> &T {
        unsafe { &*self.0 }
    }
    fn is_null(&self) -> bool {
        self.0.is_null()
    }
}
impl<T> Drop for Com<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                (*(self.0 as *mut IUnknown)).Release();
            }
        }
    }
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}
fn hex(v: u32, a: f32) -> D2D1_COLOR_F {
    rgba(
        ((v >> 16) & 255) as f32 / 255.,
        ((v >> 8) & 255) as f32 / 255.,
        (v & 255) as f32 / 255.,
        a,
    )
}
fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D1_RECT_F {
    D2D1_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}
fn pt(x: f32, y: f32) -> D2D1_POINT_2F {
    D2D1_POINT_2F { x, y }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const TEXT: u32 = 0xeef1f8;
const SOFT: u32 = 0xcfd6ea;
const MUTED: u32 = 0xaab3c9;
const FAINT: u32 = 0x8e98b2;
const ACCENT: u32 = 0x8fa6ff;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Align {
    Left,
    Center,
    Right,
}

struct Gfx {
    factory: Com<ID2D1Factory>,
    write: Com<IDWriteFactory>,
    target: Com<ID2D1HwndRenderTarget>,
    brush: Com<ID2D1SolidColorBrush>,
    glow: Com<ID2D1RadialGradientBrush>,
    warm: Com<ID2D1RadialGradientBrush>,
    formats: HashMap<(u32, u32, Align, bool), Com<IDWriteTextFormat>>,
    thumbs: HashMap<PathBuf, (Com<ID2D1Bitmap>, f32, f32)>,
}

impl Gfx {
    unsafe fn new() -> Option<Self> {
        let mut factory: Com<ID2D1Factory> = Com::null();
        if !SUCCEEDED(D2D1CreateFactory(
            D2D1_FACTORY_TYPE_SINGLE_THREADED,
            &ID2D1Factory::uuidof(),
            null(),
            factory.out() as _,
        )) {
            return None;
        }
        let mut write: Com<IDWriteFactory> = Com::null();
        if !SUCCEEDED(DWriteCreateFactory(
            DWRITE_FACTORY_TYPE_SHARED,
            &IDWriteFactory::uuidof(),
            write.out() as _,
        )) {
            return None;
        }
        Some(Self {
            factory,
            write,
            target: Com::null(),
            brush: Com::null(),
            glow: Com::null(),
            warm: Com::null(),
            formats: HashMap::new(),
            thumbs: HashMap::new(),
        })
    }

    /// Creates the window target on first use and after device loss.
    unsafe fn ensure(&mut self, hwnd: HWND) -> bool {
        if !self.target.is_null() {
            return true;
        }
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut client);
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            _type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_UNKNOWN,
                alphaMode: D2D1_ALPHA_MODE_UNKNOWN,
            },
            dpiX: 96.,
            dpiY: 96.,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D1_SIZE_U {
                width: (client.right - client.left).max(1) as u32,
                height: (client.bottom - client.top).max(1) as u32,
            },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        if !SUCCEEDED(self.factory.get().CreateHwndRenderTarget(
            &props,
            &hwnd_props,
            self.target.out(),
        )) {
            self.target = Com::null();
            return false;
        }
        let t = self.target.get();
        t.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        t.CreateSolidColorBrush(&rgba(1., 1., 1., 1.), null(), self.brush.out());
        for (color, out) in [((1., 1., 1.), 0), ((1., 0.82, 0.6), 1)] {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.,
                    color: rgba(color.0, color.1, color.2, 1.),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.,
                    color: rgba(color.0, color.1, color.2, 0.),
                },
            ];
            let mut collection: Com<ID2D1GradientStopCollection> = Com::null();
            t.CreateGradientStopCollection(
                stops.as_ptr(),
                2,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
                collection.out(),
            );
            let radial = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                center: pt(0., 0.),
                gradientOriginOffset: pt(0., 0.),
                radiusX: 1.,
                radiusY: 1.,
            };
            let target = if out == 0 {
                self.glow.out()
            } else {
                self.warm.out()
            };
            t.CreateRadialGradientBrush(&radial, null(), collection.0, target);
        }
        self.thumbs.clear();
        !self.brush.is_null() && !self.glow.is_null() && !self.warm.is_null()
    }

    fn lost(&mut self) {
        self.thumbs.clear();
        self.glow = Com::null();
        self.warm = Com::null();
        self.brush = Com::null();
        self.target = Com::null();
    }

    fn t(&self) -> &ID2D1HwndRenderTarget {
        self.target.get()
    }
    fn b(&self, c: D2D1_COLOR_F) -> *mut ID2D1Brush {
        unsafe { self.brush.get().SetColor(&c) };
        self.brush.0 as *mut ID2D1Brush
    }
    unsafe fn fill(&self, r: D2D1_RECT_F, radius: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT {
            rect: r,
            radiusX: radius,
            radiusY: radius,
        };
        self.t().FillRoundedRectangle(&rr, self.b(c));
    }
    unsafe fn stroke(&self, r: D2D1_RECT_F, radius: f32, c: D2D1_COLOR_F, w: f32) {
        let rr = D2D1_ROUNDED_RECT {
            rect: r,
            radiusX: radius,
            radiusY: radius,
        };
        self.t().DrawRoundedRectangle(&rr, self.b(c), w, null_mut());
    }
    unsafe fn circle(&self, x: f32, y: f32, r: f32, c: D2D1_COLOR_F) {
        let e = D2D1_ELLIPSE {
            point: pt(x, y),
            radiusX: r,
            radiusY: r,
        };
        self.t().FillEllipse(&e, self.b(c));
    }
    unsafe fn ring(&self, x: f32, y: f32, r: f32, c: D2D1_COLOR_F, w: f32) {
        let e = D2D1_ELLIPSE {
            point: pt(x, y),
            radiusX: r,
            radiusY: r,
        };
        self.t().DrawEllipse(&e, self.b(c), w, null_mut());
    }
    unsafe fn line(&self, a: (f32, f32), b: (f32, f32), c: D2D1_COLOR_F, w: f32) {
        self.t()
            .DrawLine(pt(a.0, a.1), pt(b.0, b.1), self.b(c), w, null_mut());
    }
    /// Soft light: a radial fade from the centre to transparent.
    unsafe fn bokeh(&self, x: f32, y: f32, r: f32, alpha: f32, warm: bool) {
        let g = if warm {
            self.warm.get()
        } else {
            self.glow.get()
        };
        g.SetCenter(pt(x, y));
        g.SetRadiusX(r);
        g.SetRadiusY(r);
        g.SetOpacity(alpha);
        let e = D2D1_ELLIPSE {
            point: pt(x, y),
            radiusX: r,
            radiusY: r,
        };
        let brush = if warm { self.warm.0 } else { self.glow.0 };
        self.t().FillEllipse(&e, brush as *mut ID2D1Brush);
    }
    unsafe fn format(
        &mut self,
        size: f32,
        weight: u32,
        align: Align,
        wrap: bool,
    ) -> *mut IDWriteTextFormat {
        let key = ((size * 10.) as u32, weight, align, wrap);
        if let Some(f) = self.formats.get(&key) {
            return f.0;
        }
        let mut f: Com<IDWriteTextFormat> = Com::null();
        let family = wide("Segoe UI");
        let locale = wide("");
        self.write.get().CreateTextFormat(
            family.as_ptr(),
            null_mut(),
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            locale.as_ptr(),
            f.out(),
        );
        if f.is_null() {
            return null_mut();
        }
        f.get().SetTextAlignment(match align {
            Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
            Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
        });
        f.get().SetParagraphAlignment(if wrap {
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR
        } else {
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER
        });
        f.get().SetWordWrapping(if wrap {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        });
        let p = f.0;
        self.formats.insert(key, f);
        p
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn text(
        &mut self,
        s: &str,
        r: D2D1_RECT_F,
        size: f32,
        weight: u32,
        align: Align,
        c: D2D1_COLOR_F,
    ) {
        let f = self.format(size, weight, align, false);
        if f.is_null() {
            return;
        }
        let chars: Vec<u16> = s.encode_utf16().collect();
        let brush = self.b(c);
        self.t().DrawText(
            chars.as_ptr(),
            chars.len() as u32,
            f,
            &r,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    unsafe fn paragraph(&mut self, s: &str, r: D2D1_RECT_F, size: f32, c: D2D1_COLOR_F) {
        let f = self.format(size, DWRITE_FONT_WEIGHT_NORMAL, Align::Left, true);
        if f.is_null() {
            return;
        }
        let chars: Vec<u16> = s.encode_utf16().collect();
        let brush = self.b(c);
        self.t().DrawText(
            chars.as_ptr(),
            chars.len() as u32,
            f,
            &r,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

// ---------------------------------------------------------------- icons

#[derive(Clone, Copy, PartialEq, Eq)]
enum Icon {
    Controller,
    Captures,
    Settings,
    Advanced,
    Power,
    Back,
    Cross,
    Circle,
    Arrows,
    Video,
    Picture,
    External,
}

unsafe fn icon(g: &Gfx, icon: Icon, x: f32, y: f32, size: f32, c: D2D1_COLOR_F) {
    let k = size / 24.;
    let w = 1.5 * k.max(0.8);
    let p = |px: f32, py: f32| (x + (px - 12.) * k, y + (py - 12.) * k);
    match icon {
        Icon::Controller => {
            g.stroke(
                rect(p(2., 7.).0, p(2., 7.).1, p(22., 7.).0, p(22., 17.).1),
                5. * k,
                c,
                w,
            );
            g.line(p(5.5, 12.), p(9.5, 12.), c, w);
            g.line(p(7.5, 10.), p(7.5, 14.), c, w);
            g.circle(p(16., 11.).0, p(16., 11.).1, 0.9 * k, c);
            g.circle(p(18., 13.).0, p(18., 13.).1, 0.9 * k, c);
        }
        Icon::Captures => {
            for (a, b, d) in [
                ((4., 4.), (8., 4.), (4., 8.)),
                ((20., 4.), (16., 4.), (20., 8.)),
                ((4., 20.), (8., 20.), (4., 16.)),
            ] {
                g.line(p(a.0, a.1), p(b.0, b.1), c, w);
                g.line(p(a.0, a.1), p(d.0, d.1), c, w);
            }
            g.stroke(
                rect(
                    p(12.5, 13.5).0,
                    p(12.5, 13.5).1,
                    p(20.5, 13.5).0,
                    p(20.5, 19.5).1,
                ),
                1.2 * k,
                c,
                w,
            );
            g.ring(p(16.5, 16.5).0, p(16.5, 16.5).1, 1.4 * k, c, w);
        }
        Icon::Settings => {
            g.line(p(4., 7.), p(14., 7.), c, w);
            g.line(p(18., 7.), p(20., 7.), c, w);
            g.line(p(4., 17.), p(6., 17.), c, w);
            g.line(p(10., 17.), p(20., 17.), c, w);
            g.ring(p(16., 7.).0, p(16., 7.).1, 2. * k, c, w);
            g.ring(p(8., 17.).0, p(8., 17.).1, 2. * k, c, w);
        }
        Icon::Advanced => {
            g.ring(p(15., 9.).0, p(15., 9.).1, 4. * k, c, w);
            g.line(p(12., 12.), p(5., 19.), c, w * 1.6);
        }
        Icon::Power => {
            g.line(p(12., 3.), p(12., 11.), c, w * 1.2);
            let e = D2D1_ELLIPSE {
                point: pt(x, y + 1. * k),
                radiusX: 8. * k,
                radiusY: 8. * k,
            };
            g.t().DrawEllipse(&e, g.b(c), w * 1.2, null_mut());
            // Gap at the top of the ring for the stem.
            g.fill(
                rect(p(9.5, 3.).0, p(9.5, 3.).1, p(14.5, 3.).0, p(14.5, 7.).1),
                0.,
                rgba(0.07, 0.08, 0.12, 1.),
            );
            g.line(p(12., 3.), p(12., 11.), c, w * 1.2);
        }
        Icon::Back => {
            g.line(p(15., 5.), p(8., 12.), c, w * 1.3);
            g.line(p(8., 12.), p(15., 19.), c, w * 1.3);
        }
        Icon::Cross => {
            g.ring(x, y, 9.5 * k, c, w);
            g.line(p(8.5, 8.5), p(15.5, 15.5), c, w);
            g.line(p(15.5, 8.5), p(8.5, 15.5), c, w);
        }
        Icon::Circle => {
            g.ring(x, y, 9.5 * k, c, w);
            g.ring(x, y, 4.2 * k, c, w);
        }
        Icon::Arrows => {
            g.ring(x, y, 9.5 * k, c, w);
            g.line(p(10., 8.5), p(7., 12.), c, w);
            g.line(p(7., 12.), p(10., 15.5), c, w);
            g.line(p(14., 8.5), p(17., 12.), c, w);
            g.line(p(17., 12.), p(14., 15.5), c, w);
        }
        Icon::Video => {
            g.stroke(
                rect(p(3., 6.).0, p(3., 6.).1, p(16., 6.).0, p(16., 18.).1),
                2. * k,
                c,
                w,
            );
            g.line(p(16., 10.), p(21., 7.), c, w);
            g.line(p(21., 7.), p(21., 17.), c, w);
            g.line(p(21., 17.), p(16., 14.), c, w);
        }
        Icon::Picture => {
            g.stroke(
                rect(p(3., 5.).0, p(3., 5.).1, p(21., 5.).0, p(21., 19.).1),
                2. * k,
                c,
                w,
            );
            g.line(p(5., 17.), p(10., 11.), c, w);
            g.line(p(10., 11.), p(14., 15.), c, w);
            g.line(p(14., 15.), p(16., 13.), c, w);
            g.line(p(16., 13.), p(19., 17.), c, w);
        }
        Icon::External => {
            g.line(p(14., 4.), p(20., 4.), c, w);
            g.line(p(20., 4.), p(20., 10.), c, w);
            g.line(p(20., 4.), p(11., 13.), c, w);
            g.stroke(
                rect(p(4., 7.).0, p(4., 7.).1, p(17., 7.).0, p(17., 20.).1),
                1. * k,
                c,
                w,
            );
        }
    }
}

// ---------------------------------------------------------------- model

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Screen {
    Home,
    Controller,
    Captures,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Id {
    Device,
    Reconnect,
    Hide,
    EdgeAsDs,
    Priority,
    Haptics,
    HapticStrength,
    RumbleStrength,
    Speaker,
    Route,
    Volume,
    NoticeVolume,
    Wired,
    WiredBuffer,
    LeftInner,
    LeftOuter,
    RightInner,
    RightOuter,
    Mic,
    MicGain,
    ShareEnabled,
    Touchpad,
    PauseGame,
    WholeScreen,
    Replay,
    Resolution,
    Folder,
    StartWithWindows,
    AutoStart,
    AutoBridge,
    CloseAction,
    Fullscreen,
    Sounds,
    ControllerSounds,
    MuteLightBattery,
    SoundFile(crate::sounds::Sound),
    ResetSounds,
    Battery,
    Language,
    Version,
    Updates,
}

enum Value {
    Toggle(bool),
    /// Options and the current index; left/right step through them.
    Choice(Vec<String>, usize),
    /// A button-like row showing a value; activating it runs an action.
    Action(String),
    Info(String),
    /// 0..=100; left/right step by 5, the mouse sets it directly.
    Slider(u8),
}

struct Row {
    id: Id,
    title: &'static str,
    detail: String,
    value: Value,
}

fn toggle(id: Id, title: &'static str, detail: &str, on: bool) -> Row {
    Row {
        id,
        title,
        detail: detail.into(),
        value: Value::Toggle(on),
    }
}
fn choice(id: Id, title: &'static str, detail: &str, options: Vec<String>, index: usize) -> Row {
    Row {
        id,
        title,
        detail: detail.into(),
        value: Value::Choice(options, index),
    }
}

const GAINS: [u8; 11] = [10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20];
const WIRED_BUFFERS: [u8; 4] = [5, 10, 20, 40];
const VOLUMES: [u8; 11] = [0, 26, 51, 77, 102, 128, 153, 179, 204, 230, 255];
const MIC_GAINS: [u8; 11] = [0, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50];
const BATTERY: [u8; 8] = [0, 10, 15, 20, 25, 30, 40, 50];
const REPLAY: [u32; 6] = [0, 1, 5, 15, 30, 60];

fn nearest<T: Copy + Into<i64>>(values: &[T], v: T) -> usize {
    let v: i64 = v.into();
    values
        .iter()
        .enumerate()
        .min_by_key(|(_, x)| ((**x).into() - v).abs())
        .map_or(0, |(i, _)| i)
}

const CONTROLLER_SECTIONS: [&str; 5] = [
    "Connection",
    "Haptics & triggers",
    "Speaker & headset",
    "Microphone",
    "Sticks",
];
const SETTINGS_SECTIONS: [&str; 6] = [
    "Startup & window",
    "Notifications",
    "Sounds",
    "Language",
    "About & updates",
    "Advanced",
];

fn controller_rows(section: usize, c: &Config) -> Vec<Row> {
    match section {
        0 => vec![
            Row {
                id: Id::Device,
                title: "Controller",
                detail: "Choose a specific controller under Advanced".into(),
                value: Value::Action(if c.device_path.is_empty() {
                    "Automatic".into()
                } else {
                    "Selected".into()
                }),
            },
            toggle(
                Id::Reconnect,
                "Reconnect automatically",
                "Bridge again when the controller wakes up",
                c.reconnect,
            ),
            toggle(
                Id::Hide,
                "Hide the real controller from games",
                "Games see one controller instead of two",
                c.hide_device,
            ),
            toggle(
                Id::EdgeAsDs,
                "Show DualSense Edge as a DualSense",
                "For games that do not know the Edge",
                c.edge_as_ds,
            ),
            toggle(
                Id::Priority,
                "Run at higher priority",
                "Steadier haptics when the PC is busy",
                c.multimedia_priority,
            ),
            toggle(
                Id::Wired,
                "Wired controllers too",
                "Captures and dead zones over USB; haptics pass through Corda",
                c.wired_enabled,
            ),
            choice(
                Id::WiredBuffer,
                "Wired haptics buffer",
                "Lower is quicker; raise it if haptics stutter",
                WIRED_BUFFERS.iter().map(|ms| format!("{ms} ms")).collect(),
                nearest(&WIRED_BUFFERS, c.wired_audio_buffer_ms),
            ),
        ],
        1 => vec![
            toggle(
                Id::Haptics,
                "HD haptics",
                "Pass the game's haptic feedback to the controller",
                c.haptics_enabled,
            ),
            choice(
                Id::HapticStrength,
                "Haptics strength",
                "How strong the voice-coil feedback feels",
                GAINS
                    .iter()
                    .map(|g| format!("{}%", *g as u32 * 10))
                    .collect(),
                nearest(&GAINS, c.haptics_gain),
            ),
            choice(
                Id::RumbleStrength,
                "Rumble strength",
                "For games that only use classic rumble",
                GAINS
                    .iter()
                    .map(|g| format!("{}%", *g as u32 * 10))
                    .collect(),
                nearest(&GAINS, c.rumble_gain),
            ),
        ],
        2 => vec![
            toggle(
                Id::Speaker,
                "Game sound on the controller",
                "The controller speaker and headset jack",
                c.audio_enabled,
            ),
            choice(
                Id::Route,
                "Sound output",
                "Automatic follows the game and the headset jack",
                vec!["Automatic".into(), "Speaker".into(), "Headset".into()],
                c.audio_route.min(2) as usize,
            ),
            Row {
                id: Id::Volume,
                title: "Speaker volume",
                detail: "When the game does not set its own".into(),
                value: Value::Slider(((c.speaker_volume as u32 * 100 + 127) / 255) as u8),
            },
            Row {
                id: Id::NoticeVolume,
                title: "Notification sound volume",
                detail: "Bridge started and low battery sounds".into(),
                value: Value::Slider(c.controller_sound_volume.min(100)),
            },
        ],
        4 => {
            let slider = |id, title, detail: &str, value: u8| Row {
                id,
                title,
                detail: detail.into(),
                value: Value::Slider(value.min(crate::deadzone::MAX)),
            };
            vec![
                slider(
                    Id::LeftInner,
                    "Left stick dead zone",
                    "Ignore small movements around the centre (stick drift)",
                    c.deadzone_left_inner,
                ),
                slider(
                    Id::LeftOuter,
                    "Left stick outer dead zone",
                    "Reach full tilt before the edge",
                    c.deadzone_left_outer,
                ),
                slider(
                    Id::RightInner,
                    "Right stick dead zone",
                    "Ignore small movements around the centre (stick drift)",
                    c.deadzone_right_inner,
                ),
                slider(
                    Id::RightOuter,
                    "Right stick outer dead zone",
                    "Reach full tilt before the edge",
                    c.deadzone_right_outer,
                ),
            ]
        }
        _ => vec![
            toggle(
                Id::Mic,
                "Microphone",
                "Use the controller's microphone in games and calls",
                c.microphone_enabled,
            ),
            choice(
                Id::MicGain,
                "Microphone boost",
                "Raise the level if others hear you too quietly",
                MIC_GAINS.iter().map(|g| format!("+{g} dB")).collect(),
                nearest(&MIC_GAINS, c.microphone_gain_db),
            ),
        ],
    }
}

fn settings_rows(section: usize, c: &Config, login: bool) -> Vec<Row> {
    match section {
        0 => vec![
            toggle(
                Id::StartWithWindows,
                "Start with Windows",
                "Open quietly in the tray when you sign in",
                login,
            ),
            toggle(
                Id::AutoBridge,
                "Start when a DualSense connects",
                "Bridge by itself when the controller turns on",
                c.auto_bridge,
            ),
            toggle(
                Id::AutoStart,
                "Start the bridge when Corda opens",
                "Wait for the controller from the start",
                c.auto_start,
            ),
            choice(
                Id::CloseAction,
                "When the window closes",
                "The bridge keeps running in the tray",
                vec!["Ask".into(), "Keep in tray".into(), "Exit".into()],
                match c.close_action {
                    CloseAction::Ask => 0,
                    CloseAction::Tray => 1,
                    CloseAction::Exit => 2,
                },
            ),
            toggle(
                Id::Fullscreen,
                "Open full screen",
                "Use Corda like a console menu on a TV",
                c.console_fullscreen,
            ),
        ],
        1 => vec![
            choice(
                Id::Battery,
                "Low battery warning",
                "Notify when the controller battery drops to",
                BATTERY
                    .iter()
                    .map(|b| {
                        if *b == 0 {
                            "Off".into()
                        } else {
                            format!("{b}%")
                        }
                    })
                    .collect(),
                nearest(&BATTERY, c.battery_threshold),
            ),
            toggle(
                Id::MuteLightBattery,
                "Blink the mute light",
                "Pulse the controller's mute light while the battery is low",
                c.mute_light_low_battery,
            ),
        ],
        2 => {
            let file = |sound: crate::sounds::Sound| -> String {
                let path = c.sound_settings().files[crate::sounds::index(sound)].clone();
                if path.trim().is_empty() {
                    "Default".into()
                } else {
                    let name = std::path::Path::new(path.trim())
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or(path);
                    if name.chars().count() > 22 {
                        format!("{}…", name.chars().take(21).collect::<String>())
                    } else {
                        name
                    }
                }
            };
            use crate::sounds::Sound;
            vec![
                toggle(
                    Id::Sounds,
                    "Interface sounds",
                    "Clicks in menus, capture bar and screenshot sounds",
                    c.console_sounds,
                ),
                toggle(
                    Id::ControllerSounds,
                    "Sounds on the controller",
                    "Bridge started and low battery, on the controller speaker",
                    c.controller_sounds,
                ),
                Row {
                    id: Id::SoundFile(Sound::BridgeStarted),
                    title: "Bridge started",
                    detail: "Plays on the controller".into(),
                    value: Value::Action(file(Sound::BridgeStarted)),
                },
                Row {
                    id: Id::SoundFile(Sound::LowBattery),
                    title: "Low battery",
                    detail: "Plays on the controller".into(),
                    value: Value::Action(file(Sound::LowBattery)),
                },
                Row {
                    id: Id::SoundFile(Sound::Navigate),
                    title: "Navigate",
                    detail: "Moving between items, on the PC".into(),
                    value: Value::Action(file(Sound::Navigate)),
                },
                Row {
                    id: Id::SoundFile(Sound::Select),
                    title: "Select",
                    detail: "Choosing an item, on the PC".into(),
                    value: Value::Action(file(Sound::Select)),
                },
                Row {
                    id: Id::SoundFile(Sound::OpenBar),
                    title: "Capture bar opens",
                    detail: "Plays on the PC".into(),
                    value: Value::Action(file(Sound::OpenBar)),
                },
                Row {
                    id: Id::SoundFile(Sound::Screenshot),
                    title: "Screenshot taken",
                    detail: "Plays on the PC".into(),
                    value: Value::Action(file(Sound::Screenshot)),
                },
                Row {
                    id: Id::ResetSounds,
                    title: "Use the built-in sounds",
                    detail: "Forget the custom files above".into(),
                    value: Value::Action("Reset".into()),
                },
            ]
        }
        3 => vec![Row {
            id: Id::Language,
            title: "Language",
            detail: "Changing it restarts Corda".into(),
            value: Value::Action(if c.language == "auto" {
                "Automatic".into()
            } else {
                c.language.clone()
            }),
        }],
        _ => vec![
            Row {
                id: Id::Version,
                title: "Corda",
                detail: "Based on OpenDS by Jac0b-Shi · GPL-3.0".into(),
                value: Value::Info(format!("Version {}", env!("CARGO_PKG_VERSION"))),
            },
            toggle(
                Id::Updates,
                "Check for updates",
                "Look for new versions when Corda starts",
                c.check_updates,
            ),
        ],
    }
}

fn capture_rows(c: &Config) -> Vec<Row> {
    let replay = if c.share_replay {
        c.share_replay_minutes
    } else {
        0
    };
    vec![
        toggle(
            Id::ShareEnabled,
            "Use Create for captures",
            "Press: capture bar · hold: screenshot",
            c.share_enabled,
        ),
        toggle(
            Id::Touchpad,
            "Touchpad left half sends Create",
            "For games that use it as the map button",
            c.share_touchpad_create,
        ),
        toggle(
            Id::PauseGame,
            "Pause the game when the bar opens",
            "Presses Options for you; unpause yourself afterwards",
            c.share_pause_game,
        ),
        toggle(
            Id::WholeScreen,
            "Record the whole screen",
            "Off: only the game, never other windows or monitors",
            c.share_whole_screen,
        ),
        choice(
            Id::Replay,
            "Recent gameplay",
            "Keep the last minutes while bridging",
            REPLAY
                .iter()
                .map(|m| match m {
                    0 => "Off".to_string(),
                    1 => "1 minute".into(),
                    m => format!("{m} minutes"),
                })
                .collect(),
            nearest(&REPLAY, replay),
        ),
        choice(
            Id::Resolution,
            "Resolution",
            "Clips and recordings, never above your screen",
            crate::replay_store::RESOLUTIONS
                .iter()
                .map(|l| {
                    if *l == 2160 {
                        "4K".to_string()
                    } else {
                        format!("{l}p")
                    }
                })
                .collect(),
            crate::replay_store::RESOLUTIONS
                .iter()
                .position(|l| *l == c.share_resolution)
                .unwrap_or(2),
        ),
        Row {
            id: Id::Folder,
            title: "Save to",
            detail: if c.share_folder.trim().is_empty() {
                "Pictures\\Corda and Videos\\Corda".into()
            } else {
                c.share_folder.clone()
            },
            value: Value::Action("Change".into()),
        },
    ]
}

/// Applies a step (+1/-1) or a press (0) to a row. Returns the new config, or
/// a command for rows that act instead of storing a value.
enum Effect {
    Config(Config),
    Login(bool),
    ChooseFolder,
    ChooseSound(crate::sounds::Sound),
    Advanced(u8),
    None,
}

fn percent(id: Id, c: &Config) -> Option<u8> {
    match id {
        Id::Volume => Some(((c.speaker_volume as u32 * 100 + 127) / 255) as u8),
        Id::NoticeVolume => Some(c.controller_sound_volume.min(100)),
        Id::LeftInner => Some(c.deadzone_left_inner),
        Id::LeftOuter => Some(c.deadzone_left_outer),
        Id::RightInner => Some(c.deadzone_right_inner),
        Id::RightOuter => Some(c.deadzone_right_outer),
        _ => None,
    }
}

fn set_percent(id: Id, c: &Config, value: u8) -> Effect {
    let mut n = c.clone();
    match id {
        Id::Volume => n.speaker_volume = ((value.min(100) as u32 * 255 + 50) / 100) as u8,
        Id::NoticeVolume => n.controller_sound_volume = value.min(100),
        Id::LeftInner => n.deadzone_left_inner = value.min(crate::deadzone::MAX),
        Id::LeftOuter => n.deadzone_left_outer = value.min(crate::deadzone::MAX),
        Id::RightInner => n.deadzone_right_inner = value.min(crate::deadzone::MAX),
        Id::RightOuter => n.deadzone_right_outer = value.min(crate::deadzone::MAX),
        _ => return Effect::None,
    }
    if n == *c {
        Effect::None
    } else {
        Effect::Config(n)
    }
}

fn change(id: Id, c: &Config, login: bool, step: i32) -> Effect {
    let mut n = c.clone();
    let cycle = |len: usize, index: usize| -> usize {
        let len = len as i32;
        let s = if step == 0 { 1 } else { step };
        (((index as i32 + s) % len + len) % len) as usize
    };
    let clamp = |len: usize, index: usize| -> usize {
        if step == 0 {
            (index + 1) % len
        } else {
            (index as i32 + step).clamp(0, len as i32 - 1) as usize
        }
    };
    match id {
        Id::Device => return Effect::Advanced(2),
        Id::Reconnect => n.reconnect = !n.reconnect,
        Id::Hide => n.hide_device = !n.hide_device,
        Id::EdgeAsDs => n.edge_as_ds = !n.edge_as_ds,
        Id::Priority => n.multimedia_priority = !n.multimedia_priority,
        Id::Wired => n.wired_enabled = !n.wired_enabled,
        Id::WiredBuffer => {
            n.wired_audio_buffer_ms = WIRED_BUFFERS[clamp(
                WIRED_BUFFERS.len(),
                nearest(&WIRED_BUFFERS, n.wired_audio_buffer_ms),
            )]
        }
        Id::Haptics => n.haptics_enabled = !n.haptics_enabled,
        Id::HapticStrength => {
            n.haptics_gain = GAINS[clamp(GAINS.len(), nearest(&GAINS, n.haptics_gain))]
        }
        Id::RumbleStrength => {
            n.rumble_gain = GAINS[clamp(GAINS.len(), nearest(&GAINS, n.rumble_gain))]
        }
        Id::Speaker => n.audio_enabled = !n.audio_enabled,
        Id::Route => n.audio_route = cycle(3, n.audio_route.min(2) as usize) as u8,
        Id::Volume | Id::NoticeVolume => {
            if step == 0 {
                return Effect::None;
            }
            let current = percent(id, c).unwrap_or(0) as i32;
            return set_percent(id, c, (current + step * 5).clamp(0, 100) as u8);
        }
        Id::LeftInner | Id::LeftOuter | Id::RightInner | Id::RightOuter => {
            if step == 0 {
                return Effect::None;
            }
            let current = percent(id, c).unwrap_or(0) as i32;
            let max = crate::deadzone::MAX as i32;
            return set_percent(id, c, (current + step).clamp(0, max) as u8);
        }
        Id::Mic => n.microphone_enabled = !n.microphone_enabled,
        Id::MicGain => {
            n.microphone_gain_db =
                MIC_GAINS[clamp(MIC_GAINS.len(), nearest(&MIC_GAINS, n.microphone_gain_db))]
        }
        Id::ShareEnabled => n.share_enabled = !n.share_enabled,
        Id::Touchpad => n.share_touchpad_create = !n.share_touchpad_create,
        Id::PauseGame => n.share_pause_game = !n.share_pause_game,
        Id::WholeScreen => n.share_whole_screen = !n.share_whole_screen,
        Id::Replay => {
            let current = if n.share_replay {
                n.share_replay_minutes
            } else {
                0
            };
            let next = REPLAY[clamp(REPLAY.len(), nearest(&REPLAY, current))];
            n.share_replay = next != 0;
            if next != 0 {
                n.share_replay_minutes = next;
            }
        }
        Id::Resolution => {
            let r = crate::replay_store::RESOLUTIONS;
            let i = r.iter().position(|l| *l == n.share_resolution).unwrap_or(2);
            n.share_resolution = r[clamp(r.len(), i)];
        }
        Id::Folder => return Effect::ChooseFolder,
        Id::StartWithWindows => return Effect::Login(!login),
        Id::AutoStart => n.auto_start = !n.auto_start,
        Id::AutoBridge => n.auto_bridge = !n.auto_bridge,
        Id::CloseAction => {
            let i = match n.close_action {
                CloseAction::Ask => 0,
                CloseAction::Tray => 1,
                CloseAction::Exit => 2,
            };
            n.close_action = match cycle(3, i) {
                0 => CloseAction::Ask,
                1 => CloseAction::Tray,
                _ => CloseAction::Exit,
            };
        }
        Id::Fullscreen => n.console_fullscreen = !n.console_fullscreen,
        Id::Sounds => n.console_sounds = !n.console_sounds,
        Id::ControllerSounds => n.controller_sounds = !n.controller_sounds,
        Id::MuteLightBattery => n.mute_light_low_battery = !n.mute_light_low_battery,
        Id::SoundFile(sound) => return Effect::ChooseSound(sound),
        Id::ResetSounds => {
            for sound in crate::sounds::ALL {
                n.sound_file(sound).clear();
            }
        }
        Id::Battery => {
            n.battery_threshold =
                BATTERY[clamp(BATTERY.len(), nearest(&BATTERY, n.battery_threshold))]
        }
        Id::Language => return Effect::Advanced(5),
        Id::Version => return Effect::None,
        Id::Updates => n.check_updates = !n.check_updates,
    }
    if n == *c {
        Effect::None
    } else {
        Effect::Config(n)
    }
}

// ---------------------------------------------------------------- captures

#[derive(Clone)]
pub(crate) struct Capture {
    pub path: PathBuf,
    pub video: bool,
    pub game: String,
    pub modified: SystemTime,
}
pub(crate) struct Thumb {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub(crate) fn latest_captures(folder: &str) -> Vec<Capture> {
    let mut found = Vec::new();
    for (root, video) in [
        (crate::capture::screenshot_root(folder), false),
        (crate::capture::video_root(folder), true),
    ] {
        let Ok(games) = std::fs::read_dir(&root) else {
            continue;
        };
        for game in games.flatten() {
            let Ok(files) = std::fs::read_dir(game.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                if ext != if video { "mp4" } else { "png" } {
                    continue;
                }
                if let Ok(modified) = file.metadata().and_then(|m| m.modified()) {
                    found.push(Capture {
                        path,
                        video,
                        game: game.file_name().to_string_lossy().into_owned(),
                        modified,
                    });
                }
            }
        }
    }
    found.sort_by(|a, b| b.modified.cmp(&a.modified));
    found.truncate(5);
    found
}

/// Thumbnails come from Windows' own thumbnail cache (works for MP4 and PNG).
pub(crate) fn load_thumbnails(captures: Vec<Capture>) -> Vec<Thumb> {
    use windows::{
        core::HSTRING,
        Win32::{
            Foundation::SIZE,
            System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
            UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT},
        },
    };
    let mut thumbs = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        for c in captures {
            let name = HSTRING::from(c.path.as_os_str());
            let Ok(factory) =
                SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(&name, None)
            else {
                continue;
            };
            let Ok(bitmap) = factory.GetImage(SIZE { cx: 384, cy: 216 }, SIIGBF_RESIZETOFIT) else {
                continue;
            };
            let hbm = bitmap.0 as winapi::shared::windef::HBITMAP;
            let mut info: winapi::um::wingdi::BITMAP = std::mem::zeroed();
            winapi::um::wingdi::GetObjectW(
                hbm as _,
                std::mem::size_of::<winapi::um::wingdi::BITMAP>() as i32,
                &mut info as *mut _ as *mut c_void,
            );
            let (w, h) = (
                info.bmWidth.max(1) as u32,
                info.bmHeight.unsigned_abs().max(1),
            );
            let mut header: winapi::um::wingdi::BITMAPINFO = std::mem::zeroed();
            header.bmiHeader.biSize =
                std::mem::size_of::<winapi::um::wingdi::BITMAPINFOHEADER>() as u32;
            header.bmiHeader.biWidth = w as i32;
            header.bmiHeader.biHeight = -(h as i32);
            header.bmiHeader.biPlanes = 1;
            header.bmiHeader.biBitCount = 32;
            header.bmiHeader.biCompression = winapi::um::wingdi::BI_RGB;
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            let dc = winapi::um::winuser::GetDC(null_mut());
            let lines = winapi::um::wingdi::GetDIBits(
                dc,
                hbm,
                0,
                h,
                bgra.as_mut_ptr() as *mut c_void,
                &mut header,
                winapi::um::wingdi::DIB_RGB_COLORS,
            );
            winapi::um::winuser::ReleaseDC(null_mut(), dc);
            winapi::um::wingdi::DeleteObject(hbm as _);
            if lines > 0 {
                thumbs.push(Thumb {
                    path: c.path,
                    width: w,
                    height: h,
                    bgra,
                });
            }
        }
    }
    thumbs
}

fn ago(t: SystemTime) -> String {
    let s = t.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86399 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

// ---------------------------------------------------------------- sounds

pub(crate) fn play(kind: u8) {
    use crate::sounds::Sound;
    crate::sounds::play_on_pc(if kind == 0 {
        Sound::Navigate
    } else {
        Sound::Select
    });
}

// ---------------------------------------------------------------- window

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Tile(usize),
    Power,
    Back,
    Section(usize),
    Row(usize),
    Step(usize, i32),
    Slider(usize),
    Thumb(usize),
    OpenFolder,
}

struct Particle {
    x: f32,
    y: f32,
    r: f32,
    a: f32,
    vx: f32,
    vy: f32,
    warm: bool,
}

struct Ui {
    hwnd: HWND,
    host: std::rc::Rc<dyn Host>,
    gfx: Option<Gfx>,
    screen: Screen,
    home: usize,
    section: usize,
    row: usize,
    in_rows: bool,
    /// Captures screen: thumbnails first (0..=5, 5 = Open folder), then rows.
    cap_strip: Option<usize>,
    hits: Vec<(D2D1_RECT_F, Hit)>,
    scale: (f32, f32, f32),
    particles: Vec<Particle>,
    started: Instant,
    last_frame: Instant,
    status: Status,
    config: Option<Config>,
    login: bool,
    connected_since: Option<Instant>,
    rate: (u64, Instant, f32),
    captures: Vec<Capture>,
    thumbs_pending: bool,
    captures_scanned: Option<Instant>,
    fullscreen: bool,
    placement: Option<WINDOWPLACEMENT>,
    /// Set when the current input already played a sound.
    sounded: std::cell::Cell<bool>,
    /// Last mouse position in layout coordinates, for sliders.
    mouse_x: f32,
    /// Settings list scrolling: offset, its limit, the page it belongs to,
    /// and whether the focused row should be brought into view.
    scroll: std::cell::Cell<f32>,
    max_scroll: std::cell::Cell<f32>,
    scroll_page: std::cell::Cell<Option<(Screen, usize)>>,
    reveal: std::cell::Cell<bool>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// Things that may run nested message loops or call back into the host; run
/// after the UI state is released.
enum Command {
    Apply(Config),
    Login(bool),
    ChooseFolder,
    ChooseSound(crate::sounds::Sound),
    Advanced(u8),
    Start,
    Stop,
    Close,
    Open(PathBuf),
    OpenFolder,
}

impl Ui {
    fn cfg(&self) -> Config {
        self.config.clone().unwrap_or_default()
    }

    fn rows(&self) -> Vec<Row> {
        let c = self.cfg();
        match self.screen {
            Screen::Controller => controller_rows(self.section, &c),
            Screen::Settings => settings_rows(self.section, &c, self.login),
            Screen::Captures => capture_rows(&c),
            Screen::Home => Vec::new(),
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        match self.screen {
            Screen::Controller => &CONTROLLER_SECTIONS,
            Screen::Settings => &SETTINGS_SECTIONS,
            _ => &[],
        }
    }

    fn sound(&self, kind: u8) {
        self.sounded.set(true);
        if self.config.as_ref().is_some_and(|c| c.console_sounds) {
            play(kind);
        }
    }

    fn go(&mut self, screen: Screen) {
        self.screen = screen;
        self.section = 0;
        self.row = 0;
        self.in_rows = matches!(screen, Screen::Captures);
        self.cap_strip = None;
        if screen == Screen::Captures {
            self.scan_captures();
        }
    }

    fn scan_captures(&mut self) {
        self.captures_scanned = Some(Instant::now());
        let folder = self.cfg().share_folder;
        let captures = latest_captures(&folder);
        let changed = captures
            .iter()
            .map(|c| &c.path)
            .ne(self.captures.iter().map(|c| &c.path));
        self.captures = captures;
        if changed && !self.thumbs_pending {
            self.thumbs_pending = true;
            let list = self.captures.clone();
            let hwnd = self.hwnd as isize;
            std::thread::spawn(move || {
                let thumbs = load_thumbnails(list);
                let raw = Box::into_raw(Box::new(thumbs));
                unsafe {
                    if PostMessageW(hwnd as HWND, WM_UI_THUMBS, 0, raw as LPARAM) == 0 {
                        drop(Box::from_raw(raw));
                    }
                }
            });
        }
    }

    /// Change the focused row's value with left/right (`step` ±1) or a press (0).
    fn change_row(&mut self, index: usize, step: i32, out: &mut Vec<Command>) {
        let rows = self.rows();
        let Some(row) = rows.get(index) else { return };
        if step != 0 && !matches!(row.value, Value::Choice(..) | Value::Slider(_)) {
            return;
        }
        match change(row.id, &self.cfg(), self.login, step) {
            Effect::Config(c) => {
                self.config = Some(c.clone());
                out.push(Command::Apply(c));
                self.sound(1);
            }
            Effect::Login(on) => {
                self.login = on;
                out.push(Command::Login(on));
                self.sound(1);
            }
            Effect::ChooseFolder => out.push(Command::ChooseFolder),
            Effect::ChooseSound(sound) => out.push(Command::ChooseSound(sound)),
            Effect::Advanced(page) => out.push(Command::Advanced(page)),
            Effect::None => {}
        }
    }

    fn activate_home(&mut self, out: &mut Vec<Command>) {
        self.sound(1);
        match self.home {
            0 => self.go(Screen::Controller),
            1 => self.go(Screen::Captures),
            2 => self.go(Screen::Settings),
            3 => out.push(Command::Advanced(0)),
            _ => {
                if self.status.running {
                    out.push(Command::Stop);
                } else {
                    out.push(Command::Start);
                }
            }
        }
    }

    /// Both sticks live: the raw position (dot), what the game gets (ring),
    /// and the dead zones as shaded circles.
    unsafe fn stick_preview(&self, g: &mut Gfx, top: f32) {
        let zones = crate::deadzone::zones();
        let raw = crate::deadzone::raw();
        let radius = 90.;
        for (i, (name, cx)) in [("Left stick", 640.), ("Right stick", 984.)]
            .into_iter()
            .enumerate()
        {
            let cy = top + radius + 10.;
            let zone = zones[i];
            g.circle(cx, cy, radius, rgba(1., 1., 1., 0.05));
            g.ring(cx, cy, radius, rgba(1., 1., 1., 0.25), 1.5);
            if zone.outer > 0 {
                let edge = radius * (1. - zone.outer as f32 / 100.);
                g.ring(cx, cy, edge, hex(ACCENT, 0.5), 1.5);
            }
            if zone.inner > 0 {
                g.circle(cx, cy, radius * zone.inner as f32 / 100., hex(ACCENT, 0.25));
            }
            let (x, y) = raw[i];
            let (ox, oy) = crate::deadzone::shape(x, y, zone);
            let at = |v: u8| (v as f32 - 128.) / 127. * radius;
            g.circle(cx + at(x), cy + at(y), 6., hex(0xffffff, 0.9));
            g.ring(cx + at(ox), cy + at(oy), 11., hex(ACCENT, 1.), 2.5);
            g.text(
                name,
                rect(cx - 120., cy + radius + 12., cx + 120., cy + radius + 36.),
                15.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Center,
                hex(FAINT, 1.),
            );
        }
    }

    /// Mouse wheel over a settings list: scrolls without moving the focus.
    fn wheel(&mut self, notches: f32) {
        if matches!(self.screen, Screen::Controller | Screen::Settings) {
            let s = (self.scroll.get() - notches * 76.).clamp(0., self.max_scroll.get());
            self.scroll.set(s);
        }
    }

    fn back(&mut self) {
        match self.screen {
            Screen::Home => return,
            Screen::Controller | Screen::Settings if self.in_rows => self.in_rows = false,
            _ => {
                self.home = match self.screen {
                    Screen::Controller => 0,
                    Screen::Captures => 1,
                    _ => 2,
                };
                self.screen = Screen::Home;
            }
        }
        self.sound(0);
    }

    fn nav(&mut self, event: Event, out: &mut Vec<Command>) {
        self.sounded.set(false);
        self.reveal.set(true);
        let before = (
            self.screen,
            self.home,
            self.section,
            self.row,
            self.in_rows,
            self.cap_strip,
        );
        match self.screen {
            Screen::Home => match event {
                Event::Left if self.home < 4 => self.home = self.home.saturating_sub(1),
                Event::Right if self.home < 4 => self.home = (self.home + 1).min(3),
                Event::Down => self.home = 4,
                Event::Up if self.home == 4 => self.home = 1,
                Event::Confirm => self.activate_home(out),
                _ => {}
            },
            Screen::Controller | Screen::Settings => {
                let rows = self.rows().len();
                let sections = self.sections().len();
                match event {
                    Event::Back => self.back(),
                    Event::Up if !self.in_rows => {
                        self.section = self.section.saturating_sub(1);
                        self.row = 0;
                    }
                    Event::Down if !self.in_rows => {
                        self.section = (self.section + 1).min(sections - 1);
                        self.row = 0;
                    }
                    Event::Right | Event::Confirm if !self.in_rows => {
                        if self.screen == Screen::Settings && self.section == 5 {
                            out.push(Command::Advanced(2));
                        } else if rows > 0 {
                            self.in_rows = true;
                        }
                    }
                    Event::Up => self.row = self.row.saturating_sub(1),
                    Event::Down => self.row = (self.row + 1).min(rows.saturating_sub(1)),
                    Event::Left | Event::Right => {
                        let is_choice = matches!(
                            self.rows().get(self.row).map(|r| &r.value),
                            Some(Value::Choice(..) | Value::Slider(_))
                        );
                        if is_choice {
                            self.change_row(
                                self.row,
                                if event == Event::Left { -1 } else { 1 },
                                out,
                            );
                        } else if event == Event::Left {
                            self.in_rows = false;
                        }
                    }
                    Event::Confirm => self.change_row(self.row, 0, out),
                    _ => {}
                }
            }
            Screen::Captures => {
                let thumbs = self.captures.len();
                match (event, self.cap_strip) {
                    (Event::Back, _) => self.back(),
                    (Event::Left, Some(i)) => {
                        self.cap_strip = Some(if i == 5 {
                            if thumbs > 0 {
                                thumbs - 1
                            } else {
                                5
                            }
                        } else {
                            i.saturating_sub(1)
                        })
                    }
                    (Event::Right, Some(i)) => {
                        self.cap_strip = Some(if i + 1 < thumbs { i + 1 } else { 5 })
                    }
                    (Event::Down, Some(_)) => {
                        self.cap_strip = None;
                        self.row = 0;
                    }
                    (Event::Confirm, Some(i)) => {
                        if let Some(c) = self.captures.get(i).filter(|_| i < 5) {
                            out.push(Command::Open(c.path.clone()));
                        } else {
                            out.push(Command::OpenFolder);
                        }
                        self.sound(1);
                    }
                    (Event::Up, None) if self.row < 2 => {
                        self.cap_strip = Some(if thumbs > 0 { 0 } else { 5 });
                    }
                    (Event::Up, None) => self.row = if self.row == 4 { 2 } else { self.row - 2 },
                    (Event::Down, None) => self.row = (self.row + 2).min(4),
                    (Event::Left, None) if self.row < 4 && self.row % 2 == 1 => self.row -= 1,
                    (Event::Right, None) if self.row < 4 && self.row % 2 == 0 => self.row += 1,
                    (Event::Left | Event::Right, None) => {
                        self.change_row(self.row, if event == Event::Left { -1 } else { 1 }, out)
                    }
                    (Event::Confirm, None) => self.change_row(self.row, 0, out),
                    _ => {}
                }
            }
        }
        // One sound per press: a select sound already played must not be cut
        // off by the move sound for the focus change it caused.
        if !self.sounded.get()
            && before
                != (
                    self.screen,
                    self.home,
                    self.section,
                    self.row,
                    self.in_rows,
                    self.cap_strip,
                )
        {
            self.sound(if event == Event::Confirm { 1 } else { 0 });
        }
    }

    /// Sets a slider from the mouse position.
    fn slide(&mut self, index: usize, out: &mut Vec<Command>) {
        let Some((r, _)) = self.hits.iter().find(|(_, h)| *h == Hit::Slider(index)) else {
            return;
        };
        let (left, right) = (r.left + 12., r.right - 12.);
        let value = (((self.mouse_x - left) / (right - left)).clamp(0., 1.) * 100.).round() as u8;
        let rows = self.rows();
        let Some(row) = rows.get(index) else { return };
        if let Effect::Config(c) = set_percent(row.id, &self.cfg(), value) {
            self.config = Some(c.clone());
            out.push(Command::Apply(c));
        }
    }

    fn hit(&mut self, x: f32, y: f32) -> Option<Hit> {
        let (s, ox, oy) = self.scale;
        let (lx, ly) = ((x - ox) / s, (y - oy) / s);
        self.mouse_x = lx;
        // Later entries are drawn on top; check them first.
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| lx >= r.left && lx <= r.right && ly >= r.top && ly <= r.bottom)
            .map(|(_, h)| *h)
    }

    /// Moves focus to what the mouse is over.
    fn hover(&mut self, hit: Hit) {
        let before = (
            self.home,
            self.section,
            self.row,
            self.in_rows,
            self.cap_strip,
        );
        match hit {
            Hit::Tile(i) => self.home = i,
            Hit::Power => self.home = 4,
            Hit::Section(_) => {}
            Hit::Row(i) | Hit::Step(i, _) | Hit::Slider(i) => {
                self.row = i;
                self.in_rows = true;
                self.cap_strip = None;
            }
            Hit::Thumb(i) => self.cap_strip = Some(i),
            Hit::OpenFolder => self.cap_strip = Some(5),
            Hit::Back => {}
        }
        if before
            != (
                self.home,
                self.section,
                self.row,
                self.in_rows,
                self.cap_strip,
            )
        {
            self.sound(0);
        }
    }

    fn click(&mut self, hit: Hit, out: &mut Vec<Command>) {
        self.hover(hit);
        match hit {
            Hit::Tile(_) | Hit::Power => self.activate_home(out),
            Hit::Back => {
                self.in_rows = false;
                self.back();
            }
            Hit::Section(i) => {
                if self.screen == Screen::Settings && i == 5 {
                    out.push(Command::Advanced(2));
                } else {
                    self.section = i;
                    self.row = 0;
                    self.in_rows = false;
                    self.sound(0);
                }
            }
            Hit::Row(i) => self.change_row(i, 0, out),
            Hit::Step(i, step) => self.change_row(i, step, out),
            Hit::Slider(i) => self.slide(i, out),
            Hit::Thumb(i) => {
                if let Some(c) = self.captures.get(i) {
                    out.push(Command::Open(c.path.clone()));
                }
            }
            Hit::OpenFolder => out.push(Command::OpenFolder),
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;
        for p in &mut self.particles {
            p.x += p.vx * dt;
            p.y += p.vy * dt;
            if p.x < -60. {
                p.x = W + 60.;
            }
            if p.x > W + 60. {
                p.x = -60.;
            }
            if p.y < -60. {
                p.y = H + 60.;
            }
            if p.y > H + 60. {
                p.y = -60.;
            }
        }
        if let Some(s) = self.host.status() {
            if s.connected && !self.status.connected {
                self.connected_since = Some(now);
            }
            if !s.connected {
                self.connected_since = None;
            }
            let (frames, at, rate) = self.rate;
            let elapsed = now.duration_since(at).as_secs_f32();
            if elapsed >= 1. {
                let fresh = s.frames_in.saturating_sub(frames) as f32 / elapsed;
                self.rate = (
                    s.frames_in,
                    now,
                    if rate == 0. {
                        fresh
                    } else {
                        rate * 0.5 + fresh * 0.5
                    },
                );
            }
            self.status = s;
        }
        if let Some(c) = self.host.config() {
            if self.fullscreen != c.console_fullscreen {
                self.fullscreen = c.console_fullscreen;
                unsafe { self.apply_fullscreen() };
            }
            self.config = Some(c);
        }
        if self.screen == Screen::Captures
            && self
                .captures_scanned
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            self.scan_captures();
        }
    }

    unsafe fn apply_fullscreen(&mut self) {
        let hwnd = self.hwnd;
        if self.fullscreen {
            let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
            placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            GetWindowPlacement(hwnd, &mut placement);
            self.placement = Some(placement);
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(monitor, &mut info);
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
            let r = info.rcMonitor;
            SetWindowPos(
                hwnd,
                HWND_TOP,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
            );
        } else {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize);
            if let Some(p) = self.placement.take() {
                SetWindowPlacement(hwnd, &p);
            }
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
        }
    }

    // ------------------------------------------------------------ drawing

    unsafe fn paint(&mut self) {
        let hwnd = self.hwnd;
        let Some(mut gfx) = self.gfx.take() else {
            return;
        };
        if !gfx.ensure(hwnd) {
            self.gfx = Some(gfx);
            return;
        }
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut client);
        let (cw, ch) = (
            (client.right - client.left) as f32,
            (client.bottom - client.top) as f32,
        );
        let s = (cw / W).min(ch / H).max(0.1);
        let (ox, oy) = ((cw - W * s) / 2., (ch - H * s) / 2.);
        self.scale = (s, ox, oy);
        self.hits.clear();
        let t = gfx.t();
        t.BeginDraw();
        let identity = D2D1_MATRIX_3X2_F {
            matrix: [[1., 0.], [0., 1.], [0., 0.]],
        };
        t.SetTransform(&identity);
        t.Clear(&hex(0x07080d, 1.));
        // Backdrop: a cool light from the top corner over near-black.
        let corner = if self.screen == Screen::Home {
            0.15
        } else {
            0.85
        };
        gfx.bokeh(cw * corner, 0., cw.max(ch) * 0.9, 0.10, false);
        gfx.bokeh(cw * corner, ch * 0.1, cw.max(ch) * 0.45, 0.06, false);
        let m = D2D1_MATRIX_3X2_F {
            matrix: [[s, 0.], [0., s], [ox, oy]],
        };
        gfx.t().SetTransform(&m);
        let time = self.started.elapsed().as_secs_f32();
        for p in &self.particles {
            let twinkle = 0.75 + 0.25 * (time * 0.7 + p.x * 0.01).sin();
            let a = p.a * twinkle;
            gfx.bokeh(p.x, p.y, p.r, a, p.warm);
        }
        let mut hits = Vec::new();
        match self.screen {
            Screen::Home => self.draw_home(&mut gfx, &mut hits),
            Screen::Controller | Screen::Settings => self.draw_list(&mut gfx, &mut hits),
            Screen::Captures => self.draw_captures(&mut gfx, &mut hits),
        }
        self.hits = hits;
        let result = gfx.t().EndDraw(null_mut(), null_mut());
        if result as u32 == 0x8899000C {
            gfx.lost();
        }
        self.gfx = Some(gfx);
    }

    unsafe fn top_bar(&self, g: &mut Gfx, hits: &mut Vec<(D2D1_RECT_F, Hit)>) {
        if self.screen == Screen::Home {
            g.text(
                "CORDA",
                rect(48., 28., 400., 56.),
                17.,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                Align::Left,
                hex(TEXT, 1.),
            );
        } else {
            let focus = false;
            icon(g, Icon::Back, 60., 44., 18., hex(MUTED, 1.));
            g.text(
                "Home",
                rect(76., 30., 200., 58.),
                15.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Left,
                hex(if focus { TEXT } else { MUTED }, 1.),
            );
            hits.push((rect(40., 24., 150., 64.), Hit::Back));
        }
        let mut st: winapi::um::minwinbase::SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        let clock = format!("{}:{:02}", st.wHour, st.wMinute);
        g.text(
            &clock,
            rect(1000., 28., 1232., 56.),
            16.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Right,
            hex(SOFT, 1.),
        );
        if let Some(percent) = self.status.battery.percent {
            let x = 1112.;
            g.stroke(rect(x, 36., x + 23., 48.), 3., hex(SOFT, 1.), 1.5);
            g.fill(
                rect(x + 2.5, 38.5, x + 2.5 + 18. * percent as f32 / 100., 45.5),
                1.2,
                hex(if percent <= 20 { 0xff8a7a } else { SOFT }, 1.),
            );
            g.line((x + 25., 40.), (x + 25., 44.), hex(SOFT, 1.), 1.6);
            g.text(
                &format!("{percent}%"),
                rect(x - 60., 28., x - 8., 56.),
                16.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Right,
                hex(SOFT, 1.),
            );
        }
    }

    unsafe fn hints(&self, g: &mut Gfx, items: &[(Icon, &str)]) {
        let mut x = 1232.;
        for (ic, label) in items.iter().rev() {
            let width = 12. + label.chars().count() as f32 * 8.5;
            g.text(
                label,
                rect(x - width, 742., x, 770.),
                15.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Right,
                hex(SOFT, 1.),
            );
            icon(g, *ic, x - width - 16., 756., 22., hex(SOFT, 1.));
            x -= width + 46.;
        }
    }

    unsafe fn focus_ring(&self, g: &Gfx, r: D2D1_RECT_F, radius: f32) {
        for i in 1..=6 {
            let grow = i as f32 * 3.;
            g.stroke(
                rect(r.left - grow, r.top - grow, r.right + grow, r.bottom + grow),
                radius + grow,
                rgba(0.67, 0.75, 1., 0.05),
                3.,
            );
        }
        g.stroke(r, radius, rgba(1., 1., 1., 0.92), 2.);
    }

    unsafe fn draw_home(&self, g: &mut Gfx, hits: &mut Vec<(D2D1_RECT_F, Hit)>) {
        self.top_bar(g, hits);
        let s = &self.status;
        let (title, subtitle) = if s.stopping {
            ("Stopping…", "Releasing the controller".to_string())
        } else if s.connected {
            (
                "Your controller is ready",
                "DualSense · Bluetooth · games see a wired controller".to_string(),
            )
        } else if s.running {
            (
                "Waiting for your controller",
                "Turn on the DualSense or press its PS button".to_string(),
            )
        } else {
            (
                "Ready when you are",
                "Start the bridge to use your DualSense wirelessly".to_string(),
            )
        };
        g.text(
            title,
            rect(0., 110., W, 170.),
            46.,
            DWRITE_FONT_WEIGHT_LIGHT,
            Align::Center,
            hex(TEXT, 1.),
        );
        g.text(
            &subtitle,
            rect(0., 172., W, 200.),
            19.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Center,
            hex(MUTED, 1.),
        );
        let c = self.cfg();
        let replay = if c.share_replay {
            format!(
                "Recent gameplay: {} min · {}",
                c.share_replay_minutes,
                if c.share_resolution == 2160 {
                    "4K".to_string()
                } else {
                    format!("{}p", c.share_resolution)
                }
            )
        } else {
            "Recent gameplay off".into()
        };
        let tiles = [
            (Icon::Controller, "Controller & audio", String::new()),
            (Icon::Captures, "Captures", replay),
            (Icon::Settings, "Settings", String::new()),
            (Icon::Advanced, "Advanced", String::new()),
        ];
        let total = 4. * 150. + 3. * 56. + 40.;
        let mut x = (W - total) / 2.;
        for (i, (ic, label, sub)) in tiles.iter().enumerate() {
            let active = self.home == i;
            let w = if active { 190. } else { 150. };
            let cx = x + w / 2.;
            if active {
                let r = 78.;
                let cy = 270. + r;
                for k in 1..=8 {
                    g.ring(cx, cy, r + k as f32 * 3., rgba(0.67, 0.75, 1., 0.045), 3.);
                }
                g.ring(cx, cy, r - 1.5, hex(0xf4f6fb, 1.), 3.);
                g.circle(cx, cy, r - 9., hex(0x2a3047, 1.));
                icon(g, *ic, cx, cy, 62., hex(0xffffff, 1.));
                g.text(
                    label,
                    rect(x - 40., 440., x + w + 40., 466.),
                    20.,
                    DWRITE_FONT_WEIGHT_MEDIUM,
                    Align::Center,
                    hex(TEXT, 1.),
                );
                if !sub.is_empty() {
                    g.text(
                        sub,
                        rect(x - 60., 468., x + w + 60., 490.),
                        14.,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        Align::Center,
                        hex(FAINT, 1.),
                    );
                }
            } else {
                let cy = 288. + 60.;
                g.circle(cx, cy, 60., rgba(1., 1., 1., 0.07));
                icon(g, *ic, cx, cy, 48., hex(0xe6eaf5, 1.));
                g.text(
                    label,
                    rect(x - 30., 425., x + w + 30., 450.),
                    17.,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    Align::Center,
                    hex(MUTED, 1.),
                );
            }
            hits.push((rect(x, 270., x + w, 470.), Hit::Tile(i)));
            x += w + 56.;
        }

        // Status strip.
        let (sx, sy, sw, sh) = ((W - 760.) / 2., 560., 760., 84.);
        g.fill(
            rect(sx, sy, sx + sw, sy + sh),
            18.,
            rgba(0.055, 0.063, 0.1, 0.82),
        );
        let uptime = self
            .connected_since
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let bridge = if s.connected {
            if uptime >= 3600 {
                format!("Running · {} h {} min", uptime / 3600, uptime / 60 % 60)
            } else {
                format!("Running · {} min", uptime / 60)
            }
        } else if s.running {
            "Waiting".into()
        } else {
            "Stopped".into()
        };
        let mut feedback = Vec::new();
        if c.haptics_enabled {
            feedback.push("Haptics");
        }
        feedback.push("triggers");
        if c.audio_enabled {
            feedback.push("speaker");
        }
        if c.microphone_enabled {
            feedback.push("mic");
        }
        let rate = self.rate.2;
        let connection = if !s.connected {
            "—".to_string()
        } else if rate >= 200. {
            format!("Excellent · {} Hz", rate.round() as u32)
        } else if rate >= 100. {
            format!("Good · {} Hz", rate.round() as u32)
        } else {
            format!("Weak · {} Hz", rate.round() as u32)
        };
        for (i, (label, value)) in [
            ("BRIDGE", bridge),
            ("FEEDBACK", feedback.join(" · ")),
            ("CONNECTION", connection),
        ]
        .iter()
        .enumerate()
        {
            let x0 = sx + i as f32 * sw / 3.;
            if i > 0 {
                g.line(
                    (x0, sy + 14.),
                    (x0, sy + sh - 14.),
                    rgba(1., 1., 1., 0.08),
                    1.,
                );
            }
            g.text(
                label,
                rect(x0 + 22., sy + 14., x0 + sw / 3., sy + 34.),
                13.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Left,
                hex(FAINT, 1.),
            );
            let mut tx = x0 + 22.;
            if i == 0 {
                let color = if s.connected {
                    0x6fd3a2
                } else if s.running {
                    0xe7c46a
                } else {
                    0x8e98b2
                };
                g.circle(tx + 4.5, sy + 56., 4.5, hex(color, 1.));
                tx += 16.;
            }
            g.text(
                value,
                rect(tx, sy + 42., x0 + sw / 3. - 10., sy + 70.),
                18.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Left,
                hex(TEXT, 1.),
            );
        }
        if !s.connected && !s.phase.is_empty() && s.running {
            g.text(
                &s.phase,
                rect(sx, sy + sh + 10., sx + sw, sy + sh + 32.),
                14.,
                DWRITE_FONT_WEIGHT_NORMAL,
                Align::Center,
                hex(FAINT, 1.),
            );
        }

        // Start/stop.
        let active = self.home == 4;
        let (px, py) = (74., 738.);
        if active {
            self.focus_ring(g, rect(px - 26., py - 26., px + 26., py + 26.), 26.);
        }
        g.circle(
            px,
            py,
            26.,
            rgba(1., 1., 1., if active { 0.16 } else { 0.08 }),
        );
        let power_color = if s.running { 0xeef1f8 } else { 0x6fd3a2 };
        g.line((px, py - 11.), (px, py - 2.), hex(power_color, 1.), 1.8);
        g.ring(px, py + 1., 9., hex(power_color, 1.), 1.8);
        g.fill(
            rect(px - 4., py - 11., px + 4., py - 5.),
            0.,
            if active {
                hex(0x2d3040, 1.)
            } else {
                hex(0x1a1c26, 1.)
            },
        );
        g.line((px, py - 12.), (px, py - 2.), hex(power_color, 1.), 1.8);
        g.text(
            if s.running {
                "Stop bridge"
            } else {
                "Start bridge"
            },
            rect(px + 40., py - 14., px + 260., py + 14.),
            15.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Left,
            hex(if active { TEXT } else { FAINT }, 1.),
        );
        hits.push((rect(px - 30., py - 30., px + 160., py + 30.), Hit::Power));
        self.hints(g, &[(Icon::Cross, "Select"), (Icon::Arrows, "Move")]);
    }

    unsafe fn row(
        &self,
        g: &mut Gfx,
        r: D2D1_RECT_F,
        row: &Row,
        index: usize,
        focused: bool,
        hits: &mut Vec<(D2D1_RECT_F, Hit)>,
    ) {
        if focused {
            self.focus_ring(g, r, 16.);
            g.fill(r, 16., rgba(1., 1., 1., 0.10));
        } else {
            g.fill(r, 16., rgba(1., 1., 1., 0.05));
        }
        let mid = (r.top + r.bottom) / 2.;
        let right_space = 260.;
        g.text(
            row.title,
            rect(r.left + 24., mid - 24., r.right - right_space, mid),
            17.,
            if focused {
                DWRITE_FONT_WEIGHT_MEDIUM
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            },
            Align::Left,
            hex(TEXT, 1.),
        );
        g.text(
            &row.detail,
            rect(r.left + 24., mid + 1., r.right - 150., mid + 22.),
            14.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Left,
            hex(if focused { MUTED } else { FAINT }, 1.),
        );
        hits.push((r, Hit::Row(index)));
        match &row.value {
            Value::Toggle(on) => {
                let (x, y) = (r.right - 24. - 52., mid - 15.);
                g.fill(
                    rect(x, y, x + 52., y + 30.),
                    15.,
                    if *on {
                        hex(ACCENT, 1.)
                    } else {
                        rgba(1., 1., 1., 0.18)
                    },
                );
                let kx = if *on { x + 37. } else { x + 15. };
                g.circle(
                    kx,
                    y + 15.,
                    12.,
                    if *on {
                        hex(0xffffff, 1.)
                    } else {
                        hex(SOFT, 1.)
                    },
                );
            }
            Value::Choice(options, i) => {
                let label = options.get(*i).cloned().unwrap_or_default();
                let color = hex(if focused { SOFT } else { FAINT }, 1.);
                let rx = r.right - 24.;
                icon(g, Icon::Back, rx - 150., mid, 14., color);
                g.text(
                    &label,
                    rect(rx - 140., mid - 14., rx - 16., mid + 14.),
                    16.,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    Align::Center,
                    hex(if focused { TEXT } else { SOFT }, 1.),
                );
                // Right chevron: the back icon mirrored.
                g.line((rx - 9., mid - 7.), (rx - 2.5, mid), color, 2.);
                g.line((rx - 2.5, mid), (rx - 9., mid + 7.), color, 2.);
                hits.push((
                    rect(rx - 166., r.top, rx - 132., r.bottom),
                    Hit::Step(index, -1),
                ));
                hits.push((
                    rect(rx - 24., r.top, rx + 10., r.bottom),
                    Hit::Step(index, 1),
                ));
            }
            Value::Action(label) => {
                let width = 24. + label.chars().count() as f32 * 8.;
                let x = r.right - 24. - width;
                g.fill(
                    rect(x, mid - 18., x + width, mid + 18.),
                    18.,
                    rgba(1., 1., 1., if focused { 0.18 } else { 0.10 }),
                );
                g.text(
                    label,
                    rect(x, mid - 18., x + width, mid + 18.),
                    15.,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    Align::Center,
                    hex(TEXT, 1.),
                );
            }
            Value::Slider(value) => {
                let (left, right) = (r.right - 330., r.right - 90.);
                let fill = left + (right - left) * *value as f32 / 100.;
                g.fill(
                    rect(left, mid - 3., right, mid + 3.),
                    3.,
                    rgba(1., 1., 1., 0.18),
                );
                g.fill(
                    rect(left, mid - 3., fill.max(left + 6.), mid + 3.),
                    3.,
                    hex(ACCENT, 1.),
                );
                g.circle(fill, mid, if focused { 11. } else { 9. }, hex(0xffffff, 1.));
                g.text(
                    &format!("{value}%"),
                    rect(right + 10., mid - 14., r.right - 24., mid + 14.),
                    16.,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    Align::Right,
                    hex(if focused { TEXT } else { SOFT }, 1.),
                );
                hits.push((
                    rect(left - 12., r.top, right + 12., r.bottom),
                    Hit::Slider(index),
                ));
            }
            Value::Info(label) => {
                g.text(
                    label,
                    rect(r.right - 300., mid - 14., r.right - 24., mid + 14.),
                    16.,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    Align::Right,
                    hex(SOFT, 1.),
                );
            }
        }
    }

    unsafe fn draw_list(&self, g: &mut Gfx, hits: &mut Vec<(D2D1_RECT_F, Hit)>) {
        self.top_bar(g, hits);
        let title = if self.screen == Screen::Controller {
            "Controller & audio"
        } else {
            "Settings"
        };
        g.text(
            title,
            rect(96., 86., 900., 140.),
            40.,
            DWRITE_FONT_WEIGHT_LIGHT,
            Align::Left,
            hex(TEXT, 1.),
        );
        let sections = self.sections();
        let mut y = 176.;
        for (i, name) in sections.iter().enumerate() {
            if self.screen == Screen::Settings && i == 5 {
                g.line((114., y + 14.), (378., y + 14.), rgba(1., 1., 1., 0.1), 1.);
                y += 29.;
            }
            let r = rect(96., y, 396., y + 50.);
            let selected = self.section == i;
            if selected {
                if !self.in_rows {
                    self.focus_ring(g, r, 12.);
                }
                g.fill(r, 12., rgba(1., 1., 1., 0.12));
            }
            g.text(
                name,
                rect(r.left + 18., r.top, r.right - 40., r.bottom),
                17.,
                if selected {
                    DWRITE_FONT_WEIGHT_MEDIUM
                } else {
                    DWRITE_FONT_WEIGHT_NORMAL
                },
                Align::Left,
                hex(if selected { 0xffffff } else { MUTED }, 1.),
            );
            if self.screen == Screen::Settings && i == 5 {
                icon(
                    g,
                    Icon::External,
                    r.right - 26.,
                    (r.top + r.bottom) / 2.,
                    16.,
                    hex(FAINT, 1.),
                );
            }
            hits.push((r, Hit::Section(i)));
            y += 54.;
        }
        let rows = self.rows();
        let (height, step) = if rows.len() > 5 {
            (66., 76.)
        } else {
            (78., 88.)
        };
        let note = match (self.screen, self.section) {
            (Screen::Controller, 4) => "Applied to everything the game receives, right away. Move the sticks to see it: the dot is the stick, the ring is what the game gets.",
            (Screen::Controller, _) => "Changes here apply the next time the bridge starts. Port, buffers and device hiding lists are under Advanced.",
            (Screen::Settings, 2) => "Custom sounds can be WAV, MP3 or most other audio files; keep them short.",
            (Screen::Settings, 3) => "The language list and language packs are in Advanced › General settings.",
            _ => "",
        };
        // Rows scroll inside this band, between the title and the hints.
        let (top, bottom) = (LIST_TOP, LIST_BOTTOM);
        let preview = self.screen == Screen::Controller && self.section == 4;
        let content = rows.len() as f32 * step - (step - height)
            + if note.is_empty() { 0. } else { 66. }
            + if preview { 230. } else { 0. };
        let max = (content - (bottom - top)).max(0.);
        let page = Some((self.screen, self.section));
        if self.scroll_page.get() != page {
            self.scroll_page.set(page);
            self.scroll.set(0.);
        }
        let mut scroll = self.scroll.get();
        if self.reveal.take() && self.in_rows && self.row < rows.len() {
            // Keep the focused row (and a hint of the next) fully in view.
            let row_top = self.row as f32 * step;
            let mut row_bottom = row_top + height;
            if self.row + 1 == rows.len() {
                row_bottom = content;
            }
            if row_top - scroll < 0. {
                scroll = row_top - if self.row == 0 { 0. } else { 24. };
            } else if row_bottom - scroll > bottom - top {
                scroll = row_bottom - (bottom - top) + 24.;
            }
        }
        let scroll = scroll.clamp(0., max);
        self.scroll.set(scroll);
        self.max_scroll.set(max);
        // Room for the focus glow, which reaches 18 px past a row.
        let clip = rect(400., top - 20., 1240., bottom + 4.);
        g.t()
            .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
        let first_hit = hits.len();
        let mut y = top - scroll;
        for (i, row) in rows.iter().enumerate() {
            if y + height > top - 20. && y < bottom + 4. {
                let r = rect(440., y, 1184., y + height);
                self.row(g, r, row, i, self.in_rows && self.row == i, hits);
            }
            y += step;
        }
        if !note.is_empty() {
            g.paragraph(
                note,
                rect(444., y + 6., 1184., y + 60.),
                14.,
                hex(FAINT, 1.),
            );
        }
        if preview {
            self.stick_preview(g, y + 80.);
        }
        g.t().PopAxisAlignedClip();
        // Only the visible part of a row can be clicked.
        for (r, _) in &mut hits[first_hit..] {
            r.top = r.top.max(top);
            r.bottom = r.bottom.min(bottom);
        }
        hits.retain(|(r, _)| r.bottom > r.top);
        if max > 0. {
            // A thin scroll indicator beside the rows.
            let track = bottom - top;
            let thumb = (track * track / content).max(40.);
            let pos = top + (track - thumb) * scroll / max;
            g.fill(rect(1204., top, 1208., bottom), 2., rgba(1., 1., 1., 0.06));
            g.fill(
                rect(1204., pos, 1208., pos + thumb),
                2.,
                rgba(1., 1., 1., 0.30),
            );
        }
        let mut hints: Vec<(Icon, &str)> = Vec::new();
        if self.in_rows {
            match rows.get(self.row).map(|r| &r.value) {
                Some(Value::Choice(..)) => hints.push((Icon::Arrows, "Change")),
                Some(Value::Slider(_)) => hints.push((Icon::Arrows, "Adjust")),
                Some(Value::Toggle(_)) => hints.push((Icon::Cross, "Toggle")),
                Some(Value::Action(_)) => hints.push((Icon::Cross, "Open")),
                _ => {}
            }
        } else {
            hints.push((Icon::Cross, "Select"));
        }
        hints.push((Icon::Circle, "Back"));
        self.hints(g, &hints);
    }

    unsafe fn draw_captures(&self, g: &mut Gfx, hits: &mut Vec<(D2D1_RECT_F, Hit)>) {
        self.top_bar(g, hits);
        g.text(
            "Captures",
            rect(96., 86., 900., 140.),
            40.,
            DWRITE_FONT_WEIGHT_LIGHT,
            Align::Left,
            hex(TEXT, 1.),
        );
        g.text(
            "LATEST CAPTURES",
            rect(96., 166., 600., 186.),
            14.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Left,
            hex(FAINT, 1.),
        );
        let open_focus = self.cap_strip == Some(5);
        let open = rect(1064., 160., 1184., 192.);
        if open_focus {
            self.focus_ring(g, open, 16.);
            g.fill(open, 16., rgba(1., 1., 1., 0.14));
        }
        g.text(
            "Open folder",
            open,
            14.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Center,
            hex(if open_focus { TEXT } else { SOFT }, 1.),
        );
        hits.push((open, Hit::OpenFolder));
        let tile_w = (1088. - 4. * 14.) / 5.;
        for i in 0..5 {
            let x = 96. + i as f32 * (tile_w + 14.);
            let r = rect(x, 198., x + tile_w, 310.);
            let capture = self.captures.get(i);
            let focused = self.cap_strip == Some(i) && capture.is_some();
            g.fill(
                r,
                12.,
                rgba(1., 1., 1., if capture.is_some() { 0.07 } else { 0.035 }),
            );
            if let Some(c) = capture {
                if let Some((bitmap, bw, bh)) = g.thumbs.get(&c.path) {
                    let (bw, bh) = (bw.max(1.), bh.max(1.));
                    let k = (tile_w / bw).max(112. / bh);
                    let (dw, dh) = (bw * k, bh * k);
                    let cx = (r.left + r.right) / 2.;
                    let cy = (r.top + r.bottom) / 2.;
                    g.t()
                        .PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                    g.t().DrawBitmap(
                        bitmap.0,
                        &rect(cx - dw / 2., cy - dh / 2., cx + dw / 2., cy + dh / 2.),
                        1.,
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        null(),
                    );
                    g.t().PopAxisAlignedClip();
                } else {
                    icon(
                        g,
                        if c.video { Icon::Video } else { Icon::Picture },
                        (r.left + r.right) / 2.,
                        (r.top + r.bottom) / 2.,
                        30.,
                        hex(FAINT, 1.),
                    );
                }
                if c.video {
                    g.fill(
                        rect(r.left + 10., r.bottom - 30., r.left + 64., r.bottom - 8.),
                        6.,
                        rgba(0., 0., 0., 0.6),
                    );
                    g.text(
                        "Video",
                        rect(r.left + 10., r.bottom - 30., r.left + 64., r.bottom - 8.),
                        12.,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        Align::Center,
                        hex(TEXT, 1.),
                    );
                }
                hits.push((r, Hit::Thumb(i)));
            }
            if focused {
                self.focus_ring(g, r, 12.);
            }
        }
        let info = match self.cap_strip.and_then(|i| self.captures.get(i)) {
            Some(c) => format!(
                "{} · {} · {}",
                c.game,
                if c.video { "video" } else { "screenshot" },
                ago(c.modified)
            ),
            None if self.captures.is_empty() => {
                "Nothing captured yet. Press Create while playing to get started.".into()
            }
            None => format!("{} recent captures", self.captures.len()),
        };
        g.text(
            &info,
            rect(96., 320., 1184., 344.),
            14.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Left,
            hex(MUTED, 1.),
        );

        let rows = self.rows();
        for (i, row) in rows.iter().enumerate() {
            let (x, w) = if i == 4 {
                (96., 1088.)
            } else if i % 2 == 0 {
                (96., 536.)
            } else {
                (648., 536.)
            };
            let y = 368. + (i / 2) as f32 * 82.;
            let r = rect(x, y, x + w, y + 70.);
            self.row(
                g,
                r,
                row,
                i,
                self.cap_strip.is_none() && self.row == i,
                hits,
            );
        }

        // Memory or disk estimate for the buffer.
        let c = self.cfg();
        let (sw, sh) = (
            GetSystemMetrics(SM_CXSCREEN).max(640) as u32,
            GetSystemMetrics(SM_CYSCREEN).max(480) as u32,
        );
        let (ow, oh) = crate::replay_store::output_size(sw, sh, c.share_resolution);
        let per_second = crate::replay_store::bitrate_for(ow, oh, 60) as f64 / 8. + 24_000.;
        let bytes = if c.share_replay {
            per_second * c.share_replay_minutes as f64 * 60.
        } else {
            0.
        };
        let in_memory = c.share_replay_minutes <= crate::replay_store::MEMORY_MINUTES;
        let total = total_memory().max(1) as f64;
        let fraction = if in_memory {
            (bytes / total).min(1.)
        } else {
            0.
        } as f32;
        let human = if bytes >= 1e9 {
            format!("{:.1} GB", bytes / 1e9)
        } else {
            format!("{} MB", (bytes / 1e6).round())
        };
        let text = if !c.share_replay {
            "Recent gameplay is off · nothing is kept".to_string()
        } else if in_memory {
            format!("Buffer uses about {human} of memory · kept in RAM, nothing written to disk")
        } else {
            format!(
                "Buffer uses about {human} of disk space · rewritten continuously while bridging"
            )
        };
        g.fill(rect(96., 700., 316., 706.), 3., rgba(1., 1., 1., 0.12));
        if in_memory && c.share_replay {
            g.fill(
                rect(96., 700., 96. + (220. * fraction).max(6.), 706.),
                3.,
                hex(ACCENT, 1.),
            );
        }
        g.text(
            &text,
            rect(330., 690., 1184., 716.),
            14.,
            DWRITE_FONT_WEIGHT_NORMAL,
            Align::Left,
            hex(MUTED, 1.),
        );

        let mut hints: Vec<(Icon, &str)> = Vec::new();
        match self.cap_strip {
            Some(_) => hints.push((Icon::Cross, "Open")),
            None => match rows.get(self.row).map(|r| &r.value) {
                Some(Value::Choice(..)) => hints.push((Icon::Arrows, "Change")),
                Some(Value::Slider(_)) => hints.push((Icon::Arrows, "Adjust")),
                Some(Value::Toggle(_)) => hints.push((Icon::Cross, "Toggle")),
                Some(Value::Action(_)) => hints.push((Icon::Cross, "Change")),
                _ => {}
            },
        }
        hints.push((Icon::Circle, "Back"));
        self.hints(g, &hints);
    }

    unsafe fn thumbs_arrived(&mut self, thumbs: Vec<Thumb>) {
        self.thumbs_pending = false;
        let Some(gfx) = self.gfx.as_mut() else { return };
        if gfx.target.is_null() {
            return;
        }
        gfx.thumbs.clear();
        for t in thumbs {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.,
                dpiY: 96.,
            };
            let mut bitmap: Com<ID2D1Bitmap> = Com::null();
            gfx.t().CreateBitmap(
                D2D1_SIZE_U {
                    width: t.width,
                    height: t.height,
                },
                t.bgra.as_ptr() as *const c_void,
                t.width * 4,
                &props,
                bitmap.out(),
            );
            if !bitmap.is_null() {
                gfx.thumbs
                    .insert(t.path, (bitmap, t.width as f32, t.height as f32));
            }
        }
    }
}

fn total_memory() -> u64 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut m = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut m).is_ok() {
            m.ullTotalPhys
        } else {
            16 << 30
        }
    }
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f)))
}

/// Runs commands with the UI state released (dialogs pump messages).
fn run(commands: Vec<Command>) {
    for command in commands {
        // Borrow the host only for the call itself.
        let Some(host) = UI.with(|u| {
            u.try_borrow()
                .ok()
                .and_then(|u| u.as_ref().map(|u| u.host.clone()))
        }) else {
            return;
        };
        match command {
            Command::Apply(c) => {
                if let Err(e) = host.apply(c) {
                    host.error(e);
                }
            }
            Command::Login(on) => {
                if let Err(e) = host.set_start_with_windows(on) {
                    host.error(e);
                    with_ui(|u| u.login = host.start_with_windows());
                }
            }
            Command::ChooseFolder => {
                let current = with_ui(|u| u.cfg().share_folder).unwrap_or_default();
                if let Some(folder) = host.choose_folder(&current) {
                    if let Some(mut c) = host.config() {
                        c.share_folder = folder;
                        if let Err(e) = host.apply(c) {
                            host.error(e);
                        }
                    }
                }
            }
            Command::ChooseSound(sound) => {
                let current = with_ui(|u| {
                    u.cfg().sound_settings().files[crate::sounds::index(sound)].clone()
                })
                .unwrap_or_default();
                if let Some(file) = host.choose_sound(&current) {
                    if let Some(mut c) = host.config() {
                        *c.sound_file(sound) = file;
                        match host.apply(c) {
                            // Let the user hear the new choice.
                            Ok(()) => crate::sounds::play_on_pc(sound),
                            Err(e) => host.error(e),
                        }
                    }
                }
            }
            Command::Advanced(page) => host.open_advanced(page),
            Command::Start => host.start_bridge(),
            Command::Stop => host.stop_bridge(),
            Command::Close => host.close(),
            Command::Open(path) => open(&path.to_string_lossy()),
            Command::OpenFolder => {
                let folder = with_ui(|u| u.cfg().share_folder).unwrap_or_default();
                let dir = crate::capture::video_root(&folder);
                let _ = std::fs::create_dir_all(&dir);
                open(&dir.to_string_lossy());
            }
        }
    }
    with_ui(|u| unsafe {
        InvalidateRect(u.hwnd, null(), 0);
    });
}

/// Opens a file with its default app. ShellExecute runs on a thread of its
/// own (single-threaded COM, as the shell expects): it can take a while and
/// pump window messages, which must not reach the caller's windows mid-update.
pub(crate) fn open(path: &str) {
    let path = path.to_owned();
    std::thread::spawn(move || unsafe {
        use windows::{
            core::HSTRING,
            Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
            Win32::UI::Shell::ShellExecuteW,
            Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        };
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &HSTRING::from(path.as_str()),
            None,
            None,
            SW_SHOWNORMAL,
        );
        if com {
            CoUninitialize();
        }
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mut commands = Vec::new();
    let handled = match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            with_ui(|u| u.paint());
            EndPaint(hwnd, &ps);
            Some(0)
        }
        WM_ERASEBKGND => Some(1),
        WM_SIZE => {
            with_ui(|u| {
                if let Some(g) = u.gfx.as_ref() {
                    if !g.target.is_null() {
                        let size = D2D1_SIZE_U {
                            width: (lparam & 0xFFFF) as u32,
                            height: ((lparam >> 16) & 0xFFFF) as u32,
                        };
                        g.target.get().Resize(&size);
                    }
                }
                InvalidateRect(hwnd, null(), 0);
            });
            Some(0)
        }
        WM_TIMER if wparam == FRAME_TIMER => {
            with_ui(|u| {
                u.tick();
                if IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
                    InvalidateRect(hwnd, null(), 0);
                }
            });
            Some(0)
        }
        WM_UI_NAV => {
            if let Some(event) = Event::from_raw(wparam) {
                with_ui(|u| u.nav(event, &mut commands));
            }
            Some(0)
        }
        WM_UI_THUMBS => {
            let thumbs = Box::from_raw(lparam as *mut Vec<Thumb>);
            with_ui(|u| u.thumbs_arrived(*thumbs));
            Some(0)
        }
        WM_KEYDOWN => {
            let event = match wparam as i32 {
                VK_LEFT => Some(Event::Left),
                VK_RIGHT => Some(Event::Right),
                VK_UP => Some(Event::Up),
                VK_DOWN => Some(Event::Down),
                VK_RETURN | VK_SPACE => Some(Event::Confirm),
                VK_ESCAPE | VK_BACK => Some(Event::Back),
                VK_F11 => {
                    if let Some(Some(mut c)) = with_ui(|u| u.config.clone()) {
                        c.console_fullscreen = !c.console_fullscreen;
                        commands.push(Command::Apply(c));
                    }
                    None
                }
                _ => None,
            };
            if let Some(event) = event {
                with_ui(|u| u.nav(event, &mut commands));
            }
            Some(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = (
                (lparam & 0xFFFF) as u16 as i16 as f32,
                ((lparam >> 16) & 0xFFFF) as u16 as i16 as f32,
            );
            let dragging = wparam & MK_LBUTTON != 0;
            with_ui(|u| {
                if let Some(h) = u.hit(x, y) {
                    u.hover(h);
                    if let (true, Hit::Slider(i)) = (dragging, h) {
                        u.slide(i, &mut commands);
                    }
                }
            });
            Some(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = (
                (lparam & 0xFFFF) as u16 as i16 as f32,
                ((lparam >> 16) & 0xFFFF) as u16 as i16 as f32,
            );
            with_ui(|u| {
                if let Some(h) = u.hit(x, y) {
                    u.click(h, &mut commands);
                }
            });
            Some(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as u16 as i16 as f32 / 120.;
            with_ui(|u| u.wheel(delta));
            Some(0)
        }
        WM_XBUTTONUP => {
            with_ui(|u| u.nav(Event::Back, &mut commands));
            Some(1)
        }
        WM_CLOSE => {
            commands.push(Command::Close);
            Some(0)
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT { x: 800, y: 520 };
            Some(0)
        }
        _ => None,
    };
    if !commands.is_empty() {
        run(commands);
    }
    match handled {
        Some(v) => v,
        None => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Creates the window (hidden). Call once on the UI thread.
pub fn create(host: Box<dyn Host>) -> Result<(), String> {
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = wide("CordaConsole");
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(proc);
        wc.hInstance = instance;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.hIcon = LoadIconW(instance, 1 as _);
        wc.lpszClassName = class.as_ptr();
        RegisterClassExW(&wc);
        let config = host.config();
        let login = host.start_with_windows();
        let dpi = crate::gui_theme::system_dpi().max(96) as i32;
        let mut work: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as _, 0);
        let (aw, ah) = (work.right - work.left, work.bottom - work.top);
        let w = (1280 * dpi / 96).min(aw * 92 / 100);
        let h = (800 * dpi / 96).min(ah * 92 / 100);
        let title = wide("Corda");
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            work.left + (aw - w) / 2,
            work.top + (ah - h) / 2,
            w,
            h,
            null_mut(),
            null_mut(),
            instance,
            null_mut(),
        );
        if hwnd.is_null() {
            return Err("Could not create the main window".into());
        }
        {
            #[link(name = "dwmapi")]
            extern "system" {
                fn DwmSetWindowAttribute(
                    hwnd: HWND,
                    attribute: u32,
                    value: *const c_void,
                    size: u32,
                ) -> i32;
            }
            let dark = 1i32;
            DwmSetWindowAttribute(hwnd, 20, &dark as *const _ as _, 4);
            let caption = 0x000d0807u32; // COLORREF of #07080d
            DwmSetWindowAttribute(hwnd, 35, &caption as *const _ as _, 4);
        }
        let mut seed = 0x9E37_79B9u32;
        let mut rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % 10_000) as f32 / 10_000.
        };
        let particles = (0..26)
            .map(|i| Particle {
                x: rand() * W,
                y: 300. + rand() * (H - 300.),
                r: 4. + rand().powi(2) * 26.,
                a: 0.12 + rand() * 0.35,
                vx: (rand() - 0.5) * 8.,
                vy: -2. - rand() * 5.,
                warm: i % 3 != 0,
            })
            .collect();
        let fullscreen = config.as_ref().is_some_and(|c| c.console_fullscreen);
        let ui = Ui {
            hwnd,
            host: std::rc::Rc::from(host),
            gfx: Gfx::new(),
            screen: Screen::Home,
            home: 1,
            section: 0,
            row: 0,
            in_rows: false,
            cap_strip: None,
            hits: Vec::new(),
            scale: (1., 0., 0.),
            particles,
            started: Instant::now(),
            last_frame: Instant::now(),
            status: Status::default(),
            config,
            login,
            connected_since: None,
            rate: (0, Instant::now(), 0.),
            captures: Vec::new(),
            thumbs_pending: false,
            captures_scanned: None,
            fullscreen: false,
            placement: None,
            sounded: std::cell::Cell::new(false),
            mouse_x: 0.,
            scroll: std::cell::Cell::new(0.),
            max_scroll: std::cell::Cell::new(0.),
            scroll_page: std::cell::Cell::new(None),
            reveal: std::cell::Cell::new(false),
        };
        UI.with(|u| *u.borrow_mut() = Some(ui));
        if fullscreen {
            with_ui(|u| {
                u.fullscreen = true;
                u.apply_fullscreen();
                ShowWindow(hwnd, SW_HIDE);
            });
        }
        crate::share::HUB
            .ui_window
            .store(hwnd as isize, Ordering::Release);
        SetTimer(hwnd, FRAME_TIMER, 33, None);
    }
    Ok(())
}

pub fn exists() -> bool {
    UI.with(|u| u.try_borrow().map(|u| u.is_some()).unwrap_or(true))
}

pub fn show() {
    let hwnd = UI.with(|u| u.try_borrow().ok().and_then(|u| u.as_ref().map(|u| u.hwnd)));
    if let Some(hwnd) = hwnd {
        unsafe {
            ShowWindow(
                hwnd,
                if IsIconic(hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            SetForegroundWindow(hwnd);
        }
    }
}

pub fn hide() {
    let hwnd = UI.with(|u| u.try_borrow().ok().and_then(|u| u.as_ref().map(|u| u.hwnd)));
    if let Some(hwnd) = hwnd {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn hwnd() -> Option<isize> {
    UI.with(|u| {
        u.try_borrow()
            .ok()
            .and_then(|u| u.as_ref().map(|u| u.hwnd as isize))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_changes_and_returns() {
        let c = Config::default();
        for section in 0..4 {
            for row in controller_rows(section, &c) {
                if let Value::Toggle(_) = row.value {
                    let Effect::Config(n) = change(row.id, &c, false, 0) else {
                        panic!("{:?} did not toggle", row.id)
                    };
                    let Effect::Config(back) = change(row.id, &n, false, 0) else {
                        panic!("{:?} did not toggle back", row.id)
                    };
                    assert!(back == c, "{:?}", row.id);
                }
            }
        }
    }

    #[test]
    fn choices_step_and_clamp() {
        let mut c = Config::default();
        c.share_replay = true;
        c.share_replay_minutes = 5;
        let Effect::Config(n) = change(Id::Replay, &c, false, 1) else {
            panic!()
        };
        assert_eq!(n.share_replay_minutes, 15);
        let Effect::Config(n) = change(Id::Replay, &c, false, -1) else {
            panic!()
        };
        assert_eq!(n.share_replay_minutes, 1);
        let Effect::Config(off) = change(Id::Replay, &n, false, -1) else {
            panic!()
        };
        assert!(!off.share_replay);
        c.haptics_gain = 20;
        assert!(matches!(
            change(Id::HapticStrength, &c, false, 1),
            Effect::None
        ));
        let Effect::Config(n) = change(Id::Resolution, &c, false, 1) else {
            panic!()
        };
        assert_eq!(n.share_resolution, 1440);
    }

    #[test]
    fn wav_header_is_consistent() {
        let w = crate::sounds::wav(&crate::sounds::builtin(crate::sounds::Sound::Select));
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize,
            w.len() - 8
        );
    }
}
