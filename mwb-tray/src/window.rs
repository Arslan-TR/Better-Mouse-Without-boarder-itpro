//! The settings window: which computers work together, and what they share.

use std::error::Error;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Button, CentralPanel, Color32, ComboBox, CornerRadius, FontData, FontDefinitions,
    FontFamily, FontId, Frame, Layout, Margin, ProgressBar, Response, RichText, ScrollArea, Stroke,
    TextEdit, TextStyle, Theme, Ui, Vec2, ViewportBuilder, WidgetText,
};
use lan_mouse_ipc::{ClientHandle, FrontendRequest, Position, Transfer, TransferState, DEFAULT_PORT};
use windows::core::HSTRING;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, PostMessageW, SetForegroundWindow, ShowWindow, SW_RESTORE, WM_CLOSE,
};

use crate::ipc::{Ipc, Message};
use crate::model::{client_name, link, parse_address, percent, short_code, Link, Model};
use crate::system;
use crate::text::{size, t, tf};
use crate::APP_NAME;

const SIDES: [Position; 4] = [Position::Left, Position::Right, Position::Top, Position::Bottom];

pub fn run() -> Result<(), Box<dyn Error>> {
    let title = window_title();
    // SAFETY: the title is null terminated
    unsafe {
        if let Ok(window) = FindWindowW(None, &HSTRING::from(title.as_str())) {
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            let _ = SetForegroundWindow(window);
            return Ok(());
        }
    }
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(&title)
            .with_icon(icon())
            .with_inner_size([500.0, 700.0])
            .with_min_inner_size([360.0, 360.0]),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        &title,
        options,
        Box::new(|cc| {
            setup_style(&cc.egui_ctx);
            // for screenshots
            match std::env::var("BETTER_MWB_THEME").as_deref() {
                Ok("light") => cc.egui_ctx.set_theme(Theme::Light),
                Ok("dark") => cc.egui_ctx.set_theme(Theme::Dark),
                _ => {}
            }
            Ok(Box::new(Window::new(&cc.egui_ctx)))
        }),
    )?;
    Ok(())
}

/// The largest image of the icon file, which is stored as PNG.
fn icon() -> egui::IconData {
    let file = include_bytes!("../assets/icon.ico");
    let entry = &file[6 + 16 * (file[4] as usize - 1)..][..16];
    let field = |i: usize| u32::from_le_bytes(entry[i..i + 4].try_into().unwrap()) as usize;
    let png = &file[field(12)..][..field(8)];
    eframe::icon_data::from_png_bytes(png).unwrap_or_default()
}

/// Close the window, no matter who started it.
pub fn close() {
    // SAFETY: the title is null terminated
    unsafe {
        if let Ok(window) = FindWindowW(None, &HSTRING::from(window_title())) {
            let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn window_title() -> String {
    format!("{APP_NAME} – {}", t("Ayarlar", "Settings"))
}

#[derive(Clone, Copy)]
struct Colors {
    accent: Color32,
    on_accent: Color32,
    quiet: Color32,
    muted: Color32,
    danger: Color32,
    good: Color32,
    card: Color32,
    attention: Color32,
}

fn accent(dark: bool) -> (Color32, Color32) {
    if dark {
        (Color32::from_rgb(45, 212, 191), Color32::from_rgb(6, 40, 36))
    } else {
        (Color32::from_rgb(15, 118, 110), Color32::WHITE)
    }
}

fn colors(ui: &Ui) -> Colors {
    let c = Color32::from_rgb;
    let (accent, on_accent) = accent(ui.visuals().dark_mode);
    if ui.visuals().dark_mode {
        Colors {
            accent,
            on_accent,
            quiet: c(58, 62, 66),
            muted: c(168, 174, 180),
            danger: c(255, 138, 128),
            good: c(74, 222, 128),
            card: c(40, 43, 46),
            attention: c(66, 52, 20),
        }
    } else {
        Colors {
            accent,
            on_accent,
            quiet: c(226, 230, 233),
            muted: c(88, 96, 104),
            danger: c(185, 28, 28),
            good: c(21, 128, 61),
            card: Color32::WHITE,
            attention: c(255, 243, 209),
        }
    }
}

fn setup_style(ctx: &egui::Context) {
    // the font of Windows, the built-in one stays as fallback
    let mut fonts = FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or("C:\\Windows".into()) + "\\Fonts\\";
    let bold = FontFamily::Name("bold".into());
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    fonts.families.insert(bold.clone(), fallback);
    for (file, family) in [
        ("segoeui.ttf", FontFamily::Proportional),
        ("seguisb.ttf", bold.clone()),
        ("consola.ttf", FontFamily::Monospace),
    ] {
        if let Ok(data) = std::fs::read(format!("{dir}{file}")) {
            fonts
                .font_data
                .insert(file.into(), Arc::new(FontData::from_owned(data)));
            fonts.families.get_mut(&family).unwrap().insert(0, file.into());
        }
    }
    ctx.set_fonts(fonts);
    for theme in [Theme::Light, Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            style.text_styles = [
                (TextStyle::Heading, FontId::new(17.0, bold.clone())),
                (TextStyle::Name("strong".into()), FontId::new(15.0, bold.clone())),
                (TextStyle::Body, FontId::proportional(15.0)),
                (TextStyle::Button, FontId::proportional(15.0)),
                (TextStyle::Small, FontId::proportional(13.0)),
                (TextStyle::Monospace, FontId::monospace(13.0)),
            ]
            .into();
            style.spacing.item_spacing = Vec2::new(8.0, 6.0);
            style.spacing.button_padding = Vec2::new(12.0, 6.0);
            style.spacing.interact_size.y = 32.0;
            let v = &mut style.visuals;
            if theme == Theme::Light {
                v.panel_fill = Color32::from_rgb(244, 246, 247);
                v.override_text_color = Some(Color32::from_rgb(24, 28, 32));
                v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(140, 148, 156));
            } else {
                v.panel_fill = Color32::from_rgb(28, 30, 32);
                v.override_text_color = Some(Color32::from_rgb(236, 238, 240));
                v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(120, 128, 134));
            }
            let (accent, on_accent) = accent(theme == Theme::Dark);
            v.selection.bg_fill = accent;
            v.selection.stroke = Stroke::new(1.0, on_accent);
            for w in [
                &mut v.widgets.noninteractive,
                &mut v.widgets.inactive,
                &mut v.widgets.hovered,
                &mut v.widgets.active,
                &mut v.widgets.open,
            ] {
                w.corner_radius = CornerRadius::same(6);
                w.expansion = 0.0;
            }
        });
    }
}

struct Removed {
    request: FrontendRequest,
    name: String,
    at: Instant,
}

struct Window {
    model: Model,
    messages: Receiver<Message>,
    ipc: Ipc,
    adding: bool,
    address: String,
    address_error: bool,
    side: Option<Position>,
    /// name for the device that waits for a decision
    pending_name: String,
    ignored: Vec<String>,
    removed: Option<Removed>,
    copied: Option<Instant>,
    picker: Option<Receiver<Option<std::path::PathBuf>>>,
    this_computer: (String, Option<String>),
    started: Instant,
}

impl Window {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, messages) = channel();
        let ctx = ctx.clone();
        let ipc = Ipc::start(move |message| {
            let _ = tx.send(message);
            ctx.request_repaint();
        });
        Self::with(ipc, messages)
    }

    fn with(ipc: Ipc, messages: Receiver<Message>) -> Self {
        Self {
            model: Model::default(),
            messages,
            ipc,
            adding: false,
            address: String::new(),
            address_error: false,
            side: None,
            pending_name: String::new(),
            ignored: vec![],
            removed: None,
            copied: None,
            picker: None,
            this_computer: (
                system::computer_name(),
                system::local_ip().map(|ip| ip.to_string()),
            ),
            started: Instant::now(),
        }
    }

    fn receive(&mut self) {
        while let Ok(message) = self.messages.try_recv() {
            match message {
                Message::Disconnected => self.model.disconnected(),
                Message::Event(event) => {
                    self.model.apply(event);
                }
            }
        }
        if let Some(picker) = &self.picker {
            match picker.try_recv() {
                Ok(dir) => {
                    self.picker = None;
                    if let Some(dir) = dir {
                        self.ipc.send(FrontendRequest::SetDownloadDir(dir));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.picker = None,
                Err(_) => {}
            }
        }
        if self.removed.as_ref().is_some_and(|r| r.at.elapsed() > Duration::from_secs(10)) {
            self.removed = None;
        }
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }
}

impl Window {
    fn show(&mut self, ui: &mut Ui) {
        self.receive();
        let background = Frame::new()
            .fill(ui.visuals().panel_fill)
            .inner_margin(Margin::symmetric(0, 0));
        CentralPanel::default().frame(background).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                Frame::new().inner_margin(Margin::symmetric(20, 16)).show(ui, |ui| {
                    if !self.model.connected || self.model.share.is_none() {
                        self.waiting(ui);
                        return;
                    }
                    self.problems(ui);
                    let deciding = self.pending(ui);
                    self.computers(ui, deciding);
                    ui.add_space(18.0);
                    self.sharing(ui);
                    ui.add_space(18.0);
                    self.controllers(ui);
                    ui.add_space(18.0);
                    self.this_computer(ui);
                });
            });
        });
        // running out of time: undo, "copied"
        if self.removed.is_some() || self.copied.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }
}

// ---- building blocks

/// The one thing to do next, at most one is visible.
fn primary(ui: &mut Ui, text: &str) -> Response {
    let c = colors(ui);
    let text = RichText::new(text).color(c.on_accent).text_style(TextStyle::Name("strong".into()));
    ui.add(Button::new(text).fill(c.accent).stroke(Stroke::NONE))
}

fn secondary(ui: &mut Ui, text: &str) -> Response {
    let fill = colors(ui).quiet;
    ui.add(Button::new(text).fill(fill).stroke(Stroke::NONE))
}

/// Without a background until the pointer is over it.
fn plain(ui: &mut Ui, text: &str) -> Response {
    ui.add(Button::new(text).frame_when_inactive(false).stroke(Stroke::NONE))
}

/// One of a few options that are all visible. The chosen one is outlined, a
/// filled one would look like the button for the next step.
fn choice(ui: &mut Ui, chosen: bool, enabled: bool, text: &str) -> Response {
    let c = colors(ui);
    let (width, color) = if chosen { (2.0, c.accent) } else { (1.0, c.muted.gamma_multiply(0.5)) };
    let text = if chosen {
        RichText::new(text).text_style(TextStyle::Name("strong".into()))
    } else {
        RichText::new(text)
    };
    let button = Button::new(text).fill(Color32::TRANSPARENT).stroke(Stroke::new(width, color));
    let response = ui.add_enabled(enabled, button);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, chosen, "")
    });
    response
}

fn remove(ui: &mut Ui, text: &str) -> Response {
    let text = RichText::new(text).color(colors(ui).danger);
    ui.add(Button::new(text).frame_when_inactive(false).stroke(Stroke::NONE))
}

fn strong(ui: &mut Ui, text: impl Into<String>) -> Response {
    let text = RichText::new(text).text_style(TextStyle::Name("strong".into()));
    ui.add(egui::Label::new(text).truncate())
}

fn muted(ui: &mut Ui, text: impl Into<String>) -> Response {
    let text = RichText::new(text).text_style(TextStyle::Small).color(colors(ui).muted);
    ui.add(egui::Label::new(text).wrap())
}

fn heading(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).heading()));
}

fn card<R>(ui: &mut Ui, fill: Color32, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(fill)
        .corner_radius(8)
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Name and details on the left, actions on the right.
fn row(ui: &mut Ui, left: impl FnOnce(&mut Ui), right: impl FnOnce(&mut Ui)) {
    let size = Vec2::new(ui.available_width(), 0.0); // as high as necessary
    ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Min), |ui| {
        right(ui);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            left(ui)
        });
    });
}

fn side_name(pos: Position) -> &'static str {
    match pos {
        Position::Left => t("Solda", "Left"),
        Position::Right => t("Sağda", "Right"),
        Position::Top => t("Üstte", "Above"),
        Position::Bottom => t("Altta", "Below"),
    }
}

fn edge_name(pos: Position) -> &'static str {
    match pos {
        Position::Left => t("sol", "left"),
        Position::Right => t("sağ", "right"),
        Position::Top => t("üst", "top"),
        Position::Bottom => t("alt", "bottom"),
    }
}

// ---- sections

impl Window {
    fn waiting(&mut self, ui: &mut Ui) {
        let running = self.started.elapsed() < Duration::from_secs(6);
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            if running {
                ui.spinner();
                ui.label(t("Başlatılıyor…", "Starting…"));
            } else {
                heading(ui, t("Program çalışmıyor", "The program is not running"));
                ui.label(t(
                    "Saatin yanındaki simge yoksa programı yeniden başlat. Simge varsa başka bir program, örneğin Lan Mouse, aynı portu kullanıyor olabilir: onu kapat.",
                    "Start the program again if its icon is not next to the clock. Otherwise another program, for example Lan Mouse, may be using the same port: close it.",
                ));
            }
        });
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }

    fn problems(&mut self, ui: &mut Ui) {
        let mut problems = vec![];
        if self.model.capture == Some(lan_mouse_ipc::Status::Disabled) {
            problems.push((
                t(
                    "Bu bilgisayarın faresi ve klavyesi paylaşılmıyor.",
                    "Mouse and keyboard of this computer are not shared.",
                ),
                FrontendRequest::EnableCapture,
            ));
        }
        if self.model.emulation == Some(lan_mouse_ipc::Status::Disabled) {
            problems.push((
                t(
                    "Diğer bilgisayarlar bunu kontrol edemiyor.",
                    "Other computers can not control this one.",
                ),
                FrontendRequest::EnableEmulation,
            ));
        }
        let fill = colors(ui).attention;
        for (text, request) in problems {
            card(ui, fill, |ui| {
                ui.label(text);
                if secondary(ui, t("Yeniden dene", "Try again")).clicked() {
                    self.ipc.send(request);
                }
            });
            ui.add_space(8.0);
        }
        if let Some(error) = self.model.error.clone() {
            card(ui, fill, |ui| {
                ui.label(tf("Bu yapılamadı: {}", "This did not work: {}", &[&error]));
                if plain(ui, t("Kapat", "Dismiss")).clicked() {
                    self.model.error = None;
                }
            });
            ui.add_space(8.0);
        }
    }

    /// Returns whether there is something to decide.
    fn pending(&mut self, ui: &mut Ui) -> bool {
        self.model.pending.retain(|fp| !self.ignored.contains(fp));
        let Some(fingerprint) = self.model.pending.first().cloned() else {
            return false;
        };
        let fill = colors(ui).attention;
        card(ui, fill, |ui| {
            heading(
                ui,
                t("Yeni bir bilgisayar bağlanmak istiyor", "A new computer wants to connect"),
            );
            ui.label(t(
                "Aşağıdaki kod, diğer bilgisayarda bu pencerenin en altında yazan kodla aynıysa izin ver. İzin verdiğin bilgisayar buradaki fareyi ve klavyeyi kullanabilir.",
                "Allow it if this code is the same as the one at the bottom of this window on the other computer. A computer you allow can use mouse and keyboard here.",
            ));
            ui.add(egui::Label::new(RichText::new(&fingerprint).monospace()).wrap());
            let label = ui.label(t("Bu bilgisayara bir ad ver", "Give this computer a name"));
            let edit = TextEdit::singleline(&mut self.pending_name)
                .hint_text(t("örneğin OFIS-PC", "for example OFFICE-PC"))
                .margin(Margin::symmetric(8, 6));
            ui.add(edit)
                .labelled_by(label.id);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let name = self.pending_name.trim().to_owned();
                let allow = ui
                    .add_enabled_ui(!name.is_empty(), |ui| primary(ui, t("İzin ver", "Allow")))
                    .inner;
                if allow.clicked() {
                    let request = FrontendRequest::AuthorizeKey(name, fingerprint.clone());
                    self.ipc.send(request);
                    self.pending_name.clear();
                }
                if plain(ui, t("Yok say", "Ignore")).clicked() {
                    self.ignored.push(fingerprint.clone());
                    self.pending_name.clear();
                }
            });
        });
        ui.add_space(18.0);
        true
    }

    fn computers(&mut self, ui: &mut Ui, deciding: bool) {
        heading(ui, t("Buradan geçilen bilgisayarlar", "Computers you can move to"));
        muted(
            ui,
            t(
                "Fareyi ekranın kenarına götürünce o taraftaki bilgisayara geçersin.",
                "Move the pointer to the edge of the screen to continue on the computer next to it.",
            ),
        );
        let clients: Vec<_> = self
            .model
            .clients
            .iter()
            .map(|(handle, client)| (*handle, client.clone()))
            .collect();
        for (handle, client) in &clients {
            ui.add_space(2.0);
            let fill = colors(ui).card;
            card(ui, fill, |ui| self.computer(ui, *handle, client));
        }
        if let Some(removed) = &self.removed {
            let mut undo = false;
            ui.horizontal(|ui| {
                muted(ui, tf("{} kaldırıldı.", "{} was removed.", &[&removed.name]));
                undo = plain(ui, t("Geri al", "Undo")).clicked();
            });
            if undo {
                self.ipc.send(self.removed.take().unwrap().request);
            }
        }
        ui.add_space(4.0);
        if self.adding || clients.is_empty() && self.removed.is_none() {
            self.add_form(ui, deciding, !clients.is_empty());
        } else if secondary(ui, t("Başka bilgisayar ekle", "Add another computer")).clicked() {
            self.adding = true;
        }
    }

    fn computer(
        &mut self,
        ui: &mut Ui,
        handle: ClientHandle,
        client: &(lan_mouse_ipc::ClientConfig, lan_mouse_ipc::ClientState),
    ) {
        let (config, state) = client;
        let name = client_name(client);
        let c = colors(ui);
        let edge = edge_name(config.pos);
        let (status, color) = match link(state) {
            Link::Connected => (t("Bağlı", "Connected").to_owned(), c.good),
            Link::NotYet => (
                tf(
                    "Henüz bağlı değil. Fareyi {} kenara götürünce bağlanır.",
                    "Not connected yet. Move the pointer to the {} edge to connect.",
                    &[edge],
                ),
                c.muted,
            ),
            Link::NoAddress => (
                t(
                    "Bu adla bir bilgisayar bulunamadı. Açık mı, adı doğru mu? IP adresiyle de ekleyebilirsin.",
                    "No computer with this name was found. Is it on, is the name correct? You can also add it by IP address.",
                )
                .to_owned(),
                c.danger,
            ),
            Link::Off => (t("Kapalı", "Turned off").to_owned(), c.muted),
        };
        row(
            ui,
            |ui| {
                strong(ui, &name).on_hover_text(&name);
                let text = RichText::new(status).text_style(TextStyle::Small).color(color);
                ui.add(egui::Label::new(text).wrap());
            },
            |ui| {
                if remove(ui, t("Kaldır", "Remove")).clicked() {
                    self.ipc.send(FrontendRequest::Delete(handle));
                    self.removed = Some(Removed {
                        request: FrontendRequest::Add {
                            hostname: config.hostname.clone(),
                            ips: config.fix_ips.clone(),
                            port: config.port,
                            pos: config.pos,
                        },
                        name: name.clone(),
                        at: Instant::now(),
                    });
                }
                if !state.active {
                    if secondary(ui, t("Aç", "Turn on")).clicked() {
                        self.ipc.send(FrontendRequest::Activate(handle, true));
                    }
                    return;
                }
                ComboBox::from_id_salt(handle)
                    .width(84.0)
                    .selected_text(side_name(config.pos))
                    .show_ui(ui, |ui| {
                        for side in SIDES {
                            let other = self.model.occupied(side).filter(|_| side != config.pos);
                            let text = match &other {
                                Some(other) => format!("{} ({other})", side_name(side)),
                                None => side_name(side).to_owned(),
                            };
                            let option = Button::selectable(side == config.pos, text);
                            if ui.add_enabled(other.is_none(), option).clicked() {
                                self.ipc.send(FrontendRequest::UpdatePosition(handle, side));
                            }
                        }
                    })
                    .response
                    .widget_info(|| {
                        let text = tf("{} nerede duruyor", "Where {} is", &[&name]);
                        let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, true, text);
                        info.current_text_value = Some(side_name(config.pos).into());
                        info
                    });
            },
        );
    }

    fn add_form(&mut self, ui: &mut Ui, deciding: bool, can_cancel: bool) {
        let fill = colors(ui).card;
        card(ui, fill, |ui| {
            let label = ui.label(t(
                "Diğer bilgisayarın adı ya da IP adresi",
                "Name or IP address of the other computer",
            ));
            let edit = TextEdit::singleline(&mut self.address)
                .hint_text(t("örneğin OFIS-PC ya da 192.168.1.20", "for example OFFICE-PC or 192.168.1.20"))
                .margin(Margin::symmetric(8, 6))
                .desired_width(f32::INFINITY);
            let edit = ui.add(edit).labelled_by(label.id);
            if edit.changed() {
                self.address_error = false;
            }
            if self.address_error {
                let color = colors(ui).danger;
                ui.colored_label(
                    color,
                    t(
                        "Boşluksuz bir bilgisayar adı ya da 192.168.1.20 gibi tam bir adres yaz.",
                        "Enter a computer name without spaces or a complete address like 192.168.1.20.",
                    ),
                );
            } else {
                muted(
                    ui,
                    t(
                        "Diğer bilgisayarda bu programı aç, adı pencerenin en altında yazar.",
                        "Open this program on the other computer, its name is at the bottom of the window.",
                    ),
                );
            }
            ui.add_space(4.0);
            ui.label(t("Masada nerede duruyor?", "Where is it on your desk?"));
            let free: Vec<_> = SIDES
                .into_iter()
                .filter(|side| self.model.occupied(*side).is_none())
                .collect();
            // right first: most people put the second computer there
            let side = self
                .side
                .filter(|s| free.contains(s))
                .or_else(|| free.contains(&Position::Right).then_some(Position::Right))
                .or(free.first().copied());
            ui.horizontal_wrapped(|ui| {
                for option in SIDES {
                    let response = choice(ui, side == Some(option), free.contains(&option), side_name(option));
                    if let Some(name) = self.model.occupied(option) {
                        response.on_disabled_hover_text(tf("{} orada", "{} is there", &[&name]));
                    } else if response.clicked() {
                        self.side = Some(option);
                    }
                }
            });
            if side.is_none() {
                muted(ui, t("Dört taraf da dolu.", "All four sides are taken."));
            }
            ui.add_space(4.0);
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                let text = t("Bilgisayarı ekle", "Add computer");
                let add = ui
                    .add_enabled_ui(side.is_some(), |ui| {
                        // there is only one thing to do next
                        if deciding {
                            secondary(ui, text)
                        } else {
                            primary(ui, text)
                        }
                    })
                    .inner;
                if let (true, Some(pos)) = (add.clicked() || entered, side) {
                    match parse_address(&self.address) {
                        Some((hostname, ips)) => {
                            self.ipc.send(FrontendRequest::Add {
                                hostname,
                                ips,
                                port: DEFAULT_PORT,
                                pos,
                            });
                            self.address.clear();
                            self.side = None;
                            self.adding = false;
                        }
                        None => self.address_error = true,
                    }
                }
                if can_cancel && plain(ui, t("Vazgeç", "Cancel")).clicked() {
                    self.adding = false;
                    self.address_error = false;
                }
            });
        });
    }

    fn sharing(&mut self, ui: &mut Ui) {
        let Some(share) = self.model.share.clone() else { return };
        heading(ui, t("Pano ve dosyalar", "Clipboard and files"));
        let fill = colors(ui).card;
        card(ui, fill, |ui| {
            let mut clipboard = share.clipboard;
            let text = t(
                "Burada kopyaladığımı diğer bilgisayarda yapıştırabileyim",
                "Paste on the other computer what I copied here",
            );
            if ui.checkbox(&mut clipboard, WidgetText::from(text)).changed() {
                self.ipc.send(FrontendRequest::ShareClipboard(clipboard));
            }
            muted(
                ui,
                t(
                    "Dosya göndermek için onu ekran kenarından diğer bilgisayara sürükleyip bırak ya da kopyalayıp fareyle oraya geç. Bunun için iki bilgisayar da birbirine izin vermiş olmalı.",
                    "To send a file, drag it over the edge of the screen and drop it on the other computer, or copy it and move there. Both computers have to allow each other for this.",
                ),
            );
            ui.separator();
            ui.label(t("Gelen dosyaların klasörü", "Folder for received files"));
            let dir = share.download_dir.display().to_string();
            ui.add(egui::Label::new(RichText::new(&dir).monospace()).wrap());
            if !share.running {
                let color = colors(ui).danger;
                ui.colored_label(
                    color,
                    t(
                        "Şu anda dosya alınamıyor: port kullanımda.",
                        "Files can not be received at the moment: the port is in use.",
                    ),
                );
            }
            ui.horizontal(|ui| {
                if secondary(ui, t("Klasörü aç", "Open folder")).clicked() {
                    system::open_folder(&share.download_dir);
                }
                let change = ui
                    .add_enabled_ui(self.picker.is_none(), |ui| {
                        plain(ui, t("Klasörü değiştir…", "Change folder…"))
                    })
                    .inner;
                if change.clicked() {
                    self.pick_folder(ui.ctx().clone(), share.download_dir.clone());
                }
            });
            for transfer in self.model.transfers.iter().rev() {
                ui.separator();
                show_transfer(ui, transfer);
            }
        });
    }

    fn pick_folder(&mut self, ctx: egui::Context, current: std::path::PathBuf) {
        let (tx, rx) = channel();
        self.picker = Some(rx);
        // SAFETY: the title is null terminated
        let owner = unsafe { FindWindowW(None, &HSTRING::from(window_title())) };
        let owner = owner.ok().map(|h| h.0 as isize);
        std::thread::spawn(move || {
            let _ = tx.send(system::pick_folder(owner, &current));
            ctx.request_repaint();
        });
    }

    fn controllers(&mut self, ui: &mut Ui) {
        heading(ui, t("İzin verdiğin bilgisayarlar", "Computers you allowed"));
        muted(
            ui,
            t(
                "Bunlar buradaki fareyi ve klavyeyi kullanabilir, pano ve dosya gönderebilir.",
                "They can use mouse and keyboard here and send clipboard and files.",
            ),
        );
        if self.model.authorized.is_empty() {
            let fill = colors(ui).card;
            card(ui, fill, |ui| {
                ui.label(t(
                    "Henüz yok. Diğer bilgisayar ilk kez bağlanmak istediğinde burada sorulur.",
                    "None yet. You are asked here when the other computer connects for the first time.",
                ));
            });
            return;
        }
        let devices: Vec<_> = self.model.authorized.keys().cloned().collect();
        for fingerprint in devices {
            let connected = self.model.incoming.values().any(|fp| *fp == fingerprint);
            let c = colors(ui);
            card(ui, c.card, |ui| {
                row(
                    ui,
                    |ui| {
                        strong(ui, self.model.device_name(&fingerprint));
                        let code = tf("Kodu {}… ile başlar", "Code starts with {}…", &[&short_code(&fingerprint)]);
                        if connected {
                            let text = RichText::new(t("Bağlı", "Connected"));
                            ui.label(text.text_style(TextStyle::Small).color(c.good))
                                .on_hover_text(code);
                        } else {
                            muted(ui, code);
                        }
                    },
                    |ui| {
                        if remove(ui, t("İzni kaldır", "Revoke")).clicked() {
                            let request = FrontendRequest::RemoveAuthorizedKey(fingerprint.clone());
                            self.ipc.send(request);
                        }
                    },
                );
            });
        }
    }

    fn this_computer(&mut self, ui: &mut Ui) {
        heading(ui, t("Bu bilgisayar", "This computer"));
        let fill = colors(ui).card;
        card(ui, fill, |ui| {
            let (name, ip) = &self.this_computer;
            ui.label(t("Diğer bilgisayara şunu yaz:", "Enter this on the other computer:"));
            let text = match ip {
                Some(ip) => tf("{} ya da {}", "{} or {}", &[name, ip]),
                None => name.clone(),
            };
            strong(ui, text);
            ui.add_space(4.0);
            ui.label(t(
                "Diğer bilgisayar izin isterken bu kodu gösterir:",
                "The other computer shows this code when it asks for permission:",
            ));
            ui.add(egui::Label::new(RichText::new(&self.model.fingerprint).monospace()).wrap());
            let copied = self.copied.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
            let text = if copied {
                t("Kopyalandı", "Copied")
            } else {
                self.copied = None;
                t("Kodu kopyala", "Copy code")
            };
            if plain(ui, text).clicked() {
                ui.ctx().copy_text(self.model.fingerprint.clone());
                self.copied = Some(Instant::now());
            }
        });
    }
}

fn show_transfer(ui: &mut Ui, transfer: &Transfer) {
    let c = colors(ui);
    let args = [
        transfer.peer.as_str(),
        &transfer.files.to_string(),
        &size(transfer.total_bytes),
    ];
    let (text, color) = match (&transfer.state, transfer.incoming) {
        (TransferState::Running, true) => (tf("{} gönderiyor: {} dosya, {}", "Receiving from {}: {} files, {}", &args), None),
        (TransferState::Running, false) => (tf("{} için gönderiliyor: {} dosya, {}", "Sending to {}: {} files, {}", &args), None),
        (TransferState::Done(_), true) => (tf("{} gönderdi: {} dosya, {}", "Received from {}: {} files, {}", &args), None),
        (TransferState::Done(_), false) => (tf("{} için gönderildi: {} dosya, {}", "Sent to {}: {} files, {}", &args), None),
        (TransferState::Failed(_), true) => (tf("{} göndermeyi tamamlayamadı, yarım dosyalar silindi", "{} did not finish sending, incomplete files were deleted", &args), Some(c.danger)),
        (TransferState::Failed(_), false) => (tf("{} dosyaları almadı", "{} did not receive the files", &args), Some(c.danger)),
    };
    let mut text = RichText::new(text);
    if let Some(color) = color {
        text = text.color(color);
    }
    let label = ui.add(egui::Label::new(text).wrap());
    if let TransferState::Failed(error) = &transfer.state {
        label.on_hover_text(error);
    }
    if transfer.state == TransferState::Running {
        let percent = percent(transfer);
        ui.add(ProgressBar::new(percent as f32 / 100.0).text(format!("%{percent}")).fill(c.accent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    use lan_mouse_ipc::{ClientConfig, ClientState, FrontendEvent, ShareStatus};

    const KNOWN: &str = "aa:bb:cc:dd";
    const UNKNOWN: &str = "11:22:33:44";

    fn harness(events: Vec<FrontendEvent>) -> Harness<'static, Window> {
        // the tests look for the Turkish texts
        std::env::set_var("BETTER_MWB_LANG", "tr");
        let (tx, rx) = channel();
        let share = FrontendEvent::ShareStatus(ShareStatus {
            running: true,
            clipboard: true,
            download_dir: "C:\\inbox".into(),
        });
        for event in [vec![share], events].concat() {
            tx.send(Message::Event(event)).unwrap();
        }
        let mut frame = 0;
        let mut harness = Harness::builder().with_size([500.0, 1600.0]).build_ui_state(
            move |ui, window: &mut Window| {
                frame += 1;
                match frame {
                    // fonts and styles are used from the next frame on
                    1 => setup_style(ui.ctx()),
                    _ => window.show(ui),
                }
            },
            Window::with(Ipc::fake(), rx),
        );
        harness.run_steps(3);
        harness
    }

    fn click(harness: &mut Harness<Window>, label: &str) {
        harness.get_by_label(label).click();
        harness.run_steps(3);
    }

    fn sent(harness: &Harness<Window>) -> Vec<FrontendRequest> {
        std::mem::take(&mut harness.state().ipc.sent.lock().unwrap())
    }

    fn client(pos: Position) -> FrontendEvent {
        let config = ClientConfig {
            hostname: Some("OFIS".into()),
            pos,
            ..Default::default()
        };
        let state = ClientState {
            active: true,
            ..Default::default()
        };
        FrontendEvent::Created(7, config, state)
    }

    #[test]
    fn computer_is_added_on_a_free_side() {
        let mut h = harness(vec![client(Position::Right)]);
        click(&mut h, "Başka bilgisayar ekle");
        let label = "Diğer bilgisayarın adı ya da IP adresi";
        // an incomplete address is not accepted, and not lost either
        h.get_by_label(label).focus();
        h.run_steps(2);
        h.get_by_label(label).type_text("192.168.1");
        h.run_steps(2);
        click(&mut h, "Bilgisayarı ekle");
        assert_eq!(sent(&h), []);
        assert!(h.query_by_label_contains("tam bir adres yaz").is_some());
        assert_eq!(h.state().address, "192.168.1");
        // the button has the focus now
        h.get_by_label(label).focus();
        h.run_steps(2);
        h.get_by_label(label).type_text(".20");
        h.run_steps(2);
        // the right side is taken, a click on it changes nothing
        click(&mut h, "Üstte");
        click(&mut h, "Bilgisayarı ekle");
        assert_eq!(
            sent(&h),
            [FrontendRequest::Add {
                hostname: None,
                ips: vec!["192.168.1.20".parse().unwrap()],
                port: DEFAULT_PORT,
                pos: Position::Top,
            }]
        );
        assert!(h.query_by_label("Bilgisayarı ekle").is_none(), "form is still open");
    }

    #[test]
    fn computer_is_moved_to_another_side() {
        let mut h = harness(vec![client(Position::Left)]);
        click(&mut h, "OFIS nerede duruyor");
        click(&mut h, "Altta");
        assert_eq!(
            sent(&h),
            [FrontendRequest::UpdatePosition(7, Position::Bottom)]
        );
    }

    #[test]
    fn removing_can_be_undone() {
        let mut h = harness(vec![client(Position::Left)]);
        click(&mut h, "Kaldır");
        assert_eq!(sent(&h), [FrontendRequest::Delete(7)]);
        click(&mut h, "Geri al");
        assert_eq!(
            sent(&h),
            [FrontendRequest::Add {
                hostname: Some("OFIS".into()),
                ips: vec![],
                port: DEFAULT_PORT,
                pos: Position::Left,
            }]
        );
    }

    #[test]
    fn a_computer_is_only_allowed_with_a_name() {
        let attempt = |fp: &str| FrontendEvent::ConnectionAttempt {
            fingerprint: fp.into(),
        };
        let mut h = harness(vec![attempt(UNKNOWN), attempt("55:66")]);
        assert!(h.query_by_label(UNKNOWN).is_some(), "code is not shown");
        click(&mut h, "İzin ver");
        assert_eq!(sent(&h), []);
        let label = "Bu bilgisayara bir ad ver";
        h.get_by_label(label).focus();
        h.run_steps(2);
        h.get_by_label(label).type_text("LAPTOP");
        h.run_steps(2);
        click(&mut h, "İzin ver");
        assert_eq!(
            sent(&h),
            [FrontendRequest::AuthorizeKey("LAPTOP".into(), UNKNOWN.into())]
        );
        h.state_mut().model.apply(FrontendEvent::AuthorizedUpdated(
            [(UNKNOWN.to_owned(), "LAPTOP".to_owned())].into(),
        ));
        h.run_steps(2);
        // the next one, which is ignored
        assert!(h.query_by_label("55:66").is_some());
        click(&mut h, "Yok say");
        assert_eq!(sent(&h), []);
        assert!(h.query_by_label("55:66").is_none());
    }

    #[test]
    fn permission_and_clipboard_can_be_turned_off() {
        let keys = [(KNOWN.to_owned(), "LAPTOP".to_owned())];
        let mut h = harness(vec![FrontendEvent::AuthorizedUpdated(keys.into())]);
        click(&mut h, "İzni kaldır");
        assert_eq!(sent(&h), [FrontendRequest::RemoveAuthorizedKey(KNOWN.into())]);
        click(&mut h, "Burada kopyaladığımı diğer bilgisayarda yapıştırabileyim");
        assert_eq!(sent(&h), [FrontendRequest::ShareClipboard(false)]);
    }
}
