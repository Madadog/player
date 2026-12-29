//! Recording from audio inputs. Every channel of a device is kept, so each
//! track can take the channels it is set to. What comes in is written to a
//! file as it arrives, so a long take needs little memory, and one cut
//! short (a flat battery, a phone closing the app) can be recovered.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};

use crate::project::{wav_header, WAV_HEADER};

/// Which channels of its input device a track records.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Channels {
    /// A pair, starting at this channel (counted from 0).
    Stereo(u16),
    /// One channel, put on both sides.
    Mono(u16),
}

impl Default for Channels {
    fn default() -> Self {
        Channels::Stereo(0)
    }
}

impl Channels {
    pub fn label(self) -> String {
        match self {
            Channels::Stereo(first) => format!("{} + {} (stereo)", first + 1, first + 2),
            Channels::Mono(channel) => format!("{} (mono)", channel + 1),
        }
    }

    /// The choices a device with this many channels gives.
    pub fn choices(channels: u16) -> Vec<Channels> {
        (0..channels / 2).map(|pair| Channels::Stereo(pair * 2)).chain((0..channels).map(Channels::Mono)).collect()
    }

    /// Whether a device with this many channels has these.
    pub fn fits(self, channels: u16) -> bool {
        match self {
            Channels::Stereo(first) => first + 1 < channels,
            Channels::Mono(channel) => channel < channels,
        }
    }
}

/// An input device as offered in the list.
#[derive(Clone, PartialEq, Debug)]
pub struct Input {
    pub name: String,
    pub channels: u16,
    pub default: bool,
}

/// The input devices there are. (Asking can take a moment.)
pub fn inputs() -> Vec<Input> {
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| name(&d));
    let Ok(devices) = host.input_devices() else { return Vec::new() };
    devices
        .filter_map(|device| {
            let name = name(&device)?;
            let channels = device.default_input_config().ok()?.channels();
            Some(Input { default: Some(&name) == default.as_ref(), name, channels })
        })
        .collect()
}

fn name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_owned())
}

/// What a device recorded: every channel, interleaved.
pub struct Take {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

impl Take {
    /// The chosen channels as interleaved stereo. Channels the device
    /// turned out not to have fall back to its first ones.
    pub fn stereo(&self, channels: Channels) -> Vec<f32> {
        let n = self.channels.max(1) as usize;
        let (left, right) = match channels {
            Channels::Stereo(first) if (first as usize + 1) < n => (first as usize, first as usize + 1),
            Channels::Mono(channel) if (channel as usize) < n => (channel as usize, channel as usize),
            Channels::Stereo(_) => (0, 1 % n),
            Channels::Mono(_) => (0, 0),
        };
        self.samples.chunks_exact(n).flat_map(|frame| [frame[left], frame[right]]).collect()
    }

    /// Read back a file written while recording. Its header may be behind
    /// if the recording was cut short, so the length is the file's own.
    pub fn read(path: &Path) -> Result<Take, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("Cannot read the recording: {e}"))?;
        let header = bytes.get(..WAV_HEADER).filter(|h| h.starts_with(b"RIFF") && &h[50..54] == b"data").ok_or("The recording's file is damaged")?;
        let channels = u16::from_le_bytes([header[22], header[23]]).max(1);
        let sample_rate = u32::from_le_bytes([header[24], header[25], header[26], header[27]]);
        let samples = bytes[WAV_HEADER..].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        Ok(Take { sample_rate, channels, samples })
    }
}

/// The file names of recordings in progress: `recording-N.wav`.
pub const PREFIX: &str = "recording";

/// Recordings in a project's media folder that were never made into
/// takes, because the program was stopped while making them.
pub fn abandoned(project: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(crate::project::media_dir(project)) else { return Vec::new() };
    let ours = |p: &PathBuf| {
        p.extension().is_some_and(|e| e == "wav") && p.file_stem().is_some_and(|s| s.to_string_lossy().starts_with("recording-"))
    };
    let mut found: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(ours).collect();
    found.sort();
    found
}

/// Peaks kept of a recording in progress, a second.
pub const PEAKS_PER_SECOND: usize = 100;

/// When a stream of audio began, worked out from its callbacks. Each says
/// when some later part of the stream was heard, more or less: they come
/// early and late, and the delays devices report jump about, so the middle
/// one of the first many is taken. (Going on for longer would let the
/// difference between the device's clock and the computer's add up.)
#[derive(Clone, Copy)]
pub struct Beginning {
    estimates: [Option<Instant>; 64],
    count: usize,
}

impl Default for Beginning {
    fn default() -> Self {
        Beginning { estimates: [None; 64], count: 0 }
    }
}

impl Beginning {
    /// The audio `after` seconds into the stream was at `at`.
    pub fn add(&mut self, at: Instant, after: f64) {
        if self.count == self.estimates.len() || after > 3.0 {
            return;
        }
        if let Some(estimate) = at.checked_sub(Duration::from_secs_f64(after)) {
            self.estimates[self.count] = Some(estimate);
            self.count += 1;
        }
    }

    pub fn get(&self) -> Option<Instant> {
        let mut known: Vec<Instant> = self.estimates.iter().flatten().copied().collect();
        known.sort();
        known.get(known.len().saturating_sub(1) / 2).copied()
    }
}

/// What the input's callback, the thread writing the file and the
/// interface share.
struct Shared {
    /// Samples not yet written.
    pending: Mutex<Vec<f32>>,
    frames: AtomicU64,
    /// Estimates of when the first frame reached the microphone.
    began: Mutex<Beginning>,
    /// The loudest sample in each hundredth of a second, for drawing.
    peaks: Mutex<Vec<f32>>,
    /// The loudest sample since last asked, for the meter (as bits).
    level: Mutex<f32>,
    stop: AtomicBool,
    /// The device has gone.
    failed: AtomicBool,
}

impl Shared {
    fn new() -> Arc<Shared> {
        Arc::new(Shared {
            pending: Mutex::new(Vec::with_capacity(1 << 17)),
            frames: AtomicU64::new(0),
            began: Mutex::new(Beginning::default()),
            peaks: Mutex::new(Vec::with_capacity(1 << 14)),
            level: Mutex::new(0.0),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        })
    }

    /// Take in some interleaved samples, the first of them captured at `at`.
    fn take_in(&self, samples: impl ExactSizeIterator<Item = f32>, at: Instant, channels: usize, sample_rate: u32, keep: bool) {
        let count = samples.len() / channels;
        let before = self.frames.fetch_add(count as u64, Ordering::Relaxed);
        let per_peak = (sample_rate as usize / PEAKS_PER_SECOND).max(1) as u64;
        let mut peaks = self.peaks.lock().unwrap();
        let mut pending = self.pending.lock().unwrap();
        let mut loudest = 0.0f32;
        for (i, sample) in samples.enumerate() {
            let size = sample.abs();
            loudest = loudest.max(size);
            if keep {
                pending.push(sample);
                let slot = ((before + (i / channels) as u64) / per_peak) as usize;
                if slot >= peaks.len() {
                    peaks.resize(slot + 1, 0.0);
                }
                peaks[slot] = peaks[slot].max(size);
            }
        }
        drop((peaks, pending));
        let mut level = self.level.lock().unwrap();
        *level = level.max(loudest);
        self.began.lock().unwrap().add(at, before as f64 / sample_rate as f64);
    }
}

/// A recording in progress. Dropping it stops the input.
pub struct Recorder {
    stream: Option<cpal::Stream>,
    shared: Arc<Shared>,
    writer: Option<std::thread::JoinHandle<Result<(), String>>>,
    file: PathBuf,
    sample_rate: u32,
    channels: u16,
}

/// A finished recording, still in the file it was written to. The file is
/// deleted once nothing needs it, unless `keep` was called.
pub struct Raw {
    path: PathBuf,
    pub began: Option<Instant>,
    pub seconds: f64,
    keep: AtomicBool,
}

impl Raw {
    /// A recording found on disk, left there by an earlier run.
    pub fn existing(path: &Path) -> Raw {
        Raw { path: path.to_path_buf(), began: None, seconds: 0.0, keep: AtomicBool::new(false) }
    }

    pub fn read(&self) -> Result<Take, String> {
        Take::read(&self.path)
    }

    /// Leave the file where it is: something went wrong with using it.
    pub fn keep(&self) {
        self.keep.store(true, Ordering::Relaxed);
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if !self.keep.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether recording is allowed.
pub fn granted() -> bool {
    #[cfg(target_os = "android")]
    return crate::android::microphone_allowed();
    #[cfg(not(target_os = "android"))]
    true
}

/// Whether recording is allowed; on Android, asks if it is not.
pub fn allowed() -> bool {
    #[cfg(target_os = "android")]
    crate::android::ask_for_microphone();
    granted()
}

fn open(device: Option<&str>, shared: Arc<Shared>, keep: bool) -> Result<(cpal::Stream, u32, u16), String> {
    let host = cpal::default_host();
    let device = match device {
        None => host.default_input_device().ok_or("No audio input device found")?,
        Some(wanted) => host
            .input_devices()
            .map_err(|e| format!("Cannot list audio inputs: {e}"))?
            .find(|d| name(d).as_deref() == Some(wanted))
            .ok_or_else(|| format!("The audio input \"{wanted}\" is not connected"))?,
    };
    let config = device.default_input_config().map_err(|e| format!("Audio input unavailable: {e}"))?;
    use cpal::SampleFormat as F;
    let stream = match config.sample_format() {
        F::F32 => build::<f32>(&device, &config, shared, keep),
        F::I16 => build::<i16>(&device, &config, shared, keep),
        F::U16 => build::<u16>(&device, &config, shared, keep),
        F::I32 => build::<i32>(&device, &config, shared, keep),
        F::U8 => build::<u8>(&device, &config, shared, keep),
        other => return Err(format!("Unsupported audio input format {other}")),
    }
    .map_err(|e| format!("Cannot open audio input: {e}"))?;
    stream.play().map_err(|e| format!("Cannot start audio input: {e}"))?;
    Ok((stream, config.sample_rate(), config.channels()))
}

impl Recorder {
    /// Start recording from the named device, or the default one, into `file`.
    pub fn start(device: Option<&str>, file: &Path) -> Result<Recorder, String> {
        let shared = Shared::new();
        let opened = open(device, shared.clone(), true);
        if opened.is_err() {
            let _ = std::fs::remove_file(file);
        }
        let (stream, sample_rate, channels) = opened?;
        Ok(Recorder {
            stream: Some(stream),
            writer: Some(write_along(shared.clone(), file, channels, sample_rate)?),
            shared,
            file: file.to_path_buf(),
            sample_rate,
            channels,
        })
    }

    /// The peaks so far, from `from` on, and when the first of them was.
    pub fn peaks(&self, from: usize, into: &mut Vec<f32>) {
        let peaks = self.shared.peaks.lock().unwrap();
        into.extend(peaks.get(from..).unwrap_or_default());
    }

    pub fn began(&self) -> Option<Instant> {
        self.shared.began.lock().unwrap().get()
    }

    pub fn level(&self) -> f32 {
        std::mem::take(&mut *self.shared.level.lock().unwrap())
    }

    /// Whether the device has gone, so that no more will be recorded.
    pub fn has_failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }

    /// Stop, and hand over what was recorded.
    pub fn finish(mut self) -> Result<Raw, String> {
        self.stream = None;
        self.shared.stop.store(true, Ordering::Relaxed);
        let written = self.writer.take().map_or(Ok(()), |w| w.join().unwrap_or_else(|_| Err("Writing the recording stopped unexpectedly".into())));
        let _ = self.channels;
        let seconds = self.shared.frames.load(Ordering::Relaxed) as f64 / self.sample_rate as f64;
        let raw = Raw { path: self.file.clone(), began: self.began(), seconds, keep: AtomicBool::new(false) };
        // What did reach the disk is worth keeping.
        written.inspect_err(|_| raw.keep())?;
        Ok(raw)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stream = None;
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

/// Write what arrives to a WAV file until told to stop, keeping the
/// header up to date.
fn write_along(shared: Arc<Shared>, path: &Path, channels: u16, sample_rate: u32) -> Result<std::thread::JoinHandle<Result<(), String>>, String> {
    let fail = |e: std::io::Error| format!("Cannot write the recording: {e}");
    let mut file = File::create(path).map_err(fail)?;
    file.write_all(&wav_header(channels, sample_rate, 0)).map_err(fail)?;
    Ok(std::thread::spawn(move || {
        let mut taken: Vec<f32> = Vec::with_capacity(1 << 17);
        let mut bytes: Vec<u8> = Vec::new();
        let mut written = 0u64;
        loop {
            // Asked before looking, so that nothing which came in before
            // the stop is missed.
            let last = shared.stop.load(Ordering::Relaxed);
            std::mem::swap(&mut taken, &mut *shared.pending.lock().unwrap());
            if !taken.is_empty() {
                bytes.clear();
                taken.drain(..).for_each(|s| bytes.extend(s.to_le_bytes()));
                file.write_all(&bytes).map_err(fail)?;
                written += bytes.len() as u64;
                file.seek(SeekFrom::Start(0)).map_err(fail)?;
                file.write_all(&wav_header(channels, sample_rate, written.min(u32::MAX as u64) as u32)).map_err(fail)?;
                file.seek(SeekFrom::End(0)).map_err(fail)?;
            }
            if last {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }))
}

/// Listens to an input without recording it, for setting its level.
pub struct Monitor {
    _stream: cpal::Stream,
    shared: Arc<Shared>,
    pub device: Option<String>,
}

impl Monitor {
    pub fn start(device: Option<&str>) -> Result<Monitor, String> {
        let shared = Shared::new();
        let (stream, ..) = open(device, shared.clone(), false)?;
        Ok(Monitor { _stream: stream, shared, device: device.map(str::to_owned) })
    }

    pub fn level(&self) -> f32 {
        std::mem::take(&mut *self.shared.level.lock().unwrap())
    }
}

fn build<T>(device: &cpal::Device, config: &cpal::SupportedStreamConfig, shared: Arc<Shared>, keep: bool) -> Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let (channels, sample_rate) = (config.channels().max(1) as usize, config.sample_rate());
    let gone = shared.clone();
    device.build_input_stream(
        config.config(),
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            let times = info.timestamp();
            let delay = times.callback.saturating_duration_since(times.capture).min(Duration::from_secs(1));
            let now = Instant::now();
            let samples = data.iter().map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s));
            shared.take_in(samples, now.checked_sub(delay).unwrap_or(now), channels, sample_rate, keep);
        },
        move |err| {
            if crate::engine::is_fatal(&err) && !gone.failed.swap(true, Ordering::Relaxed) {
                eprintln!("audio input error: {err}");
            }
        },
        None,
    )
}

/// One time round of a recording: where in it the audio is, and where on
/// the timeline it goes. All in seconds.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Pass {
    pub offset: f64,
    pub start: f64,
    pub length: f64,
}

/// Divide a recording made while the timeline played from `start` into a
/// pass for each time round the loop (or just one). `lead` is how long
/// the recording had been going when what was at `start` was heard.
/// A last pass that had hardly begun is left out, unless it is the only one.
pub fn passes(seconds: f64, lead: f64, start: f64, region: Option<(f64, f64)>, gap: f64) -> Vec<Pass> {
    // Recording that began after the playing did starts that much later.
    let late = (-lead).max(0.0);
    let mut passes = Vec::new();
    let Some((a, b)) = region.filter(|(a, b)| b - a > 0.2 && start < *b) else {
        let offset = lead.max(0.0);
        if seconds - offset > 0.01 {
            passes.push(Pass { offset, start: start + late, length: seconds - offset });
        }
        return passes;
    };
    // `at` is when each pass began, from when playing did.
    let (mut at, mut from) = (0.0, start);
    while lead + at < seconds {
        let missed = (-(lead + at)).max(0.0);
        let offset = (lead + at).max(0.0);
        let length = (b - from - missed).min(seconds - offset);
        if length > 0.01 && (passes.is_empty() || length > 0.3f64.max((b - from) * 0.1)) {
            passes.push(Pass { offset, start: from + missed, length });
        }
        at += b - from + gap;
        from = a;
    }
    passes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_began_when_most_of_its_callbacks_say() {
        let start = Instant::now() + Duration::from_secs(10);
        let mut began = Beginning::default();
        assert_eq!(began.get(), None);
        for i in 0..100 {
            // Every fifth callback is 30 ms out, and the clock runs fast.
            let after = i as f64 * 0.1;
            let wrong = if i % 5 == 0 { 0.03 } else { 0.0 };
            began.add(start + Duration::from_secs_f64(after * 1.0001 + wrong), after);
        }
        assert!((began.get().unwrap() - start).as_secs_f64() < 0.001);
    }

    #[test]
    fn each_track_takes_its_own_channels() {
        // Two frames of a four-channel device.
        let take = Take { sample_rate: 48000, channels: 4, samples: vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8] };
        assert_eq!(take.stereo(Channels::Stereo(0)), [0.1, 0.2, 0.5, 0.6]);
        assert_eq!(take.stereo(Channels::Stereo(2)), [0.3, 0.4, 0.7, 0.8]);
        assert_eq!(take.stereo(Channels::Mono(3)), [0.4, 0.4, 0.8, 0.8]);
        // Channels the device does not have: its first ones instead.
        assert_eq!(take.stereo(Channels::Stereo(4)), [0.1, 0.2, 0.5, 0.6]);
        let mono = Take { sample_rate: 48000, channels: 1, samples: vec![0.1, 0.2] };
        assert_eq!(mono.stereo(Channels::Stereo(0)), [0.1, 0.1, 0.2, 0.2]);
        assert_eq!(mono.stereo(Channels::Mono(5)), [0.1, 0.1, 0.2, 0.2]);

        let labels: Vec<String> = Channels::choices(4).into_iter().map(Channels::label).collect();
        assert_eq!(labels, ["1 + 2 (stereo)", "3 + 4 (stereo)", "1 (mono)", "2 (mono)", "3 (mono)", "4 (mono)"]);
        assert_eq!(Channels::choices(1), [Channels::Mono(0)]);
        assert!(Channels::Stereo(2).fits(4) && !Channels::Stereo(2).fits(3) && Channels::Mono(2).fits(3));
    }

    #[test]
    fn a_recording_is_written_as_it_is_made_and_recovered_if_cut_short() {
        let dir = std::env::temp_dir().join(format!("woodshed-record-{}", std::process::id()));
        let project = dir.join("song.woodshed");
        let file = crate::project::new_media_path(&project, PREFIX).unwrap();
        let shared = Shared::new();
        let writer = write_along(shared.clone(), &file, 2, 48000).unwrap();
        let now = Instant::now();
        let block = |level: f32| (0..9600).map(move |i| if i == 0 { level } else { 0.01 });
        shared.take_in(block(0.5), now, 2, 48000, true);
        // The second block is reported late, which does not move the start.
        shared.take_in(block(0.25), now + Duration::from_millis(130), 2, 48000, true);
        std::thread::sleep(Duration::from_millis(250));
        // Before it is stopped, it is all there already.
        assert_eq!(abandoned(&project), std::slice::from_ref(&file));
        let take = Take::read(&file).unwrap();
        assert_eq!((take.channels, take.sample_rate, take.samples.len(), take.samples[9600]), (2, 48000, 19200, 0.25));
        assert_eq!(shared.began.lock().unwrap().get(), Some(now));
        let peaks = shared.peaks.lock().unwrap().clone();
        assert_eq!((peaks.len(), peaks[0], peaks[1], peaks[10]), (20, 0.5, 0.01, 0.25));
        // The header is right too, so other programs can play the file.
        assert!(crate::project::Audio::map(&file, 48000).is_some_and(|a| a.frames() == 9600));
        shared.stop.store(true, Ordering::Relaxed);
        writer.join().unwrap().unwrap();
        // Used, the file goes; kept, it stays.
        let raw = |keep| Raw { path: file.clone(), began: None, seconds: 0.2, keep: AtomicBool::new(keep) };
        drop(raw(true));
        assert!(file.exists());
        drop(raw(false));
        assert!(!file.exists() && abandoned(&project).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn passes_line_up_with_what_was_heard() {
        let pass = |offset, start, length| Pass { offset, start, length };
        // The input was open half a second before playback was heard.
        assert_eq!(passes(4.5, 0.5, 10.0, None, 0.0), [pass(0.5, 10.0, 4.0)]);
        // It opened a little late instead.
        assert_eq!(passes(4.0, -0.25, 10.0, None, 0.0), [pass(0.0, 10.25, 4.0)]);
        // Round a loop from 2 to 4, coming in at 1: three seconds, then two
        // full passes, and one hardly started.
        let looped = passes(0.5 + 3.0 + 2.0 + 2.0 + 0.125, 0.5, 1.0, Some((2.0, 4.0)), 0.0);
        assert_eq!(looped, [pass(0.5, 1.0, 3.0), pass(3.5, 2.0, 2.0), pass(5.5, 2.0, 2.0)]);
        // With a gap between repeats, and a last pass long enough to keep.
        assert_eq!(passes(4.0, 0.0, 0.0, Some((0.0, 2.0)), 0.5), [pass(0.0, 0.0, 2.0), pass(2.5, 0.0, 1.5)]);
        assert!(passes(0.0, 0.5, 0.0, None, 0.0).is_empty());
    }
}
