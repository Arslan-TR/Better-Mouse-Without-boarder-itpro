//! Exercises the real Windows clipboard, but not the one of the user: every
//! window station has its own, so this process moves to a new one first.
//! Keep this a single test, the window station applies to the whole process.
#![cfg(windows)]

use mwb_share::board::{Board, Content, ReadError, SystemBoard};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::StationsAndDesktops::{
    CreateDesktopW, CreateWindowStationW, GetProcessWindowStation, GetUserObjectInformationW,
    SetProcessWindowStation, SetThreadDesktop, DESKTOP_CONTROL_FLAGS, UOI_NAME,
};

unsafe fn put(format: u32, data: &[u8]) {
    let memory = GlobalAlloc(GMEM_MOVEABLE, data.len()).unwrap();
    std::ptr::copy_nonoverlapping(data.as_ptr(), GlobalLock(memory) as *mut u8, data.len());
    let _ = GlobalUnlock(memory);
    SetClipboardData(format, Some(HANDLE(memory.0))).unwrap();
}

/// Copy text the way a password manager does.
fn copy_marked(marker: PCWSTR, value: u32) {
    const CF_UNICODETEXT: u32 = 13;
    let text: Vec<u8> = "secret\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
    unsafe {
        OpenClipboard(None).unwrap();
        EmptyClipboard().unwrap();
        put(CF_UNICODETEXT, &text);
        put(RegisterClipboardFormatW(marker), &value.to_le_bytes());
        CloseClipboard().unwrap();
    }
}

fn window_station() -> String {
    let mut name = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(
            HANDLE(GetProcessWindowStation().unwrap().0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
        .unwrap();
    }
    let len = name.iter().position(|c| *c == 0).unwrap();
    String::from_utf16_lossy(&name[..len])
}

#[test]
fn system_clipboard() {
    unsafe {
        let station = CreateWindowStationW(PCWSTR::null(), 0, GENERIC_ALL.0, None).unwrap();
        SetProcessWindowStation(station).unwrap();
        let desktop = CreateDesktopW(
            w!("test"),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            GENERIC_ALL.0,
            None,
        )
        .unwrap();
        SetThreadDesktop(desktop).unwrap();
    }
    // `WinSta0` is the interactive one, its clipboard belongs to the user
    assert_ne!(window_station().to_lowercase(), "winsta0");
    // Windows may hand out the window station of a previous run
    unsafe {
        OpenClipboard(None).unwrap();
        EmptyClipboard().unwrap();
        CloseClipboard().unwrap();
    }
    let mut board = SystemBoard::new().unwrap();
    assert_eq!(board.read(), Err(ReadError::Nothing));

    let file = std::env::current_exe().unwrap();
    let mut last = board.sequence();
    for content in [
        Content::Text("merhaba ğüşiöç 🙂".into()),
        Content::Image { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 255, 0, 255] },
        Content::Files(vec![file]),
    ] {
        board.write(&content).unwrap();
        assert_ne!(board.sequence(), last, "change not noticed: {content:?}");
        last = board.sequence();
        let read = board.read().unwrap();
        match (&read, &content) {
            // the path may come back in its verbatim form
            (Content::Files(a), Content::Files(b)) => {
                assert_eq!(a[0].canonicalize().unwrap(), b[0].canonicalize().unwrap())
            }
            _ => assert!(read == content, "{read:?} is not {content:?}"),
        }
    }

    for (marker, value) in [
        (w!("ExcludeClipboardContentFromMonitorProcessing"), 1),
        (w!("Clipboard Viewer Ignore"), 1),
        (w!("CanIncludeInClipboardHistory"), 0),
        (w!("CanUploadToCloudClipboard"), 0),
    ] {
        copy_marked(marker, value);
        assert_eq!(board.read(), Err(ReadError::Nothing), "secret would be shared");
    }
    copy_marked(w!("CanUploadToCloudClipboard"), 1);
    assert_eq!(board.read(), Ok(Content::Text("secret".into())));
}
