//! docdrop GUI: a small file manager for an iPad/iPhone app's Documents folder.
//! The UI thread never touches the device: every device operation goes to one worker thread
//! (`worker`) as a `Cmd`, and results come back as `Msg`s.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod worker;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use docdrop_core::{App, Entry, Link, SyncPlan, human, join};
use eframe::egui;

use worker::{Cmd, Msg, Progress};

const RETRY: Duration = Duration::from_secs(3);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("docdrop")
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([620.0, 400.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("docdrop", options, Box::new(|cc| Ok(Box::new(Gui::new(cc)))))
}

/// Saved between runs (eframe's own storage).
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    app: Option<String>,
    sync_folder: Option<PathBuf>,
}

enum Dialog {
    None,
    NewFolder(String),
    Rename { from: String, to: String },
    MoveTo { names: Vec<String>, dirs: Option<Vec<String>>, pick: String },
    Delete(Vec<String>),
    Sync { local: PathBuf, dest: String, plan: Option<SyncPlan>, delete: bool },
}

#[derive(PartialEq)]
enum Conn {
    /// Waiting for the device (or Apple's service); retried every few seconds.
    Waiting(String),
    Connecting,
    Ready { udid: String, wifi: bool },
}

struct Gui {
    tx: Sender<Cmd>,
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    saved: Saved,

    link: Link,
    conn: Conn,
    last_try: Instant,
    apps: Vec<App>,
    app: Option<String>,

    dir: String,
    entries: Vec<Entry>,
    loading: bool,
    selected: BTreeSet<String>,
    anchor: Option<usize>,

    busy: Option<Progress>,
    status: String,
    error: Option<String>,
    dialog: Dialog,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        let saved: Saved = cc.storage.and_then(|s| eframe::get_value(s, "docdrop")).unwrap_or_default();
        let (tx, rx, cancel) = worker::spawn(cc.egui_ctx.clone());
        let mut g = Gui {
            tx,
            rx,
            cancel,
            saved,
            link: Link::Auto,
            conn: Conn::Connecting,
            last_try: Instant::now(),
            apps: vec![],
            app: None,
            dir: String::new(),
            entries: vec![],
            loading: false,
            selected: BTreeSet::new(),
            anchor: None,
            busy: None,
            status: String::new(),
            error: None,
            dialog: Dialog::None,
        };
        g.connect();
        g
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    fn connect(&mut self) {
        self.conn = Conn::Connecting;
        self.last_try = Instant::now();
        self.send(Cmd::Connect(self.link));
    }

    fn open_dir(&mut self, dir: String) {
        self.dir = dir;
        self.selected.clear();
        self.anchor = None;
        self.loading = true;
        self.send(Cmd::List(self.dir.clone()));
    }

    fn refresh(&mut self) {
        self.loading = true;
        self.send(Cmd::List(self.dir.clone()));
    }

    fn pick_app(&mut self, bundle: String) {
        self.saved.app = Some(bundle.clone());
        self.app = Some(bundle.clone());
        self.entries.clear();
        self.dir.clear();
        self.selected.clear();
        self.loading = true;
        self.send(Cmd::OpenApp(bundle));
    }

    fn ready(&self) -> bool {
        matches!(self.conn, Conn::Ready { .. }) && self.app.is_some()
    }

    fn send_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() || !self.ready() || self.busy.is_some() {
            return;
        }
        self.error = None;
        self.cancel.store(false, Ordering::Relaxed);
        self.send(Cmd::Send { paths, dest: self.dir.clone() });
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Waiting(why) => {
                self.conn = Conn::Waiting(why);
                self.apps.clear();
                self.entries.clear();
                self.busy = None;
            }
            Msg::Connected { udid, wifi, apps } => {
                self.conn = Conn::Ready { udid, wifi };
                // The app used last time, else the first that isn't Apple's own.
                let pick = self
                    .saved
                    .app
                    .clone()
                    .filter(|b| apps.iter().any(|a| &a.bundle_id == b))
                    .or_else(|| apps.iter().find(|a| !a.bundle_id.starts_with("com.apple.")).map(|a| a.bundle_id.clone()))
                    .or_else(|| apps.first().map(|a| a.bundle_id.clone()));
                self.apps = apps;
                match pick {
                    Some(b) => self.pick_app(b),
                    None => self.app = None,
                }
            }
            Msg::Listing { dir, entries } => {
                if dir == self.dir {
                    self.entries = entries;
                    self.selected.retain(|n| self.entries.iter().any(|e| &e.name == n));
                    self.loading = false;
                }
            }
            Msg::Dirs(d) => {
                if let Dialog::MoveTo { dirs, .. } = &mut self.dialog {
                    *dirs = Some(d);
                }
            }
            Msg::SyncPlan(p) => {
                if let Dialog::Sync { plan, .. } = &mut self.dialog {
                    *plan = Some(p);
                }
            }
            Msg::Progress(p) => self.busy = Some(p),
            Msg::Done(s) => {
                self.busy = None;
                self.status = s;
            }
            Msg::Error(e) => {
                self.busy = None;
                self.loading = false;
                self.error = Some(e);
            }
            Msg::Lost(e) => {
                self.busy = None;
                self.loading = false;
                self.error = Some(e);
                self.connect();
            }
        }
    }
}

impl eframe::App for Gui {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "docdrop", &self.saved);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            self.handle(m);
        }
        let ctx = ui.ctx().clone();
        if matches!(self.conn, Conn::Waiting(_)) {
            if self.last_try.elapsed() >= RETRY {
                self.connect();
            }
            ctx.request_repaint_after(RETRY);
        }

        // Files dragged in from Explorer go to the folder being shown.
        let (hovering, dropped) = ctx.input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect::<Vec<_>>(),
            )
        });
        self.send_paths(dropped);

        self.top_bar(ui);
        self.bottom_bar(ui);
        egui::CentralPanel::default().show(ui, |ui| self.body(ui));
        self.dialogs(&ctx);

        if hovering && self.ready() {
            let rect = ctx.content_rect();
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, "drop".into()));
            p.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(160));
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("Drop to copy into {}", self.place()),
                egui::FontId::proportional(24.0),
                egui::Color32::WHITE,
            );
        }
    }
}

impl Gui {
    fn app_name(&self) -> String {
        let b = self.app.as_deref().unwrap_or("");
        self.apps.iter().find(|a| a.bundle_id == b).map(|a| a.name.clone()).unwrap_or_else(|| b.to_string())
    }

    /// "yosh › Series A", for messages.
    fn place(&self) -> String {
        if self.dir.is_empty() { self.app_name() } else { format!("{} › {}", self.app_name(), self.dir.replace('/', " › ")) }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                match &self.conn {
                    Conn::Ready { udid, wifi } => {
                        ui.label(egui::RichText::new(if *wifi { "📶" } else { "🔌" }).size(16.0));
                        ui.label(format!("{} · {}", if *wifi { "Wi-Fi" } else { "USB" }, short(udid)))
                            .on_hover_text(udid.as_str());
                    }
                    Conn::Connecting => {
                        ui.spinner();
                        ui.label("Connecting…");
                    }
                    Conn::Waiting(why) => {
                        ui.spinner();
                        ui.label(egui::RichText::new(why.as_str()).weak());
                    }
                }
                ui.separator();
                let before = self.link;
                egui::ComboBox::from_id_salt("link")
                    .selected_text(match self.link {
                        Link::Auto => "USB or Wi-Fi",
                        Link::Usb => "USB only",
                        Link::Wifi => "Wi-Fi only",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.link, Link::Auto, "USB or Wi-Fi");
                        ui.selectable_value(&mut self.link, Link::Usb, "USB only");
                        ui.selectable_value(&mut self.link, Link::Wifi, "Wi-Fi only");
                    });
                if self.link != before && self.busy.is_none() {
                    self.connect();
                }
                if !self.apps.is_empty() {
                    ui.separator();
                    ui.label("App:");
                    let mut pick = self.app.clone();
                    egui::ComboBox::from_id_salt("app").selected_text(self.app_name()).show_ui(ui, |ui| {
                        for a in &self.apps {
                            ui.selectable_value(&mut pick, Some(a.bundle_id.clone()), &a.name)
                                .on_hover_text(&a.bundle_id);
                        }
                    });
                    if pick != self.app && self.busy.is_none() {
                        if let Some(b) = pick {
                            self.pick_app(b);
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(self.busy.is_none(), egui::Button::new("⟳ Reconnect")).clicked() {
                        self.connect();
                    }
                });
            });
            ui.add_space(2.0);
            ui.separator();
            ui.add_enabled_ui(self.ready() && self.busy.is_none(), |ui| self.toolbar(ui));
            ui.add_space(4.0);
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // Breadcrumb
            if ui.add_enabled(!self.dir.is_empty(), egui::Button::new("⬆")).on_hover_text("Up (Backspace)").clicked() {
                self.up();
            }
            let parts: Vec<String> = self.dir.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
            if ui.link(egui::RichText::new(self.app_name()).strong()).clicked() {
                self.open_dir(String::new());
            }
            for (i, p) in parts.iter().enumerate() {
                ui.label("›");
                if ui.link(p).clicked() {
                    self.open_dir(parts[..=i].join("/"));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("🔄").on_hover_text("Refresh (F5)").clicked() {
                    self.refresh();
                }
                if ui.button("Sync folder…").on_hover_text("Mirror a PC folder's contents into this folder").clicked() {
                    self.start_sync();
                }
                if ui.button("Send folder…").clicked() {
                    let start = self.saved.sync_folder.clone();
                    let mut d = rfd::FileDialog::new().set_title("Send folders");
                    if let Some(s) = start {
                        d = d.set_directory(s);
                    }
                    if let Some(p) = d.pick_folders() {
                        self.send_paths(p);
                    }
                }
                if ui.button("Send files…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("Send files")
                        .add_filter("Comics", &["cbz", "cbr", "cb7", "zip", "rar", "7z", "pdf", "epub"])
                        .add_filter("All files", &["*"])
                        .pick_files()
                    {
                        self.send_paths(p);
                    }
                }
                if ui.button("📁 New folder").clicked() {
                    self.dialog = Dialog::NewFolder(String::new());
                }
            });
        });
    }

    fn up(&mut self) {
        let d = self.dir.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
        self.open_dir(d);
    }

    fn start_sync(&mut self) {
        let mut d = rfd::FileDialog::new().set_title("Sync which folder?");
        if let Some(s) = &self.saved.sync_folder {
            d = d.set_directory(s);
        }
        if let Some(local) = d.pick_folder() {
            self.saved.sync_folder = Some(local.clone());
            self.send(Cmd::PlanSync { local: local.clone(), dest: self.dir.clone() });
            self.dialog = Dialog::Sync { local, dest: self.dir.clone(), plan: None, delete: false };
        }
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("bottom").show(ui, |ui| {
            ui.add_space(4.0);
            if let Some(p) = &self.busy {
                ui.horizontal(|ui| {
                    let frac = if p.total > 0 { p.done as f32 / p.total as f32 } else { 0.0 };
                    let w = ui.available_width() - 90.0;
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(w)
                            .text(format!("{}  ·  {}/s  ·  {} of {}", p.label, human(p.rate), human(p.done), human(p.total))),
                    );
                    if ui.button("Cancel").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                });
            } else if let Some(e) = &self.error.clone() {
                ui.horizontal(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, format!("⚠ {e}"));
                    if ui.small_button("✖").clicked() {
                        self.error = None;
                    }
                });
            } else {
                let n = self.entries.len();
                let sel = self.selected.len();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(if self.status.is_empty() {
                        "Drag files or folders here to copy them to the iPad.".to_string()
                    } else {
                        self.status.clone()
                    }).weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(if sel > 0 { format!("{sel} of {n} selected") } else { format!("{n} items") });
                    });
                });
            }
            ui.add_space(4.0);
        });
    }

    fn body(&mut self, ui: &mut egui::Ui) {
        if !self.ready() {
            ui.centered_and_justified(|ui| {
                ui.label(match &self.conn {
                    Conn::Waiting(why) => format!("{why}\n\nConnect the iPad by USB, unlock it, and tap Trust if asked."),
                    Conn::Ready { .. } => "No apps on this device turn on file sharing.".into(),
                    Conn::Connecting => "Connecting…".into(),
                });
            });
            return;
        }

        // Selection actions
        let sel: Vec<String> = self.selected.iter().cloned().collect();
        let can_act = self.busy.is_none();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(can_act && !sel.is_empty(), |ui| {
                if ui.button("Rename").on_hover_text("F2").clicked() && sel.len() == 1 {
                    self.dialog = Dialog::Rename { from: sel[0].clone(), to: sel[0].clone() };
                }
                if ui.button("Move to…").clicked() {
                    self.send(Cmd::Dirs);
                    self.dialog = Dialog::MoveTo { names: sel.clone(), dirs: None, pick: self.dir.clone() };
                }
                if ui.button("🗑 Delete").on_hover_text("Delete key").clicked() {
                    self.dialog = Dialog::Delete(sel.clone());
                }
            });
            if self.loading {
                ui.spinner();
            }
        });
        ui.separator();

        // Keys (when no dialog is open)
        if matches!(self.dialog, Dialog::None) && can_act {
            let (del, f2, back, f5, all) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::Delete),
                    i.key_pressed(egui::Key::F2),
                    i.key_pressed(egui::Key::Backspace),
                    i.key_pressed(egui::Key::F5),
                    i.modifiers.command && i.key_pressed(egui::Key::A),
                )
            });
            if del && !sel.is_empty() {
                self.dialog = Dialog::Delete(sel.clone());
            }
            if f2 && sel.len() == 1 {
                self.dialog = Dialog::Rename { from: sel[0].clone(), to: sel[0].clone() };
            }
            if back && !self.dir.is_empty() {
                self.up();
            }
            if f5 {
                self.refresh();
            }
            if all {
                self.selected = self.entries.iter().map(|e| e.name.clone()).collect();
            }
        }

        if self.entries.is_empty() && !self.loading {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new("Empty folder. Drag files or folders here.").weak());
            });
            return;
        }

        let mods = ui.input(|i| i.modifiers);
        let mut open: Option<String> = None;
        let row_h = 24.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, row_h, self.entries.len(), |ui, range| {
            let w = ui.available_width();
            for i in range {
                let e = &self.entries[i];
                let is_sel = self.selected.contains(&e.name);
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, row_h), egui::Sense::click());
                let vis = ui.visuals();
                if is_sel {
                    ui.painter().rect_filled(rect, 3.0, vis.selection.bg_fill);
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 3.0, vis.widgets.hovered.weak_bg_fill);
                } else if i % 2 == 1 {
                    ui.painter().rect_filled(rect, 0.0, vis.faint_bg_color);
                }
                let color = if is_sel { vis.selection.stroke.color } else { vis.text_color() };
                let font = egui::FontId::proportional(14.0);
                let y = rect.center().y;
                let icon = if e.is_dir { "📁" } else { "🗋" };
                ui.painter().text(egui::pos2(rect.left() + 8.0, y), egui::Align2::LEFT_CENTER, icon, font.clone(), color);
                let name_w = (w - 300.0).max(120.0);
                let name = ui.painter().layout(e.name.clone(), font.clone(), color, f32::INFINITY);
                let clip = egui::Rect::from_min_max(egui::pos2(rect.left() + 32.0, rect.top()), egui::pos2(rect.left() + 32.0 + name_w, rect.bottom()));
                ui.painter().with_clip_rect(clip).galley(egui::pos2(clip.left(), y - name.size().y / 2.0), name, color);
                let size = if e.is_dir { String::new() } else { human(e.size) };
                ui.painter().text(egui::pos2(rect.right() - 170.0, y), egui::Align2::RIGHT_CENTER, size, font.clone(), color);
                ui.painter().text(egui::pos2(rect.right() - 8.0, y), egui::Align2::RIGHT_CENTER, date(e.modified), font, vis.weak_text_color());

                if resp.double_clicked() && e.is_dir {
                    open = Some(join(&self.dir, &e.name));
                } else if resp.clicked() {
                    if mods.shift && let Some(a) = self.anchor {
                        let (lo, hi) = (a.min(i), a.max(i));
                        if !mods.command {
                            self.selected.clear();
                        }
                        for e in &self.entries[lo..=hi] {
                            self.selected.insert(e.name.clone());
                        }
                    } else if mods.command {
                        if !self.selected.remove(&e.name) {
                            self.selected.insert(e.name.clone());
                        }
                        self.anchor = Some(i);
                    } else {
                        self.selected.clear();
                        self.selected.insert(e.name.clone());
                        self.anchor = Some(i);
                    }
                }
            }
        });
        if let Some(d) = open {
            self.open_dir(d);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut run: Option<Cmd> = None;
        let dir = self.dir.clone();
        let place = self.place();
        let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let modal = |id: &str| egui::Modal::new(egui::Id::new(id.to_string()));

        match &mut self.dialog {
            Dialog::None => return,
            Dialog::NewFolder(name) => {
                modal("newfolder").show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.heading("New folder");
                    ui.label(format!("In {place}"));
                    let r = ui.text_edit_singleline(name);
                    r.request_focus();
                    let ok = !name.trim().is_empty() && !name.contains(['/', '\\']);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(ok, egui::Button::new("Create")).clicked() || (ok && enter) {
                            run = Some(Cmd::Mkdir { path: join(&dir, name.trim()), refresh: dir.clone() });
                            close = true;
                        }
                        if ui.button("Cancel").clicked() || esc {
                            close = true;
                        }
                    });
                });
            }
            Dialog::Rename { from, to } => {
                modal("rename").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading("Rename");
                    let r = ui.text_edit_singleline(to);
                    r.request_focus();
                    let ok = !to.trim().is_empty() && !to.contains(['/', '\\']) && to.trim() != from.as_str();
                    ui.horizontal(|ui| {
                        if ui.add_enabled(ok, egui::Button::new("Rename")).clicked() || (ok && enter) {
                            run = Some(Cmd::Rename {
                                moves: vec![(join(&dir, from), join(&dir, to.trim()))],
                                refresh: dir.clone(),
                            });
                            close = true;
                        }
                        if ui.button("Cancel").clicked() || esc {
                            close = true;
                        }
                    });
                });
            }
            Dialog::MoveTo { names, dirs, pick } => {
                modal("moveto").show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.heading(format!("Move {} to…", count(names.len(), "item")));
                    match dirs {
                        None => {
                            ui.spinner();
                        }
                        Some(all) => {
                            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                                ui.selectable_value(pick, String::new(), "📁 (top)");
                                for d in all.iter() {
                                    // Can't move a folder into itself.
                                    let inside = names.iter().any(|n| {
                                        let src = join(&dir, n);
                                        d == &src || d.starts_with(&format!("{src}/"))
                                    });
                                    if inside {
                                        continue;
                                    }
                                    let depth = d.matches('/').count();
                                    let label = format!("{}📁 {}", "    ".repeat(depth + 1), d.rsplit('/').next().unwrap());
                                    ui.selectable_value(pick, d.clone(), label).on_hover_text(d.as_str());
                                }
                            });
                        }
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        let ok = dirs.is_some() && *pick != dir;
                        if ui.add_enabled(ok, egui::Button::new("Move here")).clicked() {
                            run = Some(Cmd::Rename {
                                moves: names.iter().map(|n| (join(&dir, n), join(pick, n))).collect(),
                                refresh: dir.clone(),
                            });
                            close = true;
                        }
                        if ui.button("Cancel").clicked() || esc {
                            close = true;
                        }
                    });
                });
            }
            Dialog::Delete(names) => {
                let dirs: BTreeSet<&str> = self.entries.iter().filter(|e| e.is_dir).map(|e| e.name.as_str()).collect();
                modal("delete").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.heading(format!("Delete {}?", count(names.len(), "item")));
                    ui.label("They'll be removed from the iPad. This can't be undone.");
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        for n in names.iter() {
                            if dirs.contains(n.as_str()) {
                                ui.label(format!("📁 {n}  (and everything in it)"));
                            } else {
                                ui.label(format!("🗋 {n}"));
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        let del = egui::Button::new(egui::RichText::new("Delete").color(egui::Color32::WHITE))
                            .fill(egui::Color32::from_rgb(190, 50, 50));
                        if ui.add(del).clicked() {
                            run = Some(Cmd::Delete { paths: names.iter().map(|n| join(&dir, n)).collect(), refresh: dir.clone() });
                            close = true;
                        }
                        if ui.button("Cancel").clicked() || esc {
                            close = true;
                        }
                    });
                });
            }
            Dialog::Sync { local, dest, plan, delete } => {
                modal("sync").show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.heading("Sync folder");
                    ui.label(format!("{}  →  {}", local.display(), if dest.is_empty() { self.apps.iter().find(|a| Some(&a.bundle_id) == self.app.as_ref()).map(|a| a.name.clone()).unwrap_or_default() } else { dest.clone() }));
                    ui.add_space(6.0);
                    match plan {
                        None => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Comparing…");
                            });
                        }
                        Some(p) => {
                            let bytes: u64 = p.upload.iter().map(|j| j.size).sum();
                            ui.label(format!("• {} to send ({})", count(p.upload.len(), "file"), human(bytes)));
                            ui.label(format!("• {} already on the iPad", count(p.unchanged, "file")));
                            if !p.extra.is_empty() {
                                ui.label(format!("• {} on the iPad but not in the folder:", count(p.extra.len(), "item")));
                                egui::ScrollArea::vertical().max_height(160.0).id_salt("extra").show(ui, |ui| {
                                    for x in &p.extra {
                                        ui.label(egui::RichText::new(format!("    {x}")).weak());
                                    }
                                });
                                ui.checkbox(delete, format!("Also delete these {} from the iPad", p.extra.len()));
                            }
                            if !p.upload.is_empty() {
                                egui::CollapsingHeader::new("Files to send").show(ui, |ui| {
                                    egui::ScrollArea::vertical().max_height(160.0).id_salt("up").show(ui, |ui| {
                                        for j in &p.upload {
                                            ui.label(format!("{}  ({})", j.remote, human(j.size)));
                                        }
                                    });
                                });
                            }
                        }
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        let nothing = plan.as_ref().is_some_and(|p| p.upload.is_empty() && (p.extra.is_empty() || !*delete));
                        let label = if nothing { "Nothing to do" } else { "Start" };
                        if ui.add_enabled(plan.is_some() && !nothing, egui::Button::new(label)).clicked() {
                            run = Some(Cmd::RunSync { plan: plan.take().unwrap(), delete: *delete, refresh: dir.clone() });
                            close = true;
                        }
                        if ui.button(if nothing { "Close" } else { "Cancel" }).clicked() || esc {
                            close = true;
                        }
                    });
                });
            }
        }
        if let Some(c) = run {
            self.error = None;
            self.cancel.store(false, Ordering::Relaxed);
            self.send(c);
        }
        if close {
            self.dialog = Dialog::None;
        }
    }
}

fn short(udid: &str) -> String {
    let n = udid.len();
    if n > 8 { format!("…{}", &udid[n - 6..]) } else { udid.to_string() }
}

fn count(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

fn date(ts: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(ts, 0) {
        chrono::LocalResult::Single(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        _ => String::new(),
    }
}

/// Japanese (then Chinese, Korean) fallback fonts from Windows, so file names render.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\YuGothR.ttc",
        r"C:\Windows\Fonts\meiryo.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\malgun.ttf",
    ];
    let mut added = 0;
    for path in candidates {
        if added >= 2 {
            break;
        }
        let Ok(bytes) = std::fs::read(path) else { continue };
        let name = format!("fallback{added}");
        fonts.font_data.insert(name.clone(), Arc::new(egui::FontData::from_owned(bytes)));
        for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(fam).or_default().push(name.clone());
        }
        added += 1;
    }
    ctx.set_fonts(fonts);
}
