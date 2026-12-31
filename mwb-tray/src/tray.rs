//! The tray icon. Keeps the service running and shows notifications.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::error::Error;
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lan_mouse_ipc::FrontendRequest;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, CREATE_NO_WINDOW};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO,
    NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK,
    NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::ipc::{Ipc, Message};
use crate::model::{percent, Model, Notice};
use crate::system;
use crate::text::{t, tf};
use crate::APP_NAME;

const WM_TRAY: u32 = WM_APP + 1;
const WM_SERVICE: u32 = WM_APP + 2;
const TIMER: usize = 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

const OPEN_FOLDER: usize = 1;
const SHARE_CLIPBOARD: usize = 2;
const SETTINGS: usize = 3;
const AUTOSTART: usize = 4;
const QUIT: usize = 5;

/// What a click on the current notification does.
#[derive(Clone)]
enum Click {
    Folder(PathBuf),
    Settings,
}

struct App {
    hwnd: HWND,
    icon: HICON,
    taskbar_created: u32,
    args: Vec<String>,
    port: u16,
    ipc: Ipc,
    inbox: Arc<Mutex<VecDeque<Message>>>,
    model: Model,
    tooltip: String,
    click: Option<Click>,
    service: Option<Child>,
    started: Option<Instant>,
    problem_shown: bool,
    welcomed: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Menus and dialogs run their own message loop, which calls the window
/// procedure again: never call one of them inside of `f`.
fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn run(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    // SAFETY: the mutex is held (leaked on purpose) until the process ends
    let running = unsafe {
        CreateMutexW(None, false, w!("better-mwb-tray"))?;
        GetLastError() == ERROR_ALREADY_EXISTS
    };
    if running {
        // started a second time: the user wants to see something
        start_window()?;
        return Ok(());
    }
    // also creates the configuration, once instead of in both processes
    let port = lan_mouse::config::Config::new()?.port();

    // SAFETY: window class and window are used on this thread only
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let icon = LoadIconW(Some(instance.into()), PCWSTR(1 as _))?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("better-mwb-tray"),
            hIcon: icon,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(windows::core::Error::from_win32().into());
        }
        // never shown, but a real window: message-only ones are not
        // told when the taskbar restarts or the session ends
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class.lpszClassName,
            &HSTRING::from(APP_NAME),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        let inbox: Arc<Mutex<VecDeque<Message>>> = Arc::default();
        let queue = inbox.clone();
        let target = hwnd.0 as isize;
        let ipc = Ipc::start(move |message| {
            queue.lock().unwrap().push_back(message);
            let _ = PostMessageW(Some(HWND(target as _)), WM_SERVICE, WPARAM(0), LPARAM(0));
        });
        let mut app = App {
            hwnd,
            icon,
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            args,
            port,
            ipc,
            inbox,
            model: Model::default(),
            tooltip: String::new(),
            click: None,
            service: None,
            started: None,
            problem_shown: false,
            welcomed: false,
        };
        app.add_icon();
        app.keep_service_running();
        APP.with(|a| *a.borrow_mut() = Some(app));
        SetTimer(Some(hwnd), TIMER, 2000, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let app = APP.with(|a| a.borrow_mut().take());
    if let Some(app) = app {
        app.stop();
    }
    Ok(())
}

fn start_window() -> std::io::Result<Child> {
    Command::new(std::env::current_exe()?).arg("settings").spawn()
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            // icon version 4: the event is in the low word, the position in wparam
            match lp.0 as u32 & 0xffff {
                WM_CONTEXTMENU => {
                    let x = wp.0 as u16 as i16 as i32;
                    let y = (wp.0 >> 16) as u16 as i16 as i32;
                    show_menu(hwnd, POINT { x, y });
                }
                NIN_SELECT | NIN_KEYSELECT => {
                    with_app(App::open_window);
                }
                NIN_BALLOONUSERCLICK => {
                    with_app(|app| match app.click.take() {
                        Some(Click::Folder(dir)) => system::open_folder(&dir),
                        Some(Click::Settings) => app.open_window(),
                        None => {}
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SERVICE => {
            with_app(App::service_messages);
            LRESULT(0)
        }
        WM_TIMER => {
            with_app(|app| {
                // the queue is not emptied if a message arrives while the app is in use
                app.service_messages();
                app.keep_service_running();
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            if with_app(|app| {
                let restarted = msg == app.taskbar_created;
                if restarted {
                    app.add_icon();
                }
                restarted
            }) == Some(true)
            {
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

fn show_menu(hwnd: HWND, at: POINT) {
    let Some(entries) = with_app(|app| app.menu()) else {
        return;
    };
    // SAFETY: the menu is destroyed after it was used
    let command = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (id, flags, text) in entries {
            let _ = AppendMenuW(menu, flags, id, &HSTRING::from(text));
        }
        let _ = SetMenuDefaultItem(menu, SETTINGS as u32, 0);
        // otherwise the menu stays open when the user clicks somewhere else
        let _ = SetForegroundWindow(hwnd);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        let command = TrackPopupMenuEx(menu, flags.0, at.x, at.y, hwnd, None);
        let _ = DestroyMenu(menu);
        command.0 as usize
    };
    with_app(|app| app.command(command));
}

impl App {
    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    fn add_icon(&mut self) {
        let mut data = self.data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = self.icon;
        self.tooltip = self.status();
        copy(&self.tooltip, &mut data.szTip);
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `data` is valid and its size is set
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                // the taskbar is not ready yet, it sends `TaskbarCreated`
                log::warn!("could not add the tray icon");
            }
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }

    fn update_tooltip(&mut self) {
        let status = self.status();
        if status != self.tooltip {
            let mut data = self.data();
            data.uFlags = NIF_TIP | NIF_SHOWTIP;
            copy(&status, &mut data.szTip);
            self.tooltip = status;
            // SAFETY: see `add_icon`
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    fn notify(&mut self, title: &str, text: &str, warning: bool, click: Click) {
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = if warning { NIIF_WARNING } else { NIIF_INFO };
        copy(title, &mut data.szInfoTitle);
        copy(text, &mut data.szInfo);
        self.click = Some(click);
        // SAFETY: see `add_icon`
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// One line about what is going on.
    fn status(&self) -> String {
        if !self.model.connected {
            return t("Başlatılıyor…", "Starting…").into();
        }
        if let Some(transfer) = self.model.running_transfer() {
            let percent = percent(transfer).to_string();
            let args = [transfer.peer.as_str(), &percent];
            return if transfer.incoming {
                tf("{} dosya gönderiyor: %{}", "Receiving from {}: {}%", &args)
            } else {
                tf("{} için gönderiliyor: %{}", "Sending to {}: {}%", &args)
            };
        }
        let names = self.model.connected_names();
        if names.is_empty() {
            t("Bağlı bilgisayar yok", "No computer connected").into()
        } else {
            tf("Bağlı: {}", "Connected: {}", &[&names.join(", ")])
        }
    }

    fn menu(&self) -> Vec<(usize, MENU_ITEM_FLAGS, String)> {
        let check = |on| if on { MF_CHECKED } else { MF_UNCHECKED };
        let enabled = |on| if on { MF_ENABLED } else { MF_GRAYED };
        let share = self.model.share.as_ref();
        let item = |id, flags, tr, en| (id, MF_STRING | flags, t(tr, en).to_owned());
        let separator = || (0, MF_SEPARATOR, String::new());
        // `&` would underline the next character
        let status = self.status().replace('&', "&&");
        vec![
            (0, MF_STRING | MF_GRAYED, status),
            separator(),
            item(
                OPEN_FOLDER,
                enabled(share.is_some()),
                "Gelen dosyaları aç",
                "Open received files",
            ),
            item(
                SHARE_CLIPBOARD,
                enabled(share.is_some()) | check(share.is_some_and(|s| s.clipboard)),
                "Panoyu paylaş",
                "Share the clipboard",
            ),
            separator(),
            item(SETTINGS, MF_ENABLED, "Bilgisayarlar ve ayarlar…", "Computers and settings…"),
            item(
                AUTOSTART,
                check(system::starts_with_windows()),
                "Windows açılınca başlat",
                "Start with Windows",
            ),
            separator(),
            item(QUIT, MF_ENABLED, "Çık", "Quit"),
        ]
    }

    fn command(&mut self, command: usize) {
        match command {
            OPEN_FOLDER => {
                if let Some(share) = &self.model.share {
                    system::open_folder(&share.download_dir);
                }
            }
            SHARE_CLIPBOARD => {
                if let Some(share) = &self.model.share {
                    self.ipc.send(FrontendRequest::ShareClipboard(!share.clipboard));
                }
            }
            SETTINGS => self.open_window(),
            AUTOSTART => system::set_start_with_windows(!system::starts_with_windows()),
            // SAFETY: posts a message to our own window
            QUIT => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            _ => {}
        }
    }

    /// The window is a separate process, which brings an existing one to the front.
    fn open_window(&mut self) {
        if let Err(e) = start_window() {
            log::error!("could not open the window: {e}");
        }
    }

    fn service_messages(&mut self) {
        loop {
            let message = self.inbox.lock().unwrap().pop_front();
            match message {
                None => break,
                Some(Message::Disconnected) => self.model.disconnected(),
                Some(Message::Event(event)) => {
                    if let Some(notice) = self.model.apply(event) {
                        self.show_notice(notice);
                    }
                }
            }
        }
        if self.model.share.is_some() {
            self.problem_shown = false;
            if !self.welcomed {
                self.welcomed = true;
                // nothing works before another computer was added
                if self.model.clients.is_empty() && self.model.authorized.is_empty() {
                    self.open_window();
                }
            }
        }
        self.update_tooltip();
    }

    fn show_notice(&mut self, notice: Notice) {
        match notice {
            Notice::Received { peer, files, roots } => {
                let Some(share) = &self.model.share else { return };
                let dir = share.download_dir.clone();
                let title = tf("{} dosya gönderdi", "Files from {}", &[&peer]);
                let first = roots
                    .first()
                    .and_then(|r| r.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let text = if files == 1 && roots.len() == 1 {
                    tf("{}. Açmak için tıkla.", "{}. Click to open the folder.", &[&first])
                } else {
                    tf(
                        "{} ve diğerleri, toplam {} dosya. Klasörü açmak için tıkla.",
                        "{} and more, {} files in total. Click to open the folder.",
                        &[&first, &files.to_string()],
                    )
                };
                self.notify(&title, &text, false, Click::Folder(dir));
            }
            Notice::TransferFailed { peer, incoming } => {
                let title = t("Dosyalar aktarılamadı", "Files were not transferred");
                let text = if incoming {
                    tf(
                        "{} göndermeyi tamamlayamadı. Yarım kalan dosyalar silindi.",
                        "{} did not finish sending. Incomplete files were deleted.",
                        &[&peer],
                    )
                } else {
                    tf(
                        "{} dosyaları almadı. Orada program açık mı ve bu bilgisayara izin verilmiş mi?",
                        "{} did not receive the files. Is the program running there, and is this computer allowed?",
                        &[&peer],
                    )
                };
                self.notify(title, &text, true, Click::Settings);
            }
            Notice::Attempt => self.notify(
                t("Yeni bir bilgisayar bağlanmak istiyor", "A new computer wants to connect"),
                t(
                    "Tanıyorsan izin vermek için tıkla. Tanımıyorsan bir şey yapmana gerek yok.",
                    "Click to allow it if you know it. Otherwise there is nothing to do.",
                ),
                false,
                Click::Settings,
            ),
        }
    }

    fn keep_service_running(&mut self) {
        if let Some(service) = &mut self.service {
            match service.try_wait() {
                Ok(None) => return,
                result => log::warn!("the service ended: {result:?}"),
            }
            self.service = None;
            let quickly = self.started.is_some_and(|s| s.elapsed() < Duration::from_secs(20));
            if quickly && !self.problem_shown {
                self.problem_shown = true;
                self.report_service_problem();
            }
        }
        let recently = self.started.is_some_and(|s| s.elapsed() < Duration::from_secs(5));
        if self.model.connected || recently || lan_mouse_ipc::is_service_running() {
            return;
        }
        self.started = Some(Instant::now());
        let service = std::env::current_exe().and_then(|exe| {
            Command::new(exe)
                .args(&self.args)
                .arg("daemon")
                .creation_flags(CREATE_NO_WINDOW.0)
                .spawn()
        });
        match service {
            Ok(service) => self.service = Some(service),
            Err(e) => log::error!("could not start the service: {e}"),
        }
    }

    fn report_service_problem(&mut self) {
        let port = self.port.to_string();
        let in_use = UdpSocket::bind(("0.0.0.0", self.port))
            .is_err_and(|e| e.kind() == ErrorKind::AddrInUse);
        let text = if in_use {
            tf(
                "{} numaralı portu başka bir program kullanıyor, büyük olasılıkla Lan Mouse. Onu kapatınca kendiliğinden başlar.",
                "Port {} is used by another program, most likely Lan Mouse. This one starts as soon as you close it.",
                &[&port],
            )
        } else {
            t(
                "Yeniden deneniyor. Sorun sürerse günlük dosyasına bak: %LOCALAPPDATA%\\better-mwb\\logs",
                "Trying again. If this continues, see the log in %LOCALAPPDATA%\\better-mwb\\logs",
            )
            .into()
        };
        let title = t("Fare ve klavye paylaşılamıyor", "Mouse and keyboard are not shared");
        self.notify(title, &text, true, Click::Settings);
    }

    fn stop(mut self) {
        // SAFETY: the icon was added with the same window and id
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data()) };
        crate::window::close();
        self.ipc.send(FrontendRequest::Shutdown);
        if let Some(service) = &mut self.service {
            // it releases pressed keys and deletes incomplete files
            for _ in 0..50 {
                if !matches!(service.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            log::warn!("the service does not react");
            let _ = service.kill();
        }
    }
}

/// Copy a string to a fixed size field, null terminated and never cut
/// in the middle of a character.
fn copy(text: &str, field: &mut [u16]) {
    let mut len = 0;
    for c in text.chars() {
        if len + c.len_utf16() >= field.len() {
            break;
        }
        len += c.encode_utf16(&mut field[len..]).len();
    }
    field[len] = 0;
}

#[cfg(test)]
mod tests {
    use super::copy;

    #[test]
    fn long_texts_are_cut_between_characters() {
        let mut field = [7u16; 5];
        copy("abc🙂", &mut field);
        assert_eq!(field, [97, 98, 99, 0, 7]);
        copy("ab🙂x", &mut field);
        assert_eq!(field[4], 0);
        assert_eq!(String::from_utf16(&field[..4]).unwrap(), "ab🙂");
    }
}
