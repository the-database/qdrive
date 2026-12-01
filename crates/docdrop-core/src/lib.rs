//! docdrop-core: put files into an iOS / iPadOS app's Documents folder (the "File Sharing"
//! folder that Apple Devices shows) from Windows, over USB or Wi-Fi.
//!
//! It talks to Apple's own device service (usbmuxd, 127.0.0.1:27015 on Windows, installed with
//! the Apple Devices app or iTunes): lockdown → house_arrest `VendDocuments` → AFC. Nothing runs on
//! the iPad besides iOS itself, and only apps that set `UIFileSharingEnabled` can be reached.
//!
//! Remote paths in this API are relative to the app's Documents folder, with `/` separators
//! ("Series/Vol 01.cbz"); "" is Documents itself.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use idevice::IdeviceService;
use idevice::afc::AfcClient;
use idevice::afc::opcode::AfcFopenMode;
use idevice::house_arrest::HouseArrestClient;
use idevice::installation_proxy::InstallationProxyClient;
use idevice::provider::UsbmuxdProvider;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub use idevice;

pub mod fd;

const LABEL: &str = "docdrop";
const DOCS: &str = "/Documents";
/// How much a copy sends or fetches at a time (as several packets in flight).
const BURST: usize = 8 * 1024 * 1024;
/// Suffix of the hidden temp name a file is written under before it's renamed into place.
pub const PART_SUFFIX: &str = ".docdrop-part";
/// Windows / macOS clutter that never gets sent.
const JUNK: [&str; 3] = ["thumbs.db", "desktop.ini", ".ds_store"];

// ---------------------------------------------------------------------------------------------
// Apple's device service
// ---------------------------------------------------------------------------------------------

/// The Microsoft Store page of Apple Devices, the free app that brings Apple's USB driver and
/// device service. docdrop can't reach a device without it (or iTunes).
pub const APPLE_DEVICES_STORE: &str = "ms-windows-store://pdp/?productid=9NP83LWLPZ9K";

/// Which of Apple's apps that bring the device service is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleSoftware {
    /// Apple Devices from the Microsoft Store.
    AppleDevices,
    /// iTunes from the Microsoft Store.
    ItunesStore,
    /// iTunes from Apple's own installer (a Windows service, "Apple Mobile Device Service").
    Itunes,
    Missing,
}

/// Store app ids, used to open the app (which starts its device process).
const APPLE_DEVICES_APP: &str = r"shell:AppsFolder\AppleInc.AppleDevices_nzyj5cx40ttqa!App";
const ITUNES_APP: &str = r"shell:AppsFolder\AppleInc.iTunes_nzyj5cx40ttqa!iTunes";

#[cfg(windows)]
pub fn apple_software() -> AppleSoftware {
    use windows_sys::Win32::Storage::Packaging::Appx::GetPackagesByPackageFamily;
    use windows_sys::Win32::System::Services::{CloseServiceHandle, OpenSCManagerW, OpenServiceW};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }
    // Installed for this user: asking for no names reports how many there are.
    let has_package = |family: &str| {
        let f = wide(family);
        let (mut count, mut len) = (0u32, 0u32);
        unsafe {
            GetPackagesByPackageFamily(f.as_ptr(), &mut count, std::ptr::null_mut(), &mut len, std::ptr::null_mut());
        }
        count > 0
    };
    let has_service = |name: &str| unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), 0x0001); // SC_MANAGER_CONNECT
        if scm.is_null() {
            return false;
        }
        let n = wide(name);
        let svc = OpenServiceW(scm, n.as_ptr(), 0x0004); // SERVICE_QUERY_STATUS
        let found = !svc.is_null();
        if found {
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
        found
    };
    // Debug builds only: lets the not-installed path be tested on a PC that has it.
    #[cfg(debug_assertions)]
    if std::env::var_os("DOCDROP_PRETEND_NO_APPLE").is_some() {
        return AppleSoftware::Missing;
    }
    if has_package("AppleInc.AppleDevices_nzyj5cx40ttqa") {
        AppleSoftware::AppleDevices
    } else if has_package("AppleInc.iTunes_nzyj5cx40ttqa") {
        AppleSoftware::ItunesStore
    } else if has_service("Apple Mobile Device Service") {
        AppleSoftware::Itunes
    } else {
        AppleSoftware::Missing
    }
}

#[cfg(not(windows))]
pub fn apple_software() -> AppleSoftware {
    AppleSoftware::Missing
}

/// Returned (as the error) when none of Apple's device software is installed.
#[derive(Debug)]
pub struct NotInstalled;

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Apple Devices isn't installed. docdrop needs it for Apple's USB driver: get it free \
             from the Microsoft Store (search \"Apple Devices\"), then open it once.",
        )
    }
}

impl std::error::Error for NotInstalled {}

async fn mux() -> Result<UsbmuxdConnection> {
    match UsbmuxdConnection::default().await {
        Ok(c) => Ok(c),
        Err(_) if apple_software() == AppleSoftware::Missing => Err(NotInstalled.into()),
        Err(e) => Err(anyhow!(
            "can't reach Apple's device service on 127.0.0.1:{} ({e}). Open Apple Devices once so \
             its device service starts.",
            UsbmuxdAddr::DEFAULT_PORT
        )),
    }
}

/// Whether Apple's device service is answering.
pub async fn service_running() -> bool {
    UsbmuxdConnection::default().await.is_ok()
}

/// Makes sure Apple's device service is answering. If it isn't and `start` is set, opens the
/// Store app that brings it (which starts it) and waits up to 20 s. Returns whether it had to
/// start it. Fails with `NotInstalled` when there's nothing to start.
pub async fn ensure_service(start: bool) -> Result<bool> {
    if service_running().await {
        return Ok(false);
    }
    let app = match apple_software() {
        AppleSoftware::Missing => bail!(NotInstalled),
        AppleSoftware::AppleDevices => APPLE_DEVICES_APP,
        AppleSoftware::ItunesStore => ITUNES_APP,
        // A Windows service that should be running already: nothing to open.
        AppleSoftware::Itunes => {
            mux().await?;
            return Ok(false);
        }
    };
    if !start {
        mux().await?;
    }
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe").arg(app).spawn().context("couldn't open Apple Devices")?;
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if service_running().await {
                return Ok(true);
            }
        }
    }
    let _ = app;
    mux().await?;
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Devices and apps
// ---------------------------------------------------------------------------------------------

/// A device as usbmuxd sees it, with its connections merged.
#[derive(Clone, Debug)]
pub struct DeviceEntry {
    pub udid: String,
    pub usb: bool,
    pub wifi: Option<IpAddr>,
}

pub async fn devices() -> Result<Vec<DeviceEntry>> {
    let raw = mux().await?.get_devices().await?;
    let mut out: Vec<DeviceEntry> = vec![];
    for d in raw {
        let e = match out.iter_mut().position(|e| e.udid == d.udid) {
            Some(i) => &mut out[i],
            None => {
                out.push(DeviceEntry { udid: d.udid.clone(), usb: false, wifi: None });
                out.last_mut().unwrap()
            }
        };
        match d.connection_type {
            Connection::Usb => e.usb = true,
            Connection::Network(ip) => e.wifi = Some(ip),
            Connection::Unknown(_) => {}
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    /// USB when connected by cable, otherwise Wi-Fi.
    #[default]
    Auto,
    Usb,
    Wifi,
}

/// An app that turns on file sharing.
#[derive(Clone, Debug)]
pub struct App {
    pub name: String,
    pub bundle_id: String,
}

/// One device, reached over one connection.
#[derive(Clone, Debug)]
pub struct Device {
    provider: UsbmuxdProvider,
    pub udid: String,
    pub via_wifi: bool,
}

impl Device {
    /// Picks a device: the one with `udid`, or the only one connected.
    pub async fn open(udid: Option<&str>, link: Link) -> Result<Device> {
        let mut devs: Vec<UsbmuxdDevice> = mux().await?.get_devices().await?;
        if let Some(u) = udid {
            devs.retain(|d| d.udid.eq_ignore_ascii_case(u));
        }
        let is_usb = |d: &UsbmuxdDevice| matches!(d.connection_type, Connection::Usb);
        match link {
            Link::Usb => devs.retain(is_usb),
            Link::Wifi => devs.retain(|d| matches!(d.connection_type, Connection::Network(_))),
            Link::Auto => {}
        }
        devs.sort_by_key(|d| !is_usb(d));
        let mut udids: Vec<&str> = devs.iter().map(|d| d.udid.as_str()).collect();
        udids.sort();
        udids.dedup();
        match udids.len() {
            0 => bail!(match link {
                Link::Wifi => "no device found over Wi-Fi. It has to be paired over USB once, with \"Show this iPad when on Wi-Fi\" on in Apple Devices.",
                _ => "no device found. Connect it by USB, unlock it, and tap Trust if asked.",
            }),
            1 => {
                let d = &devs[0];
                Ok(Device {
                    provider: d.to_provider(UsbmuxdAddr::default(), LABEL),
                    udid: d.udid.clone(),
                    via_wifi: !is_usb(d),
                })
            }
            _ => bail!("more than one device connected; pick one: {}", udids.join(", ")),
        }
    }

    /// Installed apps that turn on file sharing, sorted by name.
    pub async fn shared_apps(&self) -> Result<Vec<App>> {
        let mut ip = InstallationProxyClient::connect(&self.provider)
            .await
            .context("couldn't list apps (installation_proxy)")?;
        let apps = ip.get_apps(Some("User"), None).await?;
        let mut out: Vec<App> = apps
            .into_iter()
            .filter_map(|(id, info)| {
                let d = info.as_dictionary()?;
                if !d.get("UIFileSharingEnabled").and_then(|v| v.as_boolean()).unwrap_or(false) {
                    return None;
                }
                let name = ["CFBundleDisplayName", "CFBundleName"]
                    .iter()
                    .find_map(|k| d.get(*k).and_then(|v| v.as_string()))
                    .unwrap_or(&id)
                    .to_string();
                Some(App { name, bundle_id: id })
            })
            .collect();
        out.sort_by_key(|a| a.name.to_lowercase());
        Ok(out)
    }

    /// The name the device was given ("Jo's iPad"), if it says.
    pub async fn name(&self) -> Option<String> {
        let mut ld = idevice::lockdown::LockdownClient::connect(&self.provider).await.ok()?;
        let v = ld.get_value(Some("DeviceName"), None).await.ok()?;
        v.as_string().map(str::to_string)
    }

    /// Opens an app's Documents folder.
    pub async fn documents(&self, bundle_id: &str) -> Result<Docs> {
        let ha = HouseArrestClient::connect(&self.provider)
            .await
            .context("couldn't reach house_arrest")?;
        let afc = ha.vend_documents(bundle_id.to_string()).await.with_context(|| {
            format!("couldn't open {bundle_id}'s Documents. Is it installed, and does it turn on file sharing?")
        })?;
        Ok(Docs { afc, made: BTreeSet::new() })
    }
}

// ---------------------------------------------------------------------------------------------
// An app's Documents folder
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub modified: i64,
}

pub struct Docs {
    afc: AfcClient,
    /// Folders known to exist (made or seen by `mkdir_all`). Forgotten on anything that could
    /// delete or move one.
    made: BTreeSet<String>,
}

/// Checks a Documents-relative path and turns it into an AFC path.
fn abs(rel: &str) -> Result<String> {
    let rel = rel.trim_matches('/');
    if rel.split('/').any(|c| c == ".." || c == ".") {
        bail!("bad path: {rel}");
    }
    Ok(if rel.is_empty() { DOCS.to_string() } else { format!("{DOCS}/{rel}") })
}

pub fn join(dir: &str, name: &str) -> String {
    let dir = dir.trim_matches('/');
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn is_part(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(PART_SUFFIX)
}

/// The AFC path of a Documents-relative path.
pub fn afc_path(rel: &str) -> Result<String> {
    abs(rel)
}

/// The AFC status code behind an error, if it came from the device's file service.
pub fn afc_error(e: &anyhow::Error) -> Option<&idevice::afc::errors::AfcError> {
    e.chain().find_map(|c| match c.downcast_ref::<idevice::IdeviceError>() {
        Some(idevice::IdeviceError::Afc(a)) => Some(a),
        _ => None,
    })
}

impl Docs {
    /// The underlying AFC connection, for callers that need file handles (the mount).
    pub fn raw(&mut self) -> &mut AfcClient {
        self.made.clear();
        &mut self.afc
    }

    /// The device's storage (total, free) in bytes.
    pub async fn space(&mut self) -> Result<(u64, u64)> {
        let i = self.afc.get_device_info().await?;
        Ok((i.total_bytes as u64, i.free_bytes as u64))
    }

    /// What's in a folder, folders first, then by name. Hides docdrop's temp files.
    pub async fn list(&mut self, dir: &str) -> Result<Vec<Entry>> {
        let base = abs(dir)?;
        let names = self.afc.list_dir(base.clone()).await.with_context(|| format!("list {dir:?}"))?;
        let mut out = vec![];
        for name in names {
            if name == "." || name == ".." || is_part(&name) {
                continue;
            }
            let info = self.afc.get_file_info(format!("{base}/{name}")).await?;
            out.push(Entry {
                is_dir: info.st_ifmt == "S_IFDIR",
                size: info.size as u64,
                modified: info.modified.and_utc().timestamp(),
                name,
            });
        }
        out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| natural_cmp(&a.name, &b.name)));
        Ok(out)
    }

    pub async fn stat(&mut self, path: &str) -> Result<Option<Entry>> {
        let p = abs(path)?;
        match self.afc.get_file_info(p).await {
            Ok(info) => Ok(Some(Entry {
                name: path.rsplit('/').next().unwrap_or(path).to_string(),
                is_dir: info.st_ifmt == "S_IFDIR",
                size: info.size as u64,
                modified: info.modified.and_utc().timestamp(),
            })),
            Err(_) => Ok(None),
        }
    }

    /// Every file under `dir`, recursively, as (path relative to `dir`, size).
    pub async fn walk(&mut self, dir: &str) -> Result<Vec<(String, u64)>> {
        let mut out = vec![];
        let mut stack = vec![String::new()];
        while let Some(sub) = stack.pop() {
            for e in self.list(&join(dir, &sub)).await? {
                let rel = join(&sub, &e.name);
                if e.is_dir { stack.push(rel) } else { out.push((rel, e.size)) }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Every folder under `dir`, recursively, as paths relative to Documents, sorted.
    pub async fn dirs(&mut self, dir: &str) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut stack = vec![dir.trim_matches('/').to_string()];
        while let Some(d) = stack.pop() {
            for e in self.list(&d).await? {
                if e.is_dir {
                    let p = join(&d, &e.name);
                    out.push(p.clone());
                    stack.push(p);
                }
            }
        }
        out.sort_by_key(|s| s.to_lowercase());
        Ok(out)
    }

    /// Creates a folder and any missing parents. Fine if it already exists.
    pub async fn mkdir_all(&mut self, dir: &str) -> Result<()> {
        let dir = dir.trim_matches('/');
        // Copying a folder asks for the same parents over and over.
        if dir.is_empty() || self.made.contains(dir) {
            return Ok(());
        }
        let mut cur = String::new();
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            cur = join(&cur, part);
            if self.made.contains(&cur) {
                continue;
            }
            match self.stat(&cur).await? {
                Some(e) if e.is_dir => {}
                Some(_) => bail!("{cur} is a file, not a folder"),
                None => self.afc.mk_dir(abs(&cur)?).await.with_context(|| format!("create folder {cur}"))?,
            }
            self.made.insert(cur.clone());
        }
        Ok(())
    }

    /// Deletes a file, or a folder with everything in it.
    pub async fn remove(&mut self, path: &str) -> Result<()> {
        self.made.clear();
        if path.trim_matches('/').is_empty() {
            bail!("refusing to delete the whole Documents folder");
        }
        if self.stat(path).await?.is_none() {
            bail!("{path} doesn't exist");
        }
        self.afc.remove_all(abs(path)?).await.with_context(|| format!("delete {path}"))?;
        Ok(())
    }

    /// Renames or moves a file or folder. Fails if `to` already exists.
    /// Sets a file's modified time (Unix seconds).
    pub async fn set_modified(&mut self, path: &str, unix: i64) -> Result<()> {
        let ns = (unix.max(0) as u64).saturating_mul(1_000_000_000);
        self.afc.set_file_time(abs(path)?, ns).await?;
        Ok(())
    }

    pub async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.made.clear();
        if self.stat(from).await?.is_none() {
            bail!("{from} doesn't exist");
        }
        if self.stat(to).await?.is_some() {
            bail!("{to} already exists");
        }
        if let Some((parent, _)) = to.trim_matches('/').rsplit_once('/') {
            self.mkdir_all(parent).await?;
        }
        self.afc.rename(abs(from)?, abs(to)?).await.with_context(|| format!("move {from} → {to}"))?;
        Ok(())
    }

    /// Copies one local file to `remote`, writing a hidden temp file and renaming it into place
    /// so a reader never picks up half a file. Calls `on_bytes(n)` as data goes out. Creates
    /// missing folders. Replaces an existing file.
    pub async fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let remote = remote.trim_matches('/');
        let (dir, name) = remote.rsplit_once('/').unwrap_or(("", remote));
        if !dir.is_empty() {
            self.mkdir_all(dir).await?;
        }
        let part = join(dir, &format!(".{name}{PART_SUFFIX}"));

        let mut src = tokio::fs::File::open(local).await.with_context(|| local.display().to_string())?;
        let f = fd::open(&mut self.afc, &abs(&part)?, AfcFopenMode::WrOnly).await.with_context(|| format!("create {part}"))?;
        let mut buf = vec![0u8; BURST];
        let res: Result<bool> = async {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                // Fill the buffer, so each burst to the device is as big as it can be.
                let mut n = 0;
                while n < buf.len() {
                    let got = src.read(&mut buf[n..]).await?;
                    if got == 0 {
                        break;
                    }
                    n += got;
                }
                if n == 0 {
                    return Ok(true);
                }
                fd::write_burst(&mut self.afc, f, &buf[..n]).await?;
                on_bytes(n as u64);
            }
        }
        .await;
        let closed = fd::close(&mut self.afc, f).await;
        let finished = res?;
        closed?;
        if !finished {
            self.afc.remove(abs(&part)?).await.ok();
            bail!(Cancelled);
        }
        // A move replaces a file already there; a folder in the way has to go first.
        if self.afc.rename(abs(&part)?, abs(remote)?).await.is_err() {
            self.made.clear();
            self.afc.remove_all(abs(remote)?).await.with_context(|| format!("replace {remote}"))?;
            self.afc.rename(abs(&part)?, abs(remote)?).await.with_context(|| format!("finish {remote}"))?;
        }
        // Keep the file's date, as copying in Explorer does.
        if let Ok(t) = std::fs::metadata(local).and_then(|m| m.modified()) {
            if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                self.set_modified(remote, d.as_secs() as i64).await.ok();
            }
        }
        Ok(())
    }

    /// Copies one file from the device to `local`, through a temp file beside it that's renamed
    /// into place when complete. Replaces an existing file.
    pub async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        if let Some(parent) = local.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| parent.display().to_string())?;
        }
        let name = local.file_name().ok_or_else(|| anyhow!("bad target {}", local.display()))?;
        let part = local.with_file_name(format!(".{}{PART_SUFFIX}", name.to_string_lossy()));
        let f = fd::open(&mut self.afc, &abs(remote)?, AfcFopenMode::RdOnly).await.with_context(|| format!("open {remote}"))?;
        let mut dst = tokio::fs::File::create(&part).await.with_context(|| part.display().to_string())?;
        let res: Result<bool> = async {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                let data = fd::read_burst(&mut self.afc, f, BURST).await?;
                if !data.is_empty() {
                    dst.write_all(&data).await?;
                    on_bytes(data.len() as u64);
                }
                if data.len() < BURST {
                    return Ok(true);
                }
            }
        }
        .await;
        let closed = fd::close(&mut self.afc, f).await.map_err(anyhow::Error::from);
        dst.flush().await.ok();
        drop(dst);
        let finished = match (res, closed) {
            (Ok(f), Ok(())) => f,
            (Err(e), _) | (_, Err(e)) => {
                tokio::fs::remove_file(&part).await.ok();
                return Err(e);
            }
        };
        if !finished {
            tokio::fs::remove_file(&part).await.ok();
            bail!(Cancelled);
        }
        tokio::fs::rename(&part, local).await.with_context(|| local.display().to_string())?;
        Ok(())
    }

    /// Deletes temp files left by an interrupted copy, anywhere under `dir`.
    pub async fn clean_parts(&mut self, dir: &str) -> Result<usize> {
        let mut n = 0;
        let mut stack = vec![dir.trim_matches('/').to_string()];
        while let Some(d) = stack.pop() {
            let base = abs(&d)?;
            for name in self.afc.list_dir(base.clone()).await? {
                if name == "." || name == ".." {
                    continue;
                }
                let p = join(&d, &name);
                if is_part(&name) {
                    self.afc.remove(abs(&p)?).await.ok();
                    n += 1;
                } else if self.afc.get_file_info(format!("{base}/{name}")).await?.st_ifmt == "S_IFDIR" {
                    stack.push(p);
                }
            }
        }
        Ok(n)
    }
}

/// Returned (as the error) when a copy is cancelled.
#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}
impl std::error::Error for Cancelled {}

// ---------------------------------------------------------------------------------------------
// Planning and running copies
// ---------------------------------------------------------------------------------------------

/// One file to copy.
#[derive(Clone, Debug)]
pub struct Job {
    pub local: PathBuf,
    /// Documents-relative destination.
    pub remote: String,
    pub size: u64,
}

/// Whether a file name from the device is safe to use as a name on Windows.
///
/// Names on the device come from whatever app owns the folder, and iOS allows characters Windows
/// treats as path syntax: a file named `..\..\Startup\x.bat` must never become a path on the
/// PC. Rejects separators and the other characters Windows reserves, control characters, `.` and
/// `..`, names ending in a dot or space (Windows drops those, so they'd name a different file),
/// and device names like `CON` or `NUL.txt`.
pub fn windows_safe_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.ends_with(['.', ' ']) {
        return false;
    }
    if name.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c)) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().count() == 4
            && matches!(stem.chars().nth(3), Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')));
    !reserved
}

/// A device file name for printing: control characters (which could rewrite the terminal) shown
/// as `?`.
pub fn printable(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// Windows / macOS clutter (Thumbs.db, desktop.ini, .DS_Store) that never goes to the device.
pub fn is_junk(name: &str) -> bool {
    JUNK.contains(&name.to_lowercase().as_str())
}

/// Every file under a local folder as (path relative to it with `/`, full path, size).
fn local_files(root: &Path) -> Result<Vec<(String, PathBuf, u64)>> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).with_context(|| dir.display().to_string())? {
            let e = e?;
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let ft = e.file_type()?;
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() && !is_junk(&name) && !is_part(&name) {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, p.clone(), e.metadata()?.len()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Copy jobs for files and folders dropped into `dest`. A folder keeps its own name:
/// `C:\Manga\Series` into "" → "Series/…".
pub fn plan_send(paths: &[PathBuf], dest: &str) -> Result<Vec<Job>> {
    let mut jobs = vec![];
    for p in paths {
        let meta = std::fs::metadata(p).with_context(|| p.display().to_string())?;
        let name = p
            .file_name()
            .ok_or_else(|| anyhow!("{} has no name", p.display()))?
            .to_string_lossy()
            .into_owned();
        if meta.is_dir() {
            for (rel, local, size) in local_files(p)? {
                jobs.push(Job { local, remote: join(dest, &join(&name, &rel)), size });
            }
        } else if !is_junk(&name) {
            jobs.push(Job { local: p.clone(), remote: join(dest, &name), size: meta.len() });
        }
    }
    Ok(jobs)
}

/// Which way a job copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    ToDevice,
    ToPc,
}

/// Copy jobs for device paths (files or folders) saved into a local folder. A folder keeps its
/// name: "Series" into `D:\Out` → `D:\Out\Series\…`.
/// What to download, and the device files left out because their names aren't safe on Windows
/// (see `windows_safe_name`).
pub async fn plan_download(docs: &mut Docs, paths: &[String], dest: &Path) -> Result<(Vec<Job>, Vec<String>)> {
    let (mut jobs, mut unsafe_names) = (vec![], vec![]);
    for p in paths {
        let p = p.trim_matches('/');
        let name = p.rsplit('/').next().unwrap_or(p);
        let Some(e) = docs.stat(p).await? else { bail!("{p} doesn't exist") };
        if !windows_safe_name(name) {
            unsafe_names.push(p.to_string());
            continue;
        }
        if e.is_dir {
            for (rel, size) in docs.walk(p).await? {
                if !rel.split('/').all(windows_safe_name) {
                    unsafe_names.push(join(p, &rel));
                    continue;
                }
                let mut local = dest.join(name);
                for part in rel.split('/') {
                    local.push(part);
                }
                jobs.push(Job { local, remote: join(p, &rel), size });
            }
        } else {
            jobs.push(Job { local: dest.join(name), remote: p.to_string(), size: e.size });
        }
    }
    // Belt and braces: every target must still be inside `dest`.
    for j in &jobs {
        if !j.local.starts_with(dest) || j.local.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("refusing to write {} outside {}", j.local.display(), dest.display());
        }
    }
    Ok((jobs, unsafe_names))
}

/// Runs download jobs in order (always replacing). Stops at the first error or on cancel.
pub async fn run_downloads(
    docs: &mut Docs,
    jobs: &[Job],
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Summary> {
    let total: u64 = jobs.iter().map(|j| j.size).sum();
    let start = Instant::now();
    let mut s = Summary::default();
    let count = jobs.len();
    for (index, job) in jobs.iter().enumerate() {
        on_event(Event::File { index, count, remote: job.remote.clone(), size: job.size });
        let mut last = Instant::now();
        let mut file_done = 0u64;
        let base = s.bytes;
        docs.download(&job.remote, &job.local, cancel, &mut |n| {
            file_done += n;
            if last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                on_event(Event::Bytes { done: base + file_done, total, sent: base + file_done });
            }
        })
        .await?;
        s.bytes += job.size;
        s.sent += 1;
        on_event(Event::Bytes { done: s.bytes, total, sent: s.bytes });
        on_event(Event::Finished { index, count, remote: job.remote.clone() });
    }
    s.elapsed = start.elapsed();
    Ok(s)
}

/// Compares names the way Explorer does: digit runs by value, so "Vol 2" < "Vol 10".
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Equal,
            (None, _) => return Less,
            (_, None) => return Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(&c) = it.peek().filter(|c| c.is_ascii_digit()) {
                        s.push(c);
                        it.next();
                    }
                    s
                };
                let (m, n) = (take(&mut x), take(&mut y));
                let (mt, nt) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
                let o = mt.len().cmp(&nt.len()).then_with(|| mt.cmp(nt)).then_with(|| m.len().cmp(&n.len()));
                if o != Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}

/// What a sync would do.
#[derive(Clone, Debug, Default)]
pub struct SyncPlan {
    /// New files, and files whose size differs.
    pub upload: Vec<Job>,
    /// Files already on the device at the same size.
    pub unchanged: usize,
    /// On the device but not in the local folder: whole folders (ending in `/`) and files.
    /// Only deleted when the caller asks for it.
    pub extra: Vec<String>,
}

/// Mirrors the *contents* of `local_root` into `dest`: `D:\Manga\Series\Vol 1.cbz` with
/// dest "" → "Series/Vol 1.cbz".
pub async fn plan_sync(docs: &mut Docs, local_root: &Path, dest: &str) -> Result<SyncPlan> {
    if !local_root.is_dir() {
        bail!("{} isn't a folder", local_root.display());
    }
    let local = local_files(local_root)?;
    let remote: BTreeMap<String, u64> = match docs.stat(dest).await? {
        Some(e) if e.is_dir => docs.walk(dest).await?.into_iter().collect(),
        Some(_) => bail!("{dest} is a file, not a folder"),
        None => BTreeMap::new(),
    };

    let mut plan = SyncPlan::default();
    let mut local_dirs: BTreeSet<String> = BTreeSet::new();
    let mut local_set: BTreeSet<&str> = BTreeSet::new();
    for (rel, path, size) in &local {
        local_set.insert(rel);
        let mut d = rel.as_str();
        while let Some((parent, _)) = d.rsplit_once('/') {
            local_dirs.insert(parent.to_string());
            d = parent;
        }
        if remote.get(rel) == Some(size) {
            plan.unchanged += 1;
        } else {
            plan.upload.push(Job { local: path.clone(), remote: join(dest, rel), size: *size });
        }
    }

    // Extras: report a folder once when the whole folder is gone locally, else single files.
    let mut gone_dirs: BTreeSet<String> = BTreeSet::new();
    for rel in remote.keys() {
        if local_set.contains(rel.as_str()) {
            continue;
        }
        // The topmost ancestor folder that doesn't exist locally, if any.
        let mut top: Option<String> = None;
        let mut acc = String::new();
        for part in rel.split('/').collect::<Vec<_>>().split_last().map(|(_, dirs)| dirs.to_vec()).unwrap_or_default() {
            acc = join(&acc, part);
            if !local_dirs.contains(&acc) {
                top = Some(acc.clone());
                break;
            }
        }
        match top {
            Some(d) => {
                if gone_dirs.insert(d.clone()) {
                    plan.extra.push(format!("{}/", join(dest, &d)));
                }
            }
            None => plan.extra.push(join(dest, rel)),
        }
    }
    Ok(plan)
}

/// Progress of a batch of copies.
#[derive(Clone, Debug)]
pub enum Event {
    /// Starting file `index` (0-based) of `count`.
    File { index: usize, count: usize, remote: String, size: u64 },
    /// Skipped because the device already has it at the same size.
    Skipped { index: usize, count: usize, remote: String },
    /// Bytes: done (including skipped files) of total, and bytes actually sent.
    Bytes { done: u64, total: u64, sent: u64 },
    Finished { index: usize, count: usize, remote: String },
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub sent: usize,
    pub skipped: usize,
    pub bytes: u64,
    pub elapsed: Duration,
}

impl Summary {
    pub fn rate(&self) -> u64 {
        (self.bytes as f64 / self.elapsed.as_secs_f64().max(0.001)) as u64
    }
}

/// Runs copy jobs in order. Without `overwrite`, a file already on the device at the same size
/// is skipped. Stops at the first error, or with `Cancelled` when `cancel` is set.
pub async fn run_jobs(
    docs: &mut Docs,
    jobs: &[Job],
    overwrite: bool,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Summary> {
    let total: u64 = jobs.iter().map(|j| j.size).sum();
    let start = Instant::now();
    let mut s = Summary::default();
    let mut done = 0u64;
    let count = jobs.len();
    for (index, job) in jobs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            bail!(Cancelled);
        }
        if !overwrite {
            if let Some(e) = docs.stat(&job.remote).await? {
                if !e.is_dir && e.size == job.size {
                    done += job.size;
                    s.skipped += 1;
                    on_event(Event::Skipped { index, count, remote: job.remote.clone() });
                    on_event(Event::Bytes { done, total, sent: s.bytes });
                    continue;
                }
            }
        }
        on_event(Event::File { index, count, remote: job.remote.clone(), size: job.size });
        let mut last = Instant::now();
        let mut file_done = 0u64;
        let base_done = done;
        let base_sent = s.bytes;
        docs.upload(&job.local, &job.remote, cancel, &mut |n| {
            file_done += n;
            if last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                on_event(Event::Bytes { done: base_done + file_done, total, sent: base_sent + file_done });
            }
        })
        .await?;
        done += job.size;
        s.bytes += job.size;
        s.sent += 1;
        on_event(Event::Bytes { done, total, sent: s.bytes });
        on_event(Event::Finished { index, count, remote: job.remote.clone() });
    }
    s.elapsed = start.elapsed();
    Ok(s)
}

pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < U.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[u]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_safe_names() {
        for ok in ["Vol 01.cbz", "この音とまれ！ 15.zip", ".hidden", "a.b.c", "COM10.txt", "CONSOLE", "nul-ish.txt", "LPTX"] {
            assert!(windows_safe_name(ok), "{ok:?} should be allowed");
        }
        for bad in [
            "", ".", "..", r"..\x", r"a\b", "a/b", "C:x", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b",
            "trailing.", "trailing ", "esc\u{1b}[2J", "tab\tname", "CON", "con.txt", "NUL", "Aux.cbz",
            "COM1", "lpt9.zip", "COM\u{b9}", "CONIN$", "PRN .txt",
        ] {
            assert!(!windows_safe_name(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn printable_hides_control_characters() {
        assert_eq!(printable("a\u{1b}[31mred\u{7}"), "a?[31mred?");
        assert_eq!(printable("ok.cbz"), "ok.cbz");
    }
}
