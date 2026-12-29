//! Edit mode: the multitrack timeline, the mixer and the inspector of a
//! project. The project plays through a live mixer in the audio engine,
//! which is given every change as it is made; the mixdown that play mode
//! shows is made again in the background when things have settled. Slow
//! work (reading files, processing, freezing, saving takes) runs on other
//! threads and is applied here when done.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, FontId, PointerButton, Pos2, Rangef, Rect,
    RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder,
};

use crate::actions::Action;
use crate::analysis::Peaks;
use crate::app::{format_time, slider, App, Mode, ACCENT, BOOKMARK, LOOP};
use crate::effects::{db_to_gain, Effect};
use crate::mix;
use crate::project::{self, Clip, Clipboard, FadeShape, Output, Pool, Process, Project, Slot, Strip, TrackKind};
use crate::record::{self, Channels, Input, Monitor};
use crate::session::{Channel, LoopMode};
use crate::takes::Recording;
use crate::track::Track;

/// Sizes that differ between the mouse and the touch screen's layout.
struct Sizes {
    /// The track headers' width.
    header: f32,
    ruler: f32,
    /// How near a clip's edge counts as on it.
    grab: f32,
    /// The squares at a clip's top that its fades are dragged by.
    handle: f32,
}

const MOUSE: Sizes = Sizes { header: 176.0, ruler: 24.0, grab: 6.0, handle: 9.0 };
const TOUCH: Sizes = Sizes { header: 88.0, ruler: 36.0, grab: 18.0, handle: 24.0 };

/// A track row's height, by default and at its smallest and largest.
pub const TRACK_HEIGHT: f32 = 74.0;
const MIN_TRACK_HEIGHT: f32 = 30.0;
const MAX_TRACK_HEIGHT: f32 = 320.0;
pub const RECORD: Color32 = Color32::from_rgb(230, 70, 70);

/// Which channel of the mixer the inspector shows.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Selected {
    Track(u64),
    Bus(u64),
    #[default]
    Master,
}

/// What a drag on the timeline is doing.
#[derive(Clone, Copy)]
enum Grab {
    None,
    Move { clip: u64, grab: f64 },
    TrimStart { clip: u64 },
    TrimEnd { clip: u64 },
    FadeIn { clip: u64 },
    FadeOut { clip: u64 },
    Scrub,
    Select { anchor: f64 },
    Pan,
}

/// What a background job hands back: the change to make with its result.
pub type Done = Box<dyn FnOnce(&mut Editing) -> Result<(), String> + Send>;

struct Task {
    label: String,
    rx: Receiver<Done>,
}

/// An open project and everything edit mode keeps about it.
pub struct Editing {
    pub project: Project,
    pub path: PathBuf,
    pub pool: Pool,
    /// The project as last saved, and the top of the undo history.
    settled: Project,
    /// The project as last mixed down.
    mixed: Project,
    /// The project the audio engine's live mixer was built from.
    pushed: Option<Project>,
    /// The pool has changed since then.
    pub repush: bool,
    /// When the project last changed, by the interface's clock.
    changed_at: f64,
    /// A mixdown being made in the background.
    mixing: Option<Receiver<(Track, Peaks)>>,
    /// Work going on in the background.
    tasks: Vec<Task>,
    /// Each channel's level, as the live mixer reports it and as shown.
    levels: Vec<(u64, f32)>,
    meters: HashMap<u64, f32>,
    /// How far down the track list is scrolled.
    scroll: f32,
    /// The audio inputs there are, once asked for.
    inputs: Option<Vec<Input>>,
    scanning: bool,
    /// The files in use when unused ones were last cleaned up.
    kept: Option<Vec<PathBuf>>,
    prefetched: Option<f64>,
    /// Play mode's spectrogram is of an older mixdown.
    pub stale: bool,
    undo: Vec<Project>,
    redo: Vec<Project>,
    /// The change waiting to be mixed down is an undo or redo.
    stepped: bool,
    pub selected_clip: Option<u64>,
    pub selected: Selected,
    grab: Grab,
    /// The project as it was when the drag began, to go back to if it
    /// turns out to be a pinch.
    before_grab: Option<Project>,
    pub recording: Option<Recording>,
    /// The input being listened to for its level, and the level shown.
    pub monitor: Option<(Result<Monitor, String>, f32)>,
    pub monitor_wanted: bool,
    pub snap: bool,
    /// Edits of a stretch of time are made on every track, not just the
    /// selected one.
    pub all_tracks: bool,
    /// Dragging over the tracks selects a stretch of time (for want of a
    /// Ctrl key on a touch screen).
    pub range_tool: bool,
    pub clipboard: Option<Clipboard>,
    /// How far the touch screen's drag has yet to scroll the tracks.
    scroll_by: f32,
    /// A track to scroll into view.
    pub reveal: Option<u64>,
    /// Where each track's lane was drawn on the last frame.
    lanes: Vec<(u64, Rect)>,
    /// The track a wheel gesture is resizing, and when it last did, so
    /// that the gesture stays on it as it shrinks from under the pointer.
    resizing: Option<(u64, f64)>,
    /// The effect being set up to apply to a clip in place.
    in_place: Effect,
    /// The speed (in percent) and pitch being set up in the same way.
    stretch: (f64, f64),
}

impl Editing {
    pub fn new(project: Project, pool: Pool, path: PathBuf) -> Editing {
        Editing {
            settled: project.clone(),
            mixed: project.clone(),
            pushed: None,
            repush: false,
            changed_at: 0.0,
            project,
            path,
            pool,
            stale: false,
            mixing: None,
            tasks: Vec::new(),
            levels: Vec::new(),
            meters: HashMap::new(),
            scroll: 0.0,
            inputs: None,
            scanning: false,
            kept: None,
            prefetched: None,
            undo: Vec::new(),
            redo: Vec::new(),
            stepped: false,
            selected_clip: None,
            selected: Selected::Master,
            grab: Grab::None,
            before_grab: None,
            recording: None,
            monitor: None,
            monitor_wanted: false,
            snap: true,
            all_tracks: false,
            range_tool: false,
            clipboard: None,
            scroll_by: 0.0,
            reveal: None,
            lanes: Vec::new(),
            resizing: None,
            in_place: Effect::KINDS[0],
            stretch: (100.0, 0.0),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty() && !self.is_recording()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty() && !self.is_recording()
    }

    pub fn meter(&self, channel: u64) -> f32 {
        self.meters.get(&channel).copied().unwrap_or(0.0)
    }

    /// Whether the mixdown play mode shows is behind the project.
    pub fn mixdown_pending(&self) -> bool {
        self.mixing.is_some() || self.project != self.mixed
    }

    /// What is going on in the background, for the toolbar.
    pub fn working(&self) -> Option<String> {
        match &self.tasks[..] {
            [] => None,
            [task] => Some(format!("{}…", task.label)),
            [task, rest @ ..] => Some(format!("{}… (+{})", task.label, rest.len())),
        }
    }

    /// Run `work` on another thread; what it returns is applied to the
    /// project when it is done.
    pub fn spawn(&mut self, label: impl Into<String>, work: impl FnOnce() -> Done + Send + 'static) {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        self.tasks.push(Task { label: label.into(), rx });
    }

    /// Apply the results of background work that has finished (all of it,
    /// waiting, if `wait`). Returns what went wrong.
    fn collect(&mut self, wait: bool) -> Vec<String> {
        let mut problems = Vec::new();
        let mut i = 0;
        while i < self.tasks.len() {
            let result = if wait { self.tasks[i].rx.recv().map_err(|_| TryRecvError::Disconnected) } else { self.tasks[i].rx.try_recv() };
            let done = match result {
                Err(TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Ok(done) => done(self),
                Err(TryRecvError::Disconnected) => Err(format!("{} stopped unexpectedly", self.tasks[i].label)),
            };
            self.tasks.remove(i);
            self.repush = true;
            problems.extend(done.err());
        }
        problems
    }

    /// Finish what is under way and save, before the project is let go of.
    pub fn close(&mut self) -> Result<(), String> {
        let problems = self.collect(true);
        self.project.save(&self.path)?;
        if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
    }

    /// The mixer for the project as it stands. What is on a track being
    /// recorded to is left out: one does not want to hear the last take
    /// while playing the next.
    pub fn build_live(&self) -> mix::Live {
        let Some(recording) = &self.recording else { return mix::Live::build(&self.project, &self.pool, self.pushed.as_ref()) };
        let mut heard = self.project.clone();
        heard.tracks.iter_mut().filter(|t| recording.wave(t.id).is_some()).for_each(|t| t.clips.clear());
        mix::Live::build(&heard, &self.pool, self.pushed.as_ref())
    }

    /// Have the system read in the streamed audio that is about to play.
    fn prefetch(&self, pos: f64, seconds: f64) {
        let sr = self.project.sample_rate as f64;
        for lane in &self.project.tracks {
            if let Some(source) = lane.frozen.as_deref().and_then(|p| self.pool.get(p)) {
                source.audio.prefetch((pos * sr) as i64, (seconds * sr) as usize);
                continue;
            }
            for clip in lane.clips.iter().filter(|c| c.start < pos + seconds && c.end() > pos) {
                if let Some(source) = self.pool.get(&clip.source) {
                    let from = (pos - clip.start).max(0.0) + clip.offset;
                    source.audio.prefetch((from * sr) as i64, (seconds * sr) as usize);
                }
            }
        }
    }

    /// Delete the audio files in the project's media folder that nothing
    /// uses: neither the project nor any state undo or redo can reach.
    fn clean_media(&mut self) {
        let states = [&self.project, &self.settled, &self.mixed].into_iter().chain(&self.undo).chain(&self.redo);
        let copied = self.clipboard.iter().flat_map(|c| &c.tracks).flat_map(|t| &t.2).map(|c| c.source.clone());
        let mut kept: Vec<PathBuf> = states.flat_map(|p| p.sources()).chain(copied).collect();
        kept.sort();
        kept.dedup();
        if self.kept.as_ref() == Some(&kept) {
            return;
        }
        self.pool.retain(|path| kept.binary_search_by(|k| k.as_path().cmp(path)).is_ok());
        let copies: Vec<PathBuf> = self.pool.sources().filter_map(|(_, s)| s.copy.clone()).collect();
        for dir in [project::media_dir(&self.path), project::cache_dir(&self.path)] {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for file in entries.flatten().map(|e| e.path()) {
                let ours = file.is_file() && file.extension().is_some_and(|e| e == "wav" || e == "part");
                if ours && kept.binary_search(&file).is_err() && !copies.contains(&file) {
                    let _ = std::fs::remove_file(&file);
                }
            }
        }
        self.kept = Some(kept);
    }

    /// How far the timeline can be scrolled: some way past the last clip.
    pub fn view_limit(&self) -> f64 {
        (self.project.length() + 30.0).max(60.0)
    }

    pub fn selected_track(&self) -> Option<u64> {
        match self.selected {
            Selected::Track(id) if self.project.track(id).is_some() => Some(id),
            _ => None,
        }
    }

    fn strip_mut(&mut self) -> Option<(&mut Strip, bool)> {
        match self.selected {
            Selected::Track(id) => self.project.track_mut(id).map(|t| {
                let frozen = t.frozen.is_some();
                (&mut t.strip, frozen)
            }),
            Selected::Bus(id) => self.project.buses.iter_mut().find(|b| b.id == id).map(|b| (&mut b.strip, false)),
            Selected::Master => Some((&mut self.project.master, false)),
        }
    }

    pub fn undo(&mut self) {
        if let Some(previous) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.project, previous));
            self.stepped = true;
        }
    }

    pub fn redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.project, next));
            self.stepped = true;
        }
    }

    /// The nearest time to `t` worth snapping to, within `reach` seconds:
    /// a clip's edge (other than those of `except`), one of `others`, or a
    /// line of the grid (every `grid` seconds). Else just `t`.
    fn snapped(&self, t: f64, except: Option<u64>, others: &[f64], grid: Option<f64>, reach: f64) -> f64 {
        if !self.snap {
            return t;
        }
        let group = except.and_then(|id| self.project.clip(id)).map_or(0, |(_, c)| c.take);
        let clips = self.project.tracks.iter().flat_map(|t| &t.clips).filter(|c| Some(c.id) != except && !c.hidden() && (group == 0 || c.take != group));
        let edges = clips.flat_map(|c| [c.start, c.end()]).chain([0.0]).chain(others.iter().copied());
        let points = edges.chain(grid.map(|step| (t / step).round() * step));
        points.filter(|p| (p - t).abs() < reach).min_by(|a, b| (a - t).abs().total_cmp(&(b - t).abs())).unwrap_or(t)
    }

    /// Seconds between the grid's lines when a point on screen is
    /// `per_point` seconds: beats, or bars where those would crowd.
    fn grid_step(&self, per_point: f64) -> f64 {
        let (beat, bar) = (self.project.beat(), self.project.beat() * self.project.beats.max(1) as f64);
        if beat / per_point >= 12.0 {
            return beat;
        }
        (0..12).map(|n| bar * (1u32 << n) as f64).find(|step| step / per_point >= 12.0).unwrap_or(bar * 4096.0)
    }

    /// Put files on the timeline as clips: the first on `track` (or a new
    /// one of the right kind), each of the others on a track of its own.
    /// The files are read in the background, several at a time.
    fn add_files(&mut self, files: Vec<PathBuf>, track: Option<u64>, start: f64, font: Option<Arc<rustysynth::SoundFont>>) {
        let mut fresh: Vec<PathBuf> = files.iter().filter(|f| self.pool.get(f).is_none()).cloned().collect();
        fresh.sort();
        fresh.dedup();
        let loader = self.pool.loader();
        let label = if files.len() == 1 { "Importing a file".to_owned() } else { format!("Importing {} files", files.len()) };
        self.spawn(label, move || {
            let opened = loader.open_all(&fresh, font.as_ref(), &|_| {});
            Box::new(move |edit: &mut Editing| {
                let mut problems = Vec::new();
                for (file, result) in fresh.iter().zip(opened) {
                    match result {
                        Ok(source) => edit.pool.put(file, source),
                        Err(e) => problems.push(format!("{}: {e}", file.file_name().unwrap_or_default().to_string_lossy())),
                    }
                }
                let mut track = track;
                for file in &files {
                    let Some(source) = edit.pool.get(file) else { continue };
                    let (length, kind) = (source.audio.duration(), if source.notes.is_some() { TrackKind::Midi } else { TrackKind::Audio });
                    let fits = |id: &u64| edit.project.track(*id).is_some_and(|t| t.kind == kind && t.frozen.is_none());
                    let target = match track.take().filter(fits) {
                        Some(id) => id,
                        None => {
                            let id = edit.project.add_track(kind);
                            let name = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                            edit.project.track_mut(id).unwrap().strip.name = name;
                            id
                        }
                    };
                    edit.selected_clip = edit.project.add_clip(target, file, start, length);
                    edit.selected = Selected::Track(target);
                }
                if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
            })
        });
    }
}

/// A colour for each track, by its place in the list.
pub fn track_colour(index: usize) -> Color32 {
    const COLOURS: [[u8; 3]; 8] =
        [[96, 150, 220], [220, 150, 70], [110, 190, 120], [210, 100, 120], [160, 130, 220], [200, 190, 90], [90, 190, 190], [210, 130, 190]];
    let [r, g, b] = COLOURS[index % COLOURS.len()];
    Color32::from_rgb(r, g, b)
}

/// A small on/off button, lit in `colour` when on.
fn toggle(ui: &mut Ui, on: &mut bool, text: &str, colour: Color32, hint: &str) -> bool {
    let label = if *on { RichText::new(text).color(Color32::BLACK).strong() } else { RichText::new(text) };
    let mut button = egui::Button::new(label).min_size(vec2(22.0, 18.0));
    if *on {
        button = button.fill(colour);
    }
    let clicked = ui.add(button).on_hover_text(hint).clicked();
    if clicked {
        *on = !*on;
    }
    clicked
}

pub fn volume_slider(ui: &mut Ui, db: &mut f32, vertical: bool) {
    slider(ui, db, 0.0, |v| {
        let s = egui::Slider::new(v, -60.0..=12.0).suffix(" dB").fixed_decimals(1);
        if vertical { s.vertical() } else { s }
    })
    .on_hover_text("Volume. Double-click for 0 dB");
}

/// Controls for an effect's parameters. Returns whether anything changed.
fn effect_params(ui: &mut Ui, effect: &mut Effect) {
    let defaults = Effect::KINDS.iter().find(|k| k.name() == effect.name()).copied().unwrap_or(*effect);
    let mut default = defaults;
    let default_values: Vec<f32> = default.params().iter().map(|p| *p.value).collect();
    for (param, default) in effect.params().into_iter().zip(default_values) {
        let (name, range, unit, log) = (param.name, param.range, param.unit, param.logarithmic);
        slider(ui, param.value, default, |v| egui::Slider::new(v, range).suffix(unit).logarithmic(log).text(name));
    }
}

impl App {
    /// Switch between play and edit mode.
    pub fn set_mode(&mut self, mode: Mode) {
        if mode == Mode::Play {
            self.stop_recording();
        }
        self.mode = mode;
        self.clamp_view();
    }

    /// Make a project beside the open audio file, with the file as the one
    /// clip of its first track, and open it for editing.
    pub fn make_project(&mut self, ctx: &egui::Context) {
        let Some(loaded) = &self.loaded else { return };
        let source = loaded.track.path.clone();
        let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Project".into());
        let dir = if self.touch_on() { crate::touch::projects_dir() } else { source.parent().unwrap_or(Path::new(".")).to_path_buf() };
        let path = (1..)
            .map(|n| dir.join(if n == 1 { format!("{stem}.{}", project::EXTENSION) } else { format!("{stem} {n}.{}", project::EXTENSION) }))
            .find(|p| !p.exists())
            .unwrap();
        let mut new = Project { sample_rate: loaded.track.sample_rate, ..Project::default() };
        let kind = if loaded.midi.is_some() { TrackKind::Midi } else { TrackKind::Audio };
        let track = new.add_track(kind);
        new.track_mut(track).unwrap().strip.name = stem;
        new.add_clip(track, &source, 0.0, loaded.track.duration());
        if self.touch_on() {
            // There to record along with.
            let mine = new.add_track(TrackKind::Audio);
            let mine = new.track_mut(mine).unwrap();
            (mine.strip.name, mine.armed) = ("My take".into(), true);
        }
        match new.save(&path) {
            Ok(()) => {
                self.enter_edit = true;
                self.open(&path, ctx);
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Keep everything that follows from the project up to date with it:
    /// the live mixer at once; the undo history and the saved file when
    /// the pointer is idle (so a drag is one step); the mixdown, in the
    /// background, when play mode needs it or nothing is playing.
    pub fn settle_project(&mut self, ctx: &egui::Context) {
        let idle = !ctx.egui_is_using_pointer() && !ctx.text_edit_focused();
        let now = ctx.input(|i| i.time);
        let (mode, pos, playing, clean) = (self.mode, self.pos, self.playing, self.settings.clean_media);
        let Some(edit) = self.edit.as_mut() else {
            let mut engine = self.engine.lock().unwrap();
            engine.set_live_on(false);
            let old = engine.set_live(None);
            drop(engine);
            drop(old);
            return;
        };
        let mut problems = edit.collect(false);
        if let Some((track, peaks)) = edit.mixing.as_ref().and_then(|rx| rx.try_recv().ok()) {
            edit.mixing = None;
            edit.stale = true;
            if let Some(loaded) = self.loaded.as_mut() {
                let track = Arc::new(track);
                self.engine.lock().unwrap().replace_track(track.clone());
                loaded.peaks = Arc::new(peaks);
                loaded.track = track;
            }
        }

        // The live mixer hears of every change straight away.
        let changed = edit.pushed.as_ref() != Some(&edit.project);
        let live = (changed || edit.repush).then(|| edit.build_live());
        let live_playing;
        {
            let mut engine = self.engine.lock().unwrap();
            engine.set_live_on(mode == Mode::Edit);
            let old = live.map(|live| engine.set_live(Some(live)));
            engine.live_levels(&mut edit.levels);
            live_playing = engine.live_active() && engine.is_playing();
            drop(engine);
            // The old mixer is disposed of here, not while the audio thread waits.
            drop(old);
        }
        if changed {
            edit.pushed = Some(edit.project.clone());
            edit.changed_at = now;
        }
        edit.repush = false;
        edit.meters.values_mut().for_each(|m| *m *= 0.86);
        for (id, level) in &edit.levels {
            let meter = edit.meters.entry(*id).or_default();
            *meter = meter.max(*level);
        }
        if live_playing && edit.prefetched.is_none_or(|at| (pos - at).abs() > 2.0) {
            edit.prefetch(pos, 6.0);
            edit.prefetched = Some(pos);
        }

        if idle && edit.project != edit.settled {
            let before = std::mem::replace(&mut edit.settled, edit.project.clone());
            // Undo and redo move through the history themselves; anything else is a new step.
            if !std::mem::take(&mut edit.stepped) {
                edit.undo.push(before);
                edit.redo.clear();
            }
            problems.extend(edit.project.save(&edit.path).err());
        }

        // Play mode shows the mixdown, and other speeds play it, so there
        // it is wanted at once; while editing, it waits for a quiet moment.
        let wanted = mode == Mode::Play || (!live_playing && (!playing || now - edit.changed_at > 0.5));
        if idle && wanted && edit.mixing.is_none() && edit.project != edit.mixed && (mode == Mode::Play || now - edit.changed_at > 0.5) {
            edit.mixed = edit.project.clone();
            let (project, pool, path) = (edit.project.clone(), edit.pool.clone(), edit.path.clone());
            let (tx, rx) = channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let samples = mix::render(&project, &pool);
                let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let track = Track { path, name, sample_rate: project.sample_rate, samples };
                let peaks = Peaks::build(&track);
                let _ = tx.send((track, peaks)).map(|_| ctx.request_repaint());
            });
            edit.mixing = Some(rx);
        }
        if clean && idle && edit.tasks.is_empty() && edit.recording.is_none() && edit.project == edit.settled {
            edit.clean_media();
        }
        if !edit.tasks.is_empty() || edit.mixdown_pending() || edit.meters.values().any(|m| *m > 1e-4) {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        if !problems.is_empty() {
            self.error = Some(problems.join("; "));
        }
        self.clamp_view();
    }

    /// Files dropped on the window, or chosen with "Add clip", become clips.
    pub fn add_clips(&mut self, files: Vec<PathBuf>, ctx: &egui::Context) {
        let (pos, font) = (self.pos, self.soundfont.clone());
        let (view_start, view_span) = (self.view.start, self.view.span);
        let Some(edit) = self.edit.as_mut() else { return };
        // On the lane under the pointer, if there is one; else the selected track at the playhead.
        let pointer = ctx.input(|i| i.pointer.latest_pos());
        let under = pointer.and_then(|p| edit.lanes.iter().find(|(_, r)| r.contains(p)).map(|(id, r)| (*id, *r, p)));
        let (track, start) = match under {
            Some((id, rect, p)) => (Some(id), view_start + ((p.x - rect.left()) / rect.width()) as f64 * view_span),
            None => (edit.selected_track(), pos),
        };
        edit.add_files(files, track, start.max(0.0), font);
    }

    /// A track row's height.
    fn track_height(&self, id: u64) -> f32 {
        let shared = self.settings.track_height;
        let own = self.session.track_heights.get(&id).filter(|_| self.settings.independent_track_heights);
        own.copied().unwrap_or(shared).clamp(MIN_TRACK_HEIGHT, MAX_TRACK_HEIGHT)
    }

    /// Change the height of one track, if tracks have heights of their own,
    /// or else of all of them.
    fn resize_tracks(&mut self, track: Option<u64>, change: impl Fn(f32) -> f32) {
        let size = |h: f32| change(h).clamp(MIN_TRACK_HEIGHT, MAX_TRACK_HEIGHT);
        let independent = self.settings.independent_track_heights;
        match track.filter(|_| independent) {
            Some(id) => {
                let height = size(self.track_height(id));
                self.session.track_heights.insert(id, height);
                self.touch_session();
            }
            None => {
                self.settings.track_height = size(self.settings.track_height.clamp(MIN_TRACK_HEIGHT, MAX_TRACK_HEIGHT));
                if independent && !self.session.track_heights.is_empty() {
                    for height in self.session.track_heights.values_mut() {
                        *height = size(*height);
                    }
                    self.touch_session();
                }
            }
        }
    }

    /// The mixer's title bar, which folds it away and back.
    pub fn mixer_header(&mut self, ui: &mut Ui) {
        let open = self.settings.mixer_open;
        let row = ui
            .horizontal(|ui| {
                let size = vec2(ui.spacing().icon_width, ui.spacing().interact_size.y);
                let (_, icon) = ui.allocate_exact_size(size, Sense::hover());
                egui::collapsing_header::paint_default_icon(ui, if open { 1.0 } else { 0.0 }, &icon);
                ui.label(RichText::new("Mixer").strong());
                if !open {
                    if let Some(edit) = &self.edit {
                        let p = &edit.project;
                        let mut parts = vec![plural(p.tracks.len(), "track")];
                        if !p.buses.is_empty() {
                            parts.push(plural(p.buses.len(), "bus"));
                        }
                        if !p.vcas.is_empty() {
                            parts.push(plural(p.vcas.len(), "VCA"));
                        }
                        ui.weak(parts.join(", "));
                    }
                }
                ui.allocate_space(vec2(ui.available_width(), 0.0));
            })
            .response;
        let click = ui.interact(row.rect, ui.scope_id().with("mixer-header"), Sense::click());
        let hint = if open { "Fold the mixer away (M)" } else { "Show the mixer (M)" };
        if click.on_hover_text(hint).clicked() {
            self.settings.mixer_open = !open;
        }
    }

    /// The mixer: a strip per track, bus and VCA, and the master.
    pub fn mixer(&mut self, ui: &mut Ui) {
        let Some(edit) = self.edit.as_mut() else { return };
        let meters = std::mem::take(&mut edit.meters);
        let meter = |id: u64| meters.get(&id).copied().unwrap_or(0.0);
        let mut remove = None;
        egui::ScrollArea::horizontal().auto_shrink([false, true]).show(ui, |ui| {
            ui.horizontal_top(|ui| {
                let buses: Vec<(u64, String)> = edit.project.buses.iter().map(|b| (b.id, b.strip.name.clone())).collect();
                let vcas: Vec<(u64, String, f32, bool)> =
                    edit.project.vcas.iter().map(|v| (v.id, v.name.clone(), v.volume_db, v.mute)).collect();
                let mut selected = edit.selected;
                for (index, lane) in edit.project.tracks.iter_mut().enumerate() {
                    let vca = lane.vca.and_then(|id| vcas.iter().find(|v| v.0 == id));
                    let (id, level) = (lane.id, meter(lane.id));
                    strip_frame(ui, selected == Selected::Track(id), track_colour(index), |ui| {
                        if strip_controls(ui, &mut lane.strip, level, true) {
                            selected = Selected::Track(id);
                        }
                        let output = match lane.output {
                            Output::Bus(bus) => buses.iter().find(|b| b.0 == bus).map_or("Master", |b| b.1.as_str()),
                            Output::Master => "Master",
                        };
                        egui::ComboBox::from_id_salt(("out", id)).width(74.0).truncate().selected_text(output).show_ui(ui, |ui| {
                            ui.selectable_value(&mut lane.output, Output::Master, "Master");
                            for (bus, name) in &buses {
                                ui.selectable_value(&mut lane.output, Output::Bus(*bus), name);
                            }
                        });
                        let name = vca.map_or("No VCA", |v| v.1.as_str());
                        egui::ComboBox::from_id_salt(("vca", id)).width(74.0).truncate().selected_text(name).show_ui(ui, |ui| {
                            ui.selectable_value(&mut lane.vca, None, "No VCA");
                            for (vca, name, ..) in &vcas {
                                ui.selectable_value(&mut lane.vca, Some(*vca), name);
                            }
                        });
                    });
                }
                for bus in &mut edit.project.buses {
                    let id = bus.id;
                    strip_frame(ui, selected == Selected::Bus(id), Color32::from_rgb(150, 150, 160), |ui| {
                        if strip_controls(ui, &mut bus.strip, meter(id), true) {
                            selected = Selected::Bus(id);
                        }
                        ui.weak("bus");
                        if ui.small_button("Remove").clicked() {
                            remove = Some(Selected::Bus(id));
                        }
                    });
                }
                for vca in &mut edit.project.vcas {
                    strip_frame(ui, false, Color32::from_rgb(190, 170, 110), |ui| {
                        ui.add(egui::TextEdit::singleline(&mut vca.name).desired_width(78.0));
                        ui.horizontal(|ui| {
                            volume_slider(ui, &mut vca.volume_db, true);
                            toggle(ui, &mut vca.mute, "M", Color32::from_rgb(230, 190, 60), "Mute every track on this VCA");
                        });
                        ui.weak("VCA");
                        if ui.small_button("Remove").clicked() {
                            remove = Some(Selected::Track(vca.id));
                        }
                    });
                }
                strip_frame(ui, selected == Selected::Master, ACCENT, |ui| {
                    if strip_controls(ui, &mut edit.project.master, meter(mix::MASTER), false) {
                        selected = Selected::Master;
                    }
                });
                edit.selected = selected;
            });
        });
        edit.meters = meters;
        match remove {
            Some(Selected::Bus(id)) => edit.project.remove_bus(id),
            Some(Selected::Track(id)) => edit.project.remove_vca(id),
            _ => {}
        }
    }

    /// The inspector: the selected clip, the selected track's input, and
    /// the selected channel's effects.
    pub fn inspector(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 150.0).max(60.0);
            ui.add_space(4.0);
            self.clip_panel(ui);
            self.input_panel(ui);
            ui.separator();
            self.effects_panel(ui);
        });
    }

    pub fn clip_panel(&mut self, ui: &mut Ui) {
        let Some(edit) = self.edit.as_mut() else { return };
        let mut error = None;
        let mut action = None;
        ui.scope(|ui| {
            ui.label(RichText::new("Clip").size(15.0).strong());
            let clip_id = edit.selected_clip.filter(|id| edit.project.clip(*id).is_some());
            let frozen = clip_id.is_some_and(|id| edit.project.clip(id).is_some_and(|(t, _)| t.frozen.is_some()));
            match clip_id {
                None => {
                    ui.weak("Click a clip to select it.");
                }
                Some(_) if frozen => {
                    ui.weak("This track is frozen: unfreeze it (F on the track) to change its clips.");
                }
                Some(id) => {
                    let source = edit.project.clip(id).and_then(|(_, c)| edit.pool.get(&c.source));
                    let source_length = source.map_or(0.0, |s| s.audio.duration());
                    let held = source.map(|s| match (s.audio.is_streamed(), &s.copy) {
                        (true, None) => "streamed from its file",
                        (true, Some(_)) => "streamed from a converted copy",
                        (false, _) => "held in memory",
                    });
                    let clip = edit.project.clip_mut(id).unwrap();
                    ui.add(egui::TextEdit::singleline(&mut clip.name).desired_width(f32::INFINITY));
                    if let Some(held) = held {
                        let file = clip.source.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        ui.add(egui::Label::new(RichText::new(format!("{file} — {held}")).small().weak()).truncate()).on_hover_text(clip.source.display().to_string());
                    }
                    ui.horizontal(|ui| {
                        ui.label("starts");
                        ui.add(egui::DragValue::new(&mut clip.start).speed(0.01).range(0.0..=36000.0).suffix(" s").fixed_decimals(3));
                        ui.label("length");
                        let longest = (source_length - clip.offset).max(0.01);
                        ui.add(egui::DragValue::new(&mut clip.length).speed(0.01).range(0.01..=longest).suffix(" s").fixed_decimals(3));
                    });
                    slider(ui, &mut clip.gain_db, 0.0, |v| egui::Slider::new(v, -36.0..=24.0).suffix(" dB").text("gain"));
                    let longest = clip.length;
                    slider(ui, &mut clip.fade_in, 0.0, |v| egui::Slider::new(v, 0.0..=longest).suffix(" s").text("fade in"));
                    let longest = clip.length - clip.fade_in;
                    slider(ui, &mut clip.fade_out, 0.0, |v| egui::Slider::new(v, 0.0..=longest).suffix(" s").text("fade out"));
                    ui.horizontal(|ui| {
                        ui.label("Fades");
                        ui.selectable_value(&mut clip.fade_shape, FadeShape::EqualPower, "Equal power");
                        ui.selectable_value(&mut clip.fade_shape, FadeShape::Linear, "Linear");
                    });
                    if let Some((number, count)) = edit.project.take_number(id) {
                        ui.horizontal(|ui| {
                            ui.label(format!("Take {number} of {count}"));
                            for (text, act) in [("‹", Action::PreviousTake), ("›", Action::NextTake), ("Delete take", Action::DeleteTake)] {
                                if ui.button(text).on_hover_text(act.hint()).clicked() {
                                    action = Some(act);
                                }
                            }
                        });
                    }
                    ui.horizontal_wrapped(|ui| {
                        let muted = edit.project.clip(id).is_some_and(|(_, c)| c.muted);
                        for act in [Action::Split, Action::Duplicate, Action::Crossfade, Action::Heal, Action::MuteClip, Action::Delete] {
                            let label = if act == Action::MuteClip && muted { "Unmute clip" } else { act.label() };
                            if ui.button(label).on_hover_text(format!("{} ({})", act.hint(), act.shortcut())).clicked() {
                                action = Some(act);
                            }
                        }
                    });
                    ui.add_space(4.0);
                    egui::CollapsingHeader::new("Process in place").id_salt("in-place").show(ui, |ui| {
                        ui.weak("Changes the clip's audio itself, writing a new file beside the project. Undo brings the old audio back.");
                        let mut process = None;
                        ui.horizontal(|ui| {
                            if ui.button("Normalize").on_hover_text("Bring the loudest point to full scale").clicked() {
                                process = Some(Process::Normalize);
                            }
                            if ui.button("Reverse").clicked() {
                                process = Some(Process::Reverse);
                            }
                            if ui.button("Mono").on_hover_text("Mix both sides together").clicked() {
                                process = Some(Process::Mono);
                            }
                        });
                        slider(ui, &mut edit.stretch.0, 100.0, |v| egui::Slider::new(v, 25.0..=400.0).logarithmic(true).suffix("%").fixed_decimals(1).text("speed"));
                        slider(ui, &mut edit.stretch.1, 0.0, |v| egui::Slider::new(v, -12.0..=12.0).step_by(0.1).suffix(" st").text("pitch"));
                        let (speed, semitones) = (edit.stretch.0 / 100.0, edit.stretch.1);
                        let change = speed != 1.0 || semitones != 0.0;
                        let hint = "Changes the clip's speed without its pitch, its pitch without its speed, or both";
                        if ui.add_enabled(change, egui::Button::new("Apply speed and pitch")).on_hover_text(hint).clicked() {
                            process = Some(Process::Stretch { speed, semitones });
                        }
                        ui.separator();
                        egui::ComboBox::from_id_salt("in-place-effect").selected_text(edit.in_place.name()).show_ui(ui, |ui| {
                            for kind in Effect::KINDS {
                                if ui.selectable_label(kind.name() == edit.in_place.name(), kind.name()).clicked() {
                                    edit.in_place = kind;
                                }
                            }
                        });
                        effect_params(ui, &mut edit.in_place);
                        if ui.button(format!("Apply {} to the clip", edit.in_place.name())).clicked() {
                            process = Some(Process::Effect(edit.in_place));
                        }
                        if let Some(process) = process {
                            match project::process_clip(&edit.project, &edit.pool, &edit.path, id, process) {
                                Err(e) => error = Some(e),
                                Ok(job) => edit.spawn("Processing the clip", move || {
                                    let made = job();
                                    Box::new(move |edit: &mut Editing| {
                                        project::repoint(&mut edit.project, &mut edit.pool, id, made?)
                                    })
                                }),
                            }
                        }
                    });
                }
            }
        });
        if error.is_some() {
            self.error = error;
        }
        if let Some(action) = action {
            self.perform(action);
        }
    }

    pub fn input_panel(&mut self, ui: &mut Ui) {
        let touch = self.touch_on();
        let Some(edit) = self.edit.as_mut() else { return };
        ui.scope(|ui| {
            if let Some(id) = edit.selected_track().filter(|id| edit.project.track(*id).is_some_and(|t| t.kind == TrackKind::Audio)) {
                ui.separator();
                ui.label(RichText::new("Track input").size(15.0).strong());
                if edit.inputs.is_none() && !edit.scanning {
                    edit.scanning = true;
                    edit.spawn("Looking for audio inputs", || {
                        let found = record::inputs();
                        Box::new(move |edit: &mut Editing| {
                            (edit.inputs, edit.scanning) = (Some(found), false);
                            Ok(())
                        })
                    });
                }
                let inputs = edit.inputs.clone().unwrap_or_default();
                let lane = edit.project.track_mut(id).unwrap();
                let device = inputs.iter().find(|i| match &lane.input {
                    Some(name) => i.name == *name,
                    None => i.default,
                });
                let absent = lane.input.clone().filter(|_| device.is_none());
                ui.horizontal(|ui| {
                    let shown = match (&lane.input, &absent) {
                        (None, _) => "Default input".to_owned(),
                        (Some(name), None) => name.clone(),
                        (Some(name), Some(_)) => format!("{name} (not connected)"),
                    };
                    egui::ComboBox::from_id_salt("track-input").width((ui.available_width() - if touch { 104.0 } else { 70.0 }).max(80.0)).truncate().selected_text(shown).show_ui(ui, |ui| {
                        let default = inputs.iter().find(|i| i.default).map_or("Default input".to_owned(), |i| format!("Default input ({})", i.name));
                        ui.selectable_value(&mut lane.input, None, default);
                        for input in &inputs {
                            let label = format!("{} — {} ch", input.name, input.channels);
                            ui.selectable_value(&mut lane.input, Some(input.name.clone()), label);
                        }
                    });
                    if ui.small_button("Rescan").on_hover_text("Look again for audio inputs").clicked() {
                        edit.inputs = None;
                    }
                });
                let lane = edit.project.track_mut(id).unwrap();
                // A device that cannot be asked is taken to have two channels.
                let channels = device.map_or(2, |d| d.channels).max(1);
                ui.horizontal(|ui| {
                    ui.label("channels");
                    egui::ComboBox::from_id_salt("track-channels").selected_text(lane.input_channels.label()).show_ui(ui, |ui| {
                        for choice in Channels::choices(channels) {
                            ui.selectable_value(&mut lane.input_channels, choice, choice.label());
                        }
                    });
                    toggle(ui, &mut lane.armed, "R", RECORD, "Arm: recording goes to this track. Every armed track records at once, each from its own input");
                });
                ui.horizontal(|ui| {
                    let hint = "Listen to the input (without playing it back), to set its level before recording";
                    ui.checkbox(&mut self.check_level, "Check level").on_hover_text(hint);
                    level_meter(ui, self.shown_level, vec2(ui.available_width(), 10.0));
                });
                if !lane.input_channels.fits(channels) && device.is_some() {
                    ui.weak("This input does not have those channels; its first ones will be recorded.");
                }
                if edit.inputs.as_ref().is_some_and(|i| i.is_empty()) {
                    ui.weak("No audio inputs were found.");
                }
            }
        });
    }

    pub fn effects_panel(&mut self, ui: &mut Ui) {
        let Some(edit) = self.edit.as_mut() else { return };
        ui.scope(|ui| {
            let title = match edit.selected {
                Selected::Track(_) => "Track effects",
                Selected::Bus(_) => "Bus effects",
                Selected::Master => "Master effects",
            };
            ui.label(RichText::new(title).size(15.0).strong());
            let Some((strip, frozen)) = edit.strip_mut() else {
                ui.weak("Select a channel in the mixer or a track.");
                return;
            };
            ui.weak(strip.name.clone());
            ui.add_enabled_ui(!frozen, |ui| {
                let (mut remove, mut raise) = (None, None);
                for (i, slot) in strip.effects.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut slot.enabled, RichText::new(slot.effect.name()).strong());
                        if i > 0 && ui.small_button("up").on_hover_text("Move earlier in the chain").clicked() {
                            raise = Some(i);
                        }
                        if ui.small_button("×").on_hover_text("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                    ui.push_id(i, |ui| ui.add_enabled_ui(slot.enabled, |ui| effect_params(ui, &mut slot.effect)));
                }
                if let Some(i) = raise {
                    strip.effects.swap(i, i - 1);
                }
                if let Some(i) = remove {
                    strip.effects.remove(i);
                }
                ui.menu_button("Add effect", |ui| {
                    for kind in Effect::KINDS {
                        if ui.button(kind.name()).clicked() {
                            strip.effects.push(Slot { effect: kind, enabled: true });
                        }
                    }
                });
            });
            if frozen {
                ui.weak("Frozen: the effects are part of the frozen audio.");
            }
        });
    }

    /// The timeline: a toolbar, the ruler, and a lane of clips per track.
    pub fn edit_view(&mut self, ui: &mut Ui) {
        if self.edit.is_none() {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.4);
                    ui.label("Editing works on projects: tracks of clips with a mixer.");
                    if self.loaded.is_some() {
                        if ui.button("Make a project from this file").on_hover_text("Creates a .woodshed project beside the file, with the file on its first track").clicked() {
                            self.make_project(ui.ctx());
                        }
                    } else {
                        ui.weak("Open a file to make a project from it, or use New project.");
                    }
                });
            });
            return;
        }
        let touch = self.touch_on();
        let sizes = if touch { TOUCH } else { MOUSE };
        if !touch {
            self.edit_toolbar(ui);
        }
        let duration = self.duration();
        let now = ui.input(|i| i.time);
        let full = ui.available_rect_before_wrap();
        let lanes_x = Rangef::new(full.left() + sizes.header, full.right() - if touch { 0.0 } else { 12.0 });
        let (start, span) = (self.view.start, self.view.span);
        let x_of = move |t: f64| lanes_x.min + ((t - start) / span) as f32 * lanes_x.span();
        let t_of = move |x: f32| start + ((x - lanes_x.min) / lanes_x.span()) as f64 * span;
        let per_point = span / lanes_x.span() as f64;
        let grid = self.edit.as_ref().filter(|_| self.settings.grid).map(|e| e.grid_step(per_point));
        let reach = if touch { 14.0 } else { 7.0 } * per_point;
        // Two fingers, or one that is not on the selected clip, scroll.
        let pinching = ui.input(|i| i.multi_touch().is_some());

        // The wheel scrolls what it is over: the list of tracks over their
        // headers, the timeline over the ruler and the lanes (where Shift
        // scrolls the tracks instead). Ctrl+wheel zooms the timeline, or over
        // the headers the tracks' height, as does Alt+wheel over the tracks.
        let mut scroll_tracks = self.edit.as_mut().map_or(0.0, |e| std::mem::take(&mut e.scroll_by));
        let mut row_zoom = None;
        if let Some(p) = ui.input(|i| i.pointer.hover_pos()).filter(|p| full.contains(*p)) {
            let (scroll, zoom, shift, alt) =
                ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta() as f64, i.modifiers.shift, i.modifiers.alt));
            // (Shift turns the wheel sideways before it gets here.)
            let amount = scroll.x + scroll.y;
            let over_timeline = p.x >= lanes_x.min;
            let over_rows = p.y > full.top() + sizes.ruler;
            if over_rows && alt && amount != 0.0 {
                row_zoom = Some(((amount * 0.004).exp(), p.y, None));
            } else if over_rows && !over_timeline && zoom != 1.0 {
                row_zoom = Some((zoom as f32, p.y, None));
            } else {
                if over_timeline && zoom != 1.0 {
                    self.zoom_time(1.0 / zoom, t_of(p.x));
                }
                if !over_timeline || (shift && over_rows) {
                    scroll_tracks += amount;
                } else if amount != 0.0 {
                    self.view.start -= amount as f64 * per_point;
                    self.last_pan = now;
                    self.clamp_view();
                }
            }
        }

        // The ruler: click or drag to move the playhead, Ctrl+drag for a loop.
        let ruler = Rect::from_x_y_ranges(lanes_x, full.top()..=full.top() + sizes.ruler);
        let response = ui.interact(ruler, ui.scope_id().with("edit-ruler"), Sense::click_and_drag());
        let ctrl = ui.input(|i| i.modifiers.command);
        let range_tool = self.edit.as_ref().is_some_and(|e| e.range_tool);
        let recording = self.recording().is_some();
        if let Some(p) = response.interact_pointer_pos().filter(|_| !recording && !pinching) {
            let free = t_of(p.x).max(0.0);
            let near = self.edit.as_ref().map_or(free, |e| e.snapped(free, None, &[], grid, reach));
            // A touch is not exact enough to leave unsnapped.
            let t = if ctrl || range_tool || touch { near } else { free };
            if (ctrl || range_tool) && response.drag_started() {
                self.loop_anchor = Some(t);
            }
            match self.loop_anchor.filter(|_| response.dragged()) {
                Some(anchor) => {
                    self.session.selection = Some((anchor.min(t), anchor.max(t)));
                    self.settings.loop_mode = LoopMode::Selection;
                    self.touch_session();
                    if let Some(edit) = &mut self.edit {
                        edit.selected_clip = None;
                    }
                }
                None => self.seek(t.min(duration)),
            }
        }
        if response.drag_stopped() {
            self.loop_anchor = None;
        }
        let painter = ui.painter_at(Rect::from_min_max(full.min, pos2(full.right(), ruler.bottom())));
        painter.rect_filled(Rect::from_min_max(full.min, ruler.right_bottom()), CornerRadius::ZERO, Color32::from_rgb(28, 28, 34));
        match (grid, &self.edit) {
            (Some(step), Some(edit)) => draw_bars(&painter.with_clip_rect(ruler), ruler, start, span, &edit.project, step),
            _ => draw_ticks(&painter.with_clip_rect(ruler), ruler, start, span),
        }
        if let Some((a, b)) = self.session.selection {
            let band = Rect::from_x_y_ranges(x_of(a)..=x_of(b), ruler.bottom() - 4.0..=ruler.bottom());
            painter.with_clip_rect(ruler).rect_filled(band, CornerRadius::ZERO, LOOP);
        }
        for bookmark in &self.session.bookmarks {
            painter.with_clip_rect(ruler).vline(x_of(bookmark.time), ruler.y_range(), Stroke::new(1.0, BOOKMARK));
        }

        // Taller or shorter tracks. The buttons in the corner resize them all;
        // the wheel does too, unless tracks have heights of their own, when it
        // resizes the one under the pointer. Either way what is under the
        // pointer (for the buttons, the top of the list) stays put.
        let corner = Rect::from_min_max(full.min, pos2(lanes_x.min - 2.0, full.top() + sizes.ruler));
        let rows_top = full.top() + sizes.ruler;
        let mut all_rows = false;
        ui.scope_builder(UiBuilder::new().max_rect(corner.shrink2(vec2(8.0, 2.0))), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                if touch {
                    return drop(ui.label(RichText::new(format_time(self.pos, 1)).monospace()));
                }
                ui.weak("Height");
                let hint = "Every track. Also Ctrl+wheel (or pinch) over the track names, Alt+wheel over the tracks, \
                            or drag the lower edge of a track";
                if ui.small_button("−").on_hover_text(format!("Shorter tracks\n{hint}")).clicked() {
                    (row_zoom, all_rows) = (Some((1.0 / 1.25, rows_top, None)), true);
                }
                if ui.small_button("+").on_hover_text(format!("Taller tracks\n{hint}")).clicked() {
                    (row_zoom, all_rows) = (Some((1.25, rows_top, None)), true);
                }
            });
        });
        let ids: Vec<u64> = self.edit.as_ref().map(|e| e.project.tracks.iter().map(|t| t.id).collect()).unwrap_or_default();
        let mut scroll_to = None;
        let independent = self.settings.independent_track_heights;
        if let (Some((factor, y, _)), Some(edit)) = (row_zoom, self.edit.as_mut()) {
            let under = edit.lanes.iter().find(|(_, r)| r.y_range().contains(y)).map(|(id, _)| *id);
            let held = edit.resizing.filter(|(_, at)| now - at < 0.5).map(|(id, _)| id);
            let target = if all_rows || !independent { Some(None) } else { held.or(under).map(Some) };
            edit.resizing = target.flatten().map(|id| (id, now));
            row_zoom = target.map(|t| (factor, y, t));
        }
        if let (Some((factor, y, target)), Some(scroll)) = (row_zoom, self.edit.as_ref().map(|e| e.scroll)) {
            let old: Vec<f32> = ids.iter().map(|id| self.track_height(*id)).collect();
            self.resize_tracks(target, |h| h * factor);
            let new: Vec<f32> = ids.iter().map(|id| self.track_height(*id)).collect();
            if new != old {
                let from_top = y - rows_top;
                scroll_to = Some((moved_point(&old, &new, scroll + from_top) - from_top).max(0.0));
            }
        }
        let heights: Vec<f32> = ids.iter().map(|id| self.track_height(*id)).collect();
        let mut drag_edge = None;
        let mut reset_edge = None;

        let body = Rect::from_min_max(pos2(full.left(), ruler.bottom()), full.max);
        let (pos, selection) = (self.pos, self.session.selection);
        let mut edit = self.edit.take().unwrap();
        let mut seek = None;
        let mut new_selection = None;
        let mut pan = 0.0;
        let mut remove_track = None;
        let mut freeze = None;
        let mut lanes = Vec::new();
        let mut open_track = None;
        let mut touched = false;
        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            // The wheel is dealt with above, so the area itself only has its scroll bar.
            let source = egui::scroll_area::ScrollSource { scroll_bar: true, drag: egui::scroll_area::DragScroll::Never, mouse_wheel: false };
            let mut area = egui::ScrollArea::vertical().auto_shrink(false).scroll_source(source);
            if let Some(offset) = scroll_to {
                area = area.vertical_scroll_offset(offset);
            } else if scroll_tracks != 0.0 {
                area = area.vertical_scroll_offset((edit.scroll - scroll_tracks).max(0.0));
            }
            let shown = area.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                for index in 0..edit.project.tracks.len() {
                    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), heights[index]), Sense::hover());
                    let header = Rect::from_min_max(row.min, pos2(lanes_x.min - 2.0, row.bottom()));
                    let lane_rect = Rect::from_x_y_ranges(lanes_x, row.y_range());
                    let colour = track_colour(index);
                    let id = edit.project.tracks[index].id;
                    lanes.push((id, lane_rect));

                    // ---- header
                    let chosen = edit.selected == Selected::Track(id);
                    let fill = if chosen { Color32::from_rgb(52, 54, 64) } else { Color32::from_rgb(36, 37, 43) };
                    ui.painter().rect_filled(header, CornerRadius::ZERO, fill);
                    ui.painter().rect_filled(Rect::from_min_size(header.min, vec2(4.0, header.height())), CornerRadius::ZERO, colour);
                    let header_sense = if touch { Sense::click_and_drag() } else { Sense::click() };
                    let on_header = ui.interact(header, ui.scope_id().with(("header", id)), header_sense);
                    if on_header.clicked() {
                        edit.selected = Selected::Track(id);
                        open_track = Some(id);
                    }
                    if on_header.dragged() {
                        edit.scroll_by += on_header.drag_delta().y;
                    }
                    let lane = &mut edit.project.tracks[index];
                    let is_frozen = lane.frozen.is_some();
                    // A child that leaves the layout alone: the row allocated above is
                    // what moves the next track down, however much of it the header fills.
                    let mut header_ui = ui.new_child(UiBuilder::new().max_rect(header.shrink2(vec2(8.0, 3.0))));
                    (|ui: &mut Ui| {
                        if touch {
                            return touch_header(ui, lane);
                        }
                        ui.spacing_mut().item_spacing = vec2(3.0, 2.0);
                        // A short row shows as many of the header's lines as fit.
                        let fits = |ui: &Ui| ui.available_height() >= ui.spacing().interact_size.y;
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut lane.strip.name).desired_width(112.0));
                            ui.weak(if lane.kind == TrackKind::Midi { "MIDI" } else { "" });
                        });
                        if !fits(ui) {
                            return;
                        }
                        ui.horizontal(|ui| {
                            toggle(ui, &mut lane.strip.mute, "M", Color32::from_rgb(230, 190, 60), "Mute");
                            toggle(ui, &mut lane.strip.solo, "S", Color32::from_rgb(110, 200, 120), "Solo");
                            if lane.kind == TrackKind::Audio {
                                toggle(ui, &mut lane.armed, "R", RECORD, "Arm: recording goes to this track, from the input chosen in the inspector");
                            }
                            let mut frozen = is_frozen;
                            let hint = "Freeze: render the clips and effects to a file that is played instead, \
                                        and lock them. Click again to unfreeze";
                            if toggle(ui, &mut frozen, "F", Color32::from_rgb(130, 190, 240), hint) {
                                freeze = Some((id, frozen));
                            }
                            if ui.small_button("×").on_hover_text("Delete this track").clicked() {
                                remove_track = Some(id);
                            }
                        });
                        if fits(ui) {
                            ui.spacing_mut().slider_width = 70.0;
                            volume_slider(ui, &mut lane.strip.volume_db, false);
                        }
                    })(&mut header_ui);

                    // ---- lane
                    let response = ui.interact(lane_rect, ui.scope_id().with(("lane", id)), Sense::click_and_drag());
                    let painter = ui.painter_at(lane_rect);
                    painter.rect_filled(lane_rect, CornerRadius::ZERO, Color32::from_rgb(20, 20, 25));
                    if let Some(step) = grid {
                        draw_grid(&painter, lane_rect, start, span, &edit.project, step);
                    }
                    if let Some((a, b)) = selection {
                        let band = Rect::from_x_y_ranges(x_of(a)..=x_of(b), lane_rect.y_range());
                        painter.rect_filled(band, CornerRadius::ZERO, LOOP.gamma_multiply(0.10));
                    }
                    let clip_rect = |c: &Clip| Rect::from_x_y_ranges(x_of(c.start)..=x_of(c.end()).max(x_of(c.start) + 2.0), lane_rect.shrink(2.0).y_range());
                    // On a touch screen the fade handles sit inside the clip,
                    // clear of the edges it is trimmed by.
                    let fade_inset = if touch { sizes.handle * 0.5 } else { 0.0 };
                    // What part of which clip a point is on (topmost first).
                    let selected_clip = edit.selected_clip;
                    let hit = |p: Pos2, clips: &[Clip]| -> Option<Grab> {
                        // The selected clip's edges are the ones wanted where clips meet.
                        let on = |c: &&Clip, by: f32| !c.hidden() && clip_rect(c).expand2(vec2(by, 0.0)).contains(p);
                        let chosen = clips.iter().filter(|c| selected_clip == Some(c.id)).find(|c| on(c, sizes.grab * 0.7));
                        let clip = chosen.or_else(|| clips.iter().rev().find(|c| on(c, if touch { 0.0 } else { sizes.grab * 0.5 })))?;
                        let (rect, id) = (clip_rect(clip), clip.id);
                        // A finger only moves or trims the clip already selected.
                        if touch && chosen.is_none() {
                            return Some(Grab::Move { clip: id, grab: t_of(p.x) - clip.start });
                        }
                        let (grab, handle) = (sizes.grab, sizes.handle);
                        let top = p.y < rect.top() + handle + 3.0;
                        Some(if top && (p.x - x_of(clip.start + clip.fade_in) - fade_inset).abs() <= handle * 0.7 && rect.width() > handle * 3.0 {
                            Grab::FadeIn { clip: id }
                        } else if top && (p.x - x_of(clip.end() - clip.fade_out) + fade_inset).abs() <= handle * 0.7 && rect.width() > handle * 3.0 {
                            Grab::FadeOut { clip: id }
                        } else if (p.x - rect.left()).abs() <= grab && rect.width() > grab * 2.4 {
                            Grab::TrimStart { clip: id }
                        } else if (p.x - rect.right()).abs() <= grab && rect.width() > grab * 2.4 {
                            Grab::TrimEnd { clip: id }
                        } else {
                            Grab::Move { clip: id, grab: t_of(p.x) - clip.start }
                        })
                    };
                    let clips = &edit.project.tracks[index].clips;
                    let hover = response.hover_pos().and_then(|p| hit(p, clips)).filter(|_| !is_frozen);
                    match hover {
                        Some(Grab::TrimStart { .. } | Grab::TrimEnd { .. } | Grab::FadeIn { .. } | Grab::FadeOut { .. }) => {
                            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal)
                        }
                        Some(Grab::Move { .. }) => ui.ctx().set_cursor_icon(CursorIcon::Grab),
                        _ => {}
                    }
                    let (origin, primary) = ui.input(|i| (i.pointer.press_origin(), i.pointer.button_down(PointerButton::Primary)));
                    if response.drag_started() {
                        let origin = origin.unwrap_or(lane_rect.center());
                        let anchor = edit.snapped(t_of(origin.x).max(0.0), None, &[pos], grid, reach);
                        let found = hit(origin, clips).filter(|_| !is_frozen);
                        let on_selected = matches!(found, Some(Grab::Move { clip, .. } | Grab::TrimStart { clip } | Grab::TrimEnd { clip } | Grab::FadeIn { clip } | Grab::FadeOut { clip }) if edit.selected_clip == Some(clip));
                        edit.grab = match found {
                            _ if !primary || pinching => Grab::Pan,
                            _ if recording => if touch { Grab::Pan } else { Grab::None },
                            _ if edit.range_tool => Grab::Select { anchor },
                            Some(grab) if !touch || on_selected => grab,
                            _ if ctrl => Grab::Select { anchor },
                            _ if touch => Grab::Pan,
                            _ => Grab::Scrub,
                        };
                        edit.before_grab = Some(edit.project.clone());
                        if let Grab::Select { .. } = edit.grab {
                            // The stretch of time is what edits are now for.
                            edit.selected_clip = None;
                            edit.selected = Selected::Track(id);
                        }
                        if let Grab::Move { clip, .. } | Grab::TrimStart { clip } | Grab::TrimEnd { clip } | Grab::FadeIn { clip } | Grab::FadeOut { clip } = edit.grab {
                            edit.selected_clip = Some(clip);
                            edit.selected = Selected::Track(id);
                        }
                    }
                    if pinching && response.dragged() && !matches!(edit.grab, Grab::Pan) {
                        // The first finger down was the start of a pinch.
                        if let Some(before) = edit.before_grab.take() {
                            edit.project = before;
                        }
                        edit.grab = Grab::Pan;
                    }
                    if let (true, Some(p)) = (response.dragged(), response.interact_pointer_pos()) {
                        let alt = ui.input(|i| i.modifiers.alt);
                        let grabbed = match edit.grab {
                            Grab::Move { clip, .. } | Grab::TrimStart { clip } | Grab::TrimEnd { clip } => Some(clip),
                            _ => None,
                        };
                        // Worked out beforehand, for whichever times are to be snapped.
                        let this = grabbed.and_then(|id| edit.project.clip(id)).map(|(_, c)| c.clone());
                        let snap = |edit: &Editing, t: f64| if alt { t } else { edit.snapped(t, grabbed, &[pos], grid, reach) };
                        let t = t_of(p.x);
                        match edit.grab {
                            Grab::Move { clip, grab } => {
                                let target = edit.lanes.iter().find(|(_, r)| r.y_range().contains(p.y)).map(|(id, _)| *id);
                                if let Some(c) = this {
                                    let begin = t - grab;
                                    // Either end can snap.
                                    let at_start = snap(&edit, begin);
                                    let begin = if at_start != begin { at_start } else { snap(&edit, begin + c.length) - c.length };
                                    edit.project.move_clip(clip, begin);
                                }
                                if let Some(target) = target {
                                    edit.project.move_to_track(clip, target);
                                }
                            }
                            Grab::TrimStart { clip } => {
                                let t = snap(&edit, t);
                                if let Some(c) = edit.project.clip_mut(clip) {
                                    let begin = t.clamp((c.start - c.offset).max(0.0), c.end() - 0.01);
                                    let moved = begin - c.start;
                                    (c.start, c.offset, c.length) = (begin, c.offset + moved, c.length - moved);
                                    c.fade_in = c.fade_in.min(c.length - c.fade_out).max(0.0);
                                }
                            }
                            Grab::TrimEnd { clip } => {
                                let t = snap(&edit, t);
                                let source = edit.project.clip(clip).and_then(|(_, c)| edit.pool.get(&c.source)).map_or(f64::MAX, |s| s.audio.duration());
                                if let Some(c) = edit.project.clip_mut(clip) {
                                    c.length = (t - c.start).clamp(0.01, (source - c.offset).max(0.01));
                                    c.fade_out = c.fade_out.min(c.length - c.fade_in).max(0.0);
                                }
                            }
                            Grab::FadeIn { clip } => {
                                if let Some(c) = edit.project.clip_mut(clip) {
                                    c.fade_in = (t - c.start - fade_inset as f64 * per_point).clamp(0.0, c.length - c.fade_out);
                                }
                            }
                            Grab::FadeOut { clip } => {
                                if let Some(c) = edit.project.clip_mut(clip) {
                                    c.fade_out = (c.end() - t - fade_inset as f64 * per_point).clamp(0.0, c.length - c.fade_in);
                                }
                            }
                            Grab::Scrub => seek = Some(t),
                            Grab::Select { anchor } => {
                                let t = snap(&edit, t.max(0.0));
                                new_selection = Some((anchor.min(t), anchor.max(t)));
                            }
                            Grab::Pan => {
                                pan -= response.drag_delta().x as f64 * per_point;
                                if touch {
                                    edit.scroll_by += response.drag_delta().y;
                                }
                            }
                            Grab::None => {}
                        }
                    }
                    if response.drag_stopped() {
                        edit.grab = Grab::None;
                        edit.before_grab = None;
                    }
                    if let Some(p) = response.interact_pointer_pos().filter(|_| response.clicked() && !recording) {
                        edit.selected = Selected::Track(id);
                        touched = true;
                        let found = hit(p, &edit.project.tracks[index].clips);
                        match found {
                            // Tapping the selected clip puts the playhead there, to split it say.
                            Some(Grab::Move { clip, .. }) if touch && edit.selected_clip == Some(clip) => seek = Some(edit.snapped(t_of(p.x), None, &[], grid, reach)),
                            Some(Grab::Move { clip, .. } | Grab::TrimStart { clip } | Grab::TrimEnd { clip } | Grab::FadeIn { clip } | Grab::FadeOut { clip }) => {
                                edit.selected_clip = Some(clip)
                            }
                            _ => {
                                edit.selected_clip = None;
                                let t = t_of(p.x);
                                seek = Some(if touch { edit.snapped(t, None, &[], grid, reach) } else { t });
                            }
                        }
                    }

                    // ---- clips
                    let lane = &edit.project.tracks[index];
                    // What is being recorded over is out of the way, as it is of the ear.
                    let over = edit.recording.as_ref().is_some_and(|r| r.wave(id).is_some());
                    for clip in lane.clips.iter().filter(|c| !c.hidden() && !over) {
                        let rect = clip_rect(clip);
                        if rect.right() < lane_rect.left() || rect.left() > lane_rect.right() {
                            continue;
                        }
                        let chosen = edit.selected_clip == Some(clip.id);
                        let colour = if clip.muted { Color32::from_gray(120) } else { colour };
                        let body = if is_frozen { colour.gamma_multiply(0.22) } else { colour.gamma_multiply(0.38) };
                        painter.rect_filled(rect, CornerRadius::same(3), body);
                        let visible = rect.intersect(lane_rect);
                        let inner = painter.with_clip_rect(visible);
                        match edit.pool.get(&clip.source) {
                            None => {
                                inner.text(visible.center(), Align2::CENTER_CENTER, "missing file", FontId::proportional(11.0), Color32::from_rgb(255, 120, 120));
                            }
                            Some(source) => match &source.notes {
                                Some(song) => draw_notes(&inner, rect, clip, song, x_of, colour),
                                None => {
                                    let sr = source.audio.sample_rate as f64;
                                    let (mid, half) = (rect.center().y + 5.0, rect.height() * 0.5 - 7.0);
                                    let gain = db_to_gain(clip.gain_db);
                                    for i in 0..visible.width().ceil() as usize {
                                        let x = visible.left() + i as f32;
                                        let (t0, t1) = (t_of(x) - clip.start, t_of(x + 1.0) - clip.start);
                                        let (lo, hi) = source.peaks.range(&*source.audio, Channel::Mix, (t0 + clip.offset) * sr, (t1 + clip.offset) * sr);
                                        let g = gain * clip.fade_gain(t0.max(0.0));
                                        let (lo, hi) = ((lo * g).clamp(-1.0, 1.0), (hi * g).clamp(-1.0, 1.0));
                                        inner.vline(x + 0.5, mid - hi * half..=(mid - lo * half).max(mid - hi * half + 1.0), Stroke::new(1.0, colour));
                                    }
                                }
                            },
                        }
                        // The fades, as the lines the level follows.
                        let fade = Stroke::new(1.0, Color32::from_white_alpha(170));
                        let (fade_in, fade_out) = (x_of(clip.start + clip.fade_in), x_of(clip.end() - clip.fade_out));
                        if clip.fade_in > 0.0 {
                            inner.line_segment([rect.left_bottom(), pos2(fade_in, rect.top())], fade);
                        }
                        if clip.fade_out > 0.0 {
                            inner.line_segment([pos2(fade_out, rect.top()), rect.right_bottom()], fade);
                        }
                        let hovered = matches!(hover, Some(Grab::Move { clip: c, .. } | Grab::FadeIn { clip: c } | Grab::FadeOut { clip: c } | Grab::TrimStart { clip: c } | Grab::TrimEnd { clip: c }) if c == clip.id);
                        if (chosen || (hovered && !touch)) && !is_frozen && rect.width() > sizes.handle * 3.0 {
                            let size = if touch { sizes.handle * 0.6 } else { sizes.handle };
                            for x in [fade_in + fade_inset, fade_out - fade_inset] {
                                let handle = Rect::from_center_size(pos2(x, rect.top() + size * 0.5 + 1.0), vec2(size, size));
                                inner.rect_filled(handle, CornerRadius::same(2), Color32::WHITE);
                            }
                            if touch {
                                // Something to take hold of to trim it.
                                for x in [rect.left() + 3.5, rect.right() - 3.5] {
                                    let grip = Rect::from_center_size(pos2(x, rect.center().y + 6.0), vec2(5.0, (rect.height() * 0.4).max(12.0)));
                                    inner.rect_filled(grip, CornerRadius::same(2), Color32::WHITE);
                                }
                            }
                        }
                        let mut name = clip.name.clone();
                        if let Some((number, count)) = edit.project.take_number(clip.id) {
                            name.push_str(&format!(" · take {number}/{count}"));
                        }
                        if is_frozen {
                            name.push_str(" (frozen)");
                        } else if clip.muted {
                            name.push_str(" (muted)");
                        }
                        let indent = if touch && chosen { sizes.handle * 0.7 + 8.0 } else { 5.0 };
                        inner.text(pos2(rect.left().max(lane_rect.left()) + indent, rect.top() + 2.0), Align2::LEFT_TOP, name, FontId::proportional(11.0), Color32::from_white_alpha(220));
                        let outline = if chosen { Stroke::new(1.5, Color32::WHITE) } else { Stroke::new(1.0, colour.gamma_multiply(0.8)) };
                        painter.rect_stroke(rect, CornerRadius::same(3), outline, StrokeKind::Inside);
                    }
                    if let Some((recording, wave)) = edit.recording.as_ref().and_then(|r| Some((r, r.wave(id)?))) {
                        // What is being played, as it is played.
                        let from = recording.from();
                        let rect = Rect::from_x_y_ranges(x_of(from)..=x_of(pos).max(x_of(from) + 2.0), lane_rect.shrink(2.0).y_range());
                        painter.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(100, 34, 38));
                        let visible = rect.intersect(lane_rect);
                        for i in 0..visible.width().max(0.0).ceil() as usize {
                            let x = visible.left() + i as f32;
                            let peak = Recording::peak_at(wave, t_of(x), pos).max(Recording::peak_at(wave, t_of(x + 0.5), pos)).min(1.0);
                            let half = (rect.height() * 0.5 - 7.0) * peak;
                            painter.vline(x + 0.5, rect.center().y + 5.0 - half..=rect.center().y + 6.0 + half, Stroke::new(1.0, Color32::from_rgb(255, 170, 170)));
                        }
                        painter.text(visible.left_top() + vec2(5.0, 2.0), Align2::LEFT_TOP, "Recording", FontId::proportional(11.0), Color32::WHITE);
                    }
                    painter.vline(x_of(pos), lane_rect.y_range(), Stroke::new(1.5, ACCENT));

                    // ---- the lower edge, dragged to resize (double-click resets)
                    if touch {
                        continue; // Pinching the headers does it there.
                    }
                    let edge = Rect::from_x_y_ranges(row.x_range(), row.bottom() - 3.0..=row.bottom() + 1.0);
                    let handle = ui.interact(edge, ui.scope_id().with(("row-edge", id)), Sense::click_and_drag());
                    if handle.hovered() || handle.dragged() {
                        ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
                    }
                    if handle.dragged() {
                        drag_edge = Some((id, index, handle.drag_delta().y));
                    }
                    if handle.double_clicked() {
                        reset_edge = Some(id);
                    }
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(sizes.header);
                    if touch {
                        return;
                    }
                    ui.weak(if edit.project.tracks.is_empty() {
                        "No tracks yet. Add one above, record, or drop audio files here."
                    } else {
                        "Drop audio or MIDI files on a track, or below the tracks for a new one."
                    });
                });
            });
            edit.scroll = shown.state.clamped_offset().y;
            if let Some((_, lane)) = edit.reveal.take().and_then(|id| lanes.iter().find(|l| l.0 == id)) {
                edit.scroll_by -= (lane.bottom() - body.bottom()).max(0.0) - (body.top() - lane.top()).max(0.0);
                ui.ctx().request_repaint();
            }
            // Clicking where there is nothing selects nothing.
            let bottom = lanes.last().map_or(body.top(), |(_, r): &(u64, Rect)| r.bottom() + 2.0);
            let rest = Rect::from_min_max(pos2(body.left(), bottom.max(body.top())), body.max);
            if rest.height() > 4.0 && ui.interact(rest, ui.scope_id().with("below"), Sense::click()).clicked() {
                edit.selected_clip = None;
            }
        });
        // The playhead in the ruler, over everything.
        let x = x_of(pos);
        if lanes_x.contains(x) {
            let painter = ui.painter_at(ruler);
            let size = if touch { 9.0 } else { 5.0 };
            painter.add(egui::Shape::convex_polygon(vec![pos2(x - size, ruler.bottom() - 1.8 * size), pos2(x + size, ruler.bottom() - 1.8 * size), pos2(x, ruler.bottom() - 1.0)], ACCENT, Stroke::NONE));
        }
        edit.lanes = lanes;
        if let Some(id) = remove_track {
            edit.project.tracks.retain(|t| t.id != id);
        }
        self.edit = Some(edit);
        if let Some((id, on)) = freeze {
            self.set_frozen(id, on);
        }
        if let Some(id) = open_track.filter(|_| touch) {
            self.open_track_sheet(id);
        }
        if touched && touch {
            // A tap elsewhere is the way out of a selected stretch of time.
            if self.edit.as_ref().is_some_and(|e| !e.range_tool) && self.settings.loop_mode != LoopMode::Selection {
                self.session.selection = None;
            }
        }
        if let Some((id, index, dy)) = drag_edge {
            // Resizing them all, every row above grows too: share the drag
            // out, so that the edge being dragged stays under the pointer.
            let rows = if self.settings.independent_track_heights { 1.0 } else { index as f32 + 1.0 };
            self.resize_tracks(Some(id), |h| h + dy / rows);
        }
        if let Some(id) = reset_edge {
            if self.settings.independent_track_heights {
                // Back to the height the tracks share.
                self.session.track_heights.remove(&id);
                self.touch_session();
            } else {
                self.settings.track_height = TRACK_HEIGHT;
            }
        }
        if let Some(t) = seek.filter(|_| !recording) {
            self.seek(t.clamp(0.0, duration));
        }
        if let Some(selection) = new_selection {
            self.session.selection = Some(selection);
            self.settings.loop_mode = LoopMode::Selection;
            self.touch_session();
        }
        if pan != 0.0 {
            self.view.start += pan;
            self.last_pan = now;
            self.clamp_view();
        }
    }

    /// Render a track to a file that is played in its place, or go back to
    /// working it out.
    pub fn set_frozen(&mut self, track: u64, on: bool) {
        let Some(edit) = self.edit.as_mut() else { return };
        if !on {
            if let Some(lane) = edit.project.track_mut(track) {
                lane.frozen = None;
            }
            return;
        }
        match mix::freeze(&edit.project, &edit.pool, &edit.path, track) {
            Err(e) => self.error = Some(e),
            Ok(job) => edit.spawn("Freezing the track", move || {
                let made = job();
                Box::new(move |edit: &mut Editing| {
                    let (file, source) = made?;
                    edit.pool.put(&file, source);
                    edit.project.track_mut(track).ok_or("The track to freeze is gone")?.frozen = Some(file);
                    Ok(())
                })
            }),
        }
    }

    fn edit_toolbar(&mut self, ui: &mut Ui) {
        let mut add_clip = false;
        let mut record = false;
        let mut export = false;
        if self.edit.is_none() {
            return;
        }
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_space(4.0);
            ui.menu_button("Edit", |ui| self.edit_menu(ui)).response.on_hover_text("Everything that can be done to the selected clip, stretch of time or track");
            let Some(edit) = self.edit.as_mut() else { return };
            ui.menu_button("Add", |ui| {
                if ui.button("Audio track").clicked() {
                    edit.selected = Selected::Track(edit.project.add_track(TrackKind::Audio));
                }
                if ui.button("MIDI track").clicked() {
                    edit.selected = Selected::Track(edit.project.add_track(TrackKind::Midi));
                }
                if ui.button("Bus").on_hover_text("A channel several tracks can be sent through, with its own effects").clicked() {
                    edit.selected = Selected::Bus(edit.project.add_bus());
                }
                if ui.button("VCA").on_hover_text("A fader that moves a group of tracks' levels together").clicked() {
                    edit.project.add_vca();
                    self.settings.mixer_open = true;
                }
                ui.separator();
                add_clip = ui.button("Clip from a file…").on_hover_text("Put audio or MIDI files on the selected track at the playhead").clicked();
            });
            export = ui.button("Export…").on_hover_text("Write the mix, or each track, as WAV or FLAC").clicked();
            ui.separator();
            let recording = edit.is_recording();
            let label = if recording { RichText::new("Stop recording").color(Color32::WHITE) } else { RichText::new("Record").color(RECORD) };
            let mut button = egui::Button::new(label);
            if recording {
                button = button.fill(RECORD);
            }
            record = ui
                .add(button)
                .on_hover_text(
                    "Record to every armed track from the playhead, each from the input chosen for it in the inspector (Ctrl+R).\n\
                     With the loop selection on, each time round is a take of its own",
                )
                .clicked();
            let project = &mut edit.project;
            ui.toggle_value(&mut self.settings.click, "Click").on_hover_text("The metronome, while playing and recording (C)");
            ui.add(egui::DragValue::new(&mut project.tempo).speed(0.25).range(20.0..=400.0).max_decimals(2).suffix(" bpm")).on_hover_text("Tempo, for the click and the grid. The audio is not changed");
            ui.add(egui::DragValue::new(&mut project.beats).speed(0.05).range(1..=16).suffix(" beats")).on_hover_text("Beats in a bar");
            egui::ComboBox::from_id_salt("count-in").width(88.0).selected_text(count_in_label(self.settings.count_in)).show_ui(ui, |ui| {
                for bars in 0..=4 {
                    ui.selectable_value(&mut self.settings.count_in, bars, count_in_label(bars));
                }
            });
            ui.separator();
            for (action, on) in [(Action::Undo, edit.can_undo()), (Action::Redo, edit.can_redo())] {
                if ui.add_enabled(on, egui::Button::new(action.label())).on_hover_text(action.shortcut()).clicked() {
                    if action == Action::Undo { edit.undo() } else { edit.redo() }
                }
            }
            ui.separator();
            ui.checkbox(&mut edit.snap, "Snap").on_hover_text("Clips snap to each other's edges, the playhead and the grid. Hold Alt to drag freely");
            ui.checkbox(&mut self.settings.grid, "Grid").on_hover_text("Show bars and beats, and snap to them");
            ui.checkbox(&mut edit.all_tracks, "All tracks")
                .on_hover_text("Cutting, copying and pasting a selected stretch of time, and inserting silence, work on every track rather than just the selected one");
            ui.toggle_value(&mut self.settings.mixer_open, "Mixer").on_hover_text("Show or fold away the mixer (M)");
            if let Some(working) = edit.working() {
                ui.spinner();
                ui.weak(working);
            } else if edit.mixing.is_some() {
                ui.weak("mixing down…").on_hover_text("Bringing the mixdown that play mode shows up to date. Playback here does not wait for it");
            }
            if let Some((file, why)) = edit.pool.missing.first() {
                let text = format!("{} file(s) missing", edit.pool.missing.len());
                ui.colored_label(ui.visuals().warn_fg_color, text).on_hover_text(format!("{}: {why}", file.display()));
            }
        });
        ui.add_space(2.0);
        if add_clip {
            self.clip_dialog(ui.ctx());
        }
        if record {
            self.toggle_recording();
        }
        if export {
            self.show_export = true;
        }
    }
}

pub fn count_in_label(bars: u32) -> String {
    match bars {
        0 => "No count-in".into(),
        1 => "1 bar in".into(),
        n => format!("{n} bars in"),
    }
}

/// A touch screen's track header: the name, whether it is muted or
/// soloed, and a button to arm it. The rest is on the track's sheet.
fn touch_header(ui: &mut Ui, lane: &mut project::Lane) {
    let area = ui.max_rect();
    let name = ui.painter().layout(lane.strip.name.clone(), FontId::proportional(13.0), Color32::from_gray(225), area.width());
    let painter = ui.painter().with_clip_rect(Rect::from_min_size(area.min, vec2(area.width(), 32.0)).intersect(ui.clip_rect()));
    painter.galley(area.min + vec2(0.0, 1.0), name, Color32::WHITE);
    if area.height() < 52.0 {
        return;
    }
    let row = Rect::from_min_max(pos2(area.left(), area.bottom() - 30.0), area.max);
    let button = |x: f32, on: bool, text: &str, colour: Color32| -> bool {
        let rect = Rect::from_min_size(pos2(x, row.top()), vec2(34.0, 30.0));
        let response = ui.interact(rect, ui.scope_id().with((lane.id, text)), Sense::click());
        let (fill, ink) = if on { (colour, Color32::BLACK) } else { (Color32::from_gray(58), Color32::from_gray(190)) };
        ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(13.0), ink);
        response.clicked()
    };
    let mut x = row.left();
    if lane.kind == TrackKind::Audio && lane.frozen.is_none() {
        if button(x, lane.armed, "R", RECORD) {
            lane.armed = !lane.armed;
        }
        x += 38.0;
    }
    // Soloed, that is what needs showing; otherwise the mute button does more.
    if lane.strip.solo {
        if button(x, true, "S", Color32::from_rgb(110, 200, 120)) {
            lane.strip.solo = false;
        }
    } else if button(x, lane.strip.mute, "M", Color32::from_rgb(230, 190, 60)) {
        lane.strip.mute = !lane.strip.mute;
    }
}

/// A level on a 60 dB scale, lying on its side.
pub fn level_meter(ui: &mut Ui, level: f32, size: egui::Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let db = 20.0 * level.max(1e-6).log10();
    let along = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    let colour = if db > -1.0 { RECORD } else if db > -9.0 { Color32::from_rgb(230, 190, 60) } else { Color32::from_rgb(110, 200, 120) };
    ui.painter().rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(18, 18, 22));
    ui.painter().rect_filled(Rect::from_min_size(rect.min, vec2(rect.width() * along, rect.height())), CornerRadius::same(2), colour);
}

/// A frame for one mixer strip, with a colour bar and a highlight when selected.
fn strip_frame(ui: &mut Ui, selected: bool, colour: Color32, contents: impl FnOnce(&mut Ui)) {
    let fill = if selected { Color32::from_rgb(52, 54, 64) } else { Color32::from_rgb(36, 37, 43) };
    egui::Frame::new().fill(fill).inner_margin(egui::Margin::same(5)).corner_radius(CornerRadius::same(3)).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width(88.0);
            let (bar, _) = ui.allocate_exact_size(vec2(88.0, 3.0), Sense::hover());
            ui.painter().rect_filled(bar, CornerRadius::ZERO, colour);
            ui.spacing_mut().item_spacing.y = 3.0;
            contents(ui);
        });
    });
}

/// The controls every mixer strip has. Returns whether its name was
/// clicked, to select it for the inspector.
fn strip_controls(ui: &mut Ui, strip: &mut Strip, level: f32, solo: bool) -> bool {
    let effects = if strip.effects.is_empty() { "no effects".to_owned() } else { strip.effects.iter().map(|s| s.effect.name()).collect::<Vec<_>>().join(", ") };
    let name = ui.add(egui::Label::new(RichText::new(strip.name.as_str()).strong()).truncate().sense(Sense::click()));
    let effects = ui.add(egui::Label::new(RichText::new(effects).small().weak()).truncate().sense(Sense::click()));
    let clicked = name.clicked() || effects.on_hover_text("Click to edit the effects in the inspector").clicked();
    ui.spacing_mut().slider_width = 50.0;
    slider(ui, &mut strip.pan, 0.0, |v| egui::Slider::new(v, -1.0..=1.0).show_value(false)).on_hover_text("Pan. Double-click to centre");
    ui.horizontal(|ui| {
        ui.spacing_mut().slider_width = 86.0;
        volume_slider(ui, &mut strip.volume_db, true);
        // A meter of the level being played, on a 60 dB scale.
        let (meter, _) = ui.allocate_exact_size(vec2(6.0, 86.0), Sense::hover());
        ui.painter().rect_filled(meter, CornerRadius::ZERO, Color32::from_rgb(18, 18, 22));
        let db = 20.0 * level.max(1e-6).log10();
        let height = ((db + 60.0) / 60.0).clamp(0.0, 1.0) * meter.height();
        let colour = if db > -0.1 { RECORD } else { Color32::from_rgb(110, 200, 120) };
        ui.painter().rect_filled(Rect::from_min_max(pos2(meter.left(), meter.bottom() - height), meter.max), CornerRadius::ZERO, colour);
    });
    ui.horizontal(|ui| {
        toggle(ui, &mut strip.mute, "M", Color32::from_rgb(230, 190, 60), "Mute");
        if solo {
            toggle(ui, &mut strip.solo, "S", Color32::from_rgb(110, 200, 120), "Solo");
        }
    });
    clicked
}

/// A MIDI clip's notes as a small piano roll.
fn draw_notes(painter: &egui::Painter, rect: Rect, clip: &Clip, song: &crate::midi::MidiSong, x_of: impl Fn(f64) -> f32, colour: Color32) {
    let (lo, hi) = song.notes.iter().fold((127u8, 0u8), |(lo, hi), n| (lo.min(n.key), hi.max(n.key)));
    let keys = (hi.saturating_sub(lo) as f32 + 1.0).max(12.0);
    let area = Rect::from_min_max(rect.min + vec2(0.0, 14.0), rect.max - vec2(0.0, 2.0));
    for note in &song.notes {
        let (from, to) = (note.start - clip.offset, note.end - clip.offset);
        if to < 0.0 || from > clip.length {
            continue;
        }
        let y = area.bottom() - (note.key.saturating_sub(lo) as f32 + 0.5) / keys * area.height();
        let (a, b) = (x_of(clip.start + from.max(0.0)), x_of(clip.start + to.min(clip.length)));
        painter.hline(a..=b.max(a + 1.5), y, Stroke::new((area.height() / keys).clamp(1.0, 3.0), colour));
    }
}

/// Time ticks and labels along the top of the timeline.
fn draw_ticks(painter: &egui::Painter, rect: Rect, start: f64, span: f64) {
    const STEPS: [f64; 14] = [0.01, 0.05, 0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0];
    let per_point = span / rect.width() as f64;
    let step = STEPS.into_iter().find(|s| s / per_point >= 70.0).unwrap_or(1800.0);
    let colour = Color32::from_white_alpha(150);
    for i in (start / step).floor().max(0.0) as i64..=((start + span) / step).ceil() as i64 {
        let t = i as f64 * step;
        let x = rect.left() + ((t - start) / span) as f32 * rect.width();
        painter.vline(x, rect.bottom() - 8.0..=rect.bottom(), Stroke::new(1.0, colour));
        let decimals = if step < 0.1 { 2 } else if step < 1.0 { 1 } else { 0 };
        painter.text(pos2(x + 3.0, rect.bottom() - 5.0), Align2::LEFT_BOTTOM, format_time(t, decimals), FontId::monospace(10.5), colour);
    }
}

/// The grid's lines across a lane, bars brighter than beats.
fn draw_grid(painter: &egui::Painter, rect: Rect, start: f64, span: f64, project: &Project, step: f64) {
    let per_bar = project.beats.max(1) as i64;
    for i in (start / step).floor().max(0.0) as i64..=((start + span) / step).ceil() as i64 {
        let bar = step > project.beat() * 1.01 || i % per_bar == 0;
        let x = rect.left() + ((i as f64 * step - start) / span) as f32 * rect.width();
        painter.vline(x, rect.y_range(), Stroke::new(1.0, Color32::from_white_alpha(if bar { 26 } else { 10 })));
    }
}

/// Bar numbers along the top of the timeline.
fn draw_bars(painter: &egui::Painter, rect: Rect, start: f64, span: f64, project: &Project, step: f64) {
    let (beat, per_bar) = (project.beat(), project.beats.max(1) as i64);
    let colour = Color32::from_white_alpha(150);
    let mut clear = f32::MIN;
    for i in (start / step).floor().max(0.0) as i64..=((start + span) / step).ceil() as i64 {
        let x = rect.left() + ((i as f64 * step - start) / span) as f32 * rect.width();
        let beats = (i as f64 * step / beat).round() as i64;
        let bar = beats % per_bar == 0;
        painter.vline(x, rect.bottom() - if bar { 9.0 } else { 4.0 }..=rect.bottom(), Stroke::new(1.0, colour));
        if bar && x >= clear {
            let drawn = painter.text(pos2(x + 3.0, rect.bottom() - 6.0), Align2::LEFT_BOTTOM, (beats / per_bar + 1).to_string(), FontId::monospace(10.5), colour);
            clear = drawn.right() + 12.0;
        }
    }
}

/// "1 track", "3 buses".
fn plural(n: usize, noun: &str) -> String {
    match (n, noun) {
        (1, _) => format!("1 {noun}"),
        (_, "bus") => format!("{n} buses"),
        _ => format!("{n} {noun}s"),
    }
}

/// Where a point `y` down a list of rows (a point apart) ends up when the
/// rows change from the `old` heights to the `new`: at the same fraction of
/// the same row.
fn moved_point(old: &[f32], new: &[f32], y: f32) -> f32 {
    let (mut top_old, mut top_new) = (0.0, 0.0);
    for (o, n) in old.iter().zip(new) {
        if y < top_old + o + 1.0 {
            return top_new + (y - top_old) / (o + 1.0) * (n + 1.0);
        }
        top_old += o + 1.0;
        top_new += n + 1.0;
    }
    top_new + (y - top_old)
}

#[cfg(test)]
mod tests {
    use super::moved_point;

    #[test]
    fn rows_keep_the_point_under_the_pointer() {
        // The middle of the second row stays the middle of the second row.
        assert_eq!(moved_point(&[99.0, 99.0, 99.0], &[49.0, 49.0, 49.0], 150.0), 75.0);
        // Only the second row grows: a point in the first does not move.
        assert_eq!(moved_point(&[99.0, 99.0], &[99.0, 199.0], 50.0), 50.0);
        assert_eq!(moved_point(&[99.0, 99.0], &[99.0, 199.0], 150.0), 200.0);
        // Below the rows, everything moves by what they grew.
        assert_eq!(moved_point(&[9.0], &[19.0], 30.0), 40.0);
    }
}
