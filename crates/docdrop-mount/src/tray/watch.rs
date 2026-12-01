//! The watcher thread: every couple of seconds it asks Apple's device service which devices are
//! connected, mounts new ones and unmounts ones that went away. Mounting and unmounting happen
//! only here; the tray just shows what it reports.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use docdrop_core::DeviceEntry;
use docdrop_mount::{Device, Link, Mount};

use crate::settings::{self, Settings};

const POLL: Duration = Duration::from_secs(2);
/// After a device fails to mount, wait this long before trying it again.
const RETRY: Duration = Duration::from_secs(5);

/// A mounted device; its drive shows docdrop's icon while it's mounted.
struct Mounted {
    m: Mount,
    /// Connected by USB at USB 2 speed though it supports USB 3: its cable or port holds it back.
    slow_usb: bool,
    /// How it's connected: "Wi-Fi", "USB 3 (5 Gbps)", "USB 2"...
    how: String,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        settings::drive_icon(self.m.drive, false);
    }
}

impl std::ops::Deref for Mounted {
    type Target = Mount;
    fn deref(&self) -> &Mount {
        &self.m
    }
}

pub enum Cmd {
    Settings(Settings),
    StartService,
    Quit,
}

/// One connected device, as the tray shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Dev {
    pub udid: String,
    pub label: String,
    pub drive: Option<char>,
    pub wifi: bool,
    /// Why it isn't mounted.
    pub problem: Option<String>,
    /// Running at USB 2 speed over a cable or port that can't do USB 3, though it could.
    pub slow_usb: bool,
    /// How it's connected: "Wi-Fi", "USB 3 (5 Gbps)", "USB 2", or just "USB" if Windows can't say.
    pub how: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    /// None of Apple's device software (Apple Devices, iTunes) is installed.
    NotInstalled,
    /// Apple's device service isn't answering.
    NoService,
    /// Connected devices (none: nothing plugged in).
    Devices(Vec<Dev>),
}

/// Starts the watcher. `wake` runs after each status is sent, to nudge the tray.
pub fn spawn(
    settings: Settings,
    start_service: bool,
    status: Sender<Status>,
    wake: impl Fn() + Send + 'static,
) -> (Sender<Cmd>, JoinHandle<()>) {
    let (tx, rx) = channel();
    if start_service {
        let _ = tx.send(Cmd::StartService);
    }
    let h = std::thread::Builder::new()
        .name("watch".into())
        .spawn(move || run(settings, rx, status, wake))
        .expect("couldn't start the watcher thread");
    (tx, h)
}

struct Failed {
    at: Instant,
    label: String,
    msg: String,
}

fn link_ok(link: Link, d: &DeviceEntry) -> bool {
    match link {
        Link::Auto => d.usb || d.wifi.is_some(),
        Link::Usb => d.usb,
        Link::Wifi => d.wifi.is_some(),
    }
}

/// A short reason for the menu; the log gets the whole error.
fn reason(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    let low = s.to_lowercase();
    if low.contains("password") || low.contains("pair") || low.contains("trust") || low.contains("hostid") {
        return "unlock it and tap Trust".into();
    }
    if low.contains("drive") && low.contains("in use") {
        return s;
    }
    let first = e.to_string();
    if first.chars().count() > 70 { format!("{}…", first.chars().take(70).collect::<String>()) } else { first }
}

fn run(mut settings: Settings, rx: Receiver<Cmd>, status: Sender<Status>, wake: impl Fn()) {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => return crate::log(&format!("couldn't start the watcher: {e}")),
    };
    let mut mounts: HashMap<String, Mounted> = HashMap::new();
    let mut failed: HashMap<String, Failed> = HashMap::new();
    let mut last: Option<Status> = None;
    let mut first = true;

    loop {
        let cmd = if first { rx.try_recv().map_err(|_| RecvTimeoutError::Timeout) } else { rx.recv_timeout(POLL) };
        first = false;
        match cmd {
            Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Cmd::Settings(s)) => {
                let remount = s.link != settings.link || s.app != settings.app || s.drive != settings.drive;
                settings = s;
                if remount && !mounts.is_empty() {
                    crate::log("settings changed: remounting");
                    mounts.clear();
                }
                failed.clear();
            }
            Ok(Cmd::StartService) => {
                let installed = docdrop_core::apple_software() != docdrop_core::AppleSoftware::Missing;
                if installed && !rt.block_on(docdrop_core::service_running()) {
                    crate::log("starting Apple Devices");
                    send(&status, &wake, &mut last, Status::Starting);
                    if let Err(e) = rt.block_on(docdrop_core::ensure_service(true)) {
                        crate::log(&format!("couldn't start Apple Devices: {e:#}"));
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }

        let devs = match rt.block_on(docdrop_core::devices()) {
            Ok(d) => d,
            Err(_) => {
                if !mounts.is_empty() {
                    crate::log("Apple's device service stopped: unmounting");
                    mounts.clear();
                }
                let missing = docdrop_core::apple_software() == docdrop_core::AppleSoftware::Missing;
                if !missing && last == Some(Status::NotInstalled) {
                    // Just installed: open it once, which starts its device service (it starts
                    // by itself at sign-in from then on).
                    crate::log("Apple Devices was installed: starting it");
                    send(&status, &wake, &mut last, Status::Starting);
                    if let Err(e) = rt.block_on(docdrop_core::ensure_service(true)) {
                        crate::log(&format!("couldn't start Apple Devices: {e:#}"));
                    }
                    continue;
                }
                send(&status, &wake, &mut last, if missing { Status::NotInstalled } else { Status::NoService });
                continue;
            }
        };

        // Unmount devices whose connection went away (or that the settings no longer allow).
        mounts.retain(|udid, m| {
            let keep = devs.iter().any(|d| {
                &d.udid == udid
                    && if m.via_wifi { d.wifi.is_some() && settings.link != Link::Usb } else { d.usb && settings.link != Link::Wifi }
            });
            if !keep {
                crate::log(&format!("{} ({}:) disconnected: unmounted", m.label, m.drive));
            }
            keep
        });
        failed.retain(|udid, _| devs.iter().any(|d| &d.udid == udid));

        for d in &devs {
            if mounts.contains_key(&d.udid) || !link_ok(settings.link, d) {
                continue;
            }
            if failed.get(&d.udid).is_some_and(|f| f.at.elapsed() < RETRY) {
                continue;
            }
            match try_mount(&rt, d, &settings) {
                Ok(m) => {
                    crate::log(&format!(
                        "mounted {} at {}: over {}{}",
                        m.label,
                        m.drive,
                        m.how,
                        if m.slow_usb { ", though it supports USB 3" } else { "" }
                    ));
                    if settings.open_explorer {
                        crate::open_drive(m.drive);
                    }
                    failed.remove(&d.udid);
                    mounts.insert(d.udid.clone(), m);
                }
                Err(e) => {
                    let msg = reason(&e);
                    if failed.get(&d.udid).is_none_or(|f| f.msg != msg) {
                        crate::log(&format!("couldn't mount {}: {e:#}", d.udid));
                    }
                    let label = failed.get(&d.udid).map(|f| f.label.clone()).unwrap_or_else(|| {
                        rt.block_on(async {
                            let dev = Device::open(Some(&d.udid), settings.link).await.ok()?;
                            dev.name().await
                        })
                        .unwrap_or_else(|| "iPad or iPhone".into())
                    });
                    failed.insert(d.udid.clone(), Failed { at: Instant::now(), label, msg });
                }
            }
        }

        let mut list: Vec<Dev> = mounts
            .values()
            .map(|m| Dev {
                udid: m.udid.clone(),
                label: m.label.clone(),
                drive: Some(m.drive),
                wifi: m.via_wifi,
                problem: None,
                slow_usb: m.slow_usb,
                how: m.how.clone(),
            })
            .collect();
        list.sort_by_key(|d| d.drive);
        list.extend(failed.iter().map(|(udid, f)| Dev {
            udid: udid.clone(),
            label: f.label.clone(),
            drive: None,
            wifi: false,
            problem: Some(f.msg.clone()),
            slow_usb: false,
            how: String::new(),
        }));
        send(&status, &wake, &mut last, Status::Devices(list));
    }

    mounts.clear();
}

fn try_mount(rt: &tokio::runtime::Runtime, d: &DeviceEntry, s: &Settings) -> anyhow::Result<Mounted> {
    let device = rt.block_on(Device::open(Some(&d.udid), s.link))?;
    let drive = docdrop_mount::free_drive(s.drive).ok_or_else(|| anyhow::anyhow!("no free drive letter"))?;
    // The icon is set first so Explorer shows it from the moment the drive appears.
    settings::drive_icon(drive, true);
    match docdrop_mount::mount(device, s.app.as_deref(), Some(drive)) {
        Ok(m) => {
            let link = if m.via_wifi { None } else { crate::usb::link(&m.udid) };
            let slow_usb = link.as_ref().is_some_and(|l| l.supports_usb3 && !l.runs_usb3);
            let how = match (&link, m.via_wifi) {
                (_, true) => "Wi-Fi".to_string(),
                (Some(l), false) => l.describe().to_string(),
                (None, false) => "USB".to_string(),
            };
            Ok(Mounted { m, slow_usb, how })
        }
        Err(e) => {
            settings::drive_icon(drive, false);
            Err(e)
        }
    }
}

fn send(tx: &Sender<Status>, wake: &impl Fn(), last: &mut Option<Status>, s: Status) {
    if last.as_ref() != Some(&s) {
        *last = Some(s.clone());
        let _ = tx.send(s);
        wake();
    }
}
