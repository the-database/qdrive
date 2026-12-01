//! Whether a device connected by USB is held back by its cable or port: it supports USB 3 but the
//! link came up at USB 2. Copies then run at about a third of the speed (measured on an iPad
//! mini: 29 MB/s against 73 MB/s), and nothing else tells the user why.
//!
//! Windows' USB stack knows both: the hub a device is plugged into reports, for that port, what
//! the device supports and what it's running at (`IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX_V2`,
//! as USBView shows it).

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_IDW, CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW,
    CR_SUCCESS,
};
use windows_sys::Win32::Devices::Properties::DEVPKEY_Device_Address;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::IO::DeviceIoControl;

const IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX_V2: u32 = 0x22045C;
/// GUID_DEVINTERFACE_USB_HUB, the interface a hub is opened through.
const USB_HUB_INTERFACE: &str = "{f18a0e88-c30c-11d0-8815-00a0c906bed8}";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The device instance id of a device node ("USB\VID_05AC&PID_12AB\00008160...").
fn instance_id(node: u32) -> Option<String> {
    let mut buf = [0u16; 512];
    unsafe {
        if CM_Get_Device_IDW(node, buf.as_mut_ptr(), buf.len() as u32, 0) != CR_SUCCESS {
            return None;
        }
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// The USB device (the composite one, not an interface) of the Apple device with this UDID.
/// Its instance id ends in the UDID without the dash.
fn find_device(udid: &str) -> Option<u32> {
    let serial = udid.replace('-', "").to_ascii_uppercase();
    let filter = wide("USB");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    unsafe {
        if CM_Get_Device_ID_List_SizeW(&mut len, filter.as_ptr(), flags) != CR_SUCCESS {
            return None;
        }
        let mut list = vec![0u16; len as usize];
        if CM_Get_Device_ID_ListW(filter.as_ptr(), list.as_mut_ptr(), len, flags) != CR_SUCCESS {
            return None;
        }
        let id = list
            .split(|&c| c == 0)
            .map(String::from_utf16_lossy)
            .find(|id| {
                let up = id.to_ascii_uppercase();
                up.starts_with("USB\\VID_05AC&PID_") && !up.contains("&MI_") && up.ends_with(&format!("\\{serial}"))
            })?;
        let id = wide(&id);
        let mut node = 0u32;
        (CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS).then_some(node)
    }
}

/// The device's USB link: whether it supports USB 3 (5 Gbps or more) and whether it runs at it.
/// `None` if Windows can't say (not connected by USB, or an older USB stack).
pub struct UsbLink {
    pub supports_usb3: bool,
    pub runs_usb3: bool,
    /// Running at 10 Gbps or more (USB 3.1 Gen 2 and up).
    pub runs_10g: bool,
}

impl UsbLink {
    /// How it's connected, for people: "USB 3 (10 Gbps)", "USB 3 (5 Gbps)" or "USB 2".
    pub fn describe(&self) -> &'static str {
        match (self.runs_usb3, self.runs_10g) {
            (true, true) => "USB 3 (10 Gbps)",
            (true, false) => "USB 3 (5 Gbps)",
            _ => "USB 2",
        }
    }
}

pub fn link(udid: &str) -> Option<UsbLink> {
    // Debug builds only: lets the warning be tested without a USB 2 cable.
    #[cfg(debug_assertions)]
    if std::env::var_os("DOCDROP_PRETEND_USB2").is_some() {
        return Some(UsbLink { supports_usb3: true, runs_usb3: false, runs_10g: false });
    }
    let node = find_device(udid)?;
    unsafe {
        // The port it's plugged into on its hub.
        let mut port = 0u32;
        let mut ty = 0u32;
        let mut size = 4u32;
        if CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_Address, &mut ty, (&mut port as *mut u32).cast(), &mut size, 0)
            != CR_SUCCESS
        {
            return None;
        }
        let mut hub = 0u32;
        if CM_Get_Parent(&mut hub, node, 0) != CR_SUCCESS {
            return None;
        }
        let hub_path = format!(r"\\?\{}#{USB_HUB_INTERFACE}", instance_id(hub)?.replace('\\', "#"));
        let path = wide(&hub_path);
        let h = CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        // USB_NODE_CONNECTION_INFORMATION_EX_V2: ConnectionIndex, Length, SupportedUsbProtocols
        // (in: which ones we understand, 1.1 | 2.0 | 3.0), Flags.
        let mut info = [port, 16, 0b111, 0];
        let mut got = 0u32;
        let ok = DeviceIoControl(
            h,
            IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX_V2,
            info.as_ptr().cast(),
            16,
            info.as_mut_ptr().cast(),
            16,
            &mut got,
            std::ptr::null_mut(),
        );
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        // Flags: bit 0 operating at SuperSpeed or higher, bit 1 SuperSpeed capable or higher,
        // bit 2 operating at SuperSpeedPlus (10 Gbps) or higher.
        let flags = info[3];
        Some(UsbLink { supports_usb3: flags & 0b10 != 0, runs_usb3: flags & 0b01 != 0, runs_10g: flags & 0b100 != 0 })
    }
}
