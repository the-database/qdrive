//! Settings: a plain INI file in %APPDATA%\qdrive that the tray menu writes and people can edit,
//! plus the "start with Windows" entry, which lives in the registry's Run key.

use std::path::PathBuf;

use qdrive_mount::Link;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub link: Link,
    /// Preferred drive letter (Q: by default); the next free one from Z: when unset or taken.
    pub drive: Option<char>,
    /// Mount just this app's Documents at the root instead of a folder per app.
    pub app: Option<String>,
    pub open_explorer: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { link: Link::Auto, drive: Some('Q'), app: None, open_explorer: true }
    }
}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("qdrive")
}

pub fn path() -> PathBuf {
    dir().join("qdrive.ini")
}

/// Reads the settings file, forgiving about case, spacing, quotes and unknown lines. Writes a
/// commented default file when there's none, so it's there to find.
pub fn load() -> Settings {
    let Ok(text) = std::fs::read_to_string(path()) else {
        let s = Settings::default();
        save(&s);
        return s;
    };
    let mut s = Settings::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with([';', '#', '[']) {
            continue;
        }
        let Some((k, v)) = line.split_once(['=', ':']) else { continue };
        let k = k.trim().to_ascii_lowercase().replace(['_', '-', ' '], "");
        let v = v.trim().trim_matches(['"', '\'']).trim();
        match k.as_str() {
            "connect" | "connection" | "link" => {
                s.link = match v.to_ascii_lowercase().replace(['-', ' '], "").as_str() {
                    "usb" | "cable" | "usbonly" => Link::Usb,
                    "wifi" | "wireless" | "network" | "wifionly" => Link::Wifi,
                    _ => Link::Auto,
                }
            }
            "drive" | "driveletter" | "letter" => {
                s.drive = v.chars().find(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_uppercase()).filter(|c| *c >= 'D')
            }
            "app" => s.app = (!v.is_empty()).then(|| v.to_string()),
            "openexplorer" | "openwhenconnected" | "open" => {
                s.open_explorer = !matches!(v.to_ascii_lowercase().as_str(), "no" | "false" | "0" | "off")
            }
            _ => {}
        }
    }
    s
}

pub fn save(s: &Settings) {
    let link = match s.link {
        Link::Auto => "auto",
        Link::Usb => "usb",
        Link::Wifi => "wifi",
    };
    let text = format!(
        "; qdrive settings. The tray menu changes these too.\n\
         \n\
         ; How to reach the iPad or iPhone: auto (USB when plugged in, else Wi-Fi), usb or wifi\n\
         connect = {link}\n\
         \n\
         ; Drive letter to use when it's free. Empty, or taken: the next free letter from Z.\n\
         drive = {}\n\
         \n\
         ; Open the drive in Explorer when a device connects: yes or no\n\
         open_explorer = {}\n\
         \n\
         ; Show just one app's files at the root of the drive (its name, like yosh).\n\
         ; Empty: a folder for every app that shares files.\n\
         app = {}\n",
        s.drive.map(String::from).unwrap_or_default(),
        if s.open_explorer { "yes" } else { "no" },
        s.app.as_deref().unwrap_or(""),
    );
    let _ = std::fs::create_dir_all(dir());
    if let Err(e) = std::fs::write(path(), text) {
        crate::log(&format!("couldn't save settings: {e}"));
    }
}

// ---- start with Windows ---------------------------------------------------------------------

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "qdrive";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn startup_enabled() -> bool {
    let (key, name) = (wide(RUN_KEY), wide(RUN_NAME));
    let mut size = 0u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) == ERROR_SUCCESS
    }
}

pub fn set_startup(on: bool) {
    let (key, name) = (wide(RUN_KEY), wide(RUN_NAME));
    let r = unsafe {
        if on {
            let exe = std::env::current_exe().unwrap_or_default();
            let cmd = wide(&format!("\"{}\" --startup", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                cmd.as_ptr().cast(),
                (cmd.len() * 2) as u32,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr())
        }
    };
    if r != ERROR_SUCCESS {
        crate::log(&format!("couldn't change the start-with-Windows entry (error {r})"));
    }
}

// ---- the drive's icon in Explorer -------------------------------------------------------------

use windows_sys::Win32::System::Registry::RegDeleteTreeW;
use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

fn drive_key(letter: char) -> String {
    format!(r"Software\Classes\Applications\Explorer.exe\Drives\{letter}")
}

/// Shows qdrive's icon on drive `letter` in Explorer, or stops showing it.
pub fn drive_icon(letter: char, on: bool) {
    let key = drive_key(letter);
    unsafe {
        if on {
            let exe = std::env::current_exe().unwrap_or_default();
            let k = wide(&format!(r"{key}\DefaultIcon"));
            let v = wide(&format!("{},0", exe.display()));
            RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), std::ptr::null(), REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32);
        } else {
            let k = wide(&key);
            RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr());
        }
        SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null());
    }
}

/// Removes drive icons left behind by a qdrive that didn't get to clean up.
pub fn clear_drive_icons() {
    for letter in 'D'..='Z' {
        let k = wide(&format!(r"{}\DefaultIcon", drive_key(letter)));
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        let ok = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                std::ptr::null(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            ) == ERROR_SUCCESS
        };
        if ok {
            let v = String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]);
            // qdrive was called docdrop before: its icons count too.
            let v = v.to_ascii_lowercase();
            if v.contains("qdrive-tray.exe") || v.contains("docdrop-tray.exe") {
                drive_icon(letter, false);
            }
        }
    }
}
