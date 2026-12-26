//! The screen (egui) and what runs behind it: camera, encoder and connection.

use crate::config::{self, Battery, Camera, FACING_FRONT, Prefs, Stream};
use crate::java::{self, CUTOUT, WifiLocks};
use crate::lang::{self, t};
use crate::net::{Client, Event, Options};
use crate::preview::Preview;
use crate::{camera, encoder};
use android_activity::AndroidApp;
use eframe::egui::{
    self, Align2, Area, Button, Color32, CornerRadius, FontId, Frame, Key, Modifiers, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, pos2, vec2,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const ACCENT: Color32 = Color32::from_rgb(37, 99, 235);
const CARD: Color32 = Color32::from_black_alpha(165);
const PANEL: Color32 = Color32::from_rgb(20, 23, 30);
const MUTED: Color32 = Color32::from_rgb(160, 167, 180);
const GOOD: Color32 = Color32::from_rgb(110, 231, 140);
const WARN: Color32 = Color32::from_rgb(250, 204, 21);
const BAD: Color32 = Color32::from_rgb(255, 128, 128);

/// Behind a lock because Android's pause and resume come on another thread than the drawing, and
/// nothing is drawn while paused.
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);
static RESUMED: AtomicBool = AtomicBool::new(false);

fn engine() -> MutexGuard<'static, Option<Engine>> {
    ENGINE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// From `onResume` and `onPause`.
pub fn lifecycle(resumed: bool) {
    let mut engine = engine();
    RESUMED.store(resumed, Ordering::SeqCst);
    if let Some(engine) = engine.as_mut() {
        if resumed {
            engine.resume()
        } else {
            engine.pause()
        }
    }
}

enum Net {
    Starting,
    Searching,
    Connected { name: String, usb: bool },
    Lost,
}

/// What only exists between resume and pause.
struct Running {
    client: Arc<Client>,
    events: Receiver<Event>,
    _locks: WifiLocks,
}

struct Engine {
    app: AndroidApp,
    ctx: egui::Context,
    preview: Arc<Preview>,
    prefs: Prefs,
    cameras: Vec<Camera>,
    running: Option<Running>,
    asked_permission: bool,
    net: Net,
    /// The PC's decoders, unknown until the first connection.
    pc_codecs: Option<u8>,
    stream: Option<Stream>,
    rotation: u16,
    display: u32,
    torch: bool,
    zoom: f32,
    error: Option<String>,
    battery: Battery,
    encoded_fps: f64,
    sent_fps: f64,
    sent_mbps: f64,
    last_stats: Instant,
    seconds: u32,
    info_due: Option<Instant>,
}

impl Engine {
    fn resume(&mut self) {
        java::immersive(&self.app);
        if java::has_camera_permission() {
            self.start();
        } else if !self.asked_permission {
            // Once: the dialog itself pauses and resumes the app.
            self.asked_permission = true;
            java::request_camera_permission();
        } else {
            self.error = Some(
                t(
                    "Kameraengedély nélkül nem működik. Engedélyezd a beállításokban.",
                    "Camera permission is required. Allow it in the settings.",
                )
                .into(),
            );
        }
    }

    fn pause(&mut self) {
        camera::stop();
        self.stream = None;
        self.running = None;
    }

    fn start(&mut self) {
        let (tx, events) = channel();
        let ctx = self.ctx.clone();
        let client = Client::start(
            Options::new(java::device_name()),
            &self.prefs.manual_ip,
            encoder::clock_us,
            move |event| {
                if event == Event::KeyFrameRequested {
                    camera::request_key_frame();
                } else {
                    _ = tx.send(event);
                    ctx.request_repaint();
                }
            },
        );
        match client {
            Ok(client) => {
                self.net = Net::Starting;
                self.running = Some(Running {
                    client: Arc::new(client),
                    events,
                    _locks: WifiLocks::acquire(),
                });
                self.restart_stream();
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn restart_stream(&mut self) {
        camera::stop();
        self.stream = None;
        self.error = None;
        let Some(client) = self.running.as_ref().map(|r| r.client.clone()) else {
            return;
        };
        let unavailable = t("Kamera nem elérhető: ", "Camera not available: ");
        if self.cameras.is_empty() {
            match camera::cameras() {
                Ok(cameras) => self.cameras = cameras,
                Err(e) => return self.error = Some(format!("{unavailable}{e}")),
            }
        }
        let Some(found) = config::choose_camera(&self.cameras, &self.prefs.camera) else {
            return self.error = Some(format!("{unavailable}-"));
        };
        let stream = match config::resolve(found, &self.prefs, self.pc_codecs, encoder::supported) {
            Ok(stream) => stream,
            Err(e) => return self.error = Some(format!("{unavailable}{e}")),
        };
        self.display = java::display_degrees();
        self.rotation = config::rotation(
            stream.camera.facing,
            stream.camera.sensor_orientation,
            self.display,
        );
        let (min, max) = stream.camera.zoom;
        self.zoom = self.zoom.clamp(min, max.max(min));
        self.torch &= stream.camera.flash;
        // Before the camera starts, so no frame can go out ahead of its CONFIG.
        let epoch = client.set_config(stream.wire(self.rotation));
        self.preview.set_size(stream.preview);
        camera::start(
            stream.clone(),
            self.preview.surface(),
            self.torch,
            self.zoom,
            encoder::Output { client, epoch },
        );
        self.stream = Some(stream);
        self.info_soon();
    }

    fn set_zoom(&mut self, zoom: f32) {
        let Some(stream) = &self.stream else { return };
        let (min, max) = stream.camera.zoom;
        let zoom = zoom.clamp(min, max.max(min));
        // A finger resting on the bar asks for the same value with every picture.
        if zoom == self.zoom {
            return;
        }
        self.zoom = zoom;
        camera::set_torch_and_zoom(self.torch, self.zoom);
        self.info_soon();
    }

    fn set_torch(&mut self, torch: bool) {
        self.torch = torch && self.stream.as_ref().is_some_and(|s| s.camera.flash);
        camera::set_torch_and_zoom(self.torch, self.zoom);
        self.info_soon();
    }

    fn switch_camera(&mut self) {
        if self.cameras.len() < 2 {
            return;
        }
        let current = self
            .stream
            .as_ref()
            .map_or(&self.prefs.camera, |s| &s.camera.id);
        let next = self
            .cameras
            .iter()
            .position(|c| &c.id == current)
            .map_or(0, |i| (i + 1) % self.cameras.len());
        self.prefs.camera = self.cameras[next].id.clone();
        java::save_prefs(&self.prefs);
        self.restart_stream();
    }

    fn info_soon(&mut self) {
        self.info_due = Some(Instant::now() + Duration::from_millis(150));
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Searching => self.net = Net::Searching,
            Event::Lost => self.net = Net::Lost,
            Event::Connected { name, usb, codecs } => {
                self.net = Net::Connected { name, usb };
                let changed = self.pc_codecs != Some(codecs);
                self.pc_codecs = Some(codecs);
                // HEVC goes away for a PC that cannot decode it, and comes back for one that can.
                let wrong_codec = self.prefs.codec == 1
                    && self
                        .stream
                        .as_ref()
                        .is_some_and(|s| (s.codec == 1) != (codecs & 2 != 0));
                if changed && wrong_codec {
                    self.restart_stream();
                }
                self.info_soon();
            }
            Event::Settings(text) => {
                let change = config::apply_set(&text, &mut self.prefs, &self.cameras);
                if let Some(torch) = change.torch {
                    self.set_torch(torch);
                }
                if let Some(zoom) = change.zoom {
                    self.set_zoom(zoom);
                }
                if change.restart {
                    java::save_prefs(&self.prefs);
                    self.restart_stream();
                }
                self.info_soon();
            }
            Event::KeyFrameRequested => camera::request_key_frame(),
        }
    }

    /// Everything that is checked every now and then; runs before each frame of the UI.
    fn tick(&mut self) {
        let Some(running) = &self.running else { return };
        let client = running.client.clone();
        let events: Vec<_> = running.events.try_iter().collect();
        for event in events {
            self.on_event(event);
        }

        let display = java::display_degrees();
        if display != self.display {
            self.display = display;
            // The cutout moves to the other side.
            java::immersive(&self.app);
            if let Some(stream) = &self.stream {
                let rotation = config::rotation(
                    stream.camera.facing,
                    stream.camera.sensor_orientation,
                    display,
                );
                if rotation != self.rotation {
                    self.rotation = rotation;
                    client.send_orientation(rotation);
                }
            }
        }

        camera::tick();
        if let Some(error) = camera::take_error() {
            self.error = Some(error);
        }

        let seconds = self.last_stats.elapsed().as_secs_f64();
        if seconds >= 1.0 {
            self.last_stats = Instant::now();
            let stats = client.stats();
            self.encoded_fps = f64::from(camera::take_encoded_frames()) / seconds;
            self.sent_fps = f64::from(stats.sent_frames.swap(0, Ordering::Relaxed)) / seconds;
            self.sent_mbps =
                stats.sent_bytes.swap(0, Ordering::Relaxed) as f64 * 8.0 / seconds / 1e6;
            self.seconds += 1;
            if self.seconds % 5 == 1 {
                let battery = java::battery();
                if (battery.percent, battery.charging)
                    != (self.battery.percent, self.battery.charging)
                {
                    self.battery = battery;
                    self.info_soon();
                }
            }
            // Keeps the PC's copy fresh.
            if self.seconds.is_multiple_of(20) {
                self.info_soon();
            }
        }

        if self.info_due.is_some_and(|due| due <= Instant::now()) {
            self.info_due = None;
            if client.is_connected() {
                client.send_info(config::phone_info(
                    &self.cameras,
                    &self.prefs,
                    self.stream.as_ref(),
                    &self.battery,
                    self.torch,
                    self.zoom,
                ));
            }
        }
    }

    fn status(&self) -> (String, Color32) {
        match &self.net {
            Net::Starting => (t("Indítás…", "Starting…").into(), WARN),
            Net::Searching => (
                t(
                    "Számítógép keresése… (indítsd el a PhoneCam-et a gépen)",
                    "Looking for the PC… (start PhoneCam on the computer)",
                )
                .into(),
                WARN,
            ),
            Net::Connected { name, usb } => (
                format!(
                    "{}{name}{}",
                    t("Csatlakozva: ", "Connected: "),
                    if *usb { " (USB)" } else { " (Wi-Fi)" }
                ),
                GOOD,
            ),
            Net::Lost => (
                t(
                    "Kapcsolat megszakadt, újracsatlakozás…",
                    "Connection lost, reconnecting…",
                )
                .into(),
                WARN,
            ),
        }
    }

    fn details(&self) -> String {
        let mut text = String::new();
        if let Some(s) = &self.stream {
            text = format!(
                "{}×{} · {} fps · {} · {} Mbps",
                s.width,
                s.height,
                s.fps,
                config::codec_name(s.codec),
                s.bitrate / 1_000_000
            );
            if s.high_speed {
                text += t(" · nagysebességű mód (", " · high-speed mode (");
                text += &format!("{}→{} fps)", s.capture_fps, s.fps);
            }
            if let Some(note) = &s.note {
                text += "\n";
                text += note;
            }
            text += "\n";
        }
        text += &format!("{}{:.0} fps", t("Kódolt: ", "Encoded: "), self.encoded_fps);
        if matches!(self.net, Net::Connected { .. }) {
            text += &format!(
                " · {}{:.0} fps, {:.1} Mbps",
                t("küldés: ", "sending: "),
                self.sent_fps,
                self.sent_mbps
            );
        }
        text
    }
}

/// The settings being edited.
struct Form {
    english: bool,
    camera: String,
    size: (u32, u32),
    fps: u32,
    codec: u8,
    bitrate: u32,
    stabilization: bool,
    manual_ip: String,
    keypad: bool,
}

impl Form {
    fn new(engine: &Engine) -> Self {
        let p = &engine.prefs;
        Self {
            english: lang::english(),
            camera: engine
                .stream
                .as_ref()
                .map_or(&p.camera, |s| &s.camera.id)
                .clone(),
            size: (p.width, p.height),
            fps: p.fps,
            codec: p.codec,
            bitrate: p.bitrate,
            stabilization: p.stabilization,
            manual_ip: p.manual_ip.clone(),
            keypad: false,
        }
    }

    fn save(self, engine: &mut Engine) {
        let p = &mut engine.prefs;
        p.camera = self.camera;
        (p.width, p.height) = self.size;
        p.fps = self.fps;
        p.codec = self.codec;
        p.bitrate = self.bitrate;
        p.stabilization = self.stabilization;
        p.manual_ip = self.manual_ip.trim().to_string();
        p.language = if self.english { "en" } else { "hu" }.into();
        lang::set_english(self.english);
        java::save_prefs(p);
        if let Some(running) = &engine.running {
            running.client.set_manual_ip(&engine.prefs.manual_ip);
        }
        engine.restart_stream();
    }
}

struct App {
    settings: Option<Form>,
    dimmed: bool,
    focus_mark: Option<(Pos2, Instant)>,
}

fn style(ctx: &egui::Context) {
    // Roboto has the Hungarian ő and ű in the same style as the other letters.
    if let Ok(data) = std::fs::read("/system/fonts/Roboto-Regular.ttf") {
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("roboto".into(), Arc::new(egui::FontData::from_owned(data)));
        let family = fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default();
        family.insert(0, "roboto".into());
        // Last resort: the only built-in font with the arrow of "60→30 fps".
        family.push("Hack".into());
        ctx.set_fonts(fonts);
    }
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.spacing.interact_size = vec2(48.0, 48.0);
        style.spacing.button_padding = vec2(16.0, 12.0);
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.icon_width = 24.0;
        style.interaction.selectable_labels = false;
        for (kind, font) in &mut style.text_styles {
            font.size = match kind {
                egui::TextStyle::Heading => 22.0,
                egui::TextStyle::Small => 13.0,
                _ => 16.0,
            };
        }
        let visuals = &mut style.visuals;
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        let widgets = &mut visuals.widgets;
        for widget in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
        ] {
            widget.corner_radius = CornerRadius::same(12);
            widget.fg_stroke.color = Color32::WHITE;
        }
        widgets.inactive.weak_bg_fill = Color32::from_rgb(40, 45, 58);
        widgets.inactive.bg_fill = Color32::from_rgb(40, 45, 58);
    });
}

/// A round button with its name under it, for the edge of the picture.
fn round_button(ui: &mut Ui, icon: &str, label: &str, on: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(112.0, 76.0), Sense::click());
    let painter = ui.painter();
    let center = pos2(rect.center().x, rect.top() + 26.0);
    let fill = if response.is_pointer_button_down_on() {
        Color32::from_rgb(70, 76, 92)
    } else if on {
        ACCENT
    } else {
        CARD
    };
    painter.circle(
        center,
        26.0,
        fill,
        Stroke::new(1.0, Color32::from_white_alpha(70)),
    );
    painter.text(
        center,
        Align2::CENTER_CENTER,
        icon,
        FontId::proportional(23.0),
        Color32::WHITE,
    );
    let under = pos2(rect.center().x, rect.top() + 63.0);
    let font = FontId::proportional(12.0);
    // A shadow keeps it readable over a bright picture.
    let shadow = Color32::from_black_alpha(150);
    painter.text(
        under + vec2(0.6, 0.6),
        Align2::CENTER_CENTER,
        label,
        font.clone(),
        shadow,
    );
    painter.text(under, Align2::CENTER_CENTER, label, font, Color32::WHITE);
    response.clicked()
}

fn zoom_bar(ui: &mut Ui, engine: &mut Engine, width: f32) {
    let Some(range) = engine
        .stream
        .as_ref()
        .map(|s| s.camera.zoom)
        .filter(|z| z.1 > z.0 + 0.01)
    else {
        return;
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 52.0), Sense::click_and_drag());
    let (left, right) = (rect.left() + 76.0, rect.right() - 24.0);
    if let Some(p) = response.interact_pointer_pos() {
        engine.set_zoom(config::bar_to_zoom((p.x - left) / (right - left), range));
    }
    let painter = ui.painter();
    painter.rect_filled(rect, 26.0, CARD);
    let y = rect.center().y;
    let text = format!("{:.1}×", engine.zoom);
    painter.text(
        pos2(rect.left() + 40.0, y),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(17.0),
        Color32::WHITE,
    );
    let x = left + (right - left) * config::zoom_to_bar(engine.zoom, range);
    painter.line_segment(
        [pos2(left, y), pos2(right, y)],
        Stroke::new(4.0, Color32::from_white_alpha(60)),
    );
    painter.line_segment([pos2(left, y), pos2(x, y)], Stroke::new(4.0, ACCENT));
    painter.circle(pos2(x, y), 11.0, Color32::WHITE, Stroke::new(3.0, ACCENT));
}

/// A row of options of which one is picked.
fn chips<T: PartialEq>(ui: &mut Ui, value: &mut T, options: impl IntoIterator<Item = (String, T)>) {
    ui.horizontal_wrapped(|ui| {
        for (label, option) in options {
            let selected = *value == option;
            if ui
                .add(
                    Button::new(label)
                        .selected(selected)
                        .frame_when_inactive(true),
                )
                .clicked()
            {
                *value = option;
            }
        }
    });
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(title).small().color(MUTED));
}

fn form_fields(ui: &mut Ui, form: &mut Form, engine: &Engine) {
    section(ui, "Nyelv / Language");
    chips(
        ui,
        &mut form.english,
        [("Magyar".to_string(), false), ("English".to_string(), true)],
    );

    let cameras = &engine.cameras;
    section(ui, t("Kamera", "Camera"));
    let shown = config::choose_camera(cameras, &form.camera);
    let mut id = shown.map(|c| c.id.clone()).unwrap_or_default();
    chips(
        ui,
        &mut id,
        cameras
            .iter()
            .map(|c| (config::camera_label(c), c.id.clone())),
    );
    form.camera = id;

    if let Some(shown) = config::choose_camera(cameras, &form.camera) {
        section(ui, t("Felbontás", "Resolution"));
        chips(ui, &mut form.size, config::resolution_choices(shown));
        section(ui, t("Képkocka/mp", "Frame rate"));
        chips(ui, &mut form.fps, config::fps_choices(shown));
    }

    section(ui, t("Kodek", "Codec"));
    let mut hevc = t(
        "H.265 (HEVC): jobb kép ugyanannyi sávszélen",
        "H.265 (HEVC): better image at the same bitrate",
    )
    .to_string();
    if engine.pc_codecs.is_some_and(|m| m & 2 == 0) {
        hevc += t(" (a PC nem tudja)", " (PC cannot decode)");
    }
    let h264 = t(
        "H.264 (AVC): legjobb kompatibilitás",
        "H.264 (AVC): best compatibility",
    );
    chips(ui, &mut form.codec, [(h264.to_string(), 0), (hevc, 1)]);

    section(ui, t("Bitráta", "Bitrate"));
    let rates = config::BITRATES.map(|r| {
        let label = if r == 0 {
            t("Automatikus", "Automatic").to_string()
        } else {
            format!("{r} Mbps")
        };
        (label, r)
    });
    chips(ui, &mut form.bitrate, rates);

    ui.add_space(10.0);
    ui.checkbox(
        &mut form.stabilization,
        t(
            "Képstabilizálás (EIS): nyugodtabb kép, de több késés",
            "Stabilization (EIS): steadier image, more delay",
        ),
    );

    section(
        ui,
        t(
            "PC IP címe (ha az automatikus keresés nem találja)",
            "PC IP address (if it is not found automatically)",
        ),
    );
    // Our own number pad: NativeActivity gets no text from the soft keyboard.
    let shown = if form.manual_ip.is_empty() {
        RichText::new(t(
            "pl. 192.168.1.10, üresen automatikus",
            "e.g. 192.168.1.10, empty = automatic",
        ))
        .color(MUTED)
    } else {
        RichText::new(&form.manual_ip)
    };
    if ui
        .add(Button::new(shown).min_size(vec2(ui.available_width(), 48.0)))
        .clicked()
    {
        form.keypad = !form.keypad;
    }
    if form.keypad {
        let width = (ui.available_width() - 16.0) / 3.0;
        for row in [
            ["1", "2", "3"],
            ["4", "5", "6"],
            ["7", "8", "9"],
            [".", "0", "⬅"],
        ] {
            ui.horizontal(|ui| {
                for key in row {
                    if ui
                        .add(Button::new(key).min_size(vec2(width, 48.0)))
                        .clicked()
                    {
                        if key == "⬅" {
                            form.manual_ip.pop();
                        } else if form.manual_ip.len() < 100 {
                            form.manual_ip += key;
                        }
                    }
                }
            });
        }
        if ui
            .add(Button::new(t("Törlés", "Clear")).min_size(vec2(ui.available_width(), 48.0)))
            .clicked()
        {
            form.manual_ip.clear();
        }
    }

    ui.add_space(14.0);
    ui.label(RichText::new(t(
        "USB: kapcsold be az USB hibakeresést (Fejlesztői beállítások), dugd be a kábelt, \
         és a PhoneCam magától átvált: ez a legkisebb késés.",
        "USB: enable USB debugging (Developer options) and plug in the cable, PhoneCam switches \
         over by itself, this has the lowest delay.",
    ))
    .small());
    if let Some(shown) = config::choose_camera(cameras, &form.camera) {
        ui.add_space(8.0);
        ui.label(
            RichText::new(config::describe_fps(shown))
                .small()
                .color(MUTED),
        );
    }
}

impl App {
    fn picture(&mut self, ui: &mut Ui, engine: &Engine, screen: Rect) {
        ui.painter().rect_filled(screen, 0.0, Color32::BLACK);
        let Some(stream) = &engine.stream else { return };
        let aspect = config::preview_aspect(
            stream.preview,
            stream.camera.sensor_orientation,
            engine.display,
        );
        let mut size = vec2(screen.width(), screen.width() / aspect);
        if size.y > screen.height() {
            size = vec2(screen.height() * aspect, screen.height());
        }
        let rect = Rect::from_center_size(screen.center(), size);
        let (preview, degrees) = (engine.preview.clone(), engine.display);
        let callback = eframe::egui_glow::CallbackFn::new(move |_, painter| {
            preview.paint(painter.gl(), degrees)
        });
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(callback),
        });

        let response = ui.interact(rect, ui.scope_id().with("picture"), Sense::click());
        if response.clicked()
            && let Some(p) = response.interact_pointer_pos()
        {
            let at = (p - rect.min) / rect.size();
            let front = stream.camera.facing == Some(FACING_FRONT);
            camera::focus(config::tap_to_sensor((at.x, at.y), engine.rotation, front));
            self.focus_mark = Some((p, Instant::now()));
        }
        if let Some((p, since)) = self.focus_mark {
            if since.elapsed() < Duration::from_millis(800) {
                let mark = Rect::from_center_size(p, Vec2::splat(64.0));
                ui.painter().rect_stroke(
                    mark,
                    32.0,
                    Stroke::new(2.0, Color32::WHITE),
                    StrokeKind::Middle,
                );
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            } else {
                self.focus_mark = None;
            }
        }
    }

    fn controls(&mut self, ctx: &egui::Context, engine: &mut Engine, safe: Rect) {
        Area::new(egui::Id::unique("status"))
            .fixed_pos(safe.min)
            .fade_in(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(CARD)
                    .corner_radius(16)
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.set_max_width((safe.width() * 0.55).min(420.0));
                        let (status, color) = engine.status();
                        ui.horizontal_top(|ui| {
                            let (dot, _) = ui.allocate_exact_size(vec2(12.0, 20.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 5.0, color);
                            ui.add(egui::Label::new(RichText::new(status).color(color)).wrap());
                        });
                        ui.label(
                            RichText::new(engine.details())
                                .small()
                                .color(Color32::WHITE),
                        );
                        if let Some(error) = &engine.error {
                            ui.label(RichText::new(format!("⚠ {error}")).color(BAD));
                            if !java::has_camera_permission()
                                && ui
                                    .add(
                                        Button::new(t("Beállítások megnyitása", "Open settings"))
                                            .min_size(vec2(160.0, 48.0)),
                                    )
                                    .clicked()
                            {
                                java::open_app_settings();
                            }
                        }
                    });
            });

        let buttons = Area::new(egui::Id::unique("buttons"))
            .pivot(Align2::RIGHT_CENTER)
            .fixed_pos(pos2(safe.right(), safe.center().y))
            .fade_in(false);
        buttons.show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.vertical(|ui| {
                if round_button(ui, "⚙", t("Beállítások", "Settings"), false) {
                    self.settings = Some(Form::new(engine));
                }
                if engine.cameras.len() > 1
                    && round_button(ui, "🔄", t("Kameraváltás", "Switch camera"), false)
                {
                    engine.switch_camera();
                }
                if engine.stream.as_ref().is_some_and(|s| s.camera.flash) {
                    let label = if engine.torch {
                        t("Vaku: BE", "Flash: ON")
                    } else {
                        t("Vaku", "Flash")
                    };
                    if round_button(ui, "🔦", label, engine.torch) {
                        engine.set_torch(!engine.torch);
                    }
                }
                if round_button(ui, "🌙", t("Képernyő sötétítése", "Dim screen"), false) {
                    self.dimmed = true;
                    java::dim_screen(&engine.app, true);
                }
            });
        });

        Area::new(egui::Id::unique("zoom"))
            .pivot(Align2::CENTER_BOTTOM)
            .fixed_pos(safe.center_bottom())
            .fade_in(false)
            .show(ctx, |ui| {
                zoom_bar(ui, engine, (safe.width() * 0.45).min(380.0))
            });
    }

    /// The settings in a panel on the right; a tap beside it cancels.
    fn settings_panel(
        &mut self,
        ctx: &egui::Context,
        engine: &mut Engine,
        screen: Rect,
        safe: Rect,
    ) {
        let Some(mut form) = self.settings.take() else {
            return;
        };
        let (mut cancel, mut save) = (false, false);
        Area::new(egui::Id::unique("settings"))
            .fixed_pos(screen.min)
            .fade_in(false)
            .show(ctx, |ui| {
                cancel = ui.allocate_rect(screen, Sense::click()).clicked();
                ui.painter()
                    .rect_filled(screen, 0.0, Color32::from_black_alpha(110));
                let width = (screen.width() * 0.6).clamp(320.0, 520.0);
                let panel =
                    Rect::from_min_max(pos2(safe.right() - width, screen.top()), screen.max);
                // Swallows taps between the widgets.
                ui.interact(panel, ui.scope_id().with("panel"), Sense::click());
                ui.painter().rect_filled(
                    panel,
                    CornerRadius {
                        nw: 20,
                        sw: 20,
                        ne: 0,
                        se: 0,
                    },
                    PANEL,
                );
                let inside = Rect::from_min_max(
                    pos2(panel.left() + 20.0, safe.top()),
                    pos2(safe.right() - 8.0, screen.bottom()),
                );
                ui.scope_builder(UiBuilder::new().max_rect(inside), |ui| {
                    ui.horizontal(|ui| {
                        ui.heading(
                            RichText::new(t("Beállítások", "Settings")).color(Color32::WHITE),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            save = ui
                                .add(Button::new(t("Mentés", "Save")).fill(ACCENT))
                                .clicked();
                            cancel |= ui.button(t("Mégse", "Cancel")).clicked();
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            form_fields(ui, &mut form, engine);
                            ui.add_space(24.0);
                        });
                });
            });
        if save {
            form.save(engine);
        } else if !cancel {
            self.settings = Some(form);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut guard = engine();
        let Some(engine) = guard.as_mut() else { return };
        engine.tick();

        let screen = ctx.viewport_rect();
        let [left, top, right, bottom] = std::array::from_fn(|i| {
            CUTOUT[i].load(Ordering::Relaxed) as f32 / ctx.pixels_per_point()
        });
        let safe = Rect::from_min_max(
            screen.min + vec2(left, top),
            screen.max - vec2(right, bottom),
        )
        .shrink(12.0);

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::BrowserBack)) {
            if self.dimmed {
                self.dimmed = false;
                java::dim_screen(&engine.app, false);
            } else if self.settings.take().is_none() {
                java::move_to_back();
            }
        }

        // Also while dimmed: the camera stops if nobody takes its preview frames.
        self.picture(ui, engine, screen);
        if self.dimmed {
            Area::new(egui::Id::unique("dim"))
                .fixed_pos(screen.min)
                .fade_in(false)
                .show(&ctx, |ui| {
                    let tap = ui.allocate_rect(screen, Sense::click());
                    ui.painter().rect_filled(screen, 0.0, Color32::BLACK);
                    if tap.clicked() {
                        self.dimmed = false;
                        java::dim_screen(&engine.app, false);
                    }
                });
        } else if self.settings.is_some() {
            self.settings_panel(&ctx, engine, screen, safe);
        } else {
            self.controls(&ctx, engine, safe);
        }

        let soon = if engine.info_due.is_some() { 150 } else { 500 };
        ctx.request_repaint_after(Duration::from_millis(soon));
    }
}

fn create(cc: &eframe::CreationContext<'_>, app: AndroidApp) -> Result<App, String> {
    let gl = cc.gl.as_ref().ok_or("no OpenGL")?;
    let prefs = java::load_prefs();
    lang::apply(&prefs.language, &java::phone_language());
    style(&cc.egui_ctx);
    camera::set_waker(cc.egui_ctx.clone());
    let preview = Arc::new(Preview::new(gl)?);
    let mut guard = engine();
    let engine = guard.insert(Engine {
        app,
        ctx: cc.egui_ctx.clone(),
        preview,
        prefs,
        cameras: Vec::new(),
        running: None,
        asked_permission: false,
        net: Net::Starting,
        pc_codecs: None,
        stream: None,
        rotation: 0,
        display: 90,
        torch: false,
        zoom: 1.0,
        error: None,
        battery: Battery {
            percent: None,
            charging: false,
        },
        encoded_fps: 0.0,
        sent_fps: 0.0,
        sent_mbps: 0.0,
        last_stats: Instant::now(),
        seconds: 0,
        info_due: None,
    });
    if RESUMED.load(Ordering::SeqCst) {
        engine.resume();
    }
    Ok(App {
        settings: None,
        dimmed: false,
        focus_mark: None,
    })
}

pub fn run(app: AndroidApp) -> Result<(), String> {
    java::init(&app)?;
    let options = eframe::NativeOptions {
        android_app: Some(app.clone()),
        ..Default::default()
    };
    eframe::run_native(
        "PhoneCam",
        options,
        Box::new(move |cc| Ok(Box::new(create(cc, app)?))),
    )
    .map_err(|e| e.to_string())
}
