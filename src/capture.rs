//! Screenshots: grabs the monitor the game is on with Windows.Graphics.Capture and
//! saves it as PNG. Everything used here ships with Windows 10 1903 and later.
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

#[cfg(windows)]
pub use platform::*;

#[cfg(windows)]
mod platform {
    use super::{Frame, Target};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use windows::{
        core::{factory, Interface, PWSTR},
        Graphics::{
            Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
            DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        },
        Win32::{
            Foundation::{CloseHandle, HMODULE, HWND},
            Graphics::{
                Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                Direct3D11::{
                    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
                    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
                },
                Dxgi::IDXGIDevice,
                Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTOPRIMARY},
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
                WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
            },
        },
    };

    fn err(context: &str, e: windows::core::Error) -> String {
        format!("{context}: {e}")
    }

    /// The window the player is looking at, read before the overlay appears.
    pub fn foreground() -> isize {
        unsafe { GetForegroundWindow().0 as isize }
    }

    /// Executable name (without `.exe`) of the window's process, or "Desktop".
    pub fn target_for(window: isize) -> Target {
        let game = unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(HWND(window as _), Some(&mut pid));
            let mut name = None;
            if pid != 0 && pid != std::process::id() {
                if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    let mut buffer = [0u16; 1024];
                    let mut len = buffer.len() as u32;
                    if QueryFullProcessImageNameW(
                        process,
                        PROCESS_NAME_WIN32,
                        PWSTR(buffer.as_mut_ptr()),
                        &mut len,
                    )
                    .is_ok()
                    {
                        let path = PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]));
                        name = path.file_stem().map(|s| s.to_string_lossy().into_owned());
                    }
                    let _ = CloseHandle(process);
                }
            }
            match name.as_deref() {
                None | Some("explorer") => "Desktop".to_owned(),
                Some(n) => n.to_owned(),
            }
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

    /// Where screenshots go: the configured folder, else Pictures\OpenDS.
    pub fn screenshot_root(configured: &str) -> PathBuf {
        if !configured.trim().is_empty() {
            return PathBuf::from(configured.trim()).join("Screenshots");
        }
        known_folder(&FOLDERID_Pictures)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("OpenDS")
    }

    /// Where video clips go: the configured folder, else Videos\OpenDS.
    pub fn video_root(configured: &str) -> PathBuf {
        if !configured.trim().is_empty() {
            return PathBuf::from(configured.trim()).join("Videos");
        }
        known_folder(&FOLDERID_Videos)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("OpenDS")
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

    /// Grabs one frame of the monitor that shows `window`.
    pub fn grab(window: isize) -> Result<Frame, String> {
        let device = create_device()?;
        let item = monitor_item(monitor_of(window))?;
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
        let result = (|| unsafe {
            let surface = frame.Surface().map_err(|e| err("Surface", e))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| err("IDirect3DDxgiInterfaceAccess", e))?;
            let texture: ID3D11Texture2D =
                access.GetInterface().map_err(|e| err("GetInterface", e))?;
            read_texture(&device, &texture)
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
    fn names_are_safe_for_windows() {
        assert_eq!(sanitize("a<b>c:d"), "a_b_c_d");
        assert_eq!(sanitize("  "), "Desktop");
        assert_eq!(sanitize("game."), "game");
    }

    #[test]
    fn png_round_trips() {
        let dir = std::env::temp_dir().join(format!("opends-png-{}", std::process::id()));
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
