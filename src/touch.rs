//! The interface for fingers: a home screen of recordings, play mode laid
//! out for a phone on a music stand, and the tracks laid out as a pocket
//! multitrack recorder. What is not needed at a glance is on sheets that
//! come up from the bottom of the screen.

use std::path::{Path, PathBuf};

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Modifiers, Painter, Pos2, Rect, RichText, Sense, Shape,
    Stroke, Ui, Vec2,
};

use crate::actions::Action;
use crate::app::{delay_label, format_time, slider, App, Mode, ACCENT, BOOKMARK, DELAYS, LOOP};
use crate::edit::{count_in_label, level_meter, volume_slider, Selected, RECORD};
use crate::project::{self, Project, TrackKind};
use crate::session::{Follow, LoopMode, ViewMode};

const PANEL: Color32 = Color32::from_rgb(28, 29, 34);
const KEY: Color32 = Color32::from_rgb(48, 50, 58);

/// What the touch layout keeps to itself.
#[derive(Default)]
pub struct Touch {
    pub sheet: Option<Sheet>,
    /// Showing the home screen though something is open.
    pub home: bool,
    /// What the home screen lists, looked up when it was last opened.
    listed: Option<Listed>,
    /// The project's name being typed, on its sheet.
    name: String,
    confirm_delete: bool,
    /// Asked for on the command line, whatever the preferences say.
    pub forced: bool,
    /// The style in force is the touch screen's.
    styled: bool,
    /// When the tempo button was tapped, for working out the tempo.
    taps: Vec<f64>,
}

struct Listed {
    recordings: Vec<PathBuf>,
    recent: Vec<PathBuf>,
    /// Recordings are kept where uninstalling the app would delete them.
    #[cfg(target_os = "android")]
    hidden_away: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sheet {
    Speed,
    Key,
    Loop,
    Start,
    View,
    Marks,
    More,
    Playlist,
    Along,
    Track(u64),
    Clip,
    Mixer,
    Record,
    Export,
}

/// Where the touch layout keeps the projects it makes.
pub fn projects_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    let dir = if crate::android::has_storage_access() {
        crate::android::storage_root().join("Music").join("Woodshed")
    } else {
        private_dir()
    };
    #[cfg(not(target_os = "android"))]
    let dir = dirs::audio_dir().or_else(dirs::home_dir).unwrap_or_default().join("Woodshed");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(target_os = "android")]
fn private_dir() -> PathBuf {
    crate::android::shared_dir().or_else(crate::android::data_dir).unwrap_or_default().join("Projects")
}

/// Every folder projects may have been made in.
fn project_dirs() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut dirs = vec![projects_dir()];
    #[cfg(target_os = "android")]
    if !dirs.contains(&private_dir()) {
        dirs.push(private_dir());
    }
    dirs
}

/// Where finished mixes go: somewhere other apps can see, if possible.
fn exports_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    {
        // Even without access to every file, an app may add to Music.
        let shared = crate::android::storage_root().join("Music").join("Woodshed");
        if std::fs::create_dir_all(&shared).is_ok() {
            return shared;
        }
    }
    projects_dir()
}

/// The first of `name`, `name 2`, `name 3`… that is not taken in a folder.
fn unused(dir: &Path, name: &str, extension: &str, number_first: bool) -> PathBuf {
    (1..)
        .map(|n| dir.join(if n == 1 && !number_first { format!("{name}.{extension}") } else { format!("{name} {n}.{extension}") }))
        .find(|p| !p.exists())
        .unwrap()
}

/// A tempo from the times a button was tapped.
fn tapped_tempo(taps: &[f64]) -> Option<f64> {
    let (first, last) = (taps.first()?, taps.last()?);
    (taps.len() > 2).then(|| (60.0 * (taps.len() - 1) as f64 / (last - first)).clamp(20.0, 400.0).round())
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Icon {
    Play,
    Pause,
    Stop,
    Record,
    Start,
    PreviousMark,
    NextMark,
    Back,
    Forward,
    Mark,
    Loop,
    Click,
    Undo,
    Redo,
    Home,
    More,
}

/// Draw an icon about `r` in radius. (The fonts have few of these.)
fn draw_icon(p: &Painter, c: Pos2, r: f32, icon: Icon, colour: Color32) {
    let stroke = Stroke::new((r * 0.22).max(1.5), colour);
    let at = |x: f32, y: f32| c + vec2(x, y) * r;
    let triangle = |x: f32, dir: f32, size: f32| {
        p.add(Shape::convex_polygon(vec![at(x - size * dir, -size * 1.15), at(x + size * dir, 0.0), at(x - size * dir, size * 1.15)], colour, Stroke::NONE));
    };
    let bar = |x: f32, w: f32, h: f32| {
        p.rect_filled(Rect::from_center_size(at(x, 0.0), vec2(w, h) * r), 0.0, colour);
    };
    let arc = |from: f32, to: f32, radius: f32| {
        let points = (0..=20).map(|i| from + (to - from) * i as f32 / 20.0).map(|a| at(a.cos() * radius, a.sin() * radius)).collect();
        p.add(Shape::line(points, stroke));
    };
    match icon {
        Icon::Play => triangle(0.1, 1.0, 0.85),
        Icon::Pause => {
            bar(-0.42, 0.5, 1.8);
            bar(0.42, 0.5, 1.8);
        }
        Icon::Stop => drop(p.rect_filled(Rect::from_center_size(c, Vec2::splat(r * 1.5)), 2.0, colour)),
        Icon::Record => drop(p.circle_filled(c, r * 0.9, colour)),
        Icon::Start => {
            bar(-0.75, 0.25, 1.6);
            triangle(0.2, -1.0, 0.7);
        }
        Icon::PreviousMark | Icon::NextMark => {
            // A flag, with an arrowhead beside it.
            let dir = if icon == Icon::NextMark { 1.0 } else { -1.0 };
            triangle(-0.35 * dir, dir, 0.55);
            bar(0.45 * dir, 0.22, 1.7);
            p.rect_filled(Rect::from_two_pos(at(0.45 * dir, -0.85), at(1.05 * dir, -0.2)), 0.0, BOOKMARK);
        }
        Icon::Back | Icon::Forward => {
            let dir = if icon == Icon::Forward { 1.0 } else { -1.0 };
            triangle(-0.45 * dir, dir, 0.5);
            triangle(0.45 * dir, dir, 0.5);
        }
        Icon::Mark => {
            bar(-0.6, 0.22, 1.9);
            p.rect_filled(Rect::from_two_pos(at(-0.6, -0.95), at(0.35, -0.1)), 0.0, colour);
            p.line_segment([at(0.75, 0.05), at(0.75, 0.95)], stroke);
            p.line_segment([at(0.3, 0.5), at(1.2, 0.5)], stroke);
        }
        Icon::Loop => {
            arc(0.35, 2.8, 0.8);
            arc(3.5, 5.95, 0.8);
            let head = |x: f32, y: f32, d: f32| {
                p.add(Shape::convex_polygon(vec![at(x - 0.38, y), at(x + 0.38, y), at(x, y + 0.45 * d)], colour, Stroke::NONE));
            };
            head(0.78, -0.22, 1.0);
            head(-0.78, 0.22, -1.0);
        }
        Icon::Click => {
            p.add(Shape::closed_line(vec![at(-0.35, -0.9), at(0.35, -0.9), at(0.75, 0.9), at(-0.75, 0.9)], stroke));
            p.line_segment([at(0.0, 0.55), at(0.6, -0.65)], stroke);
        }
        Icon::Undo | Icon::Redo => {
            let d = if icon == Icon::Redo { 1.0 } else { -1.0 };
            let points = (0..=16).map(|i| std::f32::consts::PI * (1.0 + i as f32 / 16.0)).map(|a| at(a.cos() * 0.75, 0.45 + a.sin() * 0.75)).collect();
            p.add(Shape::line(points, stroke));
            p.add(Shape::convex_polygon(vec![at(0.75 * d - 0.42, 0.25), at(0.75 * d + 0.42, 0.25), at(0.75 * d, 0.8)], colour, Stroke::NONE));
        }
        Icon::Home => {
            p.add(Shape::line(vec![at(0.45, -0.85), at(-0.45, 0.0), at(0.45, 0.85)], stroke));
        }
        Icon::More => {
            for y in [-0.7, 0.0, 0.7] {
                p.circle_filled(at(0.0, y), r * 0.2, colour);
            }
        }
    }
}

/// A button that is an icon, lit in a colour when on.
fn icon_key(ui: &mut Ui, icon: Icon, size: Vec2, on: Option<Color32>, enabled: bool, name: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let fill = match on {
        Some(colour) => colour,
        None if response.is_pointer_button_down_on() => Color32::from_rgb(80, 84, 96),
        None => KEY,
    };
    let ink = match (enabled, on) {
        (false, _) => Color32::from_gray(90),
        (_, Some(_)) => Color32::BLACK,
        _ => Color32::from_gray(225),
    };
    ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
    draw_icon(ui.painter(), rect.center(), (size.min_elem() * 0.24).min(17.0), icon, ink);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name));
    response.on_hover_text(name)
}

/// A button of two lines: what it sets, and what that is now.
fn chip(ui: &mut Ui, width: f32, name: &str, value: &str, lit: Option<Color32>) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 46.0), Sense::click());
    let fill = if response.is_pointer_button_down_on() { Color32::from_rgb(80, 84, 96) } else { KEY };
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, CornerRadius::same(10), fill);
    if let Some(colour) = lit {
        painter.rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.5, colour), egui::StrokeKind::Inside);
    }
    painter.text(rect.center_top() + vec2(0.0, 6.0), Align2::CENTER_TOP, name, FontId::proportional(11.0), Color32::from_gray(160));
    painter.text(rect.center_bottom() - vec2(0.0, 6.0), Align2::CENTER_BOTTOM, value, FontId::proportional(16.0), lit.unwrap_or(Color32::from_gray(230)));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{name}: {value}")));
    response.clicked()
}

/// Buttons side by side, one of them chosen.
fn choices<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, String)]) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        for (option, label) in options {
            changed |= ui.selectable_value(value, *option, label).changed();
        }
    });
    changed
}

/// A row of things of different heights, centred on one line.
fn row<R>(ui: &mut Ui, height: f32, contents: impl FnOnce(&mut Ui) -> R) -> R {
    let size = vec2(ui.available_width(), height);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), contents).inner
}

/// A row that scrolls sideways where it does not fit.
fn sideways(ui: &mut Ui, id: &str, contents: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::horizontal()
        .id_salt(id)
        .auto_shrink([false, true])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| row(ui, ui.available_height().min(44.0), contents));
}

impl App {
    /// Larger text and controls for fingers, or the usual ones.
    pub fn apply_touch_style(&mut self, ctx: &egui::Context) {
        let on = self.touch_on();
        if on == self.touch.styled {
            return;
        }
        self.touch.styled = on;
        let mut style = egui::Style { visuals: egui::Visuals::dark(), ..egui::Style::default() };
        if on {
            use egui::TextStyle as T;
            style.text_styles = [
                (T::Small, FontId::proportional(12.0)),
                (T::Body, FontId::proportional(15.0)),
                (T::Button, FontId::proportional(15.0)),
                (T::Heading, FontId::proportional(21.0)),
                (T::Monospace, FontId::monospace(14.0)),
            ]
            .into();
            let spacing = &mut style.spacing;
            spacing.interact_size = vec2(44.0, 36.0);
            spacing.button_padding = vec2(12.0, 8.0);
            spacing.item_spacing = vec2(8.0, 8.0);
            spacing.icon_width = 24.0;
            spacing.icon_width_inner = 14.0;
            spacing.slider_rail_height = 8.0;
            spacing.combo_width = 140.0;
            spacing.scroll = egui::style::ScrollStyle::floating();
            for widget in [&mut style.visuals.widgets.inactive, &mut style.visuals.widgets.hovered, &mut style.visuals.widgets.active] {
                widget.corner_radius = CornerRadius::same(8);
            }
        }
        ctx.set_style_of(egui::Theme::Dark, style);
    }

    pub fn open_track_sheet(&mut self, track: u64) {
        self.touch.sheet = Some(Sheet::Track(track));
    }

    /// The whole touch layout.
    pub fn touch_frame(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::BrowserBack)) {
            self.go_back(&ctx);
        }
        if self.touch.home || (self.loaded.is_none() && self.loading.is_none()) {
            self.home_screen(ui);
            return self.show_sheet(&ctx);
        }
        self.touch.listed = None;
        let tracks = self.mode == Mode::Edit && self.edit.is_some();
        // Lying down, there is width to spare and no height.
        let wide = ui.max_rect().width() > 640.0 && ui.max_rect().height() < 560.0;
        let frame = egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(8, 5));
        if !self.fullscreen {
            egui::Panel::top("touch-top").frame(frame).show(ui, |ui| self.touch_top(ui, wide));
        }
        egui::Panel::bottom("touch-bottom").frame(frame).resizable(false).show(ui, |ui| {
            if tracks && wide {
                row(ui, 60.0, |ui| {
                    let transport = 390.0;
                    let size = vec2(ui.available_width() - transport - 8.0, 44.0);
                    ui.allocate_ui(size, |ui| self.touch_actions(ui));
                    self.recorder_transport(ui);
                });
            } else if tracks {
                self.touch_actions(ui);
                self.recorder_transport(ui);
            } else {
                self.stand_controls(ui, wide);
            }
        });
        egui::CentralPanel::no_frame().show(ui, |ui| {
            if self.loading.is_some() {
                self.empty_state(ui);
            } else if tracks {
                self.edit_view(ui);
            } else if self.settings.view == ViewMode::Playlist {
                self.playlist_table(ui);
            } else {
                self.display(ui);
            }
        });
        self.show_sheet(&ctx);
    }

    /// The phone's back button: out of whatever is in front.
    fn go_back(&mut self, ctx: &egui::Context) {
        if self.show_preferences || self.show_help {
            (self.show_preferences, self.show_help) = (false, false);
        } else if self.touch.sheet.take().is_some() {
        } else if self.fullscreen {
            self.set_fullscreen(false, ctx);
        } else if self.recording().is_some() {
            self.stop_recording();
        } else if !self.touch.home && self.loaded.is_some() {
            self.go_home();
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn go_home(&mut self) {
        self.stop_recording();
        if self.playing {
            self.toggle_play();
        }
        self.touch.home = true;
        self.touch.sheet = None;
        self.touch.listed = None;
    }

    // --------------------------------------------------------------- home

    fn home_screen(&mut self, ui: &mut Ui) {
        if self.touch.listed.is_none() {
            let mut found: Vec<(std::time::SystemTime, PathBuf)> = project_dirs()
                .iter()
                .filter_map(|dir| std::fs::read_dir(dir).ok())
                .flat_map(|entries| entries.flatten())
                .filter(|e| project::is_project(&e.path()))
                .map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), e.path()))
                .collect();
            found.sort_by(|a, b| b.cmp(a));
            let recordings: Vec<PathBuf> = found.into_iter().map(|f| f.1).collect();
            let recent = self.settings.recent.iter().filter(|p| !recordings.contains(p) && p.exists()).take(12).cloned().collect();
            self.touch.listed = Some(Listed {
                recordings,
                recent,
                #[cfg(target_os = "android")]
                hidden_away: !crate::android::has_storage_access(),
            });
        }
        let listed = self.touch.listed.take().unwrap();
        let (mut open, mut new, mut dialog, mut resume) = (None, false, false, false);
        #[allow(unused_mut)]
        let mut relist = false;
        egui::CentralPanel::default().frame(egui::Frame::new().fill(PANEL).inner_margin(14.0)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Woodshed");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icon_key(ui, Icon::More, Vec2::splat(44.0), None, true, "Preferences").clicked() {
                        self.show_preferences = true;
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let size = vec2((ui.available_width() - 8.0) / 2.0, 64.0);
                let label = RichText::new("New recording").size(17.0).strong().color(Color32::BLACK);
                new = ui.add_sized(size, egui::Button::new(label).fill(RECORD)).clicked();
                dialog = ui.add_sized(size, egui::Button::new(RichText::new("Open a file…").size(17.0))).clicked();
            });
            if let (Some(loaded), true) = (&self.loaded, self.loading.is_none()) {
                let label = format!("Back to {}", loaded.track.name);
                resume = ui.add_sized(vec2(ui.available_width(), 44.0), egui::Button::new(label).truncate()).clicked();
            }
            if let Some(loading) = &self.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Opening {}…", loading.name));
                });
            }
            ui.add_space(6.0);
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                #[cfg(target_os = "android")]
                if listed.hidden_away {
                    ui.weak("Recordings are kept inside the app, so uninstalling it deletes them. With access to your files, new ones go in Music/Woodshed.");
                    ui.horizontal(|ui| {
                        if ui.button("Allow access…").clicked() {
                            crate::android::request_storage_access();
                        }
                        relist = ui.button("Look again").clicked();
                    });
                }
                for (title, files) in [("Recordings", &listed.recordings), ("Recently opened", &listed.recent)] {
                    if files.is_empty() {
                        continue;
                    }
                    ui.add_space(6.0);
                    ui.label(RichText::new(title).strong().color(ACCENT));
                    for path in files {
                        let row = egui::Button::new(RichText::new(stem(path)).size(16.0)).truncate().fill(KEY);
                        let kind = if project::is_project(path) { "tracks".to_owned() } else { path.extension().unwrap_or_default().to_string_lossy().to_uppercase() };
                        let response = ui.scope(|ui| {
                            ui.style_mut().spacing.button_padding.x = 14.0;
                            ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| ui.add_sized(vec2(ui.available_width(), 48.0), row.right_text(RichText::new(kind).small().weak()))).inner
                        });
                        if response.inner.clicked() {
                            open = Some(path.clone());
                        }
                    }
                }
                if listed.recordings.is_empty() && listed.recent.is_empty() {
                    ui.add_space(20.0);
                    ui.vertical_centered(|ui| {
                        ui.weak("Record yourself, track upon track, or open a song to play along to.");
                    });
                }
            });
        });
        if !relist {
            self.touch.listed = Some(listed);
        }
        if new {
            self.new_recording(ui.ctx());
        }
        if dialog {
            self.open_dialog(ui.ctx());
        }
        if resume {
            self.touch.home = false;
        }
        if let Some(path) = open {
            if self.current_path.as_deref() == Some(&path) && self.loaded.is_some() {
                self.touch.home = false;
            } else {
                // A recording is opened to go on with it.
                self.enter_edit = project::is_project(&path);
                self.open(&path, ui.ctx());
            }
        }
    }

    /// Start a project with one track, ready to record.
    fn new_recording(&mut self, ctx: &egui::Context) {
        let path = unused(&projects_dir(), "Recording", project::EXTENSION, true);
        let mut new = Project::default();
        let track = new.add_track(TrackKind::Audio);
        let lane = new.track_mut(track).unwrap();
        (lane.strip.name, lane.armed) = ("Track 1".into(), true);
        match new.save(&path) {
            Ok(()) => {
                self.enter_edit = true;
                self.open(&path, ctx);
            }
            Err(e) => self.error = Some(e),
        }
    }

    // ---------------------------------------------------------------- top

    fn touch_top(&mut self, ui: &mut Ui, wide: bool) {
        let tracks = self.mode == Mode::Edit;
        row(ui, 44.0, |ui| {
            if icon_key(ui, Icon::Home, Vec2::splat(44.0), None, true, "Home").clicked() {
                self.go_home();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_key(ui, Icon::More, Vec2::splat(44.0), None, true, "More").clicked() {
                    self.touch.name = self.loaded.as_ref().map(|l| l.track.name.clone()).unwrap_or_default();
                    self.touch.confirm_delete = false;
                    self.touch.sheet = Some(Sheet::More);
                }
                ui.spacing_mut().item_spacing.x = 2.0;
                let tab = |on: bool, text: &str| {
                    let label = RichText::new(text).color(if on { Color32::BLACK } else { Color32::from_gray(210) });
                    egui::Button::new(label).fill(if on { ACCENT } else { KEY }).min_size(vec2(58.0, 40.0))
                };
                if ui.add(tab(tracks, "Tracks")).clicked() && !tracks {
                    if self.edit.is_some() {
                        self.set_mode(Mode::Edit);
                    } else {
                        self.touch.sheet = Some(Sheet::Along);
                    }
                }
                if ui.add(tab(!tracks, "Play")).clicked() && tracks {
                    self.set_mode(Mode::Play);
                }
                ui.add_space(6.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let name = match (&self.loading, &self.loaded) {
                        (Some(loading), _) => format!("Opening {}…", loading.name),
                        (_, Some(loaded)) => loaded.track.name.clone(),
                        _ => String::new(),
                    };
                    if wide && !tracks && !self.session.bookmarks.is_empty() {
                        ui.add_sized(vec2(170.0, 40.0), egui::Label::new(RichText::new(name).strong()).truncate());
                        self.marks_strip(ui);
                    } else {
                        ui.add(egui::Label::new(RichText::new(name).strong()).truncate());
                    }
                });
            });
        });
    }

    // --------------------------------------------------------------- play

    /// The bookmarks as buttons to jump to.
    fn marks_strip(&mut self, ui: &mut Ui) {
        let current = self.session.bookmarks.iter().rposition(|b| b.time <= self.pos + 1e-6);
        let mut seek = None;
        sideways(ui, "marks", |ui| {
            for (i, bookmark) in self.session.bookmarks.iter().enumerate() {
                let on = current == Some(i);
                let label = RichText::new(&bookmark.label).color(if on { Color32::BLACK } else { BOOKMARK });
                let response = ui.add(egui::Button::new(label).fill(if on { BOOKMARK } else { KEY }).min_size(vec2(44.0, 38.0)));
                if response.clicked() {
                    seek = Some(bookmark.time);
                }
            }
        });
        if let Some(time) = seek {
            self.seek_and_show(time);
        }
    }

    /// Everything under the music in play mode.
    fn stand_controls(&mut self, ui: &mut Ui, wide: bool) {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        if !wide && !self.session.bookmarks.is_empty() {
            self.marks_strip(ui);
        }
        ui.horizontal(|ui| {
            let mono = |t: f64| RichText::new(format_time(t, 0)).monospace();
            ui.label(mono(self.pos));
            let width = (ui.available_width() - 50.0).max(50.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, 32.0), Sense::click_and_drag());
            self.seek_bar(ui, rect, &response);
            ui.label(mono(self.duration()));
        });
        if wide {
            row(ui, 56.0, |ui| {
                self.stand_transport(ui, 380.0, 56.0);
                ui.add_space(4.0);
                self.stand_chips(ui);
            });
        } else {
            ui.horizontal(|ui| self.stand_chips(ui));
            row(ui, 72.0, |ui| self.stand_transport(ui, ui.available_width(), 72.0));
        }
    }

    fn stand_transport(&mut self, ui: &mut Ui, width: f32, height: f32) {
        let gap = ui.spacing().item_spacing.x;
        let play = height * 1.35;
        let side = ((width - play - 5.0 * gap) / 5.0).max(36.0);
        let small = vec2(side, height - 12.0);
        let step = self.settings.seek_step;
        let marks = !self.session.bookmarks.is_empty();
        if icon_key(ui, if marks { Icon::PreviousMark } else { Icon::Start }, small, None, true, "Back a bookmark, or to the start").clicked() {
            self.previous_bookmark();
        }
        let back = icon_key(ui, Icon::Back, small, None, true, "Back a little; hold for further");
        if back.clicked() {
            self.seek_and_show(self.pos - step);
        } else if back.long_touched() {
            self.seek_and_show(self.pos - self.settings.seek_step_large);
        }
        let icon = if self.playing { Icon::Pause } else { Icon::Play };
        if icon_key(ui, icon, vec2(play, height), Some(ACCENT), true, "Play or pause").clicked() {
            self.toggle_play();
        }
        let forward = icon_key(ui, Icon::Forward, small, None, true, "On a little; hold for further");
        if forward.clicked() {
            self.seek_and_show(self.pos + step);
        } else if forward.long_touched() {
            self.seek_and_show(self.pos + self.settings.seek_step_large);
        }
        if icon_key(ui, Icon::NextMark, small, None, marks, "On to the next bookmark").clicked() {
            self.next_bookmark();
        }
        let mark = icon_key(ui, Icon::Mark, small, None, true, "Bookmark this place; hold to edit the bookmarks");
        if mark.clicked() {
            self.add_bookmark(false);
        } else if mark.long_touched() {
            self.touch.sheet = Some(Sheet::Marks);
        }
    }

    fn stand_chips(&mut self, ui: &mut Ui) {
        let gap = ui.spacing().item_spacing.x;
        let width = ((ui.available_width() - 4.0 * gap) / 5.0).max(48.0);
        let speed = self.session.speed;
        let transpose = self.session.transpose;
        let looped = self.settings.loop_mode;
        let key = if transpose == 0.0 { "0".to_owned() } else { format!("{:+}", (transpose * 10.0).round() / 10.0) };
        let loop_label = match looped {
            LoopMode::Off => "Off",
            LoopMode::Selection if self.session.selection.is_none() => "Off",
            LoopMode::Selection => "A – B",
            LoopMode::Section => "Section",
            LoopMode::Track => "All",
        };
        let delay = self.settings.start_delay;
        let count = if delay == 0 { "Off".to_owned() } else { format!("{delay} s") };
        let view = match self.settings.view {
            ViewMode::Waveform => "Wave",
            ViewMode::Spectrogram => "Spectro",
            other => other.label(),
        };
        let chips = [
            (Sheet::Speed, "Speed", format!("{:.0}%", speed * 100.0), (speed != 1.0).then_some(ACCENT)),
            (Sheet::Key, "Key", key, (transpose != 0.0).then_some(ACCENT)),
            (Sheet::Loop, "Loop", loop_label.to_owned(), (looped != LoopMode::Off && (looped != LoopMode::Selection || self.session.selection.is_some())).then_some(LOOP)),
            (Sheet::Start, "Count", count, (delay > 0).then_some(ACCENT)),
            (Sheet::View, "View", view.to_owned(), None),
        ];
        for (sheet, name, value, lit) in chips {
            if chip(ui, width, name, &value, lit) {
                self.touch.sheet = Some(sheet);
            }
        }
    }

    // ------------------------------------------------------------- tracks

    /// What can be done with what is selected.
    fn touch_actions(&mut self, ui: &mut Ui) {
        if let Some(recording) = self.recording() {
            let (level, since) = (recording.level(), (self.pos - recording.from()).max(0.0));
            ui.horizontal(|ui| {
                ui.set_min_height(44.0);
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                ui.painter().circle_filled(dot.center(), 8.0, RECORD);
                ui.label(RichText::new(format_time(since, 1)).monospace().size(20.0));
                level_meter(ui, level, vec2(ui.available_width(), 16.0));
            });
            return;
        }
        let Some(edit) = &self.edit else { return };
        let (clip, takes) = (edit.active_clip().map(|c| (c.id, c.muted)), edit.active_clip().and_then(|c| edit.project.take_number(c.id)));
        let range_tool = edit.range_tool;
        let working = edit.working();
        let range = self.session.selection.is_some() && clip.is_none();
        let mut chosen = None;
        let mut sheet = None;
        row(ui, 44.0, |ui| {
            for (icon, action) in [(Icon::Undo, Action::Undo), (Icon::Redo, Action::Redo)] {
                if icon_key(ui, icon, vec2(42.0, 44.0), None, self.can(action), action.label()).clicked() {
                    chosen = Some(action);
                }
            }
            sideways(ui, "actions", |ui| {
                let key = |ui: &mut Ui, label: &str, enabled: bool| {
                    ui.add_enabled(enabled, egui::Button::new(label).fill(KEY).min_size(vec2(44.0, 44.0))).clicked()
                };
                let mut act = |ui: &mut Ui, app: &App, action: Action, label: &str| {
                    if key(ui, label, app.can(action)) {
                        chosen = Some(action);
                    }
                };
                if let Some((_, muted)) = clip {
                    if let Some((number, count)) = takes {
                        act(ui, self, Action::PreviousTake, "‹");
                        ui.label(format!("Take {number}/{count}"));
                        act(ui, self, Action::NextTake, "›");
                    }
                    act(ui, self, Action::Split, "Split");
                    if key(ui, "Clip…", true) {
                        sheet = Some(Sheet::Clip);
                    }
                    act(ui, self, Action::Duplicate, "Duplicate");
                    act(ui, self, Action::Copy, "Copy");
                    act(ui, self, Action::Delete, "Delete");
                    act(ui, self, Action::RippleDelete, "Delete & close up");
                    act(ui, self, Action::MuteClip, if muted { "Unmute" } else { "Mute" });
                    act(ui, self, Action::Crossfade, "Crossfade");
                    act(ui, self, Action::Heal, "Join");
                    act(ui, self, Action::SelectSpan, "Select range");
                    if takes.is_some() {
                        act(ui, self, Action::DeleteTake, "Delete take");
                    }
                    return;
                }
                let label = RichText::new("Select").color(if range_tool { Color32::BLACK } else { Color32::from_gray(225) });
                if ui.add(egui::Button::new(label).fill(if range_tool { LOOP } else { KEY }).min_size(vec2(44.0, 44.0))).clicked() {
                    self.edit.as_mut().unwrap().range_tool = !range_tool;
                }
                if range {
                    let edit = self.edit.as_mut().unwrap();
                    ui.checkbox(&mut edit.all_tracks, "All tracks");
                    act(ui, self, Action::Copy, "Copy");
                    act(ui, self, Action::Delete, "Delete");
                    act(ui, self, Action::RippleDelete, "Delete & close up");
                    act(ui, self, Action::Crop, "Crop");
                    act(ui, self, Action::Duplicate, "Duplicate");
                    if key(ui, "Clear", true) {
                        self.session.selection = None;
                        self.settings.loop_mode = LoopMode::Off;
                        self.touch_session();
                    }
                }
                if self.can(Action::Paste) {
                    act(ui, self, Action::Paste, "Paste");
                }
                if key(ui, "+ Track", true) {
                    let edit = self.edit.as_mut().unwrap();
                    let id = edit.project.add_track(TrackKind::Audio);
                    // The new track is the one to record next.
                    edit.project.tracks.iter_mut().for_each(|t| t.armed = t.id == id);
                    edit.selected = Selected::Track(id);
                    edit.reveal = Some(id);
                }
                if key(ui, "+ File…", true) {
                    self.clip_dialog(ui.ctx());
                }
                if key(ui, "Mixer", true) {
                    sheet = Some(Sheet::Mixer);
                }
                if !range {
                    act(ui, self, Action::Split, "Split track");
                }
                if let Some(working) = working {
                    ui.spinner();
                    ui.weak(working);
                }
            });
        });
        if let Some(action) = chosen {
            self.perform(action);
        }
        if sheet.is_some() {
            self.touch.sheet = sheet;
        }
    }

    fn recorder_transport(&mut self, ui: &mut Ui) {
        let recording = self.recording().is_some();
        let tall = if ui.available_height() < 64.0 { 58.0 } else { 64.0 };
        row(ui, tall, |ui| {
            let gap = ui.spacing().item_spacing.x;
            let big = 96.0f32.min(ui.available_width() * 0.24);
            let side = ((ui.available_width() - 2.0 * big - 5.0 * gap) / 4.0).clamp(40.0, 90.0);
            let small = vec2(side, 56.0);
            // In the middle, on a screen with room to spare.
            ui.add_space(((ui.available_width() - 2.0 * big - 4.0 * side - 5.0 * gap) * 0.5).max(0.0));
            if icon_key(ui, Icon::Start, small, None, !recording, "To the start").clicked() {
                self.seek_and_show(0.0);
            }
            let looped = self.settings.loop_mode != LoopMode::Off;
            if icon_key(ui, Icon::Loop, small, looped.then_some(LOOP), !recording, "Loop the selection").clicked() {
                self.toggle_loop();
            }
            let icon = if recording || self.playing { Icon::Pause } else { Icon::Play };
            if icon_key(ui, icon, vec2(big, tall), Some(ACCENT), !recording, "Play or pause").clicked() {
                self.toggle_play();
            }
            let icon = if recording { Icon::Stop } else { Icon::Record };
            if icon_key(ui, icon, vec2(big, tall), Some(RECORD), true, "Record, or stop recording").clicked() {
                self.toggle_recording();
            }
            let click = self.settings.click;
            if icon_key(ui, Icon::Click, small, click.then_some(ACCENT), true, "Metronome").clicked() {
                self.settings.click = !click;
            }
            if icon_key(ui, Icon::More, small, None, !recording, "Input, tempo and count-in").clicked() {
                self.touch.sheet = Some(Sheet::Record);
            }
        });
    }

    /// Loop the selected stretch of time; failing that, the selected clip's.
    fn toggle_loop(&mut self) {
        if self.settings.loop_mode != LoopMode::Off {
            self.settings.loop_mode = LoopMode::Off;
            return;
        }
        if self.session.selection.is_none() {
            self.session.selection = self.edit.as_ref().and_then(|e| e.active_clip()).map(|c| (c.start, c.end()));
        }
        if self.session.selection.is_some() {
            self.settings.loop_mode = LoopMode::Selection;
            self.touch_session();
        } else {
            self.notify("To loop, first tap a clip, or drag over some time with Select");
        }
    }

    // ------------------------------------------------------------- sheets

    fn show_sheet(&mut self, ctx: &egui::Context) {
        let Some(sheet) = self.touch.sheet else { return };
        let screen = screen_rect(ctx);
        let width = screen.width().min(620.0);
        // Sheets used while listening leave what is behind them in view.
        let live = matches!(sheet, Sheet::Speed | Sheet::Key | Sheet::Loop | Sheet::Start | Sheet::View);
        // Each its own, or it would start at the height of the one before.
        let id = egui::Id::unique(("sheet", format!("{sheet:?}")));
        let below = ctx.content_rect().bottom() - screen.bottom();
        let area = egui::Modal::default_area(id).anchor(Align2::CENTER_BOTTOM, vec2(screen.center().x - ctx.content_rect().center().x, -below));
        let frame = egui::Frame::new().fill(Color32::from_rgb(38, 40, 47)).corner_radius(CornerRadius { nw: 16, ne: 16, sw: 0, se: 0 }).inner_margin(egui::Margin::symmetric(16, 12));
        let modal = egui::Modal::new(id)
            .area(area)
            .frame(frame)
            .backdrop_color(if live { Color32::TRANSPARENT } else { Color32::from_black_alpha(120) })
            .show(ctx, |ui| {
                ui.set_width(width - 32.0);
                let mut close = false;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(self.sheet_title(sheet)).size(18.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close = ui.add(egui::Button::new("Done").min_size(vec2(64.0, 40.0))).clicked();
                    });
                });
                let room = (screen.height() * 0.8 - 80.0).max(120.0);
                egui::ScrollArea::vertical().id_salt(format!("{sheet:?}")).max_height(room).min_scrolled_height(room).show(ui, |ui| {
                    ui.spacing_mut().slider_width = (ui.available_width() - 190.0).max(110.0);
                    self.sheet_contents(ui, sheet);
                    ui.add_space(6.0);
                });
                close
            });
        // Something in the sheet may have put another in its place.
        if (modal.inner || modal.should_close()) && self.touch.sheet == Some(sheet) {
            self.touch.sheet = None;
        }
    }

    fn sheet_title(&self, sheet: Sheet) -> String {
        match sheet {
            Sheet::Speed => "Speed".into(),
            Sheet::Key => "Key".into(),
            Sheet::Loop => "Loop".into(),
            Sheet::Start => "Count before playing".into(),
            Sheet::View => "View".into(),
            Sheet::Marks => "Bookmarks".into(),
            Sheet::More => self.loaded.as_ref().map_or("More".into(), |l| l.track.name.clone()),
            Sheet::Playlist => "Playlists".into(),
            Sheet::Along => "Record along".into(),
            Sheet::Track(id) => self.edit.as_ref().and_then(|e| e.project.track(id)).map_or("Track".into(), |t| t.strip.name.clone()),
            Sheet::Clip => "Clip".into(),
            Sheet::Mixer => "Mixer".into(),
            Sheet::Record => "Recording".into(),
            Sheet::Export => "Export".into(),
        }
    }

    fn sheet_contents(&mut self, ui: &mut Ui, sheet: Sheet) {
        match sheet {
            Sheet::Speed => self.speed_sheet(ui),
            Sheet::Key => self.key_sheet(ui),
            Sheet::Loop => self.loop_sheet(ui),
            Sheet::Start => {
                ui.weak("Time to get your hands to the instrument after pressing play.");
                choices(ui, &mut self.settings.start_delay, &DELAYS.map(|d| (d, delay_label(d))));
            }
            Sheet::View => self.view_sheet(ui),
            Sheet::Marks => {
                let height = 120.0 + 46.0 * self.session.bookmarks.len() as f32;
                self.bookmark_list(ui, height);
            }
            Sheet::More => self.more_sheet(ui),
            Sheet::Playlist => self.playlist(ui, 420.0),
            Sheet::Along => {
                ui.label("Makes a project with this song on its first track, and a second track for you to record on while it plays.");
                ui.weak("Wear headphones, or the song will be recorded again through the microphone.");
                if ui.add_sized(vec2(ui.available_width(), 52.0), egui::Button::new(RichText::new("Record along with this song").color(Color32::BLACK).strong()).fill(RECORD)).clicked() {
                    self.make_project(ui.ctx());
                }
            }
            Sheet::Track(id) => self.track_sheet(ui, id),
            Sheet::Clip => {
                if self.edit.as_ref().is_some_and(|e| e.active_clip().is_none()) {
                    self.touch.sheet = None;
                } else {
                    self.clip_panel(ui);
                }
            }
            Sheet::Mixer => {
                ui.weak("A strip for each track. Tap its name to change its effects.");
                let before = self.edit.as_ref().map(|e| e.selected);
                self.mixer(ui);
                ui.separator();
                self.effects_panel(ui);
                if let (Some(edit), Some(before)) = (&self.edit, before) {
                    if edit.selected != before {
                        ui.ctx().request_repaint();
                    }
                }
            }
            Sheet::Record => self.record_sheet(ui),
            Sheet::Export => {
                self.export_options(ui);
                ui.add_space(4.0);
                let busy = self.is_exporting();
                let label = if busy { "Exporting…" } else { "Export" };
                let button = egui::Button::new(RichText::new(label).color(Color32::BLACK).strong()).fill(ACCENT);
                if ui.add_enabled_ui(!busy, |ui| ui.add_sized(vec2(ui.available_width(), 50.0), button)).inner.clicked() {
                    let name = self.loaded.as_ref().map_or("Mix".into(), |l| l.track.name.clone());
                    let path = unused(&exports_dir(), &name, self.settings.export.format.extension(), false);
                    self.start_export(path, ui.ctx());
                    self.touch.sheet = None;
                }
            }
        }
    }

    fn speed_sheet(&mut self, ui: &mut Ui) {
        let speed = self.session.speed;
        let size = speed.abs();
        ui.horizontal(|ui| {
            for (label, step) in [("−5", -0.05), ("−1", -0.01)] {
                if ui.add(egui::Button::new(label).min_size(vec2(56.0, 52.0))).clicked() {
                    self.set_speed((size + step).copysign(speed));
                }
            }
            let width = ui.available_width() - 2.0 * 64.0;
            ui.add_sized(vec2(width.max(60.0), 52.0), egui::Label::new(RichText::new(format!("{:.0}%", size * 100.0)).size(34.0).color(ACCENT)));
            for (label, step) in [("+1", 0.01), ("+5", 0.05)] {
                if ui.add(egui::Button::new(label).min_size(vec2(56.0, 52.0))).clicked() {
                    self.set_speed((size + step).copysign(speed));
                }
            }
        });
        let mut percent = (size * 100.0).round() as i32;
        if choices(ui, &mut percent, &[50, 60, 70, 75, 80, 90, 100].map(|p| (p, format!("{p}%")))) {
            self.set_speed((percent as f64 / 100.0).copysign(speed));
        }
        let mut keep_pitch = self.settings.keep_pitch;
        if ui.checkbox(&mut keep_pitch, "Keep the pitch").changed() {
            self.set_keep_pitch(keep_pitch);
        }
        let mut reverse = speed < 0.0;
        if ui.checkbox(&mut reverse, "Backwards").changed() {
            self.toggle_reverse();
        }
        ui.checkbox(&mut self.settings.return_on_pause, "Pausing goes back to where playing started");
    }

    fn key_sheet(&mut self, ui: &mut Ui) {
        let transpose = self.session.transpose;
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new("− semitone").min_size(vec2(100.0, 52.0))).clicked() {
                self.set_transpose(transpose - 1.0);
            }
            let width = ui.available_width() - 108.0;
            let text = if transpose == 0.0 { "0".to_owned() } else { format!("{transpose:+}") };
            ui.add_sized(vec2(width.max(60.0), 52.0), egui::Label::new(RichText::new(text).size(34.0).color(ACCENT)));
            if ui.add(egui::Button::new("+ semitone").min_size(vec2(100.0, 52.0))).clicked() {
                self.set_transpose(transpose + 1.0);
            }
        });
        ui.horizontal(|ui| {
            ui.label("Fine tuning");
            let whole = transpose.round();
            let mut cents = ((transpose - whole) * 100.0).round();
            if slider(ui, &mut cents, 0.0, |v| egui::Slider::new(v, -50.0..=50.0).step_by(1.0).suffix(" cents")).changed() {
                self.set_transpose(whole + cents.clamp(-49.0, 50.0) / 100.0);
            }
        });
        if ui.add_enabled(transpose != 0.0, egui::Button::new("Back to the original key")).clicked() {
            self.set_transpose(0.0);
        }
        ui.weak("Moves the music to suit a capo, a transposing instrument or a voice. The speed stays the same.");
    }

    fn loop_sheet(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let size = vec2((ui.available_width() - 8.0) / 2.0, 56.0);
            let label = |letter: &str, time: Option<f64>| match time {
                Some(t) => format!("{letter}  {}", format_time(t, 1)),
                None => format!("Set {letter} here"),
            };
            let selection = self.session.selection;
            if ui.add_sized(size, egui::Button::new(RichText::new(label("A", selection.map(|s| s.0))).size(18.0))).on_hover_text("Start the loop where the playhead is").clicked() {
                self.loop_in();
            }
            if ui.add_sized(size, egui::Button::new(RichText::new(label("B", selection.map(|s| s.1))).size(18.0))).on_hover_text("End the loop where the playhead is").clicked() {
                self.loop_out();
            }
        });
        ui.weak("Tap A and B as the music goes by. The ends can then be dragged on the display.");
        choices(ui, &mut self.settings.loop_mode, &LoopMode::ALL.map(|m| (m, if m == LoopMode::Selection { "A – B".to_owned() } else { m.label().to_owned() })));
        ui.horizontal(|ui| {
            ui.label("Rest between");
            slider(ui, &mut self.settings.loop_gap, 0.0, |v| egui::Slider::new(v, 0.0..=4.0).step_by(0.25).suffix(" s"));
        });
        if ui.add_enabled(self.session.selection.is_some(), egui::Button::new("Clear A – B")).clicked() {
            self.session.selection = None;
            if self.settings.loop_mode == LoopMode::Selection {
                self.settings.loop_mode = LoopMode::Off;
            }
            self.touch_session();
        }
    }

    fn view_sheet(&mut self, ui: &mut Ui) {
        let views: Vec<(ViewMode, String)> = ViewMode::choices(false, self.has_midi()).into_iter().map(|v| (v, v.label().to_owned())).collect();
        choices(ui, &mut self.settings.view, &views);
        let label = if self.fullscreen { "Leave full screen" } else { "Full screen" };
        if ui.add(egui::Button::new(label).min_size(vec2(ui.available_width(), 44.0))).clicked() {
            self.set_fullscreen(!self.fullscreen, ui.ctx());
            self.touch.sheet = None;
        }
        ui.horizontal(|ui| {
            for (label, factor) in [("Zoom in", 0.5), ("Zoom out", 2.0)] {
                if ui.button(label).clicked() {
                    self.zoom_time(factor, self.pos.clamp(self.view.start, self.view.start + self.view.span));
                }
            }
            if ui.button("Whole song").clicked() {
                (self.view.start, self.view.span) = (0.0, self.duration());
                self.clamp_view();
            }
        });
        ui.label("Follow the playhead");
        choices(ui, &mut self.settings.follow, &Follow::ALL.map(|f| (f, f.label().to_owned())));
        ui.separator();
        self.display_settings(ui);
    }

    fn more_sheet(&mut self, ui: &mut Ui) {
        let width = ui.available_width();
        let wide = |label: &str| egui::Button::new(label.to_owned()).min_size(vec2(width, 46.0));
        let mut to = None;
        if self.edit.is_some() {
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.touch.name).desired_width(ui.available_width() - 100.0));
                let changed = self.loaded.as_ref().is_some_and(|l| l.track.name != self.touch.name.trim());
                if ui.add_enabled(changed && !self.touch.name.trim().is_empty(), egui::Button::new("Rename")).clicked() {
                    self.rename_project(ui.ctx());
                }
            });
            if ui.add(wide("Export as WAV or FLAC…")).clicked() {
                to = Some(Sheet::Export);
            }
        } else if ui.add(wide("Record along with this song…")).clicked() {
            to = Some(Sheet::Along);
        }
        if ui.add(wide("Bookmarks…")).clicked() {
            to = Some(Sheet::Marks);
        }
        if ui.add(wide("Playlists…")).clicked() {
            to = Some(Sheet::Playlist);
        }
        ui.horizontal(|ui| {
            ui.label("Volume");
            if slider(ui, &mut self.settings.volume, 0.8, |v| egui::Slider::new(v, 0.0..=1.0).show_value(false)).changed() {
                self.engine.lock().unwrap().set_volume(self.settings.volume);
            }
        });
        if ui.add(wide("Preferences…")).clicked() {
            self.show_preferences = true;
            self.touch.sheet = None;
        }
        if self.edit.is_some() {
            let label = if self.touch.confirm_delete { "Tap again to delete it and its recordings for good" } else { "Delete this project" };
            let button = egui::Button::new(RichText::new(label).color(RECORD)).min_size(vec2(ui.available_width(), 46.0));
            if ui.add(button).clicked() {
                if self.touch.confirm_delete {
                    self.delete_project();
                } else {
                    self.touch.confirm_delete = true;
                }
            }
        }
        if to.is_some() {
            self.touch.sheet = to;
        }
    }

    fn track_sheet(&mut self, ui: &mut Ui, id: u64) {
        let level = self.edit.as_ref().map_or(0.0, |e| e.meter(id));
        let Some(lane) = self.edit.as_mut().and_then(|e| e.project.track_mut(id)) else {
            self.touch.sheet = None;
            return;
        };
        let (audio, frozen) = (lane.kind == TrackKind::Audio, lane.frozen.is_some());
        ui.add(egui::TextEdit::singleline(&mut lane.strip.name).desired_width(f32::INFINITY));
        ui.horizontal(|ui| {
            for (on, label, colour) in [
                (&mut lane.strip.mute, "Mute", Color32::from_rgb(230, 190, 60)),
                (&mut lane.strip.solo, "Solo", Color32::from_rgb(110, 200, 120)),
                (&mut lane.armed, "Record", RECORD),
            ] {
                if label == "Record" && !audio {
                    continue;
                }
                let text = RichText::new(label).color(if *on { Color32::BLACK } else { Color32::from_gray(225) });
                if ui.add(egui::Button::new(text).fill(if *on { colour } else { KEY }).min_size(vec2(84.0, 44.0))).clicked() {
                    *on = !*on;
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add_sized(vec2(56.0, 30.0), egui::Label::new("Volume"));
            volume_slider(ui, &mut lane.strip.volume_db, false);
        });
        ui.horizontal(|ui| {
            ui.add_sized(vec2(56.0, 30.0), egui::Label::new("Pan"));
            slider(ui, &mut lane.strip.pan, 0.0, |v| egui::Slider::new(v, -1.0..=1.0).fixed_decimals(2));
        });
        level_meter(ui, level, vec2(ui.available_width(), 8.0));
        let mut chosen = None;
        ui.horizontal_wrapped(|ui| {
            for (action, label) in [(Action::TrackUp, "Move up"), (Action::TrackDown, "Move down"), (Action::DuplicateTrack, "Duplicate"), (Action::DeleteTrack, "Delete track")] {
                if ui.add_enabled(self.can(action), egui::Button::new(label)).clicked() {
                    chosen = Some(action);
                }
            }
            if ui.button(if frozen { "Unfreeze" } else { "Freeze" }).on_hover_text("Work the effects out once, to save the battery. The clips cannot be changed meanwhile").clicked() {
                self.set_frozen(id, !frozen);
            }
        });
        if audio {
            if self.check_level {
                self.shown_level = self.input_level();
            }
            self.input_panel(ui);
        }
        ui.separator();
        self.effects_panel(ui);
        if let Some(action) = chosen {
            self.perform(action);
            if action == Action::DeleteTrack {
                self.touch.sheet = None;
            }
        }
    }

    fn record_sheet(&mut self, ui: &mut Ui) {
        let now = ui.input(|i| i.time);
        // The input panel is about the selected track: the one to be recorded.
        if let Some(edit) = self.edit.as_mut() {
            let armed = edit.project.tracks.iter().find(|t| t.armed).map(|t| t.id);
            if let (Some(id), true) = (armed, edit.selected_track().and_then(|id| edit.project.track(id)).is_none_or(|t| !t.armed)) {
                edit.selected = Selected::Track(id);
            }
        }
        let Some(edit) = self.edit.as_mut() else { return };
        ui.horizontal(|ui| {
            ui.label("Tempo");
            ui.add(egui::DragValue::new(&mut edit.project.tempo).speed(0.25).range(20.0..=400.0).max_decimals(1).suffix(" bpm"));
            if ui.button("Tap").clicked() {
                let taps = &mut self.touch.taps;
                if taps.last().is_some_and(|last| now - last > 2.5) {
                    taps.clear();
                }
                taps.push(now);
                if let Some(tempo) = tapped_tempo(taps) {
                    edit.project.tempo = tempo;
                }
            }
            ui.add(egui::DragValue::new(&mut edit.project.beats).speed(0.05).range(1..=16).suffix(" beats"));
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.settings.click, "Click");
            ui.checkbox(&mut self.settings.grid, "Snap to beats");
        });
        ui.horizontal(|ui| {
            ui.label("Click volume");
            slider(ui, &mut self.settings.click_level, 0.5, |v| egui::Slider::new(v, 0.05..=1.0).show_value(false));
        });
        choices(ui, &mut self.settings.count_in, &[0, 1, 2].map(|n| (n, count_in_label(n))));
        ui.weak("With the loop on, each time round is recorded as a take of its own. Wear headphones to keep the other tracks out of the microphone.");
        if self.check_level {
            self.shown_level = self.input_level();
        }
        self.input_panel(ui);
    }

    // ----------------------------------------------------------- projects

    /// Close the open project, finishing and saving everything first.
    fn close_project(&mut self) -> Option<PathBuf> {
        self.stop_recording();
        self.save_session();
        let mut edit = self.edit.take()?;
        let closed = edit.close();
        let path = edit.path.clone();
        if let Err(e) = closed {
            self.error = Some(e);
            self.edit = Some(edit);
            return None;
        }
        Some(path)
    }

    fn rename_project(&mut self, ctx: &egui::Context) {
        let name: String = self.touch.name.trim().chars().map(|c| if "/\\:*?\"<>|".contains(c) { '-' } else { c }).collect();
        let mode = self.mode;
        let Some(path) = self.close_project() else { return };
        let to = path.with_file_name(format!("{name}.{}", project::EXTENSION));
        let renamed = if to.exists() { Err(format!("There is already a project called {name}")) } else { project::rename(&path, &to) };
        let now = match renamed {
            Ok(()) => {
                // Its bookmarks and the rest go with it.
                self.session.save(&to);
                self.settings.recent.retain(|p| *p != path);
                to
            }
            Err(e) => {
                self.open(&path, ctx);
                self.enter_edit = mode == Mode::Edit;
                return self.error = Some(e);
            }
        };
        self.enter_edit = mode == Mode::Edit;
        self.open(&now, ctx);
    }

    fn delete_project(&mut self) {
        let Some(path) = self.close_project() else { return };
        // The folder of recordings first: if that fails, the project still opens.
        let media = project::media_dir(&path);
        let gone = if media.is_dir() { std::fs::remove_dir_all(&media) } else { Ok(()) }.and_then(|_| std::fs::remove_file(&path));
        if let Err(e) = gone {
            self.error = Some(format!("Could not delete all of it: {e}"));
        }
        self.settings.recent.retain(|p| *p != path);
        self.unload();
        self.go_home();
    }
}

/// The screen, less the system's bars.
fn screen_rect(ctx: &egui::Context) -> Rect {
    #[cfg(target_os = "android")]
    if let Some(safe) = crate::android::safe_area(ctx) {
        return safe;
    }
    let r = ctx.content_rect();
    Rect::from_min_max(pos2(r.left(), r.top()), pos2(r.right(), r.bottom()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_are_free() {
        let dir = std::env::temp_dir().join(format!("woodshed-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = |number_first| unused(&dir, "Recording", "woodshed", number_first).file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!((name(true), name(false)), ("Recording 1.woodshed".into(), "Recording.woodshed".into()));
        std::fs::write(dir.join("Recording 1.woodshed"), "").unwrap();
        std::fs::write(dir.join("Recording.woodshed"), "").unwrap();
        assert_eq!((name(true), name(false)), ("Recording 2.woodshed".into(), "Recording 2.woodshed".into()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tempo_from_taps() {
        assert_eq!(tapped_tempo(&[1.0, 1.5]), None);
        assert_eq!(tapped_tempo(&[1.0, 1.5, 2.0, 2.5]), Some(120.0));
        assert_eq!(tapped_tempo(&[0.0, 0.61, 1.19, 1.8]), Some(100.0));
    }
}
