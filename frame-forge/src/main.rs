#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod codec;
mod ops;

use codec::{AnimFrame, ApngLevel, Format, SaveOptions};
use eframe::egui;
use ops::Filter;
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

const MAX_UNDO: usize = 50;
const THUMB_H: f32 = 84.0;

enum Msg {
    Loaded(Result<(PathBuf, Vec<AnimFrame>), String>),
    Saved(Result<(PathBuf, u64), String>),
    Info(Result<String, String>),
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

struct App {
    frames: Vec<AnimFrame>,
    path: Option<PathBuf>,
    dirty: bool,

    current: usize,
    selection: BTreeSet<usize>,
    anchor: usize,
    scroll_to_current: bool,

    undo: Vec<Vec<AnimFrame>>,
    redo: Vec<Vec<AnimFrame>>,

    playing: bool,
    acc_ms: f32,
    play_speed: f32,
    zoom: Option<f32>,

    thumbs: HashMap<u64, egui::TextureHandle>,
    full: HashMap<u64, egui::TextureHandle>,

    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    busy: Option<String>,
    status: String,

    // tool parameters
    delay_value: u32,
    speed_mult: f32,
    nth: usize,
    selected_only: bool,
    resize_w: u32,
    resize_h: u32,
    lock_aspect: bool,
    filter: Filter,
    crop: [u32; 4], // left, top, right, bottom
    brightness: f32,
    contrast: f32,
    export: SaveOptions,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, arg: Option<PathBuf>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let (tx, rx) = channel();
        let mut app = App {
            frames: vec![],
            path: None,
            dirty: false,
            current: 0,
            selection: BTreeSet::new(),
            anchor: 0,
            scroll_to_current: false,
            undo: vec![],
            redo: vec![],
            playing: false,
            acc_ms: 0.0,
            play_speed: 1.0,
            zoom: None,
            thumbs: HashMap::new(),
            full: HashMap::new(),
            tx,
            rx,
            busy: None,
            status: "Open or drop a GIF, APNG or WebP to begin.".into(),
            delay_value: 100,
            speed_mult: 1.0,
            nth: 2,
            selected_only: true,
            resize_w: 0,
            resize_h: 0,
            lock_aspect: true,
            filter: Filter::Lanczos3,
            crop: [0; 4],
            brightness: 0.0,
            contrast: 0.0,
            export: SaveOptions::default(),
        };
        if let Some(p) = arg {
            app.start_load(p, &cc.egui_ctx);
        }
        app
    }

    // ---------- helpers ----------

    fn dims(&self) -> (u32, u32) {
        self.frames.first().map(|f| f.img.dimensions()).unwrap_or((0, 0))
    }

    fn total_ms(&self) -> u64 {
        self.frames.iter().map(|f| f.delay_ms as u64).sum()
    }

    /// Selected frames, or the current one if nothing is selected.
    fn targets(&self) -> Vec<usize> {
        if self.selection.is_empty() {
            if self.frames.is_empty() {
                vec![]
            } else {
                vec![self.current]
            }
        } else {
            self.selection.iter().copied().collect()
        }
    }

    fn push_undo(&mut self) {
        self.undo.push(self.frames.clone());
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.dirty = true;
    }

    fn after_change(&mut self) {
        if self.frames.is_empty() {
            self.current = 0;
        } else {
            self.current = self.current.min(self.frames.len() - 1);
        }
        self.selection.retain(|&i| i < self.frames.len());
        let (w, h) = self.dims();
        self.resize_w = w;
        self.resize_h = h;
        self.crop = [0; 4];
        let live: HashSet<u64> = self.frames.iter().map(|f| f.id).collect();
        self.thumbs.retain(|k, _| live.contains(k));
        self.full.retain(|k, _| live.contains(k));
    }

    fn do_undo(&mut self) {
        if let Some(prev) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.frames, prev));
            self.dirty = true;
            self.after_change();
            self.status = "Undo".into();
        }
    }

    fn do_redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.frames, next));
            self.dirty = true;
            self.after_change();
            self.status = "Redo".into();
        }
    }

    // ---------- file IO ----------

    fn open_dialog(&mut self, ctx: &egui::Context) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("Animated images", &["gif", "png", "apng", "webp"])
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.start_load(p, ctx);
        }
    }

    fn start_load(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.busy = Some(format!("Loading {}…", path.display()));
        self.playing = false;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = codec::load(&path)
                .map(|f| (path, f))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Loaded(res));
            ctx.request_repaint();
        });
    }

    fn save_dialog(&mut self, ctx: &egui::Context) {
        if self.frames.is_empty() {
            return;
        }
        let mut dlg = rfd::FileDialog::new();
        let mut order = vec![self.export.format];
        for f in [Format::Gif, Format::Apng, Format::WebP] {
            if !order.contains(&f) {
                order.push(f);
            }
        }
        for f in order {
            let exts: &[&str] = match f {
                Format::Apng => &["png", "apng"],
                Format::Gif => &["gif"],
                Format::WebP => &["webp"],
            };
            dlg = dlg.add_filter(f.label(), exts);
        }
        let stem = self
            .path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "animation".into());
        dlg = dlg.set_file_name(format!("{stem}-edited.{}", self.export.format.extension()));
        if let Some(dir) = self.path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(mut p) = dlg.save_file() {
            if p.extension().is_none() {
                p.set_extension(self.export.format.extension());
            }
            self.start_save(p, ctx);
        }
    }

    fn start_save(&mut self, path: PathBuf, ctx: &egui::Context) {
        let mut opts = self.export.clone();
        if let Some(f) = Format::from_path(&path) {
            opts.format = f;
        }
        self.busy = Some(format!("Saving {}…", path.display()));
        let frames = self.frames.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = codec::save(&path, &frames, &opts)
                .and_then(|_| Ok(std::fs::metadata(&path)?.len()))
                .map(|len| (path, len))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Saved(res));
            ctx.request_repaint();
        });
    }

    fn poll_messages(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            self.busy = None;
            match m {
                Msg::Loaded(Ok((path, frames))) => {
                    if let Some(f) = Format::from_path(&path) {
                        self.export.format = f;
                    }
                    self.status = format!("Loaded {} frames from {}", frames.len(), path.display());
                    self.frames = frames;
                    self.path = Some(path);
                    self.undo.clear();
                    self.redo.clear();
                    self.selection.clear();
                    self.current = 0;
                    self.anchor = 0;
                    self.dirty = false;
                    self.thumbs.clear();
                    self.full.clear();
                    self.after_change();
                }
                Msg::Loaded(Err(e)) => self.status = format!("Failed to open: {e}"),
                Msg::Info(Ok(m)) => self.status = m,
                Msg::Info(Err(e)) => self.status = format!("Export failed: {e}"),
                Msg::Saved(Ok((p, len))) => {
                    self.status = format!("Saved {} — {}", p.display(), human_size(len));
                    if let Some(f) = Format::from_path(&p) {
                        self.export.format = f;
                    }
                    self.path = Some(p);
                    self.dirty = false;
                }
                Msg::Saved(Err(e)) => self.status = format!("Failed to save: {e}"),
            }
        }
    }

    fn frame_stem(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "animation".into())
    }

    /// Save a single frame as a still image (PNG, lossless WebP, JPEG or GIF).
    fn save_frame_dialog(&mut self, idx: usize) {
        let Some(fr) = self.frames.get(idx) else { return };
        let img = fr.img.clone();
        let mut dlg = rfd::FileDialog::new()
            .add_filter("PNG", &["png"])
            .add_filter("WebP (lossless)", &["webp"])
            .add_filter("JPEG", &["jpg", "jpeg"])
            .add_filter("GIF", &["gif"])
            .set_file_name(format!("{}-frame{:03}.png", self.frame_stem(), idx + 1));
        if let Some(dir) = self.path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(mut p) = dlg.save_file() {
            if p.extension().is_none() {
                p.set_extension("png");
            }
            self.status = match codec::save_still(&p, &img) {
                Ok(len) => format!("Saved frame {} to {} — {}", idx + 1, p.display(), human_size(len)),
                Err(e) => format!("Failed to save frame: {e:#}"),
            };
        }
    }

    /// Write the given frames as numbered PNG files into a folder chosen by the user.
    fn export_sequence(&mut self, indices: Vec<usize>, ctx: &egui::Context) {
        if indices.is_empty() {
            return;
        }
        let Some(dir) = rfd::FileDialog::new().set_title("Choose a folder for the PNG files").pick_folder() else {
            return;
        };
        let stem = self.frame_stem();
        let items: Vec<(usize, std::sync::Arc<image::RgbaImage>)> = indices
            .iter()
            .filter_map(|&i| self.frames.get(i).map(|f| (i, f.img.clone())))
            .collect();
        self.busy = Some(format!("Exporting {} frame(s)…", items.len()));
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = (|| -> anyhow::Result<String> {
                let mut total = 0u64;
                for (i, img) in &items {
                    let p = dir.join(format!("{stem}-frame{:03}.png", i + 1));
                    total += codec::save_still(&p, img)?;
                }
                Ok(format!(
                    "Exported {} frame(s) to {} — {}",
                    items.len(),
                    dir.display(),
                    human_size(total)
                ))
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Info(res));
            ctx.request_repaint();
        });
    }

    // ---------- frame operations ----------

    fn select_click(&mut self, i: usize, m: egui::Modifiers) {
        if m.shift {
            let (a, b) = (self.anchor.min(i), self.anchor.max(i));
            self.selection = (a..=b).collect();
        } else if m.command {
            if !self.selection.remove(&i) {
                self.selection.insert(i);
            }
            self.anchor = i;
        } else {
            self.selection.clear();
            self.selection.insert(i);
            self.anchor = i;
        }
        self.current = i;
    }

    fn delete_targets(&mut self) {
        let t: BTreeSet<usize> = self.targets().into_iter().collect();
        if t.is_empty() {
            return;
        }
        if t.len() >= self.frames.len() {
            self.status = "Can't delete every frame — an animation needs at least one.".into();
            return;
        }
        self.push_undo();
        let first = *t.iter().next().unwrap();
        let mut i = 0;
        self.frames.retain(|_| {
            let keep = !t.contains(&i);
            i += 1;
            keep
        });
        self.selection.clear();
        self.current = first.min(self.frames.len() - 1);
        self.anchor = self.current;
        self.scroll_to_current = true;
        self.status = format!("Deleted {} frame(s)", t.len());
        self.after_change();
    }

    fn keep_only_selected(&mut self) {
        if self.selection.is_empty() {
            self.status = "Select the frames to keep first.".into();
            return;
        }
        self.push_undo();
        let sel = std::mem::take(&mut self.selection);
        let mut i = 0;
        self.frames.retain(|_| {
            let keep = sel.contains(&i);
            i += 1;
            keep
        });
        self.current = 0;
        self.anchor = 0;
        self.status = "Kept selected frames only".into();
        self.after_change();
    }

    fn delete_before_after(&mut self, before: bool) {
        if self.frames.is_empty() {
            return;
        }
        let cur = self.current;
        if (before && cur == 0) || (!before && cur + 1 == self.frames.len()) {
            return;
        }
        self.push_undo();
        if before {
            self.frames.drain(..cur);
            self.current = 0;
        } else {
            self.frames.truncate(cur + 1);
        }
        self.selection.clear();
        self.after_change();
    }

    fn duplicate_targets(&mut self) {
        let t = self.targets();
        if t.is_empty() {
            return;
        }
        self.push_undo();
        for &i in t.iter().rev() {
            let f = self.frames[i].clone();
            self.frames.insert(i + 1, f);
        }
        self.selection.clear();
        self.after_change();
        self.status = format!("Duplicated {} frame(s)", t.len());
    }

    fn move_targets(&mut self, left: bool) {
        let t = self.targets();
        if t.is_empty() {
            return;
        }
        let mut sel: BTreeSet<usize> = t.iter().copied().collect();
        let mut cur = self.current;
        let mut moved = false;
        let order: Vec<usize> = if left { t.clone() } else { t.iter().rev().copied().collect() };
        let n = self.frames.len();
        let mut backup = None;
        for i in order {
            let j = if left {
                if i == 0 { continue; } else { i - 1 }
            } else if i + 1 >= n {
                continue;
            } else {
                i + 1
            };
            if sel.contains(&j) {
                continue;
            }
            if !moved {
                backup = Some(self.frames.clone());
            }
            self.frames.swap(i, j);
            sel.remove(&i);
            sel.insert(j);
            if cur == i {
                cur = j;
            } else if cur == j {
                cur = i;
            }
            moved = true;
        }
        if moved {
            let b = backup.unwrap();
            self.undo.push(b);
            if self.undo.len() > MAX_UNDO {
                self.undo.remove(0);
            }
            self.redo.clear();
            self.dirty = true;
            if !self.selection.is_empty() {
                self.selection = sel;
            }
            self.current = cur;
            self.scroll_to_current = true;
        }
    }

    fn reverse(&mut self) {
        if self.frames.len() < 2 {
            return;
        }
        self.push_undo();
        self.frames.reverse();
        self.selection.clear();
        self.current = self.frames.len() - 1 - self.current;
        self.after_change();
        self.status = "Reversed frame order".into();
    }

    fn ping_pong(&mut self) {
        let n = self.frames.len();
        if n < 3 {
            return;
        }
        self.push_undo();
        let back: Vec<AnimFrame> = self.frames[1..n - 1].iter().rev().cloned().collect();
        self.frames.extend(back);
        self.after_change();
        self.status = "Appended reversed frames (ping-pong)".into();
    }

    fn remove_duplicates(&mut self) {
        if self.frames.len() < 2 {
            return;
        }
        self.push_undo();
        let before = self.frames.len();
        let mut out: Vec<AnimFrame> = Vec::with_capacity(before);
        for f in self.frames.drain(..) {
            match out.last_mut() {
                Some(last) if last.id == f.id || last.img.as_raw() == f.img.as_raw() => {
                    last.delay_ms += f.delay_ms; // keep overall timing
                }
                _ => out.push(f),
            }
        }
        self.frames = out;
        self.selection.clear();
        self.after_change();
        self.status = format!("Removed {} duplicate frame(s)", before - self.frames.len());
    }

    fn keep_every_nth(&mut self, n: usize) {
        if n < 2 || self.frames.len() < 2 {
            return;
        }
        self.push_undo();
        let before = self.frames.len();
        let mut out: Vec<AnimFrame> = Vec::new();
        for (i, f) in self.frames.drain(..).enumerate() {
            if i % n == 0 {
                out.push(f);
            } else if let Some(last) = out.last_mut() {
                last.delay_ms += f.delay_ms;
            }
        }
        self.frames = out;
        self.selection.clear();
        self.after_change();
        self.status = format!("Dropped {} frame(s), kept every {n}th", before - self.frames.len());
    }

    fn set_delay(&mut self, only_targets: bool) {
        if self.frames.is_empty() {
            return;
        }
        let t: HashSet<usize> = if only_targets {
            self.targets().into_iter().collect()
        } else {
            (0..self.frames.len()).collect()
        };
        self.push_undo();
        let d = self.delay_value.max(10);
        for (i, f) in self.frames.iter_mut().enumerate() {
            if t.contains(&i) {
                f.delay_ms = d;
            }
        }
    }

    fn scale_speed(&mut self, mult: f32) {
        if self.frames.is_empty() || mult <= 0.0 {
            return;
        }
        self.push_undo();
        for f in self.frames.iter_mut() {
            let ms = (f.delay_ms as f32 / mult / 10.0).round() as u32 * 10;
            f.delay_ms = ms.max(10);
        }
        self.status = format!("Speed ×{mult}");
    }

    /// Apply an image operation to every frame (or only the target frames).
    fn map_frames<F>(&mut self, only_targets: bool, f: F)
    where
        F: Fn(&image::RgbaImage) -> image::RgbaImage + Sync,
    {
        if self.frames.is_empty() {
            return;
        }
        let t: HashSet<usize> = if only_targets {
            self.targets().into_iter().collect()
        } else {
            (0..self.frames.len()).collect()
        };
        self.push_undo();
        self.frames = self
            .frames
            .par_iter()
            .enumerate()
            .map(|(i, fr)| {
                if t.contains(&i) {
                    fr.with_image(f(&fr.img))
                } else {
                    fr.clone()
                }
            })
            .collect();
        self.after_change();
    }

    // ---------- textures ----------

    fn full_texture(&mut self, ctx: &egui::Context, idx: usize) -> egui::TextureHandle {
        let fr = &self.frames[idx];
        if let Some(t) = self.full.get(&fr.id) {
            return t.clone();
        }
        if self.full.len() > 48 {
            self.full.clear();
        }
        let (w, h) = fr.img.dimensions();
        let ci = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], fr.img.as_raw());
        let tex = ctx.load_texture(
            format!("full{}", fr.id),
            ci,
            egui::TextureOptions {
                magnification: egui::TextureFilter::Nearest,
                minification: egui::TextureFilter::Linear,
                ..Default::default()
            },
        );
        self.full.insert(fr.id, tex.clone());
        tex
    }
}

fn thumb_texture(
    thumbs: &mut HashMap<u64, egui::TextureHandle>,
    ctx: &egui::Context,
    fr: &AnimFrame,
) -> egui::TextureHandle {
    if let Some(t) = thumbs.get(&fr.id) {
        return t.clone();
    }
    let (w, h) = fr.img.dimensions();
    let th = (THUMB_H * 2.0) as u32;
    let tw = ((w as f32 / h as f32) * th as f32).round().max(1.0) as u32;
    let small = image::imageops::thumbnail(&*fr.img, tw, th);
    let ci = egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], small.as_raw());
    let tex = ctx.load_texture(format!("thumb{}", fr.id), ci, egui::TextureOptions::LINEAR);
    thumbs.insert(fr.id, tex.clone());
    tex
}

fn checkerboard(painter: &egui::Painter, rect: egui::Rect) {
    let tile = 10.0;
    let light = egui::Color32::from_gray(70);
    let dark = egui::Color32::from_gray(48);
    painter.rect_filled(rect, 0.0, dark);
    let painter = painter.with_clip_rect(rect);
    let cols = (rect.width() / tile).ceil() as i32;
    let rows = (rect.height() / tile).ceil() as i32;
    for r in 0..rows {
        for c in 0..cols {
            if (r + c) % 2 == 0 {
                let min = rect.min + egui::vec2(c as f32 * tile, r as f32 * tile);
                painter.rect_filled(egui::Rect::from_min_size(min, egui::vec2(tile, tile)), 0.0, light);
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_messages();

        // drag & drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect()
        });
        if let Some(p) = dropped.into_iter().next() {
            self.start_load(p, ctx);
        }

        // window title
        let name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "untitled".into());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "{}{} — FrameForge",
            name,
            if self.dirty { " •" } else { "" }
        )));

        // keyboard shortcuts
        if !ctx.wants_keyboard_input() {
            use egui::{Key, Modifiers};
            let has = !self.frames.is_empty();
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z))
                || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Y))
            {
                self.do_redo();
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z)) {
                self.do_undo();
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O)) {
                self.open_dialog(ctx);
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::S)) {
                self.save_dialog(ctx);
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
                self.save_dialog(ctx);
            }
            if has {
                if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A)) {
                    self.selection = (0..self.frames.len()).collect();
                }
                if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::D)) {
                    self.duplicate_targets();
                }
                if ctx.input(|i| i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)) {
                    self.delete_targets();
                }
                if ctx.input(|i| i.key_pressed(Key::Escape)) {
                    self.selection.clear();
                }
                let n = self.frames.len();
                let step = |c: usize, fwd: bool| if fwd { (c + 1) % n } else { (c + n - 1) % n };
                if ctx.input(|i| i.key_pressed(Key::ArrowRight)) {
                    self.current = step(self.current, true);
                    self.playing = false;
                    self.scroll_to_current = true;
                    if !self.selection.is_empty() {
                        self.selection = BTreeSet::from([self.current]);
                    }
                    self.anchor = self.current;
                }
                if ctx.input(|i| i.key_pressed(Key::ArrowLeft)) {
                    self.current = step(self.current, false);
                    self.playing = false;
                    self.scroll_to_current = true;
                    if !self.selection.is_empty() {
                        self.selection = BTreeSet::from([self.current]);
                    }
                    self.anchor = self.current;
                }
                if ctx.input(|i| i.key_pressed(Key::Space)) {
                    self.playing = !self.playing;
                    self.acc_ms = 0.0;
                }
            }
        }

        // playback
        if self.playing && self.frames.len() > 1 {
            let dt = ctx.input(|i| i.stable_dt).min(0.1) * 1000.0 * self.play_speed;
            self.acc_ms += dt;
            let mut guard = 0;
            while guard < 1000 {
                let d = self.frames[self.current].delay_ms as f32;
                if self.acc_ms < d {
                    break;
                }
                self.acc_ms -= d;
                self.current = (self.current + 1) % self.frames.len();
                self.scroll_to_current = true;
                guard += 1;
            }
            ctx.request_repaint();
        }

        let has = !self.frames.is_empty();

        // ---------- menu bar ----------
        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Open…   Ctrl+O").clicked() {
                        ui.close_menu();
                        self.open_dialog(ctx);
                    }
                    if ui.add_enabled(has, egui::Button::new("Save As…   Ctrl+S")).clicked() {
                        ui.close_menu();
                        self.save_dialog(ctx);
                    }
                    let can_overwrite = has && self.path.is_some();
                    if ui.add_enabled(can_overwrite, egui::Button::new("Overwrite original")).clicked() {
                        ui.close_menu();
                        if let Some(p) = self.path.clone() {
                            self.start_save(p, ctx);
                        }
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Edit", |ui| {
                    if ui.add_enabled(!self.undo.is_empty(), egui::Button::new("Undo   Ctrl+Z")).clicked() {
                        ui.close_menu();
                        self.do_undo();
                    }
                    if ui.add_enabled(!self.redo.is_empty(), egui::Button::new("Redo   Ctrl+Shift+Z")).clicked() {
                        ui.close_menu();
                        self.do_redo();
                    }
                    ui.separator();
                    if ui.add_enabled(has, egui::Button::new("Select all   Ctrl+A")).clicked() {
                        ui.close_menu();
                        self.selection = (0..self.frames.len()).collect();
                    }
                    if ui.add_enabled(has, egui::Button::new("Invert selection")).clicked() {
                        ui.close_menu();
                        let all: BTreeSet<usize> = (0..self.frames.len()).collect();
                        self.selection = all.difference(&self.selection).copied().collect();
                    }
                    if ui.add_enabled(has, egui::Button::new("Select none   Esc")).clicked() {
                        ui.close_menu();
                        self.selection.clear();
                    }
                });
                ui.menu_button("View", |ui| {
                    if ui.selectable_label(self.zoom.is_none(), "Fit").clicked() {
                        self.zoom = None;
                        ui.close_menu();
                    }
                    for z in [0.5f32, 1.0, 2.0, 4.0, 8.0] {
                        if ui.selectable_label(self.zoom == Some(z), format!("{}%", (z * 100.0) as u32)).clicked() {
                            self.zoom = Some(z);
                            ui.close_menu();
                        }
                    }
                });
                ui.separator();
                if ui.add_enabled(!self.undo.is_empty(), egui::Button::new("⟲ Undo")).clicked() {
                    self.do_undo();
                }
                if ui.add_enabled(!self.redo.is_empty(), egui::Button::new("⟳ Redo")).clicked() {
                    self.do_redo();
                }
            });
        });

        // ---------- status bar ----------
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(b) = &self.busy {
                    ui.spinner();
                    ui.label(b);
                } else {
                    ui.label(&self.status);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if has {
                        let (w, h) = self.dims();
                        ui.label(format!(
                            "{}×{} px · {} frames · {:.2} s · {} selected",
                            w,
                            h,
                            self.frames.len(),
                            self.total_ms() as f32 / 1000.0,
                            self.selection.len()
                        ));
                    }
                });
            });
        });

        // ---------- filmstrip ----------
        let mut clicks: Vec<(usize, egui::Modifiers)> = vec![];
        let mut ctx_delete = false;
        let mut ctx_dup = false;
        let mut ctx_save: Option<usize> = None;
        let mut ctx_seq = false;
        egui::TopBottomPanel::bottom("filmstrip")
            .resizable(false)
            .exact_height(THUMB_H + 52.0)
            .show(ctx, |ui| {
                if !has {
                    ui.centered_and_justified(|ui| ui.label("No frames"));
                    return;
                }
                let scroll = std::mem::take(&mut self.scroll_to_current);
                let (w, h) = self.dims();
                let aspect = w as f32 / h.max(1) as f32;
                let tw = (THUMB_H * aspect).clamp(48.0, 220.0);
                let mods = ui.input(|i| i.modifiers);
                egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for i in 0..self.frames.len() {
                            let size = egui::vec2(tw + 8.0, THUMB_H + 30.0);
                            let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
                            if ui.is_rect_visible(rect) {
                                let selected = self.selection.contains(&i);
                                let is_cur = i == self.current;
                                let bg = if selected {
                                    egui::Color32::from_rgb(40, 80, 130)
                                } else if resp.hovered() {
                                    egui::Color32::from_gray(52)
                                } else {
                                    egui::Color32::from_gray(36)
                                };
                                ui.painter().rect_filled(rect, 4.0, bg);
                                let img_rect = egui::Rect::from_min_size(
                                    rect.min + egui::vec2(4.0, 4.0),
                                    egui::vec2(tw, THUMB_H),
                                );
                                checkerboard(ui.painter(), img_rect);
                                let tex = thumb_texture(&mut self.thumbs, ctx, &self.frames[i]);
                                ui.painter().image(
                                    tex.id(),
                                    img_rect,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    egui::Color32::WHITE,
                                );
                                ui.painter().text(
                                    egui::pos2(rect.center().x, rect.max.y - 13.0),
                                    egui::Align2::CENTER_CENTER,
                                    format!("{}  ·  {} ms", i + 1, self.frames[i].delay_ms),
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::LIGHT_GRAY,
                                );
                                if is_cur {
                                    ui.painter().rect_stroke(
                                        rect,
                                        4.0,
                                        egui::Stroke::new(2.0, egui::Color32::from_rgb(255, 190, 60)),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                            }
                            if resp.clicked() {
                                clicks.push((i, mods));
                            }
                            if resp.secondary_clicked() && !self.selection.contains(&i) {
                                clicks.push((i, egui::Modifiers::NONE));
                            }
                            if scroll && i == self.current {
                                resp.scroll_to_me(Some(egui::Align::Center));
                            }
                            let nsel = self.selection.len();
                            let in_sel = self.selection.contains(&i);
                            resp.context_menu(|ui| {
                                if ui.button("💾 Save this frame as image…").clicked() {
                                    ctx_save = Some(i);
                                    ui.close_menu();
                                }
                                if nsel > 1 && in_sel && ui.button(format!("Export {nsel} selected frames as PNG files…")).clicked() {
                                    ctx_seq = true;
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Delete").clicked() {
                                    ctx_delete = true;
                                    ui.close_menu();
                                }
                                if ui.button("Duplicate").clicked() {
                                    ctx_dup = true;
                                    ui.close_menu();
                                }
                            });
                        }
                    });
                });
            });
        for (i, m) in clicks {
            self.select_click(i, m);
            self.playing = false;
        }
        if let Some(i) = ctx_save {
            self.save_frame_dialog(i);
        }
        if ctx_seq {
            let idx: Vec<usize> = self.selection.iter().copied().collect();
            self.export_sequence(idx, ctx);
        }
        if ctx_delete {
            self.delete_targets();
        }
        if ctx_dup {
            self.duplicate_targets();
        }

        // ---------- tools panel ----------
        egui::SidePanel::left("tools")
            .resizable(true)
            .default_width(280.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_enabled_ui(has && self.busy.is_none(), |ui| self.tools_ui(ui, ctx));
                });
            });

        // ---------- preview ----------
        egui::CentralPanel::default().show(ctx, |ui| {
            if !has {
                ui.centered_and_justified(|ui| {
                    ui.heading("Drop a GIF, APNG or WebP here, or use File → Open");
                });
                return;
            }
            ui.horizontal(|ui| {
                if ui.button("⏮").on_hover_text("First frame").clicked() {
                    self.current = 0;
                    self.scroll_to_current = true;
                }
                if ui.button("◀").on_hover_text("Previous (←)").clicked() {
                    self.current = (self.current + self.frames.len() - 1) % self.frames.len();
                    self.playing = false;
                    self.scroll_to_current = true;
                }
                if ui
                    .button(if self.playing { "⏸" } else { "▶" })
                    .on_hover_text("Play / pause (Space)")
                    .clicked()
                {
                    self.playing = !self.playing;
                    self.acc_ms = 0.0;
                }
                if ui.button("▶|").on_hover_text("Next (→)").clicked() {
                    self.current = (self.current + 1) % self.frames.len();
                    self.playing = false;
                    self.scroll_to_current = true;
                }
                if ui.button("⏭").on_hover_text("Last frame").clicked() {
                    self.current = self.frames.len() - 1;
                    self.scroll_to_current = true;
                }
                let mut cur = self.current + 1;
                let n = self.frames.len();
                ui.spacing_mut().slider_width = 220.0;
                if ui.add(egui::Slider::new(&mut cur, 1..=n).text("frame")).changed() {
                    self.current = cur - 1;
                    self.playing = false;
                    self.scroll_to_current = true;
                }
                ui.add(
                    egui::DragValue::new(&mut self.play_speed)
                        .range(0.1..=4.0)
                        .speed(0.02)
                        .prefix("preview ×"),
                );
                let mut zi = self.zoom.map(|z| (z * 100.0) as i32).unwrap_or(0);
                egui::ComboBox::from_id_salt("zoom")
                    .selected_text(if zi == 0 { "Fit".to_string() } else { format!("{zi}%") })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut zi, 0, "Fit");
                        for z in [50, 100, 200, 400, 800] {
                            ui.selectable_value(&mut zi, z, format!("{z}%"));
                        }
                    });
                self.zoom = if zi == 0 { None } else { Some(zi as f32 / 100.0) };
            });
            ui.separator();

            let tex = self.full_texture(ctx, self.current);
            let (w, h) = self.dims();
            let avail = ui.available_size();
            let scale = match self.zoom {
                Some(z) => z,
                None => (avail.x / w as f32).min(avail.y / h as f32).max(0.01),
            };
            let size = egui::vec2(w as f32 * scale, h as f32 * scale);
            egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                let space = ui.available_size().max(size);
                let (area, _) = ui.allocate_exact_size(space, egui::Sense::hover());
                let rect = egui::Rect::from_center_size(area.center(), size);
                checkerboard(ui.painter(), rect);
                ui.painter().image(
                    tex.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            });
        });
    }
}

impl App {
    fn tools_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(4.0);
        egui::CollapsingHeader::new("Frames").default_open(true).show(ui, |ui| {
            ui.label("Click to select · Ctrl-click toggle · Shift-click range");
            ui.horizontal_wrapped(|ui| {
                if ui.button("🗑 Delete").on_hover_text("Delete selected (or current) frames — Del").clicked() {
                    self.delete_targets();
                }
                if ui.button("Keep only selected").clicked() {
                    self.keep_only_selected();
                }
                if ui.button("Duplicate").clicked() {
                    self.duplicate_targets();
                }
                if ui.button("💾 Save frame…").on_hover_text("Save the current frame as an image (also: right-click a frame)").clicked() {
                    let c = self.current;
                    self.save_frame_dialog(c);
                }
                if ui.button("◀ Move").clicked() {
                    self.move_targets(true);
                }
                if ui.button("Move ▶").clicked() {
                    self.move_targets(false);
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Delete all before").clicked() {
                    self.delete_before_after(true);
                }
                if ui.button("Delete all after").clicked() {
                    self.delete_before_after(false);
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Reverse").clicked() {
                    self.reverse();
                }
                if ui.button("Ping-pong").on_hover_text("Append reversed frames for a boomerang loop").clicked() {
                    self.ping_pong();
                }
                if ui.button("Remove duplicates").on_hover_text("Merge identical consecutive frames").clicked() {
                    self.remove_duplicates();
                }
            });
            ui.horizontal(|ui| {
                ui.label("Keep every");
                ui.add(egui::DragValue::new(&mut self.nth).range(2..=100));
                ui.label("th frame");
                if ui.button("Apply").clicked() {
                    let n = self.nth;
                    self.keep_every_nth(n);
                }
            });
        });

        egui::CollapsingHeader::new("Timing").default_open(true).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut self.delay_value).range(10..=60000).suffix(" ms"));
                if ui.button("Set selected").clicked() {
                    self.set_delay(true);
                }
                if ui.button("Set all").clicked() {
                    self.set_delay(false);
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut self.speed_mult).range(0.1..=10.0).speed(0.02).prefix("×"));
                if ui.button("Change speed").on_hover_text("2.0 = twice as fast, 0.5 = half speed").clicked() {
                    let m = self.speed_mult;
                    self.scale_speed(m);
                }
            });
            ui.label(format!("Total duration: {:.2} s", self.total_ms() as f32 / 1000.0));
        });

        egui::CollapsingHeader::new("Transform").default_open(false).show(ui, |ui| {
            let (w, h) = self.dims();
            ui.horizontal(|ui| {
                ui.label("Size");
                let cw = ui.add(egui::DragValue::new(&mut self.resize_w).range(1..=16000).suffix(" px")).changed();
                ui.label("×");
                let ch = ui.add(egui::DragValue::new(&mut self.resize_h).range(1..=16000).suffix(" px")).changed();
                if self.lock_aspect && h > 0 && w > 0 {
                    if cw {
                        self.resize_h = ((self.resize_w as f32 * h as f32 / w as f32).round() as u32).max(1);
                    } else if ch {
                        self.resize_w = ((self.resize_h as f32 * w as f32 / h as f32).round() as u32).max(1);
                    }
                }
            });
            ui.checkbox(&mut self.lock_aspect, "Lock aspect ratio");
            egui::ComboBox::from_label("Filter")
                .selected_text(self.filter.label())
                .show_ui(ui, |ui| {
                    for f in Filter::ALL {
                        ui.selectable_value(&mut self.filter, f, f.label());
                    }
                });
            ui.horizontal(|ui| {
                if ui.button("Resize").clicked() && (self.resize_w, self.resize_h) != (w, h) {
                    let (nw, nh, f) = (self.resize_w, self.resize_h, self.filter);
                    self.map_frames(false, move |im| ops::resize(im, nw, nh, f));
                    self.status = format!("Resized to {nw}×{nh}");
                }
                for pct in [25u32, 50, 200] {
                    if ui.button(format!("{pct}%")).clicked() {
                        let nw = (w * pct / 100).max(1);
                        let nh = (h * pct / 100).max(1);
                        let f = self.filter;
                        self.map_frames(false, move |im| ops::resize(im, nw, nh, f));
                        self.status = format!("Resized to {nw}×{nh}");
                    }
                }
            });
            ui.separator();
            ui.label("Crop (pixels to remove)");
            egui::Grid::new("crop").show(ui, |ui| {
                ui.label("Left");
                ui.add(egui::DragValue::new(&mut self.crop[0]).range(0..=w.saturating_sub(1)));
                ui.label("Right");
                ui.add(egui::DragValue::new(&mut self.crop[2]).range(0..=w.saturating_sub(1)));
                ui.end_row();
                ui.label("Top");
                ui.add(egui::DragValue::new(&mut self.crop[1]).range(0..=h.saturating_sub(1)));
                ui.label("Bottom");
                ui.add(egui::DragValue::new(&mut self.crop[3]).range(0..=h.saturating_sub(1)));
                ui.end_row();
            });
            if ui.button("Crop").clicked() && self.crop != [0; 4] {
                let [l, t, r, b] = self.crop;
                self.map_frames(false, move |im| ops::crop(im, l, t, r, b));
                self.status = "Cropped".into();
            }
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui.button("⟳ 90°").clicked() {
                    self.map_frames(false, ops::rotate_cw);
                }
                if ui.button("⟲ 90°").clicked() {
                    self.map_frames(false, ops::rotate_ccw);
                }
                if ui.button("180°").clicked() {
                    self.map_frames(false, ops::rotate_180);
                }
                if ui.button("Flip ↔").clicked() {
                    self.map_frames(false, ops::flip_h);
                }
                if ui.button("Flip ↕").clicked() {
                    self.map_frames(false, ops::flip_v);
                }
            });
        });

        egui::CollapsingHeader::new("Color").default_open(false).show(ui, |ui| {
            ui.checkbox(&mut self.selected_only, "Selected frames only");
            ui.add(egui::Slider::new(&mut self.brightness, -100.0..=100.0).text("brightness"));
            ui.add(egui::Slider::new(&mut self.contrast, -100.0..=100.0).text("contrast"));
            if ui.button("Apply brightness / contrast").clicked() {
                let (b, c, s) = (self.brightness, self.contrast, self.selected_only);
                self.map_frames(s, move |im| ops::brightness_contrast(im, b, c));
                self.brightness = 0.0;
                self.contrast = 0.0;
            }
            ui.horizontal_wrapped(|ui| {
                let s = self.selected_only;
                if ui.button("Grayscale").clicked() {
                    self.map_frames(s, ops::grayscale);
                }
                if ui.button("Sepia").clicked() {
                    self.map_frames(s, ops::sepia);
                }
                if ui.button("Invert").clicked() {
                    self.map_frames(s, ops::invert);
                }
            });
        });

        egui::CollapsingHeader::new("Export").default_open(true).show(ui, |ui| {
            egui::ComboBox::from_label("Format")
                .selected_text(self.export.format.label())
                .show_ui(ui, |ui| {
                    for f in [Format::Gif, Format::Apng, Format::WebP] {
                        ui.selectable_value(&mut self.export.format, f, f.label());
                    }
                });
            ui.horizontal(|ui| {
                ui.label("Loop count");
                ui.add(egui::DragValue::new(&mut self.export.loops).range(0..=1000));
                ui.label("(0 = forever)");
            });
            ui.separator();
            match self.export.format {
                Format::Gif => {
                    ui.label("GIF mode");
                    ui.radio_value(&mut self.export.gif_optimize, true, "Optimized — small files")
                        .on_hover_text("Stores only the changed area of each frame and shares one palette.");
                    ui.radio_value(&mut self.export.gif_optimize, false, "Classic — full frames, own palette each")
                        .on_hover_text("The original method: best colours per frame, but files can be many times larger.");
                    if self.export.gif_optimize {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Preset:");
                            let presets: [(&str, u16, u8, i32); 4] = [
                                ("Best", 255, 0, 1),
                                ("Balanced", 192, 6, 10),
                                ("Small", 128, 20, 10),
                                ("Smallest", 64, 40, 20),
                            ];
                            for (name, colors, lossy, speed) in presets {
                                if ui.button(name).clicked() {
                                    self.export.gif_colors = colors;
                                    self.export.gif_lossy = lossy;
                                    self.export.gif_speed = speed;
                                }
                            }
                        });
                        ui.add(egui::Slider::new(&mut self.export.gif_colors, 8..=255).text("colors"))
                            .on_hover_text("Fewer colours = smaller file, more banding.");
                        ui.add(egui::Slider::new(&mut self.export.gif_lossy, 0..=100).text("lossy"))
                            .on_hover_text("0 = off. Higher keeps more of the previous frame's pixels: much smaller files, more visible artefacts.");
                    }
                    ui.add(
                        egui::Slider::new(&mut self.export.gif_speed, 1..=30)
                            .text("palette speed")
                            .clamping(egui::SliderClamping::Always),
                    )
                    .on_hover_text("1 = best palette / slowest, 30 = fastest / roughest");
                    ui.label("GIF is limited to 256 colours and 1-bit transparency.");
                }
                Format::Apng => {
                    ui.label("Lossless, full colour and alpha.");
                    egui::ComboBox::from_label("Compression")
                        .selected_text(self.export.apng_level.label())
                        .show_ui(ui, |ui| {
                            for l in ApngLevel::ALL {
                                ui.selectable_value(&mut self.export.apng_level, l, l.label());
                            }
                        });
                }
                Format::WebP => {
                    ui.checkbox(&mut self.export.webp_lossless, "Lossless");
                    if !self.export.webp_lossless {
                        ui.add(egui::Slider::new(&mut self.export.webp_quality, 1.0..=100.0).text("quality"))
                            .on_hover_text("Lower = smaller file, more artefacts.");
                    }
                    ui.add(egui::Slider::new(&mut self.export.webp_method, 0..=6).text("effort"))
                        .on_hover_text("Higher = slower export, slightly smaller file.");
                }
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("💾 Save As…").clicked() {
                    self.save_dialog(ctx);
                }
                let can = self.path.is_some();
                if ui.add_enabled(can, egui::Button::new("Overwrite")).clicked() {
                    if let Some(p) = self.path.clone() {
                        self.start_save(p, ctx);
                    }
                }
            });
        });
    }
}

fn main() -> eframe::Result<()> {
    let arg = std::env::args().nth(1).map(PathBuf::from).filter(|p: &PathBuf| Path::new(p).exists());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 780.0])
            .with_min_inner_size([760.0, 480.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "FrameForge",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc, arg)))),
    )
}
