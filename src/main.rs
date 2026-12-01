//! docdrop proof of concept: copy files from Windows into an iOS app's Documents folder
//! (the "File Sharing" folder Apple Devices / iTunes show), over USB or Wi-Fi, through
//! Apple's own device service (usbmuxd on 127.0.0.1:27015). No iOS-side app needed.
//!
//!   docdrop devices
//!   docdrop apps                         apps that turn on file sharing
//!   docdrop ls   <bundle-id> [dir]
//!   docdrop send <bundle-id> <file-or-folder>... [--to <dir>] [--overwrite]
//!
//! Global: --udid <udid> picks a device when more than one is connected.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use idevice::IdeviceService;
use idevice::afc::AfcClient;
use idevice::afc::opcode::AfcFopenMode;
use idevice::house_arrest::HouseArrestClient;
use idevice::installation_proxy::InstallationProxyClient;
use idevice::provider::UsbmuxdProvider;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LABEL: &str = "docdrop";
const DOCS: &str = "/Documents";
const CHUNK: usize = 1024 * 1024;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

struct Args {
    udid: Option<String>,
    to: Option<String>,
    overwrite: bool,
    wifi: bool,
    rest: Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args { udid: None, to: None, overwrite: false, wifi: false, rest: vec![] };
    let mut it = std::env::args().skip(1);
    while let Some(s) = it.next() {
        match s.as_str() {
            "--udid" => a.udid = Some(it.next().context("--udid needs a value")?),
            "--to" => a.to = Some(it.next().context("--to needs a value")?),
            "--overwrite" => a.overwrite = true,
            "--wifi" => a.wifi = true,
            _ => a.rest.push(s),
        }
    }
    Ok(a)
}

async fn run() -> Result<()> {
    let args = parse_args()?;
    let cmd = args.rest.first().map(String::as_str).unwrap_or("help");
    match cmd {
        "devices" => cmd_devices().await,
        "apps" => cmd_apps(&pick_device(args.udid.as_deref(), args.wifi).await?).await,
        "ls" => {
            let bundle = args.rest.get(1).context("usage: docdrop ls <bundle-id> [dir]")?;
            let dir = args.rest.get(2).map(String::as_str).unwrap_or("");
            cmd_ls(&pick_device(args.udid.as_deref(), args.wifi).await?, bundle, dir).await
        }
        "send" => {
            if args.rest.len() < 3 {
                bail!("usage: docdrop send <bundle-id> <file-or-folder>... [--to <dir>] [--overwrite]");
            }
            let dev = pick_device(args.udid.as_deref(), args.wifi).await?;
            let paths: Vec<PathBuf> = args.rest[2..].iter().map(PathBuf::from).collect();
            cmd_send(&dev, &args.rest[1], &paths, args.to.as_deref(), args.overwrite).await
        }
        _ => {
            println!(
                "docdrop devices | apps | ls <bundle-id> [dir] | send <bundle-id> <paths>... [--to <dir>] [--overwrite]  [--udid <udid>]"
            );
            Ok(())
        }
    }
}

async fn mux() -> Result<UsbmuxdConnection> {
    UsbmuxdConnection::default().await.map_err(|e| {
        anyhow!(
            "can't reach Apple's device service on 127.0.0.1:{} ({e}).\n\
             Install \"Apple Devices\" from the Microsoft Store (or iTunes), then try again.",
            UsbmuxdAddr::DEFAULT_PORT
        )
    })
}

fn conn_name(c: &Connection) -> String {
    match c {
        Connection::Usb => "USB".into(),
        Connection::Network(ip) => format!("Wi-Fi ({ip})"),
        Connection::Unknown(s) => s.clone(),
    }
}

async fn cmd_devices() -> Result<()> {
    let devs = mux().await?.get_devices().await?;
    if devs.is_empty() {
        println!("no devices. Connect the iPad by USB, unlock it, and tap Trust if asked.");
    }
    for d in devs {
        println!("{}  {}", d.udid, conn_name(&d.connection_type));
    }
    Ok(())
}

/// One device, preferring its USB connection when it shows up over both USB and Wi-Fi
/// (`--wifi` forces the network connection).
async fn pick_device(udid: Option<&str>, wifi: bool) -> Result<UsbmuxdProvider> {
    let mut devs: Vec<UsbmuxdDevice> = mux().await?.get_devices().await?;
    if let Some(u) = udid {
        devs.retain(|d| d.udid.eq_ignore_ascii_case(u));
    }
    if wifi {
        devs.retain(|d| matches!(d.connection_type, Connection::Network(_)));
    }
    devs.sort_by_key(|d| !matches!(d.connection_type, Connection::Usb));
    let mut udids: Vec<&str> = devs.iter().map(|d| d.udid.as_str()).collect();
    udids.dedup();
    match udids.len() {
        0 => bail!("no device found. Connect it by USB, unlock it, and tap Trust if asked."),
        1 => Ok(devs[0].to_provider(UsbmuxdAddr::default(), LABEL)),
        _ => bail!("more than one device; pick one with --udid:\n  {}", udids.join("\n  ")),
    }
}

async fn cmd_apps(p: &UsbmuxdProvider) -> Result<()> {
    let mut ip = InstallationProxyClient::connect(p).await.context("installation_proxy")?;
    let apps = ip.get_apps(Some("User"), None).await?;
    let mut rows: Vec<(String, String)> = apps
        .into_iter()
        .filter_map(|(id, info)| {
            let d = info.as_dictionary()?;
            let shared = d.get("UIFileSharingEnabled").and_then(|v| v.as_boolean()).unwrap_or(false);
            if !shared {
                return None;
            }
            let name = ["CFBundleDisplayName", "CFBundleName"]
                .iter()
                .find_map(|k| d.get(*k).and_then(|v| v.as_string()))
                .unwrap_or(&id)
                .to_string();
            Some((name, id))
        })
        .collect();
    rows.sort_by_key(|(n, _)| n.to_lowercase());
    if rows.is_empty() {
        println!("no installed apps turn on file sharing.");
    }
    for (name, id) in rows {
        println!("{name:<30} {id}");
    }
    Ok(())
}

async fn documents(p: &UsbmuxdProvider, bundle: &str) -> Result<AfcClient> {
    let ha = HouseArrestClient::connect(p).await.context("house_arrest")?;
    ha.vend_documents(bundle.to_string()).await.with_context(|| {
        format!("couldn't open {bundle}'s Documents. Is it installed, and does it turn on file sharing? (see `docdrop apps`)")
    })
}

fn dev_path(rel: &str) -> String {
    let rel = rel.trim_matches('/');
    if rel.is_empty() { DOCS.to_string() } else { format!("{DOCS}/{rel}") }
}

async fn cmd_ls(p: &UsbmuxdProvider, bundle: &str, dir: &str) -> Result<()> {
    let mut afc = documents(p, bundle).await?;
    let base = dev_path(dir);
    let mut names = afc.list_dir(base.clone()).await?;
    names.retain(|n| n != "." && n != "..");
    names.sort_by_key(|n| n.to_lowercase());
    for n in names {
        let info = afc.get_file_info(format!("{base}/{n}")).await?;
        if info.st_ifmt == "S_IFDIR" {
            println!("{:>12}  {n}/", "");
        } else {
            println!("{:>12}  {n}", human(info.size as u64));
        }
    }
    Ok(())
}

/// Every file under the given paths, paired with its path relative to where it goes.
fn collect(paths: &[PathBuf]) -> Result<Vec<(PathBuf, String)>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            if e.file_type()?.is_dir() {
                walk(root, &p, out)?;
            } else {
                out.push((p.clone(), rel_str(root, &p)));
            }
        }
        Ok(())
    }
    let mut out = vec![];
    for p in paths {
        let meta = std::fs::metadata(p).with_context(|| format!("{}", p.display()))?;
        if meta.is_dir() {
            // A folder keeps its own name on the device: send C:\comics\Series → Documents/Series/...
            let root = p.parent().unwrap_or(p);
            walk(root, p, &mut out)?;
        } else {
            out.push((p.clone(), p.file_name().unwrap().to_string_lossy().into_owned()));
        }
    }
    Ok(out)
}

fn rel_str(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap()
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

async fn ensure_dirs(afc: &mut AfcClient, made: &mut std::collections::HashSet<String>, file: &str) -> Result<()> {
    let mut cur = String::new();
    let parts: Vec<&str> = file.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        cur = if cur.is_empty() { part.to_string() } else { format!("{cur}/{part}") };
        if made.insert(cur.clone()) {
            afc.mk_dir(dev_path(&cur)).await.ok(); // already there is fine
        }
    }
    Ok(())
}

async fn cmd_send(p: &UsbmuxdProvider, bundle: &str, paths: &[PathBuf], to: Option<&str>, overwrite: bool) -> Result<()> {
    let files = collect(paths)?;
    let total: u64 = files.iter().map(|(f, _)| std::fs::metadata(f).map(|m| m.len()).unwrap_or(0)).sum();
    let mut afc = documents(p, bundle).await?;
    let prefix = to.map(|t| t.trim_matches('/').to_string()).filter(|t| !t.is_empty());
    let mut made = std::collections::HashSet::new();

    let start = Instant::now();
    let mut done: u64 = 0;
    let mut moved: u64 = 0;
    let (mut sent, mut skipped) = (0, 0);
    for (i, (local, rel)) in files.iter().enumerate() {
        let rel = match &prefix { Some(t) => format!("{t}/{rel}"), None => rel.clone() };
        let len = std::fs::metadata(local)?.len();
        let target = dev_path(&rel);

        if !overwrite {
            if let Ok(info) = afc.get_file_info(target.clone()).await {
                if info.size as u64 == len {
                    println!("[{}/{}] skip (already there) {rel}", i + 1, files.len());
                    done += len;
                    skipped += 1;
                    continue;
                }
            }
        }
        ensure_dirs(&mut afc, &mut made, &rel).await?;

        // Write under a hidden temp name, then rename, so the reader never picks up half a file.
        let (dir, name) = rel.rsplit_once('/').map(|(d, n)| (format!("{d}/"), n)).unwrap_or((String::new(), &rel));
        let part = dev_path(&format!("{dir}.{name}.docdrop-part"));

        let mut src = tokio::fs::File::open(local).await?;
        let mut fd = afc.open(part.clone(), AfcFopenMode::WrOnly).await?;
        let mut buf = vec![0u8; CHUNK];
        let mut last = Instant::now();
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            fd.write_all(&buf[..n]).await?;
            done += n as u64;
            moved += n as u64;
            if last.elapsed().as_millis() > 250 {
                progress(i + 1, files.len(), &rel, done, total, moved, start);
                last = Instant::now();
            }
        }
        fd.flush().await?;
        fd.close().await?;
        if overwrite {
            afc.remove(target.clone()).await.ok();
        }
        afc.rename(part, target).await?;
        progress(i + 1, files.len(), &rel, done, total, moved, start);
        println!();
        sent += 1;
    }
    let secs = start.elapsed().as_secs_f64().max(0.001);
    println!(
        "done: {sent} sent, {skipped} skipped, {} copied in {secs:.1}s ({}/s)",
        human(moved),
        human((moved as f64 / secs) as u64)
    );
    Ok(())
}

fn progress(i: usize, n: usize, rel: &str, done: u64, total: u64, moved: u64, start: Instant) {
    let secs = start.elapsed().as_secs_f64().max(0.001);
    let pct = if total > 0 { done * 100 / total } else { 100 };
    print!(
        "\r[{i}/{n}] {pct:>3}%  {}/s  {rel}    ",
        human((moved as f64 / secs) as u64)
    );
    use std::io::Write;
    std::io::stdout().flush().ok();
}

fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < U.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[u]) }
}
