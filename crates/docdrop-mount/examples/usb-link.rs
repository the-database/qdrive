//! Prints each connected device's USB link as docdrop-tray sees it: whether the device supports
//! USB 3 and whether it's running at it.
//!
//!   cargo run -p docdrop-mount --example usb-link

#[path = "../src/tray/usb.rs"]
mod usb;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let devs = docdrop_core::devices().await.unwrap_or_default();
    if devs.is_empty() {
        println!("no devices");
    }
    for d in devs {
        match usb::link(&d.udid) {
            Some(l) => println!(
                "{}: supports USB 3: {}, running at USB 3: {}{}",
                d.udid,
                l.supports_usb3,
                l.runs_usb3,
                if l.supports_usb3 && !l.runs_usb3 { "  -> cable or port holds it back" } else { "" }
            ),
            None => println!("{}: no USB link (Wi-Fi only, or Windows can't say)", d.udid),
        }
    }
}
