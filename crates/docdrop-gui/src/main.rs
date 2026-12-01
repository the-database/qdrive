//! docdrop GUI: an Explorer-style file manager for an iPad/iPhone app's Documents folder.
//! The UI thread never touches the device: device work goes to `worker` as `Cmd`s, and results
//! come back as `Msg`s. Files dragged in from Explorer arrive through `dnd`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dnd;
mod worker;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use docdrop_core::{App, Entry, Link, SyncPlan, human, join, natural_cmp};
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Vec2, pos2, vec2};

use worker::{Cmd, Msg, Progress, Transfer};

const RETRY: Duration = Duration::from_secs(3);
const ROW: f32 = 26.0;
const SIZE_W: f32 = 90.0;
const DATE_W: f32 = 140.0;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("docdrop")
            .with_inner_size([1000.0, 680.0])
            .with_min_inner_size([640.0, 400.0])
            // Our own OLE drop target (dnd.rs) knows where files are dropped; winit's doesn't.
            .with_drag_and_drop(false),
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
    save_folder: Option<PathBuf>,
}

enum Dialog {
    None,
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

#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    Name,
    Size,
    Date,
}

struct Renaming {
    orig: String,
    text: String,
    started: bool,
}

enum Drag {
    /// Dragging the selected items (to move them onto a folder or a breadcrumb).
    Items(Vec<String>),
    /// A selection box; `origin` is relative to the list content's top-left, so it scrolls.
    Marquee { origin: Vec2, base: BTreeSet<String> },
}

/// Where things can be dropped: a folder row or a breadcrumb, with the folder it stands for.
struct Target {
    rect: Rect,
    dir: String,
    /// The row's name, for not dropping a folder onto itself.
    name: Option<String>,
}

enum Action {
    Open(String),
    Up,
    Refresh,
    SelectAll,
    NewFolder,
    Rename(String),
    Delete(Vec<String>),
    MoveTo(Vec<String>),
    Cut(Vec<String>),
    Paste,
    SaveToPc(Vec<String>),
    SendFiles,
    SendFolders,
    Sync,
    /// Move device items (full paths) into a folder.
    MoveInto(Vec<String>, String),
    /// Copy PC files into a device folder.
    CopyIn(Vec<PathBuf>, String),
}

struct Gui {
    tx: tokio::sync::mpsc::UnboundedSender<Cmd>,
    rx: std::sync::mpsc::Receiver<Msg>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    os: Option<Arc<dnd::Shared>>,
    saved: Saved,

    link: Link,
    conn: Conn,
    last_try: Instant,
    apps: Vec<App>,
    app: Option<String>,

    dir: String,
    entries: Vec<Entry>,
    loading: bool,
    sort: (SortBy, bool),
    selected: BTreeSet<String>,
    anchor: Option<usize>,
    cursor: Option<usize>,
    renaming: Option<Renaming>,
    /// After a listing arrives: select this name, and rename it in place if `.1`.
    pending_pick: Option<(String, bool)>,
    cut: Option<(String, Vec<String>)>,
    drag: Option<Drag>,
    targets: Vec<Target>,
    list_rect: Rect,
    scroll_to: Option<usize>,

    busy: Option<Progress>,
    pending_transfers: usize,
    refresh_at: Option<Instant>,
    status: String,
    error: Option<String>,
    dialog: Dialog,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        let saved: Saved = cc.storage.and_then(|s| eframe::get_value(s, "docdrop")).unwrap_or_default();
        let h = worker::spawn(cc.egui_ctx.clone());
        let os = dnd::register(cc);
        let mut g = Gui {
            tx: h.tx,
            rx: h.rx,
            cancel: h.cancel,
            os,
            saved,
            link: Link::Auto,
            conn: Conn::Connecting,
            last_try: Instant::now(),
            apps: vec![],
            app: None,
            dir: String::new(),
            entries: vec![],
            loading: false,
            sort: (SortBy::Name, true),
            selected: BTreeSet::new(),
            anchor: None,
            cursor: None,
            renaming: None,
            pending_pick: None,
            cut: None,
            drag: None,
            targets: vec![],
            list_rect: Rect::NOTHING,
            scroll_to: None,
            busy: None,
            pending_transfers: 0,
            refresh_at: None,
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

    fn ready(&self) -> bool {
        matches!(self.conn, Conn::Ready { .. }) && self.app.is_some()
    }

    fn open_dir(&mut self, dir: String) {
        self.dir = dir;
        self.entries.clear();
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
        self.renaming = None;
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
        self.cut = None;
        self.dir.clear();
        self.entries.clear();
        self.selected.clear();
        self.loading = true;
        self.send(Cmd::OpenApp(bundle));
    }

    fn transfer(&mut self, t: Transfer) {
        if !self.ready() {
            return;
        }
        self.error = None;
        self.pending_transfers += 1;
        self.send(Cmd::Transfer(t));
    }

    fn app_name(&self) -> String {
        let b = self.app.as_deref().unwrap_or("");
        self.apps.iter().find(|a| a.bundle_id == b).map(|a| a.name.clone()).unwrap_or_else(|| b.to_string())
    }

    fn dir_label(&self, dir: &str) -> String {
        if dir.is_empty() { self.app_name() } else { dir.rsplit('/').next().unwrap_or(dir).to_string() }
    }

    fn sort_entries(&mut self) {
        let (by, asc) = self.sort;
        self.entries.sort_by(|a, b| {
            let o = match by {
                SortBy::Name => natural_cmp(&a.name, &b.name),
                SortBy::Size => a.size.cmp(&b.size).then_with(|| natural_cmp(&a.name, &b.name)),
                SortBy::Date => a.modified.cmp(&b.modified).then_with(|| natural_cmp(&a.name, &b.name)),
            };
            // Folders stay on top either way, like Explorer.
            b.is_dir.cmp(&a.is_dir).then(if asc { o } else { o.reverse() })
        });
    }

    fn index_of(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name == name)
    }

    fn selected_paths(&self) -> Vec<String> {
        self.selected.iter().map(|n| join(&self.dir, n)).collect()
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Waiting(why) => {
                self.conn = Conn::Waiting(why);
                self.apps.clear();
                self.entries.clear();
                self.busy = None;
                self.pending_transfers = 0;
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
                    self.sort_entries();
                    self.selected.retain(|n| self.entries.iter().any(|e| &e.name == n));
                    self.loading = false;
                    if let Some((name, rename)) = self.pending_pick.take() {
                        if let Some(i) = self.index_of(&name) {
                            self.selected = [name.clone()].into();
                            self.cursor = Some(i);
                            self.anchor = Some(i);
                            self.scroll_to = Some(i);
                            if rename {
                                self.renaming = Some(Renaming { orig: name.clone(), text: name, started: false });
                            }
                        }
                    }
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
            Msg::Done(s) => self.status = s,
            Msg::Error(e) => {
                self.loading = false;
                self.error = Some(e);
            }
            Msg::Lost(e) => {
                self.loading = false;
                self.busy = None;
                self.pending_transfers = 0;
                self.error = Some(e);
                self.connect();
            }
            Msg::Progress(p) => self.busy = Some(p),
            Msg::Arrived(path) => {
                // Refresh (batched) when the new file is in, or under, this folder.
                let parent = path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                if parent == self.dir || self.dir.is_empty() || parent.starts_with(&format!("{}/", self.dir)) {
                    self.refresh_at.get_or_insert(Instant::now() + Duration::from_millis(400));
                }
            }
            Msg::TransferDone(s) => {
                self.pending_transfers = self.pending_transfers.saturating_sub(1);
                if self.pending_transfers == 0 {
                    self.busy = None;
                }
                self.status = s;
                self.refresh_at = Some(Instant::now());
            }
            Msg::TransferError(e) => {
                self.pending_transfers = self.pending_transfers.saturating_sub(1);
                if self.pending_transfers == 0 {
                    self.busy = None;
                }
                self.error = Some(e);
                self.refresh_at = Some(Instant::now());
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
        if let Some(t) = self.refresh_at {
            if Instant::now() >= t {
                self.refresh_at = None;
                if self.ready() {
                    self.send(Cmd::List(self.dir.clone()));
                }
            } else {
                ctx.request_repaint_after(t - Instant::now());
            }
        }

        let mut actions: Vec<Action> = vec![];
        self.targets.clear();

        // Files from Explorer: where they hover, and where they drop.
        let ppp = ctx.pixels_per_point();
        let (os_hover, os_drop, os_count) = match &self.os {
            Some(os) => {
                os.accept.store(self.ready(), Ordering::Relaxed);
                let mut s = os.state.lock().unwrap();
                let to_pt = |(x, y): dnd::Px| pos2(x / ppp, y / ppp);
                (s.hover.map(to_pt), s.dropped.take().map(|(f, p)| (f, to_pt(p))), s.hover_count)
            }
            None => (None, None, 0),
        };

        self.top_bar(ui, &mut actions);
        self.bottom_bar(ui);
        egui::CentralPanel::default().show(ui, |ui| self.body(ui, &mut actions));
        self.keys(&ctx, &mut actions);
        self.dialogs(&ctx, &mut actions);

        // Dragging our own items: where would they go?
        let pointer = ctx.input(|i| i.pointer.latest_pos());
        if let Some(Drag::Items(names)) = &self.drag {
            let names = names.clone();
            let released = ctx.input(|i| i.pointer.primary_released() || !i.pointer.primary_down());
            let target = pointer.and_then(|p| self.target_at(p, Some(&names)));
            match (pointer, &target) {
                (Some(p), Some(t)) if t.dir != self.dir => {
                    self.highlight(&ctx, t, p, &format!("Move {} to {}", count(names.len(), "item"), self.dir_label(&t.dir)));
                }
                (Some(p), _) => tip(&ctx, p, &count(names.len(), "item")),
                _ => {}
            }
            if released {
                if let Some(t) = target {
                    if t.dir != self.dir {
                        let paths = names.iter().map(|n| join(&self.dir, n)).collect();
                        actions.push(Action::MoveInto(paths, t.dir.clone()));
                    }
                }
                self.drag = None;
            }
        }

        // Files from Explorer.
        if let Some(p) = os_hover {
            if self.ready() {
                let t = self.target_at(p, None).unwrap_or(Target { rect: self.list_rect, dir: self.dir.clone(), name: None });
                self.highlight(&ctx, &t, p, &format!("Copy {} to {}", count(os_count, "item"), self.dir_label(&t.dir)));
            }
        }
        if let Some((files, p)) = os_drop {
            let dir = self.target_at(p, None).map(|t| t.dir).unwrap_or_else(|| self.dir.clone());
            actions.push(Action::CopyIn(files, dir));
        }

        for a in actions {
            self.apply(a);
        }
    }
}

impl Gui {
    /// The drop target under `p`: a folder row (not one being dragged) or a breadcrumb, else
    /// the list itself (the folder being shown).
    fn target_at(&self, p: Pos2, dragging: Option<&[String]>) -> Option<Target> {
        for t in &self.targets {
            if t.rect.contains(p) {
                if let (Some(n), Some(d)) = (&t.name, dragging) {
                    if d.contains(n) {
                        return None;
                    }
                }
                return Some(Target { rect: t.rect, dir: t.dir.clone(), name: t.name.clone() });
            }
        }
        if self.list_rect.contains(p) {
            return Some(Target { rect: self.list_rect, dir: self.dir.clone(), name: None });
        }
        None
    }

    fn highlight(&self, ctx: &egui::Context, t: &Target, p: Pos2, label: &str) {
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, "drop".into()));
        let accent = ctx.global_style().visuals.selection.stroke.color;
        painter.rect_stroke(t.rect.shrink(1.0), 4.0, egui::Stroke::new(2.0, accent), egui::StrokeKind::Inside);
        tip(ctx, p, label);
    }

    fn apply(&mut self, a: Action) {
        match a {
            Action::Open(d) => self.open_dir(d),
            Action::Up => {
                if !self.dir.is_empty() {
                    let from = self.dir.rsplit('/').next().unwrap_or("").to_string();
                    let d = self.dir.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
                    self.open_dir(d);
                    // Explorer selects the folder you came out of.
                    self.pending_pick = Some((from, false));
                }
            }
            Action::Refresh => self.refresh(),
            Action::SelectAll => self.selected = self.entries.iter().map(|e| e.name.clone()).collect(),
            Action::NewFolder => {
                let mut name = "New folder".to_string();
                let mut n = 2;
                while self.index_of(&name).is_some() {
                    name = format!("New folder ({n})");
                    n += 1;
                }
                self.pending_pick = Some((name.clone(), true));
                self.send(Cmd::Mkdir { path: join(&self.dir, &name), refresh: self.dir.clone() });
            }
            Action::Rename(n) => self.renaming = Some(Renaming { orig: n.clone(), text: n, started: false }),
            Action::Delete(names) => self.dialog = Dialog::Delete(names),
            Action::MoveTo(names) => {
                self.send(Cmd::Dirs);
                self.dialog = Dialog::MoveTo { names, dirs: None, pick: self.dir.clone() };
            }
            Action::Cut(names) => {
                self.status = format!("{} cut. Open another folder and paste (Ctrl+V) to move.", count(names.len(), "item"));
                self.cut = Some((self.dir.clone(), names));
            }
            Action::Paste => {
                if let Some((from, names)) = self.cut.take() {
                    if from == self.dir {
                        self.cut = Some((from, names));
                    } else {
                        let paths = names.iter().map(|n| join(&from, n)).collect();
                        self.apply(Action::MoveInto(paths, self.dir.clone()));
                    }
                } else {
                    let files = dnd::clipboard_files();
                    if !files.is_empty() {
                        self.transfer(Transfer::Send { paths: files, dest: self.dir.clone() });
                    }
                }
            }
            Action::SaveToPc(paths) => {
                let mut d = rfd::FileDialog::new().set_title("Save to which folder?");
                if let Some(s) = &self.saved.save_folder {
                    d = d.set_directory(s);
                }
                if let Some(dest) = d.pick_folder() {
                    self.saved.save_folder = Some(dest.clone());
                    self.transfer(Transfer::Save { paths, dest });
                }
            }
            Action::SendFiles => {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title(format!("Copy files to {}", self.dir_label(&self.dir)))
                    .add_filter("Comics and books", &["cbz", "cbr", "cb7", "zip", "rar", "7z", "pdf", "epub"])
                    .add_filter("All files", &["*"])
                    .pick_files()
                {
                    self.transfer(Transfer::Send { paths: p, dest: self.dir.clone() });
                }
            }
            Action::SendFolders => {
                let mut d = rfd::FileDialog::new().set_title(format!("Copy folders to {}", self.dir_label(&self.dir)));
                if let Some(s) = &self.saved.sync_folder {
                    d = d.set_directory(s);
                }
                if let Some(p) = d.pick_folders() {
                    self.transfer(Transfer::Send { paths: p, dest: self.dir.clone() });
                }
            }
            Action::Sync => {
                let mut d = rfd::FileDialog::new().set_title("Sync which PC folder into this one?");
                if let Some(s) = &self.saved.sync_folder {
                    d = d.set_directory(s);
                }
                if let Some(local) = d.pick_folder() {
                    self.saved.sync_folder = Some(local.clone());
                    self.send(Cmd::PlanSync { local: local.clone(), dest: self.dir.clone() });
                    self.dialog = Dialog::Sync { local, dest: self.dir.clone(), plan: None, delete: false };
                }
            }
            Action::MoveInto(paths, dir) => {
                let moves: Vec<(String, String)> = paths
                    .into_iter()
                    .filter_map(|p| {
                        let name = p.rsplit('/').next().unwrap_or(&p).to_string();
                        let to = join(&dir, &name);
                        // Not into itself, or where it already is.
                        (to != p && dir != p && !dir.starts_with(&format!("{p}/"))).then_some((p, to))
                    })
                    .collect();
                if !moves.is_empty() {
                    self.send(Cmd::Rename { moves, refresh: self.dir.clone() });
                }
            }
            Action::CopyIn(files, dir) => self.transfer(Transfer::Send { paths: files, dest: dir }),
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                match &self.conn {
                    Conn::Ready { udid, wifi } => {
                        ui.label(egui::RichText::new(if *wifi { "📶" } else { "🔌" }).size(16.0));
                        ui.label(format!("{} · {}", if *wifi { "Wi-Fi" } else { "USB" }, short(udid))).on_hover_text(udid.as_str());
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
                if self.link != before {
                    self.connect();
                }
                if !self.apps.is_empty() {
                    ui.separator();
                    ui.label("App:");
                    let mut pick = self.app.clone();
                    egui::ComboBox::from_id_salt("app").selected_text(self.app_name()).show_ui(ui, |ui| {
                        for a in &self.apps {
                            ui.selectable_value(&mut pick, Some(a.bundle_id.clone()), &a.name).on_hover_text(&a.bundle_id);
                        }
                    });
                    if pick != self.app {
                        if let Some(b) = pick {
                            self.pick_app(b);
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("⟳ Reconnect").clicked() {
                        self.connect();
                    }
                });
            });
            ui.add_space(2.0);
            ui.separator();
            ui.add_enabled_ui(self.ready(), |ui| {
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.dir.is_empty(), egui::Button::new("⬆")).on_hover_text("Up (Alt+Up, Backspace)").clicked() {
                        actions.push(Action::Up);
                    }
                    if ui.button("🔄").on_hover_text("Refresh (F5)").clicked() {
                        actions.push(Action::Refresh);
                    }
                    // Breadcrumb: each part opens that folder and takes drops.
                    let frame = egui::Frame::group(ui.style()).inner_margin(egui::Margin::symmetric(6, 2));
                    let crumbs_w = (ui.available_width() - 440.0).max(120.0);
                    frame.show(ui, |ui| {
                        ui.set_width(crumbs_w);
                        ui.horizontal(|ui| {
                            let mut crumbs = vec![(self.app_name(), String::new())];
                            let mut acc = String::new();
                            for p in self.dir.split('/').filter(|s| !s.is_empty()) {
                                acc = join(&acc, p);
                                crumbs.push((p.to_string(), acc.clone()));
                            }
                            let last = crumbs.len() - 1;
                            for (i, (label, dir)) in crumbs.into_iter().enumerate() {
                                if i > 0 {
                                    ui.label(egui::RichText::new("›").weak());
                                }
                                let text = if i == last { egui::RichText::new(&label).strong() } else { egui::RichText::new(&label) };
                                let r = ui.add(egui::Button::new(text).frame(false));
                                if r.clicked() && i != last {
                                    actions.push(Action::Open(dir.clone()));
                                }
                                self.targets.push(Target { rect: r.rect.expand(2.0), dir, name: None });
                            }
                        });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Sync folder…").on_hover_text("Mirror a PC folder's contents into this folder").clicked() {
                            actions.push(Action::Sync);
                        }
                        if ui.button("Copy folders…").clicked() {
                            actions.push(Action::SendFolders);
                        }
                        if ui.button("Copy files…").clicked() {
                            actions.push(Action::SendFiles);
                        }
                        if ui.button("📁 New folder").on_hover_text("Ctrl+Shift+N").clicked() {
                            actions.push(Action::NewFolder);
                        }
                    });
                });
            });
            ui.add_space(4.0);
        });
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("bottom").show(ui, |ui| {
            ui.add_space(4.0);
            if let Some(p) = &self.busy {
                ui.horizontal(|ui| {
                    let frac = if p.total > 0 { p.done as f32 / p.total as f32 } else { 0.0 };
                    let w = ui.available_width() - 90.0;
                    let queued = if p.queued > 0 { format!("  ·  {} more queued", p.queued) } else { String::new() };
                    ui.add(egui::ProgressBar::new(frac).desired_width(w).text(format!(
                        "{}  ·  {}/s  ·  {} of {}{queued}",
                        p.label,
                        human(p.rate),
                        human(p.done),
                        human(p.total)
                    )));
                    if ui.button("Cancel").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                });
            }
            if let Some(e) = self.error.clone() {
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
                    ui.label(if sel > 0 { format!("{} · {sel} selected", count(n, "item")) } else { count(n, "item") });
                    ui.separator();
                    ui.label(
                        egui::RichText::new(if self.status.is_empty() {
                            "Drag files or folders here from Explorer to copy them to the device.".to_string()
                        } else {
                            self.status.clone()
                        })
                        .weak(),
                    );
                });
            }
            ui.add_space(4.0);
        });
    }

    fn body(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if !self.ready() {
            self.list_rect = Rect::NOTHING;
            ui.centered_and_justified(|ui| {
                ui.label(match &self.conn {
                    Conn::Waiting(why) => format!("{why}\n\nConnect the iPad by USB, unlock it, and tap Trust if asked."),
                    Conn::Ready { .. } => "No apps on this device turn on file sharing.".into(),
                    Conn::Connecting => "Connecting…".into(),
                });
            });
            return;
        }

        // Column headers (click to sort).
        let (hdr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
        let cols = Columns::new(hdr);
        for (rect, label, by, right) in [
            (cols.name.with_min_x(hdr.left() + 12.0), "Name", SortBy::Name, false),
            (cols.size, "Size", SortBy::Size, true),
            (cols.date, "Date modified", SortBy::Date, true),
        ] {
            let r = ui.interact(rect, ui.id().with(("hdr", label)), Sense::click());
            let arrow = if self.sort.0 == by { if self.sort.1 { " ▲" } else { " ▼" } } else { "" };
            let color = if r.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
            let (pos, align) = if right {
                (rect.right_center() - vec2(4.0, 0.0), egui::Align2::RIGHT_CENTER)
            } else {
                (rect.left_center(), egui::Align2::LEFT_CENTER)
            };
            ui.painter().text(pos, align, format!("{label}{arrow}"), egui::FontId::proportional(13.0), color);
            if r.clicked() {
                self.sort = if self.sort.0 == by { (by, !self.sort.1) } else { (by, true) };
                self.sort_entries();
            }
        }
        ui.painter().hline(hdr.x_range(), hdr.bottom(), ui.visuals().widgets.noninteractive.bg_stroke);

        let mods = ui.input(|i| i.modifiers);
        let press_origin = ui.input(|i| i.pointer.press_origin());
        let scroll_to = self.scroll_to.take();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let view = ui.clip_rect();
            self.list_rect = view;
            let w = ui.available_width();
            let n = self.entries.len();
            let h = (n as f32 * ROW + ROW).max(ui.available_height());
            // The background takes clicks (clear selection), drags (selection box) and right-clicks.
            let (full, bg) = ui.allocate_exact_size(vec2(w, h), Sense::click_and_drag());
            let cut: BTreeSet<String> = match &self.cut {
                Some((d, names)) if *d == self.dir => names.iter().cloned().collect(),
                _ => BTreeSet::new(),
            };
            let font = egui::FontId::proportional(14.0);
            let no_focus = ui.memory(|m| m.focused().is_none());
            let mut rename_commit: Option<(String, String)> = None;
            let mut rename_cancel = false;

            for i in 0..n {
                let rect = Rect::from_min_size(full.min + vec2(0.0, i as f32 * ROW), vec2(w, ROW));
                if scroll_to == Some(i) {
                    ui.scroll_to_rect(rect, None);
                }
                let (name, is_dir, size, modified) = {
                    let e = &self.entries[i];
                    (e.name.clone(), e.is_dir, e.size, e.modified)
                };
                let cols = Columns::new(rect);
                let is_sel = self.selected.contains(&name);
                let vis = ui.visuals().clone();
                let color = if cut.contains(&name) { vis.weak_text_color() } else { vis.text_color() };
                let name_galley = ui.painter().layout_no_wrap(name.clone(), font.clone(), color);
                let name_hit = Rect::from_min_max(
                    rect.left_top(),
                    pos2((cols.name.left() + name_galley.size().x + 8.0).min(cols.name.right()), rect.bottom()),
                );

                let resp = ui.interact(rect, ui.id().with(("row", i)), Sense::click_and_drag());
                if is_dir {
                    self.targets.push(Target { rect, dir: join(&self.dir, &name), name: Some(name.clone()) });
                }

                let renaming_this = self.renaming.as_ref().is_some_and(|r| r.orig == name);
                if view.intersects(rect) {
                    let p = ui.painter();
                    if is_sel {
                        p.rect_filled(rect, 3.0, vis.selection.bg_fill.gamma_multiply(0.6));
                    } else if resp.hovered() && self.drag.is_none() {
                        p.rect_filled(rect, 3.0, vis.widgets.hovered.weak_bg_fill);
                    }
                    if self.cursor == Some(i) && no_focus && self.selected.len() > 1 {
                        p.rect_stroke(rect.shrink(0.5), 3.0, egui::Stroke::new(1.0, vis.weak_text_color()), egui::StrokeKind::Inside);
                    }
                    p.text(pos2(rect.left() + 12.0, rect.center().y), egui::Align2::LEFT_CENTER, if is_dir { "📁" } else { "🗋" }, font.clone(), color);
                    if !renaming_this {
                        p.with_clip_rect(cols.name).galley(pos2(cols.name.left(), rect.center().y - name_galley.size().y / 2.0), name_galley, color);
                    }
                    if !is_dir {
                        p.text(cols.size.right_center() - vec2(4.0, 0.0), egui::Align2::RIGHT_CENTER, human(size), font.clone(), vis.weak_text_color());
                    }
                    p.text(cols.date.right_center() - vec2(4.0, 0.0), egui::Align2::RIGHT_CENTER, date(modified), font.clone(), vis.weak_text_color());
                }

                // In-place rename.
                if renaming_this {
                    let r = self.renaming.as_mut().unwrap();
                    let id = egui::Id::new("rename");
                    let edit = egui::TextEdit::singleline(&mut r.text).id(id).font(font.clone()).margin(egui::Margin::symmetric(4, 2));
                    let er = ui.put(cols.name.shrink2(vec2(0.0, 2.0)).with_min_x(cols.name.left() - 4.0), edit);
                    if !r.started {
                        r.started = true;
                        er.request_focus();
                        // Select the name without its extension, like Explorer.
                        let stem = if is_dir { r.text.chars().count() } else { r.text.rfind('.').map(|b| r.text[..b].chars().count()).unwrap_or(r.text.chars().count()) };
                        let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(stem))));
                        st.store(ui.ctx(), id);
                    } else if er.lost_focus() {
                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            rename_cancel = true;
                        } else {
                            rename_commit = Some((r.orig.clone(), r.text.trim().to_string()));
                        }
                    }
                }

                // Mouse.
                if resp.drag_started() {
                    let on_name = press_origin.is_some_and(|o| name_hit.contains(o));
                    if on_name {
                        if !is_sel {
                            self.selected = [name.clone()].into();
                            self.anchor = Some(i);
                            self.cursor = Some(i);
                        }
                        self.drag = Some(Drag::Items(self.selected.iter().cloned().collect()));
                    } else {
                        let base = if mods.command { self.selected.clone() } else { BTreeSet::new() };
                        self.drag = Some(Drag::Marquee { origin: press_origin.unwrap_or(resp.rect.min) - full.min, base });
                    }
                } else if resp.double_clicked() {
                    if is_dir {
                        actions.push(Action::Open(join(&self.dir, &name)));
                    }
                } else if resp.clicked() {
                    self.click_row(i, mods);
                } else if resp.secondary_clicked() && !is_sel {
                    self.selected = [name.clone()].into();
                    self.anchor = Some(i);
                    self.cursor = Some(i);
                }
                resp.context_menu(|ui| self.item_menu(ui, actions));
            }

            if rename_cancel {
                self.renaming = None;
            } else if let Some((from, to)) = rename_commit {
                self.renaming = None;
                if !to.is_empty() && to != from && !to.contains(['/', '\\']) {
                    self.pending_pick = Some((to.clone(), false));
                    self.send(Cmd::Rename { moves: vec![(join(&self.dir, &from), join(&self.dir, &to))], refresh: self.dir.clone() });
                }
            }

            // Background.
            if bg.drag_started() {
                let base = if mods.command { self.selected.clone() } else { BTreeSet::new() };
                self.drag = Some(Drag::Marquee { origin: press_origin.unwrap_or(bg.rect.min) - full.min, base });
            } else if (bg.clicked() && !mods.command && !mods.shift) || bg.secondary_clicked() {
                self.selected.clear();
            }
            bg.context_menu(|ui| self.background_menu(ui, actions));

            if self.entries.is_empty() {
                if self.loading {
                    ui.put(Rect::from_center_size(view.center_top() + vec2(0.0, 40.0), vec2(24.0, 24.0)), egui::Spinner::new());
                } else {
                    ui.painter().text(
                        view.center_top() + vec2(0.0, 40.0),
                        egui::Align2::CENTER_CENTER,
                        "This folder is empty. Drag files or folders here from Explorer.",
                        egui::FontId::proportional(14.0),
                        ui.visuals().weak_text_color(),
                    );
                }
            }

            // Selection box.
            if let Some(Drag::Marquee { origin, base }) = &self.drag {
                let (released, pos) = ui.input(|i| (i.pointer.primary_released() || !i.pointer.primary_down(), i.pointer.latest_pos()));
                if let Some(p) = pos {
                    let r = Rect::from_two_pos(full.min + *origin, p);
                    let mut sel = base.clone();
                    for (i, e) in self.entries.iter().enumerate() {
                        let row = Rect::from_min_size(full.min + vec2(0.0, i as f32 * ROW), vec2(w, ROW));
                        if r.intersects(row) {
                            sel.insert(e.name.clone());
                        }
                    }
                    self.selected = sel;
                    let accent = ui.visuals().selection.stroke.color;
                    ui.painter().rect(r.intersect(view), 0.0, accent.gamma_multiply(0.15), egui::Stroke::new(1.0, accent), egui::StrokeKind::Inside);
                    // Scroll when dragging past the edges.
                    if p.y < view.top() {
                        ui.scroll_with_delta(vec2(0.0, (view.top() - p.y).min(40.0)));
                        ui.ctx().request_repaint();
                    } else if p.y > view.bottom() {
                        ui.scroll_with_delta(vec2(0.0, -(p.y - view.bottom()).min(40.0)));
                        ui.ctx().request_repaint();
                    }
                }
                if released {
                    self.drag = None;
                }
            }
        });
    }

    fn click_row(&mut self, i: usize, mods: egui::Modifiers) {
        let name = self.entries[i].name.clone();
        if mods.shift {
            let a = self.anchor.unwrap_or(i);
            let (lo, hi) = (a.min(i), a.max(i));
            if !mods.command {
                self.selected.clear();
            }
            for e in &self.entries[lo..=hi] {
                self.selected.insert(e.name.clone());
            }
        } else if mods.command {
            if !self.selected.remove(&name) {
                self.selected.insert(name);
            }
            self.anchor = Some(i);
        } else {
            self.selected = [name].into();
            self.anchor = Some(i);
        }
        self.cursor = Some(i);
    }

    fn item_menu(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let names: Vec<String> = self.selected.iter().cloned().collect();
        if names.is_empty() {
            ui.close();
            return;
        }
        let paths = self.selected_paths();
        let one_dir = names.len() == 1 && self.entries.iter().any(|e| e.name == names[0] && e.is_dir);
        if one_dir && ui.button("Open").clicked() {
            actions.push(Action::Open(paths[0].clone()));
            ui.close();
        }
        if ui.button("Save to PC…").clicked() {
            actions.push(Action::SaveToPc(paths.clone()));
            ui.close();
        }
        ui.separator();
        if ui.button("Cut          Ctrl+X").clicked() {
            actions.push(Action::Cut(names.clone()));
            ui.close();
        }
        if ui.button("Move to…").clicked() {
            actions.push(Action::MoveTo(names.clone()));
            ui.close();
        }
        if ui.add_enabled(names.len() == 1, egui::Button::new("Rename     F2")).clicked() {
            actions.push(Action::Rename(names[0].clone()));
            ui.close();
        }
        ui.separator();
        if ui.button("Delete       Del").clicked() {
            actions.push(Action::Delete(names));
            ui.close();
        }
    }

    fn background_menu(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if ui.button("New folder        Ctrl+Shift+N").clicked() {
            actions.push(Action::NewFolder);
            ui.close();
        }
        let can_move = self.cut.as_ref().is_some_and(|(d, _)| *d != self.dir);
        if ui.button(if can_move { "Paste (move here)   Ctrl+V" } else { "Paste                        Ctrl+V" }).clicked() {
            actions.push(Action::Paste);
            ui.close();
        }
        ui.separator();
        if ui.button("Copy files here…").clicked() {
            actions.push(Action::SendFiles);
            ui.close();
        }
        if ui.button("Copy folders here…").clicked() {
            actions.push(Action::SendFolders);
            ui.close();
        }
        if ui.button("Sync a PC folder here…").clicked() {
            actions.push(Action::Sync);
            ui.close();
        }
        ui.separator();
        if ui.button("Select all").clicked() {
            actions.push(Action::SelectAll);
            ui.close();
        }
        if ui.button("Refresh").clicked() {
            actions.push(Action::Refresh);
            ui.close();
        }
    }

    fn keys(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let os_paste = self.os.as_ref().is_some_and(|o| o.paste.swap(false, Ordering::Relaxed));
        if !self.ready() || !matches!(self.dialog, Dialog::None) || self.renaming.is_some() {
            return;
        }
        if ctx.memory(|m| m.focused().is_some()) || egui::Popup::is_any_open(ctx) {
            return;
        }
        let names: Vec<String> = self.selected.iter().cloned().collect();
        let (cut, paste_text) = ctx.input(|i| {
            (
                i.events.iter().any(|e| matches!(e, egui::Event::Cut)),
                i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))),
            )
        });
        if cut && !names.is_empty() {
            actions.push(Action::Cut(names.clone()));
        }
        if os_paste || paste_text {
            actions.push(Action::Paste);
        }
        let n = self.entries.len();
        ctx.input_mut(|i| {
            use egui::{Key, Modifiers};
            if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::N) {
                actions.push(Action::NewFolder);
            }
            if i.consume_key(Modifiers::COMMAND, Key::A) {
                actions.push(Action::SelectAll);
            }
            if i.consume_key(Modifiers::NONE, Key::Delete) && !names.is_empty() {
                actions.push(Action::Delete(names.clone()));
            }
            if i.consume_key(Modifiers::NONE, Key::F2) && names.len() == 1 {
                actions.push(Action::Rename(names[0].clone()));
            }
            if i.consume_key(Modifiers::NONE, Key::F5) {
                actions.push(Action::Refresh);
            }
            if i.consume_key(Modifiers::NONE, Key::Backspace)
                || i.consume_key(Modifiers::ALT, Key::ArrowUp)
                || i.consume_key(Modifiers::ALT, Key::ArrowLeft)
                || i.pointer.button_pressed(egui::PointerButton::Extra1)
            {
                actions.push(Action::Up);
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                if self.cut.is_some() {
                    self.cut = None;
                } else {
                    self.selected.clear();
                }
            }
            if i.consume_key(Modifiers::NONE, Key::Enter) {
                if let Some(c) = self.cursor.filter(|&c| c < n) {
                    if self.entries[c].is_dir {
                        actions.push(Action::Open(join(&self.dir, &self.entries[c].name)));
                    }
                }
            }
            if n > 0 {
                let mut step: Option<isize> = None;
                let shift = i.modifiers.shift;
                for (k, d) in [
                    (Key::ArrowDown, 1isize),
                    (Key::ArrowUp, -1),
                    (Key::PageDown, 15),
                    (Key::PageUp, -15),
                    (Key::Home, -1_000_000),
                    (Key::End, 1_000_000),
                ] {
                    if i.consume_key(Modifiers::NONE, k) || i.consume_key(Modifiers::SHIFT, k) {
                        step = Some(d);
                    }
                }
                if let Some(d) = step {
                    let cur = self.cursor.map(|c| c as isize).unwrap_or(if d > 0 { -1 } else { n as isize });
                    let next = (cur + d).clamp(0, n as isize - 1) as usize;
                    self.cursor = Some(next);
                    self.scroll_to = Some(next);
                    if shift {
                        let a = self.anchor.unwrap_or(next);
                        self.selected = self.entries[a.min(next)..=a.max(next)].iter().map(|e| e.name.clone()).collect();
                    } else {
                        self.selected = [self.entries[next].name.clone()].into();
                        self.anchor = Some(next);
                    }
                }
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let mut close = false;
        let mut run: Option<Cmd> = None;
        let mut xfer: Option<Transfer> = None;
        let dir = self.dir.clone();
        let app_name = self.app_name();
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let modal = |id: &str| egui::Modal::new(egui::Id::new(id.to_string()));

        match &mut self.dialog {
            Dialog::None => return,
            Dialog::MoveTo { names, dirs, pick } => {
                modal("moveto").show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.heading(format!("Move {} to…", count(names.len(), "item")));
                    match dirs {
                        None => {
                            ui.spinner();
                        }
                        Some(all) => {
                            egui::ScrollArea::vertical().max_height(340.0).show(ui, |ui| {
                                ui.selectable_value(pick, String::new(), format!("📁 {app_name}"));
                                for d in all.iter() {
                                    // Not into itself.
                                    let inside = names.iter().any(|n| {
                                        let src = join(&dir, n);
                                        d == &src || d.starts_with(&format!("{src}/"))
                                    });
                                    if inside {
                                        continue;
                                    }
                                    let depth = d.matches('/').count();
                                    let label = format!("{}📁 {}", "     ".repeat(depth + 1), d.rsplit('/').next().unwrap());
                                    ui.selectable_value(pick, d.clone(), label).on_hover_text(d.as_str());
                                }
                            });
                        }
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        let ok = dirs.is_some() && *pick != dir;
                        if ui.add_enabled(ok, egui::Button::new("Move here")).clicked() {
                            actions.push(Action::MoveInto(names.iter().map(|n| join(&dir, n)).collect(), pick.clone()));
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
                let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter));
                modal("delete").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.heading(format!("Delete {}?", count(names.len(), "item")));
                    ui.label("They'll be removed from the device. This can't be undone.");
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        for n in names.iter() {
                            if dirs.contains(n.as_str()) {
                                ui.label(format!("📁 {n}  (and everything in it)"));
                            } else {
                                ui.label(format!("🗋 {n}"));
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let del = egui::Button::new(egui::RichText::new("Delete").color(Color32::WHITE)).fill(Color32::from_rgb(190, 50, 50));
                        if ui.add(del).clicked() || enter {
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
                    ui.set_width(580.0);
                    ui.heading("Sync folder");
                    let to = if dest.is_empty() { app_name.clone() } else { format!("{app_name} › {}", dest.replace('/', " › ")) };
                    ui.label(format!("{}  →  {to}", local.display()));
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
                            ui.label(format!("• {} to copy ({})", count(p.upload.len(), "file"), human(bytes)));
                            ui.label(format!("• {} already on the device", count(p.unchanged, "file")));
                            if !p.extra.is_empty() {
                                ui.label(format!("• {} on the device but not in the PC folder:", count(p.extra.len(), "item")));
                                egui::ScrollArea::vertical().max_height(160.0).id_salt("extra").show(ui, |ui| {
                                    for x in &p.extra {
                                        ui.label(egui::RichText::new(format!("    {x}")).weak());
                                    }
                                });
                                ui.checkbox(delete, format!("Also delete these {} from the device", p.extra.len()));
                            }
                            if !p.upload.is_empty() {
                                egui::CollapsingHeader::new("Files to copy").show(ui, |ui| {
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
                        if ui.add_enabled(plan.is_some() && !nothing, egui::Button::new(if nothing { "Nothing to do" } else { "Start" })).clicked() {
                            xfer = Some(Transfer::Sync { plan: plan.take().unwrap(), delete: *delete });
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
            self.send(c);
        }
        if let Some(t) = xfer {
            self.transfer(t);
        }
        if close {
            self.dialog = Dialog::None;
        }
    }
}

/// Column rectangles within a row (or the header).
struct Columns {
    name: Rect,
    size: Rect,
    date: Rect,
}

impl Columns {
    fn new(r: Rect) -> Self {
        let date = Rect::from_min_max(pos2(r.right() - DATE_W - 8.0, r.top()), pos2(r.right() - 8.0, r.bottom()));
        let size = Rect::from_min_max(pos2(date.left() - SIZE_W - 16.0, r.top()), pos2(date.left() - 16.0, r.bottom()));
        let name = Rect::from_min_max(pos2(r.left() + 38.0, r.top()), pos2(size.left() - 16.0, r.bottom()));
        Columns { name, size, date }
    }
}

/// A small label following the pointer.
fn tip(ctx: &egui::Context, p: Pos2, text: &str) {
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, "tip".into()));
    let vis = ctx.global_style().visuals.clone();
    let galley = painter.layout_no_wrap(text.to_string(), egui::FontId::proportional(13.0), vis.strong_text_color());
    let r = Rect::from_min_size(p + vec2(16.0, 18.0), galley.size() + vec2(12.0, 8.0));
    painter.rect(r, 4.0, vis.window_fill, vis.window_stroke, egui::StrokeKind::Inside);
    painter.galley(r.min + vec2(6.0, 4.0), galley, vis.strong_text_color());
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
