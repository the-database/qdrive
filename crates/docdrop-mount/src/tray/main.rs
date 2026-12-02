//! docdrop-tray: sits in the notification area and mounts an iPad or iPhone as a drive whenever
//! one is connected, with a folder per app that shares files. Unplugging unmounts it.
//!
//!   docdrop-tray [--startup]
//!
//! `--startup` is how Windows starts it at sign-in: it then doesn't open Apple Devices to start
//! its device service (its own startup task does that).

#![windows_subsystem = "windows"]

mod draw;
mod settings;
mod usb;
mod watch;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};

use docdrop_mount::Link;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_YESNO, MSG, MessageBoxW, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
    PostThreadMessageW, QS_ALLINPUT, TranslateMessage, WM_NULL, WM_QUIT,
};

use settings::Settings;
use watch::{Cmd, Status};

// ---- log --------------------------------------------------------------------------------------

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("docdrop").join("docdrop.log")
}

fn open_log() {
    let p = log_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    // Start over once it gets big.
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&p, p.with_extension("old.log"));
    }
    *LOG.lock().unwrap() = std::fs::OpenOptions::new().create(true).append(true).open(p).ok();
}

pub fn log(msg: &str) {
    if let Some(f) = LOG.lock().unwrap().as_mut() {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

// ---- helpers ------------------------------------------------------------------------------------

fn tray_icon(active: bool) -> tray_icon::Icon {
    tray_icon::Icon::from_rgba(draw::pixels(32, active), 32, 32).expect("icon size")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn message_box(text: &str) {
    let (t, c) = (wide(text), wide("docdrop"));
    unsafe {
        MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// Shown under a device that's held back by its cable or port.
const SLOW_USB_SHORT: &str = "USB 2 speed: a USB 3 cable or port copies 2\u{2013}3\u{d7} faster";
/// Shown under a device connected over Wi-Fi: about 5 MB/s, against ~90 over USB 3.
const SLOW_WIFI_SHORT: &str = "Wi-Fi is slow: plug in USB for big copies";

/// Devices already told about their slow connection (one UDID a line), so it's said once.
fn warned_path() -> PathBuf {
    log_path().with_file_name("usb-warned.txt")
}

/// Explains, once per device, that its cable or port holds it back. In its own thread: the tray
/// keeps working while the message is up.
fn warn_slow_usb(devs: &[watch::Dev]) {
    let warned = std::fs::read_to_string(warned_path()).unwrap_or_default();
    for d in devs.iter().filter(|d| d.slow_usb && !warned.lines().any(|l| l.trim() == d.udid)) {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(warned_path())
            .and_then(|mut f| writeln!(f, "{}", d.udid));
        let text = format!(
            "{} is connected at USB 2 speed, but it supports USB 3.\n\n\
             Copies would be about 2\u{2013}3\u{d7} faster with a USB 3 cable (look for \"10Gbps\", \
             \"USB 3.1\" or \"USB 3.2\", or a Thunderbolt or USB4 cable) in a USB 3 port. Many \
             charging cables, including the one that comes with the device, are USB 2 only.\n\n\
             docdrop works either way; this message won't show again for this device.",
            d.label
        );
        std::thread::spawn(move || {
            let (t, c) = (wide(&text), wide("docdrop"));
            unsafe {
                MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONINFORMATION);
            }
        });
    }
}

/// Opens Apple Devices' page in the Microsoft Store.
fn open_store() {
    let _ = std::process::Command::new("explorer.exe").arg(docdrop_core::APPLE_DEVICES_STORE).spawn();
}

/// Asks to open the Store when Apple's device software isn't installed. Only when started by
/// hand (which includes right after installing): not as a popup at every sign-in.
fn offer_apple_devices() {
    let text = wide(
        "docdrop needs Apple Devices, Apple's free app for iPads and iPhones on Windows. It brings \
         the USB driver that lets docdrop reach your device.\n\n\
         Open the Microsoft Store to get it now? Once it's installed, connect your iPad or iPhone \
         and docdrop shows it as a drive.",
    );
    let caption = wide("docdrop");
    let r = unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_YESNO | MB_ICONINFORMATION)
    };
    if r == IDYES {
        open_store();
    }
}

pub fn open_drive(drive: char) {
    let _ = std::process::Command::new("explorer.exe").arg(format!("{drive}:\\")).spawn();
}

/// Whether this is the only docdrop-tray running for this user.
fn first_instance() -> bool {
    let name = wide("Local\\docdrop-tray");
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        // The handle stays open for the life of the process.
        !h.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

// ---- menu ---------------------------------------------------------------------------------------

/// The tray menu, rebuilt whenever what it shows changes, with the ids of its actions.
struct Menus {
    menu: Menu,
    open: Vec<(MenuId, char)>,
    start_service: Option<MenuId>,
    get_apple: Option<MenuId>,
    link: Vec<(MenuId, Link)>,
    explorer: MenuId,
    startup: MenuId,
    edit: MenuId,
    log: MenuId,
    quit: MenuId,
}

impl Menus {
    fn build(status: &Status, s: &Settings) -> Menus {
        let menu = Menu::new();
        let mut open = vec![];
        let mut start_service = None;
        let mut get_apple = None;
        let info = |t: &str| MenuItem::new(t, false, None);
        match status {
            Status::Starting => {
                let _ = menu.append(&info("Looking for devices…"));
            }
            Status::NotInstalled => {
                let _ = menu.append(&info("docdrop needs Apple Devices (free)"));
                let item = MenuItem::new("Get Apple Devices from the Microsoft Store…", true, None);
                get_apple = Some(item.id().clone());
                let _ = menu.append(&item);
            }
            Status::NoService => {
                let _ = menu.append(&info("Apple Devices isn't running"));
                let item = MenuItem::new("Start Apple Devices", true, None);
                start_service = Some(item.id().clone());
                let _ = menu.append(&item);
            }
            Status::Devices(devs) if devs.is_empty() => {
                let _ = menu.append(&info("No iPad or iPhone connected"));
            }
            Status::Devices(devs) => {
                let many = devs.iter().filter(|d| d.drive.is_some()).count() > 1;
                for d in devs {
                    match (d.drive, &d.problem) {
                        (Some(c), _) => {
                            let how = &d.how;
                            let text = if many {
                                format!("Open {} ({c}:, {how})", d.label)
                            } else {
                                format!("Open {} ({c}:)", d.label)
                            };
                            let item = MenuItem::new(text, true, None);
                            open.push((item.id().clone(), c));
                            let _ = menu.append(&item);
                            if !many {
                                let _ = menu.append(&info(&format!("Connected over {how}")));
                            }
                            if d.slow_usb {
                                let _ = menu.append(&info(SLOW_USB_SHORT));
                            }
                            if d.wifi {
                                let _ = menu.append(&info(SLOW_WIFI_SHORT));
                            }
                        }
                        (None, Some(p)) => {
                            let _ = menu.append(&info(&format!("{}: {p}", d.label)));
                        }
                        (None, None) => {}
                    }
                }
            }
        }
        let _ = menu.append(&PredefinedMenuItem::separator());

        let sub = Submenu::new("Connect over", true);
        let mut link = vec![];
        for (text, l) in [("USB or Wi-Fi", Link::Auto), ("USB only", Link::Usb), ("Wi-Fi only", Link::Wifi)] {
            let item = CheckMenuItem::new(text, true, s.link == l, None);
            link.push((item.id().clone(), l));
            let _ = sub.append(&item);
        }
        let _ = menu.append(&sub);
        let explorer = CheckMenuItem::new("Open in Explorer when connected", true, s.open_explorer, None);
        let startup = CheckMenuItem::new("Start with Windows", true, settings::startup_enabled(), None);
        let edit = MenuItem::new("Edit settings…", true, None);
        let log = MenuItem::new("Show log", true, None);
        let quit = MenuItem::new("Quit docdrop", true, None);
        let _ = menu.append(&explorer);
        let _ = menu.append(&startup);
        let _ = menu.append(&edit);
        let _ = menu.append(&log);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit);
        Menus {
            menu,
            open,
            start_service,
            get_apple,
            link,
            explorer: explorer.id().clone(),
            startup: startup.id().clone(),
            edit: edit.id().clone(),
            log: log.id().clone(),
            quit: quit.id().clone(),
        }
    }
}

fn tooltip(status: &Status) -> String {
    match status {
        Status::Starting => "docdrop: looking for devices".into(),
        Status::NotInstalled => "docdrop needs Apple Devices: click to get it".into(),
        Status::NoService => "docdrop: Apple Devices isn't running".into(),
        Status::Devices(d) if d.is_empty() => "docdrop: no iPad or iPhone connected".into(),
        Status::Devices(d) => {
            let lines: Vec<String> = d
                .iter()
                .map(|d| match (d.drive, &d.problem) {
                    (Some(c), _) if d.slow_usb => format!("{} on {c}: over USB 2 (try a USB 3 cable)", d.label),
                    (Some(c), _) if d.wifi => format!("{} on {c}: over Wi-Fi (slow: plug in USB for big copies)", d.label),
                    (Some(c), _) => format!("{} on {c}: over {}", d.label, d.how),
                    (None, Some(p)) => format!("{}: {p}", d.label),
                    _ => d.label.clone(),
                })
                .collect();
            let t = format!("docdrop\n{}", lines.join("\n"));
            // The notification area cuts tooltips at 127 characters.
            t.chars().take(127).collect()
        }
    }
}

fn mounted(status: &Status) -> Vec<char> {
    match status {
        Status::Devices(d) => d.iter().filter_map(|d| d.drive).collect(),
        _ => vec![],
    }
}

// ---- main ---------------------------------------------------------------------------------------

fn main() {
    let at_startup = std::env::args().any(|a| a == "--startup");
    if !first_instance() {
        return;
    }
    open_log();
    docdrop_mount::set_log(log);
    log("docdrop started");
    if let Err(e) = docdrop_mount::init() {
        log(&format!("{e:#}"));
        message_box(
            "docdrop needs WinFsp, which lets it show the iPad as a drive.\n\n\
             Install it from winfsp.dev (or run: winget install WinFsp.WinFsp), then start docdrop again.",
        );
        return;
    }
    if let Err(e) = run(at_startup) {
        log(&format!("{e:#}"));
        message_box(&format!("docdrop stopped: {e:#}"));
    }
    log("docdrop quit");
}

fn run(at_startup: bool) -> anyhow::Result<()> {
    let mut s = settings::load();
    settings::clear_drive_icons();
    let (stx, srx): (_, Receiver<Status>) = channel();
    let tid = unsafe { GetCurrentThreadId() };
    let wake = move || unsafe {
        PostThreadMessageW(tid, WM_NULL, 0, 0);
    };
    let (cmd, watcher) = watch::spawn(s.clone(), !at_startup, stx, wake);

    let mut status = Status::Starting;
    let mut menus = Menus::build(&status, &s);
    let tray: TrayIcon = TrayIconBuilder::new()
        .with_icon(tray_icon(false))
        .with_tooltip(tooltip(&status))
        .with_menu(Box::new(menus.menu.clone()))
        .with_menu_on_left_click(false)
        .build()?;

    let refresh = |tray: &TrayIcon, status: &Status, s: &Settings| -> Menus {
        let m = Menus::build(status, s);
        tray.set_menu(Some(Box::new(m.menu.clone())));
        let _ = tray.set_tooltip(Some(tooltip(status)));
        let _ = tray.set_icon(Some(tray_icon(!mounted(status).is_empty())));
        m
    };

    if !at_startup && docdrop_core::apple_software() == docdrop_core::AppleSoftware::Missing {
        offer_apple_devices();
    }

    let mut seen = std::fs::metadata(settings::path()).and_then(|m| m.modified()).ok();
    'run: loop {
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 250, QS_ALLINPUT);
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let mut changed = false;
        while let Ok(st) = srx.try_recv() {
            if let Status::Devices(devs) = &st {
                warn_slow_usb(devs);
            }
            status = st;
            changed = true;
        }

        while let Ok(e) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                match mounted(&status).first() {
                    Some(&c) => open_drive(c),
                    None if status == Status::NoService => {
                        let _ = cmd.send(Cmd::StartService);
                    }
                    None if status == Status::NotInstalled => open_store(),
                    None => {}
                }
            }
        }

        while let Ok(e) = MenuEvent::receiver().try_recv() {
            let id = e.id;
            if id == menus.quit {
                break 'run;
            } else if let Some(&(_, c)) = menus.open.iter().find(|(i, _)| *i == id) {
                open_drive(c);
            } else if menus.get_apple.as_ref() == Some(&id) {
                open_store();
            } else if menus.start_service.as_ref() == Some(&id) {
                let _ = cmd.send(Cmd::StartService);
            } else if let Some(&(_, l)) = menus.link.iter().find(|(i, _)| *i == id) {
                s.link = l;
                settings::save(&s);
                let _ = cmd.send(Cmd::Settings(s.clone()));
                changed = true;
            } else if id == menus.explorer {
                s.open_explorer = !s.open_explorer;
                settings::save(&s);
                let _ = cmd.send(Cmd::Settings(s.clone()));
                changed = true;
            } else if id == menus.startup {
                settings::set_startup(!settings::startup_enabled());
                changed = true;
            } else if id == menus.edit {
                let _ = std::process::Command::new("notepad.exe").arg(settings::path()).spawn();
            } else if id == menus.log {
                let _ = std::process::Command::new("notepad.exe").arg(log_path()).spawn();
            }
        }

        // Pick up hand edits to the settings file.
        let mtime = std::fs::metadata(settings::path()).and_then(|m| m.modified()).ok();
        if mtime != seen {
            seen = mtime;
            let disk = settings::load();
            if disk != s {
                log("settings file changed");
                s = disk;
                let _ = cmd.send(Cmd::Settings(s.clone()));
                changed = true;
            }
        }

        if changed {
            menus = refresh(&tray, &status, &s);
        }
    }

    // Unmount before the tray icon goes away.
    let _ = cmd.send(Cmd::Quit);
    let _ = watcher.join();
    drop(tray);
    Ok(())
}
