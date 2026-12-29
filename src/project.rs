//! A multitrack project: tracks of clips, a mixer, and the pool of audio the
//! clips refer to. A project is saved as a small JSON file (`.woodshed`) and
//! opens like any other music file, as its mixdown.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::analysis::Peaks;
use crate::effects::{Effect, Frame};
use crate::midi::{self, MidiSong};
use crate::track;

pub const EXTENSION: &str = "woodshed";

pub fn is_project(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(EXTENSION))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
pub enum FadeShape {
    /// Constant power, so a crossfade keeps its loudness.
    #[default]
    EqualPower,
    Linear,
}

impl FadeShape {
    /// Gain at `t` (0..=1) of the way through a fade in.
    pub fn gain(self, t: f32) -> f32 {
        match self {
            FadeShape::EqualPower => (t.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2).sin(),
            FadeShape::Linear => t.clamp(0.0, 1.0),
        }
    }
}

/// A stretch of a source file placed on a track. Times are in seconds.
#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Clip {
    pub id: u64,
    pub name: String,
    pub source: PathBuf,
    /// Where on the timeline the clip starts.
    pub start: f64,
    /// Where in the source it starts.
    pub offset: f64,
    pub length: f64,
    pub gain_db: f32,
    pub fade_in: f64,
    pub fade_out: f64,
    pub fade_shape: FadeShape,
    /// Silent, but kept. Among takes, every one but the one in use is muted.
    pub muted: bool,
    /// Clips on a track with the same (non-zero) number are takes of the
    /// same stretch of music: one is heard, and the rest wait behind it.
    pub take: u64,
}

impl Default for Clip {
    fn default() -> Self {
        Clip {
            id: 0,
            name: String::new(),
            source: PathBuf::new(),
            start: 0.0,
            offset: 0.0,
            length: 0.0,
            gain_db: 0.0,
            fade_in: 0.0,
            fade_out: 0.0,
            fade_shape: FadeShape::default(),
            muted: false,
            take: 0,
        }
    }
}

impl Clip {
    /// Waiting behind another take, and so not shown on the timeline.
    pub fn hidden(&self) -> bool {
        self.take != 0 && self.muted
    }

    pub fn end(&self) -> f64 {
        self.start + self.length
    }

    /// Gain from the fades alone, `t` seconds into the clip.
    pub fn fade_gain(&self, t: f64) -> f32 {
        let mut gain = 1.0;
        if t < self.fade_in {
            gain *= self.fade_shape.gain((t / self.fade_in) as f32);
        }
        if t > self.length - self.fade_out {
            gain *= self.fade_shape.gain(((self.length - t) / self.fade_out) as f32);
        }
        gain
    }

    fn clamp_fades(&mut self) {
        self.fade_in = self.fade_in.clamp(0.0, self.length);
        self.fade_out = self.fade_out.clamp(0.0, self.length - self.fade_in);
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Debug)]
pub struct Slot {
    pub effect: Effect,
    pub enabled: bool,
}

/// What every channel of the mixer has: a fader, a pan and effects.
#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Strip {
    pub name: String,
    pub volume_db: f32,
    /// -1 (left) to 1 (right).
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    pub effects: Vec<Slot>,
}

impl Default for Strip {
    fn default() -> Self {
        Strip { name: String::new(), volume_db: 0.0, pan: 0.0, mute: false, solo: false, effects: Vec::new() }
    }
}

impl Strip {
    fn named(name: String) -> Strip {
        Strip { name, ..Strip::default() }
    }

    pub fn has_tail(&self) -> bool {
        self.effects.iter().any(|s| s.enabled && s.effect.has_tail())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
pub enum TrackKind {
    #[default]
    Audio,
    Midi,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
pub enum Output {
    #[default]
    Master,
    Bus(u64),
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Lane {
    pub id: u64,
    pub kind: TrackKind,
    pub strip: Strip,
    pub clips: Vec<Clip>,
    pub output: Output,
    /// The VCA whose fader and mute this track follows.
    pub vca: Option<u64>,
    /// The track rendered with its effects, played instead of working it
    /// out again; while set, the clips and effects cannot be changed.
    pub frozen: Option<PathBuf>,
    /// Recording goes to this track.
    pub armed: bool,
    /// The device it records from by name, or the default input.
    pub input: Option<String>,
    pub input_channels: crate::record::Channels,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Bus {
    pub id: u64,
    pub strip: Strip,
}

/// A fader that moves a group of tracks without their sound passing through it.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Vca {
    pub id: u64,
    pub name: String,
    pub volume_db: f32,
    pub mute: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Project {
    pub sample_rate: u32,
    pub tracks: Vec<Lane>,
    pub buses: Vec<Bus>,
    pub vcas: Vec<Vca>,
    pub master: Strip,
    pub next_id: u64,
    /// Beats a minute, for the metronome and the grid.
    pub tempo: f64,
    /// Beats in a bar.
    pub beats: u32,
}

/// What was cut or copied: for each track it came from, its place below
/// the first of them, its kind, and its clips with times from the start
/// of what was copied.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Clipboard {
    pub tracks: Vec<(usize, TrackKind, Vec<Clip>)>,
    pub length: f64,
}

impl Clipboard {
    pub fn is_empty(&self) -> bool {
        self.tracks.iter().all(|t| t.2.is_empty())
    }
}

impl Default for Project {
    fn default() -> Self {
        Project {
            sample_rate: 48000,
            tracks: Vec::new(),
            buses: Vec::new(),
            vcas: Vec::new(),
            master: Strip::named("Master".into()),
            next_id: 1,
            tempo: 120.0,
            beats: 4,
        }
    }
}

/// Something done to a clip's audio for good, written to a new file.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Process {
    Effect(Effect),
    /// Bring the loudest sample to just under full scale.
    Normalize,
    Reverse,
    /// Both sides the same.
    Mono,
    /// Play at `speed` times the speed, `semitones` higher, independently.
    Stretch { speed: f64, semitones: f64 },
}

impl Project {
    pub fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    pub fn add_track(&mut self, kind: TrackKind) -> u64 {
        let id = self.id();
        let count = self.tracks.iter().filter(|t| t.kind == kind).count() + 1;
        let name = format!("{} {count}", if kind == TrackKind::Midi { "MIDI" } else { "Audio" });
        self.tracks.push(Lane { id, kind, strip: Strip::named(name), ..Lane::default() });
        id
    }

    pub fn add_bus(&mut self) -> u64 {
        let id = self.id();
        self.buses.push(Bus { id, strip: Strip::named(format!("Bus {}", self.buses.len() + 1)) });
        id
    }

    pub fn add_vca(&mut self) -> u64 {
        let id = self.id();
        self.vcas.push(Vca { id, name: format!("VCA {}", self.vcas.len() + 1), ..Vca::default() });
        id
    }

    pub fn remove_bus(&mut self, id: u64) {
        self.buses.retain(|b| b.id != id);
        self.tracks.iter_mut().filter(|t| t.output == Output::Bus(id)).for_each(|t| t.output = Output::Master);
    }

    pub fn remove_vca(&mut self, id: u64) {
        self.vcas.retain(|v| v.id != id);
        self.tracks.iter_mut().filter(|t| t.vca == Some(id)).for_each(|t| t.vca = None);
    }

    pub fn track(&self, id: u64) -> Option<&Lane> {
        self.tracks.iter().find(|t| t.id == id)
    }

    pub fn track_mut(&mut self, id: u64) -> Option<&mut Lane> {
        self.tracks.iter_mut().find(|t| t.id == id)
    }

    /// The track a clip is on, and the clip.
    pub fn clip(&self, id: u64) -> Option<(&Lane, &Clip)> {
        self.tracks.iter().find_map(|t| t.clips.iter().find(|c| c.id == id).map(|c| (t, c)))
    }

    /// A clip for changing, unless its track is frozen.
    pub fn clip_mut(&mut self, id: u64) -> Option<&mut Clip> {
        self.tracks.iter_mut().filter(|t| t.frozen.is_none()).find_map(|t| t.clips.iter_mut().find(|c| c.id == id))
    }

    /// Seconds to the end of the last clip.
    pub fn length(&self) -> f64 {
        self.tracks.iter().flat_map(|t| &t.clips).map(Clip::end).fold(0.0, f64::max)
    }

    /// Put a new clip of a whole source on a track. Returns its id.
    pub fn add_clip(&mut self, track: u64, source: &Path, start: f64, length: f64) -> Option<u64> {
        let id = self.id();
        let name = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let lane = self.track_mut(track).filter(|t| t.frozen.is_none())?;
        lane.clips.push(Clip { id, name, source: source.to_path_buf(), start: start.max(0.0), length, ..Clip::default() });
        Some(id)
    }

    /// The ids of a clip and, if it is a take, of its other takes.
    fn stack(&self, clip: u64) -> Vec<u64> {
        let Some((lane, this)) = self.clip(clip) else { return Vec::new() };
        lane.clips.iter().filter(|c| c.id == clip || (this.take != 0 && c.take == this.take)).map(|c| c.id).collect()
    }

    /// Cut a clip in two at `time`. Returns the id of the second part.
    /// Takes are cut together, so that a different one can then be chosen
    /// for each part.
    pub fn split(&mut self, clip: u64, time: f64) -> Option<u64> {
        let (_, this) = self.clip(clip)?;
        if time <= this.start + 0.001 || time >= this.end() - 0.001 {
            return None;
        }
        if this.take == 0 {
            return self.split_one(clip, time);
        }
        let group = self.id();
        let mut second = None;
        // In order, so that a take keeps its number on both sides.
        for take in self.stack(clip) {
            match self.split_one(take, time) {
                Some(part) => {
                    self.clip_mut(part)?.take = group;
                    if take == clip {
                        second = Some(part);
                    }
                }
                // Not under the cut: it goes with the side it is on.
                None => {
                    if let Some(c) = self.clip_mut(take).filter(|c| c.start + c.length * 0.5 >= time) {
                        c.take = group;
                    }
                }
            }
        }
        second
    }

    fn split_one(&mut self, clip: u64, time: f64) -> Option<u64> {
        let id = self.id();
        let lane = self.tracks.iter_mut().filter(|t| t.frozen.is_none()).find(|t| t.clips.iter().any(|c| c.id == clip))?;
        let first = lane.clips.iter_mut().find(|c| c.id == clip)?;
        let at = time - first.start;
        if at <= 0.001 || at >= first.length - 0.001 {
            return None;
        }
        let mut second = first.clone();
        second.id = id;
        second.start = time;
        second.offset += at;
        second.length -= at;
        second.fade_in = 0.0;
        first.length = at;
        first.fade_out = 0.0;
        first.clamp_fades();
        second.clamp_fades();
        lane.clips.push(second);
        Some(id)
    }

    /// Cut whatever crosses `time` on a track in two there.
    fn split_track(&mut self, track: u64, time: f64) {
        let ids: Vec<u64> = self.track(track).map(|t| t.clips.iter().map(|c| c.id).collect()).unwrap_or_default();
        for id in ids {
            self.split(id, time);
        }
    }

    /// Remove everything between two times from a track, leaving a gap.
    pub fn cut_range(&mut self, track: u64, from: f64, to: f64) {
        self.split_track(track, from);
        self.split_track(track, to);
        if let Some(lane) = self.track_mut(track).filter(|t| t.frozen.is_none()) {
            lane.clips.retain(|c| !(c.start >= from - 1e-6 && c.end() <= to + 1e-6));
        }
    }

    /// Move everything on a track that starts at `from` or later by `by`.
    fn slide(&mut self, track: u64, from: f64, by: f64) {
        if let Some(lane) = self.track_mut(track).filter(|t| t.frozen.is_none()) {
            lane.clips.iter_mut().filter(|c| c.start >= from - 1e-6).for_each(|c| c.start = (c.start + by).max(0.0));
        }
    }

    /// Remove a stretch of time from tracks, bringing what follows forward.
    pub fn ripple_delete(&mut self, tracks: &[u64], from: f64, to: f64) {
        for &track in tracks {
            self.cut_range(track, from, to);
            self.slide(track, to, from - to);
        }
    }

    /// Open a gap of silence at a point, moving what follows later.
    pub fn insert_gap(&mut self, tracks: &[u64], at: f64, length: f64) {
        for &track in tracks {
            self.split_track(track, at);
            self.slide(track, at, length);
        }
    }

    /// Keep only what is between two times, and start the tracks with it.
    pub fn crop(&mut self, tracks: &[u64], from: f64, to: f64) {
        let end = self.length().max(to) + 1.0;
        for &track in tracks {
            self.cut_range(track, to, end);
            self.cut_range(track, 0.0, from);
            self.slide(track, from, -from);
        }
    }

    /// Copy a stretch of some tracks. Of takes, only the ones in use.
    pub fn copy_range(&self, tracks: &[u64], from: f64, to: f64) -> Clipboard {
        let places: Vec<usize> = (0..self.tracks.len()).filter(|i| tracks.contains(&self.tracks[*i].id)).collect();
        let first = places.first().copied().unwrap_or(0);
        // Cutting a copy of the project is the same work as cutting it.
        let mut scratch = self.clone();
        scratch.tracks.iter_mut().for_each(|t| t.frozen = None);
        let mut copied = Vec::new();
        for place in places {
            let id = self.tracks[place].id;
            scratch.split_track(id, from);
            scratch.split_track(id, to);
            let lane = scratch.track(id).unwrap();
            let within = lane.clips.iter().filter(|c| !c.hidden() && c.start >= from - 1e-6 && c.end() <= to + 1e-6);
            let clips = within.map(|c| Clip { start: c.start - from, take: 0, ..c.clone() }).collect();
            copied.push((place - first, lane.kind, clips));
        }
        Clipboard { tracks: copied, length: to - from }
    }

    pub fn copy_clip(&self, clip: u64) -> Option<Clipboard> {
        let (lane, clip) = self.clip(clip)?;
        let copy = Clip { start: 0.0, take: 0, ..clip.clone() };
        Some(Clipboard { tracks: vec![(0, lane.kind, vec![copy])], length: clip.length })
    }

    /// Put copied clips down at `at`, the first of them on `track`, those
    /// of other tracks on the tracks as far below it. Where there is no
    /// track that can take them, one is added. Returns the new clips.
    pub fn paste(&mut self, clipboard: &Clipboard, track: Option<u64>, at: f64) -> Vec<u64> {
        let first = track.and_then(|id| self.tracks.iter().position(|t| t.id == id));
        let mut pasted = Vec::new();
        for (below, kind, clips) in clipboard.tracks.iter().filter(|t| !t.2.is_empty()) {
            let place = first.and_then(|f| self.tracks.get(f + below)).filter(|t| t.kind == *kind && t.frozen.is_none()).map(|t| t.id);
            let target = place.unwrap_or_else(|| self.add_track(*kind));
            for clip in clips {
                let id = self.id();
                pasted.push(id);
                self.track_mut(target).unwrap().clips.push(Clip { id, start: at + clip.start, ..clip.clone() });
            }
        }
        pasted
    }

    /// Remove a clip, with all of its takes.
    pub fn remove_clip(&mut self, clip: u64) {
        let stack = self.stack(clip);
        self.tracks.iter_mut().filter(|t| t.frozen.is_none()).for_each(|t| t.clips.retain(|c| !stack.contains(&c.id)));
    }

    /// Move a clip, and its other takes with it, to start at `start`.
    pub fn move_clip(&mut self, clip: u64, start: f64) {
        let Some(was) = self.clip(clip).map(|(_, c)| c.start) else { return };
        let by = start.max(0.0) - was;
        for id in self.stack(clip) {
            if let Some(c) = self.clip_mut(id) {
                c.start = (c.start + by).max(0.0);
            }
        }
    }

    /// Put a recording on a track, divided into its times round a loop.
    /// Each time is a take, and so is whatever the recording goes over, so
    /// that recording again over a mistake (or a whole song) replaces it
    /// without losing it. Returns the clip in use.
    pub fn place_recording(&mut self, track: u64, source: &Path, passes: &[crate::record::Pass]) -> Option<u64> {
        self.track(track).filter(|t| t.frozen.is_none())?;
        let (from, to) = passes.iter().fold((f64::MAX, 0.0f64), |(a, b), p| (a.min(p.start), b.max(p.start + p.length)));
        // Cut out what is under it.
        self.split_track(track, from);
        self.split_track(track, to);
        let group = self.id();
        let mut under = Vec::new();
        for clip in &mut self.track_mut(track)?.clips {
            if clip.start < to - 0.01 && clip.end() > from + 0.01 {
                // A clip silenced by hand stays out of it.
                if clip.muted && clip.take == 0 {
                    continue;
                }
                (clip.take, clip.muted) = (group, true);
                under.push(clip.id);
            }
        }
        // The one to use: the last to go (nearly) all the way.
        let longest = passes.iter().fold(0.0f64, |a, p| a.max(p.length));
        let best = passes.iter().rposition(|p| p.length > longest * 0.9)?;
        let mut used = None;
        for (i, pass) in passes.iter().enumerate() {
            let id = self.add_clip(track, source, pass.start, pass.length)?;
            let clip = self.clip_mut(id)?;
            clip.offset = pass.offset;
            if passes.len() > 1 || !under.is_empty() {
                (clip.take, clip.muted) = (group, i != best);
            }
            if i == best {
                used = Some(id);
            }
        }
        used
    }

    /// Which take a clip is, counting from 1, and of how many.
    pub fn take_number(&self, clip: u64) -> Option<(usize, usize)> {
        let stack = self.stack(clip);
        (stack.len() > 1).then(|| (stack.iter().position(|c| *c == clip).unwrap_or(0) + 1, stack.len()))
    }

    /// Use the take `step` places from this one instead. Returns it.
    pub fn switch_take(&mut self, clip: u64, step: isize) -> Option<u64> {
        let stack = self.stack(clip);
        let at = stack.iter().position(|c| *c == clip)? as isize;
        let next = stack[(at + step).rem_euclid(stack.len() as isize) as usize];
        for id in stack {
            self.clip_mut(id)?.muted = id != next;
        }
        Some(next)
    }

    /// Throw one take away, and use the one before it. Returns that one.
    pub fn delete_take(&mut self, clip: u64) -> Option<u64> {
        let next = self.switch_take(clip, -1).filter(|next| *next != clip)?;
        self.tracks.iter_mut().filter(|t| t.frozen.is_none()).for_each(|t| t.clips.retain(|c| c.id != clip));
        if self.stack(next).len() == 1 {
            self.clip_mut(next)?.take = 0;
        }
        Some(next)
    }

    /// Undo a split: join a clip to the one straight after it, if they
    /// carry on from each other in the same file.
    pub fn heal(&mut self, clip: u64) -> bool {
        let Some((lane, this)) = self.clip(clip).filter(|(t, _)| t.frozen.is_none()) else { return false };
        let follows = |c: &&Clip| {
            c.id != this.id && c.source == this.source && !c.hidden()
                && (c.start - this.end()).abs() < 1e-3
                && (c.offset - this.offset - this.length).abs() < 1e-3
        };
        let Some(next) = lane.clips.iter().find(follows).cloned() else { return false };
        // Joining settles which take is used.
        self.remove_other_takes(clip);
        self.remove_other_takes(next.id);
        self.remove_clip(next.id);
        let this = self.clip_mut(clip).unwrap();
        this.length += next.length;
        this.fade_out = next.fade_out;
        this.clamp_fades();
        true
    }

    fn remove_other_takes(&mut self, clip: u64) {
        let stack = self.stack(clip);
        self.tracks.iter_mut().for_each(|t| t.clips.retain(|c| c.id == clip || !stack.contains(&c.id)));
        if let Some(c) = self.clip_mut(clip) {
            c.take = 0;
        }
    }

    /// A copy of a track, clips, effects and all, just below it.
    pub fn duplicate_track(&mut self, track: u64) -> Option<u64> {
        let place = self.tracks.iter().position(|t| t.id == track)?;
        let mut copy = self.tracks[place].clone();
        copy.id = self.id();
        copy.strip.name.push_str(" copy");
        copy.armed = false;
        let mut groups = HashMap::new();
        for clip in &mut copy.clips {
            clip.id = self.id();
            if clip.take != 0 {
                clip.take = *groups.entry(clip.take).or_insert_with(|| self.id());
            }
        }
        let id = copy.id;
        self.tracks.insert(place + 1, copy);
        Some(id)
    }

    /// Move a track up (-1) or down (1) the list.
    pub fn shift_track(&mut self, track: u64, by: isize) {
        let Some(place) = self.tracks.iter().position(|t| t.id == track) else { return };
        let to = place as isize + by;
        if (0..self.tracks.len() as isize).contains(&to) {
            self.tracks.swap(place, to as usize);
        }
    }

    /// Seconds in a beat.
    pub fn beat(&self) -> f64 {
        60.0 / self.tempo.clamp(20.0, 400.0)
    }

    /// A copy of a clip, straight after it.
    pub fn duplicate(&mut self, clip: u64) -> Option<u64> {
        let id = self.id();
        let lane = self.tracks.iter_mut().filter(|t| t.frozen.is_none()).find(|t| t.clips.iter().any(|c| c.id == clip))?;
        let mut copy = lane.clips.iter().find(|c| c.id == clip)?.clone();
        (copy.id, copy.start, copy.take) = (id, copy.end(), 0);
        lane.clips.push(copy);
        Some(id)
    }

    /// Move a clip to another track of the same kind.
    pub fn move_to_track(&mut self, clip: u64, track: u64) {
        let Some((from, _)) = self.clip(clip) else { return };
        let (from_id, kind, frozen) = (from.id, from.kind, from.frozen.is_some());
        let fits = self.track(track).is_some_and(|t| t.kind == kind && t.frozen.is_none());
        if from_id == track || frozen || !fits {
            return;
        }
        for id in self.stack(clip) {
            let lane = self.track_mut(from_id).unwrap();
            let index = lane.clips.iter().position(|c| c.id == id).unwrap();
            let moved = lane.clips.remove(index);
            self.track_mut(track).unwrap().clips.push(moved);
        }
    }

    /// Fade a clip against the clips it overlaps on its track: each pair
    /// fades over exactly the stretch they share. Returns whether any did.
    pub fn crossfade(&mut self, clip: u64) -> bool {
        let Some(lane) = self.tracks.iter_mut().filter(|t| t.frozen.is_none()).find(|t| t.clips.iter().any(|c| c.id == clip)) else {
            return false;
        };
        let this = lane.clips.iter().find(|c| c.id == clip).unwrap().clone();
        let mut changed = false;
        let (mut fade_in, mut fade_out) = (this.fade_in, this.fade_out);
        for other in lane.clips.iter_mut().filter(|c| c.id != clip && !c.muted) {
            if other.start <= this.start && other.end() > this.start && other.end() < this.end() {
                // The other clip ends inside this one.
                fade_in = other.end() - this.start;
                other.fade_out = fade_in;
                other.clamp_fades();
                changed = true;
            } else if other.start > this.start && other.start < this.end() && other.end() >= this.end() {
                fade_out = this.end() - other.start;
                other.fade_in = fade_out;
                other.clamp_fades();
                changed = true;
            }
        }
        let this = lane.clips.iter_mut().find(|c| c.id == clip).unwrap();
        (this.fade_in, this.fade_out) = (fade_in, fade_out);
        this.clamp_fades();
        changed
    }

    /// Every file the project plays.
    pub fn sources(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> =
            self.tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.source.clone()).chain(t.frozen.clone())).collect();
        paths.sort();
        paths.dedup();
        paths
    }

    fn map_paths(&mut self, f: impl Fn(&Path) -> PathBuf) {
        for lane in &mut self.tracks {
            lane.clips.iter_mut().for_each(|c| c.source = f(&c.source));
            lane.frozen = lane.frozen.as_deref().map(&f);
        }
    }

    /// Read a project file. Paths in it are relative to its folder where
    /// the files are in or under that folder.
    pub fn load(path: &Path) -> Result<Project, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("Cannot open project: {e}"))?;
        let mut project: Project = serde_json::from_str(&text).map_err(|e| format!("Not a readable project: {e}"))?;
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        project.map_paths(|p| if p.is_absolute() { p.to_path_buf() } else { dir.join(p) });
        project.sample_rate = project.sample_rate.clamp(8000, 192000);
        Ok(project)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let mut stored = self.clone();
        stored.map_paths(|p| p.strip_prefix(&dir).map(Path::to_path_buf).unwrap_or_else(|_| p.to_path_buf()));
        let text = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
        // Written beside it and moved into place, so that being stopped
        // half way (as phones do to apps) cannot damage the project.
        let partial = path.with_extension("woodshed-part");
        std::fs::write(&partial, text).and_then(|_| std::fs::rename(&partial, path)).map_err(|e| format!("Cannot save project: {e}"))
    }
}

/// The folder beside a project file for audio made in it: recordings,
/// processed clips and frozen tracks.
pub fn media_dir(project: &Path) -> PathBuf {
    project.with_extension("media")
}

/// A new, empty file in the project's media folder, named `prefix-N.wav`.
/// (Making the file is what keeps two jobs from choosing the same name.)
pub fn new_media_path(project: &Path, prefix: &str) -> Result<PathBuf, String> {
    let dir = media_dir(project);
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    for n in 1.. {
        let path = dir.join(format!("{prefix}-{n}.wav"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot create {}: {e}", path.display())),
        }
    }
    unreachable!()
}

/// Give a project another name: its file, and the media folder that goes
/// with it. It must not be open.
pub fn rename(from: &Path, to: &Path) -> Result<(), String> {
    let (media, new_media) = (media_dir(from), media_dir(to));
    if to.exists() || new_media.exists() {
        return Err("There is already a project of that name".into());
    }
    let mut project = Project::load(from)?;
    if media.exists() {
        std::fs::rename(&media, &new_media).map_err(|e| format!("Cannot rename the project's folder: {e}"))?;
    }
    project.map_paths(|p| p.strip_prefix(&media).map(|rest| new_media.join(rest)).unwrap_or_else(|_| p.to_path_buf()));
    if let Err(e) = project.save(to) {
        let _ = std::fs::rename(&new_media, &media);
        return Err(e);
    }
    std::fs::remove_file(from).map_err(|e| format!("The project was renamed, but its old file is still there: {e}"))
}

/// The header of a 32-bit float WAV file holding `data` bytes of audio.
pub fn wav_header(channels: u16, sample_rate: u32, data: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(WAV_HEADER);
    bytes.extend(b"RIFF");
    bytes.extend((50u32.saturating_add(data)).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(18u32.to_le_bytes());
    bytes.extend(3u16.to_le_bytes()); // IEEE float
    bytes.extend(channels.to_le_bytes());
    bytes.extend(sample_rate.to_le_bytes());
    bytes.extend((sample_rate * channels as u32 * 4).to_le_bytes());
    bytes.extend((channels * 4).to_le_bytes());
    bytes.extend(32u16.to_le_bytes());
    bytes.extend(0u16.to_le_bytes());
    bytes.extend(b"fact");
    bytes.extend(4u32.to_le_bytes());
    bytes.extend((data / (channels.max(1) as u32 * 4)).to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(data.to_le_bytes());
    bytes
}

/// How long that header is.
pub const WAV_HEADER: usize = 58;

/// Write interleaved stereo as a 32-bit float WAV file.
pub fn write_wav(path: &Path, sample_rate: u32, samples: &[f32]) -> Result<(), String> {
    let mut bytes = wav_header(2, sample_rate, samples.len() as u32 * 4);
    bytes.reserve(samples.len() * 4);
    samples.iter().for_each(|s| bytes.extend(s.to_le_bytes()));
    std::fs::write(path, bytes).map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

/// Interleaved stereo at another sample rate (Catmull-Rom interpolation).
pub fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return samples.to_vec();
    }
    let frames = samples.len() / 2;
    let at = |i: i64, ch: usize| samples[(i.clamp(0, frames as i64 - 1) as usize) * 2 + ch];
    let out_frames = if frames == 0 { 0 } else { (frames as f64 * to as f64 / from as f64).round() as usize };
    let mut out = Vec::with_capacity(out_frames * 2);
    for n in 0..out_frames {
        let x = n as f64 * from as f64 / to as f64;
        let (i, t) = (x.floor() as i64, x.fract() as f32);
        for ch in 0..2 {
            let [y0, y1, y2, y3] = [at(i - 1, ch), at(i, ch), at(i + 1, ch), at(i + 2, ch)];
            let c1 = 0.5 * (y2 - y0);
            let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
            out.push(((c3 * t + c2) * t + c1) * t + y1);
        }
    }
    out
}

/// A clip's audio at the project's sample rate: decoded into memory, or
/// read straight from a file as it is needed.
pub struct Audio {
    pub sample_rate: u32,
    frames: usize,
    data: Data,
}

enum Data {
    /// Interleaved stereo.
    Memory(Vec<f32>),
    /// A float WAV file mapped into memory; the samples start at `offset`.
    Mapped { map: memmap2::Mmap, offset: usize },
}

impl Audio {
    pub fn memory(sample_rate: u32, samples: Vec<f32>) -> Audio {
        Audio { sample_rate, frames: samples.len() / 2, data: Data::Memory(samples) }
    }

    /// Open a WAV file for streaming, if it is 32-bit float stereo at
    /// `sample_rate` (the form this program writes) and so needs no
    /// decoding.
    pub fn map(path: &Path, sample_rate: u32) -> Option<Audio> {
        let file = std::fs::File::open(path).ok()?;
        // Safety: the samples are plain bytes whatever they hold. Should
        // another program cut the file short while it is open here, reading
        // past its new end would stop this one; files in a project's media
        // folder are not expected to change under it.
        let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
        let bytes: &[u8] = &map;
        if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
        let (mut at, mut conforms) = (12, false);
        while at + 8 <= bytes.len() {
            let (id, size) = (&bytes[at..at + 4], u32_at(at + 4) as usize);
            let body = at + 8;
            if id == b"fmt " && body + 16 <= bytes.len() {
                let float = match u16_at(body) {
                    3 => true,
                    // "Extensible": the real format is at the start of the sub-format.
                    0xFFFE => size >= 26 && body + 26 <= bytes.len() && u16_at(body + 24) == 3,
                    _ => false,
                };
                conforms = float && u16_at(body + 2) == 2 && u32_at(body + 4) == sample_rate && u16_at(body + 14) == 32;
            } else if id == b"data" {
                let frames = size.min(bytes.len() - body) / 8;
                return conforms.then_some(Audio { sample_rate, frames, data: Data::Mapped { map, offset: body } });
            }
            at = body + size + size % 2;
        }
        None
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn duration(&self) -> f64 {
        self.frames as f64 / self.sample_rate as f64
    }

    pub fn is_streamed(&self) -> bool {
        matches!(self.data, Data::Mapped { .. })
    }

    /// One stereo frame; silence outside the audio.
    #[inline]
    pub fn stereo(&self, frame: i64) -> Frame {
        if frame < 0 || frame as usize >= self.frames {
            return [0.0; 2];
        }
        let i = frame as usize;
        match &self.data {
            Data::Memory(samples) => [samples[i * 2], samples[i * 2 + 1]],
            Data::Mapped { map, offset } => {
                let b = &map[offset + i * 8..offset + i * 8 + 8];
                [f32::from_le_bytes([b[0], b[1], b[2], b[3]]), f32::from_le_bytes([b[4], b[5], b[6], b[7]])]
            }
        }
    }

    /// Ask the system to have a stretch of a streamed file read in, so
    /// playing it does not have to wait for the disk.
    pub fn prefetch(&self, first: i64, frames: usize) {
        #[cfg(unix)]
        if let Data::Mapped { map, offset } = &self.data {
            let first = (first.max(0) as usize).min(self.frames);
            let frames = frames.min(self.frames - first);
            if frames > 0 {
                let _ = map.advise_range(memmap2::Advice::WillNeed, offset + first * 8, frames * 8);
            }
        }
        #[cfg(not(unix))]
        let _ = (first, frames);
    }
}

impl crate::track::Frames for Audio {
    fn frames(&self) -> usize {
        self.frames
    }

    fn stereo(&self, frame: i64) -> Frame {
        Audio::stereo(self, frame)
    }
}

/// One file in the pool, at the project's sample rate.
#[derive(Clone)]
pub struct Source {
    pub audio: Arc<Audio>,
    pub peaks: Arc<Peaks>,
    /// The notes, if the file is MIDI.
    pub notes: Option<Arc<MidiSong>>,
    /// The converted copy in the project's cache that is played in place
    /// of a file that cannot be streamed as it is.
    pub copy: Option<PathBuf>,
}

impl Source {
    fn new(audio: Audio, notes: Option<MidiSong>, copy: Option<PathBuf>) -> Source {
        Source { peaks: Arc::new(Peaks::build(&audio)), audio: Arc::new(audio), notes: notes.map(Arc::new), copy }
    }
}

/// How a project's audio is brought in: at what rate, and whether it is
/// decoded into memory or streamed from disk. Cheap to hand to a thread.
#[derive(Clone, Default)]
pub struct Loader {
    pub sample_rate: u32,
    /// Where converted copies for streaming are kept; `None` keeps
    /// everything in memory.
    cache: Option<PathBuf>,
}

/// A short, stable name for a file as it is now.
fn fingerprint(path: &Path) -> String {
    let meta = std::fs::metadata(path).ok();
    let modified = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let text = format!("{}|{}|{:?}", path.display(), meta.map_or(0, |m| m.len()), modified);
    let hash = text.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    format!("{hash:016x}")
}

impl Loader {
    pub fn streams(&self) -> bool {
        self.cache.is_some()
    }

    /// Audio (interleaved stereo at `sample_rate`) as a source held in memory.
    pub fn memory(&self, sample_rate: u32, samples: &[f32], notes: Option<MidiSong>) -> Source {
        Source::new(Audio::memory(self.sample_rate, resample(samples, sample_rate, self.sample_rate)), notes, None)
    }

    /// Read a file. MIDI files are rendered through `font`. When
    /// streaming, a file that is not already a float WAV at the project's
    /// rate is converted to one once, in the project's cache.
    pub fn open(&self, path: &Path, font: Option<&Arc<rustysynth::SoundFont>>) -> Result<Source, String> {
        let progress = AtomicU32::new(0);
        if is_project(path) {
            return Err("A project cannot be a clip in a project".into());
        } else if midi::is_midi(path) {
            let (audio, song) = midi::load(path, font, &progress)?;
            return Ok(self.memory(audio.sample_rate, &audio.samples, Some(song)));
        }
        let Some(cache) = &self.cache else {
            let audio = track::decode(path, &progress)?;
            return Ok(self.memory(audio.sample_rate, &audio.samples, None));
        };
        if let Some(audio) = Audio::map(path, self.sample_rate) {
            return Ok(Source::new(audio, None, None));
        }
        if !path.exists() {
            return Err("The file does not exist".into());
        }
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let copy = cache.join(format!("{stem}-{}.wav", fingerprint(path)));
        if let Some(audio) = Audio::map(&copy, self.sample_rate) {
            return Ok(Source::new(audio, None, Some(copy)));
        }
        let audio = track::decode(path, &progress)?;
        std::fs::create_dir_all(cache).map_err(|e| format!("Cannot create {}: {e}", cache.display()))?;
        // Written under another name first, so a half-made copy is never played.
        let partial = copy.with_extension("part");
        write_wav(&partial, self.sample_rate, &resample(&audio.samples, audio.sample_rate, self.sample_rate))?;
        std::fs::rename(&partial, &copy).map_err(|e| format!("Cannot write {}: {e}", copy.display()))?;
        let audio = Audio::map(&copy, self.sample_rate).ok_or("The converted copy cannot be read back")?;
        Ok(Source::new(audio, None, Some(copy)))
    }

    /// Save new audio (interleaved stereo at the project's rate) as a file
    /// and make a source of it.
    pub fn store(&self, path: &Path, samples: Vec<f32>) -> Result<Source, String> {
        write_wav(path, self.sample_rate, &samples)?;
        match self.streams().then(|| Audio::map(path, self.sample_rate)).flatten() {
            Some(audio) => Ok(Source::new(audio, None, None)),
            None => Ok(Source::new(Audio::memory(self.sample_rate, samples), None, None)),
        }
    }

    /// Read several files at once, on as many threads as the machine has
    /// cores. `progress` is given how many are done.
    pub fn open_all(&self, paths: &[PathBuf], font: Option<&Arc<rustysynth::SoundFont>>, progress: &(dyn Fn(usize) + Sync)) -> Vec<Result<Source, String>> {
        let results: Vec<std::sync::Mutex<Option<Result<Source, String>>>> = paths.iter().map(|_| Default::default()).collect();
        let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..threads().min(paths.len()) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = paths.get(i) else { break };
                    *results[i].lock().unwrap() = Some(self.open(path, font));
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1);
                });
            }
        });
        results.into_iter().map(|r| r.into_inner().unwrap().unwrap_or_else(|| Err("Not read".into()))).collect()
    }
}

/// How many threads heavy work is spread over.
pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get())
}

/// The audio of every file a project uses.
#[derive(Default, Clone)]
pub struct Pool {
    loader: Loader,
    sources: HashMap<PathBuf, Source>,
    /// Files that could not be read, and why.
    pub missing: Vec<(PathBuf, String)>,
}

impl Pool {
    /// A pool that holds everything in memory.
    pub fn new(sample_rate: u32) -> Pool {
        Pool { loader: Loader { sample_rate, cache: None }, ..Pool::default() }
    }

    /// A pool that streams from disk, for the project saved at `project`.
    pub fn streaming(sample_rate: u32, project: &Path) -> Pool {
        Pool { loader: Loader { sample_rate, cache: Some(cache_dir(project)) }, ..Pool::default() }
    }

    pub fn loader(&self) -> Loader {
        self.loader.clone()
    }

    pub fn get(&self, path: &Path) -> Option<&Source> {
        self.sources.get(path)
    }

    pub fn put(&mut self, path: &Path, source: Source) {
        self.missing.retain(|(p, _)| p != path);
        self.sources.insert(path.to_path_buf(), source);
    }

    /// Forget every source `keep` does not want.
    pub fn retain(&mut self, keep: impl Fn(&Path) -> bool) {
        self.sources.retain(|path, _| keep(path));
    }

    pub fn sources(&self) -> impl Iterator<Item = (&PathBuf, &Source)> {
        self.sources.iter()
    }

    /// Put audio (interleaved stereo at `sample_rate`) in the pool under a
    /// path, in memory.
    #[cfg(test)]
    pub fn insert(&mut self, path: &Path, sample_rate: u32, samples: &[f32], notes: Option<MidiSong>) -> &Source {
        self.put(path, self.loader.memory(sample_rate, samples, notes));
        &self.sources[path]
    }

    /// Load everything a project uses, noting what cannot be read.
    pub fn load_all(&mut self, project: &Project, font: Option<&Arc<rustysynth::SoundFont>>, progress: &AtomicU32) {
        let paths: Vec<PathBuf> = project.sources().into_iter().filter(|p| !self.sources.contains_key(p)).collect();
        let total = paths.len().max(1);
        let results = self.loader.open_all(&paths, font, &|done| progress.store((done * 900 / total) as u32, Ordering::Relaxed));
        for (path, result) in paths.into_iter().zip(results) {
            match result {
                Ok(source) => self.put(&path, source),
                Err(e) => self.missing.push((path, e)),
            }
        }
    }
}

/// Where the converted copies of a project's streamed files are kept.
pub fn cache_dir(project: &Path) -> PathBuf {
    media_dir(project).join("cache")
}

/// Work out a process on the part of its source a clip plays. The
/// returned job does the work (on any thread) and saves the result as a
/// new file beside the project; `repoint` then gives it to the clip.
pub fn process_clip(project: &Project, pool: &Pool, path: &Path, clip: u64, process: Process) -> Result<impl FnOnce() -> Result<Processed, String> + Send + 'static, String> {
    let sr = project.sample_rate;
    let (lane, target) = project.clip(clip).ok_or("There is no such clip")?;
    if lane.frozen.is_some() {
        return Err("That clip cannot be changed while its track is frozen".into());
    }
    let audio = pool.get(&target.source).ok_or("The clip's audio is missing")?.audio.clone();
    let first = (target.offset * sr as f64).round() as i64;
    let frames = (target.length * sr as f64).round() as i64;
    let file = new_media_path(path, "processed")?;
    let loader = pool.loader();
    Ok(move || {
        let mut buf: Vec<Frame> = (first..first + frames).map(|i| audio.stereo(i)).collect();
        match process {
            Process::Effect(effect) => effect.process(&mut buf, sr),
            Process::Reverse => buf.reverse(),
            Process::Mono => buf.iter_mut().for_each(|f| *f = [(f[0] + f[1]) * 0.5; 2]),
            Process::Stretch { .. } => {}
            Process::Normalize => {
                let peak = buf.iter().flatten().fold(0.0f32, |a, s| a.max(s.abs()));
                if peak > 1e-6 {
                    let gain = 0.98 / peak;
                    buf.iter_mut().for_each(|f| *f = [f[0] * gain, f[1] * gain]);
                }
            }
        }
        let mut samples: Vec<f32> = buf.into_iter().flatten().collect();
        let mut speed = 1.0;
        if let Process::Stretch { speed: by, semitones } = process {
            samples = crate::engine::stretched(samples, sr, by, semitones);
            speed = by;
        }
        let source = loader.store(&file, samples)?;
        Ok(Processed { file, source, speed })
    })
}

/// A clip's audio after processing.
pub struct Processed {
    pub file: PathBuf,
    pub source: Source,
    /// How many times faster it now goes by.
    pub speed: f64,
}

/// Point a clip at the processed audio made for it.
pub fn repoint(project: &mut Project, pool: &mut Pool, clip: u64, made: Processed) -> Result<(), String> {
    let Processed { file, source, speed } = made;
    pool.put(&file, source);
    let target = project.clip_mut(clip).ok_or("The clip is no longer there to take its processed audio")?;
    target.source = file;
    target.offset = 0.0;
    target.length /= speed;
    target.fade_in /= speed;
    target.fade_out /= speed;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_over_something_keeps_it_as_a_take() {
        use crate::record::Pass;
        let mut p = Project::default();
        let track = p.add_track(TrackKind::Audio);
        p.add_clip(track, Path::new("/song.wav"), 0.0, 10.0).unwrap();
        // Punch in over seconds 4 to 6.
        let over = p.place_recording(track, Path::new("/take.wav"), &[Pass { offset: 0.5, start: 4.0, length: 2.0 }]).unwrap();
        let heard = |p: &Project| {
            let mut spans: Vec<(f64, f64, bool)> =
                p.tracks[0].clips.iter().filter(|c| !c.muted).map(|c| (c.start, c.end(), c.source.ends_with("take.wav"))).collect();
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            spans
        };
        assert_eq!(heard(&p), [(0.0, 4.0, false), (4.0, 6.0, true), (6.0, 10.0, false)]);
        assert_eq!(p.clip(over).unwrap().1.offset, 0.5);
        assert_eq!(p.take_number(over), Some((2, 2)));
        p.switch_take(over, 1);
        assert_eq!(heard(&p), [(0.0, 4.0, false), (4.0, 6.0, false), (6.0, 10.0, false)]);

        // Round a loop: a take for each time, the last whole one in use.
        let track = p.add_track(TrackKind::Audio);
        let passes: Vec<Pass> = [(0.0, 4.0), (4.0, 4.0), (8.0, 1.0)].map(|(offset, length)| Pass { offset, start: 2.0, length }).to_vec();
        let used = p.place_recording(track, Path::new("/loop.wav"), &passes).unwrap();
        assert_eq!((p.take_number(used), p.clip(used).unwrap().1.offset), (Some((2, 3)), 4.0));
        // Beside what is there, it is just a clip.
        let after = p.place_recording(track, Path::new("/loop.wav"), &[Pass { offset: 0.0, start: 6.0, length: 1.0 }]).unwrap();
        assert_eq!(p.take_number(after), None);
    }

    fn project_with_clip(length: f64) -> (Project, u64, u64) {
        let mut project = Project::default();
        let track = project.add_track(TrackKind::Audio);
        let clip = project.add_clip(track, Path::new("/audio/a.wav"), 1.0, length).unwrap();
        (project, track, clip)
    }

    #[test]
    fn split_cut_duplicate_and_move() {
        let (mut project, track, clip) = project_with_clip(4.0);
        project.clip_mut(clip).unwrap().fade_out = 0.5;
        let second = project.split(clip, 2.0).unwrap();
        let (a, b) = (project.clip(clip).unwrap().1.clone(), project.clip(second).unwrap().1.clone());
        assert_eq!((a.start, a.length, a.offset, a.fade_out), (1.0, 1.0, 0.0, 0.0));
        assert_eq!((b.start, b.length, b.offset, b.fade_out), (2.0, 3.0, 1.0, 0.5));
        assert!(project.split(clip, 0.5).is_none() && project.split(clip, 2.0).is_none());

        // Cutting 2.5..3.5 leaves 2..2.5 and 3.5..5 of the second part.
        project.cut_range(track, 2.5, 3.5);
        let mut spans: Vec<(f64, f64)> = project.tracks[0].clips.iter().map(|c| (c.start, c.end())).collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(spans, vec![(1.0, 2.0), (2.0, 2.5), (3.5, 5.0)]);
        assert_eq!(project.length(), 5.0);

        let copy = project.duplicate(clip).unwrap();
        assert_eq!(project.clip(copy).unwrap().1.start, 2.0);
        let other = project.add_track(TrackKind::Audio);
        let midi = project.add_track(TrackKind::Midi);
        project.move_to_track(copy, midi);
        assert_eq!(project.clip(copy).unwrap().0.id, track);
        project.move_to_track(copy, other);
        assert_eq!(project.clip(copy).unwrap().0.id, other);
        // A frozen track's clips stay as they are.
        project.track_mut(other).unwrap().frozen = Some("/f.wav".into());
        project.remove_clip(copy);
        assert!(project.clip(copy).is_some() && project.clip_mut(copy).is_none());
    }

    fn spans(project: &Project, track: u64) -> Vec<(f64, f64, f64)> {
        let mut spans: Vec<_> = project.track(track).unwrap().clips.iter().map(|c| (c.start, c.end(), c.offset)).collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        spans
    }

    #[test]
    fn stretches_of_time_are_removed_opened_kept_and_pasted() {
        // One clip from 1 to 5, another track with one from 0 to 6.
        let (mut project, track, _) = project_with_clip(4.0);
        let other = project.add_track(TrackKind::Audio);
        project.add_clip(other, Path::new("/audio/b.wav"), 0.0, 6.0).unwrap();
        let start = project.clone();

        project.ripple_delete(&[track, other], 2.0, 3.0);
        assert_eq!(spans(&project, track), [(1.0, 2.0, 0.0), (2.0, 4.0, 2.0)]);
        assert_eq!(spans(&project, other), [(0.0, 2.0, 0.0), (2.0, 5.0, 3.0)]);

        let mut project = start.clone();
        project.insert_gap(&[track], 2.0, 1.5);
        assert_eq!(spans(&project, track), [(1.0, 2.0, 0.0), (3.5, 6.5, 1.0)]);
        assert_eq!(spans(&project, other), [(0.0, 6.0, 0.0)]);

        let mut project = start.clone();
        project.crop(&[track, other], 2.0, 4.0);
        assert_eq!(spans(&project, track), [(0.0, 2.0, 1.0)]);
        assert_eq!(spans(&project, other), [(0.0, 2.0, 2.0)]);

        // Copied from both tracks and pasted from the second down: there is
        // no track below that, so one is made.
        let copied = start.copy_range(&[track, other], 0.5, 2.0);
        assert_eq!((copied.length, copied.tracks.len()), (1.5, 2));
        let mut project = start.clone();
        assert_eq!(project.paste(&copied, Some(other), 10.0).len(), 2);
        assert_eq!(project.tracks.len(), 3);
        assert_eq!(spans(&project, other), [(0.0, 6.0, 0.0), (10.5, 11.5, 0.0)]);
        assert_eq!(spans(&project, project.tracks[2].id), [(10.0, 11.5, 0.5)]);
        // The original is untouched by copying.
        assert_eq!(spans(&start, track), [(1.0, 5.0, 0.0)]);
    }

    #[test]
    fn takes_are_split_moved_and_chosen_together() {
        let (mut project, track, first) = project_with_clip(4.0);
        let second = project.add_clip(track, Path::new("/audio/take2.wav"), 1.0, 4.0).unwrap();
        for id in [first, second] {
            project.clip_mut(id).unwrap().take = 7;
        }
        project.clip_mut(first).unwrap().muted = true;
        assert_eq!(project.take_number(second), Some((2, 2)));

        // Split the stack, and choose the first take for the second half only.
        let half = project.split(second, 3.0).unwrap();
        assert_eq!((project.take_number(second), project.take_number(half)), (Some((2, 2)), Some((2, 2))));
        let chosen = project.switch_take(half, 1).unwrap();
        let heard: Vec<(f64, &Path)> = project.tracks[0].clips.iter().filter(|c| !c.muted).map(|c| (c.start, c.source.as_path())).collect();
        assert_eq!(heard, [(1.0, Path::new("/audio/take2.wav")), (3.0, Path::new("/audio/a.wav"))]);

        // Moving one moves what is behind it; deleting a take leaves the other.
        project.move_clip(chosen, 6.0);
        assert!(project.tracks[0].clips.iter().filter(|c| c.start == 6.0).count() == 2);
        let left = project.delete_take(chosen).unwrap();
        assert_eq!((project.take_number(left), project.clip(left).unwrap().1.hidden()), (None, false));
        assert!(project.delete_take(left).is_none() && project.clip(left).is_some());
        project.remove_clip(second);
        assert_eq!(project.tracks[0].clips.len(), 1);
    }

    #[test]
    fn a_split_heals_and_tracks_are_copied_and_reordered() {
        let (mut project, track, clip) = project_with_clip(4.0);
        project.clip_mut(clip).unwrap().fade_out = 0.25;
        let second = project.split(clip, 3.0).unwrap();
        assert!(!project.heal(second) && project.heal(clip));
        assert_eq!(spans(&project, track), [(1.0, 5.0, 0.0)]);
        assert_eq!(project.clip(clip).unwrap().1.fade_out, 0.25);

        let copy = project.duplicate_track(track).unwrap();
        assert_ne!(project.track(copy).unwrap().clips[0].id, clip);
        project.shift_track(copy, -1);
        assert_eq!(project.tracks[0].id, copy);
        project.shift_track(copy, -1);
        assert_eq!(project.tracks[0].id, copy);
    }

    #[test]
    fn renaming_takes_the_media_along() {
        let dir = std::env::temp_dir().join(format!("woodshed-rename-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join("Recording 1.woodshed"), dir.join("Blues in E.woodshed"));
        let (mut project, track, _) = project_with_clip(2.0);
        let take = new_media_path(&old, "take").unwrap();
        project.add_clip(track, &take, 0.0, 1.0);
        project.save(&old).unwrap();
        rename(&old, &new).unwrap();
        let project = Project::load(&new).unwrap();
        assert_eq!(project.tracks[0].clips[1].source, dir.join("Blues in E.media/take-1.wav"));
        assert!(project.tracks[0].clips[1].source.exists() && !old.exists());
        assert_eq!(project.tracks[0].clips[0].source, Path::new("/audio/a.wav"));
        // Never over another project.
        project.save(&old).unwrap();
        assert!(rename(&old, &new).is_err() && old.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crossfade_fits_the_overlap() {
        let (mut project, track, first) = project_with_clip(4.0);
        let second = project.add_clip(track, Path::new("/audio/b.wav"), 4.0, 3.0).unwrap();
        assert!(project.crossfade(second));
        assert_eq!(project.clip(first).unwrap().1.fade_out, 1.0);
        assert_eq!(project.clip(second).unwrap().1.fade_in, 1.0);
        // Equal power: the two gains' squares sum to one all the way through.
        let (a, b) = (project.clip(first).unwrap().1, project.clip(second).unwrap().1);
        for t in [4.0, 4.25, 4.5, 4.9] {
            let (ga, gb) = (a.fade_gain(t - a.start), b.fade_gain(t - b.start));
            assert!((ga * ga + gb * gb - 1.0).abs() < 1e-5, "at {t}: {ga} {gb}");
        }
        assert!(!project.crossfade(999));
    }

    #[test]
    fn saves_relative_paths_and_loads_them_back() {
        let dir = std::env::temp_dir().join(format!("woodshed-project-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.woodshed");
        let (mut project, track, _) = project_with_clip(2.0);
        let inside = new_media_path(&path, "rec").unwrap();
        assert_eq!(inside, dir.join("song.media/rec-1.wav"));
        let samples: Vec<f32> = (0..9600).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        write_wav(&inside, 48000, &samples).unwrap();
        project.add_clip(track, &inside, 0.0, 0.1).unwrap();
        project.add_bus();
        project.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"song.media/rec-1.wav\"") && text.contains("\"/audio/a.wav\""));
        assert_eq!(Project::load(&path).unwrap(), project);

        // The WAV reads back, resampled to the pool's rate; the other file is reported missing.
        let mut pool = Pool::new(24000);
        pool.load_all(&project, None, &AtomicU32::new(0));
        let source = pool.get(&inside).unwrap();
        assert_eq!(source.audio.frames(), 2400);
        assert!((source.audio.stereo(100)[0] - samples[400]).abs() < 1e-3);
        assert_eq!(pool.missing.len(), 1);

        // Reversing a clip in place writes a new file and re-points the clip.
        // Streamed and in memory give the same audio.
        for streamed in [false, true] {
            let mut project = project.clone();
            let mut pool = if streamed { Pool::streaming(48000, &path) } else { Pool::new(48000) };
            pool.load_all(&project, None, &AtomicU32::new(0));
            assert_eq!(pool.get(&inside).unwrap().audio.is_streamed(), streamed);
            let clip = project.tracks[0].clips[1].id;
            project.clip_mut(clip).unwrap().offset = 0.05;
            project.clip_mut(clip).unwrap().length = 0.05;
            let made = process_clip(&project, &pool, &path, clip, Process::Reverse).unwrap()().unwrap();
            repoint(&mut project, &mut pool, clip, made).unwrap();
            let changed = project.clip(clip).unwrap().1.clone();
            assert_eq!(changed.offset, 0.0);
            assert!(changed.source.starts_with(dir.join("song.media")));
            let audio = &pool.get(&changed.source).unwrap().audio;
            assert_eq!((audio.frames(), audio.is_streamed()), (2400, streamed));
            assert_eq!((audio.stereo(0), audio.stereo(2400), audio.stereo(-1)), ([samples[9598], samples[9599]], [0.0; 2], [0.0; 2]));
            let made = process_clip(&project, &pool, &path, clip, Process::Normalize).unwrap()().unwrap();
            repoint(&mut project, &mut pool, clip, made).unwrap();
            let audio = &pool.get(&project.clip(clip).unwrap().1.source).unwrap().audio;
            let peak = (0..2400).flat_map(|i| audio.stereo(i)).fold(0.0f32, |a, s| a.max(s.abs()));
            assert!((peak - 0.98).abs() < 1e-4);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn streams_only_what_needs_no_decoding_and_converts_the_rest_once() {
        let dir = std::env::temp_dir().join(format!("woodshed-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.join("song.woodshed");
        let samples: Vec<f32> = (0..9600).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        // A file at another rate is converted into the cache, and found there the next time.
        let other = dir.join("other rate.wav");
        write_wav(&other, 24000, &samples).unwrap();
        assert!(Audio::map(&other, 48000).is_none() && Audio::map(&other, 24000).is_some());
        let loader = Pool::streaming(48000, &project).loader();
        let source = loader.open(&other, None).unwrap();
        let copy = source.copy.clone().unwrap();
        assert!(copy.starts_with(cache_dir(&project)) && source.audio.is_streamed());
        assert_eq!(source.audio.frames(), 9600);
        assert!((source.audio.stereo(200)[0] - samples[200]).abs() < 1e-3);
        let made = std::fs::metadata(&copy).unwrap().modified().unwrap();
        assert_eq!(loader.open(&other, None).unwrap().copy, Some(copy.clone()));
        assert_eq!(std::fs::metadata(&copy).unwrap().modified().unwrap(), made);
        // Several at once, in order, with what cannot be read reported.
        let results = loader.open_all(&[other.clone(), dir.join("nothing.wav"), other.clone()], None, &|_| {});
        assert!(results[0].is_ok() && results[1].is_err() && results[2].is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }
}
