//! Wired (USB) DualSense support, an option that is off by default.
//!
//! Corda takes the controller over as it does over Bluetooth: the real one
//! is hidden and games see the virtual one, so the capture bar, the hidden
//! Create button and the stick dead zones work. Haptics and the speaker are
//! audio on a wired DualSense: the game plays 4-channel audio (front pair =
//! speaker or headset, rear pair = haptics) into the virtual controller, and
//! Corda plays it on into the real controller's own sound device.
//!
//! This file holds the parts that don't depend on the bridge: telling real
//! controllers from Corda's virtual one, finding the controller's sound
//! device, and the small audio queue between the two.
use std::collections::VecDeque;

/// Audio from the game, waiting to be played on the real controller:
/// 4 channels of 16-bit samples at 48 kHz.
pub struct AudioQueue {
    samples: VecDeque<i16>,
    /// Frames to collect before (re)starting playback, so short gaps in what
    /// the game sends don't cut the haptics up.
    prebuffer: usize,
    playing: bool,
    pub underruns: u64,
}

pub const CHANNELS: usize = 4;
pub const RATE: u32 = 48_000;

impl AudioQueue {
    pub fn new(buffer_ms: u32) -> Self {
        Self {
            samples: VecDeque::new(),
            prebuffer: (RATE * buffer_ms.clamp(1, 200) / 1000) as usize,
            playing: false,
            underruns: 0,
        }
    }

    /// Adds what the game sent (interleaved 4-channel little-endian bytes).
    /// Delay never grows past the buffer plus 40 ms: the oldest audio goes.
    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.len() % (CHANNELS * 2) != 0 {
            return;
        }
        self.samples.extend(
            bytes
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]])),
        );
        let limit = (self.prebuffer + RATE as usize * 40 / 1000) * CHANNELS;
        if self.samples.len() > limit {
            let excess = self.samples.len() - limit;
            // Keep whole frames so channels never swap.
            let excess = excess.div_ceil(CHANNELS) * CHANNELS;
            self.samples.drain(..excess.min(self.samples.len()));
        }
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.playing = false;
    }

    /// Fills `out` (interleaved, 4 channels) with the next audio, or silence
    /// while collecting the buffer. Returns false when it is all silence.
    pub fn pull(&mut self, out: &mut [i16]) -> bool {
        let frames = out.len() / CHANNELS;
        if !self.playing {
            if self.samples.len() / CHANNELS < self.prebuffer.max(1) {
                out.fill(0);
                return false;
            }
            self.playing = true;
        }
        let available = (self.samples.len() / CHANNELS).min(frames);
        for (slot, sample) in out
            .iter_mut()
            .zip(self.samples.drain(..available * CHANNELS))
        {
            *slot = sample;
        }
        out[available * CHANNELS..].fill(0);
        if available < frames {
            // Ran dry: collect the buffer again before going on.
            self.playing = false;
            self.underruns += 1;
        }
        available > 0
    }
}

/// Whether a HID path names a wired (USB) DualSense or DualSense Edge.
/// Corda's own virtual controller looks the same by path; see `is_virtual`.
pub fn is_usb_dualsense_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    !p.contains("00001124-0000-1000-8000-00805f9b34fb")
        && (p.contains("vid_054c&pid_0ce6") || p.contains("vid_054c&pid_0df2"))
}

#[cfg(windows)]
pub use platform::*;

#[cfg(windows)]
mod platform {
    use super::*;
    use windows::{
        core::{GUID, PCWSTR},
        Win32::{
            Devices::{
                DeviceAndDriverInstallation::{
                    CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Parent, CM_Locate_DevNodeW,
                    CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
                },
                FunctionDiscovery::PKEY_Device_ContainerId,
                Properties::{DEVPKEY_Device_ContainerId, DEVPROPTYPE},
            },
            Foundation::{CloseHandle, HANDLE},
            Media::{Audio::*, KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM},
            System::{
                Com::{
                    CoCreateInstance, StructuredStorage::PropVariantClear, CLSCTX_ALL, STGM_READ,
                },
                Threading::{CreateEventW, WaitForSingleObject},
                Variant::VT_CLSID,
            },
        },
    };

    fn instance_id(path: &str) -> Option<Vec<u16>> {
        let id = crate::hidhide::interface_path_to_instance_id(path)?;
        Some(id.encode_utf16().chain([0]).collect())
    }

    fn device_node(path: &str) -> Option<u32> {
        let id = instance_id(path)?;
        let mut node = 0u32;
        let ok =
            unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) };
        (ok == CR_SUCCESS).then_some(node)
    }

    /// Corda's virtual controller hangs below usbip-win2's virtual USB
    /// controller; a real one never does.
    pub fn is_virtual(path: &str) -> bool {
        let Some(mut node) = device_node(path) else {
            return false;
        };
        for _ in 0..16 {
            let mut parent = 0u32;
            if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
                return false;
            }
            let mut id = [0u16; 512];
            if unsafe { CM_Get_Device_IDW(parent, &mut id, 0) } != CR_SUCCESS {
                return false;
            }
            let n = id.iter().position(|&c| c == 0).unwrap_or(id.len());
            if String::from_utf16_lossy(&id[..n])
                .to_ascii_uppercase()
                .contains("USBIP")
            {
                return true;
            }
            node = parent;
        }
        false
    }

    /// A real wired DualSense is connected (not Corda's own virtual one).
    pub fn real_usb_dualsense_present(paths: &[String]) -> bool {
        paths
            .iter()
            .any(|p| is_usb_dualsense_path(p) && !is_virtual(p))
    }

    /// All parts of one physical device (its controls, speaker and
    /// microphone) share a container ID.
    pub fn container_id(path: &str) -> Option<GUID> {
        let node = device_node(path)?;
        let mut kind = DEVPROPTYPE::default();
        let mut guid = GUID::zeroed();
        let mut size = std::mem::size_of::<GUID>() as u32;
        let ok = unsafe {
            CM_Get_DevNode_PropertyW(
                node,
                &DEVPKEY_Device_ContainerId,
                &mut kind,
                Some(&mut guid as *mut GUID as *mut u8),
                &mut size,
                0,
            )
        };
        (ok == CR_SUCCESS).then_some(guid)
    }

    fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |e| format!("{what}: {e}")
    }

    /// The controller's own speaker device, playing what the game sent to
    /// the virtual controller.
    pub struct Renderer {
        client: IAudioClient,
        render: IAudioRenderClient,
        event: HANDLE,
        size: u32,
        scratch: Vec<i16>,
    }

    impl Renderer {
        /// Call with COM initialised on this thread.
        pub unsafe fn open(container: GUID) -> Result<Self, String> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err("devices"))?;
            let devices = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .map_err(err("sound devices"))?;
            let count = devices.GetCount().map_err(err("sound devices"))?;
            let mut found = None;
            for i in 0..count {
                let Ok(device) = devices.Item(i) else {
                    continue;
                };
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                    continue;
                };
                let Ok(mut value) = store.GetValue(&PKEY_Device_ContainerId) else {
                    continue;
                };
                let inner = &value.Anonymous.Anonymous;
                let same = inner.vt == VT_CLSID
                    && !inner.Anonymous.puuid.is_null()
                    && *inner.Anonymous.puuid == container;
                let _ = PropVariantClear(&mut value);
                if same {
                    found = Some(device);
                    break;
                }
            }
            let device = found.ok_or("the controller's speaker device was not found")?;
            let client: IAudioClient =
                device.Activate(CLSCTX_ALL, None).map_err(err("activate"))?;
            // Front left/right (speaker or headset), back left/right (haptics),
            // in the order the game sent them.
            let format = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: 0xFFFE,
                    nChannels: CHANNELS as u16,
                    nSamplesPerSec: RATE,
                    nAvgBytesPerSec: RATE * CHANNELS as u32 * 2,
                    nBlockAlign: CHANNELS as u16 * 2,
                    wBitsPerSample: 16,
                    cbSize: 22,
                },
                Samples: WAVEFORMATEXTENSIBLE_0 {
                    wValidBitsPerSample: 16,
                },
                dwChannelMask: 0x33, // FL | FR | BL | BR
                SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    0,
                    0,
                    &format as *const _ as *const WAVEFORMATEX,
                    None,
                )
                .map_err(err("initialize"))?;
            let event = CreateEventW(None, false, false, None).map_err(err("event"))?;
            let started = (|| -> Result<(u32, IAudioRenderClient), String> {
                client.SetEventHandle(event).map_err(err("event"))?;
                let size = client.GetBufferSize().map_err(err("buffer size"))?;
                let render: IAudioRenderClient = client.GetService().map_err(err("render"))?;
                client.Start().map_err(err("start"))?;
                Ok((size, render))
            })();
            match started {
                Ok((size, render)) => Ok(Self {
                    client,
                    render,
                    event,
                    size,
                    scratch: Vec::new(),
                }),
                Err(e) => {
                    let _ = CloseHandle(event);
                    Err(e)
                }
            }
        }

        /// Waits up to `ms` for the device to want more, then tops it up.
        pub unsafe fn feed(
            &mut self,
            queue: &std::sync::Mutex<AudioQueue>,
            ms: u32,
        ) -> Result<(), String> {
            WaitForSingleObject(self.event, ms);
            let padding = self.client.GetCurrentPadding().map_err(err("padding"))?;
            let frames = self.size.saturating_sub(padding);
            if frames == 0 {
                return Ok(());
            }
            self.scratch.resize(frames as usize * CHANNELS, 0);
            let sound = match queue.lock() {
                Ok(mut q) => q.pull(&mut self.scratch),
                Err(_) => false,
            };
            let data = self.render.GetBuffer(frames).map_err(err("buffer"))?;
            if sound {
                std::ptr::copy_nonoverlapping(
                    self.scratch.as_ptr(),
                    data as *mut i16,
                    self.scratch.len(),
                );
                self.render.ReleaseBuffer(frames, 0).map_err(err("release"))
            } else {
                self.render
                    .ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .map_err(err("release"))
            }
        }
    }

    impl Drop for Renderer {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
                let _ = CloseHandle(self.event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(frames: usize, value: i16) -> Vec<u8> {
        (0..frames * CHANNELS)
            .flat_map(|_| value.to_le_bytes())
            .collect()
    }

    #[test]
    fn waits_for_the_buffer_then_plays_in_order() {
        let mut q = AudioQueue::new(10); // 480 frames
        let mut out = vec![1i16; 100 * CHANNELS];
        q.push(&bytes(400, 7));
        assert!(!q.pull(&mut out));
        assert!(out.iter().all(|&s| s == 0));
        q.push(&bytes(100, 7));
        assert!(q.pull(&mut out));
        assert!(out.iter().all(|&s| s == 7));
    }

    #[test]
    fn running_dry_pads_with_silence_and_rebuffers() {
        let mut q = AudioQueue::new(1); // 48 frames
        q.push(&bytes(60, 5));
        let mut out = vec![0i16; 100 * CHANNELS];
        assert!(q.pull(&mut out));
        assert!(out[..60 * CHANNELS].iter().all(|&s| s == 5));
        assert!(out[60 * CHANNELS..].iter().all(|&s| s == 0));
        assert_eq!(q.underruns, 1);
        q.push(&bytes(10, 5)); // below the buffer: still waiting
        assert!(!q.pull(&mut out));
    }

    #[test]
    fn delay_is_capped_and_frames_stay_whole() {
        let mut q = AudioQueue::new(10);
        q.push(&bytes(48_000, 3));
        assert_eq!(q.samples.len() % CHANNELS, 0);
        assert!(q.samples.len() / CHANNELS <= 480 + 1920);
        q.push(&[1, 2, 3]); // not whole frames: ignored
        assert_eq!(q.samples.len() % CHANNELS, 0);
    }

    #[test]
    fn usb_paths_are_recognised() {
        assert!(is_usb_dualsense_path(
            r"\\?\hid#vid_054c&pid_0ce6&mi_03#8&2b0e1d4e&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
        ));
        assert!(!is_usb_dualsense_path(
            r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#9&1#{4d1e55b2-f16f-11cf-88cb-001111000030}"
        ));
        assert!(!is_usb_dualsense_path(r"\\?\hid#vid_045e&pid_0b13#1"));
    }
}
