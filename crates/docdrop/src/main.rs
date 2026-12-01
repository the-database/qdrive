//! docdrop: copy files from Windows into an iPad / iPhone app's Documents folder over USB or
//! Wi-Fi, and organize them there. See `docdrop help`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use docdrop_core::{self as core, Device, Docs, Event, Link, human};

const HELP: &str = "\
docdrop: copy files into an iPad/iPhone app's Documents folder, over USB or Wi-Fi

  docdrop devices                     connected devices
  docdrop apps                        apps that turn on file sharing
  docdrop ls    [dir] [-r]            list a folder (-r: everything under it)
  docdrop send  <file|folder>... [--to <dir>] [--overwrite]
                                      copy files; a folder keeps its name
  docdrop sync  <folder> [--to <dir>] [--delete] [--dry-run]
                                      mirror a folder's contents: send what's new or changed;
                                      --delete also removes what's no longer in the folder
  docdrop get   <path>... [--to <pc-folder>]
                                      copy files or folders from the device to the PC
                                      (default: the current folder)
  docdrop mkdir <dir>                 create a folder
  docdrop mv    <from> <to>           rename or move
  docdrop rm    <path>...             delete files or folders (asks first)
  docdrop clean [dir]                 delete temp files left by an interrupted copy

Options:
  --app <name|bundle-id>   the app (required for ls, send, sync, mkdir, mv, rm, clean)
  --udid <udid>            pick a device when more than one is connected
  --usb | --wifi           force the connection (default: USB when plugged in)
  --yes                    don't ask before deleting

Paths on the device are relative to the app's Documents folder: \"Series/Vol 01.cbz\".
Apple's device service must be running (it comes with the Apple Devices app).";

#[derive(Default)]
struct Args {
    app: Option<String>,
    udid: Option<String>,
    to: String,
    link: Link,
    overwrite: bool,
    delete: bool,
    dry_run: bool,
    yes: bool,
    recursive: bool,
    rest: Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(s) = it.next() {
        match s.as_str() {
            "--app" | "-a" => a.app = Some(it.next().context("--app needs a value")?),
            "--udid" => a.udid = Some(it.next().context("--udid needs a value")?),
            "--to" => a.to = it.next().context("--to needs a value")?,
            "--usb" => a.link = Link::Usb,
            "--wifi" => a.link = Link::Wifi,
            "--overwrite" => a.overwrite = true,
            "--delete" => a.delete = true,
            "--dry-run" | "-n" => a.dry_run = true,
            "--yes" | "-y" => a.yes = true,
            "-r" => a.recursive = true,
            "-h" | "--help" => a.rest.insert(0, "help".into()),
            _ if s.starts_with("--") => bail!("unknown option {s} (see `docdrop help`)"),
            _ => a.rest.push(s),
        }
    }
    Ok(a)
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        if e.downcast_ref::<core::Cancelled>().is_some() {
            eprintln!("\ncancelled");
            std::process::exit(130);
        }
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let a = parse_args()?;
    let cmd = a.rest.first().cloned().unwrap_or_else(|| "help".into());
    let arg = |i: usize| a.rest.get(i).map(String::as_str);

    if cmd == "help" {
        println!("{HELP}");
        return Ok(());
    }
    if core::ensure_service(true).await? {
        eprintln!("started Apple's device service (opened Apple Devices)");
    }

    match cmd.as_str() {
        "devices" => {
            let devs = core::devices().await?;
            if devs.is_empty() {
                println!("no devices. Connect one by USB, unlock it, and tap Trust if asked.");
            }
            for d in devs {
                let mut via = vec![];
                if d.usb {
                    via.push("USB".to_string());
                }
                if let Some(ip) = d.wifi {
                    via.push(format!("Wi-Fi ({ip})"));
                }
                println!("{}  {}", d.udid, via.join(", "));
            }
            Ok(())
        }
        "apps" => {
            let dev = Device::open(a.udid.as_deref(), a.link).await?;
            let apps = dev.shared_apps().await?;
            if apps.is_empty() {
                println!("no installed apps turn on file sharing.");
            }
            for app in apps {
                println!("{:<30} {}", app.name, app.bundle_id);
            }
            Ok(())
        }
        "ls" => {
            let mut docs = open_docs(&a).await?;
            let dir = arg(1).unwrap_or("");
            if a.recursive {
                for (rel, size) in docs.walk(dir).await? {
                    println!("{:>10}  {}", human(size), core::printable(&core::join(dir, &rel)));
                }
            } else {
                for e in docs.list(dir).await? {
                    if e.is_dir {
                        println!("{:>10}  {}/", "", core::printable(&e.name));
                    } else {
                        println!("{:>10}  {}", human(e.size), core::printable(&e.name));
                    }
                }
            }
            Ok(())
        }
        "send" => {
            if a.rest.len() < 2 {
                bail!("usage: docdrop send <file|folder>... [--to <dir>] --app <app>");
            }
            let paths: Vec<PathBuf> = a.rest[1..].iter().map(PathBuf::from).collect();
            let jobs = core::plan_send(&paths, &a.to)?;
            let mut docs = open_docs(&a).await?;
            copy(&mut docs, &jobs, a.overwrite).await
        }
        "sync" => {
            let local = PathBuf::from(arg(1).context("usage: docdrop sync <folder> [--to <dir>] --app <app>")?);
            let mut docs = open_docs(&a).await?;
            let plan = core::plan_sync(&mut docs, &local, &a.to).await?;
            let bytes: u64 = plan.upload.iter().map(|j| j.size).sum();
            println!(
                "{} to send ({}), {} already there, {} on the device but not in the folder",
                plan.upload.len(),
                human(bytes),
                plan.unchanged,
                plan.extra.len()
            );
            if a.dry_run {
                for j in &plan.upload {
                    println!("  send    {}", j.remote);
                }
                for x in &plan.extra {
                    println!("  {}  {}", if a.delete { "delete" } else { "extra " }, core::printable(x));
                }
                return Ok(());
            }
            if !plan.upload.is_empty() {
                copy(&mut docs, &plan.upload, true).await?;
            }
            if !plan.extra.is_empty() {
                if a.delete {
                    for x in &plan.extra {
                        println!("  delete  {}", core::printable(x));
                    }
                    if confirm(&format!("delete these {} from the device?", plan.extra.len()), a.yes)? {
                        for x in &plan.extra {
                            docs.remove(x.trim_end_matches('/')).await?;
                        }
                        println!("deleted {}", plan.extra.len());
                    }
                } else {
                    println!("(left {} extra in place; --dry-run lists them, --delete removes them)", plan.extra.len());
                }
            }
            Ok(())
        }
        "get" => {
            if a.rest.len() < 2 {
                bail!("usage: docdrop get <path>... [--to <pc-folder>] --app <app>");
            }
            let dest = if a.to.is_empty() { std::env::current_dir()? } else { PathBuf::from(&a.to) };
            let mut docs = open_docs(&a).await?;
            let (jobs, unsafe_names) = core::plan_download(&mut docs, &a.rest[1..], &dest).await?;
            for n in &unsafe_names {
                eprintln!("skipped {}: its name isn't safe to use on Windows", core::printable(n));
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let s = core::run_downloads(&mut docs, &jobs, &cancel, &mut |ev| {
                if let Event::Finished { index, count, remote } = ev {
                    println!("[{}/{count}] {}", index + 1, core::printable(&remote));
                }
            })
            .await?;
            println!("done: {} files, {} in {:.1}s ({}/s)", s.sent, human(s.bytes), s.elapsed.as_secs_f64(), human(s.rate()));
            Ok(())
        }
        "mkdir" => {
            let dir = arg(1).context("usage: docdrop mkdir <dir> --app <app>")?;
            open_docs(&a).await?.mkdir_all(dir).await
        }
        "mv" => {
            let (from, to) = (arg(1), arg(2));
            let (Some(from), Some(to)) = (from, to) else { bail!("usage: docdrop mv <from> <to> --app <app>") };
            let mut docs = open_docs(&a).await?;
            // Moving into an existing folder keeps the name, like `mv`.
            let to = match docs.stat(to).await? {
                Some(e) if e.is_dir => core::join(to, from.trim_matches('/').rsplit('/').next().unwrap()),
                _ => to.to_string(),
            };
            docs.rename(from, &to).await?;
            println!("{from} → {to}");
            Ok(())
        }
        "rm" => {
            if a.rest.len() < 2 {
                bail!("usage: docdrop rm <path>... --app <app>");
            }
            let mut docs = open_docs(&a).await?;
            for p in &a.rest[1..] {
                let Some(e) = docs.stat(p).await? else { bail!("{p} doesn't exist") };
                if e.is_dir {
                    let files = docs.walk(p).await?;
                    let size: u64 = files.iter().map(|f| f.1).sum();
                    println!("  {p}/  (folder: {} files, {})", files.len(), human(size));
                } else {
                    println!("  {p}  ({})", human(e.size));
                }
            }
            if confirm("delete from the device? This can't be undone.", a.yes)? {
                for p in &a.rest[1..] {
                    docs.remove(p).await?;
                }
                println!("deleted");
            }
            Ok(())
        }
        "clean" => {
            let n = open_docs(&a).await?.clean_parts(arg(1).unwrap_or("")).await?;
            println!("removed {n} leftover temp file(s)");
            Ok(())
        }
        _ => bail!("unknown command {cmd:?} (see `docdrop help`)"),
    }
}

/// The app's Documents, finding the app by bundle id or (case-insensitive) name.
async fn open_docs(a: &Args) -> Result<Docs> {
    let want = a.app.as_deref().context("which app? Pass --app <name|bundle-id> (see `docdrop apps`)")?;
    let dev = Device::open(a.udid.as_deref(), a.link).await?;
    let apps = dev.shared_apps().await?;
    let app = apps
        .iter()
        .find(|x| x.bundle_id.eq_ignore_ascii_case(want))
        .or_else(|| apps.iter().find(|x| x.name.eq_ignore_ascii_case(want)))
        .with_context(|| {
            let names: Vec<_> = apps.iter().map(|x| x.name.as_str()).collect();
            format!("no app {want:?} with file sharing on the device. Apps that have it: {}", names.join(", "))
        })?;
    eprintln!("{} on {} ({})", app.name, &dev.udid, if dev.via_wifi { "Wi-Fi" } else { "USB" });
    dev.documents(&app.bundle_id).await
}

fn confirm(q: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    print!("{q} [y/N] ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(matches!(s.trim(), "y" | "Y" | "yes"))
}

async fn copy(docs: &mut Docs, jobs: &[core::Job], overwrite: bool) -> Result<()> {
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let c = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                c.store(true, Ordering::Relaxed);
            }
        });
    }
    let mut current = String::new();
    let (mut i, mut n) = (0, 0);
    let start = std::time::Instant::now();
    let s = core::run_jobs(docs, jobs, overwrite, &cancel, &mut |ev| match ev {
        Event::File { index, count, remote, .. } => {
            (i, n, current) = (index + 1, count, remote);
        }
        Event::Skipped { index, count, remote } => {
            println!("[{}/{count}] already there: {remote}", index + 1);
        }
        Event::Bytes { done, total, sent } => {
            let pct = if total > 0 { done * 100 / total } else { 100 };
            let rate = (sent as f64 / start.elapsed().as_secs_f64().max(0.001)) as u64;
            print!("\r[{i}/{n}] {pct:>3}%  {:>10}/s  {current}    ", human(rate));
            std::io::stdout().flush().ok();
        }
        Event::Finished { .. } => println!(),
    })
    .await?;
    println!(
        "done: {} sent, {} already there, {} in {:.1}s ({}/s)",
        s.sent,
        s.skipped,
        human(s.bytes),
        s.elapsed.as_secs_f64(),
        human(s.rate())
    );
    Ok(())
}
