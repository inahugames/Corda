//! On-disk ring buffer for "Recent gameplay". Platform-independent.
//!
//! The recorder appends encoded H.264 frames and 48 kHz stereo PCM to short chunk
//! files. Old chunks are deleted as new ones arrive, so the folder always holds
//! roughly the configured buffer length. Saving a clip reads the chunks back,
//! starting at the keyframe at or before the requested start.
//!
//! All times are 100 ns ticks of the performance counter (the clock that both
//! Windows.Graphics.Capture and WASAPI timestamp with).
use std::{
    fs::File,
    io::{BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
};

pub const TICKS_PER_SECOND: i64 = 10_000_000;
/// Length of one chunk file.
pub const CHUNK_TICKS: i64 = 10 * TICKS_PER_SECOND;
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
const MAGIC: &[u8; 8] = b"ODSREPL1";

/// Buffers up to this many minutes stay in memory; longer ones go to disk.
pub const MEMORY_MINUTES: u32 = 15;
/// Buffer lengths offered in settings, in minutes.
pub const BUFFER_MINUTES: [u32; 5] = [1, 5, 15, 30, 60];
/// "Save the last …" choices, in seconds.
pub const SAVE_CHOICES: [u32; 7] = [15, 30, 60, 300, 900, 1800, 3600];

pub fn save_label(seconds: u32) -> String {
    match seconds {
        s if s < 60 => format!("Save last {s} seconds"),
        60 => "Save last minute".into(),
        3600 => "Save last hour".into(),
        s => format!("Save last {} minutes", s / 60),
    }
}

/// Choices that fit in a buffer of `minutes`.
pub fn choices_for(minutes: u32) -> Vec<u32> {
    SAVE_CHOICES
        .iter()
        .copied()
        .filter(|s| *s <= minutes * 60)
        .collect()
}

/// Video stream parameters; chunks with different parameters cannot be joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Video = 1,
    Audio = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub kind: Kind,
    pub time: i64,
    pub duration: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

/// Video resolutions offered in settings, as lines (2160 = 4K).
pub const RESOLUTIONS: [u32; 5] = [480, 720, 1080, 1440, 2160];

/// Output size for a capture: at most `lines` high (never larger than the
/// screen), same shape, even dimensions.
pub fn output_size(width: u32, height: u32, lines: u32) -> (u32, u32) {
    let (w, h) = if height > lines {
        ((width as u64 * lines as u64 / height as u64) as u32, lines)
    } else {
        (width, height)
    };
    ((w & !1).max(2), (h & !1).max(2))
}

/// Where a `source`-sized picture goes inside `target`: as large as fits with
/// its shape kept, centred, on even pixels. Returns (x, y, width, height).
pub fn fit(source: (u32, u32), target: (u32, u32)) -> (u32, u32, u32, u32) {
    let (sw, sh) = (source.0.max(1) as u64, source.1.max(1) as u64);
    let (tw, th) = (target.0 as u64, target.1 as u64);
    let (w, h) = if sw * th >= sh * tw {
        (tw, sh * tw / sw)
    } else {
        (sw * th / sh, th)
    };
    let (w, h) = ((w as u32 & !1).max(2), (h as u32 & !1).max(2));
    let x = ((target.0 - w.min(target.0)) / 2) & !1;
    let y = ((target.1 - h.min(target.1)) / 2) & !1;
    (x, y, w, h)
}

/// About 0.08 bits per pixel per frame: ~10 Mbit/s for 1080p60.
pub fn bitrate_for(width: u32, height: u32, fps: u32) -> u32 {
    let bits = width as u64 * height as u64 * fps as u64 * 8 / 100;
    bits.clamp(2_000_000, 40_000_000) as u32
}

/// Where a chunk's bytes live.
#[derive(Clone, Debug, PartialEq)]
pub enum Storage {
    Memory(Arc<Vec<u8>>),
    File(PathBuf),
}

enum Sink {
    Memory(Vec<u8>),
    File(PathBuf, BufWriter<File>),
}
impl Sink {
    fn out(&mut self) -> &mut dyn Write {
        match self {
            Sink::Memory(v) => v,
            Sink::File(_, f) => f,
        }
    }
}

pub struct ChunkWriter {
    pub params: VideoParams,
    pub start: i64,
    pub end: i64,
    sink: Sink,
}

impl ChunkWriter {
    /// `path: None` keeps the chunk in memory.
    pub fn create(path: Option<PathBuf>, params: VideoParams, start: i64) -> std::io::Result<Self> {
        let mut sink = match path {
            None => Sink::Memory(Vec::with_capacity(16 << 20)),
            Some(path) => {
                let file = BufWriter::with_capacity(1 << 20, File::create(&path)?);
                Sink::File(path, file)
            }
        };
        let out = sink.out();
        out.write_all(MAGIC)?;
        for v in [params.width, params.height, params.fps, params.bitrate] {
            out.write_all(&v.to_le_bytes())?;
        }
        Ok(Self {
            params,
            start,
            end: start,
            sink,
        })
    }

    pub fn write(&mut self, record: &Record) -> std::io::Result<()> {
        let out = self.sink.out();
        out.write_all(&[record.kind as u8, record.key as u8])?;
        out.write_all(&record.time.to_le_bytes())?;
        out.write_all(&record.duration.to_le_bytes())?;
        out.write_all(&(record.data.len() as u32).to_le_bytes())?;
        out.write_all(&record.data)?;
        self.end = self.end.max(record.time + record.duration);
        Ok(())
    }

    pub fn finish(self) -> std::io::Result<Chunk> {
        let storage = match self.sink {
            Sink::Memory(mut v) => {
                v.shrink_to_fit();
                Storage::Memory(Arc::new(v))
            }
            Sink::File(path, mut f) => {
                f.flush()?;
                Storage::File(path)
            }
        };
        Ok(Chunk {
            storage,
            params: self.params,
            start: self.start,
            end: self.end,
        })
    }
}

/// A closed chunk.
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub storage: Storage,
    pub params: VideoParams,
    pub start: i64,
    pub end: i64,
}

struct Shared(Arc<Vec<u8>>);
impl AsRef<[u8]> for Shared {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
trait Input: Read + Seek + Send {}
impl<T: Read + Seek + Send> Input for T {}

/// Reads records one by one. `data` is skipped unless `with_data`.
pub struct ChunkReader {
    input: Box<dyn Input>,
    pub params: VideoParams,
}
impl ChunkReader {
    pub fn open(storage: &Storage) -> std::io::Result<Self> {
        let mut input: Box<dyn Input> = match storage {
            Storage::Memory(v) => Box::new(Cursor::new(Shared(v.clone()))),
            Storage::File(path) => Box::new(BufReader::with_capacity(1 << 20, File::open(path)?)),
        };
        let mut magic = [0u8; 8];
        input.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(std::io::Error::other("not a replay chunk"));
        }
        let mut v = [0u32; 4];
        for x in &mut v {
            let mut b = [0u8; 4];
            input.read_exact(&mut b)?;
            *x = u32::from_le_bytes(b);
        }
        Ok(Self {
            input,
            params: VideoParams {
                width: v[0],
                height: v[1],
                fps: v[2],
                bitrate: v[3],
            },
        })
    }

    pub fn next(&mut self, with_data: bool) -> Option<Record> {
        let mut head = [0u8; 22];
        // A chunk cut short by a crash simply ends at its last whole record.
        self.input.read_exact(&mut head).ok()?;
        let kind = match head[0] {
            1 => Kind::Video,
            2 => Kind::Audio,
            _ => return None,
        };
        let time = i64::from_le_bytes(head[2..10].try_into().ok()?);
        let duration = i64::from_le_bytes(head[10..18].try_into().ok()?);
        let len = u32::from_le_bytes(head[18..22].try_into().ok()?) as usize;
        let data = if with_data {
            let mut data = vec![0u8; len];
            self.input.read_exact(&mut data).ok()?;
            data
        } else {
            self.input.seek(SeekFrom::Current(len as i64)).ok()?;
            Vec::new()
        };
        Some(Record {
            kind,
            time,
            duration,
            key: head[1] != 0,
            data,
        })
    }
}

/// The chunks a clip from `start` to `end` needs: the newest run of chunks that
/// share video parameters, limited to those overlapping the range.
pub fn select_chunks(chunks: &[Chunk], start: i64, end: i64) -> Vec<Chunk> {
    let Some(last) = chunks.last() else {
        return Vec::new();
    };
    let first_same = chunks
        .iter()
        .rposition(|c| c.params != last.params)
        .map_or(0, |i| i + 1);
    chunks[first_same..]
        .iter()
        .filter(|c| c.end >= start && c.start <= end)
        .cloned()
        .collect()
}

/// Time of the keyframe a clip starting at `start` should begin with: the last
/// keyframe at or before `start`, else the first one after it.
pub fn clip_start(keyframes: &[i64], start: i64) -> Option<i64> {
    keyframes
        .iter()
        .copied()
        .filter(|t| *t <= start)
        .max()
        .or_else(|| keyframes.iter().copied().filter(|t| *t > start).min())
}

/// Splits an Annex B H.264 access unit into NAL units (without start codes).
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let mut e = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        // A 4-byte start code leaves one extra zero before the next unit.
        while e > s && data[e - 1] == 0 && n + 1 < starts.len() {
            e -= 1;
        }
        if e > s {
            units.push(&data[s..e]);
        }
    }
    units
}

/// True when an access unit starts a new decodable picture (IDR slice), for
/// encoders that do not mark keyframes on their output samples.
pub fn is_keyframe(access_unit: &[u8]) -> bool {
    nal_units(access_unit)
        .iter()
        .any(|unit| unit[0] & 0x1F == 5)
}

/// SPS and PPS of a keyframe as Annex B bytes, which is what the MP4 writer
/// expects in `MF_MT_MPEG_SEQUENCE_HEADER`.
pub fn sequence_header(keyframe: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut sps = false;
    let mut pps = false;
    for unit in nal_units(keyframe) {
        match unit[0] & 0x1F {
            7 if !sps => sps = true,
            8 if !pps => pps = true,
            _ => continue,
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
    }
    (sps && pps).then_some(out)
}

/// Fills audio gaps with silence and drops overlaps so the PCM track stays
/// continuous and in step with the video clock.
#[derive(Default)]
pub struct AudioTimeline {
    /// End of the audio written so far, in ticks.
    next: Option<i64>,
}
impl AudioTimeline {
    pub const FRAME_BYTES: usize = 4; // 16-bit stereo

    pub fn frames_to_ticks(frames: usize) -> i64 {
        frames as i64 * TICKS_PER_SECOND / AUDIO_RATE as i64
    }
    fn ticks_to_frames(ticks: i64) -> usize {
        (ticks.max(0) * AUDIO_RATE as i64 / TICKS_PER_SECOND) as usize
    }

    /// Places a packet that starts at `time`. Returns `(time, pcm)` pieces to store.
    pub fn place(&mut self, time: i64, pcm: &[u8]) -> Vec<(i64, Vec<u8>)> {
        let mut out = Vec::new();
        let frames = pcm.len() / Self::FRAME_BYTES;
        let mut start = time;
        let mut skip = 0usize;
        if let Some(next) = self.next {
            let gap = time - next;
            if gap > TICKS_PER_SECOND / 50 {
                // More than 20 ms missing (nothing was playing): insert silence.
                out.push((
                    next,
                    vec![0u8; Self::ticks_to_frames(gap) * Self::FRAME_BYTES],
                ));
            } else if gap < -(TICKS_PER_SECOND / 50) {
                // Overlap: drop what was already covered.
                skip = Self::ticks_to_frames(-gap).min(frames);
                start = next;
            } else {
                // Small jitter: keep the stream contiguous.
                start = next;
            }
        }
        let kept = &pcm[skip * Self::FRAME_BYTES..frames * Self::FRAME_BYTES];
        if !kept.is_empty() {
            let silence_end = out
                .first()
                .map(|(t, d)| t + Self::frames_to_ticks(d.len() / Self::FRAME_BYTES));
            let at = silence_end.unwrap_or(start);
            out.push((at, kept.to_vec()));
            self.next = Some(at + Self::frames_to_ticks(kept.len() / Self::FRAME_BYTES));
        } else if let Some((t, d)) = out.first() {
            self.next = Some(t + Self::frames_to_ticks(d.len() / Self::FRAME_BYTES));
        }
        out
    }

    /// Emits silence up to `now` when no packets arrive at all.
    pub fn fill_until(&mut self, now: i64) -> Option<(i64, Vec<u8>)> {
        let next = self.next?;
        let gap = now - next;
        if gap < TICKS_PER_SECOND / 10 {
            return None;
        }
        let frames = Self::ticks_to_frames(gap);
        self.next = Some(next + Self::frames_to_ticks(frames));
        Some((next, vec![0u8; frames * Self::FRAME_BYTES]))
    }

    pub fn reset(&mut self) {
        self.next = None;
    }
}

/// Converts interleaved float or 16-bit samples with any channel count and rate
/// to 48 kHz stereo 16-bit, keeping the first two channels.
pub struct Converter {
    rate: u32,
    channels: usize,
    float: bool,
    position: f64,
    last: [f32; 2],
    /// Peak level the limiter is following.
    envelope: f32,
}

/// Highest level the limiter lets through (about -0.5 dBFS).
const LIMIT: f32 = 0.944;
/// How fast the limiter lets go after a peak: about a quarter second.
const RELEASE: f32 = 0.99992;

impl Converter {
    pub fn new(rate: u32, channels: usize, float: bool) -> Self {
        Self {
            rate,
            channels: channels.max(1),
            float,
            position: 0.,
            last: [0.; 2],
            envelope: 0.,
        }
    }

    /// Turns loud passages down smoothly instead of clipping them. Windows
    /// mixes in floating point, so the PC's sound can go past full scale
    /// (several loud sounds at once); cut off flat, that sounds harsh and
    /// distorted.
    fn limit(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let peak = frame[0].abs().max(frame[1].abs());
        self.envelope = peak.max(self.envelope * RELEASE);
        let gain = if self.envelope > LIMIT {
            LIMIT / self.envelope
        } else {
            1.
        };
        [frame[0] * gain, frame[1] * gain]
    }

    fn frame(&self, data: &[u8], index: usize) -> [f32; 2] {
        let sample = |channel: usize| -> f32 {
            let c = channel.min(self.channels - 1);
            if self.float {
                let o = (index * self.channels + c) * 4;
                f32::from_le_bytes(data[o..o + 4].try_into().unwrap())
            } else {
                let o = (index * self.channels + c) * 2;
                i16::from_le_bytes(data[o..o + 2].try_into().unwrap()) as f32 / 32768.
            }
        };
        [sample(0), sample(1)]
    }

    pub fn convert(&mut self, data: &[u8]) -> Vec<u8> {
        let bytes = if self.float { 4 } else { 2 } * self.channels;
        let frames = data.len() / bytes;
        let step = self.rate as f64 / AUDIO_RATE as f64;
        let mut out = Vec::with_capacity((frames as f64 / step) as usize * 4 + 8);
        // `position` is relative to the start of this packet; -1 is `last`.
        while self.position < frames as f64 - 1. {
            let i = self.position.floor();
            let t = (self.position - i) as f32;
            let a = if i < 0. {
                self.last
            } else {
                self.frame(data, i as usize)
            };
            let b = self.frame(data, (i + 1.).max(0.) as usize);
            let mixed = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            for v in self.limit(mixed) {
                let v = v.clamp(-1., 1.);
                out.extend_from_slice(&((v * 32767.) as i16).to_le_bytes());
            }
            self.position += step;
        }
        if frames > 0 {
            self.last = self.frame(data, frames - 1);
            self.position -= frames as f64;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float_stereo(samples: &[f32]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|v| [*v, *v])
            .flat_map(f32::to_le_bytes)
            .collect()
    }
    fn levels(pcm: &[u8]) -> Vec<f32> {
        pcm.chunks_exact(4)
            .map(|f| i16::from_le_bytes([f[0], f[1]]) as f32 / 32767.)
            .collect()
    }

    #[test]
    fn loud_audio_is_limited_not_clipped() {
        let mut c = Converter::new(48_000, 2, true);
        // A sine at twice full scale: clipping would flatten it to ±1.
        let loud: Vec<f32> = (0..4800).map(|i| 2. * (i as f32 * 0.05).sin()).collect();
        let out = levels(&c.convert(&float_stereo(&loud)));
        assert!(out.iter().all(|v| v.abs() <= LIMIT + 0.001));
        // Once settled, the sine is only turned down, its shape kept (a
        // clipped one would be flattened at the top).
        let gain = LIMIT / 2.;
        for (o, l) in out.iter().zip(&loud).skip(480) {
            assert!((o - l * gain).abs() < 0.02, "{o} vs {}", l * gain);
        }
    }

    #[test]
    fn normal_audio_is_untouched() {
        let mut c = Converter::new(48_000, 2, true);
        let quiet: Vec<f32> = (0..4800).map(|i| 0.5 * (i as f32 * 0.05).sin()).collect();
        let out = levels(&c.convert(&float_stereo(&quiet)));
        for (o, q) in out.iter().zip(&quiet) {
            assert!((o - q).abs() < 0.001);
        }
    }

    #[test]
    fn pictures_fit_with_their_shape_kept() {
        assert_eq!(fit((1920, 1080), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(fit((1280, 720), (1920, 1080)), (0, 0, 1920, 1080));
        // 4:3 window in a 16:9 clip: bars left and right.
        assert_eq!(fit((1024, 768), (1920, 1080)), (240, 0, 1440, 1080));
        // Ultrawide in 16:9: bars top and bottom.
        assert_eq!(fit((3440, 1440), (1920, 1080)), (0, 138, 1920, 802));
    }

    fn params() -> VideoParams {
        VideoParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 15_000_000,
        }
    }

    #[test]
    fn sizes_and_choices() {
        assert_eq!(output_size(3840, 2160, 1080), (1920, 1080));
        assert_eq!(output_size(2560, 1080, 1080), (2560, 1080));
        assert_eq!(output_size(3440, 1440, 1080), (2580, 1080));
        assert_eq!(output_size(1366, 767, 1080), (1366, 766));
        assert_eq!(output_size(1920, 1080, 480), (852, 480));
        assert_eq!(output_size(1920, 1080, 720), (1280, 720));
        // Never upscaled past the screen.
        assert_eq!(output_size(1920, 1080, 2160), (1920, 1080));
        assert_eq!(output_size(3840, 2160, 2160), (3840, 2160));
        assert_eq!(bitrate_for(3840, 2160, 60) / 1_000_000, 39);
        assert_eq!(choices_for(5), vec![15, 30, 60, 300]);
        assert_eq!(choices_for(60).len(), 7);
        assert_eq!(save_label(15), "Save last 15 seconds");
        assert_eq!(save_label(300), "Save last 5 minutes");
        assert_eq!(bitrate_for(1920, 1080, 60) / 100_000, 99);
    }

    #[test]
    fn chunk_round_trip() {
        let path = std::env::temp_dir().join(format!("corda-chunk-{}.bin", std::process::id()));
        for target in [Some(path.clone()), None] {
            let in_memory = target.is_none();
            let mut w = ChunkWriter::create(target, params(), 100).unwrap();
            let a = Record {
                kind: Kind::Video,
                time: 100,
                duration: 50,
                key: true,
                data: vec![1, 2, 3],
            };
            let b = Record {
                kind: Kind::Audio,
                time: 120,
                duration: 80,
                key: false,
                data: vec![9; 8],
            };
            w.write(&a).unwrap();
            w.write(&b).unwrap();
            let chunk = w.finish().unwrap();
            assert_eq!(matches!(chunk.storage, Storage::Memory(_)), in_memory);
            assert_eq!((chunk.start, chunk.end), (100, 200));
            let mut r = ChunkReader::open(&chunk.storage).unwrap();
            assert_eq!(r.params, params());
            let first = r.next(false).unwrap();
            assert_eq!(
                (first.kind, first.time, first.key),
                (Kind::Video, 100, true)
            );
            assert!(first.data.is_empty());
            assert_eq!(r.next(true).unwrap(), b);
            assert!(r.next(true).is_none());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn chunk_selection_uses_newest_parameter_run() {
        let other = VideoParams {
            width: 1280,
            ..params()
        };
        let c = |s: i64, p: VideoParams| Chunk {
            storage: Storage::File(PathBuf::new()),
            params: p,
            start: s,
            end: s + 10,
        };
        let chunks = vec![
            c(0, params()),
            c(10, other),
            c(20, params()),
            c(30, params()),
        ];
        let picked = select_chunks(&chunks, 0, 100);
        assert_eq!(
            picked.iter().map(|c| c.start).collect::<Vec<_>>(),
            vec![20, 30]
        );
        assert_eq!(select_chunks(&chunks, 35, 100).len(), 1);
    }

    #[test]
    fn clip_starts_on_a_keyframe() {
        assert_eq!(clip_start(&[0, 20, 40], 30), Some(20));
        assert_eq!(clip_start(&[0, 20, 40], 40), Some(40));
        assert_eq!(clip_start(&[50, 70], 30), Some(50));
        assert_eq!(clip_start(&[], 30), None);
    }

    #[test]
    fn sequence_header_is_extracted() {
        let frame = [
            0, 0, 0, 1, 0x09, 0x10, // AUD
            0, 0, 0, 1, 0x67, 1, 2, 3, // SPS
            0, 0, 1, 0x68, 4, 5, // PPS
            0, 0, 0, 1, 0x65, 9, 9, 9, // IDR slice
        ];
        assert_eq!(nal_units(&frame).len(), 4);
        assert_eq!(
            sequence_header(&frame).unwrap(),
            vec![0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 5]
        );
        assert!(sequence_header(&[0, 0, 1, 0x41, 1]).is_none());
        assert!(is_keyframe(&frame));
        assert!(!is_keyframe(&[0, 0, 0, 1, 0x41, 1, 2]));
    }

    #[test]
    fn audio_gaps_become_silence_and_overlaps_are_dropped() {
        let mut t = AudioTimeline::default();
        let ten_ms = vec![1u8; 480 * 4];
        let tick = |frames: i64| frames * TICKS_PER_SECOND / 48_000;
        let out = t.place(0, &ten_ms);
        assert_eq!(out, vec![(0, ten_ms.clone())]);
        // 1 ms of jitter is absorbed.
        let out = t.place(tick(480) + 10_000, &ten_ms);
        assert_eq!(out[0].0, tick(480));
        // A 100 ms gap is filled with silence.
        let out = t.place(tick(960) + 1_000_000, &ten_ms);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, tick(960));
        assert_eq!(out[0].1.len(), 4800 * 4);
        assert!(out[0].1.iter().all(|b| *b == 0));
        assert_eq!(out[1].0, tick(960) + 1_000_000);
        // A packet that overlaps by 50 ms loses its first 50 ms.
        let next = tick(960) + 1_000_000 + tick(480);
        let hundred_ms = vec![1u8; 4800 * 4];
        let out = t.place(next - 500_000, &hundred_ms);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0, out[0].1.len()), (next, 2400 * 4));
        let next = next + tick(2400);
        // With nothing playing, silence is generated up to "now".
        let end = next;
        let (at, pcm) = t.fill_until(end + TICKS_PER_SECOND).unwrap();
        assert_eq!(at, end);
        assert_eq!(pcm.len(), 48_000 * 4);
        assert!(t.fill_until(end + TICKS_PER_SECOND + 1000).is_none());
    }

    #[test]
    fn converter_keeps_48k_stereo_and_resamples_others() {
        let mut same = Converter::new(48_000, 2, false);
        let input: Vec<u8> = [1000i16, -1000, 2000, -2000, 3000, -3000]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let out = same.convert(&input);
        // The last frame is kept for interpolation with the next packet.
        assert_eq!(out.len(), 2 * 4);
        let total: usize = (0..100).map(|_| same.convert(&input).len()).sum::<usize>() + out.len();
        assert_eq!(total / 4, 303 - 1);

        let mut float51 = Converter::new(44_100, 6, true);
        let packet: Vec<u8> = (0..441 * 6)
            .flat_map(|i| (if i % 6 == 0 { 0.5f32 } else { -0.25 }).to_le_bytes())
            .collect();
        let mut frames = 0;
        for _ in 0..100 {
            let out = float51.convert(&packet);
            frames += out.len() / 4;
            let l = i16::from_le_bytes([out[4], out[5]]);
            let r = i16::from_le_bytes([out[6], out[7]]);
            assert!((l - 16383).abs() < 2 && (r + 8191).abs() < 2);
        }
        // One second of 44.1 kHz becomes one second of 48 kHz.
        assert!((frames as i64 - 48_000).abs() <= 2, "{frames}");
    }
}
