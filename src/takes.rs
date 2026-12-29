//! Recording to a project's tracks: starting and stopping together with
//! playback, lining up what was played with what was heard, and turning
//! the recording into clips.

use std::path::Path;
use std::sync::Arc;

use eframe::egui;

use crate::app::App;
use crate::edit::{Editing, Selected};
use crate::engine::Click;
use crate::project::{self, Loader, Source, TrackKind};
use crate::record::{self, Channels, Monitor, Raw, Recorder, PEAKS_PER_SECOND};
use crate::session::LoopMode;

pub struct Recording {
    /// One recorder per input device in use.
    recorders: Vec<Recorder>,
    /// The peaks each has recorded so far.
    waves: Vec<Vec<f32>>,
    /// Each track being recorded to: the recorder it takes from, and which channels.
    tracks: Vec<(u64, usize, Channels)>,
    start: f64,
    /// What is being gone round, recording a take each time.
    pub region: Option<(f64, f64)>,
    pub gap: f64,
    /// It has got to the loop's end and round again.
    looped: bool,
    last: f64,
    level: f32,
}

impl Recording {
    /// Where on the timeline the part now being recorded started.
    pub fn from(&self) -> f64 {
        self.region.filter(|_| self.looped).map_or(self.start, |r| r.0)
    }

    /// The recorded peaks for a track, or none if it is not being recorded to.
    pub fn wave(&self, track: u64) -> Option<&[f32]> {
        self.tracks.iter().find(|t| t.0 == track).map(|t| &self.waves[t.1][..])
    }

    /// How loud the input is, falling away slowly.
    pub fn level(&self) -> f32 {
        self.level
    }

    /// Take in what has been recorded since last asked.
    fn update(&mut self, pos: f64) {
        self.level *= 0.88;
        for (recorder, wave) in self.recorders.iter().zip(&mut self.waves) {
            recorder.peaks(wave.len(), wave);
            self.level = self.level.max(recorder.level());
        }
        self.looped |= pos < self.last - 0.05;
        self.last = pos;
    }

    /// The peak recorded when the playhead was at `t`, with it now at `pos`.
    pub fn peak_at(wave: &[f32], t: f64, pos: f64) -> f32 {
        let back = ((pos - t) * PEAKS_PER_SECOND as f64) as usize;
        wave.len().checked_sub(back + 1).map_or(0.0, |i| wave[i])
    }
}

/// Take the chosen channels out of a recording and store them as a take.
fn store_take(raw: &Raw, channels: Channels, loader: &Loader, file: &Path) -> Result<Source, String> {
    let take = raw.read()?;
    let samples = project::resample(&take.stereo(channels), take.sample_rate, loader.sample_rate);
    loader.store(file, samples)
}

impl Editing {
    /// Recordings that were cut short, by a crash or a flat battery, are
    /// put on a track of their own.
    pub fn recover_recordings(&mut self) {
        for path in record::abandoned(&self.path) {
            let loader = self.pool.loader();
            let project = self.path.clone();
            self.spawn("Recovering a recording", move || {
                let raw = Raw::existing(&path);
                let made = project::new_media_path(&project, "take").and_then(|file| {
                    let source = store_take(&raw, Channels::Stereo(0), &loader, &file).inspect_err(|_| drop(std::fs::remove_file(&file)))?;
                    Ok((file, source))
                });
                Box::new(move |edit: &mut Editing| {
                    let Ok((file, source)) = made else {
                        // Damaged, or empty: left where it is.
                        raw.keep();
                        return Err(format!("A recording was left unfinished and could not be recovered; it is {}", path.display()));
                    };
                    let length = source.audio.duration();
                    if length < 0.05 {
                        return Ok(());
                    }
                    edit.pool.put(&file, source);
                    let track = edit.project.add_track(TrackKind::Audio);
                    edit.project.track_mut(track).unwrap().strip.name = "Recovered recording".into();
                    edit.selected_clip = edit.project.add_clip(track, &file, 0.0, length);
                    edit.selected = Selected::Track(track);
                    // The raw recording goes only once what replaces it is saved.
                    edit.project.save(&edit.path).inspect_err(|_| raw.keep())?;
                    drop(raw);
                    Ok(())
                })
            });
        }
    }
}

impl App {
    /// The project's metronome.
    pub fn click(&self) -> Option<Click> {
        let project = &self.edit.as_ref()?.project;
        Some(Click { beat: project.beat(), beats: project.beats.max(1), level: self.settings.click_level })
    }

    pub fn recording(&self) -> Option<&Recording> {
        self.edit.as_ref().and_then(|e| e.recording.as_ref())
    }

    pub fn toggle_recording(&mut self) {
        if self.edit.as_ref().is_some_and(|e| e.is_recording()) {
            return self.stop_recording();
        }
        if self.edit.is_none() {
            return;
        }
        if !record::allowed() {
            // The system is asking; recording starts if the answer is yes.
            self.record_when_allowed = Some(std::time::Instant::now());
            return;
        }
        self.record_when_allowed = None;
        // Recording along at another speed would come out of step.
        if self.session.speed != 1.0 {
            self.set_speed(1.0);
            self.notify("Speed is back to normal for recording");
        }
        let (start, gap) = (self.pos, self.settings.loop_gap);
        let region = self.session.selection.filter(|(_, b)| self.settings.loop_mode == LoopMode::Selection && start < *b);
        let (click, bars) = (self.click(), self.settings.count_in);
        let Some(edit) = self.edit.as_mut() else { return };
        // Record to every armed track; with none, the selected one, else a new one.
        let usable = |t: &project::Lane| t.kind == TrackKind::Audio && t.frozen.is_none();
        let mut targets: Vec<u64> = edit.project.tracks.iter().filter(|t| t.armed && usable(t)).map(|t| t.id).collect();
        if targets.is_empty() {
            let selected = edit.selected_track().filter(|id| edit.project.track(*id).is_some_and(usable));
            let id = selected.unwrap_or_else(|| edit.project.add_track(TrackKind::Audio));
            edit.project.track_mut(id).unwrap().armed = true;
            edit.selected = Selected::Track(id);
            targets.push(id);
        }
        // One recorder for each input device the tracks ask for.
        let mut devices: Vec<Option<String>> = Vec::new();
        let mut tracks = Vec::new();
        for id in targets {
            let lane = edit.project.track(id).unwrap();
            let index = devices.iter().position(|d| *d == lane.input).unwrap_or_else(|| {
                devices.push(lane.input.clone());
                devices.len() - 1
            });
            tracks.push((id, index, lane.input_channels));
        }
        edit.monitor = None;
        let started: Result<Vec<Recorder>, String> =
            devices.iter().map(|d| Recorder::start(d.as_deref(), &project::new_media_path(&edit.path, record::PREFIX)?)).collect();
        let recorders = match started {
            Ok(recorders) => recorders,
            Err(e) => return self.error = Some(e),
        };
        let waves = vec![Vec::new(); recorders.len()];
        edit.reveal = tracks.first().map(|t| t.0);
        edit.recording = Some(Recording { recorders, waves, tracks, start, region, gap, looped: false, last: start, level: 0.0 });
        let live = edit.build_live();
        edit.repush = true;
        let mut engine = self.engine.lock().unwrap();
        engine.pause();
        let old = engine.set_live(Some(live));
        engine.set_run_on(true);
        engine.set_loop(region, gap);
        engine.seek(start);
        match click {
            Some(click) if bars > 0 => engine.play_after(bars * click.beats, click),
            _ => engine.play(),
        }
        drop(engine);
        drop(old);
    }

    pub fn stop_recording(&mut self) {
        self.record_when_allowed = None;
        let latency = self.settings.record_latency_ms as f64 / 1000.0;
        let Some(edit) = self.edit.as_mut() else { return };
        let Some(Recording { recorders, tracks, start, region, gap, .. }) = edit.recording.take() else { return };
        edit.repush = true;
        let began_playing = {
            let mut engine = self.engine.lock().unwrap();
            engine.pause();
            engine.set_run_on(false);
            // Back to where it began, to hear it.
            engine.seek(start);
            engine.started_at()
        };
        self.pos = start;
        self.playing = false;
        let mut problems = Vec::new();
        let mut raws = Vec::new();
        for recorder in recorders {
            match recorder.finish() {
                Ok(raw) => raws.push(Some(Arc::new(raw))),
                Err(e) => {
                    problems.push(e);
                    raws.push(None);
                }
            }
        }
        // Stopped while still counting in: there is nothing to keep.
        let Some(heard) = began_playing else {
            self.error = (!problems.is_empty()).then(|| problems.join("; "));
            return;
        };
        for (track, index, channels) in tracks {
            let Some(raw) = raws[index].clone() else { continue };
            let Some(began) = raw.began else {
                problems.push("Nothing arrived from the audio input".into());
                continue;
            };
            // How far into the recording the playing was first heard.
            let lead = match heard.checked_duration_since(began) {
                Some(d) => d.as_secs_f64(),
                None => -began.duration_since(heard).as_secs_f64(),
            };
            let passes = record::passes(raw.seconds, lead + latency, start, region, gap);
            if passes.is_empty() {
                continue;
            }
            let file = match project::new_media_path(&edit.path, "take") {
                Ok(file) => file,
                Err(e) => {
                    raw.keep();
                    problems.push(e);
                    continue;
                }
            };
            let loader = edit.pool.loader();
            // Picking the channels, converting the rate and writing the
            // file are left to another thread.
            edit.spawn("Saving the recording", move || {
                let stored = store_take(&raw, channels, &loader, &file).inspect_err(|_| raw.keep());
                Box::new(move |edit: &mut Editing| {
                    edit.pool.put(&file, stored?);
                    let Some(clip) = edit.project.place_recording(track, &file, &passes) else {
                        raw.keep();
                        return Err("The track cannot take the recording".into());
                    };
                    edit.selected_clip = Some(clip);
                    edit.project.save(&edit.path).inspect_err(|_| raw.keep())
                })
            });
        }
        if !problems.is_empty() {
            self.error = Some(problems.join("; "));
        }
    }

    /// Keep up with a recording, once a frame: its waveform and levels, and
    /// starting one that had to wait for permission.
    pub fn follow_recording(&mut self, ctx: &egui::Context) {
        if let Some(asked) = self.record_when_allowed {
            if record::granted() {
                self.toggle_recording();
            } else if asked.elapsed().as_secs() > 60 {
                self.record_when_allowed = None;
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        // Headphones or a microphone were plugged in or out. What is played
        // carries on through whatever there is now; a recording would no
        // longer line up with it, so that ends here.
        let output_gone = self.output.has_failed();
        if self.recording().is_some_and(|r| output_gone || r.recorders.iter().any(Recorder::has_failed)) {
            self.stop_recording();
            self.notify("The sound device changed, so recording stopped. What was recorded is kept");
        }
        if output_gone {
            self.reopen_output();
        }
        let pos = self.pos;
        let Some(edit) = self.edit.as_mut() else { return };
        if let Some(recording) = &mut edit.recording {
            recording.update(pos);
            ctx.request_repaint();
        }
        // The input is listened to only while something shows its level.
        if !std::mem::take(&mut edit.monitor_wanted) || edit.recording.is_some() {
            edit.monitor = None;
        } else if edit.monitor.is_some() {
            ctx.request_repaint();
        }
    }

    /// How loud the input of the selected track is, for a meter. Asking
    /// opens the input; it closes when a frame goes by without asking.
    pub fn input_level(&mut self) -> f32 {
        let Some(edit) = self.edit.as_mut() else { return 0.0 };
        if let Some(recording) = &edit.recording {
            return recording.level();
        }
        let device = edit.selected_track().and_then(|id| edit.project.track(id)).and_then(|t| t.input.clone());
        edit.monitor_wanted = true;
        if edit.monitor.as_ref().is_none_or(|(m, _)| m.as_ref().is_ok_and(|m| m.device != device)) {
            edit.monitor = (record::granted()).then(|| (Monitor::start(device.as_deref()), 0.0));
        }
        match &mut edit.monitor {
            Some((Ok(monitor), level)) => {
                *level = (*level * 0.88).max(monitor.level());
                *level
            }
            _ => 0.0,
        }
    }
}
