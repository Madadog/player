//! The things that can be done to a project's clips and tracks. The
//! hotkeys, the Edit menu, the inspector and the touch screen's action bar
//! all come through here.

use eframe::egui::{self, Key, Modifiers, Ui};

use crate::app::{App, Mode};
use crate::edit::{Editing, Selected};
use crate::project::Clip;
use crate::session::LoopMode;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Undo,
    Redo,
    Split,
    Cut,
    Copy,
    Paste,
    Duplicate,
    Delete,
    RippleDelete,
    Crop,
    InsertGap,
    Crossfade,
    Heal,
    MuteClip,
    PreviousTake,
    NextTake,
    DeleteTake,
    NudgeLeft,
    NudgeRight,
    FadeInHere,
    FadeOutHere,
    SelectSpan,
    DuplicateTrack,
    TrackUp,
    TrackDown,
    DeleteTrack,
}

/// The Edit menu, in its groups.
pub const MENU: &[&[Action]] = &[
    &[Action::Undo, Action::Redo],
    &[Action::Cut, Action::Copy, Action::Paste, Action::Duplicate, Action::Delete],
    &[Action::Split, Action::Heal, Action::Crossfade, Action::FadeInHere, Action::FadeOutHere, Action::MuteClip],
    &[Action::RippleDelete, Action::InsertGap, Action::Crop, Action::SelectSpan],
    &[Action::PreviousTake, Action::NextTake, Action::DeleteTake],
    &[Action::NudgeLeft, Action::NudgeRight],
    &[Action::DuplicateTrack, Action::TrackUp, Action::TrackDown, Action::DeleteTrack],
];

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Undo => "Undo",
            Action::Redo => "Redo",
            Action::Split => "Split",
            Action::Cut => "Cut",
            Action::Copy => "Copy",
            Action::Paste => "Paste",
            Action::Duplicate => "Duplicate",
            Action::Delete => "Delete",
            Action::RippleDelete => "Delete and close up",
            Action::Crop => "Crop to selection",
            Action::InsertGap => "Insert silence",
            Action::Crossfade => "Crossfade",
            Action::Heal => "Join to next",
            Action::MuteClip => "Mute clip",
            Action::PreviousTake => "Previous take",
            Action::NextTake => "Next take",
            Action::DeleteTake => "Delete take",
            Action::NudgeLeft => "Nudge earlier",
            Action::NudgeRight => "Nudge later",
            Action::FadeInHere => "Fade in to here",
            Action::FadeOutHere => "Fade out from here",
            Action::SelectSpan => "Select the clip's time",
            Action::DuplicateTrack => "Duplicate track",
            Action::TrackUp => "Move track up",
            Action::TrackDown => "Move track down",
            Action::DeleteTrack => "Delete track",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Action::Undo | Action::Redo => "Every change since the project was opened can be undone",
            Action::Split => "Cut the selected clip in two at the playhead, or everything there on the selected track",
            Action::Cut => "Take the selected clip, or the selected stretch of time, to paste elsewhere",
            Action::Copy => "Copy the selected clip, or the selected stretch of time",
            Action::Paste => "Put down what was copied on the selected track at the playhead",
            Action::Duplicate => "A copy of the clip straight after it; of a stretch of time, straight after that",
            Action::Delete => "Remove the selected clip, or cut the selected stretch of time out, leaving a gap",
            Action::RippleDelete => "Remove the clip or stretch of time, and bring what follows forward to fill the gap",
            Action::Crop => "Keep only the selected stretch of time, on every track",
            Action::InsertGap => "Move everything after the playhead later, by the length of the selection or else one bar",
            Action::Crossfade => "Fade the selected clip against the clips it overlaps",
            Action::Heal => "Undo a split: join the clip to the one straight after it",
            Action::MuteClip => "Silence just this clip, or bring it back",
            Action::PreviousTake | Action::NextTake => "Hear another of the takes recorded here",
            Action::DeleteTake => "Throw this take away for the one before it",
            Action::NudgeLeft | Action::NudgeRight => "Move the clip by a hundredth of a second",
            Action::FadeInHere => "Fade the clip in from its start to the playhead",
            Action::FadeOutHere => "Fade the clip out from the playhead to its end",
            Action::SelectSpan => "Select the stretch of time the clip takes up, to loop or record over",
            Action::DuplicateTrack => "A copy of the track, clips and effects and all",
            Action::TrackUp | Action::TrackDown => "Change the order of the tracks",
            Action::DeleteTrack => "Remove the selected track and its clips",
        }
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            Action::Undo => "Ctrl+Z",
            Action::Redo => "Ctrl+Shift+Z",
            Action::Split => "S",
            Action::Cut => "Ctrl+X",
            Action::Copy => "Ctrl+C",
            Action::Paste => "Ctrl+V",
            Action::Duplicate => "Ctrl+D",
            Action::Delete => "Del",
            Action::RippleDelete => "Shift+Del",
            Action::Crossfade => "X",
            Action::Heal => "J",
            Action::MuteClip => "Q",
            Action::PreviousTake => "Shift+T",
            Action::NextTake => "Ctrl+T",
            Action::NudgeLeft => ",",
            Action::NudgeRight => ".",
            Action::Crop | Action::InsertGap | Action::DeleteTake | Action::FadeInHere | Action::FadeOutHere => "",
            Action::SelectSpan => "A",
            Action::DuplicateTrack | Action::TrackUp | Action::TrackDown | Action::DeleteTrack => "",
        }
    }
}

/// What a hotkey nudges a clip by, in seconds.
const NUDGE: f64 = 0.01;

impl Editing {
    /// The selected clip, if it can be changed.
    pub fn active_clip(&self) -> Option<&Clip> {
        self.selected_clip.and_then(|id| self.project.clip(id)).filter(|(t, _)| t.frozen.is_none()).map(|(_, c)| c)
    }

    /// The tracks that edits of a stretch of time apply to.
    fn targets(&self) -> Vec<u64> {
        match self.selected_track().filter(|_| !self.all_tracks) {
            Some(id) => vec![id],
            None if self.all_tracks => self.project.tracks.iter().map(|t| t.id).collect(),
            None => Vec::new(),
        }
    }
}

impl App {
    /// Whether there is anything for an action to work on.
    pub fn can(&self, action: Action) -> bool {
        let Some(edit) = self.edit.as_ref().filter(|e| !e.is_recording()) else { return false };
        let clip = edit.active_clip();
        let span = self.session.selection.is_some() && !edit.targets().is_empty();
        let under = |c: &Clip| self.pos > c.start + 0.001 && self.pos < c.end() - 0.001;
        let track = edit.selected_track();
        match action {
            Action::Undo => edit.can_undo(),
            Action::Redo => edit.can_redo(),
            Action::Split => match clip {
                Some(c) => under(c),
                None => {
                    let targets = edit.targets();
                    edit.project.tracks.iter().filter(|t| t.frozen.is_none() && targets.contains(&t.id)).any(|t| t.clips.iter().any(under))
                }
            },
            Action::Cut | Action::Copy | Action::Duplicate | Action::Delete | Action::RippleDelete => clip.is_some() || span,
            Action::Paste => edit.clipboard.as_ref().is_some_and(|c| !c.is_empty()),
            Action::Crop => self.session.selection.is_some(),
            Action::InsertGap => !edit.targets().is_empty(),
            Action::Crossfade | Action::MuteClip | Action::NudgeLeft | Action::NudgeRight | Action::SelectSpan => clip.is_some(),
            Action::Heal => clip.is_some_and(|c| edit.project.clone().heal(c.id)),
            Action::FadeInHere | Action::FadeOutHere => clip.is_some_and(under),
            Action::PreviousTake | Action::NextTake | Action::DeleteTake => clip.is_some_and(|c| edit.project.take_number(c.id).is_some()),
            Action::DuplicateTrack | Action::DeleteTrack => track.is_some(),
            Action::TrackUp => track.is_some() && edit.project.tracks.first().map(|t| t.id) != track,
            Action::TrackDown => track.is_some() && edit.project.tracks.last().map(|t| t.id) != track,
        }
    }

    pub fn perform(&mut self, action: Action) {
        if !self.can(action) {
            return;
        }
        let pos = self.pos;
        let selection = self.session.selection;
        let mut new_selection = None;
        let edit = self.edit.as_mut().unwrap();
        let clip = edit.active_clip().cloned();
        let targets = edit.targets();
        let project = &mut edit.project;
        match (action, &clip) {
            (Action::Undo, _) => edit.undo(),
            (Action::Redo, _) => edit.redo(),
            (Action::Split, Some(c)) => {
                // What follows the cut is usually what is wanted next.
                edit.selected_clip = project.split(c.id, pos).or(edit.selected_clip);
            }
            (Action::Split, None) => {
                for id in project.tracks.iter().filter(|t| targets.contains(&t.id)).flat_map(|t| &t.clips).map(|c| c.id).collect::<Vec<_>>() {
                    project.split(id, pos);
                }
            }
            (Action::Copy | Action::Cut, _) => {
                edit.clipboard = match (&clip, selection) {
                    (Some(c), _) => project.copy_clip(c.id),
                    (None, Some((a, b))) => Some(project.copy_range(&targets, a, b)),
                    _ => None,
                };
                if action == Action::Cut {
                    self.perform(Action::Delete);
                }
            }
            (Action::Paste, _) => {
                let clipboard = edit.clipboard.clone().unwrap_or_default();
                let track = edit.selected_track();
                let pasted = edit.project.paste(&clipboard, track, pos);
                edit.selected_clip = pasted.first().copied();
                if let Some((lane, _)) = edit.selected_clip.and_then(|id| edit.project.clip(id)) {
                    edit.selected = Selected::Track(lane.id);
                }
            }
            (Action::Duplicate, Some(c)) => edit.selected_clip = project.duplicate(c.id),
            (Action::Duplicate, None) => {
                if let Some((a, b)) = selection {
                    for id in targets {
                        let copy = project.copy_range(&[id], a, b);
                        project.insert_gap(&[id], b, b - a);
                        project.paste(&copy, Some(id), b);
                    }
                }
            }
            (Action::Delete, Some(c)) => {
                project.remove_clip(c.id);
                edit.selected_clip = None;
            }
            (Action::Delete, None) => {
                if let Some((a, b)) = selection {
                    targets.iter().for_each(|id| project.cut_range(*id, a, b));
                }
            }
            (Action::RippleDelete, Some(c)) => {
                let track = project.clip(c.id).map(|(t, _)| t.id).unwrap();
                project.remove_clip(c.id);
                project.ripple_delete(&[track], c.start, c.end());
                edit.selected_clip = None;
            }
            (Action::RippleDelete, None) => {
                if let Some((a, b)) = selection {
                    project.ripple_delete(&targets, a, b);
                    new_selection = Some((None, a));
                }
            }
            (Action::Crop, _) => {
                if let Some((a, b)) = selection {
                    let all: Vec<u64> = project.tracks.iter().map(|t| t.id).collect();
                    project.crop(&all, a, b);
                    edit.selected_clip = None;
                    new_selection = Some((None, 0.0));
                }
            }
            (Action::InsertGap, _) => {
                let bar = project.beat() * project.beats.max(1) as f64;
                project.insert_gap(&targets, pos, selection.map_or(bar, |(a, b)| b - a));
            }
            (Action::Crossfade, Some(c)) => {
                if !project.crossfade(c.id) {
                    self.notify("The clip does not overlap another one");
                }
            }
            (Action::Heal, Some(c)) => drop(project.heal(c.id)),
            (Action::MuteClip, Some(c)) => project.clip_mut(c.id).unwrap().muted = !c.muted,
            (Action::PreviousTake | Action::NextTake, Some(c)) => {
                edit.selected_clip = project.switch_take(c.id, if action == Action::NextTake { 1 } else { -1 });
            }
            (Action::DeleteTake, Some(c)) => edit.selected_clip = project.delete_take(c.id),
            (Action::NudgeLeft, Some(c)) => project.move_clip(c.id, c.start - NUDGE),
            (Action::NudgeRight, Some(c)) => project.move_clip(c.id, c.start + NUDGE),
            (Action::FadeInHere, Some(c)) => project.clip_mut(c.id).unwrap().fade_in = (pos - c.start).min(c.length - c.fade_out),
            (Action::FadeOutHere, Some(c)) => project.clip_mut(c.id).unwrap().fade_out = (c.end() - pos).min(c.length - c.fade_in),
            (Action::SelectSpan, Some(c)) => {
                new_selection = Some((Some((c.start, c.end())), pos));
                edit.selected_clip = None;
            }
            (Action::DuplicateTrack, _) => {
                if let Some(copy) = edit.selected_track().and_then(|id| edit.project.duplicate_track(id)) {
                    edit.selected = Selected::Track(copy);
                }
            }
            (Action::TrackUp | Action::TrackDown, _) => {
                let by = if action == Action::TrackUp { -1 } else { 1 };
                if let Some(id) = edit.selected_track() {
                    edit.project.shift_track(id, by);
                }
            }
            (Action::DeleteTrack, _) => {
                if let Some(id) = edit.selected_track() {
                    edit.project.tracks.retain(|t| t.id != id);
                    edit.selected = Selected::Master;
                    edit.selected_clip = None;
                }
            }
            (_, None) => {}
        }
        if let Some((selection, pos)) = new_selection {
            self.session.selection = selection;
            if selection.is_none() && self.settings.loop_mode == LoopMode::Selection {
                self.settings.loop_mode = LoopMode::Off;
            }
            self.touch_session();
            self.seek(pos);
        }
    }

    pub fn edit_hotkeys(&mut self, ctx: &egui::Context) {
        if ctx.text_edit_focused() || self.edit.is_none() {
            return;
        }
        let pressed = |modifiers: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(modifiers, k));
        let plain = |k: Key| pressed(Modifiers::NONE, k);
        let command = |k: Key| pressed(Modifiers::COMMAND, k);
        if command(Key::R) {
            self.toggle_recording();
        }
        if plain(Key::M) {
            self.settings.mixer_open = !self.settings.mixer_open;
        }
        if plain(Key::C) {
            self.settings.click = !self.settings.click;
        }
        // The more particular combination of keys has to be asked for first.
        let mut action = None;
        if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) || command(Key::Y) {
            action = Some(Action::Redo);
        } else if command(Key::Z) {
            action = Some(Action::Undo);
        } else if command(Key::D) {
            action = Some(Action::Duplicate);
        } else if command(Key::T) {
            action = Some(Action::NextTake);
        } else if pressed(Modifiers::SHIFT, Key::T) {
            action = Some(Action::PreviousTake);
        } else if pressed(Modifiers::SHIFT, Key::Delete) || pressed(Modifiers::SHIFT, Key::Backspace) {
            action = Some(Action::RippleDelete);
        } else {
            const KEYS: [(Key, Action); 9] = [
                (Key::S, Action::Split),
                (Key::X, Action::Crossfade),
                (Key::J, Action::Heal),
                (Key::Q, Action::MuteClip),
                (Key::A, Action::SelectSpan),
                (Key::Comma, Action::NudgeLeft),
                (Key::Period, Action::NudgeRight),
                (Key::Delete, Action::Delete),
                (Key::Backspace, Action::Delete),
            ];
            action = action.or(KEYS.into_iter().find(|(k, _)| plain(*k)).map(|(_, a)| a));
        }
        // The system's own cut, copy and paste arrive as events of their own.
        ctx.input_mut(|i| {
            i.events.retain(|event| {
                let found = match event {
                    egui::Event::Copy => Action::Copy,
                    egui::Event::Cut => Action::Cut,
                    egui::Event::Paste(_) => Action::Paste,
                    _ => return true,
                };
                action = Some(found);
                false
            })
        });
        if let Some(action) = action {
            if matches!(action, Action::Copy | Action::Cut) && self.can(action) {
                // Pasting is only reported while the system's clipboard holds something.
                ctx.copy_text("Woodshed clip".into());
            }
            self.perform(action);
        }
    }

    /// The Edit menu's contents.
    pub fn edit_menu(&mut self, ui: &mut Ui) {
        debug_assert!(self.mode == Mode::Edit);
        ui.set_min_width(210.0);
        let mut chosen = None;
        for (i, group) in MENU.iter().enumerate() {
            if i > 0 {
                ui.separator();
            }
            for &action in *group {
                let button = egui::Button::new(action.label()).shortcut_text(action.shortcut());
                if ui.add_enabled(self.can(action), button).on_hover_text(action.hint()).clicked() {
                    chosen = Some(action);
                }
            }
        }
        if let Some(action) = chosen {
            self.perform(action);
        }
    }
}
