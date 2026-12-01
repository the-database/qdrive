//! docdrop-mount: an iPad or iPhone as a drive letter in Explorer, through WinFsp.
//! The drive's root has a folder per app that turns on file sharing (like "On My iPad" in the
//! Files app); each is that app's Documents folder. Every Windows file operation maps onto the
//! device's AFC file service (the same thing `ifuse` does on Linux).
//!
//! `mount` with an app mounts just that app's Documents at the root instead.
//!
//! A file created from Windows is written under a hidden temp name and renamed into place when
//! its last handle closes, so the app never sees a half-copied file. Windows clutter (Thumbs.db,
//! desktop.ini) is accepted and thrown away, and modified times set from Windows are kept.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
pub use docdrop_core::{Device, Link};
use docdrop_core::fd::{self, Fd};
use docdrop_core::idevice::afc::AfcClient;
use docdrop_core::idevice::afc::errors::AfcError;
use docdrop_core::idevice::afc::opcode::AfcFopenMode;
use docdrop_core::{self as core, Docs, Entry, PART_SUFFIX, join};
use winfsp_wrs::*;

const CACHE_TTL: Duration = Duration::from_secs(1);
/// How long the list of apps at the root is reused before asking the device again.
const APPS_TTL: Duration = Duration::from_secs(30);
/// Reads fetch at least this much, so apps reading in small pieces don't pay a device round
/// trip per piece.
const READ_AHEAD: usize = 2 * 1024 * 1024;
/// A device operation taking longer than this counts as a lost connection (a Wi-Fi link that
/// went away can otherwise hang Explorer).
const OP_TIMEOUT: Duration = Duration::from_secs(30);
const SDDL: &str = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)";

static LOG: std::sync::OnceLock<Box<dyn Fn(&str) + Send + Sync>> = std::sync::OnceLock::new();

/// Sends the mount's own messages (lost connections and the like) somewhere other than stderr.
pub fn set_log(f: impl Fn(&str) + Send + Sync + 'static) {
    let _ = LOG.set(Box::new(f));
}

/// Logs each open, create, cleanup and close when DOCDROP_DEBUG is set.
fn debug(msg: impl FnOnce() -> String) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("DOCDROP_DEBUG").is_some()) {
        log(&msg());
    }
}

pub fn log(msg: &str) {
    match LOG.get() {
        Some(f) => f(msg),
        None => eprintln!("{msg}"),
    }
}

/// Loads WinFsp. Call once before `mount`.
pub fn init() -> Result<()> {
    winfsp_wrs::init().map_err(|e| anyhow!("{e}. WinFsp isn't installed: winget install WinFsp.WinFsp"))
}

/// Drive letters in use right now.
pub fn used_drives() -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
    }
    unsafe { GetLogicalDrives() }
}

/// `want` if it's free, else the first free letter counting down from Z.
pub fn free_drive(want: Option<char>) -> Option<char> {
    let used = used_drives();
    let free = |c: char| used & (1 << (c as u8 - b'A')) == 0;
    match want.map(|c| c.to_ascii_uppercase()) {
        Some(c @ 'D'..='Z') if free(c) => Some(c),
        _ => ('D'..='Z').rev().find(|&c| free(c)),
    }
}

/// A device mounted as a drive. Dropping it unmounts.
pub struct Mount {
    fs: Option<FileSystem>,
    pub drive: char,
    /// The device's name, or the app's with a single app.
    pub label: String,
    pub udid: String,
    pub via_wifi: bool,
}

impl Mount {
    pub fn stop(mut self) {
        if let Some(fs) = self.fs.take() {
            fs.stop();
        }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.take() {
            fs.stop();
        }
    }
}

/// Mounts `device` at `drive` (or the next free letter): a folder per app that turns on file
/// sharing, or just `app`'s Documents (name or bundle id) at the root.
pub fn mount(device: Device, app: Option<&str>, drive: Option<char>) -> Result<Mount> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let (single, label, apps) = rt.block_on(async {
        let apps = device.shared_apps().await?;
        let (single, label) = match app {
            Some(w) => {
                let a = apps
                    .iter()
                    .find(|a| a.bundle_id.eq_ignore_ascii_case(w) || a.name.eq_ignore_ascii_case(w))
                    .with_context(|| format!("no app {w:?} with file sharing on the device"))?;
                // Check it opens before mounting.
                device.documents(&a.bundle_id).await?;
                (Some(a.bundle_id.clone()), a.name.clone())
            }
            None => (None, device.name().await.unwrap_or_else(|| "iPad".into())),
        };
        anyhow::Ok((single, label, app_dirs(&apps)))
    })?;

    let letter = match drive {
        Some(d) => {
            let d = d.to_ascii_uppercase();
            if free_drive(Some(d)) != Some(d) {
                bail!("drive {d}: is already in use");
            }
            d
        }
        None => free_drive(None).context("no free drive letter")?,
    };
    let label: String = label.chars().take(32).collect();
    let (udid, via_wifi) = (device.udid.clone(), device.via_wifi);
    let fs = Fs {
        rt,
        sd: SecurityDescriptor::from_wstr(&U16CString::from_str(SDDL).unwrap()).map_err(|e| anyhow!(e))?,
        label: label.clone(),
        device,
        single,
        started: now_unix(),
        state: Mutex::new(State {
            apps,
            apps_at: Instant::now(),
            pending: HashMap::new(),
            stats: HashMap::new(),
            dirs: HashMap::new(),
            space: None,
        }),
        conns: Mutex::new(HashMap::new()),
    };

    let mut vp = VolumeParams::default();
    vp.set_sector_size(4096)
        .set_sectors_per_allocation_unit(1)
        .set_max_component_length(255)
        .set_volume_creation_time(filetime_now())
        .set_volume_serial_number(0x0D0C_D50E)
        .set_file_info_timeout(1000)
        .set_case_sensitive_search(true)
        .set_case_preserved_names(true)
        .set_unicode_on_disk(true)
        .set_persistent_acls(true)
        // Cleanup for every handle, not just ones that changed the file: a new file moves into
        // place when its last handle goes, including ones opened only to set its time.
        .set_post_cleanup_when_modified_only(false);
    let _ = vp.set_file_system_name(&U16CString::from_str("docdrop").unwrap());
    let params = Params { volume_params: vp, ..Default::default() };

    let mountpoint = U16CString::from_str(format!("{letter}:")).unwrap();
    let fs = FileSystem::start(params, Some(&mountpoint), fs)
        .map_err(|s| anyhow!("couldn't mount at {letter}: (NTSTATUS {s:#x})"))?;
    Ok(Mount { fs: Some(fs), drive: letter, label, udid, via_wifi })
}

/// A file created through the mount, still being written under its temp name.
struct Pending {
    part: String,
    refs: usize,
    /// Modified time Windows set on it, applied again once it's in place.
    mtime: Option<i64>,
}

/// A folder at the drive's root: one app's Documents.
struct AppDir {
    folder: String,
    bundle: String,
}

/// Folder names for apps: their display names, made safe for Windows, and unique.
fn app_dirs(apps: &[core::App]) -> Vec<AppDir> {
    let mut out: Vec<AppDir> = vec![];
    for a in apps {
        let clean: String =
            a.name.chars().map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '_' } else { c }).collect();
        let mut folder = clean.trim().trim_end_matches('.').to_string();
        if folder.is_empty() {
            folder = a.bundle_id.clone();
        }
        if out.iter().any(|d| d.folder.eq_ignore_ascii_case(&folder)) {
            folder = format!("{folder} ({})", a.bundle_id);
        }
        out.push(AppDir { folder, bundle: a.bundle_id.clone() });
    }
    out
}

fn afc_err(e: AfcError) -> anyhow::Error {
    anyhow::Error::from(docdrop_core::idevice::IdeviceError::Afc(e))
}

// ---- connections ------------------------------------------------------------------------------

/// One connection to an app's Documents. A connection that fails (anything but a plain file
/// error) is dropped and reopened on next use, and its epoch goes up so files opened on the old
/// one get opened again.
#[derive(Default)]
struct Lane {
    docs: tokio::sync::Mutex<Option<Docs>>,
    epoch: AtomicU64,
}

/// Each app gets two connections: one for browsing (listing, renaming, deleting) and one for file
/// contents, so a big copy doesn't hold up Explorer browsing the device.
#[derive(Default)]
struct AppConns {
    meta: Lane,
    data: Lane,
}

#[derive(Clone, Copy)]
enum Use {
    Meta,
    Data,
}

/// Caches and bookkeeping. Only ever locked briefly, never across a device call.
struct State {
    apps: Vec<AppDir>,
    apps_at: Instant,
    /// Real path → temp file it's being written to.
    pending: HashMap<String, Pending>,
    stats: HashMap<String, (Instant, Option<Entry>)>,
    dirs: HashMap<String, (Instant, Vec<Entry>)>,
    space: Option<(Instant, (u64, u64))>,
}

impl State {
    /// The device path that holds `path`'s data: its temp file while it's being written.
    fn backing(&self, path: &str) -> String {
        self.pending.get(path).map(|p| p.part.clone()).unwrap_or_else(|| path.to_string())
    }

    fn forget(&mut self, path: &str) {
        self.stats.remove(path);
        self.dirs.remove(path);
        self.dirs.remove(parent(path));
    }
}

struct Fs {
    rt: tokio::runtime::Runtime,
    sd: SecurityDescriptor,
    label: String,
    device: Device,
    /// Set when one app's Documents is mounted at the root (`--app`).
    single: Option<String>,
    /// Shown as the time of the root and app folders.
    started: i64,
    state: Mutex<State>,
    conns: Mutex<HashMap<String, Arc<AppConns>>>,
}

/// An open file or folder.
struct Handle {
    path: Mutex<String>,
    is_dir: bool,
    /// Windows clutter (Thumbs.db and the like): accepted and thrown away, never sent.
    junk: bool,
    st: Mutex<HState>,
}

#[derive(Default)]
struct HState {
    /// Open on the app's data connection.
    fd: Option<Fd>,
    fd_write: bool,
    /// The data connection's epoch `fd` belongs to.
    epoch: u64,
    size: u64,
    mtime: i64,
    /// Opened on a file that's still being written (counts in `Pending::refs`).
    pending: bool,
    /// Where the device-side file position is (to skip seeks), if known.
    pos: Option<u64>,
    /// Read-ahead: data starting at this offset.
    rcache: Option<(u64, Vec<u8>)>,
}

fn parent(p: &str) -> &str {
    p.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

fn base(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// "\Series A\v01.cbz" → "Series A/v01.cbz".
fn rel(name: &U16CStr) -> String {
    name.to_string_lossy().replace('\\', "/").trim_matches('/').to_string()
}

const UNIX_TO_FILETIME: u64 = 11_644_473_600;

fn filetime(unix: i64) -> u64 {
    ((unix.max(0) as u64) + UNIX_TO_FILETIME) * 10_000_000
}

/// A Windows time to Unix seconds; `None` for 0 and -1, which mean "leave it alone".
fn from_filetime(ft: u64) -> Option<i64> {
    (ft != 0 && ft != u64::MAX).then(|| (ft / 10_000_000) as i64 - UNIX_TO_FILETIME as i64)
}

fn info(is_dir: bool, size: u64, mtime: i64) -> FileInfo {
    let mut fi = FileInfo::default();
    fi.set_file_attributes(if is_dir { FileAttributes::DIRECTORY } else { FileAttributes::ARCHIVE })
        .set_file_size(if is_dir { 0 } else { size })
        .set_allocation_size(if is_dir { 0 } else { size.div_ceil(4096) * 4096 })
        .set_time(filetime(mtime));
    fi
}

fn now_unix() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Fs {
    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Which app a drive path belongs to, and the path inside its Documents.
    /// "yosh/Manga/v01.cbz" → (dev.thedatabase.yosh, "Manga/v01.cbz").
    fn route(&self, path: &str) -> Option<(String, String)> {
        if let Some(b) = &self.single {
            return Some((b.clone(), path.to_string()));
        }
        let (app, rest) = path.split_once('/').unwrap_or((path, ""));
        let st = self.st();
        let d = st.apps.iter().find(|d| d.folder == app)?;
        Some((d.bundle.clone(), rest.to_string()))
    }

    /// The root, or an app's folder at the root: they can't be renamed or deleted, and nothing
    /// can be created beside the app folders.
    fn fixed(&self, path: &str) -> bool {
        path.is_empty() || (self.single.is_none() && !path.contains('/'))
    }

    /// Runs `f` on the connection (browsing or data) for the app `path` is in, connecting first
    /// if needed. `f` gets the path inside the app's Documents and the connection's epoch.
    async fn on<R>(&self, lane: Use, path: &str, f: impl AsyncFnOnce(&mut Docs, &str, u64) -> Result<R>) -> Result<R> {
        let (bundle, rest) = self.route(path).ok_or_else(|| afc_err(AfcError::ObjectNotFound))?;
        let conns = self.conns.lock().unwrap().entry(bundle.clone()).or_default().clone();
        let lane = match lane {
            Use::Meta => &conns.meta,
            Use::Data => &conns.data,
        };
        let mut g = lane.docs.lock().await;
        let epoch = lane.epoch.load(Ordering::SeqCst);
        let r = tokio::time::timeout(OP_TIMEOUT, async {
            if g.is_none() {
                *g = Some(self.device.documents(&bundle).await?);
            }
            f(g.as_mut().unwrap(), &rest, epoch).await
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("the device stopped answering")));
        if let Err(e) = &r {
            if core::afc_error(e).is_none() {
                // The connection is in an unknown state: start over on the next call.
                *g = None;
                lane.epoch.fetch_add(1, Ordering::SeqCst);
            }
        }
        r
    }

    /// Runs one operation to completion; errors become the NTSTATUS Windows expects.
    fn op<R>(&self, f: impl Future<Output = Result<R>>) -> Result<R, NTSTATUS> {
        self.rt.block_on(f).map_err(|e| self.status(e))
    }

    fn status(&self, e: anyhow::Error) -> NTSTATUS {
        match core::afc_error(&e) {
            Some(AfcError::ObjectNotFound) => STATUS_OBJECT_NAME_NOT_FOUND,
            Some(AfcError::ObjectExists) => STATUS_OBJECT_NAME_COLLISION,
            Some(AfcError::DirNotEmpty) => STATUS_DIRECTORY_NOT_EMPTY,
            Some(AfcError::PermDenied) => STATUS_ACCESS_DENIED,
            Some(AfcError::NoSpaceLeft) => STATUS_DISK_FULL,
            Some(AfcError::ObjectIsDir) => STATUS_FILE_IS_A_DIRECTORY,
            Some(_) => STATUS_IO_DEVICE_ERROR,
            None => {
                log(&format!("device error: {e:#}"));
                let mut st = self.st();
                st.stats.clear();
                st.dirs.clear();
                STATUS_DEVICE_NOT_CONNECTED
            }
        }
    }

    fn folder(&self, name: &str) -> Entry {
        Entry { name: name.to_string(), is_dir: true, size: 0, modified: self.started }
    }

    async fn refresh_apps(&self) -> Result<()> {
        let stale = self.single.is_none() && self.st().apps_at.elapsed() >= APPS_TTL;
        if stale {
            let apps = app_dirs(&self.device.shared_apps().await?);
            let mut st = self.st();
            st.apps = apps;
            st.apps_at = Instant::now();
        }
        Ok(())
    }

    async fn stat(&self, path: &str) -> Result<Option<Entry>> {
        if let Some((t, e)) = self.st().stats.get(path) {
            if t.elapsed() < CACHE_TTL {
                return Ok(e.clone());
            }
        }
        if self.fixed(path) && self.single.is_none() {
            // The root and the app folders are made up here; no need to reach the device.
            let known = path.is_empty() || self.st().apps.iter().any(|d| d.folder == path);
            return Ok(known.then(|| self.folder(base(path))));
        }
        let backing = self.st().backing(path);
        let mut e = self.on(Use::Meta, &backing, async |d, r, _| d.stat(r).await).await?;
        if let Some(e) = &mut e {
            e.name = base(path).to_string();
        }
        self.st().stats.insert(path.to_string(), (Instant::now(), e.clone()));
        Ok(e)
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        if let Some((t, v)) = self.st().dirs.get(dir) {
            if t.elapsed() < CACHE_TTL {
                return Ok(v.clone());
            }
        }
        let v = if dir.is_empty() && self.single.is_none() {
            self.refresh_apps().await?;
            self.st().apps.iter().map(|d| self.folder(&d.folder)).collect()
        } else {
            let mut v = self.on(Use::Meta, dir, async |d, r, _| d.list(r).await).await?;
            // Files being written show under their real names.
            let pend: Vec<(String, String)> = self
                .st()
                .pending
                .iter()
                .filter(|(p, _)| parent(p) == dir)
                .map(|(p, x)| (p.clone(), x.part.clone()))
                .collect();
            for (real, part) in pend {
                let name = base(&real).to_string();
                if !v.iter().any(|e| e.name == name) {
                    if let Some(mut e) = self.on(Use::Meta, &part, async |d, r, _| d.stat(r).await).await? {
                        e.name = name;
                        v.push(e);
                    }
                }
            }
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        let mut st = self.st();
        for e in &v {
            st.stats.insert(join(dir, &e.name), (Instant::now(), Some(e.clone())));
        }
        st.dirs.insert(dir.to_string(), (Instant::now(), v.clone()));
        Ok(v)
    }

    /// Runs `f` with the handle's file open on its app's data connection, opening it (or
    /// reopening it for writing) first if needed. `f` gets where the device-side position is, if
    /// known, and returns where it left it.
    async fn with_fd<R>(
        &self,
        h: &Handle,
        write: bool,
        f: impl AsyncFnOnce(&mut AfcClient, Fd, Option<u64>) -> Result<(R, Option<u64>)>,
    ) -> Result<R> {
        let path = h.path.lock().unwrap().clone();
        let backing = self.st().backing(&path);
        self.on(Use::Data, &backing, async |docs, r, epoch| {
            let afc = docs.raw();
            let (open, fd_write, pos) = {
                let mut s = h.st.lock().unwrap();
                if s.epoch != epoch {
                    // Opened on a connection that's gone since.
                    s.fd = None;
                    s.pos = None;
                }
                (s.fd, s.fd_write, s.pos)
            };
            let (fd, pos) = match open {
                Some(fd) if fd_write || !write => (fd, pos),
                _ => {
                    if let Some(old) = open {
                        h.st.lock().unwrap().fd = None;
                        fd::close(afc, old).await?;
                    }
                    let mode = if write { AfcFopenMode::Rw } else { AfcFopenMode::RdOnly };
                    let fd = fd::open(afc, &core::afc_path(r)?, mode).await?;
                    let mut s = h.st.lock().unwrap();
                    s.fd = Some(fd);
                    s.fd_write = write;
                    s.epoch = epoch;
                    (fd, Some(0))
                }
            };
            let res = f(afc, fd, pos).await;
            h.st.lock().unwrap().pos = res.as_ref().ok().and_then(|(_, p)| *p);
            res.map(|(v, _)| v)
        })
        .await
    }

    /// Closes the handle's device-side file, if it's open on the current connection.
    async fn close_fd(&self, h: &Handle) -> Result<()> {
        if h.st.lock().unwrap().fd.is_none() {
            return Ok(());
        }
        let path = h.path.lock().unwrap().clone();
        let backing = self.st().backing(&path);
        self.on(Use::Data, &backing, async |docs, _, epoch| {
            let fd = {
                let mut s = h.st.lock().unwrap();
                let fd = s.fd.take();
                fd.filter(|_| s.epoch == epoch)
            };
            if let Some(fd) = fd {
                fd::close(docs.raw(), fd).await?;
            }
            Ok(())
        })
        .await
    }
}

impl FileSystemInterface for Fs {
    type FileContext = Arc<Handle>;

    const GET_VOLUME_INFO_DEFINED: bool = true;
    const GET_SECURITY_BY_NAME_DEFINED: bool = true;
    const GET_SECURITY_DEFINED: bool = true;
    const CREATE_DEFINED: bool = true;
    const OPEN_DEFINED: bool = true;
    const OVERWRITE_DEFINED: bool = true;
    const CLEANUP_DEFINED: bool = true;
    const CLOSE_DEFINED: bool = true;
    const READ_DEFINED: bool = true;
    const WRITE_DEFINED: bool = true;
    const FLUSH_DEFINED: bool = true;
    const GET_FILE_INFO_DEFINED: bool = true;
    const SET_BASIC_INFO_DEFINED: bool = true;
    const SET_FILE_SIZE_DEFINED: bool = true;
    const CAN_DELETE_DEFINED: bool = true;
    const RENAME_DEFINED: bool = true;
    const READ_DIRECTORY_DEFINED: bool = true;

    fn get_volume_info(&self) -> Result<VolumeInfo, NTSTATUS> {
        let (total, free) = self.op(async {
            if let Some((t, s)) = self.st().space {
                if t.elapsed() < Duration::from_secs(10) {
                    return Ok(s);
                }
            }
            // Free space is the device's, the same through any app's connection.
            let via = match &self.single {
                Some(_) => Some(String::new()),
                None => self.st().apps.first().map(|d| d.folder.clone()),
            };
            let Some(via) = via else { return Ok((0, 0)) };
            let s = self.on(Use::Meta, &via, async |d, _, _| Ok(d.space().await.unwrap_or((0, 0)))).await?;
            self.st().space = Some((Instant::now(), s));
            Ok(s)
        })?;
        VolumeInfo::new(total, free, &U16String::from_str(&self.label)).map_err(|_| STATUS_INVALID_PARAMETER)
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _find_reparse_point: impl Fn() -> Option<FileAttributes>,
    ) -> Result<(FileAttributes, PSecurityDescriptor, bool), NTSTATUS> {
        let path = rel(file_name);
        let e = self.op(self.stat(&path))?.ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;
        let attr = if e.is_dir { FileAttributes::DIRECTORY } else { FileAttributes::ARCHIVE };
        Ok((attr, self.sd.as_ptr(), false))
    }

    fn get_security(&self, _ctx: Self::FileContext) -> Result<PSecurityDescriptor, NTSTATUS> {
        Ok(self.sd.as_ptr())
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: CreateOptions,
        _granted_access: FileAccessRights,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let path = rel(file_name);
        let e = self.op(self.stat(&path))?.ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;
        let pending = match self.st().pending.get_mut(&path) {
            Some(p) => {
                p.refs += 1;
                debug(|| format!("open {path}: pending, refs {}", p.refs));
                true
            }
            None => false,
        };
        let h = Handle {
            path: Mutex::new(path),
            is_dir: e.is_dir,
            junk: false,
            st: Mutex::new(HState { size: e.size, mtime: e.modified, pending, ..Default::default() }),
        };
        Ok((Arc::new(h), info(e.is_dir, e.size, e.modified)))
    }

    fn create(
        &self,
        file_name: &U16CStr,
        cfi: CreateFileInfo,
        _sd: SecurityDescriptor,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let path = rel(file_name);
        if self.fixed(&path) {
            return Err(STATUS_ACCESS_DENIED);
        }
        let is_dir = cfi.create_options.is(CreateOptions::FILE_DIRECTORY_FILE);
        let now = now_unix();
        let new = |junk: bool, st: HState| Arc::new(Handle { path: Mutex::new(path.clone()), is_dir, junk, st: Mutex::new(st) });
        if !is_dir && core::is_junk(base(&path)) {
            return Ok((new(true, HState { mtime: now, ..Default::default() }), info(false, 0, now)));
        }
        if self.op(self.stat(&path))?.is_some() {
            return Err(STATUS_OBJECT_NAME_COLLISION);
        }
        self.st().forget(&path);
        if is_dir {
            self.op(self.on(Use::Meta, &path, async |d, r, _| d.mkdir_all(r).await))?;
            return Ok((new(false, HState { mtime: now, ..Default::default() }), info(true, 0, now)));
        }
        // A new file is written under a hidden temp name and moved into place when done.
        let part = join(parent(&path), &format!(".{}{PART_SUFFIX}", base(&path)));
        let (fd, epoch) = self.op(self.on(Use::Data, &part, async |d, r, epoch| {
            let fd = fd::open(d.raw(), &core::afc_path(r)?, AfcFopenMode::Wr).await?;
            Ok((fd, epoch))
        }))?;
        self.st().pending.insert(path.clone(), Pending { part, refs: 1, mtime: None });
        debug(|| format!("create {path}: refs 1"));
        let st = HState { fd: Some(fd), fd_write: true, epoch, mtime: now, pending: true, pos: Some(0), ..Default::default() };
        Ok((new(false, st), info(false, 0, now)))
    }

    fn overwrite(&self, ctx: Self::FileContext, _attrs: FileAttributes, _replace: bool, _alloc: u64) -> Result<FileInfo, NTSTATUS> {
        if !ctx.junk {
            self.op(self.with_fd(&ctx, true, async |afc, fd, _| {
                fd::set_size(afc, fd, 0).await?;
                Ok(((), None))
            }))?;
            let path = ctx.path.lock().unwrap().clone();
            self.st().forget(&path);
        }
        let mut s = ctx.st.lock().unwrap();
        s.size = 0;
        s.rcache = None;
        s.mtime = now_unix();
        Ok(info(false, 0, s.mtime))
    }

    fn cleanup(&self, ctx: Self::FileContext, _file_name: Option<&U16CStr>, flags: CleanupFlags) {
        if ctx.junk {
            return;
        }
        let path = ctx.path.lock().unwrap().clone();
        debug(|| format!("cleanup {path}: delete {}, handle pending {}", flags.is(CleanupFlags::DELETE), ctx.st.lock().unwrap().pending));
        // Windows may hold the handle a while after this; its read-ahead isn't needed any more.
        ctx.st.lock().unwrap().rcache = None;
        let r = self.op(async {
            self.close_fd(&ctx).await?;
            let pending = std::mem::take(&mut ctx.st.lock().unwrap().pending);
            if flags.is(CleanupFlags::DELETE) && !self.fixed(&path) {
                let part = self.st().pending.remove(&path).map(|p| p.part);
                match part {
                    Some(part) => {
                        self.on(Use::Meta, &part, async |d, r, _| {
                            d.raw().remove(core::afc_path(r)?).await.ok();
                            Ok(())
                        })
                        .await?
                    }
                    None => self.on(Use::Meta, &path, async |d, r, _| d.remove(r).await).await?,
                }
                self.st().forget(&path);
                return Ok(());
            }
            if !pending {
                return Ok(());
            }
            // The last handle on a new file closing moves it into place.
            let done = {
                let mut st = self.st();
                match st.pending.get_mut(&path) {
                    Some(p) => {
                        p.refs = p.refs.saturating_sub(1);
                        debug(|| format!("  {path}: refs now {}", p.refs));
                        if p.refs == 0 { st.pending.remove(&path) } else { None }
                    }
                    None => None,
                }
            };
            if let Some(p) = done {
                let from = self.route(&p.part).map(|r| r.1).unwrap_or_default();
                self.on(Use::Meta, &path, async |d, to, _| {
                    let afc = d.raw();
                    let to_abs = core::afc_path(to)?;
                    afc.remove_all(to_abs.clone()).await.ok();
                    afc.rename(core::afc_path(&from)?, to_abs.clone()).await?;
                    debug(|| format!("  moved {from} -> {to}"));
                    if let Some(t) = p.mtime {
                        d.set_modified(to, t).await.ok();
                    }
                    Ok(())
                })
                .await?;
                self.st().forget(&path);
            }
            Ok(())
        });
        if let Err(s) = r {
            log(&format!("couldn't finish {path} ({s:#x})"));
        }
    }

    fn close(&self, ctx: Self::FileContext) {
        debug(|| format!("close {}", ctx.path.lock().unwrap()));
        if !ctx.junk {
            let _ = self.op(self.close_fd(&ctx));
        }
    }

    fn read(&self, ctx: Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<usize, NTSTATUS> {
        let size = ctx.st.lock().unwrap().size;
        if ctx.junk || offset >= size {
            return Err(STATUS_END_OF_FILE);
        }
        let want = buffer.len().min((size - offset) as usize);
        {
            let s = ctx.st.lock().unwrap();
            if let Some((off, data)) = &s.rcache {
                if offset >= *off && offset + want as u64 <= off + data.len() as u64 {
                    let at = (offset - off) as usize;
                    buffer[..want].copy_from_slice(&data[at..at + want]);
                    return Ok(want);
                }
            }
        }
        let fetch = want.max(READ_AHEAD).min((size - offset) as usize);
        let data = self.op(self.with_fd(&ctx, false, async |afc, fd, pos| {
            if pos != Some(offset) {
                fd::seek(afc, fd, offset).await?;
            }
            let data = fd::read(afc, fd, fetch).await?;
            let end = offset + data.len() as u64;
            Ok((data, Some(end)))
        }))?;
        let n = want.min(data.len());
        buffer[..n].copy_from_slice(&data[..n]);
        ctx.st.lock().unwrap().rcache = Some((offset, data));
        Ok(n)
    }

    fn write(&self, ctx: Self::FileContext, buffer: &[u8], mode: WriteMode) -> Result<(usize, FileInfo), NTSTATUS> {
        let size = ctx.st.lock().unwrap().size;
        let (offset, len) = match mode {
            WriteMode::Normal { offset } => (offset, buffer.len()),
            WriteMode::WriteToEOF => (size, buffer.len()),
            WriteMode::ConstrainedIO { offset } => {
                if offset >= size {
                    return Ok((0, info(false, size, now_unix())));
                }
                (offset, buffer.len().min((size - offset) as usize))
            }
        };
        if !ctx.junk {
            ctx.st.lock().unwrap().rcache = None;
            self.op(self.with_fd(&ctx, true, async |afc, fd, pos| {
                if pos != Some(offset) {
                    fd::seek(afc, fd, offset).await?;
                }
                fd::write(afc, fd, &buffer[..len]).await?;
                Ok(((), Some(offset + len as u64)))
            }))?;
            let path = ctx.path.lock().unwrap().clone();
            self.st().stats.remove(&path);
        }
        let mut s = ctx.st.lock().unwrap();
        s.size = s.size.max(offset + len as u64);
        s.mtime = now_unix();
        Ok((len, info(false, s.size, s.mtime)))
    }

    fn flush(&self, ctx: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        self.get_file_info(ctx)
    }

    fn get_file_info(&self, ctx: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        let s = ctx.st.lock().unwrap();
        Ok(info(ctx.is_dir, s.size, s.mtime))
    }

    fn set_basic_info(
        &self,
        ctx: Self::FileContext,
        _attrs: FileAttributes,
        _creation: u64,
        _access: u64,
        write: u64,
        _change: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        // Copies set the original's modified time: keep it on the device too.
        if let Some(t) = from_filetime(write) {
            ctx.st.lock().unwrap().mtime = t;
            let path = ctx.path.lock().unwrap().clone();
            if !ctx.junk && !self.fixed(&path) {
                let backing = {
                    let mut st = self.st();
                    if let Some(p) = st.pending.get_mut(&path) {
                        p.mtime = Some(t);
                    }
                    st.stats.remove(&path);
                    st.backing(&path)
                };
                // Older iOS versions may not support setting it; that's not worth failing over.
                let _ = self.op(self.on(Use::Meta, &backing, async |d, r, _| {
                    d.set_modified(r, t).await.ok();
                    Ok(())
                }));
            }
        }
        self.get_file_info(ctx)
    }

    fn set_file_size(&self, ctx: Self::FileContext, new_size: u64, set_allocation_size: bool) -> Result<FileInfo, NTSTATUS> {
        if !set_allocation_size {
            if !ctx.junk {
                self.op(self.with_fd(&ctx, true, async |afc, fd, pos| {
                    fd::set_size(afc, fd, new_size).await?;
                    Ok(((), pos))
                }))?;
                let path = ctx.path.lock().unwrap().clone();
                self.st().stats.remove(&path);
            }
            let mut s = ctx.st.lock().unwrap();
            s.size = new_size;
            s.rcache = None;
        }
        self.get_file_info(ctx)
    }

    fn can_delete(&self, ctx: Self::FileContext, _file_name: &U16CStr) -> Result<(), NTSTATUS> {
        let path = ctx.path.lock().unwrap().clone();
        if self.fixed(&path) {
            return Err(STATUS_ACCESS_DENIED);
        }
        if !ctx.is_dir {
            return Ok(());
        }
        self.st().dirs.remove(&path);
        let empty = self.op(self.list(&path))?.is_empty();
        if empty { Ok(()) } else { Err(STATUS_DIRECTORY_NOT_EMPTY) }
    }

    fn rename(&self, ctx: Self::FileContext, file_name: &U16CStr, new_file_name: &U16CStr, replace_if_exists: bool) -> Result<(), NTSTATUS> {
        let (from, to) = (rel(file_name), rel(new_file_name));
        if self.fixed(&from) || self.fixed(&to) {
            return Err(STATUS_ACCESS_DENIED);
        }
        if ctx.junk {
            *ctx.path.lock().unwrap() = to;
            return Ok(());
        }
        // Each app's Documents is its own sandbox: Explorer copies and deletes instead.
        if self.route(&from).map(|r| r.0) != self.route(&to).map(|r| r.0) {
            return Err(STATUS_NOT_SAME_DEVICE);
        }
        {
            let mut st = self.st();
            st.forget(&from);
            st.forget(&to);
        }
        if self.op(self.stat(&to))?.is_some() {
            if !replace_if_exists {
                return Err(STATUS_OBJECT_NAME_COLLISION);
            }
            self.op(self.on(Use::Meta, &to, async |d, r, _| {
                d.raw().remove_all(core::afc_path(r)?).await?;
                Ok(())
            }))?;
        }
        let moved = {
            let mut st = self.st();
            match st.pending.remove(&from) {
                // Still being written: it keeps its temp file, under the new name.
                Some(p) => {
                    st.pending.insert(to.clone(), p);
                    true
                }
                None => false,
            }
        };
        if !moved {
            let from_r = self.route(&from).map(|r| r.1).unwrap_or_default();
            self.op(self.on(Use::Meta, &to, async |d, to_r, _| {
                d.raw().rename(core::afc_path(&from_r)?, core::afc_path(to_r)?).await?;
                Ok(())
            }))?;
        }
        {
            let mut st = self.st();
            st.forget(&from);
            st.forget(&to);
        }
        *ctx.path.lock().unwrap() = to;
        Ok(())
    }

    fn read_directory(
        &self,
        ctx: Self::FileContext,
        marker: Option<&U16CStr>,
        mut add_dir_info: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        let path = ctx.path.lock().unwrap().clone();
        let entries = self.op(self.list(&path))?;
        let mut all: Vec<(String, FileInfo)> = vec![];
        if !path.is_empty() {
            let me = info(true, 0, ctx.st.lock().unwrap().mtime);
            all.push((".".into(), me));
            all.push(("..".into(), me));
        }
        all.extend(entries.iter().map(|e| (e.name.clone(), info(e.is_dir, e.size, e.modified))));
        let start = match marker {
            Some(m) => {
                let m = m.to_string_lossy();
                all.iter().position(|(n, _)| *n == m).map(|p| p + 1).unwrap_or(0)
            }
            None => 0,
        };
        for (name, fi) in &all[start..] {
            if !add_dir_info(DirInfo::from_str(*fi, name)) {
                break;
            }
        }
        Ok(())
    }
}
