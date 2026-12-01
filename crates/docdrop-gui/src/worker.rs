//! The one thread that talks to the device. Commands are handled in order, so a listing never
//! races a copy; progress and results go back to the UI with a repaint request.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use docdrop_core::{self as core, App, Device, Docs, Entry, Event, Link, SyncPlan, human};
use eframe::egui;

pub enum Cmd {
    Connect(Link),
    OpenApp(String),
    List(String),
    Dirs,
    Mkdir { path: String, refresh: String },
    /// (from, to) pairs; a rename is one move.
    Rename { moves: Vec<(String, String)>, refresh: String },
    Delete { paths: Vec<String>, refresh: String },
    Send { paths: Vec<PathBuf>, dest: String },
    PlanSync { local: PathBuf, dest: String },
    RunSync { plan: SyncPlan, delete: bool, refresh: String },
}

#[derive(Clone)]
pub struct Progress {
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub rate: u64,
}

pub enum Msg {
    /// Not connected; the UI retries.
    Waiting(String),
    Connected { udid: String, wifi: bool, apps: Vec<App> },
    Listing { dir: String, entries: Vec<Entry> },
    Dirs(Vec<String>),
    SyncPlan(SyncPlan),
    Progress(Progress),
    /// A command finished; the text goes in the status bar.
    Done(String),
    Error(String),
    /// The device went away mid-command.
    Lost(String),
}

pub fn spawn(ctx: egui::Context) -> (Sender<Cmd>, Receiver<Msg>, Arc<AtomicBool>) {
    let (cmd_tx, cmd_rx) = channel::<Cmd>();
    let (msg_tx, msg_rx) = channel::<Msg>();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::Builder::new()
        .name("device".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
            let mut w = Worker { ctx, tx: msg_tx, cancel: c, device: None, bundle: None, docs: None, tried_start: false };
            rt.block_on(async move {
                while let Ok(cmd) = cmd_rx.recv() {
                    w.handle(cmd).await;
                }
            });
        })
        .expect("spawn worker");
    (cmd_tx, msg_rx, cancel)
}

struct Worker {
    ctx: egui::Context,
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
    device: Option<Device>,
    bundle: Option<String>,
    docs: Option<Docs>,
    /// Apple Devices gets opened (to start its device service) once per session at most.
    tried_start: bool,
}

impl Worker {
    fn post(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }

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
        self.post(Msg::Listing { dir: dir.to_string(), entries });
        Ok(())
    }

    async fn handle(&mut self, cmd: Cmd) {
        if let Cmd::Connect(link) = cmd {
            self.connect(link).await;
            return;
        }
        let res = self.run(cmd).await;
        if let Err(e) = res {
            // The AFC connection may be dead after any error: reopen it next time.
            self.docs = None;
            if e.downcast_ref::<core::Cancelled>().is_some() {
                self.post(Msg::Done("Cancelled.".into()));
                return;
            }
            let still_here = match (&self.device, core::devices().await) {
                (Some(d), Ok(devs)) => devs.iter().any(|x| x.udid == d.udid),
                _ => false,
            };
            let text = format!("{e:#}");
            self.post(if still_here { Msg::Error(text) } else { Msg::Lost(text) });
        }
    }

    async fn connect(&mut self, link: Link) {
        self.docs = None;
        self.device = None;
        if !core::service_running().await {
            if !self.tried_start {
                self.tried_start = true;
                self.post(Msg::Waiting("Starting Apple's device service…".into()));
                if core::ensure_service(true).await.is_err() {
                    self.post(Msg::Waiting(
                        "Apple's device service isn't running. Install Apple Devices from the Microsoft Store.".into(),
                    ));
                    return;
                }
            } else {
                self.post(Msg::Waiting(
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
                    self.post(Msg::Connected { udid, wifi, apps });
                }
                Err(e) => self.post(Msg::Waiting(format!("{e:#}"))),
            },
            Err(e) => self.post(Msg::Waiting(format!("{e:#}"))),
        }
    }

    async fn run(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Connect(_) => unreachable!(),
            Cmd::OpenApp(b) => {
                self.docs = None;
                self.bundle = Some(b);
                self.list("").await
            }
            Cmd::List(dir) => self.list(&dir).await,
            Cmd::Dirs => {
                let d = self.docs().await?.dirs("").await?;
                self.post(Msg::Dirs(d));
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
                    self.post(Msg::Done(if n == 1 { "Moved.".into() } else { format!("Moved {n} items.") }));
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
                self.post(Msg::Done(format!("Deleted {}.", plural(n, "item"))));
                Ok(())
            }
            Cmd::Send { paths, dest } => {
                let jobs = core::plan_send(&paths, &dest)?;
                let r = self.copy(&jobs, false).await;
                self.list(&dest).await.ok();
                let s = r?;
                self.post(Msg::Done(summary(&s)));
                Ok(())
            }
            Cmd::PlanSync { local, dest } => {
                let plan = core::plan_sync(self.docs().await?, &local, &dest).await?;
                self.post(Msg::SyncPlan(plan));
                Ok(())
            }
            Cmd::RunSync { plan, delete, refresh } => {
                let s = if plan.upload.is_empty() { None } else { Some(self.copy(&plan.upload, true).await?) };
                let mut deleted = 0;
                if delete {
                    for x in &plan.extra {
                        self.docs().await?.remove(x.trim_end_matches('/')).await?;
                        deleted += 1;
                    }
                }
                self.list(&refresh).await?;
                let mut text = s.map(|s| summary(&s)).unwrap_or_else(|| "Nothing to send.".into());
                if deleted > 0 {
                    text.push_str(&format!(" Deleted {}.", plural(deleted, "item")));
                }
                self.post(Msg::Done(text));
                Ok(())
            }
        }
    }

    async fn copy(&mut self, jobs: &[core::Job], overwrite: bool) -> Result<core::Summary> {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let cancel = self.cancel.clone();
        let start = Instant::now();
        let mut label = String::new();
        let docs = self.docs().await?;
        core::run_jobs(docs, jobs, overwrite, &cancel, &mut |ev| {
            match ev {
                Event::File { index, count, remote, .. } => {
                    label = format!("{}/{}  {}", index + 1, count, remote.rsplit('/').next().unwrap_or(&remote));
                }
                Event::Skipped { .. } | Event::Finished { .. } => {}
                Event::Bytes { done, total, sent } => {
                    let rate = (sent as f64 / start.elapsed().as_secs_f64().max(0.001)) as u64;
                    let _ = tx.send(Msg::Progress(Progress { label: label.clone(), done, total, rate }));
                    ctx.request_repaint();
                }
            }
        })
        .await
        .context("copy stopped")
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

fn summary(s: &core::Summary) -> String {
    let mut t = if s.sent > 0 {
        format!(
            "Sent {} ({}) in {:.1} s, {}/s.",
            plural(s.sent, "file"),
            human(s.bytes),
            s.elapsed.as_secs_f64(),
            human(s.rate())
        )
    } else {
        "Nothing new to send.".to_string()
    };
    if s.skipped > 0 {
        t.push_str(&format!(" {} already there.", plural(s.skipped, "file")));
    }
    t
}
