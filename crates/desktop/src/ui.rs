//! The window: preview, statistics, cameras, and the phone's settings.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, ColorImage, Rect, TextureHandle, TextureOptions, pos2, vec2,
};
use phonecam_core::info::PhoneInfo;
use phonecam_core::protocol::CODEC_HEVC;

use crate::lang::{self, t};
use crate::platform::{self, CameraCard};
use crate::server::{Options, Phone, Preview, Server, Shared};
use crate::widgets::{
    self, ACCENT, BACKGROUND, BORDER, CARD, Canvas, FAINT, GREEN, MUTED, PICTURE, RED, TEXT, TILE,
    YELLOW,
};

/// Everything is placed for this size, and scaled to the window.
pub const SIZE: egui::Vec2 = vec2(1088.0, 788.0);
const BITRATES: [u32; 9] = [0, 6, 10, 15, 20, 30, 40, 60, 80];
const ZOOM_EVERY: Duration = Duration::from_millis(60);
/// How long a change may take on the phone before its report counts again.
const APPLYING: Duration = Duration::from_secs(3);
const RETRY_EVERY: Duration = Duration::from_secs(1);

const LEFT: Align2 = Align2::LEFT_CENTER;
const CENTER: Align2 = Align2::CENTER_CENTER;

/// Starts the server with the options of the window.
pub type StartServer = Box<dyn Fn(Options, Arc<Preview>) -> io::Result<Server>>;

pub struct Window {
    start_server: StartServer,
    server: Option<Server>,
    /// Why there is no server, and when to try again.
    failed: Option<(io::Error, Instant)>,
    /// Why the setup did not finish.
    notice: Option<String>,
    cameras: CameraCard,
    preview: Arc<Preview>,
    preview_serial: u64,
    texture: Option<TextureHandle>,
    /// The phone whose settings and picture are shown.
    selected: String,
    /// The last report of that phone, and the same with the user's changes.
    report: Option<PhoneInfo>,
    info: Option<PhoneInfo>,
    changed: Option<Instant>,
    zoom_sent: Option<Instant>,
}

impl Window {
    pub fn new(
        cc: &eframe::CreationContext,
        start_server: StartServer,
        notice: Option<String>,
    ) -> Self {
        widgets::setup(&cc.egui_ctx);
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
        let preview = Arc::new(Preview::default());
        let ctx = cc.egui_ctx.clone();
        // Nothing else sets it.
        let _ = preview.notify.set(Box::new(move || ctx.request_repaint()));
        let mut window = Self {
            start_server,
            server: None,
            failed: None,
            notice,
            cameras: CameraCard::new(),
            preview,
            preview_serial: 0,
            texture: None,
            selected: String::new(),
            report: None,
            info: None,
            changed: None,
            zoom_sent: None,
        };
        window.connect();
        window
    }

    /// Starts the server; when the port is taken it is tried again every second.
    fn connect(&mut self) {
        if self.server.is_some()
            || self
                .failed
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() < RETRY_EVERY)
        {
            return;
        }
        let options = Options {
            mirror: AtomicBool::new(platform::load_flag("Mirror").unwrap_or(false)),
            flip: AtomicBool::new(platform::load_flag("Flip").unwrap_or(false)),
            preview: AtomicBool::new(platform::load_flag("Preview").unwrap_or(true)),
            usb: AtomicBool::new(platform::load_flag("Usb").unwrap_or(true)),
        };
        match (self.start_server)(options, self.preview.clone()) {
            Ok(server) => {
                self.cameras.connected(&server.shared);
                self.server = Some(server);
                self.failed = None;
            }
            Err(error) => {
                if self.failed.is_none() && error.kind() == io::ErrorKind::AddrInUse {
                    std::thread::spawn(platform::free_port);
                }
                self.failed = Some((error, Instant::now()));
            }
        }
    }

    /// Follows the phones that come and go, and their reports.
    fn follow(&mut self, shared: &Shared, phones: &[Phone]) {
        if !phones.iter().any(|p| p.name == self.selected) {
            self.select(
                shared,
                phones.first().map(|p| p.name.clone()).unwrap_or_default(),
            );
        }
        let report = phones
            .iter()
            .find(|p| p.name == self.selected)
            .and_then(|p| p.info.clone());
        if report != self.report || self.changed.is_some_and(|at| at.elapsed() > APPLYING) {
            self.changed = None;
            self.info.clone_from(&report);
            self.report = report;
        }
    }

    fn select(&mut self, shared: &Shared, phone: String) {
        shared.set_preview_phone(Some(phone.clone()).filter(|p| !p.is_empty()));
        self.selected = phone;
        self.texture = None;
        self.report = None;
        self.info = None;
        self.changed = None;
    }

    fn send(&mut self, shared: &Shared, settings: &str) {
        shared.send_settings(&self.selected, settings);
        self.changed = Some(Instant::now());
    }

    fn preview(&mut self, c: &mut Canvas, shared: Option<&Shared>) {
        let card = c.rect(24.0, 64.0, 680.0, 400.0);
        c.round(card, 14, CARD, BORDER);
        let area = card.shrink(12.0);
        c.ui.painter().rect_filled(area, 8, PICTURE);
        let ctx = c.ui.ctx().clone();
        let on = shared.is_some_and(|s| s.options.preview.load(Relaxed));
        if on {
            self.preview.newer(&mut self.preview_serial, |rgba, size| {
                let image = ColorImage::from_rgba_unmultiplied(size, rgba);
                match &mut self.texture {
                    Some(texture) => texture.set(image, TextureOptions::LINEAR),
                    texture => {
                        *texture = Some(ctx.load_texture("preview", image, TextureOptions::LINEAR))
                    }
                }
            });
        }
        if let Some(texture) = self
            .texture
            .as_ref()
            .filter(|_| on && !self.selected.is_empty())
        {
            let size = texture.resolution_vec2();
            let size = size * (area.width() / size.x).min(area.height() / size.y);
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            c.ui.painter().image(
                texture.id(),
                Rect::from_center_size(area.center(), size),
                uv,
                Color32::WHITE,
            );
            return;
        }
        let (title, hint) = if let Some((error, _)) = &self.failed {
            let title = if error.kind() == io::ErrorKind::AddrInUse {
                t("A 47801-es TCP port foglalt", "TCP port 47801 is in use").to_owned()
            } else {
                format!(
                    "{}: {error}",
                    t("Nem indul a fogadás", "Cannot start receiving")
                )
            };
            (
                title,
                t(
                    "Fut már egy PhoneCam? Másodpercenként újra megpróbálom.",
                    "Is PhoneCam already running? Trying again every second.",
                ),
            )
        } else if on {
            (
                t("Nincs kép", "No image").to_owned(),
                t(
                    "Az előnézet itt jelenik meg, amint a telefon küldi a képet",
                    "The preview appears here as soon as the phone sends video",
                ),
            )
        } else {
            (
                t("Az előnézet ki van kapcsolva", "The preview is off").to_owned(),
                t("A kamerák ettől még működnek", "The cameras still work"),
            )
        };
        let line = |dy: f32| {
            Rect::from_center_size(
                area.center() + vec2(0.0, dy),
                vec2(area.width() - 32.0, 26.0),
            )
        };
        c.bold(
            line(-12.0),
            CENTER,
            &title,
            17.0,
            if self.failed.is_some() { RED } else { MUTED },
        );
        c.text(line(14.0), CENTER, hint, 13.0, MUTED);
    }

    fn header(&self, c: &mut Canvas, phones: &[Phone]) {
        c.bold(
            c.rect(24.0, 14.0, 140.0, 36.0),
            LEFT,
            "PhoneCam",
            24.0,
            TEXT,
        );
        c.text(
            c.rect(150.0, 19.0, 300.0, 30.0),
            LEFT,
            t("a telefonod mint webkamera", "your phone as a webcam"),
            13.0,
            MUTED,
        );

        let switch = c.rect(626.0, 18.0, 86.0, 30.0);
        c.round(switch, 15, CARD, BORDER);
        for (i, (name, language, english)) in [("HU", "Magyar", false), ("EN", "English", true)]
            .into_iter()
            .enumerate()
        {
            let half =
                Rect::from_min_size(switch.min + vec2(43.0 * i as f32, 0.0), vec2(43.0, 30.0));
            let response =
                c.ui.interact(half, c.ui.scope_id().with(name), egui::Sense::click());
            let active = lang::english() == english;
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::RadioButton, true, active, language)
            });
            if active {
                c.ui.painter().rect_filled(half.shrink(3.0), 12, ACCENT);
            } else if response.hovered() || response.has_focus() {
                c.ui.painter()
                    .rect_filled(half.shrink(3.0), 12, widgets::HOVER);
            }
            c.bold(
                half,
                CENTER,
                name,
                12.0,
                if active { Color32::WHITE } else { MUTED },
            );
            if response.clicked() {
                lang::set_english(english);
                platform::save_flag("English", english);
            }
        }

        let pill = c.rect(724.0, 18.0, 340.0, 30.0);
        c.round(pill, 15, CARD, BORDER);
        c.dot(
            pill.left_center() + vec2(18.0, 0.0),
            if phones.is_empty() { YELLOW } else { GREEN },
        );
        let text = match phones {
            [] => t("Várakozás a telefonra", "Waiting for the phone").to_owned(),
            [phone] => format!("{}{}", t("Csatlakozva: ", "Connected: "), phone.name),
            _ => format!(
                "{}{}",
                phones.len(),
                t(" telefon csatlakozva", " phones connected")
            ),
        };
        let line = Rect::from_min_max(pill.min + vec2(30.0, 0.0), pill.max - vec2(12.0, 0.0));
        c.text(line, LEFT, &text, 13.0, TEXT);
    }

    fn tiles(&self, c: &mut Canvas, phone: Option<&Phone>) {
        let stats = phone.map(|p| &p.stats).filter(|s| s.config.is_some());
        let none = || "-".to_owned();
        let fps = |s: &crate::server::Stats| {
            format!("{:.0} / {}", s.fps, s.config.as_ref().map_or(0, |c| c.fps))
        };
        let latency = stats.and_then(|s| s.latency_ms);
        let mut tiles = vec![
            (
                t("Képkocka/mp", "Frame rate"),
                stats.map_or_else(none, fps),
                TEXT,
            ),
            (
                t("Bitráta", "Bitrate"),
                stats.map_or_else(none, |s| format!("{:.1} Mbit/s", s.mbps)),
                TEXT,
            ),
        ];
        // ffmpeg decodes on Linux, and it does not tell these two.
        if cfg!(windows) {
            let color = if latency.is_some_and(|ms| ms > 150.0) {
                YELLOW
            } else {
                TEXT
            };
            tiles.push((
                t("Késés", "Latency"),
                latency.map_or_else(none, |ms| format!("~{:.0} ms", ms.max(0.0))),
                color,
            ));
        }
        let rtt = phone.and_then(|p| p.stats.rtt_ms);
        tiles.push((
            t("Hálózat (RTT)", "Network (RTT)"),
            rtt.map_or_else(none, |ms| format!("{ms:.0} ms")),
            TEXT,
        ));
        if cfg!(windows) {
            let decoding = |s: &crate::server::Stats| {
                format!(
                    "{:.1} ms {}",
                    s.decode_ms,
                    if s.hardware { "GPU" } else { "CPU" }
                )
            };
            tiles.push((
                t("Dekódolás", "Decoding"),
                stats.map_or_else(none, decoding),
                TEXT,
            ));
        }
        let width = (680.0 + 10.0) / tiles.len() as f32 - 10.0;
        for (i, (label, value, color)) in tiles.into_iter().enumerate() {
            let tile = c.rect(24.0 + i as f32 * (width + 10.0), 476.0, width, 76.0);
            c.ui.painter().rect_filled(tile, 10, TILE);
            let line = |y: f32, h: f32| {
                Rect::from_min_size(tile.min + vec2(14.0, y), vec2(width - 20.0, h))
            };
            c.text(line(12.0, 18.0), LEFT, label, 12.0, MUTED);
            c.bold(line(34.0, 28.0), LEFT, &value, 17.0, color);
        }
    }

    fn phone_card(&mut self, c: &mut Canvas, shared: Option<&Shared>, phones: &[Phone]) {
        let card = c.rect(720.0, 64.0, 344.0, 104.0);
        c.round(card, 14, CARD, BORDER);
        let line =
            |y: f32, w: f32, h: f32| Rect::from_min_size(card.min + vec2(16.0, y), vec2(w, h));
        let (Some(phone), Some(shared)) = (phones.iter().find(|p| p.name == self.selected), shared)
        else {
            c.bold(
                line(14.0, 312.0, 26.0),
                LEFT,
                t("Nincs telefon", "No phone"),
                17.0,
                TEXT,
            );
            let hint = t(
                [
                    "Indítsd el a PhoneCam appot a telefonon,",
                    "ugyanazon a Wi-Fi-n vagy USB kábellel.",
                ],
                [
                    "Start the PhoneCam app on your phone,",
                    "on the same Wi-Fi or with a USB cable.",
                ],
            );
            c.text(line(44.0, 312.0, 20.0), LEFT, hint[0], 13.0, MUTED);
            c.text(line(64.0, 312.0, 20.0), LEFT, hint[1], 13.0, MUTED);
            return;
        };
        if phones.len() > 1 {
            let choices = phones
                .iter()
                .map(|p| (p.name.clone(), p.name.clone()))
                .collect();
            if let Some(name) = c.choose(
                "phone",
                line(10.0, 312.0, 28.0),
                choices,
                &self.selected,
                true,
            ) {
                self.select(shared, name);
            }
        } else {
            c.bold(line(12.0, 312.0, 26.0), LEFT, &phone.name, 17.0, TEXT);
        }
        let link = match phone.address {
            Some(address) => format!("Wi-Fi · {address}"),
            None => t("USB kábel", "USB cable").to_owned(),
        };
        c.text(line(46.0, 194.0, 20.0), LEFT, &link, 13.0, MUTED);
        if let Some(config) = &phone.stats.config {
            let codec = if config.codec == CODEC_HEVC {
                "H.265"
            } else {
                "H.264"
            };
            let text = format!(
                "{}×{} · {} fps · {codec}",
                config.width, config.height, config.fps
            );
            c.text(line(68.0, 194.0, 20.0), LEFT, &text, 13.0, MUTED);
        }
        let battery = phone.info.as_ref().and_then(|i| i.battery);
        let charging = phone
            .info
            .as_ref()
            .is_some_and(|i| i.charging)
            .then(|| t("töltés", "charging"));
        c.battery(card.min + vec2(220.0, 48.0), battery, charging);
    }

    fn settings_card(&mut self, c: &mut Canvas, shared: Option<&Shared>) {
        c.card(
            c.rect(720.0, 180.0, 344.0, 268.0),
            t("Kamera beállítások", "Camera settings"),
        );
        let enabled = self.info.is_some() && shared.is_some();
        let info = self.info.clone().unwrap_or_default();
        let labels = t(
            ["Kamera", "Felbontás", "Képkocka/mp", "Kodek", "Bitráta"],
            ["Camera", "Resolution", "Frame rate", "Codec", "Bitrate"],
        );
        let row = |i: usize| 226.0 + i as f32 * 36.0;
        for (i, label) in labels.into_iter().enumerate() {
            c.text(
                c.rect(736.0, row(i), 110.0, 28.0),
                LEFT,
                label,
                13.0,
                if enabled { MUTED } else { FAINT },
            );
        }
        let place = |c: &Canvas, i: usize| c.rect(850.0, row(i), 198.0, 28.0);
        let mut changes = String::new();
        let mut new = info.clone();

        let cameras = info
            .cameras
            .iter()
            .map(|camera| (camera.id.clone(), camera.label.clone()))
            .collect();
        if let Some(id) = c.choose("camera", place(c, 0), cameras, &info.camera, enabled) {
            changes += &format!("camera={id}\n");
            new.camera = id;
        }
        let camera = info.current_camera();
        let sizes = camera.map(|c| c.resolutions.as_slice()).unwrap_or_default();
        let sizes = sizes
            .iter()
            .map(|&(w, h)| ((w, h), resolution_name(w, h)))
            .collect();
        if let Some((w, h)) = c.choose(
            "resolution",
            place(c, 1),
            sizes,
            &(info.width, info.height),
            enabled,
        ) {
            changes += &format!("width={w}\nheight={h}\n");
            (new.width, new.height) = (w, h);
        }
        let rates = camera.map(|c| c.fps.as_slice()).unwrap_or_default();
        let rates = rates
            .iter()
            .map(|&fps| (fps, format!("{fps} fps")))
            .collect();
        if let Some(fps) = c.choose("fps", place(c, 2), rates, &info.fps, enabled) {
            changes += &format!("fps={fps}\n");
            new.fps = fps;
        }
        let hevc = if shared.is_some_and(|s| s.codecs() & (1 << CODEC_HEVC) != 0) {
            t("H.265 (jobb kép)", "H.265 (better image)")
        } else {
            t(
                "H.265 (nincs dekóder a PC-n)",
                "H.265 (no decoder on this PC)",
            )
        };
        let codecs = vec![
            (
                0,
                t("H.264 (mindenhol megy)", "H.264 (works everywhere)").to_owned(),
            ),
            (CODEC_HEVC, hevc.to_owned()),
        ];
        if let Some(codec) = c.choose("codec", place(c, 3), codecs, &info.codec, enabled) {
            changes += &format!("codec={codec}\n");
            new.codec = codec;
        }
        let bitrates = BITRATES.map(|b| {
            (
                b,
                if b == 0 {
                    t("Automatikus", "Automatic").to_owned()
                } else {
                    format!("{b} Mbit/s")
                },
            )
        });
        if let Some(bitrate) = c.choose(
            "bitrate",
            place(c, 4),
            bitrates.into(),
            &info.bitrate,
            enabled,
        ) {
            changes += &format!("bitrate={bitrate}\n");
            new.bitrate = bitrate;
        }
        let text = t("Képstabilizálás (több késés)", "Stabilization (adds delay)");
        if c.toggle(
            c.rect(736.0, row(5), 312.0, 28.0),
            text,
            info.stabilization,
            enabled,
        ) {
            new.stabilization = !info.stabilization;
            changes += &format!("stab={}\n", u8::from(new.stabilization));
        }
        self.apply(shared, new, &changes);
    }

    fn control_card(&mut self, c: &mut Canvas, shared: Option<&Shared>) {
        c.card(
            c.rect(720.0, 460.0, 344.0, 112.0),
            t("Vezérlés", "Controls"),
        );
        let enabled = self.info.is_some() && shared.is_some();
        let mut info = self.info.clone().unwrap_or_default();
        let mut changes = String::new();
        let text = t("Vaku (zseblámpa)", "Flash (torch)");
        if c.toggle(
            c.rect(736.0, 500.0, 312.0, 28.0),
            text,
            info.torch,
            enabled && info.has_flash,
        ) {
            info.torch = !info.torch;
            changes = format!("torch={}\n", u8::from(info.torch));
        }

        c.text(
            c.rect(736.0, 534.0, 50.0, 28.0),
            LEFT,
            "Zoom",
            14.0,
            if enabled { TEXT } else { FAINT },
        );
        let can_zoom = enabled && info.zoom_min > 0.0 && info.zoom_max > info.zoom_min + 0.01;
        let range = if can_zoom {
            info.zoom_min..=info.zoom_max
        } else {
            1.0..=2.0
        };
        let mut zoom = if can_zoom { info.zoom } else { 1.0 };
        let slider = c.slider(
            c.rect(790.0, 534.0, 200.0, 28.0),
            &mut zoom,
            range,
            can_zoom,
        );
        if slider.changed() {
            // The main lens is easy to hit.
            info.zoom = if (zoom - 1.0).abs() < 0.04 { 1.0 } else { zoom };
        }
        let value = if enabled {
            format!("{:.1}×", info.zoom)
        } else {
            "-".to_owned()
        };
        c.bold(
            c.rect(996.0, 534.0, 52.0, 28.0),
            Align2::RIGHT_CENTER,
            &value,
            14.0,
            TEXT,
        );
        let due = self.zoom_sent.is_none_or(|at| at.elapsed() >= ZOOM_EVERY);
        if (slider.changed() && due) || slider.drag_stopped() {
            changes += &format!("zoom={:.2}\n", info.zoom);
            self.zoom_sent = Some(Instant::now());
        } else if slider.changed() || slider.dragged() {
            // Between two messages; keeps a report from moving the knob back.
            self.changed = Some(Instant::now());
        }
        self.apply(shared, info, &changes);
    }

    /// Shows the user's change at once and sends it to the phone.
    fn apply(&mut self, shared: Option<&Shared>, info: PhoneInfo, changes: &str) {
        if self.info.is_some() {
            self.info = Some(info);
        }
        if let Some(shared) = shared
            && !changes.is_empty()
        {
            self.send(shared, changes);
        }
    }

    fn pc_card(&self, c: &mut Canvas, shared: Option<&Shared>) {
        c.card(
            c.rect(720.0, 584.0, 344.0, 180.0),
            t("Kép a gépen", "Image on this PC"),
        );
        let off = Options::default();
        let options = shared.map_or(&off, |s| &s.options);
        let toggles = [
            (t("Tükrözés", "Mirror"), "Mirror", &options.mirror),
            (t("Forgatás 180°", "Rotate 180°"), "Flip", &options.flip),
            (t("Előnézet", "Preview"), "Preview", &options.preview),
            ("USB (adb)", "Usb", &options.usb),
        ];
        for (i, (text, setting, value)) in toggles.into_iter().enumerate() {
            let place = c.rect(
                736.0 + (i % 2) as f32 * 164.0,
                624.0 + (i / 2) as f32 * 32.0,
                148.0,
                28.0,
            );
            let on = value.load(Relaxed);
            if c.toggle(place, text, on, shared.is_some()) {
                value.store(!on, Relaxed);
                platform::save_flag(setting, !on);
            }
        }
        let title = t(
            "PC címe (kézi megadáshoz):",
            "PC address (for manual entry):",
        );
        c.text(c.rect(736.0, 696.0, 312.0, 18.0), LEFT, title, 12.0, MUTED);
        let addresses = shared.map(Shared::addresses).unwrap_or_default();
        for (i, address) in addresses.iter().take(2).enumerate() {
            c.text(
                c.rect(736.0, 716.0 + i as f32 * 18.0, 312.0, 18.0),
                LEFT,
                address,
                13.0,
                TEXT,
            );
        }
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The statistics change without a new picture too.
        ctx.request_repaint_after(Duration::from_millis(500));
        fit(&ctx);
        self.connect();

        let shared = self.server.as_ref().map(|s| s.shared.clone());
        let shared = shared.as_deref();
        let phones = shared.map(Shared::phones).unwrap_or_default();
        if let Some(shared) = shared {
            self.follow(shared, &phones);
        }
        let phone = phones.iter().find(|p| p.name == self.selected);

        let window = ctx.content_rect();
        ui.painter().rect_filled(window, 0, BACKGROUND);
        let origin = window.min + ((window.size() - SIZE) / 2.0).max(egui::Vec2::ZERO);
        let mut c = Canvas { ui, origin };
        self.header(&mut c, &phones);
        self.preview(&mut c, shared);
        self.tiles(&mut c, phone);
        let error = self.notice.as_deref().or(phone
            .map(|p| p.stats.error.as_str())
            .filter(|e| !e.is_empty()));
        let card = c.rect(24.0, 564.0, 680.0, 200.0);
        self.cameras.show(&mut c, card, shared, &phones, error);
        self.phone_card(&mut c, shared, &phones);
        self.settings_card(&mut c, shared);
        self.control_card(&mut c, shared);
        self.pc_card(&mut c, shared);
    }
}

/// Scales everything so that it fills the window.
fn fit(ctx: &egui::Context) {
    let zoom = ctx.zoom_factor();
    let size = ctx.content_rect().size() * zoom;
    let wanted = (size.x / SIZE.x).min(size.y / SIZE.y).clamp(0.4, 4.0);
    if (wanted - zoom).abs() > 0.004 {
        ctx.set_zoom_factor(wanted);
    }
}

fn resolution_name(width: u32, height: u32) -> String {
    let name = if height == 2160 {
        "4K".to_owned()
    } else {
        format!("{height}p")
    };
    format!("{name}  ({width}×{height})")
}
