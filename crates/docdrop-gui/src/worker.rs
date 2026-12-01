//! The thread that talks to the device. Two lanes on one single-threaded runtime:
//! - browsing (list, rename, move, delete, new folder): handled in order on its own connection;
//! - transfers (send, sync, save to PC): queued and run one at a time on a second connection,
//!   so browsing and organizing stay responsive while a copy runs.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Result, anyhow};
use docdrop_core::{self as core, App, Device, Docs, Entry, Event, Link, SyncPlan, human};
use eframe::egui;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub enum Cmd {
    Connect(Link),
    OpenApp(String),
    List(String),
    Dirs,
    Mkdir { path: String, refresh: String },
    /// (from, to) pairs; a rename is one move.
    Rename { moves: Vec<(String, String)>, refresh: String },
    Delete { paths: Vec<String>, refresh: String },
    PlanSync { local: PathBuf, dest: String },
    Transfer(Transfer),
}

pub enum Transfer {
    Send { paths: Vec<PathBuf>, dest: String },
    Sync { plan: SyncPlan, delete: bool },
    Save { paths: Vec<String>, dest: PathBuf },
}

#[derive(Clone)]
pub struct Progress {
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub rate: u64,
    /// Transfers waiting behind this one.
    pub queued: usize,
}

pub enum Msg {
    /// Not connected; the UI retries.
    Waiting(String),
    Connected { udid: String, wifi: bool, apps: Vec<App> },
    Listing { dir: String, entries: Vec<Entry> },
    Dirs(Vec<String>),
    SyncPlan(SyncPlan),
    /// A browsing command finished; the text goes in the status bar.
    Done(String),
    Error(String),
    /// The device went away.
    Lost(String),
    Progress(Progress),
    /// A file landed at this device path (the UI refreshes if it's showing that folder).
    Arrived(String),
    TransferDone(String),
    TransferError(String),
}

pub struct Handle {
    pub tx: UnboundedSender<Cmd>,
    pub rx: std::sync::mpsc::Receiver<Msg>,
    pub cancel: Arc<AtomicBool>,
}

pub fn spawn(ctx: egui::Context) -> Handle {
    let (cmd_tx, mut cmd_rx) = unbounded_channel::<Cmd>();
    let (msg_tx, msg_rx) = std::sync::mpsc::channel::<Msg>();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::Builder::new()
        .name("device".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let post = Post { tx: msg_tx, ctx };
                let (xfer_tx, xfer_rx) = unbounded_channel();
                let queued = Arc::new(AtomicUsize::new(0));
                tokio::task::spawn_local(transfer_lane(xfer_rx, post.clone(), c, queued.clone()));
                let mut w = Browser { post, device: None, bundle: None, docs: None, tried_start: false, xfer_tx, queued };
                while let Some(cmd) = cmd_rx.recv().await {
                    w.handle(cmd).await;
                }
            });
        })
        .expect("spawn worker");
    Handle { tx: cmd_tx, rx: msg_rx, cancel }
}

#[derive(Clone)]
struct Post {
    tx: std::sync::mpsc::Sender<Msg>,
    ctx: egui::Context,
}

impl Post {
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
}

struct Browser {
    post: Post,
    device: Option<Device>,
    bundle: Option<String>,
    docs: Option<Docs>,
    /// Apple Devices gets opened (to start its device service) once per session at most.
    tried_start: bool,
    xfer_tx: UnboundedSender<(Device, String, Transfer)>,
    queued: Arc<AtomicUsize>,
}

async fn device_present(dev: Option<&Device>) -> bool {
    match (dev, core::devices().await) {
        (Some(d), Ok(devs)) => devs.iter().any(|x| x.udid == d.udid),
        _ => false,
    }
}

impl Browser {
    async fn docs(&mut self) -> Result<&mut Docs> {
        if self.docs.is_none() {
            let dev = self.device.as_ref().ok_or_else(|| anyhow!("not connected"))?;
            let b = self.bundle.as_deref().ok_or_else(|| anyhow!("no app picked"))?;
            self.docs = Some(dev.documents(b).await?);
        }
        Ok(self.docs.as_mut().unwrap())
    }

    async fn list(&mut self, dir: &str) -> Result<()> {
        let entries = self.docs().await?.list(dir).await?;
        self.post.send(Msg::Listing { dir: dir.to_string(), entries });
        Ok(())
    }

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Connect(link) => return self.connect(link).await,
            Cmd::Transfer(t) => {
                match (&self.device, &self.bundle) {
                    (Some(d), Some(b)) => {
                        self.queued.fetch_add(1, Ordering::Relaxed);
                        let _ = self.xfer_tx.send((d.clone(), b.clone(), t));
                    }
                    _ => self.post.send(Msg::TransferError("not connected".into())),
                }
                return;
            }
            _ => {}
        }
        if let Err(e) = self.run(cmd).await {
            // The AFC connection may be dead after any error: reopen it next time.
            self.docs = None;
            let text = format!("{e:#}");
            self.post.send(if device_present(self.device.as_ref()).await { Msg::Error(text) } else { Msg::Lost(text) });
        }
    }

    async fn connect(&mut self, link: Link) {
        self.docs = None;
        self.device = None;
        if !core::service_running().await {
            if !self.tried_start {
                self.tried_start = true;
                self.post.send(Msg::Waiting("Starting Apple's device service…".into()));
                if core::ensure_service(true).await.is_err() {
                    self.post.send(Msg::Waiting(
                        "Apple's device service isn't running. Install Apple Devices from the Microsoft Store.".into(),
                    ));
                    return;
                }
            } else {
                self.post.send(Msg::Waiting(
                    "Apple's device service isn't running. Open Apple Devices, or install it from the Microsoft Store.".into(),
                ));
                return;
            }
        }
        match Device::open(None, link).await {
            Ok(dev) => match dev.shared_apps().await {
                Ok(apps) => {
                    let (udid, wifi) = (dev.udid.clone(), dev.via_wifi);
                    self.device = Some(dev);
                    self.post.send(Msg::Connected { udid, wifi, apps });
                }
                Err(e) => self.post.send(Msg::Waiting(format!("{e:#}"))),
            },
            Err(e) => self.post.send(Msg::Waiting(format!("{e:#}"))),
        }
    }

    async fn run(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Connect(_) | Cmd::Transfer(_) => unreachable!(),
            Cmd::OpenApp(b) => {
                self.docs = None;
                self.bundle = Some(b);
                self.list("").await
            }
            Cmd::List(dir) => self.list(&dir).await,
            Cmd::Dirs => {
                let d = self.docs().await?.dirs("").await?;
                self.post.send(Msg::Dirs(d));
                Ok(())
            }
            Cmd::Mkdir { path, refresh } => {
                self.docs().await?.mkdir_all(&path).await?;
                self.list(&refresh).await
            }
            Cmd::Rename { moves, refresh } => {
                let n = moves.len();
                let mut failed = vec![];
                for (from, to) in moves {
                    if let Err(e) = self.docs().await?.rename(&from, &to).await {
                        failed.push(format!("{e:#}"));
                    }
                }
                self.list(&refresh).await?;
                if failed.is_empty() {
                    self.post.send(Msg::Done(if n == 1 { "Moved 1 item.".into() } else { format!("Moved {n} items.") }));
                    Ok(())
                } else {
                    Err(anyhow!(failed.join("; ")))
                }
            }
            Cmd::Delete { paths, refresh } => {
                let n = paths.len();
                for p in paths {
                    self.docs().await?.remove(&p).await?;
                }
                self.list(&refresh).await?;
                self.post.send(Msg::Done(format!("Deleted {}.", plural(n, "item"))));
                Ok(())
            }
            Cmd::PlanSync { local, dest } => {
                let plan = core::plan_sync(self.docs().await?, &local, &dest).await?;
                self.post.send(Msg::SyncPlan(plan));
                Ok(())
            }
        }
    }
}

/// Runs transfers one at a time on its own connection (per device + app).
async fn transfer_lane(
    mut rx: UnboundedReceiver<(Device, String, Transfer)>,
    post: Post,
    cancel: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
) {
    let mut conn: Option<(String, String, Docs)> = None;
    while let Some((dev, bundle, t)) = rx.recv().await {
        queued.fetch_sub(1, Ordering::Relaxed);
        // A cancel stops the running transfer and everything queued behind it; the flag
        // clears once the queue is empty.
        let res: Result<String> = async {
            if !matches!(&conn, Some((u, b, _)) if *u == dev.udid && *b == bundle) {
                conn = Some((dev.udid.clone(), bundle.clone(), dev.documents(&bundle).await?));
            }
            let docs = &mut conn.as_mut().unwrap().2;
            run_transfer(docs, t, &post, &cancel, &queued).await
        }
        .await;
        match res {
            Ok(text) => post.send(Msg::TransferDone(text)),
            Err(e) => {
                conn = None;
                if e.downcast_ref::<core::Cancelled>().is_some() {
                    post.send(Msg::TransferDone("Cancelled.".into()));
                } else if device_present(Some(&dev)).await {
                    post.send(Msg::TransferError(format!("{e:#}")));
                } else {
                    post.send(Msg::Lost(format!("{e:#}")));
                }
            }
        }
        if queued.load(Ordering::Relaxed) == 0 {
            cancel.store(false, Ordering::Relaxed);
        }
    }
}

async fn run_transfer(
    docs: &mut Docs,
    t: Transfer,
    post: &Post,
    cancel: &AtomicBool,
    queued: &AtomicUsize,
) -> Result<String> {
    let start = Instant::now();
    let mut label = String::new();
    let mut on_event = |ev: Event| match ev {
        Event::File { index, count, remote, .. } => {
            label = format!("{}/{}  {}", index + 1, count, remote.rsplit('/').next().unwrap_or(&remote));
        }
        Event::Skipped { .. } => {}
        Event::Finished { remote, .. } => post.send(Msg::Arrived(remote)),
        Event::Bytes { done, total, sent } => {
            let rate = (sent as f64 / start.elapsed().as_secs_f64().max(0.001)) as u64;
            post.send(Msg::Progress(Progress {
                label: label.clone(),
                done,
                total,
                rate,
                queued: queued.load(Ordering::Relaxed),
            }));
        }
    };
    match t {
        Transfer::Send { paths, dest } => {
            let jobs = core::plan_send(&paths, &dest)?;
            let s = core::run_jobs(docs, &jobs, false, cancel, &mut on_event).await?;
            Ok(summary(&s, "Copied", "to the iPad"))
        }
        Transfer::Sync { plan, delete } => {
            let s = if plan.upload.is_empty() {
                None
            } else {
                Some(core::run_jobs(docs, &plan.upload, true, cancel, &mut on_event).await?)
            };
            let mut deleted = 0;
            if delete {
                for x in &plan.extra {
                    docs.remove(x.trim_end_matches('/')).await?;
                    post.send(Msg::Arrived(x.trim_end_matches('/').to_string()));
                    deleted += 1;
                }
            }
            let mut text = s.map(|s| summary(&s, "Synced", "to the iPad")).unwrap_or_else(|| "Nothing to send.".into());
            if deleted > 0 {
                text.push_str(&format!(" Deleted {}.", plural(deleted, "item")));
            }
            Ok(text)
        }
        Transfer::Save { paths, dest } => {
            let jobs = core::plan_download(docs, &paths, &dest).await?;
            let s = core::run_downloads(docs, &jobs, cancel, &mut on_event).await?;
            Ok(summary(&s, "Saved", &format!("to {}", dest.display())))
        }
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

fn summary(s: &core::Summary, verb: &str, where_: &str) -> String {
    let mut t = if s.sent > 0 {
        format!(
            "{verb} {} ({}) {where_} in {:.1} s, {}/s.",
            plural(s.sent, "file"),
            human(s.bytes),
            s.elapsed.as_secs_f64(),
            human(s.rate())
        )
    } else {
        "Nothing new to copy.".to_string()
    };
    if s.skipped > 0 {
        t.push_str(&format!(" {} already there.", plural(s.skipped, "file")));
    }
    t
}
