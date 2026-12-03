//! "Recent gameplay": records the game's screen and the PC's sound into a ring
//! buffer while the bridge runs, and writes the last N seconds to an MP4 on
//! request. Buffers up to 15 minutes are kept in memory; longer ones on disk.
//!
//! Video: Windows.Graphics.Capture → D3D11 video processor (BGRA → NV12, scaled to
//! at most 1080 lines) → the GPU's H.264 encoder via Media Foundation.
//! Audio: WASAPI loopback of the PC's sound, leaving out Corda's own sounds
//! where Windows supports it → 48 kHz stereo PCM → Windows' AAC encoder. Everything ships with Windows 10.
use crate::capture;
use crate::replay_store::{self as store, ChunkWriter, Kind, Record, VideoParams};
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex, Once,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, PCWSTR},
    Graphics::{Capture::Direct3D11CaptureFramePool, DirectX::DirectXPixelFormat},
    Win32::{
        Foundation::{CloseHandle, RECT},
        Graphics::{
            Direct3D11::*,
            Dxgi::Common::{
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
            },
            Gdi::HMONITOR,
        },
        Media::{
            Audio::{
                eConsole, eRender, ActivateAudioInterfaceAsync,
                IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
                IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
                IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
                AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
                AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
                AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
            },
            MediaFoundation::*,
            Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, StructuredStorage::PROPVARIANT,
                BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
            },
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::{VARIANT, VT_BLOB},
        },
    },
};

const FPS: u32 = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub minutes: u32,
    /// Maximum video height in lines (480 … 2160).
    pub lines: u32,
}

struct Ring {
    dir: PathBuf,
    writer: Option<ChunkWriter>,
    chunks: VecDeque<store::Chunk>,
    counter: u64,
    minutes: u32,
}
impl Ring {
    fn retire(&mut self) {
        if let Some(w) = self.writer.take() {
            if let Ok(chunk) = w.finish() {
                self.chunks.push_back(chunk);
            }
        }
    }
    fn open(&mut self, params: VideoParams, start: i64) {
        self.retire();
        self.counter += 1;
        // Short buffers stay in memory; only long ones are written to disk.
        let path = (self.minutes > store::MEMORY_MINUTES)
            .then(|| self.dir.join(format!("{:08}.bin", self.counter)));
        match ChunkWriter::create(path, params, start) {
            Ok(w) => self.writer = Some(w),
            Err(e) => fail(format!("Could not write the gameplay buffer: {e}")),
        }
        // Keep one chunk more than the buffer length, so a full-length clip fits.
        let keep_from =
            start - (self.minutes as i64 * 60) * store::TICKS_PER_SECOND - store::CHUNK_TICKS;
        while self.chunks.front().is_some_and(|c| c.end < keep_from) {
            if let Some(old) = self.chunks.pop_front() {
                if let store::Storage::File(path) = old.storage {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
    fn write(&mut self, record: &Record) {
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        if record.kind == Kind::Video && record.time >= writer.start + store::CHUNK_TICKS {
            let params = writer.params;
            self.open(params, record.time);
        }
        if let Some(writer) = self.writer.as_ref() {
            record_to_file(record, writer.params);
        }
        if !settings().enabled {
            // Only a recording is running; recent gameplay is turned off.
            return;
        }
        if let Some(writer) = self.writer.as_mut() {
            if let Err(e) = writer.write(record) {
                fail(format!("Could not write the gameplay buffer: {e}"));
                self.writer = None;
            }
        }
    }
}

static RING: Mutex<Option<Ring>> = Mutex::new(None);
static SETTINGS: Mutex<Settings> = Mutex::new(Settings {
    enabled: true,
    minutes: 5,
    lines: 1080,
});
/// True while a bridge session is connected.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// True while video is actually being recorded.
static RECORDING: AtomicBool = AtomicBool::new(false);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);
static START: Once = Once::new();

/// Counters written to the log once a minute while recording.
struct Stats {
    requests: AtomicU64,
    captured: AtomicU64,
    submitted: AtomicU64,
    encoded: AtomicU64,
    keyframes: AtomicU64,
}
static STATS: Stats = Stats {
    requests: AtomicU64::new(0),
    captured: AtomicU64::new(0),
    submitted: AtomicU64::new(0),
    encoded: AtomicU64::new(0),
    keyframes: AtomicU64::new(0),
};
impl Stats {
    fn summary(&self) -> String {
        format!(
            "encoder requests={} frames captured={} sent={} encoded={} keyframes={}",
            self.requests.load(Ordering::Relaxed),
            self.captured.load(Ordering::Relaxed),
            self.submitted.load(Ordering::Relaxed),
            self.encoded.load(Ordering::Relaxed),
            self.keyframes.load(Ordering::Relaxed),
        )
    }
}
static MF: Once = Once::new();

fn fail(message: String) {
    crate::logging::record(&format!("Recent gameplay: {message}"));
    if let Ok(mut e) = LAST_ERROR.lock() {
        *e = Some(message);
    }
}

pub fn settings() -> Settings {
    SETTINGS.lock().map(|s| s.clone()).unwrap_or(Settings {
        enabled: true,
        minutes: 5,
        lines: 1080,
    })
}
pub fn configure(settings: Settings) {
    if let Ok(mut s) = SETTINGS.lock() {
        *s = settings;
    }
    if let Ok(mut r) = RING.lock() {
        if let Some(r) = r.as_mut() {
            r.minutes = self::settings().minutes;
        }
    }
}
pub fn set_active(active: bool) {
    ACTIVE.store(active, Ordering::Release);
}
fn wanted() -> bool {
    ACTIVE.load(Ordering::Acquire) && (settings().enabled || recording_elapsed().is_some())
}
pub fn is_recording() -> bool {
    RECORDING.load(Ordering::Acquire)
}
pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok().and_then(|e| e.clone())
}

/// Performance-counter time in 100 ns ticks, the clock of capture and WASAPI.
pub fn now() -> i64 {
    unsafe {
        let (mut count, mut frequency) = (0i64, 1i64);
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
        (count as i128 * store::TICKS_PER_SECOND as i128 / frequency.max(1) as i128) as i64
    }
}

fn startup_media_foundation() {
    MF.call_once(|| unsafe {
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            fail(format!("Media Foundation is not available: {e}"));
        }
    });
}

/// Starts the recorder threads once per process. They idle until a bridge
/// session is active and recording is enabled.
pub fn start(settings: Settings) {
    configure(settings);
    START.call_once(|| {
        let dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Corda")
            .join("replay");
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            fail(format!("Could not create {}: {e}", dir.display()));
            return;
        }
        if let Ok(mut r) = RING.lock() {
            *r = Some(Ring {
                dir,
                writer: None,
                chunks: VecDeque::new(),
                counter: 0,
                minutes: self::settings().minutes,
            });
        }
        let _ = std::thread::Builder::new()
            .name("replay-video".into())
            .spawn(|| loop {
                if wanted() {
                    if let Err(e) = unsafe { record_video() } {
                        fail(e);
                        // Do not spin on a persistent failure.
                        std::thread::sleep(Duration::from_secs(5));
                    }
                    RECORDING.store(false, Ordering::Release);
                    if let Ok(mut r) = RING.lock() {
                        if let Some(r) = r.as_mut() {
                            r.retire();
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        let _ = std::thread::Builder::new()
            .name("replay-audio".into())
            .spawn(|| loop {
                if wanted() {
                    if let Err(e) = unsafe { record_audio() } {
                        fail(e);
                        std::thread::sleep(Duration::from_secs(2));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
    });
}

fn write(record: &Record) {
    if let Ok(mut r) = RING.lock() {
        if let Some(r) = r.as_mut() {
            r.write(record);
        }
    }
}

/// BGRA capture frames → NV12 textures the encoder can take.
struct Converter {
    context: ID3D11DeviceContext,
    video: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}
impl Converter {
    unsafe fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        (iw, ih): (u32, u32),
        (ow, oh): (u32, u32),
    ) -> Result<Self, String> {
        let video_device: ID3D11VideoDevice =
            device.cast().map_err(context_err("ID3D11VideoDevice"))?;
        let video: ID3D11VideoContext =
            context.cast().map_err(context_err("ID3D11VideoContext"))?;
        let rate = DXGI_RATIONAL {
            Numerator: FPS,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: iw,
            InputHeight: ih,
            OutputFrameRate: rate,
            OutputWidth: ow,
            OutputHeight: oh,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = video_device
            .CreateVideoProcessorEnumerator(&desc)
            .map_err(context_err("CreateVideoProcessorEnumerator"))?;
        let processor = video_device
            .CreateVideoProcessor(&enumerator, 0)
            .map_err(context_err("CreateVideoProcessor"))?;
        if let Ok(video1) = video.cast::<ID3D11VideoContext1>() {
            video1.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            video1.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
        }
        video.VideoProcessorSetStreamFrameFormat(
            &processor,
            0,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        );
        video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        let source = RECT {
            left: 0,
            top: 0,
            right: iw as i32,
            bottom: ih as i32,
        };
        let target = RECT {
            left: 0,
            top: 0,
            right: ow as i32,
            bottom: oh as i32,
        };
        video.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
        video.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
        video.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));

        let texture = |w: u32,
                       h: u32,
                       format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
                       bind: D3D11_BIND_FLAG|
         -> Result<ID3D11Texture2D, String> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }
                .map_err(context_err("CreateTexture2D"))?;
            t.ok_or_else(|| "CreateTexture2D returned nothing".to_string())
        };
        let input = texture(
            iw,
            ih,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_FLAG(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0),
        )?;
        let mut input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        input_desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV {
            MipSlice: 0,
            ArraySlice: 0,
        };
        let mut input_view = None;
        video_device
            .CreateVideoProcessorInputView(&input, &enumerator, &input_desc, Some(&mut input_view))
            .map_err(context_err("CreateVideoProcessorInputView"))?;
        let input_view = input_view.ok_or("CreateVideoProcessorInputView returned nothing")?;
        let mut output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        output_desc.Anonymous.Texture2D = D3D11_TEX2D_VPOV { MipSlice: 0 };
        let mut outputs = Vec::new();
        for _ in 0..8 {
            let t = texture(ow, oh, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?;
            let mut view = None;
            video_device
                .CreateVideoProcessorOutputView(&t, &enumerator, &output_desc, Some(&mut view))
                .map_err(context_err("CreateVideoProcessorOutputView"))?;
            outputs.push((
                t,
                view.ok_or("CreateVideoProcessorOutputView returned nothing")?,
            ));
        }
        Ok(Self {
            context: context.clone(),
            video,
            processor,
            input,
            input_view,
            outputs,
            next: 0,
        })
    }

    /// Converts one captured frame; returns the NV12 texture holding it.
    unsafe fn convert(&mut self, frame: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        self.context.CopyResource(&self.input, frame);
        let slot = self.next;
        self.next = (self.next + 1) % self.outputs.len();
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };
        let result = self.video.VideoProcessorBlt(
            &self.processor,
            &self.outputs[slot].1,
            0,
            std::slice::from_ref(&stream),
        );
        ManuallyDrop::drop(&mut stream.pInputSurface);
        result.map_err(context_err("VideoProcessorBlt"))?;
        Ok(self.outputs[slot].0.clone())
    }
}

fn context_err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("{what}: {e}")
}

unsafe fn set_size(
    attributes: &IMFMediaType,
    key: &windows::core::GUID,
    a: u32,
    b: u32,
) -> windows::core::Result<()> {
    attributes.SetUINT64(key, ((a as u64) << 32) | b as u64)
}

/// H.264 video type shared by the encoder output and the MP4 writer.
unsafe fn h264_type(params: VideoParams) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    t.SetUINT32(&MF_MT_AVG_BITRATE, params.bitrate)?;
    set_size(&t, &MF_MT_FRAME_SIZE, params.width, params.height)?;
    set_size(&t, &MF_MT_FRAME_RATE, params.fps, 1)?;
    set_size(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    Ok(t)
}

/// The GPU's H.264 encoder, driven through its asynchronous event interface.
struct Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    fps: u32,
}
impl Encoder {
    unsafe fn new(device: &ID3D11Device, params: VideoParams) -> Result<Self, String> {
        startup_media_foundation();
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
            Some(&input_info),
            Some(&output_info),
            &mut list,
            &mut count,
        )
        .map_err(context_err("MFTEnumEx"))?;
        let mut activates = Vec::new();
        if !list.is_null() {
            for i in 0..count as usize {
                activates.push(std::ptr::read(list.add(i)));
            }
            CoTaskMemFree(Some(list as _));
        }
        let mut last = String::from("no hardware H.264 encoder was found on this PC");
        for activate in activates.into_iter().flatten() {
            match Self::open(&activate, device, params) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    unsafe fn open(
        activate: &IMFActivate,
        device: &ID3D11Device,
        params: VideoParams,
    ) -> Result<Self, String> {
        let transform: IMFTransform = activate
            .ActivateObject()
            .map_err(context_err("ActivateObject"))?;
        let attributes = transform
            .GetAttributes()
            .map_err(context_err("GetAttributes"))?;
        attributes
            .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
            .map_err(context_err("MF_TRANSFORM_ASYNC_UNLOCK"))?;
        let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        let events: IMFMediaEventGenerator = transform
            .cast()
            .map_err(context_err("IMFMediaEventGenerator"))?;
        let mut token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)
            .map_err(context_err("MFCreateDXGIDeviceManager"))?;
        let manager = manager.ok_or("MFCreateDXGIDeviceManager returned nothing")?;
        manager
            .ResetDevice(device, token)
            .map_err(context_err("ResetDevice"))?;
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .map_err(context_err("MFT_MESSAGE_SET_D3D_MANAGER"))?;
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            let mode = VARIANT::from(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32);
            let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &mode);
            let rate = VARIANT::from(params.bitrate);
            let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &rate);
            // A keyframe every second keeps saved clips close to the asked length.
            let gop = VARIANT::from(params.fps);
            let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
        }
        let output = h264_type(params).map_err(context_err("output type"))?;
        transform
            .SetOutputType(0, &output, 0)
            .map_err(context_err("SetOutputType"))?;
        let input = MFCreateMediaType().map_err(context_err("MFCreateMediaType"))?;
        (|| -> windows::core::Result<()> {
            unsafe {
                input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                set_size(&input, &MF_MT_FRAME_SIZE, params.width, params.height)?;
                set_size(&input, &MF_MT_FRAME_RATE, params.fps, 1)?;
                set_size(&input, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
                input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                input.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                input.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                Ok(())
            }
        })()
        .map_err(context_err("input type"))?;
        transform
            .SetInputType(0, &input, 0)
            .map_err(context_err("SetInputType"))?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(context_err("BEGIN_STREAMING"))?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(context_err("START_OF_STREAM"))?;
        Ok(Self {
            transform,
            events,
            _manager: manager,
            fps: params.fps,
        })
    }

    /// Next encoder event without blocking: Some(true) = wants input,
    /// Some(false) = has output.
    unsafe fn poll(&self) -> Result<Option<bool>, String> {
        match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
            Ok(event) => {
                let kind = event.GetType().map_err(context_err("GetType"))?;
                Ok(if kind == METransformNeedInput.0 as u32 {
                    Some(true)
                } else if kind == METransformHaveOutput.0 as u32 {
                    Some(false)
                } else {
                    None
                })
            }
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => Ok(None),
            Err(e) => Err(format!("GetEvent: {e}")),
        }
    }

    unsafe fn submit(&self, texture: &ID3D11Texture2D, time: i64) -> Result<(), String> {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
            .map_err(context_err("MFCreateDXGISurfaceBuffer"))?;
        let sample = MFCreateSample().map_err(context_err("MFCreateSample"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(context_err("AddBuffer"))?;
        sample
            .SetSampleTime(time)
            .map_err(context_err("SetSampleTime"))?;
        sample
            .SetSampleDuration(store::TICKS_PER_SECOND / self.fps as i64)
            .map_err(context_err("SetSampleDuration"))?;
        self.transform
            .ProcessInput(0, &sample, 0)
            .map_err(context_err("ProcessInput"))
    }

    unsafe fn pull(&self) -> Result<Option<Record>, String> {
        let info = self
            .transform
            .GetOutputStreamInfo(0)
            .map_err(context_err("GetOutputStreamInfo"))?;
        let provides = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        let own = if provides {
            None
        } else {
            let sample = MFCreateSample().map_err(context_err("MFCreateSample"))?;
            let buffer = MFCreateMemoryBuffer(info.cbSize.max(1 << 20))
                .map_err(context_err("MFCreateMemoryBuffer"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(context_err("AddBuffer"))?;
            Some(sample)
        };
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(own),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let result = self.transform.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let t = self
                    .transform
                    .GetOutputAvailableType(0, 0)
                    .map_err(context_err("GetOutputAvailableType"))?;
                self.transform
                    .SetOutputType(0, &t, 0)
                    .map_err(context_err("SetOutputType"))?;
                return Ok(None);
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) => return Err(format!("ProcessOutput: {e}")),
        }
        let Some(sample) = sample else {
            return Ok(None);
        };
        let time = sample
            .GetSampleTime()
            .map_err(context_err("GetSampleTime"))?;
        let duration = sample
            .GetSampleDuration()
            .unwrap_or(store::TICKS_PER_SECOND / self.fps as i64);
        let marked = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(context_err("ConvertToContiguousBuffer"))?;
        let mut data = std::ptr::null_mut();
        let mut length = 0u32;
        buffer
            .Lock(&mut data, None, Some(&mut length))
            .map_err(context_err("Lock"))?;
        let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
        let _ = buffer.Unlock();
        // Some encoders leave keyframes unmarked; the bitstream says for sure.
        let key = marked || store::is_keyframe(&bytes);
        STATS.encoded.fetch_add(1, Ordering::Relaxed);
        if key {
            STATS.keyframes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Some(Record {
            kind: Kind::Video,
            time,
            duration,
            key,
            data: bytes,
        }))
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

/// Records the monitor the game is on until the session ends, the game moves to
/// another monitor or the screen's resolution changes.
unsafe fn record_video() -> Result<(), String> {
    let window = capture::foreground();
    let monitor: HMONITOR = capture::monitor_of(window);
    let device = capture::create_device_with(D3D11_CREATE_DEVICE_VIDEO_SUPPORT)?;
    if let Ok(multithread) = device.context.cast::<ID3D11Multithread>() {
        let _ = multithread.SetMultithreadProtected(true);
    }
    let item = capture::monitor_item(monitor)?;
    let size = item.Size().map_err(context_err("Size"))?;
    let (iw, ih) = (size.Width.max(2) as u32, size.Height.max(2) as u32);
    let lines = settings().lines;
    let (ow, oh) = store::output_size(iw, ih, lines);
    let params = VideoParams {
        width: ow,
        height: oh,
        fps: FPS,
        bitrate: store::bitrate_for(ow, oh, FPS),
    };
    let mut converter = Converter::new(&device.device, &device.context, (iw, ih), (ow, oh))?;
    let encoder = Encoder::new(&device.device, params)?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device.winrt,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(context_err("CreateFreeThreaded"))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(context_err("CreateCaptureSession"))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    session
        .StartCapture()
        .map_err(context_err("StartCapture"))?;
    if let Ok(mut r) = RING.lock() {
        if let Some(r) = r.as_mut() {
            r.open(params, now());
        }
    }
    if let Ok(mut e) = LAST_ERROR.lock() {
        *e = None;
    }
    RECORDING.store(true, Ordering::Release);
    crate::logging::record(&format!(
        "Recent gameplay: recording {iw}x{ih} as {ow}x{oh} at {} kbit/s",
        params.bitrate / 1000
    ));
    let mut reported = Instant::now();

    let interval = store::TICKS_PER_SECOND / FPS as i64;
    let mut wants_input = 0u32;
    let mut last_time: Option<i64> = None;
    let mut last_frame: Option<ID3D11Texture2D> = None;
    let mut checked = Instant::now();
    let result = loop {
        if !wanted() {
            break Ok(());
        }
        if reported.elapsed() >= Duration::from_secs(60) {
            reported = Instant::now();
            crate::logging::record(&format!("Recent gameplay: {}", STATS.summary()));
        }
        if checked.elapsed() >= Duration::from_secs(2) {
            checked = Instant::now();
            if settings().lines != lines {
                crate::logging::record("Recent gameplay: resolution setting changed; restarting");
                break Ok(());
            }
            if capture::monitor_of(capture::foreground()) != monitor {
                crate::logging::record(
                    "Recent gameplay: the game moved to another monitor; restarting",
                );
                break Ok(());
            }
        }
        let mut busy = false;
        match encoder.poll() {
            Ok(Some(true)) => {
                STATS.requests.fetch_add(1, Ordering::Relaxed);
                wants_input += 1;
                busy = true;
            }
            Ok(Some(false)) => {
                busy = true;
                match encoder.pull() {
                    Ok(Some(record)) => write(&record),
                    Ok(None) => {}
                    Err(e) => break Err(e),
                }
            }
            Ok(None) => {}
            Err(e) => break Err(e),
        }
        if wants_input > 0 {
            // Keep only the newest frame that is waiting.
            let mut newest = None;
            while let Ok(frame) = pool.TryGetNextFrame() {
                newest = Some(frame);
            }
            if let Some(frame) = newest {
                STATS.captured.fetch_add(1, Ordering::Relaxed);
                busy = true;
                if frame.ContentSize().map(|s| (s.Width, s.Height)).ok()
                    != Some((size.Width, size.Height))
                {
                    let _ = frame.Close();
                    crate::logging::record("Recent gameplay: the screen size changed; restarting");
                    break Ok(());
                }
                let time = frame
                    .SystemRelativeTime()
                    .map(|t| t.Duration)
                    .unwrap_or_else(|_| now());
                if last_time.is_none_or(|last| time - last >= interval * 9 / 10) {
                    let texture: Result<ID3D11Texture2D, String> = frame
                        .Surface()
                        .and_then(|s| s.cast::<windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess>())
                        .and_then(|a| unsafe { a.GetInterface() })
                        .map_err(context_err("frame surface"));
                    let converted = texture.and_then(|t| converter.convert(&t));
                    match converted {
                        Ok(nv12) => {
                            if let Err(e) = encoder.submit(&nv12, time) {
                                let _ = frame.Close();
                                break Err(e);
                            }
                            wants_input -= 1;
                            STATS.submitted.fetch_add(1, Ordering::Relaxed);
                            last_time = Some(time);
                            last_frame = Some(nv12);
                        }
                        Err(e) => {
                            let _ = frame.Close();
                            break Err(e);
                        }
                    }
                }
                let _ = frame.Close();
            } else if let Some(nv12) = &last_frame {
                // Nothing changed on screen: repeat the last frame twice a second
                // so clips keep a steady clock and regular keyframes.
                let t = now();
                if last_time.is_some_and(|last| t - last >= store::TICKS_PER_SECOND / 2) {
                    if let Err(e) = encoder.submit(nv12, t) {
                        break Err(e);
                    }
                    wants_input -= 1;
                    STATS.submitted.fetch_add(1, Ordering::Relaxed);
                    last_time = Some(t);
                    busy = true;
                }
            }
        }
        if !busy {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let _ = session.Close();
    let _ = pool.Close();
    drop(encoder);
    result
}

/// AudioSpecificConfig etc. from the AAC encoder, needed by the MP4 writer.
static AAC_USER_DATA: Mutex<Option<Vec<u8>>> = Mutex::new(None);
/// HEAACWAVEINFO tail for 48 kHz stereo AAC-LC, used if the encoder gave none.
const AAC_DEFAULT_USER_DATA: [u8; 14] = [0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90];

unsafe fn aac_type() -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, store::AUDIO_RATE)?;
    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, store::AUDIO_CHANNELS)?;
    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    // 192 kbit/s.
    t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
    t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
    t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
    Ok(t)
}

unsafe fn pcm_type() -> windows::core::Result<IMFMediaType> {
    let rate = store::AUDIO_RATE;
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, store::AUDIO_CHANNELS)?;
    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
    t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * 4)?;
    t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    Ok(t)
}

/// Windows' built-in AAC encoder, so the buffer holds ~1.4 MB per minute of
/// sound instead of ~11 MB.
struct AacEncoder {
    transform: IMFTransform,
    output_size: u32,
}
impl AacEncoder {
    unsafe fn new() -> Result<Self, String> {
        startup_media_foundation();
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
            Some(&input_info),
            Some(&output_info),
            &mut list,
            &mut count,
        )
        .map_err(context_err("MFTEnumEx AAC"))?;
        let mut activates = Vec::new();
        if !list.is_null() {
            for i in 0..count as usize {
                activates.push(std::ptr::read(list.add(i)));
            }
            CoTaskMemFree(Some(list as _));
        }
        let activate = activates
            .into_iter()
            .flatten()
            .next()
            .ok_or("Windows' AAC encoder is not available")?;
        let transform: IMFTransform = activate
            .ActivateObject()
            .map_err(context_err("ActivateObject AAC"))?;
        let output = aac_type().map_err(context_err("AAC type"))?;
        transform
            .SetOutputType(0, &output, 0)
            .map_err(context_err("AAC SetOutputType"))?;
        let input = pcm_type().map_err(context_err("PCM type"))?;
        transform
            .SetInputType(0, &input, 0)
            .map_err(context_err("AAC SetInputType"))?;
        if let Ok(current) = transform.GetOutputCurrentType(0) {
            if let Ok(size) = current.GetBlobSize(&MF_MT_USER_DATA) {
                let mut blob = vec![0u8; size as usize];
                if current.GetBlob(&MF_MT_USER_DATA, &mut blob, None).is_ok() {
                    if let Ok(mut d) = AAC_USER_DATA.lock() {
                        *d = Some(blob);
                    }
                }
            }
        }
        let output_size = transform
            .GetOutputStreamInfo(0)
            .map(|i| i.cbSize)
            .unwrap_or(0)
            .max(8192);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        Ok(Self {
            transform,
            output_size,
        })
    }

    /// Encodes continuous 48 kHz stereo PCM starting at `time`.
    unsafe fn encode(&self, time: i64, pcm: &[u8]) -> Result<Vec<Record>, String> {
        let mut out = self.drain()?;
        let buffer =
            MFCreateMemoryBuffer(pcm.len() as u32).map_err(context_err("MFCreateMemoryBuffer"))?;
        let mut ptr = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(context_err("Lock"))?;
        std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, pcm.len());
        let _ = buffer.Unlock();
        buffer
            .SetCurrentLength(pcm.len() as u32)
            .map_err(context_err("SetCurrentLength"))?;
        let sample = MFCreateSample().map_err(context_err("MFCreateSample"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(context_err("AddBuffer"))?;
        sample
            .SetSampleTime(time)
            .map_err(context_err("SetSampleTime"))?;
        sample
            .SetSampleDuration(store::AudioTimeline::frames_to_ticks(
                pcm.len() / store::AudioTimeline::FRAME_BYTES,
            ))
            .map_err(context_err("SetSampleDuration"))?;
        self.transform
            .ProcessInput(0, &sample, 0)
            .map_err(context_err("AAC ProcessInput"))?;
        out.extend(self.drain()?);
        Ok(out)
    }

    unsafe fn drain(&self) -> Result<Vec<Record>, String> {
        let mut records = Vec::new();
        loop {
            let sample = MFCreateSample().map_err(context_err("MFCreateSample"))?;
            let buffer = MFCreateMemoryBuffer(self.output_size)
                .map_err(context_err("MFCreateMemoryBuffer"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(context_err("AddBuffer"))?;
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(sample)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut output, &mut status);
            let sample = ManuallyDrop::take(&mut output[0].pSample);
            drop(ManuallyDrop::take(&mut output[0].pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(format!("AAC ProcessOutput: {e}")),
            }
            let Some(sample) = sample else { break };
            let time = sample
                .GetSampleTime()
                .map_err(context_err("GetSampleTime"))?;
            let duration = sample
                .GetSampleDuration()
                .unwrap_or(1024 * store::TICKS_PER_SECOND / store::AUDIO_RATE as i64);
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(context_err("ConvertToContiguousBuffer"))?;
            let mut data = std::ptr::null_mut();
            let mut length = 0u32;
            buffer
                .Lock(&mut data, None, Some(&mut length))
                .map_err(context_err("Lock"))?;
            let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
            let _ = buffer.Unlock();
            if !bytes.is_empty() {
                records.push(Record {
                    kind: Kind::Audio,
                    time,
                    duration,
                    key: true,
                    data: bytes,
                });
            }
        }
        Ok(records)
    }
}

#[windows::core::implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _operation: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// A loopback client for everything the PC plays except Corda itself, so its
/// menu and notification sounds stay out of clips (Windows 10 2004 or later).
unsafe fn loopback_without_corda() -> Result<IAudioClient, String> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let mut prop = PROPVARIANT::default();
    {
        let inner = &mut *prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &params as *const _ as *mut u8,
        };
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    let operation = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&prop as *const PROPVARIANT),
        &handler,
    )
    .map_err(context_err("ActivateAudioInterfaceAsync"))?;
    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| "process loopback did not answer".to_string())?;
    let mut result = windows::core::HRESULT(0);
    let mut activated: Option<windows::core::IUnknown> = None;
    operation
        .GetActivateResult(&mut result, &mut activated)
        .map_err(context_err("GetActivateResult"))?;
    result.ok().map_err(context_err("process loopback"))?;
    activated
        .ok_or_else(|| "process loopback returned nothing".to_string())?
        .cast::<IAudioClient>()
        .map_err(context_err("IAudioClient"))
}

/// The PC's sound without Corda's own, or the whole default playback device
/// ("what you hear") where Windows can't leave a process out.
unsafe fn record_audio() -> Result<(), String> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    // Process loopback has no mix format of its own: ask for 48 kHz stereo.
    let own_format = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // A crash inside Windows' process loopback would take Corda down with it.
    // A marker kept while it starts up means: it crashed last time, so record
    // the whole device instead.
    let marker = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Corda")
        .join("process-loopback-starting");
    let skipped = marker.exists();
    let attempt = if skipped {
        Err("it failed the last time it was used".to_string())
    } else {
        let _ = std::fs::write(&marker, b"");
        loopback_without_corda()
    };
    let (client, format, own) = match attempt {
        Ok(client) => (
            client,
            &own_format as *const WAVEFORMATEX as *mut WAVEFORMATEX,
            true,
        ),
        Err(e) => {
            if !skipped {
                let _ = std::fs::remove_file(&marker);
            }
            crate::logging::record(&format!(
                "Recent gameplay: Corda's sounds will be recorded too ({e})"
            ));
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(context_err("MMDeviceEnumerator"))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(context_err("GetDefaultAudioEndpoint"))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(context_err("Activate IAudioClient"))?;
            let format = client.GetMixFormat().map_err(context_err("GetMixFormat"))?;
            (client, format, false)
        }
    };
    let wave: WAVEFORMATEX = std::ptr::read_unaligned(format);
    let tag = wave.wFormatTag as u32;
    let float = if tag == 3 {
        true
    } else if tag == 0xFFFE {
        let ext: WAVEFORMATEXTENSIBLE =
            std::ptr::read_unaligned(format as *const WAVEFORMATEXTENSIBLE);
        let sub = ext.SubFormat;
        sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    } else {
        false
    };
    let bits = wave.wBitsPerSample;
    let channels = wave.nChannels as usize;
    let rate = wave.nSamplesPerSec;
    let block = wave.nBlockAlign as usize;
    // Process loopback is set up as Microsoft's sample does: event-driven,
    // with Windows converting to the format asked for.
    let flags = if own {
        AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
    } else {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    };
    let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, format, None);
    if !own {
        CoTaskMemFree(Some(format as _));
    }
    init.map_err(context_err("IAudioClient::Initialize"))?;
    if !((float && bits == 32) || (!float && bits == 16)) {
        return Err(format!("unsupported sound format ({bits}-bit)"));
    }
    let event = if own {
        let event = CreateEventW(None, false, false, None).map_err(context_err("CreateEvent"))?;
        client
            .SetEventHandle(event)
            .map_err(context_err("SetEventHandle"))?;
        Some(event)
    } else {
        None
    };
    let capture: IAudioCaptureClient = client.GetService().map_err(context_err("GetService"))?;
    client.Start().map_err(context_err("IAudioClient::Start"))?;
    let started = Instant::now();
    let mut marker_live = own;
    let mut converter = store::Converter::new(rate, channels, float);
    let mut timeline = store::AudioTimeline::default();
    let encoder = AacEncoder::new()?;
    let store_pcm = |time: i64, pcm: Vec<u8>| -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        for record in encoder.encode(time, &pcm)? {
            write(&record);
        }
        Ok(())
    };
    let result = loop {
        if !wanted() {
            break Ok(());
        }
        match event {
            Some(event) => {
                WaitForSingleObject(event, 20);
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
        // It has been capturing for a while: it works on this PC.
        if marker_live && started.elapsed() >= Duration::from_secs(3) {
            marker_live = false;
            let _ = std::fs::remove_file(&marker);
        }
        loop {
            let pending = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => return Err(format!("GetNextPacketSize: {e}")),
            };
            if pending == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            let mut position = 0u64;
            capture
                .GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut position),
                    Some(&mut qpc),
                )
                .map_err(context_err("GetBuffer"))?;
            let bytes = frames as usize * block;
            let pcm = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                converter.convert(&vec![0u8; bytes])
            } else {
                converter.convert(std::slice::from_raw_parts(data, bytes))
            };
            let _ = capture.ReleaseBuffer(frames);
            // Process loopback may not stamp packets; then they end about now.
            let time = if qpc == 0 {
                now() - frames as i64 * store::TICKS_PER_SECOND / rate.max(1) as i64
            } else {
                qpc as i64
            };
            for (time, piece) in timeline.place(time, &pcm) {
                store_pcm(time, piece)?;
            }
        }
        // Silence while nothing plays, half a second behind so late packets fit.
        if let Some((time, pcm)) = timeline.fill_until(now() - store::TICKS_PER_SECOND / 2) {
            store_pcm(time, pcm)?;
        }
    };
    let _ = client.Stop();
    if let Some(event) = event {
        let _ = CloseHandle(event);
    }
    if marker_live {
        let _ = std::fs::remove_file(&marker);
    }
    result
}

/// Seconds of gameplay currently buffered.
pub fn buffered_seconds() -> u32 {
    let Ok(r) = RING.lock() else { return 0 };
    let Some(r) = r.as_ref() else { return 0 };
    let start = r
        .chunks
        .front()
        .map(|c| c.start)
        .or(r.writer.as_ref().map(|w| w.start));
    let end = r
        .writer
        .as_ref()
        .map(|w| w.end)
        .or(r.chunks.back().map(|c| c.end));
    match (start, end) {
        (Some(s), Some(e)) if e > s => ((e - s) / store::TICKS_PER_SECOND) as u32,
        _ => 0,
    }
}

/// Writes the last `seconds` of gameplay to an MP4 file.
pub fn save(seconds: u32, window: isize, folder: &str) -> Result<PathBuf, String> {
    let end = now();
    let start = end - seconds as i64 * store::TICKS_PER_SECOND;
    // Close the chunk being written so everything up to now is on disk.
    let chunks: Vec<store::Chunk> = {
        let mut r = RING.lock().map_err(|_| "recorder state is unavailable")?;
        let r = r.as_mut().ok_or("the recorder is not running")?;
        if let Some(params) = r.writer.as_ref().map(|w| w.params) {
            r.open(params, end);
        }
        r.chunks.iter().cloned().collect()
    };
    let selected = store::select_chunks(&chunks, start, end);
    if selected.is_empty() {
        return Err("Nothing has been recorded yet.".into());
    }
    let params = selected[0].params;
    // Pass 1: keyframe times, and the stream header from the first usable one.
    let mut keys = Vec::new();
    let (mut video, mut audio) = (0u64, 0u64);
    for chunk in &selected {
        let mut reader = store::ChunkReader::open(&chunk.storage).map_err(|e| e.to_string())?;
        while let Some(r) = reader.next(false) {
            match r.kind {
                Kind::Video => video += 1,
                Kind::Audio => audio += 1,
            }
            if r.kind == Kind::Video && r.key && r.time <= end {
                keys.push(r.time);
            }
        }
    }
    let first = store::clip_start(&keys, start).ok_or_else(|| {
        let detail = format!(
            "No complete video frame is buffered yet ({video} video frames, {audio} sound packets buffered; {})",
            STATS.summary()
        );
        crate::logging::record(&format!("Recent gameplay: {detail}"));
        detail
    })?;
    let mut header = None;
    'find: for chunk in &selected {
        let mut reader = store::ChunkReader::open(&chunk.storage).map_err(|e| e.to_string())?;
        while let Some(r) = reader.next(true) {
            if r.kind == Kind::Video && r.key && r.time >= first {
                header = store::sequence_header(&r.data);
                break 'find;
            }
        }
    }
    let target = capture::target_for(window);
    let path = capture::output_path(&capture::video_root(folder), &target, "mp4");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    startup_media_foundation();
    unsafe { mux(&path, params, header.as_deref(), &selected, first, end) }.map_err(|e| {
        let _ = std::fs::remove_file(&path);
        e
    })?;
    Ok(path)
}

/// An MP4 file being written from buffered H.264 and AAC records.
struct Mp4 {
    writer: IMFSinkWriter,
    video: u32,
    audio: u32,
    /// Buffer time that becomes 0 in the file.
    origin: i64,
    wrote_video: bool,
}
impl Mp4 {
    unsafe fn create(
        path: &std::path::Path,
        params: VideoParams,
        header: Option<&[u8]>,
        origin: i64,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        startup_media_foundation();
        let attributes = {
            let mut a = None;
            MFCreateAttributes(&mut a, 3).map_err(context_err("MFCreateAttributes"))?;
            a.ok_or("MFCreateAttributes returned nothing")?
        };
        let _ = attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
        let _ = attributes.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
        let wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let writer = MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, &attributes)
            .map_err(context_err("MFCreateSinkWriterFromURL"))?;
        let video_type = h264_type(params).map_err(context_err("video type"))?;
        if let Some(header) = header {
            let _ = video_type.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, header);
        }
        let video = writer
            .AddStream(&video_type)
            .map_err(context_err("AddStream video"))?;
        writer
            .SetInputMediaType(video, &video_type, None)
            .map_err(context_err("SetInputMediaType video"))?;
        // The buffer already holds AAC, so the audio is copied as it is.
        let aac = aac_type().map_err(context_err("audio type"))?;
        let user_data = AAC_USER_DATA
            .lock()
            .ok()
            .and_then(|d| d.clone())
            .unwrap_or_else(|| AAC_DEFAULT_USER_DATA.to_vec());
        let _ = aac.SetBlob(&MF_MT_USER_DATA, &user_data);
        let audio = writer
            .AddStream(&aac)
            .map_err(context_err("AddStream audio"))?;
        writer
            .SetInputMediaType(audio, &aac, None)
            .map_err(context_err("SetInputMediaType audio"))?;
        writer.BeginWriting().map_err(context_err("BeginWriting"))?;
        Ok(Self {
            writer,
            video,
            audio,
            origin,
            wrote_video: false,
        })
    }

    /// Writes one record; video starts with a keyframe, audio with the video.
    unsafe fn write(&mut self, r: &Record) -> Result<(), String> {
        if r.time < self.origin || (r.kind == Kind::Video && !self.wrote_video && !r.key) {
            return Ok(());
        }
        if r.kind == Kind::Audio && !self.wrote_video {
            return Ok(());
        }
        let buffer = MFCreateMemoryBuffer(r.data.len().max(1) as u32)
            .map_err(context_err("MFCreateMemoryBuffer"))?;
        let mut ptr = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(context_err("Lock"))?;
        std::ptr::copy_nonoverlapping(r.data.as_ptr(), ptr, r.data.len());
        let _ = buffer.Unlock();
        buffer
            .SetCurrentLength(r.data.len() as u32)
            .map_err(context_err("SetCurrentLength"))?;
        let sample = MFCreateSample().map_err(context_err("MFCreateSample"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(context_err("AddBuffer"))?;
        sample
            .SetSampleTime(r.time - self.origin)
            .map_err(context_err("SetSampleTime"))?;
        sample
            .SetSampleDuration(r.duration.max(1))
            .map_err(context_err("SetSampleDuration"))?;
        let stream = match r.kind {
            Kind::Video => {
                if r.key {
                    let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                }
                self.wrote_video = true;
                self.video
            }
            Kind::Audio => self.audio,
        };
        self.writer
            .WriteSample(stream, &sample)
            .map_err(context_err("WriteSample"))
    }

    unsafe fn finish(self) -> Result<(), String> {
        if !self.wrote_video {
            return Err("No video was recorded.".into());
        }
        self.writer.Finalize().map_err(context_err("Finalize"))
    }
}

unsafe fn mux(
    path: &std::path::Path,
    params: VideoParams,
    header: Option<&[u8]>,
    chunks: &[store::Chunk],
    first: i64,
    end: i64,
) -> Result<(), String> {
    let mut mp4 = Mp4::create(path, params, header, first)?;
    for chunk in chunks {
        let mut reader = store::ChunkReader::open(&chunk.storage).map_err(|e| e.to_string())?;
        while let Some(r) = reader.next(true) {
            if r.time <= end {
                mp4.write(&r)?;
            }
        }
    }
    mp4.finish()
}

/// Longest recording, like the console's default.
pub const MAX_RECORDING: Duration = Duration::from_secs(60 * 60);

/// A recording being written straight to its MP4 file.
struct Recording {
    path: PathBuf,
    /// Taken from the first frame; a change of screen ends the recording.
    params: Option<VideoParams>,
    started: Instant,
    /// Created at the first keyframe, which supplies the stream header.
    file: Option<Mp4>,
    error: Option<String>,
}
// The sink writer is free-threaded; it is only used under the mutex.
unsafe impl Send for Recording {}

static ACTIVE_RECORDING: Mutex<Option<Recording>> = Mutex::new(None);
/// Set when a recording ended on its own (time limit, screen change, error).
static RECORDING_ENDED: Mutex<Option<Result<PathBuf, String>>> = Mutex::new(None);

/// Elapsed time of the current recording, if one is running.
pub fn recording_elapsed() -> Option<Duration> {
    ACTIVE_RECORDING
        .lock()
        .ok()?
        .as_ref()
        .map(|r| r.started.elapsed())
}

/// A recording that stopped by itself since the last call, with its result.
pub fn take_ended_recording() -> Option<Result<PathBuf, String>> {
    RECORDING_ENDED.lock().ok()?.take()
}

pub fn start_recording(window: isize, folder: &str) -> Result<(), String> {
    if !ACTIVE.load(Ordering::Acquire) {
        return Err("Start the bridge first.".into());
    }
    let target = capture::target_for(window);
    let path = capture::output_path(&capture::video_root(folder), &target, "mp4");
    let mut active = ACTIVE_RECORDING
        .lock()
        .map_err(|_| "recorder state is unavailable")?;
    if active.is_some() {
        return Err("A recording is already running.".into());
    }
    *active = Some(Recording {
        path,
        params: None,
        started: Instant::now(),
        file: None,
        error: None,
    });
    Ok(())
}

fn finish_recording(recording: Recording) -> Result<PathBuf, String> {
    let result = match (recording.error, recording.file) {
        (Some(e), file) => {
            if let Some(file) = file {
                let _ = unsafe { file.finish() };
            }
            Err(e)
        }
        (None, Some(file)) => unsafe { file.finish() },
        (None, None) => Err("No video was recorded.".into()),
    };
    match result {
        Ok(()) => Ok(recording.path),
        Err(e) => {
            if recording.path.metadata().is_ok_and(|m| m.len() == 0) {
                let _ = std::fs::remove_file(&recording.path);
            }
            Err(e)
        }
    }
}

/// Stops the recording and finishes its file. Blocks briefly.
pub fn stop_recording() -> Result<PathBuf, String> {
    let recording = ACTIVE_RECORDING
        .lock()
        .map_err(|_| "recorder state is unavailable")?
        .take()
        .ok_or("No recording is running.")?;
    finish_recording(recording)
}

/// Ends a running recording on its own: at the time limit (`reason: None`) or
/// because recording cannot continue.
fn end_recording(reason: Option<&str>) {
    let Some(recording) = ACTIVE_RECORDING.lock().ok().and_then(|mut a| a.take()) else {
        return;
    };
    let result = match (reason, finish_recording(recording)) {
        (None, result) => result,
        (Some(reason), Ok(path)) => Err(format!(
            "{reason} The part recorded so far was saved as {}.",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        )),
        (Some(reason), Err(_)) => Err(reason.to_string()),
    };
    if let Ok(mut ended) = RECORDING_ENDED.lock() {
        *ended = Some(result);
    }
}

/// Feeds a buffered record to the running recording, if any.
fn record_to_file(record: &Record, params: VideoParams) {
    let mut over = None;
    if let Ok(mut active) = ACTIVE_RECORDING.lock() {
        if let Some(recording) = active.as_mut() {
            if *recording.params.get_or_insert(params) != params {
                over = Some("Recording stopped because the screen changed.");
            } else if recording.started.elapsed() >= MAX_RECORDING {
                over = Some("");
            } else if recording.error.is_none() {
                if recording.file.is_none() && record.kind == Kind::Video && record.key {
                    match unsafe {
                        Mp4::create(
                            &recording.path,
                            params,
                            store::sequence_header(&record.data).as_deref(),
                            record.time,
                        )
                    } {
                        Ok(file) => recording.file = Some(file),
                        Err(e) => recording.error = Some(e),
                    }
                }
                if let Some(file) = recording.file.as_mut() {
                    if let Err(e) = unsafe { file.write(record) } {
                        recording.error = Some(e);
                    }
                }
            }
        }
    }
    match over {
        Some("") => end_recording(None),
        Some(reason) => end_recording(Some(reason)),
        None => {}
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;

    /// Runs the process-loopback path the way recording does, on whatever
    /// audio the test machine has. Fails loudly (or crashes) rather than
    /// letting a bad call reach users.
    #[test]
    fn process_loopback_starts_and_reads() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let client = match loopback_without_corda() {
                Ok(client) => client,
                Err(e) => {
                    eprintln!("process loopback unavailable here: {e}");
                    return;
                }
            };
            let format = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            if let Err(e) = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                2_000_000,
                0,
                &format,
                None,
            ) {
                eprintln!("process loopback could not start here: {e}");
                return;
            }
            let event = CreateEventW(None, false, false, None).unwrap();
            client.SetEventHandle(event).unwrap();
            let capture: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            for _ in 0..20 {
                WaitForSingleObject(event, 20);
                while capture.GetNextPacketSize().unwrap() > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    let (mut position, mut qpc) = (0u64, 0u64);
                    capture
                        .GetBuffer(
                            &mut data,
                            &mut frames,
                            &mut flags,
                            Some(&mut position),
                            Some(&mut qpc),
                        )
                        .unwrap();
                    let _ = capture.ReleaseBuffer(frames);
                }
            }
            let _ = client.Stop();
            let _ = CloseHandle(event);
        }
    }
}

#[cfg(test)]
mod loopback_probe {
    use super::*;
    fn format() -> WAVEFORMATEX {
        WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48_000, nAvgBytesPerSec: 192_000, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 }
    }
    unsafe fn init(flags: u32) -> Option<IAudioClient> {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let c = loopback_without_corda().map_err(|e| eprintln!("activate: {e}")).ok()?;
        eprintln!("activated");
        let f = format();
        let r = c.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &f, None);
        eprintln!("initialize: {r:?}");
        r.ok().map(|_| c)
    }
    #[test] #[ignore] fn a_activate() { unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); let r = loopback_without_corda(); eprintln!("activate: {:?}", r.is_ok()); drop(r); eprintln!("dropped"); } }
    #[test] #[ignore] fn b_init_plain() { unsafe { let c = init(AUDCLNT_STREAMFLAGS_LOOPBACK); drop(c); eprintln!("dropped"); } }
    #[test] #[ignore] fn c_init_event() { unsafe { let c = init(AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM); drop(c); eprintln!("dropped"); } }
    #[test] #[ignore] fn d_service() { unsafe {
        if let Some(c) = init(AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM) {
            let e = CreateEventW(None, false, false, None).unwrap();
            eprintln!("event: {:?}", c.SetEventHandle(e));
            let cap: windows::core::Result<IAudioCaptureClient> = c.GetService();
            eprintln!("service: {:?}", cap.is_ok());
            eprintln!("start: {:?}", c.Start());
            std::thread::sleep(Duration::from_millis(200));
            if let Ok(cap) = cap { eprintln!("packet: {:?}", cap.GetNextPacketSize()); }
            eprintln!("stop: {:?}", c.Stop());
        }
        eprintln!("done");
    } }
}

#[cfg(test)]
mod loopback_probe2 {
    use super::*;
    unsafe fn run(step: u32) {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        eprintln!("p: start");
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: std::process::id(),
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        let mut prop = PROPVARIANT::default();
        {
            let inner = &mut *prop.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &params as *const _ as *mut u8,
            };
        }
        eprintln!("p: prop size={} params size={}", std::mem::size_of::<PROPVARIANT>(), std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>());
        let (tx, rx) = std::sync::mpsc::channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        eprintln!("p: handler");
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&prop as *const PROPVARIANT), &handler);
        eprintln!("p: called {:?}", op.as_ref().err());
        let r = rx.recv_timeout(Duration::from_secs(5));
        eprintln!("p: completed {:?}", r.is_ok());
        if step >= 2 {
            if let Ok(op) = op.as_ref() {
                let mut hr = windows::core::HRESULT(0);
                let mut unk: Option<windows::core::IUnknown> = None;
                let g = op.GetActivateResult(&mut hr, &mut unk);
                eprintln!("p: result {:?} {:?} {}", g, hr, unk.is_some());
                if step >= 3 { drop(unk); eprintln!("p: dropped unk"); } else { std::mem::forget(unk); }
            }
        }
        if step >= 3 { drop(op); drop(handler); eprintln!("p: dropped all"); } else { std::mem::forget(op); std::mem::forget(handler); }
        eprintln!("p: end");
    }
    #[test] #[ignore] fn p1() { unsafe { run(1) } }
    #[test] #[ignore] fn p2() { unsafe { run(2) } }
    #[test] #[ignore] fn p3() { unsafe { run(3) } }
}

#[cfg(test)]
static PROBE_DONE: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
#[windows::core::implement(IActivateAudioInterfaceCompletionHandler)]
struct ProbeFlag;
#[cfg(test)]
impl IActivateAudioInterfaceCompletionHandler_Impl for ProbeFlag_Impl {
    fn ActivateCompleted(&self, _o: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        PROBE_DONE.store(true, Ordering::Release);
        Ok(())
    }
}
#[cfg(test)]
mod loopback_probe3 {
    use super::*;
    unsafe fn run(heap_blob: bool, flag_handler: bool, include: bool) {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: std::process::id(),
                    ProcessLoopbackMode: if include { windows::Win32::Media::Audio::PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE },
                },
            },
        };
        let size = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
        let data: *mut u8 = if heap_blob {
            let p = windows::Win32::System::Com::CoTaskMemAlloc(size) as *mut u8;
            std::ptr::copy_nonoverlapping(&params as *const _ as *const u8, p, size);
            p
        } else {
            &params as *const _ as *mut u8
        };
        let mut prop = PROPVARIANT::default();
        {
            let inner = &mut *prop.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB { cbSize: size as u32, pBlobData: data };
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let handler: IActivateAudioInterfaceCompletionHandler = if flag_handler { ProbeFlag.into() } else { Activated(tx).into() };
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&prop as *const PROPVARIANT), &handler);
        eprintln!("p: called {:?}", op.as_ref().err());
        if flag_handler {
            for _ in 0..100 { if PROBE_DONE.load(Ordering::Acquire) { break; } std::thread::sleep(Duration::from_millis(50)); }
            eprintln!("p: completed {}", PROBE_DONE.load(Ordering::Acquire));
        } else {
            eprintln!("p: completed {:?}", rx.recv_timeout(Duration::from_secs(5)).is_ok());
        }
        std::thread::sleep(Duration::from_millis(500));
        eprintln!("p: before drops");
        drop(op);
        eprintln!("p: op dropped");
        drop(handler);
        eprintln!("p: handler dropped");
        drop(rx);
        eprintln!("p: rx dropped");
        let v: Vec<u8> = vec![1; 1 << 20];
        drop(v);
        eprintln!("p: heap ok");
    }
    #[test] #[ignore] fn v_stack_sender() { unsafe { run(false, false, false) } }
    #[test] #[ignore] fn v_heap_sender() { unsafe { run(true, false, false) } }
    #[test] #[ignore] fn v_stack_flag() { unsafe { run(false, true, false) } }
    #[test] #[ignore] fn v_heap_flag() { unsafe { run(true, true, false) } }
    #[test] #[ignore] fn v_stack_sender_include() { unsafe { run(false, false, true) } }
}
