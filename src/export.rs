//! Writing a project out as finished audio files: the mix, or each track
//! by itself, as WAV or FLAC.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::mix;
use crate::project::{write_wav, Pool, Project};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
pub enum Format {
    Wav16,
    #[default]
    Wav24,
    WavFloat,
    Flac,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Flac, Format::Wav16, Format::Wav24, Format::WavFloat];

    pub fn label(self) -> &'static str {
        match self {
            Format::Wav16 => "WAV, 16-bit",
            Format::Wav24 => "WAV, 24-bit",
            Format::WavFloat => "WAV, 32-bit float",
            Format::Flac => "FLAC, 24-bit (smaller, nothing lost)",
        }
    }

    /// Whether a file's name already says it is of this format.
    pub fn fits(self, path: &Path) -> bool {
        path.extension().is_some_and(|e| e.eq_ignore_ascii_case(self.extension()))
    }

    pub fn extension(self) -> &'static str {
        if self == Format::Flac { "flac" } else { "wav" }
    }
}

/// What to export, and how.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Options {
    pub format: Format,
    /// Bring the loudest point to just under full scale.
    pub normalize: bool,
    /// Each track in a file of its own, rather than the mix.
    pub stems: bool,
    /// Only the loop selection.
    pub selection: bool,
}

/// Write interleaved stereo in a format.
pub fn write(path: &Path, sample_rate: u32, samples: &[f32], format: Format) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Cannot write {}: {e}", path.display());
    match format {
        Format::WavFloat => write_wav(path, sample_rate, samples),
        Format::Wav16 | Format::Wav24 => {
            let bits = if format == Format::Wav16 { 16 } else { 24 };
            let size = bits / 8;
            let data = (samples.len() * size) as u32;
            let mut bytes = Vec::with_capacity(44 + data as usize);
            bytes.extend(b"RIFF");
            bytes.extend((36 + data).to_le_bytes());
            bytes.extend(b"WAVEfmt ");
            bytes.extend(16u32.to_le_bytes());
            bytes.extend(1u16.to_le_bytes());
            bytes.extend(2u16.to_le_bytes());
            bytes.extend(sample_rate.to_le_bytes());
            bytes.extend((sample_rate * 2 * size as u32).to_le_bytes());
            bytes.extend((2 * size as u16).to_le_bytes());
            bytes.extend((bits as u16).to_le_bytes());
            bytes.extend(b"data");
            bytes.extend(data.to_le_bytes());
            quantized(samples, bits as u32).for_each(|s| bytes.extend(&s.to_le_bytes()[..size]));
            std::fs::write(path, bytes).map_err(failed)
        }
        Format::Flac => {
            use flacenc::component::BitRepr;
            use flacenc::error::Verify;
            let wrong = |e: String| format!("Cannot encode {}: {e}", path.display());
            let mut config = flacenc::config::Encoder::default();
            // Count bits rather than estimate them: the estimate leaves out
            // a limit of the format, and loud noise came out ten times the
            // size of the audio.
            config.subframe_coding.fixed.order_sel = flacenc::config::OrderSel::BitCount;
            let config = config.into_verified().map_err(|e| wrong(format!("{:?}", e.1)))?;
            let samples: Vec<i32> = quantized(samples, 24).collect();
            let source = flacenc::source::MemSource::from_samples(&samples, 2, 24, sample_rate as usize);
            let mut stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size).map_err(|e| wrong(format!("{e:?}")))?;
            // The last block may be shorter and is not meant to count, but the
            // encoder counts it, and some decoders (this program's) then take
            // the file to have blocks of varying size and cannot read it.
            stream.stream_info_mut().set_block_sizes(config.block_size, config.block_size).map_err(|e| wrong(format!("{e:?}")))?;
            let mut sink = flacenc::bitsink::ByteSink::new();
            stream.write(&mut sink).map_err(|e| wrong(format!("{e:?}")))?;
            std::fs::write(path, sink.as_slice()).map_err(failed)
        }
    }
}

/// Samples as whole numbers of so many bits. Going down to 16 bits, a
/// little noise is added first (triangular dither), so that quiet fades do
/// not turn to grit.
fn quantized(samples: &[f32], bits: u32) -> impl Iterator<Item = i32> + '_ {
    let top = (1i64 << (bits - 1)) as f64;
    let mut seed = 0x2545F491u32;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f64 / u32::MAX as f64
    };
    samples.iter().map(move |s| {
        let dither = if bits <= 16 && *s != 0.0 { noise() - noise() } else { 0.0 };
        (*s as f64 * top + dither).round().clamp(-top, top - 1.0) as i32
    })
}

/// Export a project to `path`; tracks by themselves go beside it, with
/// their names added to its. Returns the files written.
pub fn export(project: &Project, pool: &Pool, path: &Path, options: Options, selection: Option<(f64, f64)>) -> Result<Vec<PathBuf>, String> {
    let sr = project.sample_rate;
    let save = |project: &Project, path: &Path| {
        let mut samples = mix::render(project, pool);
        if let Some((a, b)) = selection.filter(|_| options.selection) {
            let at = |t: f64| ((t * sr as f64).round() as usize * 2).min(samples.len());
            samples = samples[at(a)..at(b)].to_vec();
        }
        if options.normalize {
            let peak = samples.iter().fold(0.0f32, |a, s| a.max(s.abs()));
            if peak > 1e-6 {
                samples.iter_mut().for_each(|s| *s *= 0.98 / peak);
            }
        }
        write(path, sr, &samples, options.format)
    };
    if !options.stems {
        save(project, path)?;
        return Ok(vec![path.to_path_buf()]);
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut written: Vec<PathBuf> = Vec::new();
    for lane in project.tracks.iter().filter(|t| !t.clips.is_empty()) {
        // The track as it sounds in the mix, buses and all.
        let mut alone = project.clone();
        alone.buses.iter_mut().for_each(|b| b.strip.solo = false);
        alone.tracks.iter_mut().for_each(|t| {
            t.strip.solo = false;
            if t.id != lane.id {
                t.clips.clear();
                t.frozen = None;
            }
        });
        let name: String = lane.strip.name.chars().map(|c| if c.is_alphanumeric() || " -_'()".contains(c) { c } else { '_' }).collect();
        let file = (1..)
            .map(|n| if n == 1 { format!("{stem} - {name}") } else { format!("{stem} - {name} {n}") })
            .map(|n| path.with_file_name(format!("{n}.{}", options.format.extension())))
            .find(|p| !written.contains(p))
            .unwrap();
        save(&alone, &file)?;
        written.push(file);
    }
    if written.is_empty() { Err("There is nothing on the tracks to export".into()) } else { Ok(written) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::TrackKind;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn every_format_reads_back() {
        let dir = std::env::temp_dir().join(format!("woodshed-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tone = |n: usize| (0..n).map(|i| (i as f32 * 0.01).sin() * 0.7).collect::<Vec<f32>>();
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..50000)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed as f32 / u32::MAX as f32 - 0.5) * 1.9
            })
            .collect();
        // Blocks that come out even and ones that do not; hardly anything; and
        // noise, which cannot be compressed but should not grow either.
        for samples in [tone(20000), tone(81920), tone(81940), tone(2), noise] {
            for (format, error) in [(Format::Wav16, 1e-4), (Format::Wav24, 1e-6), (Format::WavFloat, 1e-7), (Format::Flac, 1e-6)] {
                let path = dir.join(format!("{format:?}.{}", format.extension()));
                write(&path, 44100, &samples, format).unwrap();
                let size = std::fs::metadata(&path).unwrap().len() as usize;
                assert!(size < samples.len() * 4 + 400, "{format:?}: {size} bytes for {} samples", samples.len());
                // Without the help of ffmpeg, which phones do not have.
                let (rate, back) = crate::track::decode_built_in(&path, &AtomicU32::new(0)).unwrap();
                assert_eq!((rate, back.len()), (44100, samples.len()), "{format:?}");
                let worst = samples.iter().zip(&back).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
                assert!(worst <= error, "{format:?}: {worst}");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exports_the_mix_a_selection_or_the_tracks() {
        let dir = std::env::temp_dir().join(format!("woodshed-stems-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = Project::default();
        let mut pool = Pool::new(48000);
        pool.insert(Path::new("/dc.wav"), 48000, &vec![0.25; 2 * 48000], None);
        for _ in 0..2 {
            let track = project.add_track(TrackKind::Audio);
            project.track_mut(track).unwrap().strip.name = "Gtr/L".into();
            project.add_clip(track, Path::new("/dc.wav"), 0.5, 1.0).unwrap();
        }
        project.tracks[0].strip.solo = true;
        let read = |path: &Path| crate::track::decode(path, &AtomicU32::new(0)).unwrap().samples;
        let options = Options { format: Format::WavFloat, ..Options::default() };
        let mix = dir.join("song.wav");
        assert_eq!(export(&project, &pool, &mix, options, None).unwrap(), std::slice::from_ref(&mix));
        assert_eq!((read(&mix).len(), read(&mix)[96000]), (3 * 48000, 0.25));
        let part = Options { selection: true, normalize: true, ..options };
        export(&project, &pool, &mix, part, Some((0.75, 1.0))).unwrap();
        assert_eq!((read(&mix).len(), read(&mix)[100]), (24000, 0.98));
        // Tracks come out whole whatever is soloed, never over each other.
        let stems = export(&project, &pool, &mix, Options { stems: true, ..options }, None).unwrap();
        assert_eq!(stems, [dir.join("song - Gtr_L.wav"), dir.join("song - Gtr_L 2.wav")]);
        assert_eq!(read(&stems[1])[96000], 0.25);
        std::fs::remove_dir_all(&dir).ok();
    }
}
