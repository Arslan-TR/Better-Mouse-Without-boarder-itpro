//! Drags real files over the upper edge of the screen. This takes over the
//! pointer for a few seconds, so it only runs when asked for:
//! Another software KVM (e.g. the lan-mouse in daily use) must not be controlling
//! a different computer meanwhile, it would get the input of this test.
//! `cargo test -p input-capture --no-default-features --test windows_file_drag -- --ignored`
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, sleep};
use std::time::Duration;

use futures::StreamExt;
use input_capture::file_drag::{self, FileDrag};
use input_capture::{Backend, InputCapture, Position};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{IBindCtx, IDataObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DoDragDrop, IDropSource, IDropSource_Impl,
    OleInitialize,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_KEYUP, LASTINPUTINFO, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VK_ESCAPE, VK_LBUTTON,
};
use windows::Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HRESULT, HSTRING, implement, w};
use windows::Win32::Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, S_OK};

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static DRAGGING: AtomicBool = AtomicBool::new(false);
/// what was done with the files according to `DoDragDrop`, -1 if it did not end
static EFFECT: AtomicI32 = AtomicI32::new(-1);
static WINDOW: AtomicUsize = AtomicUsize::new(0);

#[implement(IDropSource)]
struct Source;

#[allow(non_snake_case)]
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

unsafe extern "system" fn window_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP {
        println!("     source window: {}", if msg == WM_LBUTTONDOWN { "down" } else { "up" });
    }
    if msg == WM_LBUTTONDOWN {
        // without a file only the button is held, like when selecting text
        if let Some(file) = FILE.lock().unwrap().clone() {
            unsafe {
                let name = HSTRING::from(file.as_os_str());
                let item: IShellItem = SHCreateItemFromParsingName(&name, None::<&IBindCtx>).unwrap();
                let data: IDataObject = item.BindToHandler(None, &BHID_DataObject).unwrap();
                let source: IDropSource = Source.into();
                let mut effect = DROPEFFECT::default();
                DRAGGING.store(true, Ordering::SeqCst);
                let allowed = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
                let result = DoDragDrop(&data, &source, allowed, &mut effect);
                println!("     DoDragDrop: {:#x}, effect {}", result.0, effect.0);
                EFFECT.store(effect.0 as i32, Ordering::SeqCst);
                DRAGGING.store(false, Ordering::SeqCst);
            }
        }
    }
    unsafe { DefWindowProcW(h, msg, wp, lp) }
}

fn source_window() {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || unsafe {
        OleInitialize(None).unwrap();
        let instance = GetModuleHandleW(None).unwrap().into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("file-drag-test"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let window = CreateWindowExW(
            style, class.lpszClassName, w!("drag test"), WS_POPUP | WS_VISIBLE | WS_BORDER,
            800, 200, 200, 100, None, None, Some(instance), None,
        )
        .unwrap();
        WINDOW.store(window.0 as usize, Ordering::SeqCst);
        tx.send(()).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    });
    rx.recv().unwrap();
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32) {
    let mi = MOUSEINPUT { dx, dy, dwFlags: flags, ..Default::default() };
    let input = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } };
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

fn escape() {
    for flags in [Default::default(), KEYEVENTF_KEYUP] {
        let ki = KEYBDINPUT { wVk: VK_ESCAPE, wScan: 1, dwFlags: flags, ..Default::default() };
        let input = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } };
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    }
}

fn wait_for_idle_user() {
    for _ in 0..200 {
        let mut last = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        let idle = unsafe {
            let _ = GetLastInputInfo(&mut last);
            GetTickCount().wrapping_sub(last.dwTime)
        };
        if idle > 4000 {
            return;
        }
        sleep(Duration::from_millis(200));
    }
    panic!("the computer is in use, not taking over the pointer");
}

/// Press the button in the window and move over the upper edge.
fn drag_over_the_edge() {
    EFFECT.store(-1, Ordering::SeqCst);
    unsafe { SetCursorPos(900, 250).unwrap() };
    sleep(Duration::from_millis(80));
    let mut p = POINT::default();
    unsafe {
        GetCursorPos(&mut p).unwrap();
        let below = WindowFromPoint(p);
        let ours = below.0 as usize == WINDOW.load(Ordering::SeqCst);
        println!("---- start at {p:?}, on the source window: {ours}, button up: {}", button_is_up());
        assert!(ours, "the source window is covered");
        // A program that forwards the input to another computer keeps the
        // pointer in place. Never press anything in that case.
        mouse(MOUSEEVENTF_MOVE, 3, 0);
        sleep(Duration::from_millis(60));
        let mut moved = POINT::default();
        GetCursorPos(&mut moved).unwrap();
        assert!(moved.x > p.x, "the pointer is captured by another program");
    }
    mouse(MOUSEEVENTF_LEFTDOWN, 0, 0);
    sleep(Duration::from_millis(80));
    for _ in 0..80 {
        mouse(MOUSEEVENTF_MOVE, 0, -12);
        sleep(Duration::from_millis(5));
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p).unwrap() };
        if p.y <= 0 {
            break;
        }
    }
    for _ in 0..3 {
        mouse(MOUSEEVENTF_MOVE, 0, -12);
        sleep(Duration::from_millis(5));
    }
}

fn drain(rx: &mut UnboundedReceiver<FileDrag>) -> Vec<FileDrag> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn button_is_up() -> bool {
    unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 == 0 }
}

fn files_in(events: &[FileDrag]) -> Option<(Position, &Path)> {
    events.iter().find_map(|e| match e {
        FileDrag::Files { pos, paths, .. } => Some((*pos, paths[0].as_path())),
        _ => None,
    })
}

#[test]
#[ignore = "takes over the pointer"]
fn files_are_identified_and_the_local_drag_ends() {
    let dir = std::env::temp_dir().join(format!("file-drag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("deneme ğüş.txt");
    std::fs::write(&file, "x").unwrap();

    // never leave the user with a captured pointer or a pressed button
    thread::spawn(|| {
        sleep(Duration::from_secs(70));
        mouse(MOUSEEVENTF_LEFTUP, 0, 0);
        std::process::exit(3);
    });

    let (tx, mut rx) = unbounded_channel();
    file_drag::enable(tx);
    let (release_tx, mut release_rx) = unbounded_channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel();
    let begins = Arc::new(AtomicI32::new(0));
    let count = begins.clone();
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut capture = InputCapture::new(Some(Backend::Windows), Default::default()).await.unwrap();
            capture.create(0, Position::Top).await.unwrap();
            ready_tx.send(()).unwrap();
            loop {
                tokio::select! {
                    e = capture.next() => {
                        if matches!(e, Some(Ok((_, input_capture::CaptureEvent::Begin)))) {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    _ = release_rx.recv() => capture.release().await.unwrap(),
                }
            }
        })
    });
    ready_rx.recv().unwrap();
    source_window();
    wait_for_idle_user();
    let mut before = POINT::default();
    unsafe { GetCursorPos(&mut before).unwrap() };
    let pause = || sleep(Duration::from_millis(500));
    let release = || {
        release_tx.send(()).unwrap();
        sleep(Duration::from_millis(100));
    };
    let mut failures = vec![];
    let mut check = |what: &str, ok: bool, info: String| {
        println!("{} {what} {info}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            failures.push(what.to_owned());
        }
    };

    // loading the shell for the first time takes a while
    let item: windows::core::Result<IShellItem> =
        unsafe { SHCreateItemFromParsingName(&HSTRING::from(file.as_os_str()), None::<&IBindCtx>) };
    drop(item);

    // 1. dropped on the other side
    *FILE.lock().unwrap() = Some(file.clone());
    drag_over_the_edge();
    pause();
    let events = drain(&mut rx);
    check("files known", files_in(&events) == Some((Position::Top, &file)), format!("{events:?}"));
    check("capture began", begins.load(Ordering::SeqCst) == 1, String::new());
    check("local drag ended", !DRAGGING.load(Ordering::SeqCst), String::new());
    check("nobody took the files", EFFECT.load(Ordering::SeqCst) == 0, String::new());
    check("button up for local programs", button_is_up(), String::new());
    check("window hidden", !file_drag::is_identifying(), String::new());
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
    pause();
    let events = drain(&mut rx);
    check("release noticed", matches!(events[..], [FileDrag::Released { .. }]), format!("{events:?}"));
    release();

    // 2. brought back
    drag_over_the_edge();
    pause();
    release();
    let events = drain(&mut rx);
    check("return cancels", matches!(events[..], [FileDrag::Files { .. }, FileDrag::Cancelled { .. }]), format!("{events:?}"));
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
    sleep(Duration::from_millis(50));
    check("nothing after that", drain(&mut rx).is_empty(), String::new());

    // 3. escape
    drag_over_the_edge();
    pause();
    escape();
    sleep(Duration::from_millis(50));
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
    sleep(Duration::from_millis(50));
    let events = drain(&mut rx);
    check("escape cancels", matches!(events[..], [FileDrag::Files { .. }, FileDrag::Cancelled { .. }]), format!("{events:?}"));
    release();

    // 4. released immediately, as when a remote pointer leaves this computer
    drag_over_the_edge();
    release_tx.send(()).unwrap();
    let start = std::time::Instant::now();
    while file_drag::is_identifying() && start.elapsed() < Duration::from_millis(600) {
        sleep(Duration::from_millis(5));
    }
    let waited = start.elapsed();
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
    pause();
    let events = drain(&mut rx);
    check("files known after leaving at once", files_in(&events).is_some(), format!("{waited:?} {events:?}"));
    check("nobody took them at the edge", EFFECT.load(Ordering::SeqCst) == 0, String::new());

    // 5. no files
    *FILE.lock().unwrap() = None;
    drag_over_the_edge();
    pause();
    let events = drain(&mut rx);
    check("nothing without files", events.is_empty(), format!("{events:?}"));
    check("button left alone", !button_is_up(), String::new());
    release();
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);

    unsafe {
        let _ = PostMessageW(Some(HWND(WINDOW.load(Ordering::SeqCst) as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        let _ = SetCursorPos(before.x, before.y);
    }
    check("file is still there", std::fs::read(&file).is_ok_and(|c| c == b"x"), String::new());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{failures:?}");
}
