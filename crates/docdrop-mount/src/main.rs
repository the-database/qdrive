//! docdrop-mount: an iPad or iPhone as a drive letter in Explorer, from a console.
//!
//!   docdrop-mount [--app <name|bundle-id>] [--usb|--wifi] [--udid <udid>] [Y:]
//!
//! The drive's root has a folder per app that turns on file sharing; `--app` mounts just that
//! app's Documents at the root instead. Ctrl+C unmounts. (docdrop-tray does this on its own when
//! a device is plugged in.)

use anyhow::{Context, Result, bail};
use docdrop_mount::{Device, Link};

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut app: Option<String> = None;
    let mut udid: Option<String> = None;
    let mut link = Link::Auto;
    let mut drive: Option<char> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--app" | "-a" => app = Some(args.next().context("--app needs a value")?),
            "--udid" => udid = Some(args.next().context("--udid needs a value")?),
            "--usb" => link = Link::Usb,
            "--wifi" => link = Link::Wifi,
            "-h" | "--help" => {
                println!("docdrop-mount [--app <name|bundle-id>] [--usb|--wifi] [--udid <udid>] [Y:]");
                return Ok(());
            }
            d if d.len() == 2 && d.ends_with(':') && d.as_bytes()[0].is_ascii_alphabetic() => {
                drive = d.chars().next()
            }
            other => bail!("unknown argument {other}"),
        }
    }

    docdrop_mount::init()?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let device = rt.block_on(async {
        docdrop_core::ensure_service(true).await?;
        Device::open(udid.as_deref(), link).await
    })?;
    let m = docdrop_mount::mount(device, app.as_deref(), drive)?;
    println!(
        "Mounted {} ({}) over {} at {}:. Ctrl+C to unmount.",
        m.label,
        m.udid,
        if m.via_wifi { "Wi-Fi" } else { "USB" },
        m.drive
    );
    rt.block_on(async { tokio::signal::ctrl_c().await.ok() });
    println!("unmounting…");
    m.stop();
    Ok(())
}
