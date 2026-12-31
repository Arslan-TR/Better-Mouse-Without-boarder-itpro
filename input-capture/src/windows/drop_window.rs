//! The window that finds out which files are dragged, see [`crate::file_drag`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINTL, WPARAM};
use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, OleInitialize,
    RegisterDragDrop, ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTUP, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics, HWND_TOPMOST,
    KillTimer, LWA_ALPHA, MSG, PostMessageW, RegisterClassW, SM_SWAPBUTTON, SMTO_ABORTIFHUNG,
    SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SendMessageTimeoutW, SetLayeredWindowAttributes,
    SetTimer, SetWindowPos, ShowWindow, WM_APP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Ref, implement, w};

use crate::Position;
use crate::file_drag::{FileDrag, enabled, report};

/// Marks input that was generated here, the hooks have to let it through.
pub(super) const TAG: usize = 0x6d77_6264;

const SIZE: i32 = 64;
const WM_IDENTIFY: u32 = WM_APP + 1;
const WM_FINISH: u32 = WM_APP + 2;
const TIMER: usize = 1;
const TIMER_INTERVAL: u32 = 25;
/// a drag that did not show up after this many intervals is none of files
const MAX_ATTEMPTS: u32 = 12;

static WINDOW: AtomicUsize = AtomicUsize::new(0);
static ID: AtomicU32 = AtomicU32::new(0);
static POSITION: AtomicU32 = AtomicU32::new(0);
static ATTEMPTS: AtomicU32 = AtomicU32::new(0);
/// the next drag that enters the window is the one that is looked for
static IDENTIFYING: AtomicBool = AtomicBool::new(false);
/// The window is shown. It stays until the local drag has ended.
static SHOWN: AtomicBool = AtomicBool::new(false);
static EMULATED: AtomicBool = AtomicBool::new(false);
static CARRYING: AtomicBool = AtomicBool::new(false);

const POSITIONS: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

pub(crate) fn is_identifying() -> bool {
    SHOWN.load(Ordering::SeqCst)
}

/// Whether files are carried to the other computer right now.
pub(super) fn is_carrying() -> bool {
    CARRYING.load(Ordering::SeqCst)
}

/// The pointer crosses the edge at `point` (physical pixels) with the left
/// button down. Returns once the window is there: the button may be released
/// at any time from now on, which must not drop the files on something else.
pub(super) fn crossing(pos: Position, point: (i32, i32), emulated: bool) -> Option<u32> {
    if !enabled() {
        return None;
    }
    let window = window()?;
    let id = ID.fetch_add(1, Ordering::SeqCst) + 1;
    let index = POSITIONS.iter().position(|p| *p == pos)?;
    POSITION.store(index as u32, Ordering::SeqCst);
    ATTEMPTS.store(0, Ordering::SeqCst);
    EMULATED.store(emulated, Ordering::SeqCst);
    CARRYING.store(false, Ordering::SeqCst);
    IDENTIFYING.store(true, Ordering::SeqCst);
    SHOWN.store(true, Ordering::SeqCst);
    // The hook that calls this has to return soon, Windows skips slow ones.
    let (x, y) = (WPARAM(point.0 as usize), LPARAM(point.1 as isize));
    let shown = unsafe { SendMessageTimeoutW(window, WM_IDENTIFY, x, y, SMTO_ABORTIFHUNG, 100, None) };
    if shown.0 == 0 {
        log::warn!("could not find out what is dragged");
        IDENTIFYING.store(false, Ordering::SeqCst);
        SHOWN.store(false, Ordering::SeqCst);
        return None;
    }
    Some(id)
}

pub(super) fn released(id: u32) {
    CARRYING.store(false, Ordering::SeqCst);
    report(FileDrag::Released { id });
}

pub(super) fn escaped(id: u32) {
    CARRYING.store(false, Ordering::SeqCst);
    report(FileDrag::Escaped { id });
}

pub(super) fn cancelled(id: u32) {
    CARRYING.store(false, Ordering::SeqCst);
    report(FileDrag::Cancelled { id });
}

/// Starts the thread of the window. Has to happen ahead
/// of time, a drag can not wait for it.
pub(super) fn prepare() {
    if !enabled() {
        return;
    }
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::SeqCst) {
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("file-drag".into())
            .spawn(move || {
                if let Err(e) = run(tx) {
                    log::warn!("files can not be dragged to other devices: {e}");
                }
            });
        if started.is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

fn window() -> Option<HWND> {
    let window = WINDOW.load(Ordering::SeqCst);
    (window != 0).then_some(HWND(window as _))
}

fn run(ready: mpsc::Sender<()>) -> windows::core::Result<()> {
    unsafe {
        // positions are given in physical pixels
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        OleInitialize(None)?;
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("lan-mouse-file-drag"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(windows::core::Error::from_win32());
        }
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            class.lpszClassName,
            w!(""),
            WS_POPUP,
            0,
            0,
            SIZE,
            SIZE,
            None,
            None,
            Some(instance),
            None,
        )?;
        // invisible, but unlike with 0 it still receives the pointer
        SetLayeredWindowAttributes(window, Default::default(), 1, LWA_ALPHA)?;
        let target: IDropTarget = Target.into();
        RegisterDragDrop(window, &target)?;
        WINDOW.store(window.0 as usize, Ordering::SeqCst);
        let _ = ready.send(());
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_IDENTIFY => {
            let (x, y) = (wparam.0 as i32 - SIZE / 2, lparam.0 as i32 - SIZE / 2);
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            unsafe {
                let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, SIZE, SIZE, flags);
                SetTimer(Some(window), TIMER, TIMER_INTERVAL, None);
            }
            LRESULT(1)
        }
        WM_TIMER => {
            if ATTEMPTS.fetch_add(1, Ordering::SeqCst) >= MAX_ATTEMPTS {
                finish(window);
            } else if IDENTIFYING.load(Ordering::SeqCst) {
                // The pointer does not move while the input is captured, but the
                // source of the drag only looks for a new target when it does.
                nudge();
            }
            LRESULT(0)
        }
        WM_FINISH => {
            // End the local drag: the hook keeps the real release from it. The
            // target accepts nothing, so this cancels it.
            let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
            // injected buttons are physical ones
            let up = if swapped {
                MOUSEEVENTF_RIGHTUP
            } else {
                MOUSEEVENTF_LEFTUP
            };
            send_input(&[(up, 0, 0)]);
            // the source needs a moment to notice
            ATTEMPTS.store(MAX_ATTEMPTS - 3, Ordering::SeqCst);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}

fn finish(window: HWND) {
    IDENTIFYING.store(false, Ordering::SeqCst);
    SHOWN.store(false, Ordering::SeqCst);
    unsafe {
        let _ = KillTimer(Some(window), TIMER);
        let _ = ShowWindow(window, SW_HIDE);
    }
}

fn nudge() {
    // away from the edge and back
    let (dx, dy) = match POSITIONS[POSITION.load(Ordering::SeqCst) as usize] {
        Position::Left => (1, 0),
        Position::Right => (-1, 0),
        Position::Top => (0, 1),
        Position::Bottom => (0, -1),
    };
    send_input(&[(MOUSEEVENTF_MOVE, dx, dy), (MOUSEEVENTF_MOVE, -dx, -dy)]);
}

fn send_input(events: &[(MOUSE_EVENT_FLAGS, i32, i32)]) {
    let inputs: Vec<INPUT> = events
        .iter()
        .map(|&(flags, dx, dy)| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    dwFlags: flags,
                    dwExtraInfo: TAG,
                    ..Default::default()
                },
            },
        })
        .collect();
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

#[implement(IDropTarget)]
struct Target;

/// Nothing is ever accepted: the source would believe that the
/// files were taken, and may delete them if they are moved.
#[allow(non_snake_case)]
impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        if !IDENTIFYING.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let paths = data.as_ref().map(dragged_files).unwrap_or_default();
        log::debug!("{} file(s) dragged over the edge", paths.len());
        if paths.is_empty() {
            // text, a virtual file, ...: stays in the program it belongs to
            ATTEMPTS.store(MAX_ATTEMPTS, Ordering::SeqCst);
            return Ok(());
        }
        CARRYING.store(true, Ordering::SeqCst);
        report(FileDrag::Files {
            id: ID.load(Ordering::SeqCst),
            pos: POSITIONS[POSITION.load(Ordering::SeqCst) as usize],
            paths,
            emulated: EMULATED.load(Ordering::SeqCst),
        });
        // not from here, the source waits for this call
        let window = HWND(WINDOW.load(Ordering::SeqCst) as _);
        unsafe { PostMessageW(Some(window), WM_FINISH, WPARAM(0), LPARAM(0)) }
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn Drop(
        &self,
        _data: Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }
}

fn dragged_files(data: &IDataObject) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    // SAFETY: the medium is an HDROP because that was asked for, it is
    // released once after the last use
    unsafe {
        let Ok(mut medium) = data.GetData(&format) else {
            return vec![];
        };
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let paths = (0..count)
            .filter_map(|i| {
                let mut name = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let len = DragQueryFileW(drop, i, Some(&mut name)) as usize;
                (len > 0).then(|| std::ffi::OsString::from_wide(&name[..len]).into())
            })
            .collect();
        ReleaseStgMedium(&mut medium);
        paths
    }
}
