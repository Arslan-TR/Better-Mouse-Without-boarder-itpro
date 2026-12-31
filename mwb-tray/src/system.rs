//! Windows functions shared by tray and window.

use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};

use windows::core::{w, Error, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutList;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, ShellExecuteW, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// The display language is Turkish or there is a Turkish keyboard:
/// many people who write Turkish use Windows in English.
pub fn prefers_turkish() -> bool {
    const TURKISH: usize = 0x1f;
    let is_turkish = |id: usize| id & 0x3ff == TURKISH;
    // SAFETY: the list is large enough for the number of entries passed on
    unsafe {
        let mut layouts = vec![Default::default(); GetKeyboardLayoutList(None).max(0) as usize];
        GetKeyboardLayoutList(Some(&mut layouts));
        is_turkish(GetUserDefaultUILanguage() as usize)
            || layouts.iter().any(|l| {
                let l = l.0 as usize;
                // language and layout
                is_turkish(l & 0xffff) || is_turkish((l >> 16) & 0xffff)
            })
    }
}

/// Open a folder in Explorer. Only ever pass folders: opening a received
/// file would run it.
pub fn open_folder(dir: &Path) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        return log::warn!("{}: {e}", dir.display());
    }
    let dir = HSTRING::from(dir.as_os_str());
    // SAFETY: all strings are null terminated and outlive the call
    unsafe {
        ShellExecuteW(None, w!("explore"), &dir, None, None, SW_SHOWNORMAL);
    }
}

/// Blocks until the user made a choice, do not call it on a thread with windows.
pub fn pick_folder(owner: Option<isize>, current: &Path) -> Option<PathBuf> {
    // SAFETY: COM is initialized on this thread, the string is freed once
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetOptions(dialog.GetOptions().ok()? | FOS_PICKFOLDERS).ok()?;
        let current = HSTRING::from(current.as_os_str());
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&current, None) {
            let _ = dialog.SetFolder(&item);
        }
        // fails if the user cancels
        dialog.Show(owner.map(|h| HWND(h as *mut _))).ok()?;
        let name: PWSTR = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// Address of this computer in the local network.
pub fn local_ip() -> Option<IpAddr> {
    // connecting a UDP socket selects the interface, it does not send anything
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("better-mwb");

fn run_command() -> Option<HSTRING> {
    let exe = std::env::current_exe().ok()?;
    Some(HSTRING::from(format!("\"{}\"", exe.display())))
}

/// Whether this program is started when the user signs in.
pub fn starts_with_windows() -> bool {
    let mut value = [0u16; 1024];
    let mut size = size_of_val(&value) as u32;
    // SAFETY: `size` is the size of `value` in bytes
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    let len = value.iter().position(|c| *c == 0).unwrap_or(0);
    result == ERROR_SUCCESS && run_command().is_some_and(|c| *c == value[..len])
}

pub fn set_start_with_windows(start: bool) {
    let result = if start {
        let Some(command) = run_command() else { return };
        let size = (command.len() + 1) * 2;
        // SAFETY: HSTRING is null terminated, `size` includes the terminator
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                size as u32,
            )
        }
    } else {
        // SAFETY: static strings
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) }
    };
    if result != ERROR_SUCCESS {
        log::warn!("autostart: {}", Error::from(result.to_hresult()));
    }
}
