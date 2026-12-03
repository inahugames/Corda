//! Short notification sounds.
//!
//! "Bridge started" and "Low battery" play on the controller's speaker (mixed
//! into the audio sent to it); the capture bar's sounds play on the PC. Each
//! sound has a quiet built-in default and can be replaced by any audio file
//! Windows can decode (WAV, MP3, M4A, WMA, FLAC…).
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

pub const RATE: u32 = 48_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sound {
    BridgeStarted,
    LowBattery,
    OpenBar,
    Screenshot,
    /// Moving between items in menus and the capture bar.
    Navigate,
    /// Choosing an item in menus and the capture bar.
    Select,
}
pub const ALL: [Sound; 6] = [
    Sound::BridgeStarted,
    Sound::LowBattery,
    Sound::OpenBar,
    Sound::Screenshot,
    Sound::Navigate,
    Sound::Select,
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Capture bar and main window sounds on the PC.
    pub interface: bool,
    /// Bridge started / low battery on the controller speaker.
    pub controller: bool,
    /// Custom files, by `Sound` order; empty = built-in.
    pub files: [String; 6],
    /// Level of the controller sounds, 0..=100. They are first brought to a
    /// common loudness, so quiet files and the soft defaults are audible.
    pub controller_volume: u8,
}

static SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);
/// Stereo frames waiting to be mixed into the controller's speaker stream.
static CONTROLLER_QUEUE: Mutex<VecDeque<(i16, i16)>> = Mutex::new(VecDeque::new());
type Cache = HashMap<String, (Option<SystemTime>, Arc<Vec<i16>>)>;
static DECODED: Mutex<Option<Cache>> = Mutex::new(None);

pub fn configure(settings: Settings) {
    if let Ok(mut s) = SETTINGS.lock() {
        *s = Some(settings);
    }
}
fn settings() -> Settings {
    SETTINGS
        .lock()
        .ok()
        .and_then(|s| s.clone())
        .unwrap_or(Settings {
            interface: true,
            controller: true,
            files: Default::default(),
            controller_volume: 80,
        })
}
pub fn index(sound: Sound) -> usize {
    ALL.iter().position(|s| *s == sound).unwrap_or(0)
}

/// Quiet, short default sounds: soft sine tones with a fast attack and a
/// gentle decay. Interleaved stereo at 48 kHz.
pub fn builtin(sound: Sound) -> Vec<i16> {
    match sound {
        Sound::Navigate => return click_tone(1760., 0.035, 0.12),
        Sound::Select => return click_tone(1046., 0.070, 0.16),
        _ => {}
    }
    // (start s, frequency Hz, length s, level 0..1)
    let notes: &[(f32, f32, f32, f32)] = match sound {
        Sound::BridgeStarted => &[(0.0, 784.0, 0.22, 0.16), (0.11, 1174.7, 0.30, 0.13)],
        Sound::LowBattery => &[(0.0, 659.3, 0.18, 0.14), (0.16, 523.3, 0.26, 0.13)],
        Sound::OpenBar => &[(0.0, 987.8, 0.12, 0.08)],
        Sound::Screenshot => &[(0.0, 1760.0, 0.035, 0.08), (0.05, 1318.5, 0.05, 0.07)],
        Sound::Navigate | Sound::Select => &[],
    };
    let total = notes
        .iter()
        .map(|(start, _, len, _)| start + len)
        .fold(0f32, f32::max);
    let frames = (total * RATE as f32) as usize + 1;
    let mut mono = vec![0f32; frames];
    for &(start, freq, len, level) in notes {
        let first = (start * RATE as f32) as usize;
        let count = (len * RATE as f32) as usize;
        for i in 0..count {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.008).min(1.);
            let release = ((len - t) / 0.03).clamp(0., 1.);
            let decay = (-t * 9.).exp();
            let v = (t * freq * std::f32::consts::TAU).sin() * attack * release * decay * level;
            if let Some(s) = mono.get_mut(first + i) {
                *s += v;
            }
        }
    }
    mono.iter()
        .flat_map(|v| {
            let s = (v.clamp(-1., 1.) * 32767.) as i16;
            [s, s]
        })
        .collect()
}

/// The menu click: a sine with a cubic fade-out.
fn click_tone(freq: f32, len: f32, volume: f32) -> Vec<i16> {
    let n = (len * RATE as f32) as usize;
    (0..n)
        .flat_map(|i| {
            let t = i as f32 / RATE as f32;
            let envelope = (1. - i as f32 / n as f32).powi(3) * (i as f32 / 65.).min(1.);
            let v = (t * freq * std::f32::consts::TAU).sin() * envelope * volume;
            let s = (v * 32767.) as i16;
            [s, s]
        })
        .collect()
}

/// The sound to play: the custom file if set and readable, else the default.
pub fn pcm(sound: Sound) -> Arc<Vec<i16>> {
    let file = settings().files[index(sound)].trim().to_string();
    if !file.is_empty() {
        let modified = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        if let Ok(mut cache) = DECODED.lock() {
            let cache = cache.get_or_insert_with(HashMap::new);
            if let Some((when, pcm)) = cache.get(&file) {
                if *when == modified {
                    return pcm.clone();
                }
            }
            match decode(&PathBuf::from(&file)) {
                Ok(pcm) => {
                    let pcm = Arc::new(pcm);
                    cache.insert(file, (modified, pcm.clone()));
                    return pcm;
                }
                Err(e) => crate::logging::record(&format!("Sounds: {file}: {e}")),
            }
        }
    }
    Arc::new(builtin(sound))
}

/// RIFF/WAVE bytes for interleaved stereo 16-bit PCM at 48 kHz.
pub fn wav(pcm: &[i16]) -> Vec<u8> {
    let bytes = (pcm.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Plays on the PC (capture bar sounds), if interface sounds are on.
pub fn ui(sound: Sound) {
    if settings().interface {
        play_on_pc(sound);
    }
}

/// Menu clicks in the main window and the capture bar: 0 = move, 1 = select.
pub fn click(kind: u8) {
    ui(if kind == 0 {
        Sound::Navigate
    } else {
        Sound::Select
    });
}

/// Plays on the PC regardless of settings (previewing a choice).
pub fn play_on_pc(sound: Sound) {
    // Decoding a custom file the first time can take a moment.
    std::thread::spawn(move || pc_mixer::play(pcm(sound)));
}

/// One sound playing on the PC. Positions count interleaved samples.
pub struct Voice {
    pcm: Arc<Vec<i16>>,
    pos: usize,
    /// Frames left of a fade-out, once the voice is being dropped.
    fade: Option<usize>,
}

/// Most PC sounds heard at once; past this the oldest fades out.
pub const MAX_VOICES: usize = 8;
/// Fade-out length for a dropped voice (10 ms), so it never clicks.
pub const FADE_FRAMES: usize = RATE as usize / 100;

/// Adds a voice, fading out the oldest when too many are playing.
pub fn add_voice(voices: &mut Vec<Voice>, pcm: Arc<Vec<i16>>) {
    if voices.iter().filter(|v| v.fade.is_none()).count() >= MAX_VOICES {
        if let Some(oldest) = voices.iter_mut().find(|v| v.fade.is_none()) {
            oldest.fade = Some(FADE_FRAMES);
        }
    }
    voices.push(Voice {
        pcm,
        pos: 0,
        fade: None,
    });
}

/// Mixes the voices into interleaved stereo `out` (overwriting it) and drops
/// finished ones. Returns true if anything was playing.
pub fn mix_voices(out: &mut [i16], voices: &mut Vec<Voice>) -> bool {
    let mut acc = vec![0i32; out.len()];
    let active = !voices.is_empty();
    for v in voices.iter_mut() {
        for frame in acc.chunks_exact_mut(2) {
            if v.pos + 1 >= v.pcm.len() || v.fade == Some(0) {
                v.pos = v.pcm.len();
                break;
            }
            let gain = match v.fade.as_mut() {
                Some(left) => {
                    *left -= 1;
                    *left as f32 / FADE_FRAMES as f32
                }
                None => 1.,
            };
            frame[0] += (v.pcm[v.pos] as f32 * gain) as i32;
            frame[1] += (v.pcm[v.pos + 1] as f32 * gain) as i32;
            v.pos += 2;
        }
    }
    voices.retain(|v| v.pos + 1 < v.pcm.len() && v.fade != Some(0));
    for (o, a) in out.iter_mut().zip(acc) {
        *o = a.clamp(-32768, 32767) as i16;
    }
    active
}

/// A small mixer on the default playback device, so quick clicks layer
/// instead of cutting each other off. Idle for 2 s, it releases the device
/// (and picks up the current default device next time).
#[cfg(windows)]
mod pc_mixer {
    use super::*;
    use std::sync::{Condvar, Once};
    static VOICES: Mutex<Vec<Voice>> = Mutex::new(Vec::new());
    static WAKE: Condvar = Condvar::new();
    static START: Once = Once::new();

    pub fn play(pcm: Arc<Vec<i16>>) {
        START.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("corda-sounds".into())
                .spawn(run);
        });
        if let Ok(mut v) = VOICES.lock() {
            add_voice(&mut v, pcm);
        }
        WAKE.notify_one();
    }

    fn run() {
        loop {
            {
                let Ok(mut v) = VOICES.lock() else { return };
                while v.is_empty() {
                    v = match WAKE.wait(v) {
                        Ok(v) => v,
                        Err(_) => return,
                    };
                }
            }
            if let Err(e) = unsafe { stream() } {
                crate::logging::record(&format!("Sounds: {e}"));
                if let Ok(mut v) = VOICES.lock() {
                    v.clear();
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
    }

    unsafe fn stream() -> Result<(), String> {
        use windows::Win32::{
            Foundation::CloseHandle,
            Media::Audio::*,
            System::{
                Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED},
                Threading::{CreateEventW, WaitForSingleObject},
            },
        };
        let err = |what: &'static str| move |e: windows::core::Error| format!("{what}: {e}");
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err("devices"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(err("default device"))?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(err("activate"))?;
        let format = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
                &format,
                None,
            )
            .map_err(err("initialize"))?;
        let event = CreateEventW(None, false, false, None).map_err(err("event"))?;
        let result = (|| -> Result<(), String> {
            client.SetEventHandle(event).map_err(err("event"))?;
            let size = client.GetBufferSize().map_err(err("buffer size"))?;
            let render: IAudioRenderClient = client.GetService().map_err(err("render"))?;
            client.Start().map_err(err("start"))?;
            let mut idle = 0u32;
            loop {
                WaitForSingleObject(event, 200);
                let padding = client.GetCurrentPadding().map_err(err("padding"))?;
                let frames = size.saturating_sub(padding);
                if frames == 0 {
                    continue;
                }
                let data = render.GetBuffer(frames).map_err(err("buffer"))?;
                let out = std::slice::from_raw_parts_mut(data as *mut i16, frames as usize * 2);
                let active = match VOICES.lock() {
                    Ok(mut v) => mix_voices(out, &mut v),
                    Err(_) => {
                        out.fill(0);
                        false
                    }
                };
                render.ReleaseBuffer(frames, 0).map_err(err("release"))?;
                if active {
                    idle = 0;
                } else {
                    idle += frames;
                    if idle > RATE * 2 {
                        break;
                    }
                }
            }
            let _ = client.Stop();
            Ok(())
        })();
        let _ = CloseHandle(event);
        result
    }
}
#[cfg(not(windows))]
mod pc_mixer {
    pub fn play(_pcm: std::sync::Arc<Vec<i16>>) {}
}

/// Queues a sound for the controller's speaker, if controller sounds are on.
pub fn controller(sound: Sound) {
    let s = settings();
    if s.controller {
        queue_for_controller(&normalize(&pcm(sound), s.controller_volume));
    }
}

/// Scales a sound so its peak sits at `volume`% of full scale.
pub fn normalize(pcm: &[i16], volume: u8) -> Vec<i16> {
    let peak = pcm
        .iter()
        .map(|s| s.unsigned_abs())
        .max()
        .unwrap_or(0)
        .max(1) as f32;
    let gain = 32767. * 0.95 * volume.min(100) as f32 / 100. / peak;
    pcm.iter()
        .map(|s| (*s as f32 * gain).clamp(-32768., 32767.) as i16)
        .collect()
}

pub fn queue_for_controller(pcm: &[i16]) {
    if let Ok(mut q) = CONTROLLER_QUEUE.lock() {
        // Never pile up more than ~3 s.
        if q.len() > RATE as usize * 3 {
            return;
        }
        q.extend(pcm.chunks_exact(2).map(|p| (p[0], p[1])));
    }
}

/// Mixes queued sound into one 4-channel speaker block (front pair = channels
/// 0 and 1). `has_game` says whether the block already holds game audio.
/// Returns true if anything was mixed in.
pub fn mix_into(block: &mut [i16], has_game: bool) -> bool {
    let Ok(mut q) = CONTROLLER_QUEUE.try_lock() else {
        return false;
    };
    if q.is_empty() {
        return false;
    }
    if !has_game {
        block.fill(0);
    }
    for frame in block.chunks_exact_mut(4) {
        let Some((l, r)) = q.pop_front() else { break };
        frame[0] = frame[0].saturating_add(l);
        frame[1] = frame[1].saturating_add(r);
    }
    true
}

/// Decodes an audio file with Media Foundation to 48 kHz stereo 16-bit.
#[cfg(windows)]
pub fn decode(path: &std::path::Path) -> Result<Vec<i16>, String> {
    use windows::{core::PCWSTR, Win32::Media::MediaFoundation::*};
    let err = |what: &'static str| move |e: windows::core::Error| format!("{what}: {e}");
    unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        let wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let reader =
            MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None).map_err(err("open"))?;
        let stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let wanted = MFCreateMediaType().map_err(err("MFCreateMediaType"))?;
        wanted
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(err("type"))?;
        wanted
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(err("type"))?;
        wanted
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(err("type"))?;
        reader
            .SetCurrentMediaType(stream, None, &wanted)
            .map_err(err("this file cannot be decoded"))?;
        let actual = reader.GetCurrentMediaType(stream).map_err(err("format"))?;
        let rate = actual
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .unwrap_or(RATE);
        let channels = actual.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2) as usize;
        let mut converter = crate::replay_store::Converter::new(rate, channels, false);
        let mut out: Vec<u8> = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut sample = None;
            reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .map_err(err("read"))?;
            if let Some(sample) = sample {
                let buffer = sample.ConvertToContiguousBuffer().map_err(err("buffer"))?;
                let mut data = std::ptr::null_mut();
                let mut len = 0u32;
                buffer
                    .Lock(&mut data, None, Some(&mut len))
                    .map_err(err("lock"))?;
                let bytes = std::slice::from_raw_parts(data, len as usize);
                out.extend(converter.convert(bytes));
                let _ = buffer.Unlock();
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            // Notification sounds are short; stop at 5 seconds.
            if out.len() > RATE as usize * 4 * 5 {
                break;
            }
        }
        if out.is_empty() {
            return Err("the file has no sound".into());
        }
        Ok(out
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect())
    }
}
#[cfg(not(windows))]
pub fn decode(_path: &std::path::Path) -> Result<Vec<i16>, String> {
    Err("not supported".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voices_layer_and_finish() {
        let mut voices = Vec::new();
        add_voice(&mut voices, Arc::new(vec![1000; 8]));
        add_voice(&mut voices, Arc::new(vec![500; 4]));
        let mut out = vec![0i16; 6];
        assert!(mix_voices(&mut out, &mut voices));
        assert_eq!(out, vec![1500, 1500, 1500, 1500, 1000, 1000]);
        assert_eq!(voices.len(), 1);
        let mut out = vec![0i16; 6];
        mix_voices(&mut out, &mut voices);
        assert_eq!(out, vec![1000, 1000, 0, 0, 0, 0]);
        assert!(voices.is_empty());
        assert!(!mix_voices(&mut out, &mut voices));
    }

    #[test]
    fn too_many_voices_fade_the_oldest() {
        let mut voices = Vec::new();
        for _ in 0..=MAX_VOICES {
            add_voice(&mut voices, Arc::new(vec![1000; 48_000]));
        }
        assert_eq!(voices[0].fade, Some(FADE_FRAMES));
        let mut out = vec![0i16; FADE_FRAMES * 2 + 2];
        mix_voices(&mut out, &mut voices);
        assert_eq!(voices.len(), MAX_VOICES);
    }

    #[test]
    fn defaults_are_short_and_quiet() {
        for sound in ALL {
            let pcm = builtin(sound);
            let seconds = pcm.len() as f32 / 2. / RATE as f32;
            let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!(seconds > 0.02 && seconds < 0.5, "{sound:?} {seconds}");
            assert!(peak < (0.3 * 32767.) as u16, "{sound:?} {peak}");
        }
    }

    #[test]
    fn mixing_fills_silence_and_adds_to_game_audio() {
        queue_for_controller(&[1000, 2000, 3000, 4000]);
        let mut block = vec![7i16; 4 * 3];
        assert!(mix_into(&mut block, false));
        assert_eq!(&block[..8], &[1000, 2000, 0, 0, 3000, 4000, 0, 0]);
        assert!(!mix_into(&mut block, true));
        queue_for_controller(&[100, 100]);
        let mut block = vec![50i16; 4];
        assert!(mix_into(&mut block, true));
        assert_eq!(block, vec![150, 150, 50, 50]);
    }

    #[test]
    fn normalizing_reaches_the_chosen_level() {
        let quiet = vec![100i16, -200, 50, 0];
        let loud = normalize(&quiet, 100);
        assert_eq!(loud.iter().map(|s| s.unsigned_abs()).max().unwrap(), 31128);
        let half = normalize(&quiet, 50);
        assert_eq!(half[1], -15564);
        assert!(normalize(&quiet, 0).iter().all(|s| *s == 0));
    }

    #[test]
    fn wav_header_matches_data() {
        let w = wav(&[1, 2, 3, 4]);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 8);
        assert_eq!(w.len(), 52);
    }
}
