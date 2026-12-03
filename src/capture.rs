//! Screenshots and what clips record: the game's own window by default (other
//! windows on top are left out), or the whole monitor it is on. The game is the
//! window that was focused the last time the controller was used.
//! Windows.Graphics.Capture ships with Windows 10 1903 and later.
use std::path::{Path, PathBuf};

/// One captured frame, tightly packed BGRA rows.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// What the capture is about: used for the folder and file names.
pub struct Target {
    pub game: String,
    pub stamp: String,
}

/// Keeps a name usable as a Windows folder or file name.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() {
        "Desktop".into()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// `<root>\<Game>\<Game>_<stamp>.<extension>`, adding `_2`, `_3`… if taken.
pub fn output_path(root: &Path, target: &Target, extension: &str) -> PathBuf {
    let game = sanitize(&target.game);
    let folder = root.join(&game);
    let base = format!("{game}_{}", target.stamp);
    let mut path = folder.join(format!("{base}.{extension}"));
    let mut n = 2;
    while path.exists() {
        path = folder.join(format!("{base}_{n}.{extension}"));
        n += 1;
    }
    path
}

/// Writes the frame as an opaque 8-bit RGB PNG.
pub fn write_png(frame: &Frame, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    let rgb: Vec<u8> = frame
        .bgra
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    writer.write_image_data(&rgb).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

/// Notices real controller use (not idle noise), at most every 250 ms.
#[derive(Default)]
pub struct Activity {
    buttons: Option<[u8; 3]>,
    checked: Option<std::time::Instant>,
}

impl Activity {
    /// `usb` is the controller's USB input report as the game would get it.
    pub fn used(&mut self, usb: &[u8; 64], now: std::time::Instant) -> bool {
        let buttons = [usb[8], usb[9], usb[10]];
        // The first report only sets the baseline (held buttons aren't use).
        let changed = self.buttons.is_some_and(|b| b != buttons);
        self.buttons = Some(buttons);
        let stick = usb[1..5].iter().any(|v| v.abs_diff(128) > 48);
        let trigger = usb[5] > 40 || usb[6] > 40;
        if !(changed || stick || trigger) {
            return false;
        }
        if self
            .checked
            .is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(250))
        {
            return false;
        }
        self.checked = Some(now);
        true
    }
}

/// The top-left `width` × `height` of a frame.
pub fn crop(frame: &Frame, width: u32, height: u32) -> Frame {
    let (w, h) = (width.min(frame.width), height.min(frame.height));
    let mut bgra = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        let row = y * frame.width as usize * 4;
        bgra.extend_from_slice(&frame.bgra[row..row + w as usize * 4]);
    }
    Frame {
        width: w,
        height: h,
        bgra,
    }
}

#[cfg(windows)]
pub use platform::*;

#[cfg(windows)]
mod platform {
    use super::{crop, Frame, Target};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use windows::{
        core::{factory, Interface, PWSTR},
        Graphics::{
            Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
            DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        },
        Win32::{
            Foundation::{CloseHandle, HMODULE, HWND, RECT},
            Graphics::{
                Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                Direct3D11::{
                    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
                    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
                },
                Dxgi::IDXGIDevice,
                Gdi::{
                    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO,
                    MONITOR_DEFAULTTOPRIMARY,
                },
            },
            System::{
                Com::CoTaskMemFree,
                SystemInformation::GetLocalTime,
                Threading::{
                    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                    PROCESS_QUERY_LIMITED_INFORMATION,
                },
                WinRT::{
                    Direct3D11::{
                        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
                    },
                    Graphics::Capture::IGraphicsCaptureItemInterop,
                    RoInitialize, RO_INIT_MULTITHREADED,
                },
            },
            UI::{
                Shell::{
                    FOLDERID_Pictures, FOLDERID_Videos, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG,
                },
                WindowsAndMessaging::{
                    GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
                    IsWindow, IsWindowVisible,
                },
            },
        },
    };

    fn err(context: &str, e: windows::core::Error) -> String {
        format!("{context}: {e}")
    }

    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    static GAME: AtomicIsize = AtomicIsize::new(0);
    static WHOLE_MONITOR: AtomicBool = AtomicBool::new(false);

    /// Record and screenshot the whole monitor instead of the game's window.
    pub fn set_whole_monitor(on: bool) {
        WHOLE_MONITOR.store(on, Ordering::Relaxed);
    }
    pub fn whole_monitor() -> bool {
        WHOLE_MONITOR.load(Ordering::Relaxed)
    }

    /// Executable name (without `.exe`) of the window's process; None for
    /// Corda itself or when it can't be read.
    fn process_name(window: isize) -> Option<String> {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(HWND(window as _), Some(&mut pid));
            if pid == 0 || pid == std::process::id() {
                return None;
            }
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buffer = [0u16; 1024];
            let mut len = buffer.len() as u32;
            let ok = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(process);
            ok.then(|| {
                let path = PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]));
                path.file_stem().map(|s| s.to_string_lossy().into_owned())
            })
            .flatten()
        }
    }

    /// Could this window be a game: visible, of another program, and not the
    /// desktop, the taskbar or File Explorer.
    pub fn is_candidate(window: isize) -> bool {
        unsafe {
            let hwnd = HWND(window as _);
            if window == 0 || !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                return false;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut class) as usize;
            let class = String::from_utf16_lossy(&class[..n.min(class.len())]);
            if matches!(
                class.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return false;
            }
        }
        process_name(window).is_some_and(|name| !name.eq_ignore_ascii_case("explorer"))
    }

    /// The controller was just used: whatever is focused now is the game.
    pub fn controller_used() {
        let window = foreground();
        if is_candidate(window) {
            GAME.store(window, Ordering::Relaxed);
        }
    }

    static FULL_SCREEN: AtomicIsize = AtomicIsize::new(0);

    /// Does the window cover its whole monitor (full screen or borderless)?
    fn fills_monitor(window: isize) -> bool {
        unsafe {
            let hwnd = HWND(window as _);
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return false;
            }
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor_of(window), &mut info).as_bool() {
                return false;
            }
            let m = info.rcMonitor;
            rect.left <= m.left
                && rect.top <= m.top
                && rect.right >= m.right
                && rect.bottom >= m.bottom
        }
    }

    fn alive(window: isize) -> bool {
        window != 0 && unsafe { IsWindow(Some(HWND(window as _))).as_bool() }
    }

    /// The game: the window last focused while using the controller; without
    /// a controller, the last focused window that filled its monitor (games
    /// do, Discord and browsers usually don't); else the focused window if it
    /// could be one. 0 when there is none.
    pub fn game() -> isize {
        let focused = foreground();
        if focused != FULL_SCREEN.load(Ordering::Relaxed)
            && is_candidate(focused)
            && fills_monitor(focused)
        {
            FULL_SCREEN.store(focused, Ordering::Relaxed);
        }
        let game = GAME.load(Ordering::Relaxed);
        if alive(game) {
            return game;
        }
        let full = FULL_SCREEN.load(Ordering::Relaxed);
        if alive(full) {
            return full;
        }
        let window = focused;
        if is_candidate(window) {
            window
        } else {
            0
        }
    }

    /// The game, or the focused window when there is no game yet.
    pub fn game_or_foreground() -> isize {
        match game() {
            0 => foreground(),
            game => game,
        }
    }

    pub fn window_item(window: isize) -> Result<GraphicsCaptureItem, String> {
        unsafe {
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| err("GraphicsCaptureItem factory", e))?;
            interop
                .CreateForWindow(HWND(window as _))
                .map_err(|e| err("CreateForWindow", e))
        }
    }

    /// What to capture for this window under the current setting.
    pub fn item_for(window: isize) -> Result<GraphicsCaptureItem, String> {
        // No game (the desktop, Corda itself): fall back to the whole monitor.
        if whole_monitor() || !is_candidate(window) {
            monitor_item(monitor_of(window))
        } else {
            window_item(window)
        }
    }

    /// The window the player is looking at, read before the overlay appears.
    pub fn foreground() -> isize {
        unsafe { GetForegroundWindow().0 as isize }
    }

    /// Executable name (without `.exe`) of the window's process, or "Desktop".
    pub fn target_for(window: isize) -> Target {
        let game = match process_name(window).as_deref() {
            None | Some("explorer") => "Desktop".to_owned(),
            Some(n) => n.to_owned(),
        };
        let t = unsafe { GetLocalTime() };
        Target {
            game,
            stamp: format!(
                "{:04}{:02}{:02}_{:02}{:02}{:02}",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
            ),
        }
    }

    fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
        unsafe {
            let raw = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
            let path = raw.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(raw.0 as _));
            path
        }
    }

    /// Where screenshots go: the configured folder, else Pictures\Corda.
    pub fn screenshot_root(configured: &str) -> PathBuf {
        if !configured.trim().is_empty() {
            return PathBuf::from(configured.trim()).join("Screenshots");
        }
        known_folder(&FOLDERID_Pictures)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Corda")
    }

    /// Where video clips go: the configured folder, else Videos\Corda.
    pub fn video_root(configured: &str) -> PathBuf {
        if !configured.trim().is_empty() {
            return PathBuf::from(configured.trim()).join("Videos");
        }
        known_folder(&FOLDERID_Videos)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Corda")
    }

    pub struct Device {
        pub device: ID3D11Device,
        pub context: ID3D11DeviceContext,
        pub winrt: IDirect3DDevice,
    }

    pub fn create_device() -> Result<Device, String> {
        create_device_with(windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG(0))
    }

    pub fn create_device_with(
        extra: windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG,
    ) -> Result<Device, String> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | extra,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| err("D3D11CreateDevice", e))?;
            let device: ID3D11Device = device.ok_or("D3D11CreateDevice returned no device")?;
            let context = context.ok_or("D3D11CreateDevice returned no context")?;
            let dxgi: IDXGIDevice = device.cast().map_err(|e| err("IDXGIDevice", e))?;
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .and_then(|i| i.cast())
                .map_err(|e| err("CreateDirect3D11DeviceFromDXGIDevice", e))?;
            Ok(Device {
                device,
                context,
                winrt,
            })
        }
    }

    pub fn monitor_of(window: isize) -> HMONITOR {
        unsafe { MonitorFromWindow(HWND(window as _), MONITOR_DEFAULTTOPRIMARY) }
    }

    pub fn monitor_item(monitor: HMONITOR) -> Result<GraphicsCaptureItem, String> {
        unsafe {
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| err("GraphicsCaptureItem factory", e))?;
            interop
                .CreateForMonitor(monitor)
                .map_err(|e| err("CreateForMonitor", e))
        }
    }

    /// Copies a GPU texture into CPU memory as tightly packed BGRA.
    pub fn read_texture(device: &Device, texture: &ID3D11Texture2D) -> Result<Frame, String> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            desc.MipLevels = 1;
            desc.ArraySize = 1;
            let mut staging = None;
            device
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(|e| err("CreateTexture2D", e))?;
            let staging: ID3D11Texture2D = staging.ok_or("CreateTexture2D returned nothing")?;
            device.context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            device
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| err("Map", e))?;
            let (w, h) = (desc.Width as usize, desc.Height as usize);
            let mut bgra = vec![0u8; w * h * 4];
            for y in 0..h {
                let src = std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                    w * 4,
                );
                bgra[y * w * 4..(y + 1) * w * 4].copy_from_slice(src);
            }
            device.context.Unmap(&staging, 0);
            Ok(Frame {
                width: desc.Width,
                height: desc.Height,
                bgra,
            })
        }
    }

    /// Grabs one frame of the game's window (or its monitor, per the setting).
    pub fn grab(window: isize) -> Result<Frame, String> {
        let device = create_device()?;
        let item = item_for(window)?;
        let size = item.Size().map_err(|e| err("Size", e))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device.winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            size,
        )
        .map_err(|e| err("CreateFreeThreaded", e))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| err("CreateCaptureSession", e))?;
        // Both are optional: the border switch only exists on Windows 11.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().map_err(|e| err("StartCapture", e))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let frame = loop {
            if let Ok(frame) = pool.TryGetNextFrame() {
                break frame;
            }
            if Instant::now() >= deadline {
                let _ = session.Close();
                let _ = pool.Close();
                return Err("no frame arrived from the screen within 2 seconds".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let content = frame.ContentSize().ok();
        let result = (|| unsafe {
            let surface = frame.Surface().map_err(|e| err("Surface", e))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| err("IDirect3DDxgiInterfaceAccess", e))?;
            let texture: ID3D11Texture2D =
                access.GetInterface().map_err(|e| err("GetInterface", e))?;
            let mut frame = read_texture(&device, &texture)?;
            // A window's content can be smaller than the capture buffer.
            if let Some(c) = content {
                let (w, h) = (c.Width.max(1) as u32, c.Height.max(1) as u32);
                if w < frame.width || h < frame.height {
                    frame = crop(&frame, w.min(frame.width), h.min(frame.height));
                }
            }
            Ok(frame)
        })();
        let _ = frame.Close();
        let _ = session.Close();
        let _ = pool.Close();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_keeps_the_top_left() {
        let frame = Frame {
            width: 3,
            height: 2,
            bgra: (0..24).collect(),
        };
        let c = crop(&frame, 2, 1);
        assert_eq!((c.width, c.height), (2, 1));
        assert_eq!(c.bgra, (0..8).collect::<Vec<u8>>());
    }

    #[test]
    fn activity_ignores_idle_and_is_throttled() {
        let t = std::time::Instant::now();
        let mut a = Activity::default();
        let mut usb = [0u8; 64];
        usb[1..5].fill(128);
        usb[8] = 8;
        assert!(!a.used(&usb, t)); // baseline
        assert!(!a.used(&usb, t + std::time::Duration::from_millis(300)));
        usb[9] = 0x20; // Options pressed
        assert!(a.used(&usb, t + std::time::Duration::from_millis(310)));
        usb[1] = 255;
        assert!(!a.used(&usb, t + std::time::Duration::from_millis(400)));
        assert!(a.used(&usb, t + std::time::Duration::from_millis(600)));
    }

    #[test]
    fn names_are_safe_for_windows() {
        assert_eq!(sanitize("a<b>c:d"), "a_b_c_d");
        assert_eq!(sanitize("  "), "Desktop");
        assert_eq!(sanitize("game."), "game");
    }

    #[test]
    fn png_round_trips() {
        let dir = std::env::temp_dir().join(format!("corda-png-{}", std::process::id()));
        let target = Target {
            game: "Test Game".into(),
            stamp: "20261202_120000".into(),
        };
        let path = output_path(&dir, &target, "png");
        assert!(
            path.ends_with("Test Game/Test Game_20261202_120000.png")
                || path.ends_with("Test Game\\Test Game_20261202_120000.png")
        );
        let frame = Frame {
            width: 2,
            height: 1,
            bgra: vec![10, 20, 30, 255, 40, 50, 60, 255],
        };
        write_png(&frame, &path).unwrap();
        let second = output_path(&dir, &target, "png");
        assert!(second.to_string_lossy().ends_with("_2.png"));
        let decoder =
            png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut buf).unwrap();
        assert_eq!(&buf[..6], &[30, 20, 10, 60, 50, 40]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
