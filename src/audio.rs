//! Playback engine.
//!
//! Decoding goes through Symphonia (pure Rust: MP3, FLAC, WAV, OGG/Vorbis, AAC/M4A, ALAC,
//! AIFF, CAF, MKV/WebM, ADPCM...). Anything Symphonia can't open is handed to `ffmpeg` when it
//! is on PATH (Opus, WMA, APE, WavPack, DSD, AC3, ...). Output and resampling are rodio/cpal.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rodio::cpal::traits::HostTrait;
use rodio::{DeviceTrait, OutputStream, OutputStreamHandle, Sink, Source};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::eq::{Eq, EqProcessor, EqSettings};

/// How many mono samples the visualiser tap keeps around.
const TAP_LEN: usize = 4096;

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "mp2", "mp1", "flac", "wav", "wave", "w64", "ogg", "oga", "opus", "spx", "m4a", "m4b",
    "mp4", "aac", "adts", "alac", "aif", "aiff", "aifc", "caf", "mka", "mkv", "webm", "wv", "ape",
    "wma", "ac3", "eac3", "dts", "mpc", "tta", "dsf", "dff", "amr", "au", "snd", "voc", "3gp",
    "cda",
];

pub fn is_audio_file(p: &Path) -> bool {
    if crate::cue::is_virtual(p) {
        return true;
    }
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn ffmpeg_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        hidden_command("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// A `Command` that doesn't flash a console window on Windows. A copy of `program` sitting
/// next to our own executable wins over PATH, so a portable folder can carry its own ffmpeg.
pub fn hidden_command(program: &str) -> Command {
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join(program).with_extension(std::env::consts::EXE_EXTENSION)))
        .filter(|p| p.is_file());
    #[allow(unused_mut)]
    let mut cmd = match bundled {
        Some(p) => Command::new(p),
        None => Command::new(program),
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Ask ffprobe for a duration, for files only ffmpeg understands.
pub fn ffprobe_duration(path: &Path) -> Option<f64> {
    let out = hidden_command("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

// ---------------------------------------------------------------------------------------------
// Decoder backends

pub(crate) trait Backend: Send {
    fn next_chunk(&mut self) -> Option<Vec<f32>>;

    /// True when the last chunk was filler silence while the source catches up (a CD drive
    /// spinning up). Filler isn't counted as played, so the position and lyrics stay exact.
    fn is_padding(&self) -> bool {
        false
    }
}

struct SymphoniaBackend {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    channels: u16,
    sample_buf: Option<(u64, SampleBuffer<f32>)>,
}

impl SymphoniaBackend {
    /// Opens the file, seeks to `start` and decodes up to the first chunk so channel count and
    /// rate are known. Also returns the position playback really starts at.
    fn open(path: &Path, start: f64) -> Result<(Self, Vec<f32>, u16, u32, f64), String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions { enable_gapless: true, ..Default::default() },
                &MetadataOptions::default(),
            )
            .map_err(|e| e.to_string())?;
        let mut format = probed.format;
        let (track_id, params) = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .map(|t| (t.id, t.codec_params.clone()))
            .ok_or("no audio track")?;
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| e.to_string())?;

        // Where the reader actually landed. Seeks usually land a little before the target (on
        // a packet boundary); not every format can seek at all, and then it's the start.
        let mut landed = 0.0;
        if start > 0.0 {
            let to = SeekTo::Time { time: Time::from(start), track_id: Some(track_id) };
            if let Ok(seeked) = format.seek(SeekMode::Accurate, to) {
                landed = params
                    .time_base
                    .map(|tb| {
                        let t = tb.calc_time(seeked.actual_ts);
                        t.seconds as f64 + t.frac
                    })
                    .unwrap_or(start);
            }
        }

        let mut backend =
            SymphoniaBackend { format, decoder, track_id, channels: 0, sample_buf: None };
        backend.decoder.reset();
        let (mut first, channels, rate) = backend.decode_next().ok_or("no decodable audio")?;
        backend.channels = channels;

        // Decode and drop the audio between the landing point and the target, so playback
        // (and synced lyrics) start exactly where asked. Capped so a bad index can't stall us.
        let gap = (start - landed).clamp(0.0, 30.0);
        // rounded, so CUE tracks split at the exact sample and join up gaplessly
        let mut skip = (gap * rate as f64).round() as usize * channels.max(1) as usize;
        while skip > 0 {
            if skip < first.len() {
                first.drain(..skip);
                skip = 0;
            } else {
                skip -= first.len();
                match backend.next_chunk() {
                    Some(chunk) => first = chunk,
                    None => {
                        first = Vec::new(); // target is past the end
                        break;
                    }
                }
            }
        }
        Ok((backend, first, channels, rate, landed + gap))
    }

    fn decode_next(&mut self) -> Option<(Vec<f32>, u16, u32)> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(_) => return None, // end of stream or unrecoverable I/O
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let frames = decoded.capacity() as u64;
                    if frames == 0 {
                        continue;
                    }
                    let needs_new = match &self.sample_buf {
                        Some((cap, _)) => *cap < frames,
                        None => true,
                    };
                    if needs_new {
                        self.sample_buf = Some((frames, SampleBuffer::new(frames, spec)));
                    }
                    let (_, sb) = self.sample_buf.as_mut().unwrap();
                    sb.copy_interleaved_ref(decoded);
                    if sb.samples().is_empty() {
                        continue;
                    }
                    return Some((sb.samples().to_vec(), spec.channels.count() as u16, spec.rate));
                }
                Err(SymError::DecodeError(_)) => continue, // skip corrupt packet
                Err(_) => return None,
            }
        }
    }
}

impl Backend for SymphoniaBackend {
    fn next_chunk(&mut self) -> Option<Vec<f32>> {
        let (samples, ch, _) = self.decode_next()?;
        Some(remix(samples, ch, self.channels))
    }
}

/// Some streams change channel count mid-way; rodio needs it constant.
fn remix(samples: Vec<f32>, from: u16, to: u16) -> Vec<f32> {
    if from == to || from == 0 {
        return samples;
    }
    let (from, to) = (from as usize, to as usize);
    let mut out = Vec::with_capacity(samples.len() / from * to);
    for frame in samples.chunks(from) {
        for c in 0..to {
            out.push(frame[c.min(frame.len() - 1)]);
        }
    }
    out
}

const FFMPEG_RATE: u32 = 48_000;

struct FfmpegBackend {
    child: Child,
    leftover: Vec<u8>,
}

impl FfmpegBackend {
    fn open(path: &Path, start: f64) -> Result<Self, String> {
        let child = hidden_command("ffmpeg")
            .args(["-nostdin", "-v", "error", "-ss", &format!("{start:.3}"), "-i"])
            .arg(path)
            .args(["-vn", "-f", "f32le", "-ac", "2", "-ar", &FFMPEG_RATE.to_string(), "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        Ok(FfmpegBackend { child, leftover: Vec::new() })
    }
}

impl Backend for FfmpegBackend {
    fn next_chunk(&mut self) -> Option<Vec<f32>> {
        let stdout = self.child.stdout.as_mut()?;
        let mut buf = vec![0u8; 16 * 1024];
        let n = stdout.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        self.leftover.extend_from_slice(&buf[..n]);
        let usable = self.leftover.len() / 4 * 4;
        let samples = self.leftover[..usable]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        self.leftover.drain(..usable);
        Some(samples)
    }
}

impl Drop for FfmpegBackend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Opened = (Box<dyn Backend>, Vec<f32>, u16, u32, bool, f64);

/// Symphonia first; ffmpeg for whatever it can't handle. Returns (backend, first decoded chunk,
/// channels, sample rate, via ffmpeg, position playback actually starts at).
pub(crate) fn open_backend(path: &Path, start: f64) -> Result<Opened, String> {
    // A track of a CUE sheet: a stretch of the album's file.
    if crate::cue::is_virtual(path) {
        let (sheet, i) = crate::cue::resolve(path).ok_or_else(|| format!("Can't read the CUE sheet for {}", path.display()))?;
        let t = &sheet.tracks[i];
        let (inner, mut first, channels, rate, ffmpeg, pos) = open_backend(&t.file, t.start + start.max(0.0))?;
        let frame = |secs: f64| (secs * rate as f64).round() as u64;
        let left = t.end.map(|end| frame(end).saturating_sub(frame(pos)) * channels.max(1) as u64);
        let mut backend = CueBackend { inner, left };
        backend.limit(&mut first);
        return Ok((Box::new(backend), first, channels, rate, ffmpeg, (pos - t.start).max(0.0)));
    }
    // Audio CD tracks are read straight from the drive.
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cda")) {
        let (b, first, pos) = crate::cdda::open(path, start)?;
        return Ok((Box::new(b), first, 2, 44_100, false, pos));
    }
    match SymphoniaBackend::open(path, start) {
        Ok((b, first, ch, rate, pos)) => Ok((Box::new(b), first, ch, rate, false, pos)),
        Err(sym_err) => {
            if !ffmpeg_available() {
                return Err(format!(
                    "Can't decode {} ({sym_err}). Install ffmpeg for more formats.",
                    path.display()
                ));
            }
            let b = FfmpegBackend::open(path, start)?;
            Ok((Box::new(b), Vec::new(), 2, FFMPEG_RATE, true, start.max(0.0)))
        }
    }
}

/// Stops another backend where a CUE track ends.
struct CueBackend {
    inner: Box<dyn Backend>,
    /// Samples left until the next track; None = play to the end of the file.
    left: Option<u64>,
}

impl CueBackend {
    fn limit(&mut self, chunk: &mut Vec<f32>) {
        if let Some(left) = &mut self.left {
            chunk.truncate((*left).min(chunk.len() as u64) as usize);
            *left -= chunk.len() as u64;
        }
    }
}

impl Backend for CueBackend {
    fn next_chunk(&mut self) -> Option<Vec<f32>> {
        if self.left == Some(0) {
            return None;
        }
        let mut chunk = self.inner.next_chunk()?;
        self.limit(&mut chunk);
        Some(chunk)
    }

    fn is_padding(&self) -> bool {
        self.inner.is_padding()
    }
}

// ---------------------------------------------------------------------------------------------
// rodio source

/// Per-track playback state shared between the audio thread and the UI.
struct TrackState {
    frames_played: AtomicU64,
    sample_rate: AtomicU32,
    finished: AtomicBool,
    /// ReplayGain for this track, as a linear factor (f32 bits); changeable while playing.
    gain: AtomicU32,
}

impl TrackState {
    fn new(rate: u32, gain_db: f32) -> Arc<TrackState> {
        Arc::new(TrackState {
            frames_played: AtomicU64::new(0),
            sample_rate: AtomicU32::new(rate),
            finished: AtomicBool::new(false),
            gain: AtomicU32::new(db_to_linear(gain_db).to_bits()),
        })
    }

    fn set_gain(&self, gain_db: f32) {
        self.gain.store(db_to_linear(gain_db).to_bits(), Ordering::Relaxed);
    }
}

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Scales a chunk by the track's gain; boosts are clamped so they can't wrap around.
fn apply_gain(buf: &mut [f32], state: &TrackState) {
    let g = f32::from_bits(state.gain.load(Ordering::Relaxed));
    if (g - 1.0).abs() < 1e-6 {
        return;
    }
    for s in buf {
        *s = if g > 1.0 { (*s * g).clamp(-1.0, 1.0) } else { *s * g };
    }
}

/// The next track, already queued behind the current one on the same stream so the hand-over
/// happens inside the audio thread with no gap.
struct Queued {
    path: PathBuf,
    state: Arc<TrackState>,
    /// Set to drop the queued track if the plan changes; it then plays nothing.
    cancel: Arc<AtomicBool>,
    info: StreamInfo,
    gain_db: f32,
}

struct StreamSource {
    backend: Box<dyn Backend>,
    buf: Vec<f32>,
    idx: usize,
    channels: u16,
    rate: u32,
    state: Arc<TrackState>,
    cancel: Arc<AtomicBool>,
    eq: EqProcessor,
    /// The current chunk is filler silence (see `Backend::is_padding`).
    padding: bool,
    tap: Arc<Mutex<VecDeque<f32>>>,
    tap_pending: Vec<f32>,
    frame_acc: f32,
    frame_pos: u16,
}

impl Iterator for StreamSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.cancel.load(Ordering::Relaxed) {
            self.state.finished.store(true, Ordering::Release);
            return None;
        }
        while self.idx >= self.buf.len() {
            match self.backend.next_chunk() {
                Some(mut chunk) => {
                    self.padding = self.backend.is_padding();
                    apply_gain(&mut chunk, &self.state);
                    self.eq.process(&mut chunk);
                    self.buf = chunk;
                    self.idx = 0;
                }
                None => {
                    self.state.finished.store(true, Ordering::Release);
                    return None;
                }
            }
        }
        let s = self.buf[self.idx];
        self.idx += 1;
        if self.padding {
            return Some(s); // filler: not part of the track, so not counted
        }

        self.frame_acc += s;
        self.frame_pos += 1;
        if self.frame_pos == self.channels {
            self.tap_pending.push(self.frame_acc / self.channels as f32);
            self.frame_acc = 0.0;
            self.frame_pos = 0;
            self.state.frames_played.fetch_add(1, Ordering::Relaxed);
            if self.tap_pending.len() >= 256 {
                if let Ok(mut tap) = self.tap.lock() {
                    tap.extend(self.tap_pending.drain(..));
                    let excess = tap.len().saturating_sub(TAP_LEN);
                    tap.drain(..excess);
                }
                self.tap_pending.clear();
            }
        }
        Some(s)
    }
}

impl Source for StreamSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Output devices

/// Names of the playback devices currently available.
pub fn output_devices() -> Vec<String> {
    rodio::cpal::default_host()
        .output_devices()
        .map(|devices| devices.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

/// Name of the system's default playback device.
pub fn default_output_name() -> Option<String> {
    rodio::cpal::default_host().default_output_device()?.name().ok()
}

/// Opens a device by name, or the system default for `None`.
fn open_output(name: Option<&str>) -> Result<(OutputStream, OutputStreamHandle, String), String> {
    let host = rodio::cpal::default_host();
    let device = match name {
        Some(n) => host
            .output_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().is_ok_and(|x| x == n))
            .ok_or_else(|| format!("\"{n}\" isn't connected"))?,
        None => host.default_output_device().ok_or("no audio output device")?,
    };
    let device_name = device.name().unwrap_or_default();
    let (stream, handle) = OutputStream::try_from_device(&device).map_err(|e| format!("can't open {device_name}: {e}"))?;
    Ok((stream, handle, device_name))
}

// ---------------------------------------------------------------------------------------------
// Player

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamInfo {
    pub channels: u16,
    pub sample_rate: u32,
    pub via_ffmpeg: bool,
}

pub struct Player {
    // Field order matters: the sink must drop before the stream.
    sink: Option<Sink>,
    handle: Option<OutputStreamHandle>,
    _stream: Option<OutputStream>,
    state: Arc<TrackState>,
    tap: Arc<Mutex<VecDeque<f32>>>,
    eq: Arc<Eq>,
    next: Option<Queued>,
    /// ReplayGain of the current track, kept so a seek (which reloads) keeps it.
    gain_db: f32,
    /// Bumped on every load (including seeks), so the app can tell its preload went stale.
    generation: u64,
    current: Option<PathBuf>,
    offset: f64,
    volume: f32,
    paused: bool,
    pub info: StreamInfo,
    pub last_error: Option<String>,
    /// Name of the playback device in use.
    device: Option<String>,
}

impl Player {
    /// Opens `device` (by name), falling back to the system default if it isn't available.
    pub fn new(device: Option<&str>) -> Self {
        let (opened, mut err) = match open_output(device) {
            Ok(o) => (Some(o), None),
            Err(e) if device.is_some() => (open_output(None).ok(), Some(format!("{e}; using the system default"))),
            Err(e) => (None, Some(format!("No audio output device: {e}"))),
        };
        if opened.is_none() && err.is_none() {
            err = Some("No audio output device".into());
        }
        let (stream, handle, device_name) = match opened {
            Some((s, h, n)) => (Some(s), Some(h), Some(n)),
            None => (None, None, None),
        };
        Player {
            sink: None,
            handle,
            _stream: stream,
            state: TrackState::new(44_100, 0.0),
            tap: Arc::new(Mutex::new(VecDeque::with_capacity(TAP_LEN))),
            eq: Eq::new(),
            next: None,
            gain_db: 0.0,
            generation: 0,
            current: None,
            offset: 0.0,
            volume: 0.05,
            paused: false,
            info: StreamInfo::default(),
            last_error: err,
            device: device_name,
        }
    }

    pub fn device_name(&self) -> Option<&str> {
        self.device.as_deref()
    }

    /// Moves playback to another device (`None` = system default). The playing track carries
    /// on from the same spot, paused or not. On failure nothing changes.
    pub fn set_output(&mut self, device: Option<&str>) -> Result<(), String> {
        let (stream, handle, name) = open_output(device)?;
        let resume = self.current.clone().map(|path| (path, self.position(), self.paused, self.gain_db));
        self.stop(); // the old sink goes before its stream
        self.handle = Some(handle);
        self._stream = Some(stream);
        self.device = Some(name);
        if let Some((path, pos, paused, gain)) = resume {
            self.load(&path, pos, paused, gain)?;
        }
        Ok(())
    }

    pub fn load(&mut self, path: &Path, start: f64, paused: bool, gain_db: f32) -> Result<(), String> {
        self.stop();
        let handle = self.handle.as_ref().ok_or("no audio output device")?;

        let (backend, first, channels, rate, via_ffmpeg, position) = open_backend(path, start)?;

        let state = TrackState::new(rate, gain_db);
        let source = self.source(backend, first, channels, rate, state.clone(), Arc::new(AtomicBool::new(false)));

        let sink = Sink::try_new(handle).map_err(|e| e.to_string())?;
        sink.set_volume(self.volume);
        if paused {
            sink.pause();
        }
        sink.append(source);
        self.generation += 1;

        self.sink = Some(sink);
        self.state = state;
        self.current = Some(path.to_path_buf());
        self.offset = position;
        self.paused = paused;
        self.info = StreamInfo { channels, sample_rate: rate, via_ffmpeg };
        self.gain_db = gain_db;
        self.last_error = None;
        Ok(())
    }

    fn source(
        &self,
        backend: Box<dyn Backend>,
        mut first: Vec<f32>,
        channels: u16,
        rate: u32,
        state: Arc<TrackState>,
        cancel: Arc<AtomicBool>,
    ) -> StreamSource {
        apply_gain(&mut first, &state);
        let mut eq = EqProcessor::new(self.eq.clone(), rate, channels);
        eq.process(&mut first);
        StreamSource {
            backend,
            buf: first,
            idx: 0,
            channels: channels.max(1),
            rate,
            state,
            cancel,
            eq,
            padding: false,
            tap: self.tap.clone(),
            tap_pending: Vec::with_capacity(256),
            frame_acc: 0.0,
            frame_pos: 0,
        }
    }

    /// Queues `path` to start the instant the current track ends (gapless). Returns false when
    /// it can't be spliced in seamlessly (a different sample rate or channel count), in which
    /// case the app starts it the ordinary way.
    pub fn preload(&mut self, path: &Path, gain_db: f32) -> Result<bool, String> {
        self.cancel_preload();
        let Some(sink) = &self.sink else { return Ok(false) };
        let (backend, first, channels, rate, via_ffmpeg, _) = open_backend(path, 0.0)?;
        if channels != self.info.channels || rate != self.info.sample_rate {
            return Ok(false);
        }
        let state = TrackState::new(rate, gain_db);
        let cancel = Arc::new(AtomicBool::new(false));
        sink.append(self.source(backend, first, channels, rate, state.clone(), cancel.clone()));
        self.next = Some(Queued {
            path: path.to_path_buf(),
            state,
            cancel,
            info: StreamInfo { channels, sample_rate: rate, via_ffmpeg },
            gain_db,
        });
        Ok(true)
    }

    pub fn cancel_preload(&mut self) {
        if let Some(q) = self.next.take() {
            q.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn has_preload(&self) -> bool {
        self.next.is_some()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Once the queued track has taken over, makes it the current one and returns its path.
    pub fn poll_transition(&mut self) -> Option<PathBuf> {
        let started = self.next.as_ref().is_some_and(|q| {
            self.state.finished.load(Ordering::Acquire) && q.state.frames_played.load(Ordering::Relaxed) > 0
        });
        if !started {
            return None;
        }
        let q = self.next.take()?;
        self.state = q.state;
        self.current = Some(q.path.clone());
        self.offset = 0.0;
        self.info = q.info;
        self.gain_db = q.gain_db;
        Some(q.path)
    }

    pub fn stop(&mut self) {
        self.next = None; // the sink (and anything queued on it) goes with it
        if let Some(sink) = self.sink.take() {
            sink.stop();
        }
        self.current = None;
        self.offset = 0.0;
        self.paused = false;
        if let Ok(mut t) = self.tap.lock() {
            t.clear();
        }
    }

    pub fn seek(&mut self, to: f64) {
        if let Some(path) = self.current.clone() {
            if let Err(e) = self.load(&path, to.max(0.0), self.paused, self.gain_db) {
                self.last_error = Some(e);
            }
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if let Some(sink) = &self.sink {
            if paused {
                sink.pause()
            } else {
                sink.play()
            }
            self.paused = paused;
        }
    }

    /// ReplayGain for the playing track (applies within one chunk).
    pub fn set_gain(&mut self, gain_db: f32) {
        self.gain_db = gain_db;
        self.state.set_gain(gain_db);
    }

    /// ReplayGain for the queued next track, e.g. once its tags have been read.
    pub fn set_preload_gain(&mut self, gain_db: f32) {
        if let Some(q) = &mut self.next {
            q.gain_db = gain_db;
            q.state.set_gain(gain_db);
        }
    }

    /// Headphone correction to apply (None = off); takes effect within one chunk.
    pub fn set_correction(&self, correction: Option<&crate::eq::Correction>) {
        self.eq.set_correction(correction);
    }

    pub fn set_crossfeed(&self, c: crate::eq::Crossfeed) {
        self.eq.set_crossfeed(c);
    }

    /// Applies to the playing track within one chunk, and to every track after it.
    pub fn set_eq(&self, settings: &EqSettings) {
        self.eq.set(settings);
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        if let Some(sink) = &self.sink {
            sink.set_volume(self.volume);
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn is_loaded(&self) -> bool {
        self.sink.is_some()
    }

    pub fn is_playing(&self) -> bool {
        self.sink.is_some() && !self.paused
    }

    pub fn is_paused(&self) -> bool {
        self.sink.is_some() && self.paused
    }

    /// True once the decoder ran dry and the output drained everything it was given.
    pub fn track_finished(&self) -> bool {
        match &self.sink {
            Some(sink) => self.state.finished.load(Ordering::Acquire) && sink.empty(),
            None => false,
        }
    }

    pub fn position(&self) -> f64 {
        if self.sink.is_none() {
            return 0.0;
        }
        let frames = self.state.frames_played.load(Ordering::Relaxed) as f64;
        let rate = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        self.offset + frames / rate
    }

    /// The most recent mono samples heard, for visualisers.
    pub fn recent_samples(&self, n: usize) -> Vec<f32> {
        let tap = match self.tap.lock() {
            Ok(t) => t,
            Err(_) => return Vec::new(),
        };
        let skip = tap.len().saturating_sub(n);
        tap.iter().skip(skip).copied().collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Spectrum

/// In-place radix-2 FFT. `re.len()` must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
        }
        len <<= 1;
    }
}

/// Log-spaced band levels in 0..=1 from the latest 1024 samples.
pub fn spectrum(samples: &[f32], bands: usize, sample_rate: u32) -> Vec<f32> {
    spectrum_n(samples, bands, sample_rate, 1024)
}

/// Like `spectrum`, over the latest `n` samples (`n` a power of two).
pub fn spectrum_n(samples: &[f32], bands: usize, sample_rate: u32, n: usize) -> Vec<f32> {
    if samples.len() < n || bands == 0 {
        return vec![0.0; bands];
    }
    let src = &samples[samples.len() - n..];
    let mut re: Vec<f32> = src
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
            s * w
        })
        .collect();
    let mut im = vec![0.0; n];
    fft(&mut re, &mut im);

    let bin_hz = sample_rate as f32 / n as f32;
    let (lo, hi) = (50.0f32, 16_000.0f32.min(sample_rate as f32 / 2.0));
    (0..bands)
        .map(|b| {
            let f0 = lo * (hi / lo).powf(b as f32 / bands as f32);
            let f1 = lo * (hi / lo).powf((b + 1) as f32 / bands as f32);
            let mag = |i: usize| (re[i] * re[i] + im[i] * im[i]).sqrt();
            let peak = if (f1 - f0) < bin_hz {
                // Narrower than one FFT bin (the low end): interpolate at the band's centre,
                // or neighbouring bands would all read the same bin and show as flat steps.
                let c = ((f0 * f1).sqrt() / bin_hz).clamp(1.0, (n / 2 - 2) as f32);
                let (i, t) = (c.floor() as usize, c.fract());
                mag(i) * (1.0 - t) + mag(i + 1) * t
            } else {
                let i0 = ((f0 / bin_hz) as usize).clamp(1, n / 2 - 1);
                let i1 = ((f1 / bin_hz) as usize).clamp(i0 + 1, n / 2);
                (i0..i1).map(mag).fold(0.0f32, f32::max)
            };
            // ~60 dB range mapped to 0..1, with a gentle tilt so highs aren't always flat.
            let db = 20.0 * (peak / (n as f32 / 4.0) + 1e-9).log10() + 4.0 * b as f32 / bands as f32 * 3.0;
            ((db + 60.0) / 60.0).clamp(0.0, 1.0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectrum_finds_a_tone() {
        let rate = 44_100;
        let tone: Vec<f32> = (0..2048).map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / rate as f32).sin()).collect();
        let bands = spectrum(&tone, 16, rate);
        let loudest = bands.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        // 1 kHz sits around the middle of a 50 Hz..16 kHz log scale
        assert!((6..=10).contains(&loudest), "loudest band {loudest}: {bands:?}");
    }

    #[test]
    fn remix_mono_to_stereo() {
        assert_eq!(remix(vec![0.1, 0.2], 1, 2), vec![0.1, 0.1, 0.2, 0.2]);
    }

    /// Decodes a second of every audio file in $JAMP_TEST_MUSIC: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn decodes_every_file_in_test_dir() {
        let dir = std::env::var("JAMP_TEST_MUSIC").expect("set JAMP_TEST_MUSIC");
        let mut n = 0;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let path = e.path();
            if !is_audio_file(&path) {
                continue;
            }
            let (mut b, first, ch, rate, ff, pos) = open_backend(&path, 30.0).unwrap_or_else(|e| panic!("{e}"));
            assert!((pos - 30.0).abs() < 0.05, "{}: started at {pos} instead of 30 s", path.display());
            let mut got = first.len();
            while got < (rate as usize) * ch as usize {
                got += b.next_chunk().expect("stream ended early").len();
            }
            println!("{}: {ch} ch @ {rate} Hz{}", path.display(), if ff { " (ffmpeg)" } else { "" });
            n += 1;
        }
        assert!(n > 0);
    }
}



#[cfg(test)]
mod gain_tests {
    use super::*;

    #[test]
    fn track_gain_scales_the_stream() {
        // a 1 s, 1 kHz, half-scale 16-bit WAV written by hand
        let rate = 44_100u32;
        let samples: Vec<i16> = (0..rate).map(|i| ((i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / rate as f32).sin() * 16384.0) as i16).collect();
        let mut wav = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        for (tag, v) in [(b"RIFF", 36 + data_len)] {
            wav.extend_from_slice(tag);
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let path = std::env::temp_dir().join(format!("jamp-gain-{}.wav", std::process::id()));
        std::fs::write(&path, wav).unwrap();

        let rms = |gain_db: f32| {
            let player = Player::new(None);
            let (backend, first, ch, rate, _, _) = open_backend(&path, 0.0).unwrap();
            let src = player.source(backend, first, ch, rate, TrackState::new(rate, gain_db), Arc::new(AtomicBool::new(false)));
            let out: Vec<f32> = src.collect();
            10.0 * (out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32).log10()
        };
        let base = rms(0.0);
        let cut = rms(-6.0) - base;
        let boost = rms(3.0) - base;
        let _ = std::fs::remove_file(&path);
        assert!((cut + 6.0).abs() < 0.05, "-6 dB gain changed level by {cut:.2} dB");
        assert!((boost - 3.0).abs() < 0.05, "+3 dB gain changed level by {boost:.2} dB");
    }
}


#[cfg(test)]
mod cd_clock_tests {
    use super::*;
    use crate::cdda::{start_reader, SectorSource};

    /// A drive that takes 300 ms to answer its first read, then returns full-scale audio.
    struct SpinningUp(bool);

    impl SectorSource for SpinningUp {
        fn read(&mut self, _lba: u32, _count: u32, out: &mut [u8]) -> std::io::Result<()> {
            if !self.0 {
                std::thread::sleep(std::time::Duration::from_millis(300));
                self.0 = true;
            }
            for pair in out.chunks_exact_mut(2) {
                pair.copy_from_slice(&i16::MAX.to_le_bytes());
            }
            Ok(())
        }
    }

    #[test]
    fn spin_up_silence_does_not_move_the_clock() {
        let player = Player::new(None);
        let state = TrackState::new(44_100, 0.0);
        let backend = Box::new(start_reader(SpinningUp(false), 0, 40));
        let mut src = player.source(backend, Vec::new(), 2, 44_100, state.clone(), Arc::new(AtomicBool::new(false)));
        // Pull audio while the drive is still spinning up: silence, and no time passes.
        let early: Vec<f32> = (&mut src).take(20_000).collect();
        assert!(early.iter().all(|s| *s == 0.0));
        assert_eq!(state.frames_played.load(Ordering::Relaxed), 0, "filler must not count as played");
        // Once the drive answers, real audio flows and the clock runs.
        std::thread::sleep(std::time::Duration::from_millis(500));
        let mut heard = 0;
        for s in (&mut src).take(200_000) {
            if s != 0.0 {
                heard += 1;
            }
        }
        assert!(heard > 0, "real audio after the spin-up");
        assert!(state.frames_played.load(Ordering::Relaxed) > 0);
    }
}

#[cfg(test)]
mod spectrum_detail_tests {
    use super::*;

    #[test]
    fn low_bands_are_not_flat_steps() {
        // 60 Hz + 110 Hz bass tones: in a 96-band view the low bands must vary, not repeat
        let rate = 44_100;
        let s: Vec<f32> = (0..4096)
            .map(|i| {
                let t = i as f32 / rate as f32;
                0.4 * (2.0 * std::f32::consts::PI * 60.0 * t).sin() + 0.4 * (2.0 * std::f32::consts::PI * 110.0 * t).sin()
            })
            .collect();
        let bands = spectrum_n(&s, 96, rate, 2048);
        let low = &bands[..12];
        let mut distinct: Vec<f32> = low.to_vec();
        distinct.dedup();
        assert!(distinct.len() >= 10, "low bands collapsed into steps: {low:?}");
    }
}
