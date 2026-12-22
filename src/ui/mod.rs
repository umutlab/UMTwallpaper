//! The settings window. It lives in its own process, so closing it frees everything.

mod loader;
mod theme;

use crate::config::{Assignment, Config, data_dir, media_kind};
use crate::geometry::{self, Fit, place};
use crate::i18n::{Strings, strings};
use crate::monitors::{self, Monitor};
use crate::platform;
use eframe::egui::{self, *};
use loader::{Loader, Problem};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use theme::*;

const TOAST: Duration = Duration::from_secs(5);
const TILE: Vec2 = vec2(188.0, 142.0);

enum Item {
    Loading,
    Ready(Option<TextureHandle>),
    Failed(&'static str),
}

struct Toast {
    text: String,
    bad: bool,
    until: Instant,
}

struct App {
    s: &'static Strings,
    dir: PathBuf,
    config: Config,
    monitors: Vec<Monitor>,
    monitors_checked: Instant,
    /// Ids of the monitors that "apply" will change.
    chosen: BTreeSet<String>,
    media: Option<PathBuf>,
    fit: Fit,
    items: HashMap<PathBuf, Item>,
    loader: Loader,
    picked: (Sender<Vec<PathBuf>>, Receiver<Vec<PathBuf>>),
    autostart: bool,
    toast: Option<Toast>,
}

pub fn run() -> eframe::Result {
    let icon = image::load_from_memory(include_bytes!("../../assets/icon.png")).ok().map(|i| {
        let i = i.into_rgba8();
        IconData { width: i.width(), height: i.height(), rgba: i.into_raw() }
    });
    let mut viewport = ViewportBuilder::default()
        .with_inner_size([1040.0, 780.0])
        .with_min_inner_size([760.0, 560.0])
        .with_drag_and_drop(true);
    if let Some(icon) = icon {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "UMTwallpaper",
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx)?;
            Ok(Box::new(App::new(&cc.egui_ctx, data_dir())))
        }),
    )
}

impl App {
    fn new(ctx: &Context, dir: PathBuf) -> Self {
        let config = Config::load(&dir);
        let monitors = monitors::list();
        let chosen: BTreeSet<String> = monitors.iter().map(|m| m.id.clone()).collect();
        let fit = monitors.iter().find_map(|m| config.monitors.get(&m.id)).map_or(Fit::Fill, |a| a.fit);
        let mut app = Self {
            s: strings(),
            dir,
            monitors,
            monitors_checked: Instant::now(),
            chosen,
            media: None,
            fit,
            items: HashMap::new(),
            loader: Loader::new(ctx.clone()),
            picked: channel(),
            autostart: platform::autostart_enabled(),
            toast: None,
            config,
        };
        let known: Vec<PathBuf> =
            app.config.library.iter().chain(app.config.monitors.values().map(|a| &a.path)).cloned().collect();
        for path in known {
            app.request(path);
        }
        app
    }

    fn request(&mut self, path: PathBuf) {
        if !matches!(self.items.get(&path), Some(Item::Loading | Item::Ready(_))) {
            self.items.insert(path.clone(), Item::Loading);
            self.loader.request(path);
        }
    }

    fn say(&mut self, text: impl Into<String>, bad: bool) {
        self.toast = Some(Toast { text: text.into(), bad, until: Instant::now() + TOAST });
    }

    fn add(&mut self, files: Vec<PathBuf>) {
        let mut last = None;
        for path in files {
            if media_kind(&path).is_none() {
                self.say(format!("{}: {}", platform::file_name(&path), self.s.unsupported), true);
                continue;
            }
            self.config.remember(path.clone());
            self.request(path.clone());
            last = Some(path);
        }
        if last.is_some() {
            self.media = last;
            self.save();
        }
    }

    fn save(&mut self) -> bool {
        let result = self.config.save(&self.dir);
        if let Err(e) = &result {
            self.say(format!("{}: {e}", self.s.save_failed), true);
        }
        result.is_ok()
    }

    fn save_and_notify(&mut self) -> bool {
        if !self.save() {
            return false;
        }
        if let Err(e) = platform::notify_engine() {
            self.say(e.to_string(), true);
            return false;
        }
        true
    }

    fn assigned(&self, monitor: &str) -> Option<&Path> {
        self.config.monitors.get(monitor).map(|a| a.path.as_path())
    }

    /// What a chosen monitor would show after "apply".
    fn pending(&self, monitor: &str) -> Option<&Path> {
        self.media.as_deref().or_else(|| self.assigned(monitor))
    }

    fn can_apply(&self) -> bool {
        let mut paths = self.chosen.iter().filter_map(|id| self.pending(id)).peekable();
        paths.peek().is_some() && paths.all(|p| matches!(self.items.get(p), Some(Item::Ready(_))))
    }

    fn apply(&mut self) {
        for id in self.chosen.clone() {
            if let Some(path) = self.pending(&id).map(Path::to_path_buf) {
                self.config.monitors.insert(id, Assignment { path, fit: self.fit });
            }
        }
        if self.save_and_notify() {
            self.say(self.s.applied, false);
        }
    }

    fn clear_chosen(&mut self) {
        for id in &self.chosen {
            self.config.monitors.remove(id);
        }
        self.media = None;
        if self.save_and_notify() {
            self.say(self.s.removed, false);
        }
    }

    fn forget(&mut self, path: &Path) {
        self.config.library.retain(|p| p != path);
        if self.media.as_deref() == Some(path) {
            self.media = None;
        }
        self.save();
    }

    fn open_picker(&self, ctx: &Context) {
        let (tx, ctx, label) = (self.picked.0.clone(), ctx.clone(), self.s.media_filter);
        std::thread::spawn(move || {
            use windows::Win32::System::Com::*;
            // SAFETY: paired initialisation on this thread; the dialog needs an STA.
            unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                if let Ok(files) = platform::pick_files(label) {
                    let _ = tx.send(files);
                    ctx.request_repaint();
                }
                if com.is_ok() {
                    CoUninitialize();
                }
            }
        });
    }

    fn receive(&mut self, ctx: &Context) {
        while let Ok(done) = self.loader.results.try_recv() {
            let item = match done.result {
                Ok(image) => Item::Ready(image.map(|image| {
                    ctx.load_texture(done.path.to_string_lossy(), image, TextureOptions::LINEAR)
                })),
                Err(problem) => {
                    let text = match problem {
                        Problem::Missing => self.s.missing,
                        Problem::Unsupported => self.s.unsupported,
                        Problem::CannotOpen => self.s.no_codec,
                    };
                    if self.media.as_deref() == Some(&*done.path) {
                        self.say(format!("{}: {text}", platform::file_name(&done.path)), true);
                    }
                    Item::Failed(text)
                }
            };
            self.items.insert(done.path, item);
        }
        while let Ok(files) = self.picked.1.try_recv() {
            self.add(files);
        }
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            self.add(dropped);
        }
        if self.monitors_checked.elapsed() > Duration::from_secs(1) {
            self.monitors_checked = Instant::now();
            let now = monitors::list();
            if now != self.monitors {
                self.chosen.retain(|id| now.iter().any(|m| m.id == *id));
                if self.chosen.is_empty() {
                    self.chosen = now.iter().map(|m| m.id.clone()).collect();
                }
                self.monitors = now;
            }
        }
        if let Some(t) = &self.toast {
            match t.until.checked_duration_since(Instant::now()) {
                Some(left) => ctx.request_repaint_after(left),
                None => self.toast = None,
            }
        }
    }

    // ------------------------------------------------------------ library

    fn library(&mut self, ui: &mut Ui) {
        ui.label(RichText::new(self.s.library).font(bold(20.0)));
        ui.add_space(4.0);
        if self.config.library.is_empty() {
            self.empty(ui);
            return;
        }
        let mut remove = None;
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let gap = 12.0;
            let columns = (((ui.available_width() + gap) / (TILE.x + gap)) as usize).max(1);
            let width = (ui.available_width() - gap * (columns - 1) as f32) / columns as f32;
            let size = vec2(width.floor(), TILE.y * (width / TILE.x).min(1.25));
            ui.spacing_mut().item_spacing = vec2(gap, gap);
            let library = self.config.library.clone();
            let total = library.len() + 1;
            for row in 0..total.div_ceil(columns) {
                ui.horizontal(|ui| {
                    for index in row * columns..((row + 1) * columns).min(total) {
                        if index == 0 {
                            self.add_tile(ui, size);
                        } else if self.tile(ui, &library[index - 1], size) {
                            remove = Some(library[index - 1].clone());
                        }
                    }
                });
            }
        });
        if let Some(path) = remove {
            self.forget(&path);
        }
    }

    fn empty(&mut self, ui: &mut Ui) {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        let fill = if response.hovered() { SURFACE } else { BG };
        ui.painter().rect(rect, 12.0, fill, Stroke::new(1.0, BORDER), StrokeKind::Inside);
        let c = rect.center();
        ui.painter().circle_filled(c - vec2(0.0, 58.0), 28.0, RAISED);
        plus(ui.painter(), c - vec2(0.0, 58.0), 10.0, ACCENT);
        ui.painter().text(c, Align2::CENTER_CENTER, self.s.empty_title, bold(18.0), TEXT);
        ui.painter().text(
            c + vec2(0.0, 28.0),
            Align2::CENTER_CENTER,
            self.s.empty_body,
            FontId::proportional(13.0),
            MUTED,
        );
        focus_ring(ui, &response, rect.shrink(5.0));
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, self.s.add));
        if response.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.open_picker(ui.ctx());
        }
    }

    fn add_tile(&mut self, ui: &mut Ui, size: Vec2) {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let fill = if response.hovered() { RAISED } else { SURFACE };
        ui.painter().rect(rect, RADIUS, fill, Stroke::new(1.0, BORDER), StrokeKind::Inside);
        let c = rect.center();
        plus(ui.painter(), c - vec2(0.0, 24.0), 9.0, ACCENT);
        ui.painter().text(c + vec2(0.0, 6.0), Align2::CENTER_CENTER, self.s.add, bold(14.0), TEXT);
        let hint = FontId::proportional(12.5);
        ui.painter().text(c + vec2(0.0, 26.0), Align2::CENTER_CENTER, self.s.add_hint, hint, MUTED);
        focus_ring(ui, &response, rect.shrink(3.0));
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, self.s.add));
        if response.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.open_picker(ui.ctx());
        }
    }

    /// Returns whether the item should be removed.
    fn tile(&mut self, ui: &mut Ui, path: &Path, size: Vec2) -> bool {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        if !ui.is_rect_visible(rect) {
            return false;
        }
        let name = platform::file_name(path);
        let selected = self.media.as_deref() == Some(path);
        let picture = Rect::from_min_max(rect.min, rect.max - vec2(0.0, 28.0));
        ui.painter().rect_filled(picture, RADIUS, SURFACE);

        let mut problem = None;
        match self.items.get(path) {
            Some(Item::Ready(Some(texture))) => {
                paint_media(ui, texture, picture, picture.size(), Fit::Fill, RADIUS);
            }
            Some(Item::Ready(None)) => {
                let kind = path.extension().unwrap_or_default().to_string_lossy().to_uppercase();
                ui.painter().text(picture.center(), Align2::CENTER_CENTER, kind, bold(16.0), MUTED);
            }
            Some(Item::Failed(text)) => {
                problem = Some(*text);
                cross(ui.painter(), picture.center(), 9.0, DANGER);
            }
            Some(Item::Loading) | None => {
                Spinner::new()
                    .color(MUTED)
                    .paint_at(ui, Rect::from_center_size(picture.center(), vec2(20.0, 20.0)));
            }
        }
        let over = response.contains_pointer();
        let outline = if selected {
            Stroke::new(3.0, ACCENT)
        } else if over {
            Stroke::new(1.0, MUTED)
        } else {
            Stroke::new(1.0, BORDER)
        };
        ui.painter().rect_stroke(picture, RADIUS, outline, StrokeKind::Inside);

        let color = if problem.is_some() {
            DANGER
        } else if selected {
            TEXT
        } else {
            MUTED
        };
        let mut job = text::LayoutJob::simple_singleline(name.clone(), FontId::proportional(13.0), color);
        job.wrap = text::TextWrapping::truncate_at_width(size.x - 4.0);
        let galley = ui.painter().layout_job(job);
        ui.painter().galley(pos2(rect.left() + 2.0, picture.bottom() + 7.0), galley, color);
        focus_ring(ui, &response, picture.shrink(5.0));
        response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, &name));

        let mut remove = response.has_focus() && ui.input(|i| i.key_pressed(Key::Delete));
        if over || selected {
            let spot = Rect::from_center_size(picture.right_top() + vec2(-20.0, 20.0), vec2(28.0, 28.0));
            let button = ui.interact(spot, response.id.with("remove"), Sense::click());
            let fill = if button.hovered() { HOVER } else { Color32::from_black_alpha(190) };
            ui.painter().circle_filled(spot.center(), 13.0, fill);
            cross(ui.painter(), spot.center(), 4.5, TEXT);
            focus_ring(ui, &button, spot.shrink(4.0));
            button.widget_info(|| WidgetInfo::labeled(Role::Button, true, self.s.remove_item));
            remove |= button.on_hover_text(self.s.remove_item).clicked();
        }
        if response.clicked() {
            match problem {
                Some(text) => {
                    self.say(format!("{name}: {text}"), true);
                    // The file may have come back, or a codec may have been installed.
                    self.request(path.into());
                }
                None => self.media = Some(path.into()),
            }
        }
        if response.double_clicked() && problem.is_none() && self.can_apply() {
            self.apply();
        }
        response.context_menu(|ui| {
            if ui.button(self.s.show_in_folder).clicked() {
                platform::show_in_folder(path.into());
                ui.close();
            }
            if ui.button(self.s.remove_item).clicked() {
                remove = true;
                ui.close();
            }
        });
        remove
    }

    // ------------------------------------------------------------ side panel

    fn side(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.s.screens).font(bold(20.0)));
            if self.monitors.len() > 1 {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let all = self.chosen.len() == self.monitors.len();
                    if ui.add_enabled(!all, Button::new(self.s.all_screens)).clicked() {
                        self.chosen = self.monitors.iter().map(|m| m.id.clone()).collect();
                    }
                });
            }
        });
        if self.monitors.len() > 1 {
            ui.label(RichText::new(self.s.screens_hint).small().color(MUTED));
        }
        self.map(ui);
        ui.add_space(8.0);

        ui.label(RichText::new(self.s.placement).font(bold(14.0)));
        segmented(
            ui,
            &mut self.fit,
            &[(Fit::Fill, self.s.fill), (Fit::Contain, self.s.fit), (Fit::Stretch, self.s.stretch)],
        );
        ui.add_space(4.0);

        let ready = self.can_apply();
        let apply = primary_button(ui, self.s.apply, ready);
        if apply.clicked() {
            self.apply();
        }
        if self.media.is_none() && !ready {
            apply.on_hover_text(self.s.pick_first);
        }
        if self.chosen.iter().any(|id| self.config.monitors.contains_key(id))
            && ui.add_sized([ui.available_width(), 38.0], Button::new(self.s.remove_wallpaper)).clicked()
        {
            self.clear_chosen();
        }

        ui.add_space(12.0);
        ui.label(RichText::new(self.s.performance).font(bold(14.0)));
        let c = &mut self.config;
        let mut changed =
            switch_row(ui, &mut c.pause_when_covered, self.s.covered, Some(self.s.covered_hint));
        changed |= switch_row(ui, &mut c.limit_30fps, self.s.limit, Some(self.s.limit_hint));
        changed |= switch_row(ui, &mut c.pause_on_battery, self.s.battery, None);
        if changed {
            self.save_and_notify();
        }
        if switch_row(ui, &mut self.autostart, self.s.autostart, None)
            && let Err(e) = platform::set_autostart(self.autostart)
        {
            self.autostart = !self.autostart;
            self.say(format!("{}: {e}", self.s.save_failed), true);
        }
    }

    /// The real monitor arrangement, previewing the choice before it is applied.
    fn map(&mut self, ui: &mut Ui) {
        let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), 210.0), Sense::hover());
        ui.painter().rect_filled(area, 12.0, BG);
        let Some(first) = self.monitors.first() else { return };
        let bounds = self.monitors.iter().fold(first.rect, |b, m| {
            geometry::Rect::new(
                b.left.min(m.rect.left),
                b.top.min(m.rect.top),
                b.right.max(m.rect.right),
                b.bottom.max(m.rect.bottom),
            )
        });
        let room = area.shrink(16.0);
        let scale =
            (room.width() / bounds.width().max(1) as f32).min(room.height() / bounds.height().max(1) as f32);
        let origin = room.center() - vec2(bounds.width() as f32, bounds.height() as f32) * scale / 2.0;

        for (index, m) in self.monitors.clone().iter().enumerate() {
            let min =
                origin + vec2((m.rect.left - bounds.left) as f32, (m.rect.top - bounds.top) as f32) * scale;
            let real = vec2(m.rect.width() as f32, m.rect.height() as f32);
            let rect = Rect::from_min_size(min, real * scale).shrink(2.0);
            let response = ui.interact(rect, ui.scope_id().with(("monitor", &m.id)), Sense::click());
            let chosen = self.chosen.contains(&m.id);
            let path = if chosen { self.pending(&m.id) } else { self.assigned(&m.id) };
            let fit =
                if chosen { self.fit } else { self.config.monitors.get(&m.id).map_or(Fit::Fill, |a| a.fit) };

            ui.painter().rect_filled(rect, 4.0, if path.is_some() { Color32::BLACK } else { RAISED });
            if let Some(Item::Ready(Some(texture))) = path.and_then(|p| self.items.get(p)) {
                paint_media(ui, texture, rect, real, fit, 4.0);
            }
            let stroke = if chosen {
                Stroke::new(2.5, ACCENT)
            } else if response.hovered() {
                Stroke::new(1.5, TEXT)
            } else {
                Stroke::new(1.0, BORDER)
            };
            ui.painter().rect_stroke(rect, 4.0, stroke, StrokeKind::Outside);
            let badge = rect.left_top() + vec2(14.0, 14.0);
            ui.painter().circle_filled(
                badge,
                9.0,
                if chosen { ACCENT } else { Color32::from_black_alpha(190) },
            );
            let ink = if chosen { ON_ACCENT } else { TEXT };
            ui.painter().text(badge, Align2::CENTER_CENTER, index + 1, bold(12.0), ink);
            focus_ring(ui, &response, rect);
            let label = format!("{} {}", self.s.screens, index + 1);
            response.widget_info(|| WidgetInfo::selected(Role::Button, true, chosen, &label));
            let response = response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(format!(
                "{} × {}",
                m.rect.width(),
                m.rect.height()
            ));
            if response.clicked() {
                self.chosen = BTreeSet::from([m.id.clone()]);
                if let Some(a) = self.config.monitors.get(&m.id) {
                    self.fit = a.fit;
                }
            }
        }
    }

    fn overlays(&self, ctx: &Context) {
        let area = ctx.content_rect();
        let painter = ctx.layer_painter(LayerId::new(Order::Foreground, Id::unique("overlay")));
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            painter.rect_filled(area, 0.0, Color32::from_black_alpha(200));
            painter.rect_stroke(area.shrink(14.0), 14.0, Stroke::new(3.0, ACCENT), StrokeKind::Inside);
            painter.text(area.center(), Align2::CENTER_CENTER, self.s.drop_here, bold(26.0), TEXT);
        } else if let Some(toast) = &self.toast {
            let color = if toast.bad { DANGER } else { TEXT };
            let galley =
                painter.layout(toast.text.clone(), FontId::proportional(14.0), color, area.width() * 0.6);
            let size = galley.size() + vec2(32.0, 22.0);
            let rect = Rect::from_center_size(area.center_bottom() - vec2(0.0, 24.0 + size.y / 2.0), size);
            painter.rect(
                rect,
                RADIUS,
                RAISED,
                Stroke::new(1.0, if toast.bad { DANGER } else { ACCENT }),
                StrokeKind::Inside,
            );
            painter.galley(rect.min + vec2(16.0, 11.0), galley, color);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.receive(&ctx);
        egui::Panel::right("side")
            .exact_size(340.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(SURFACE).inner_margin(Margin::same(20)))
            .show(ui, |ui| {
                ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.side(ui));
            });
        CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin::same(20)))
            .show(ui, |ui| self.library(ui));
        self.overlays(&ctx);
    }
}

/// Paints `texture` into `rect` the way the engine would fit it on a surface of size `real`.
fn paint_media(ui: &Ui, texture: &TextureHandle, rect: Rect, real: Vec2, fit: Fit, radius: f32) {
    let [w, h] = texture.resolution();
    let (w, h) = (w as f32, h as f32);
    // Work at a higher resolution than the thumbnail, so rounding does not show.
    const K: f32 = 16.0;
    let (src, dst) = place(((w * K) as u32, (h * K) as u32), (real.x as u32, real.y as u32), fit);
    let uv = Rect::from_min_max(
        pos2(src.left as f32 / (w * K), src.top as f32 / (h * K)),
        pos2(src.right as f32 / (w * K), src.bottom as f32 / (h * K)),
    );
    let scale = rect.size() / vec2(real.x.floor().max(1.0), real.y.floor().max(1.0));
    let target = Rect::from_min_max(
        rect.min + vec2(dst.left as f32, dst.top as f32) * scale,
        rect.min + vec2(dst.right as f32, dst.bottom as f32) * scale,
    );
    Image::new((texture.id(), target.size())).uv(uv).corner_radius(radius).paint_at(ui, target);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("not needed".into())
        }
    }

    fn frame(app: &mut App, ctx: &Context, files: &[&Path]) {
        let dropped_files =
            files.iter().map(|p| Arc::new(Dropped(p.to_path_buf())) as egui::DroppedFileHandle).collect();
        let input = RawInput {
            dropped_files,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            app.receive(ui.ctx());
            app.library(ui);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn dropping_files_adds_selects_and_checks_them() {
        let dir = std::env::temp_dir().join(format!("umt-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("çiçek.png");
        image::RgbImage::new(4, 4).save(&photo).unwrap();

        let ctx = Context::default();
        theme::install(&ctx).unwrap();
        let mut app = App::new(&ctx, dir.clone());
        frame(&mut app, &ctx, &[&photo, Path::new(r"C:\virus.exe")]);

        assert_eq!(app.config.library, std::slice::from_ref(&photo));
        assert_eq!(app.media.as_deref(), Some(photo.as_path()));
        assert!(app.toast.as_ref().is_some_and(|t| t.bad), "unsupported file is reported");
        assert_eq!(Config::load(&dir).library, std::slice::from_ref(&photo), "library is saved");

        let deadline = Instant::now() + Duration::from_secs(10);
        while !matches!(app.items.get(&photo), Some(Item::Ready(_))) {
            assert!(Instant::now() < deadline, "file was never checked");
            std::thread::sleep(Duration::from_millis(20));
            frame(&mut app, &ctx, &[]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
