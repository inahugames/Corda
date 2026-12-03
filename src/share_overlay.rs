//! The capture bar shown when Create is pressed, plus the small "saved" notice.
//!
//! Runs on its own thread with its own message loop. The window is a
//! click-through, never-activated, per-pixel-alpha layer that covers the monitor
//! the game is on, so the game keeps keyboard/mouse focus. It is excluded from
//! screen capture, so screenshots and clips never contain it.
use crate::capture::{self, Frame};
use crate::share::{Event, HUB, WM_SHARE};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{atomic::Ordering, Arc, Once},
    time::{Duration, Instant},
};
use winapi::{
    ctypes::c_void,
    shared::{
        dxgiformat::DXGI_FORMAT_B8G8R8A8_UNORM,
        minwindef::{LPARAM, LRESULT, UINT, WPARAM},
        windef::{HBITMAP, HDC, HGDIOBJ, HHOOK, HWND, POINT, RECT, SIZE},
        winerror::SUCCEEDED,
    },
    um::{
        d2d1::*,
        dcommon::{
            D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
            DWRITE_MEASURING_MODE_NATURAL,
        },
        dwrite::*,
        libloaderapi::GetModuleHandleW,
        unknwnbase::IUnknown,
        wingdi::*,
        winuser::*,
    },
    Interface,
};

const WM_RESULT: UINT = WM_SHARE + 1;
const TOAST_TIMER: usize = 0x5A1;
const RECORDING_TIMER: usize = 0x5A2;
const TOAST_TIME: Duration = Duration::from_secs(4);

extern "system" {
    fn SetWindowDisplayAffinity(hwnd: HWND, affinity: u32) -> i32;
}
/// Keeps the window out of every screen capture (Windows 10 2004 and later).
const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Recent,
    Screenshot,
    Record,
}
const ITEMS: [(Action, &str); 3] = [
    (Action::Recent, "Recent gameplay"),
    (Action::Screenshot, "Take screenshot"),
    (Action::Record, "Start new recording"),
];

/// Results sent back from worker threads, boxed into `LPARAM`.
enum Outcome {
    /// The frame taken when the bar opened. `u64` is the bar's open counter.
    Frame(u64, Result<Arc<Frame>, String>),
    /// The newest saved capture, with its thumbnail, for the bar's first tile.
    Latest(u64, Option<Latest>),
    Saved(Result<PathBuf, String>),
    Clip(Result<PathBuf, String>),
    Recorded(Result<PathBuf, String>),
}

static START: Once = Once::new();

/// Starts the overlay thread once per process.
pub fn start() {
    START.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("share-overlay".into())
            .spawn(|| unsafe { run() });
    });
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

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
fn hr(context: &str, v: i32) -> Result<(), String> {
    if SUCCEEDED(v) {
        Ok(())
    } else {
        Err(format!("{context} failed: 0x{:08X}", v as u32))
    }
}
fn rgba(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}
fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D1_RECT_F {
    D2D1_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}
fn point(x: f32, y: f32) -> D2D1_POINT_2F {
    D2D1_POINT_2F { x, y }
}

/// A DIB the size of the monitor with a Direct2D target bound to it.
struct Surface {
    factory: Com<ID2D1Factory>,
    write: Com<IDWriteFactory>,
    target: Com<ID2D1DCRenderTarget>,
    brush: Com<ID2D1SolidColorBrush>,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    width: i32,
    height: i32,
    thumbnail: Option<(u64, Com<ID2D1Bitmap>)>,
    wrap: std::cell::Cell<bool>,
}
impl Drop for Surface {
    fn drop(&mut self) {
        self.thumbnail = None;
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap as _);
            DeleteDC(self.dc);
        }
    }
}
impl Surface {
    unsafe fn new(width: i32, height: i32) -> Result<Self, String> {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Err("CreateCompatibleDC failed".into());
        }
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            DeleteDC(dc);
            return Err("CreateDIBSection failed".into());
        }
        let old = SelectObject(dc, bitmap as _);
        let mut surface = Self {
            factory: Com::null(),
            write: Com::null(),
            target: Com::null(),
            brush: Com::null(),
            dc,
            bitmap,
            old,
            width,
            height,
            thumbnail: None,
            wrap: std::cell::Cell::new(false),
        };
        hr(
            "D2D1CreateFactory",
            D2D1CreateFactory(
                D2D1_FACTORY_TYPE_SINGLE_THREADED,
                &ID2D1Factory::uuidof(),
                null(),
                surface.factory.out() as _,
            ),
        )?;
        hr(
            "DWriteCreateFactory",
            DWriteCreateFactory(
                DWRITE_FACTORY_TYPE_SHARED,
                &IDWriteFactory::uuidof(),
                surface.write.out() as _,
            ),
        )?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            _type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.,
            dpiY: 96.,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        hr(
            "CreateDCRenderTarget",
            surface
                .factory
                .get()
                .CreateDCRenderTarget(&props, surface.target.out()),
        )?;
        let bounds = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        hr("BindDC", surface.target.get().BindDC(dc, &bounds))?;
        hr(
            "CreateSolidColorBrush",
            surface.target.get().CreateSolidColorBrush(
                &rgba(1., 1., 1., 1.),
                null(),
                surface.brush.out(),
            ),
        )?;
        Ok(surface)
    }

    fn brush(&self, color: D2D1_COLOR_F) -> *mut ID2D1Brush {
        unsafe { self.brush.get().SetColor(&color) };
        self.brush.0 as *mut ID2D1Brush
    }

    unsafe fn text(
        &self,
        text: &str,
        area: D2D1_RECT_F,
        size: f32,
        bold: bool,
        align: DWRITE_TEXT_ALIGNMENT,
        color: D2D1_COLOR_F,
    ) {
        let mut format: Com<IDWriteTextFormat> = Com::null();
        let family = wide("Segoe UI");
        let locale = wide("en-us");
        let weight = if bold {
            DWRITE_FONT_WEIGHT_SEMI_BOLD
        } else {
            DWRITE_FONT_WEIGHT_NORMAL
        };
        if self.write.get().CreateTextFormat(
            family.as_ptr(),
            null_mut(),
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            locale.as_ptr(),
            format.out(),
        ) < 0
        {
            return;
        }
        format.get().SetTextAlignment(align);
        // Wrapped text is top-aligned; everything else is one centred line.
        let multiline = self.wrap.get();
        format.get().SetParagraphAlignment(if multiline {
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR
        } else {
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER
        });
        format.get().SetWordWrapping(if multiline {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        });
        let chars: Vec<u16> = text.encode_utf16().collect();
        self.target.get().DrawText(
            chars.as_ptr(),
            chars.len() as u32,
            format.0,
            &area,
            self.brush(color),
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    /// Uploads the open-time frame once; later draws reuse the bitmap.
    unsafe fn thumbnail(&mut self, id: u64, frame: &Frame) -> Option<*mut ID2D1Bitmap> {
        if self.thumbnail.as_ref().map(|t| t.0) != Some(id) {
            self.thumbnail = None;
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.,
                dpiY: 96.,
            };
            let mut bitmap: Com<ID2D1Bitmap> = Com::null();
            let ok = self.target.get().CreateBitmap(
                D2D1_SIZE_U {
                    width: frame.width,
                    height: frame.height,
                },
                frame.bgra.as_ptr() as *const c_void,
                frame.width * 4,
                &props,
                bitmap.out(),
            );
            if ok < 0 {
                return None;
            }
            self.thumbnail = Some((id, bitmap));
        }
        self.thumbnail.as_ref().map(|t| t.1 .0)
    }
}

struct Latest {
    path: PathBuf,
    video: bool,
    game: String,
    thumbnail: Option<Arc<Frame>>,
}

struct Toast {
    icon: Action,
    title: String,
    detail: String,
    until: Instant,
}

struct Overlay {
    hwnd: HWND,
    surface: Option<Surface>,
    monitor: RECT,
    open: bool,
    /// Increases every time the bar opens; tags the frame grabbed for it.
    generation: u64,
    selected: usize,
    game: isize,
    frame: Option<Result<Arc<Frame>, String>>,
    /// The bar was closed with "Take screenshot" before its frame arrived.
    save_when_ready: bool,
    toast: Option<Toast>,
    /// "Recent gameplay" list: the choices in seconds and the highlighted one.
    menu: Option<(Vec<u32>, usize)>,
    /// The newest capture, shown first in the bar (selection 0).
    latest: Option<Latest>,
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

fn post_outcome(hwnd: isize, outcome: Outcome) {
    let raw = Box::into_raw(Box::new(outcome));
    unsafe {
        if PostMessageW(hwnd as HWND, WM_RESULT, 0, raw as LPARAM) == 0 {
            drop(Box::from_raw(raw));
        }
    }
}

fn save_frame(hwnd: isize, game: isize, frame: Arc<Frame>) {
    std::thread::spawn(move || {
        let folder = crate::share::settings().folder;
        let target = capture::target_for(game);
        let path = capture::output_path(&capture::screenshot_root(&folder), &target, "png");
        let result = capture::write_png(&frame, &path).map(|_| path);
        post_outcome(hwnd, Outcome::Saved(result));
    });
}

impl Overlay {
    unsafe fn place_on(&mut self, game: isize) {
        let monitor = MonitorFromWindow(game as HWND, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            self.monitor = info.rcMonitor;
        }
    }

    unsafe fn open(&mut self) {
        if self.open {
            return;
        }
        crate::sounds::ui(crate::sounds::Sound::OpenBar);
        self.game = capture::game_or_foreground();
        self.place_on(self.game);
        self.open = true;
        HUB.bar_open.store(true, Ordering::Release);
        // While open, the bar takes the arrow keys, Enter and Esc from the
        // game, and the mouse can click it.
        install_keyboard_hook();
        let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            self.hwnd,
            GWL_EXSTYLE,
            style & !(WS_EX_TRANSPARENT as isize),
        );
        self.generation += 1;
        // 0 is the latest capture, 1.. the actions; start on "Take screenshot".
        self.selected = 2;
        self.menu = None;
        self.frame = None;
        self.latest = None;
        self.save_when_ready = false;
        let (hwnd, game, generation) = (self.hwnd as isize, self.game, self.generation);
        std::thread::spawn(move || {
            let folder = crate::share::settings().folder;
            let latest = crate::console_ui::latest_captures(&folder)
                .into_iter()
                .next()
                .map(|c| {
                    let thumbnail = crate::console_ui::load_thumbnails(vec![c.clone()])
                        .into_iter()
                        .next()
                        .map(|t| {
                            Arc::new(Frame {
                                width: t.width,
                                height: t.height,
                                bgra: t.bgra,
                            })
                        });
                    Latest {
                        path: c.path,
                        video: c.video,
                        game: c.game,
                        thumbnail,
                    }
                });
            post_outcome(hwnd, Outcome::Latest(generation, latest));
        });
        // Grab the moment the button was pressed, like the console does.
        std::thread::spawn(move || {
            let result = capture::grab(game).map(Arc::new);
            post_outcome(hwnd, Outcome::Frame(generation, result));
        });
        self.render();
    }

    unsafe fn close(&mut self) {
        self.open = false;
        self.menu = None;
        HUB.bar_open.store(false, Ordering::Release);
        remove_keyboard_hook();
        let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style | WS_EX_TRANSPARENT as isize);
        self.render();
    }

    fn notify(&mut self, icon: Action, title: &str, detail: String) {
        if title.contains("failed") || title.contains("unavailable") {
            crate::logging::record(&format!("Share: {title}: {detail}"));
        }
        self.toast = Some(Toast {
            icon,
            title: title.into(),
            detail,
            until: Instant::now() + TOAST_TIME,
        });
        unsafe {
            SetTimer(self.hwnd, TOAST_TIMER, 250, None);
        }
    }

    fn hit(&self, x: i32, y: i32) -> crate::share::BarHit {
        let (w, h) = (
            (self.monitor.right - self.monitor.left) as f32,
            (self.monitor.bottom - self.monitor.top) as f32,
        );
        crate::share::bar_hit(
            w,
            h,
            h / 1080.,
            x as f32,
            y as f32,
            self.menu.as_ref().map(|(choices, _)| choices.len()),
        )
    }

    /// The mouse moved over the open bar: select what it points at.
    unsafe fn hover(&mut self, x: i32, y: i32) {
        use crate::share::BarHit;
        if !self.open {
            return;
        }
        match (self.hit(x, y), self.menu.as_mut()) {
            (BarHit::MenuRow(i), Some((_, index))) if *index != i => *index = i,
            (BarHit::Tile(i), None) if self.selected != i => self.selected = i,
            _ => return,
        }
        crate::sounds::click(0);
        self.render();
    }

    unsafe fn click(&mut self, x: i32, y: i32) {
        use crate::share::BarHit;
        if !self.open {
            return;
        }
        match self.hit(x, y) {
            BarHit::MenuRow(i) => {
                if let Some((_, index)) = self.menu.as_mut() {
                    *index = i;
                }
                self.event(Event::Confirm);
            }
            BarHit::Tile(i) if self.menu.is_none() => {
                self.selected = i;
                self.activate();
            }
            BarHit::Outside => self.event(Event::Back),
            _ => {}
        }
    }

    unsafe fn activate(&mut self) {
        // Screenshot has its own sound; everything else gets the select click.
        if self.selected == 0 || ITEMS[self.selected - 1].0 != Action::Screenshot {
            crate::sounds::click(1);
        }
        if self.selected == 0 {
            // Open the newest capture, like the console's capture card.
            if let Some(latest) = &self.latest {
                crate::console_ui::open(&latest.path.to_string_lossy());
            }
            self.close();
            return;
        }
        match ITEMS[self.selected - 1].0 {
            Action::Screenshot => {
                crate::sounds::ui(crate::sounds::Sound::Screenshot);
                match self.frame.clone() {
                    Some(Ok(frame)) => save_frame(self.hwnd as isize, self.game, frame),
                    Some(Err(e)) => self.notify(Action::Screenshot, "Screenshot failed", e),
                    None => self.save_when_ready = true,
                }
                self.close();
            }
            Action::Recent => {
                if crate::replay::is_recording() {
                    let choices =
                        crate::replay_store::choices_for(crate::replay::settings().minutes);
                    self.menu = Some((choices, 0));
                    self.render();
                } else {
                    let reason = if !crate::replay::settings().enabled {
                        "Recent gameplay is turned off in the settings.".to_string()
                    } else {
                        crate::replay::last_error()
                            .unwrap_or_else(|| "Recording has not started yet.".into())
                    };
                    self.notify(Action::Recent, "Recent gameplay unavailable", reason);
                    self.close();
                }
            }
            Action::Record => {
                if crate::replay::recording_elapsed().is_some() {
                    self.close();
                    self.notify(Action::Record, "Saving recording…", String::new());
                    let hwnd = self.hwnd as isize;
                    std::thread::spawn(move || {
                        post_outcome(hwnd, Outcome::Recorded(crate::replay::stop_recording()));
                    });
                } else {
                    let folder = crate::share::settings().folder;
                    match crate::replay::start_recording(self.game, &folder) {
                        Ok(()) => {
                            SetTimer(self.hwnd, RECORDING_TIMER, 1000, None);
                            self.close();
                        }
                        Err(e) => {
                            self.notify(Action::Record, "Recording unavailable", e);
                            self.close();
                        }
                    }
                }
            }
        }
    }

    unsafe fn save_clip(&mut self, seconds: u32) {
        let (hwnd, game) = (self.hwnd as isize, self.game);
        self.notify(
            Action::Recent,
            "Saving video clip…",
            crate::replay_store::save_label(seconds).replacen("Save", "The", 1),
        );
        self.close();
        std::thread::spawn(move || {
            let folder = crate::share::settings().folder;
            let result = crate::replay::save(seconds, game, &folder);
            post_outcome(hwnd, Outcome::Clip(result));
        });
    }

    unsafe fn event(&mut self, event: Event) {
        match event {
            Event::OpenBar => self.open(),
            Event::Back if self.menu.is_some() => {
                self.menu = None;
                self.render();
            }
            Event::Up | Event::Down if self.menu.is_some() => {
                crate::sounds::click(0);
                if let Some((choices, index)) = self.menu.as_mut() {
                    *index = if event == Event::Up {
                        index.saturating_sub(1)
                    } else {
                        (*index + 1).min(choices.len().saturating_sub(1))
                    };
                }
                self.render();
            }
            Event::Confirm if self.menu.is_some() => {
                let seconds = self
                    .menu
                    .as_ref()
                    .and_then(|(choices, index)| choices.get(*index).copied());
                if let Some(seconds) = seconds {
                    crate::sounds::click(1);
                    self.save_clip(seconds);
                }
            }
            Event::Left | Event::Right if self.menu.is_some() => {}
            Event::CloseBar | Event::Back => {
                if self.open {
                    self.close();
                }
            }
            Event::Screenshot => {
                crate::sounds::ui(crate::sounds::Sound::Screenshot);
                let (hwnd, game) = (self.hwnd as isize, capture::game_or_foreground());
                if !self.open {
                    self.place_on(game);
                }
                std::thread::spawn(move || match capture::grab(game) {
                    Ok(frame) => save_frame(hwnd, game, Arc::new(frame)),
                    Err(e) => post_outcome(hwnd, Outcome::Saved(Err(e))),
                });
            }
            Event::Left if self.open => {
                if self.selected > 0 {
                    crate::sounds::click(0);
                }
                self.selected = self.selected.saturating_sub(1);
                self.render();
            }
            Event::Right if self.open => {
                if self.selected < ITEMS.len() {
                    crate::sounds::click(0);
                }
                self.selected = (self.selected + 1).min(ITEMS.len());
                self.render();
            }
            Event::Confirm if self.open => self.activate(),
            _ => {}
        }
    }

    unsafe fn outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Frame(generation, result) if generation == self.generation => {
                if self.save_when_ready {
                    self.save_when_ready = false;
                    match &result {
                        Ok(frame) => save_frame(self.hwnd as isize, self.game, frame.clone()),
                        Err(e) => self.notify(Action::Screenshot, "Screenshot failed", e.clone()),
                    }
                }
                self.frame = Some(result);
                self.render();
            }
            Outcome::Frame(..) => {}
            Outcome::Latest(generation, latest) if generation == self.generation => {
                self.latest = latest;
                self.render();
            }
            Outcome::Latest(..) => {}
            Outcome::Saved(Ok(path)) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.notify(Action::Screenshot, "Screenshot saved", name);
                self.render();
            }
            Outcome::Saved(Err(e)) => {
                self.notify(Action::Screenshot, "Screenshot failed", e);
                self.render();
            }
            Outcome::Clip(Ok(path)) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.notify(Action::Recent, "Video clip saved", name);
                self.render();
            }
            Outcome::Clip(Err(e)) => {
                self.notify(Action::Recent, "Video clip failed", e);
                self.render();
            }
            Outcome::Recorded(result) => {
                self.recorded(result);
                self.render();
            }
        }
    }

    fn recorded(&mut self, result: Result<PathBuf, String>) {
        match result {
            Ok(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.notify(Action::Record, "Recording saved", name);
            }
            Err(e) => self.notify(Action::Record, "Recording failed", e),
        }
    }

    /// Once a second while recording: update the timer, notice automatic stops.
    unsafe fn recording_tick(&mut self) {
        if let Some(result) = crate::replay::take_ended_recording() {
            self.recorded(result);
        }
        if crate::replay::recording_elapsed().is_none() {
            KillTimer(self.hwnd, RECORDING_TIMER);
        }
        self.render();
    }

    unsafe fn tick(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.until)
        {
            self.toast = None;
            KillTimer(self.hwnd, TOAST_TIMER);
            self.render();
        }
    }

    unsafe fn render(&mut self) {
        let recording = crate::replay::recording_elapsed();
        if !self.open && self.toast.is_none() && recording.is_none() {
            ShowWindow(self.hwnd, SW_HIDE);
            // Free the buffer while nothing is shown.
            self.surface = None;
            return;
        }
        let (mw, mh) = (
            self.monitor.right - self.monitor.left,
            self.monitor.bottom - self.monitor.top,
        );
        if mw <= 0 || mh <= 0 {
            return;
        }
        let (wf, hf) = (mw as f32, mh as f32);
        let s = hf / 1080.;
        let toast = self
            .toast
            .as_ref()
            .map(|t| (t.icon, t.title.clone(), t.detail.clone()));
        // The window covers the whole monitor only while the bar is open; for
        // notices and the recording indicator it covers just the top-right
        // corner, so the game keeps its full-screen presentation.
        let (rx, ry, rw, rh) = if self.open {
            (0, 0, mw, mh)
        } else {
            let mut bottom = 36. * s + 44. * s;
            if let Some((_, _, detail)) = &toast {
                bottom = toast_top(s, recording.is_some()) + toast_height(detail, s) + 8. * s;
            }
            let width = (560. * s).ceil() as i32;
            (mw - width, 0, width, (bottom.ceil() as i32).min(mh))
        };
        if self
            .surface
            .as_ref()
            .is_none_or(|s| s.width != rw || s.height != rh)
        {
            self.surface = None;
            match Surface::new(rw, rh) {
                Ok(s) => self.surface = Some(s),
                Err(e) => {
                    crate::logging::record(&format!("Share overlay: {e}"));
                    return;
                }
            }
        }
        let frame = self
            .latest
            .as_ref()
            .filter(|_| self.open)
            .and_then(|l| l.thumbnail.clone());
        let latest = self.latest.as_ref().map(|l| (l.video, l.game.clone()));
        let (open, selected, generation) = (self.open, self.selected, self.generation);
        let menu = self.menu.clone();
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        let thumbnail = frame
            .as_ref()
            .and_then(|f| surface.thumbnail(generation, f));
        let target = surface.target.get();
        target.BeginDraw();
        target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.Clear(&rgba(0., 0., 0., 0.));
        // Draw in monitor coordinates, shifted to this window's region.
        let shift = D2D1_MATRIX_3X2_F {
            matrix: [[1., 0.], [0., 1.], [-(rx as f32), -(ry as f32)]],
        };
        target.SetTransform(&shift);
        if open {
            draw_bar(
                surface,
                wf,
                hf,
                s,
                selected,
                thumbnail,
                frame.as_deref(),
                latest.as_ref().map(|(v, g)| (*v, g.as_str())),
            );
            if let Some((choices, index)) = &menu {
                draw_menu(surface, wf, hf, s, choices, *index);
            }
        }
        if let Some(elapsed) = recording {
            draw_recording(surface, wf, s, elapsed);
        }
        if let Some((icon, title, detail)) = toast {
            draw_toast(surface, wf, s, recording.is_some(), icon, &title, &detail);
        }
        let result = surface.target.get().EndDraw(null_mut(), null_mut());
        if result < 0 {
            // Device loss or similar: rebuild on the next draw.
            self.surface = None;
            return;
        }
        let surface = self.surface.as_ref().unwrap();
        let mut position = POINT {
            x: self.monitor.left + rx,
            y: self.monitor.top + ry,
        };
        let mut size = SIZE { cx: rw, cy: rh };
        let mut source = POINT { x: 0, y: 0 };
        let mut blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA,
        };
        UpdateLayeredWindow(
            self.hwnd,
            null_mut(),
            &mut position,
            &mut size,
            surface.dc,
            &mut source,
            0,
            &mut blend,
            ULW_ALPHA,
        );
        SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn toast_lines(detail: &str) -> f32 {
    (detail.chars().count() as f32 / 44.).ceil().clamp(1., 6.)
}
fn toast_height(detail: &str, s: f32) -> f32 {
    (74. + 24. * toast_lines(detail)) * s
}
/// Notices sit below the recording indicator while one is shown.
fn toast_top(s: f32, recording: bool) -> f32 {
    if recording {
        36. * s + 56. * s
    } else {
        36. * s
    }
}

/// "● REC 12:34" in the top-right corner while a recording runs.
unsafe fn draw_recording(surface: &Surface, w: f32, s: f32, elapsed: Duration) {
    let target = surface.target.get();
    let secs = elapsed.as_secs();
    let text = if secs >= 3600 {
        format!(
            "REC  {}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        )
    } else {
        format!("REC  {}:{:02}", secs / 60, secs % 60)
    };
    let (pw, ph) = (150. * s, 40. * s);
    let (x, y) = (w - pw - 36. * s, 36. * s);
    let pill = D2D1_ROUNDED_RECT {
        rect: rect(x, y, x + pw, y + ph),
        radiusX: ph / 2.,
        radiusY: ph / 2.,
    };
    target.FillRoundedRectangle(&pill, surface.brush(rgba(0.06, 0.07, 0.10, 0.85)));
    let dot = D2D1_ELLIPSE {
        point: point(x + 22. * s, y + ph / 2.),
        radiusX: 7. * s,
        radiusY: 7. * s,
    };
    target.FillEllipse(&dot, surface.brush(rgba(0.90, 0.12, 0.16, 1.)));
    surface.text(
        &text,
        rect(x + 38. * s, y, x + pw - 12. * s, y + ph),
        18. * s,
        true,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        rgba(1., 1., 1., 0.92),
    );
}

/// The bar along the bottom of the screen: preview on the left, the three
/// capture actions in the middle, controls hint on the right.
#[allow(clippy::too_many_arguments)]
unsafe fn draw_bar(
    surface: &Surface,
    w: f32,
    h: f32,
    s: f32,
    selected: usize,
    thumbnail: Option<*mut ID2D1Bitmap>,
    frame: Option<&Frame>,
    latest: Option<(bool, &str)>,
) {
    let target = surface.target.get();
    let bar_h = 200. * s;
    let top = h - bar_h;
    // Soft fade above the bar, then the bar itself.
    for i in 0..12 {
        let y = top - (12 - i) as f32 * 4. * s;
        let alpha = 0.06 * (i as f32 + 1.) / 12.;
        target.FillRectangle(
            &rect(0., y, w, y + 4. * s),
            surface.brush(rgba(0.02, 0.03, 0.06, alpha)),
        );
    }
    target.FillRectangle(
        &rect(0., top, w, h),
        surface.brush(rgba(0.035, 0.04, 0.07, 0.94)),
    );

    // The newest capture; selecting it opens it.
    let thumb_h = 128. * s;
    let thumb_w = thumb_h * 16. / 9.;
    let thumb = rect(
        56. * s,
        top + (bar_h - thumb_h) / 2.,
        56. * s + thumb_w,
        top + (bar_h + thumb_h) / 2.,
    );
    match (thumbnail, frame) {
        (Some(bitmap), Some(frame)) => {
            // Fit the frame inside the preview box, letterboxed.
            let aspect = frame.width as f32 / frame.height.max(1) as f32;
            let (fw, fh) = if aspect >= 16. / 9. {
                (thumb_w, thumb_w / aspect)
            } else {
                (thumb_h * aspect, thumb_h)
            };
            let cx = (thumb.left + thumb.right) / 2.;
            let cy = (thumb.top + thumb.bottom) / 2.;
            target.FillRectangle(&thumb, surface.brush(rgba(0., 0., 0., 1.)));
            target.DrawBitmap(
                bitmap,
                &rect(cx - fw / 2., cy - fh / 2., cx + fw / 2., cy + fh / 2.),
                1.,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                null(),
            );
        }
        _ => {
            target.FillRectangle(&thumb, surface.brush(rgba(1., 1., 1., 0.06)));
        }
    }
    if latest.is_none() {
        draw_icon(
            surface,
            Action::Screenshot,
            (thumb.left + thumb.right) / 2.,
            (thumb.top + thumb.bottom) / 2.,
            s,
            0.45,
        );
    }
    if let Some((true, _)) = latest {
        let badge = rect(
            thumb.left + 8. * s,
            thumb.bottom - 30. * s,
            thumb.left + 66. * s,
            thumb.bottom - 8. * s,
        );
        target.FillRectangle(&badge, surface.brush(rgba(0., 0., 0., 0.65)));
        surface.text(
            "Video",
            badge,
            13. * s,
            false,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            rgba(1., 1., 1., 0.95),
        );
    }
    if selected == 0 {
        let ring = D2D1_ROUNDED_RECT {
            rect: rect(
                thumb.left - 5. * s,
                thumb.top - 5. * s,
                thumb.right + 5. * s,
                thumb.bottom + 5. * s,
            ),
            radiusX: 6. * s,
            radiusY: 6. * s,
        };
        target.DrawRoundedRectangle(
            &ring,
            surface.brush(rgba(1., 1., 1., 1.)),
            4. * s,
            null_mut(),
        );
        let label = match latest {
            Some((_, game)) => format!("Open latest capture · {game}"),
            None => "No captures yet".to_string(),
        };
        surface.text(
            &label,
            rect(
                thumb.left,
                thumb.bottom + 6. * s,
                thumb.left + 420. * s,
                thumb.bottom + 30. * s,
            ),
            17. * s,
            false,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            rgba(1., 1., 1., 0.9),
        );
    } else {
        target.DrawRectangle(
            &thumb,
            surface.brush(rgba(1., 1., 1., 0.18)),
            1. * s,
            null_mut(),
        );
    }

    // The three actions.
    let cy = top + 84. * s;
    let spacing = 150. * s;
    let recording = crate::replay::recording_elapsed().is_some();
    for (i, (action, label)) in ITEMS.iter().enumerate() {
        let label = if *action == Action::Record && recording {
            "Stop recording"
        } else {
            label
        };
        let cx = w / 2. + (i as f32 - 1.) * spacing;
        let active = i + 1 == selected;
        if active {
            let r = 46. * s;
            let disc = D2D1_ELLIPSE {
                point: point(cx, cy),
                radiusX: r,
                radiusY: r,
            };
            target.FillEllipse(&disc, surface.brush(rgba(0.10, 0.11, 0.15, 1.)));
            target.DrawEllipse(
                &disc,
                surface.brush(rgba(1., 1., 1., 1.)),
                4. * s,
                null_mut(),
            );
            surface.text(
                label,
                rect(cx - 200. * s, cy + 56. * s, cx + 200. * s, cy + 92. * s),
                24. * s,
                false,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                rgba(1., 1., 1., 0.92),
            );
        }
        draw_icon(surface, *action, cx, cy, s, if active { 1. } else { 0.78 });
    }

    // Controls hint, with button symbols.
    let hint_y = top + bar_h / 2.;
    let mut x = w - 56. * s;
    for (glyph, label) in [(1u8, "Back"), (0u8, "Select")] {
        let width = (12. + label.chars().count() as f32 * 10.) * s;
        surface.text(
            label,
            rect(x - width, hint_y - 16. * s, x, hint_y + 16. * s),
            19. * s,
            false,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            rgba(1., 1., 1., 0.7),
        );
        let gx = x - width - 18. * s;
        let c = rgba(1., 1., 1., 0.7);
        let ring = |r: f32| D2D1_ELLIPSE {
            point: point(gx, hint_y),
            radiusX: r,
            radiusY: r,
        };
        target.DrawEllipse(&ring(11. * s), surface.brush(c), 1.7 * s, null_mut());
        if glyph == 0 {
            let d = 4.2 * s;
            target.DrawLine(
                point(gx - d, hint_y - d),
                point(gx + d, hint_y + d),
                surface.brush(c),
                1.7 * s,
                null_mut(),
            );
            target.DrawLine(
                point(gx + d, hint_y - d),
                point(gx - d, hint_y + d),
                surface.brush(c),
                1.7 * s,
                null_mut(),
            );
        } else {
            target.DrawEllipse(&ring(5. * s), surface.brush(c), 1.7 * s, null_mut());
        }
        x = gx - 36. * s;
    }
}

/// The "Recent gameplay" list, above its button.
unsafe fn draw_menu(surface: &Surface, w: f32, h: f32, s: f32, choices: &[u32], index: usize) {
    let target = surface.target.get();
    let row = 54. * s;
    let width = 400. * s;
    let title_h = 50. * s;
    let height = title_h + row * choices.len() as f32 + 12. * s;
    let cx = w / 2. - 150. * s;
    let bottom = h - 200. * s - 18. * s;
    let (x, y) = (cx - width / 2., bottom - height);
    let panel = D2D1_ROUNDED_RECT {
        rect: rect(x, y, x + width, bottom),
        radiusX: 12. * s,
        radiusY: 12. * s,
    };
    target.FillRoundedRectangle(&panel, surface.brush(rgba(0.06, 0.07, 0.10, 0.96)));
    target.DrawRoundedRectangle(
        &panel,
        surface.brush(rgba(1., 1., 1., 0.12)),
        1. * s,
        null_mut(),
    );
    let buffered = crate::replay::buffered_seconds();
    let title = if buffered >= 60 {
        format!("Recent gameplay · {} min buffered", buffered / 60)
    } else {
        format!("Recent gameplay · {buffered} s buffered")
    };
    surface.text(
        &title,
        rect(x + 24. * s, y + 6. * s, x + width - 24. * s, y + title_h),
        18. * s,
        false,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        rgba(1., 1., 1., 0.55),
    );
    for (i, seconds) in choices.iter().enumerate() {
        let top = y + title_h + row * i as f32;
        let active = i == index;
        if active {
            let highlight = D2D1_ROUNDED_RECT {
                rect: rect(
                    x + 8. * s,
                    top + 2. * s,
                    x + width - 8. * s,
                    top + row - 2. * s,
                ),
                radiusX: 8. * s,
                radiusY: 8. * s,
            };
            target.FillRoundedRectangle(&highlight, surface.brush(rgba(1., 1., 1., 0.14)));
        }
        surface.text(
            &crate::replay_store::save_label(*seconds),
            rect(x + 24. * s, top, x + width - 24. * s, top + row),
            21. * s,
            active,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            rgba(1., 1., 1., if active { 1. } else { 0.75 }),
        );
    }
}

/// Icons: a capture frame (four corners) plus a small badge for each action.
unsafe fn draw_icon(surface: &Surface, action: Action, cx: f32, cy: f32, s: f32, alpha: f32) {
    let target = surface.target.get();
    let white = rgba(1., 1., 1., alpha);
    let stroke = 3. * s;
    let half = 17. * s;
    let arm = 8. * s;
    let (x0, y0, x1, y1) = (cx - half, cy - half, cx + half, cy + half);
    for (x, y, dx, dy) in [
        (x0, y0, 1., 1.),
        (x1, y0, -1., 1.),
        (x0, y1, 1., -1.),
        (x1, y1, -1., -1.),
    ] {
        target.DrawLine(
            point(x, y),
            point(x + dx * arm, y),
            surface.brush(white),
            stroke,
            null_mut(),
        );
        target.DrawLine(
            point(x, y),
            point(x, y + dy * arm),
            surface.brush(white),
            stroke,
            null_mut(),
        );
    }
    // The badge sits on the lower-right corner, cut out from the frame.
    let (bx, by) = (cx + 13. * s, cy + 13. * s);
    let hole = D2D1_ELLIPSE {
        point: point(bx, by),
        radiusX: 11. * s,
        radiusY: 11. * s,
    };
    let backdrop = if alpha >= 1. {
        rgba(0.10, 0.11, 0.15, 1.)
    } else {
        rgba(0.035, 0.04, 0.07, 1.)
    };
    target.FillEllipse(&hole, surface.brush(backdrop));
    match action {
        Action::Recent => {
            let clock = D2D1_ELLIPSE {
                point: point(bx, by),
                radiusX: 7.5 * s,
                radiusY: 7.5 * s,
            };
            target.DrawEllipse(&clock, surface.brush(white), 2. * s, null_mut());
            target.DrawLine(
                point(bx, by),
                point(bx, by - 4.5 * s),
                surface.brush(white),
                2. * s,
                null_mut(),
            );
            target.DrawLine(
                point(bx, by),
                point(bx + 3.5 * s, by + 2. * s),
                surface.brush(white),
                2. * s,
                null_mut(),
            );
        }
        Action::Screenshot => {
            let body = D2D1_ROUNDED_RECT {
                rect: rect(bx - 8. * s, by - 5. * s, bx + 8. * s, by + 6.5 * s),
                radiusX: 2. * s,
                radiusY: 2. * s,
            };
            target.FillRoundedRectangle(&body, surface.brush(white));
            target.FillRectangle(
                &rect(bx - 3. * s, by - 8. * s, bx + 3. * s, by - 4. * s),
                surface.brush(white),
            );
            let lens = D2D1_ELLIPSE {
                point: point(bx, by + 0.8 * s),
                radiusX: 3.2 * s,
                radiusY: 3.2 * s,
            };
            target.FillEllipse(&lens, surface.brush(backdrop));
        }
        Action::Record => {
            let dot = D2D1_ELLIPSE {
                point: point(bx, by),
                radiusX: 7.5 * s,
                radiusY: 7.5 * s,
            };
            target.FillEllipse(&dot, surface.brush(rgba(0.90, 0.12, 0.16, alpha)));
        }
    }
}

/// Notice in the top-right corner, like the console's capture notifications.
unsafe fn draw_toast(
    surface: &Surface,
    w: f32,
    s: f32,
    recording: bool,
    icon: Action,
    title: &str,
    detail: &str,
) {
    let target = surface.target.get();
    // Long messages (errors) get a taller card and wrap.
    let lines = toast_lines(detail);
    let (tw, th) = (460. * s, toast_height(detail, s));
    let (x, y) = (w - tw - 36. * s, toast_top(s, recording));
    let card = D2D1_ROUNDED_RECT {
        rect: rect(x, y, x + tw, y + th),
        radiusX: 12. * s,
        radiusY: 12. * s,
    };
    target.FillRoundedRectangle(&card, surface.brush(rgba(0.06, 0.07, 0.10, 0.95)));
    target.DrawRoundedRectangle(
        &card,
        surface.brush(rgba(1., 1., 1., 0.12)),
        1. * s,
        null_mut(),
    );
    let (cx, cy) = (x + 46. * s, y + 48. * s);
    draw_icon(surface, icon, cx, cy, s * 0.9, 1.);
    surface.text(
        title,
        rect(x + 86. * s, y + 14. * s, x + tw - 18. * s, y + 50. * s),
        22. * s,
        true,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        rgba(1., 1., 1., 0.95),
    );
    surface.wrap.set(lines > 1.);
    surface.text(
        detail,
        if lines > 1. {
            rect(x + 86. * s, y + 52. * s, x + tw - 18. * s, y + th - 12. * s)
        } else {
            rect(x + 86. * s, y + 48. * s, x + tw - 18. * s, y + 82. * s)
        },
        17. * s,
        false,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        rgba(1., 1., 1., 0.6),
    );
    surface.wrap.set(false);
}

const SHORTCUT_ID: i32 = 1;

/// Registers the keyboard shortcut from the settings (or none).
unsafe fn register_shortcut(hwnd: HWND) {
    UnregisterHotKey(hwnd, SHORTCUT_ID);
    crate::share::SHORTCUT_TAKEN.store(false, Ordering::Release);
    let settings = crate::share::settings();
    if !settings.shortcut_enabled {
        return;
    }
    let Some(shortcut) = crate::share::Shortcut::parse(&settings.shortcut) else {
        crate::logging::record(&format!(
            "Share: \"{}\" is not a shortcut Corda can use",
            settings.shortcut
        ));
        return;
    };
    let mut modifiers = MOD_NOREPEAT;
    if shortcut.ctrl {
        modifiers |= MOD_CONTROL;
    }
    if shortcut.alt {
        modifiers |= MOD_ALT;
    }
    if shortcut.shift {
        modifiers |= MOD_SHIFT;
    }
    if RegisterHotKey(hwnd, SHORTCUT_ID, modifiers as u32, shortcut.key) == 0 {
        crate::share::SHORTCUT_TAKEN.store(true, Ordering::Release);
        crate::logging::record(&format!(
            "Share: {} is already used by another program",
            shortcut.text()
        ));
    }
}

thread_local! {
    static KEYBOARD_HOOK: Cell<HHOOK> = const { Cell::new(null_mut()) };
}

unsafe fn install_keyboard_hook() {
    if KEYBOARD_HOOK.with(Cell::get).is_null() {
        let hook = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(keyboard_hook),
            GetModuleHandleW(null()),
            0,
        );
        KEYBOARD_HOOK.with(|h| h.set(hook));
    }
}

unsafe fn remove_keyboard_hook() {
    let hook = KEYBOARD_HOOK.with(|h| h.replace(null_mut()));
    if !hook.is_null() {
        UnhookWindowsHookEx(hook);
    }
}

/// While the bar is open: arrows, Enter/Space and Esc/Backspace move through
/// it and never reach the game. Every other key passes through.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let key = &*(lparam as *const KBDLLHOOKSTRUCT);
        let event = match key.vkCode as i32 {
            VK_LEFT => Some(Event::Left),
            VK_RIGHT => Some(Event::Right),
            VK_UP => Some(Event::Up),
            VK_DOWN => Some(Event::Down),
            VK_RETURN | VK_SPACE => Some(Event::Confirm),
            VK_ESCAPE | VK_BACK => Some(Event::Back),
            _ => None,
        };
        if let Some(event) = event {
            if wparam as u32 == WM_KEYDOWN || wparam as u32 == WM_SYSKEYDOWN {
                crate::share::post(event);
            }
            return 1;
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

/// Runs `f` on the overlay unless it is already in use further up the stack.
fn with_overlay(f: impl FnOnce(&mut Overlay)) -> bool {
    OVERLAY.with(|o| match o.try_borrow_mut() {
        Ok(mut overlay) => {
            if let Some(overlay) = overlay.as_mut() {
                f(overlay);
            }
            true
        }
        Err(_) => false,
    })
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Messages can arrive while the overlay is already busy (a call that
        // pumps messages); those are posted again rather than re-entered.
        WM_SHARE => {
            if let Some(event) = Event::from_raw(wparam) {
                if !with_overlay(|o| o.event(event)) {
                    PostMessageW(hwnd, message, wparam, lparam);
                }
            }
            0
        }
        WM_RESULT => {
            let mut outcome = Some(Box::from_raw(lparam as *mut Outcome));
            if !with_overlay(|o| {
                if let Some(outcome) = outcome.take() {
                    o.outcome(*outcome);
                }
            }) {
                if let Some(outcome) = outcome.take() {
                    PostMessageW(hwnd, message, wparam, Box::into_raw(outcome) as LPARAM);
                }
            }
            0
        }
        WM_HOTKEY if wparam == SHORTCUT_ID as usize => {
            // The shortcut toggles the bar, like a short press of Create.
            if HUB.bar_open.load(Ordering::Acquire) {
                with_overlay(|o| o.event(Event::CloseBar));
            } else {
                HUB.bar_open.store(true, Ordering::Release);
                HUB.pause_request.store(true, Ordering::Release);
                with_overlay(|o| o.event(Event::OpenBar));
            }
            0
        }
        m if m == crate::share::WM_SHORTCUT => {
            if wparam != 0 {
                UnregisterHotKey(hwnd, SHORTCUT_ID);
            } else {
                register_shortcut(hwnd);
            }
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = (
                (lparam & 0xFFFF) as i16 as i32,
                ((lparam >> 16) & 0xFFFF) as i16 as i32,
            );
            with_overlay(|o| o.hover(x, y));
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = (
                (lparam & 0xFFFF) as i16 as i32,
                ((lparam >> 16) & 0xFFFF) as i16 as i32,
            );
            with_overlay(|o| o.click(x, y));
            0
        }
        WM_TIMER if wparam == RECORDING_TIMER => {
            with_overlay(|o| o.recording_tick());
            0
        }
        WM_TIMER if wparam == TOAST_TIMER => {
            with_overlay(|o| o.tick());
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

unsafe fn run() {
    let instance = GetModuleHandleW(null());
    let class = wide("CordaShareOverlay");
    let mut wc: WNDCLASSEXW = std::mem::zeroed();
    wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(window_proc);
    wc.hInstance = instance;
    wc.lpszClassName = class.as_ptr();
    if RegisterClassExW(&wc) == 0 {
        crate::logging::record("Share overlay: RegisterClassExW failed");
        return;
    }
    let title = wide("Corda capture");
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        null_mut(),
        null_mut(),
        instance,
        null_mut(),
    );
    if hwnd.is_null() {
        crate::logging::record("Share overlay: CreateWindowExW failed");
        return;
    }
    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    OVERLAY.with(|o| {
        *o.borrow_mut() = Some(Overlay {
            hwnd,
            surface: None,
            monitor: RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN),
                bottom: GetSystemMetrics(SM_CYSCREEN),
            },
            open: false,
            generation: 0,
            selected: 1,
            game: 0,
            frame: None,
            save_when_ready: false,
            toast: None,
            menu: None,
            latest: None,
        })
    });
    HUB.window.store(hwnd as isize, Ordering::Release);
    register_shortcut(hwnd);
    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    HUB.window.store(0, Ordering::Release);
    HUB.bar_open.store(false, Ordering::Release);
}
