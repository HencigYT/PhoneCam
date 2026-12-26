//! Which camera mode and encoder settings to use, from what the phone offers and what was asked.

use crate::lang::t;
use phonecam_core::info::{PhoneCamera, PhoneInfo};
use phonecam_core::protocol::{CODEC_H264, CODEC_HEVC, Config, key_values};

pub const RESOLUTIONS: [(u32, u32); 4] = [(3840, 2160), (2560, 1440), (1920, 1080), (1280, 720)];
pub const BITRATES: [u32; 9] = [0, 6, 10, 15, 20, 30, 40, 60, 80];

/// `CameraCharacteristics.LENS_FACING` values.
pub const FACING_FRONT: i32 = 0;
pub const FACING_BACK: i32 = 1;
pub const FACING_EXTERNAL: i32 = 2;

pub type Size = (u32, u32);
pub type Range = (u32, u32);

/// What one camera can do.
#[derive(Clone, Debug, Default)]
pub struct Camera {
    pub id: String,
    pub facing: Option<i32>,
    pub sensor_orientation: u32,
    /// Encoder input sizes with the shortest frame duration in ns (`None`: unknown).
    pub video: Vec<(Size, Option<u64>)>,
    pub preview: Vec<Size>,
    pub fps_ranges: Vec<Range>,
    /// Sizes of the constrained high-speed mode with their fps ranges; empty without it.
    pub high_speed: Vec<(Size, Vec<Range>)>,
    pub realtime: bool,
    pub stabilization: bool,
    pub ois: bool,
    pub flash: bool,
    pub continuous_af: bool,
    pub max_af: i32,
    pub max_ae: i32,
    /// left, top, right, bottom
    pub active_array: Option<[i32; 4]>,
    pub zoom: (f32, f32),
    pub focal_length: Option<f32>,
    pub multi_lens: bool,
}

/// Saved settings (same names as the old app used).
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub camera: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: u8,
    /// Mbit/s, 0 = automatic.
    pub bitrate: u32,
    pub stabilization: bool,
    pub manual_ip: String,
    /// "hu", "en" or "" (follow the phone).
    pub language: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            camera: String::new(),
            width: 1920,
            height: 1080,
            fps: 60,
            codec: CODEC_H264,
            bitrate: 0,
            stabilization: false,
            manual_ip: String::new(),
            language: String::new(),
        }
    }
}

/// A fully resolved camera and encoder setup.
#[derive(Clone, Debug)]
pub struct Stream {
    pub camera: Camera,
    pub codec: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// What the camera runs at; the encoder keeps `fps` of it.
    pub capture_fps: u32,
    pub high_speed: bool,
    pub fps_range: Range,
    /// Bits per second.
    pub bitrate: u32,
    pub preview: Size,
    pub stabilization: bool,
    /// Why the stream differs from what was asked for.
    pub note: Option<String>,
}

impl Stream {
    pub fn wire(&self, rotation: u16) -> Config {
        Config {
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate: self.bitrate,
            rotation,
            realtime_clock: self.camera.realtime,
        }
    }
}

pub fn codec_name(codec: u8) -> &'static str {
    if codec == CODEC_HEVC {
        "H.265"
    } else {
        "H.264"
    }
}

/// The saved camera, else the first back camera, else any.
pub fn choose_camera<'a>(cameras: &'a [Camera], id: &str) -> Option<&'a Camera> {
    cameras
        .iter()
        .find(|c| c.id == id)
        .or_else(|| cameras.iter().find(|c| c.facing == Some(FACING_BACK)))
        .or(cameras.first())
}

fn area((w, h): Size) -> u64 {
    u64::from(w) * u64::from(h)
}

pub fn supports_size(c: &Camera, size: Size) -> bool {
    c.video.iter().any(|v| v.0 == size)
}

fn can_do_fps(c: &Camera, size: Size, fps: u32) -> bool {
    match c.video.iter().find(|v| v.0 == size).and_then(|v| v.1) {
        Some(ns) => ns <= 1_000_000_000 / u64::from(fps.max(1)) + 100_000,
        None => fps <= 30,
    }
}

/// The range ending at `fps` with the highest lower bound.
pub fn fps_range_for(c: &Camera, fps: u32) -> Option<Range> {
    c.fps_ranges
        .iter()
        .filter(|r| r.1 == fps)
        .max_by_key(|r| r.0)
        .copied()
}

/// The slowest fixed rate of at least 60 the high-speed mode has for this size.
pub fn high_speed_range(c: &Camera, size: Size) -> Option<Range> {
    let ranges = &c.high_speed.iter().find(|s| s.0 == size)?.1;
    ranges
        .iter()
        .filter(|r| r.0 == r.1 && r.1 >= 60)
        .min_by_key(|r| r.1)
        .copied()
}

/// Bits per second; `mbps` 0 means automatic.
pub fn bitrate(mbps: u32, width: u32, height: u32, fps: u32, codec: u8) -> u32 {
    let mbps = if mbps > 0 {
        mbps.min(200)
    } else {
        let mut auto = f64::from(width) * f64::from(height) * f64::from(fps) * 0.16 / 1e6;
        if codec == CODEC_HEVC {
            auto *= 0.7;
        }
        auto.clamp(6.0, 60.0).round() as u32
    };
    mbps * 1_000_000
}

/// The widest preview of the stream's shape, at most 1080p.
pub fn preview_size(c: &Camera, width: u32, height: u32) -> Size {
    let aspect = f64::from(width) / f64::from(height.max(1));
    c.preview
        .iter()
        .filter(|&&(w, h)| (f64::from(w) / f64::from(h.max(1)) - aspect).abs() <= 0.01)
        .filter(|&&s| area(s) <= 1920 * 1080)
        .max_by_key(|s| s.0)
        .copied()
        .unwrap_or((width.min(1920), height.min(1080)))
}

/// Rotation that turns the raw sensor image upright for the way the phone is held.
pub fn rotation(facing: Option<i32>, sensor_orientation: u32, display_degrees: u32) -> u16 {
    let (sensor, display) = (sensor_orientation % 360, display_degrees % 360);
    let degrees = if facing == Some(FACING_FRONT) {
        sensor + display
    } else {
        sensor + 360 - display
    };
    (degrees % 360) as u16
}

/// `pc_codecs` is the PC's mask (1 = H.264, 2 = H.265), `None` until connected.
/// `encodes(codec, width, height, fps)` says whether the phone has an encoder for it.
pub fn resolve(
    camera: &Camera,
    prefs: &Prefs,
    pc_codecs: Option<u8>,
    encodes: impl Fn(u8, u32, u32, u32) -> bool,
) -> Result<Stream, String> {
    let mut codec = if prefs.codec == CODEC_HEVC {
        CODEC_HEVC
    } else {
        CODEC_H264
    };
    let mut note = None;
    if codec == CODEC_HEVC && pc_codecs.is_some_and(|m| m & 2 == 0) {
        codec = CODEC_H264;
        note = Some(
            t(
                "A PC nem tud HEVC-t, H.264 megy helyette",
                "The PC cannot decode HEVC, using H.264",
            )
            .to_string(),
        );
    }

    let wanted = area((prefs.width, prefs.height));
    let mut size = RESOLUTIONS
        .into_iter()
        .find(|&r| area(r) <= wanted && supports_size(camera, r))
        .or_else(|| camera.video.first().map(|v| v.0))
        .ok_or_else(|| t("nincs videó felbontás", "no video size").to_string())?;

    let mut fps = 30;
    let mut high_speed = None;
    if prefs.fps >= 60 {
        let asked = size;
        for r in RESOLUTIONS.into_iter().filter(|&r| area(r) <= area(asked)) {
            if supports_size(camera, r)
                && fps_range_for(camera, 60).is_some()
                && can_do_fps(camera, r, 60)
            {
                (size, fps) = (r, 60);
                break;
            }
            if let Some(range) = high_speed_range(camera, r) {
                (size, fps, high_speed) = (r, 60, Some(range));
                break;
            }
        }
        if fps == 60 && size != asked {
            add_note(
                &mut note,
                t(
                    &format!(
                        "{}×{}-ban nincs 60 fps, ezért {}p60 megy",
                        asked.0, asked.1, size.1
                    ),
                    &format!("No 60 fps at {}×{}, using {}p60", asked.0, asked.1, size.1),
                ),
            );
        } else if fps != 60 {
            add_note(
                &mut note,
                t(
                    "Ez a kamera nem ad 60 fps-t, 30 fps megy",
                    "This camera has no 60 fps, using 30 fps",
                ),
            );
        }
    }

    let normal_range = |fps| fps_range_for(camera, fps).unwrap_or((15, 30));
    let mut fps_range = high_speed.unwrap_or_else(|| normal_range(fps));
    if !encodes(codec, size.0, size.1, fps) {
        if codec == CODEC_HEVC {
            codec = CODEC_H264;
            add_note(
                &mut note,
                t(
                    "A telefon nem tud HEVC-t ebben a módban, H.264 megy",
                    "The phone cannot encode HEVC in this mode, using H.264",
                ),
            );
        }
        if !encodes(codec, size.0, size.1, fps) {
            (size, fps, high_speed) = ((1920, 1080), 30, None);
            fps_range = normal_range(30);
        }
    }

    Ok(Stream {
        codec,
        width: size.0,
        height: size.1,
        fps,
        capture_fps: fps_range.1,
        high_speed: high_speed.is_some(),
        fps_range,
        bitrate: bitrate(prefs.bitrate, size.0, size.1, fps, codec),
        preview: if high_speed.is_some() {
            size
        } else {
            preview_size(camera, size.0, size.1)
        },
        stabilization: high_speed.is_none() && prefs.stabilization && camera.stabilization,
        note,
        camera: camera.clone(),
    })
}

fn add_note(note: &mut Option<String>, more: &str) {
    match note {
        Some(n) => {
            n.push('\n');
            n.push_str(more);
        }
        None => *note = Some(more.to_string()),
    }
}

/// "4K (3840×2160)" and friends, the ones this camera can record.
pub fn resolution_choices(c: &Camera) -> Vec<(String, Size)> {
    let mut out: Vec<_> = RESOLUTIONS
        .into_iter()
        .filter(|&r| supports_size(c, r))
        .map(|(w, h)| {
            let name = if h == 2160 {
                "4K".to_string()
            } else {
                format!("{h}p")
            };
            (format!("{name} ({w}×{h})"), (w, h))
        })
        .collect();
    if out.is_empty() {
        out.push(("1080p (1920×1080)".into(), (1920, 1080)));
    }
    out
}

pub fn fps_choices(c: &Camera) -> Vec<(String, u32)> {
    let high_speed: Vec<_> = RESOLUTIONS
        .into_iter()
        .filter(|&r| high_speed_range(c, r).is_some())
        .map(|r| format!("{}p", r.1))
        .collect();
    let mut out = Vec::new();
    if fps_range_for(c, 60).is_some() {
        out.push(("60 fps".to_string(), 60));
    } else if !high_speed.is_empty() {
        let prefix = t("60 fps (nagysebességű mód, ", "60 fps (high-speed mode, ");
        out.push((format!("{prefix}{})", high_speed.join("/")), 60));
    }
    out.push(("30 fps".to_string(), 30));
    out
}

pub fn camera_label(c: &Camera) -> String {
    let side = match c.facing {
        Some(FACING_BACK) => t("Hátsó", "Back"),
        Some(FACING_FRONT) => t("Előlapi", "Front"),
        Some(FACING_EXTERNAL) => t("Külső", "External"),
        _ => t("Kamera", "Camera"),
    };
    let mut label = format!("{side} #{}", c.id);
    if let Some(mm) = c.focal_length {
        label.push_str(&format!(", {mm:.1} mm"));
    }
    if c.multi_lens {
        label.push_str(t(
            ", több lencse (zoommal vált)",
            ", multi-lens (zoom switches)",
        ));
    }
    label
}

/// Frame rate capabilities, shown in the settings for diagnostics.
pub fn describe_fps(c: &Camera) -> String {
    let ranges = |r: &[Range]| {
        r.iter()
            .map(|(a, b)| format!("[{a}, {b}]"))
            .collect::<Vec<_>>()
    };
    let mut s = format!(
        "{}{}",
        t("Normál mód fps: ", "Normal mode fps: "),
        ranges(&c.fps_ranges).join(" ")
    );
    s.push_str(t("\nNagysebességű mód: ", "\nHigh-speed mode: "));
    if c.high_speed.is_empty() {
        s.push_str(t("nincs", "none"));
    } else {
        for ((w, h), r) in &c.high_speed {
            s.push_str(&format!("{w}×{h} {}  ", ranges(r).concat()));
        }
    }
    s
}

pub struct Battery {
    pub percent: Option<u8>,
    pub charging: bool,
}

/// The report for the PC window.
pub fn phone_info(
    cameras: &[Camera],
    prefs: &Prefs,
    stream: Option<&Stream>,
    battery: &Battery,
    torch: bool,
    zoom: f32,
) -> String {
    let (zoom_min, zoom_max) = stream.map_or((1.0, 1.0), |s| s.camera.zoom);
    PhoneInfo {
        battery: battery.percent,
        charging: battery.charging,
        camera: stream.map_or(&prefs.camera, |s| &s.camera.id).clone(),
        width: stream.map_or(prefs.width, |s| s.width),
        height: stream.map_or(prefs.height, |s| s.height),
        fps: stream.map_or(prefs.fps, |s| s.fps),
        codec: prefs.codec,
        bitrate: prefs.bitrate,
        stabilization: prefs.stabilization,
        torch,
        has_flash: stream.is_some_and(|s| s.camera.flash),
        zoom: if stream.is_some() { zoom } else { 1.0 },
        zoom_min,
        zoom_max,
        cameras: cameras
            .iter()
            .map(|c| PhoneCamera {
                id: c.id.clone(),
                label: camera_label(c),
                resolutions: resolution_choices(c).into_iter().map(|r| r.1).collect(),
                fps: if fps_range_for(c, 60).is_some() || !c.high_speed.is_empty() {
                    vec![60, 30]
                } else {
                    vec![30]
                },
            })
            .collect(),
    }
    .to_text()
}

/// What a SET message from the PC changes.
#[derive(Debug, Default, PartialEq)]
pub struct Change {
    /// The stream has to be restarted (and the settings saved).
    pub restart: bool,
    pub torch: Option<bool>,
    pub zoom: Option<f32>,
}

/// Applies the PC's "key=value" lines; unknown keys and impossible values are ignored.
pub fn apply_set(text: &str, prefs: &mut Prefs, cameras: &[Camera]) -> Change {
    let before = prefs.clone();
    let mut change = Change::default();
    let number = |v: &str, range: std::ops::RangeInclusive<u32>| {
        v.parse::<u32>().ok().filter(|n| range.contains(n))
    };
    for (key, value) in key_values(text) {
        let value = value.trim();
        match key.trim() {
            "camera" if cameras.iter().any(|c| c.id == value) => prefs.camera = value.into(),
            "width" => prefs.width = number(value, 16..=8192).unwrap_or(prefs.width),
            "height" => prefs.height = number(value, 16..=8192).unwrap_or(prefs.height),
            "fps" => prefs.fps = number(value, 1..=960).unwrap_or(prefs.fps),
            "codec" => prefs.codec = number(value, 0..=1).map_or(prefs.codec, |n| n as u8),
            "bitrate" => prefs.bitrate = number(value, 0..=200).unwrap_or(prefs.bitrate),
            "stab" => prefs.stabilization = value == "1",
            "torch" => change.torch = Some(value == "1"),
            "zoom" => {
                change.zoom = value
                    .parse()
                    .ok()
                    .filter(|z: &f32| z.is_finite() && *z > 0.0)
                    .or(change.zoom)
            }
            _ => {}
        }
    }
    change.restart = *prefs != before;
    change
}

/// Zoom at `position` (0..=1) of a logarithmic bar; snaps to 1×.
pub fn bar_to_zoom(position: f32, (min, max): (f32, f32)) -> f32 {
    let zoom = min * (max / min).powf(position.clamp(0.0, 1.0));
    if (zoom - 1.0).abs() < 0.04 && min <= 1.0 {
        1.0
    } else {
        zoom
    }
}

pub fn zoom_to_bar(zoom: f32, (min, max): (f32, f32)) -> f32 {
    if max <= min {
        return 0.0;
    }
    ((zoom / min).ln() / (max / min).ln()).clamp(0.0, 1.0)
}

/// A tap on the upright preview (0..=1) in the sensor's own coordinates.
pub fn tap_to_sensor((mut x, mut y): (f32, f32), rotation: u16, front: bool) -> (f32, f32) {
    if rotation == 180 {
        (x, y) = (1.0 - x, 1.0 - y);
    }
    if front {
        x = 1.0 - x;
    }
    (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))
}

/// The metering rectangle (left, top, right, bottom) around a tap, inside the zoomed sensor area.
pub fn focus_rect((x, y): (f32, f32), [left, top, right, bottom]: [i32; 4], zoom: f32) -> [i32; 4] {
    let zoom = zoom.max(1.0);
    let (w, h) = ((right - left) as f32 / zoom, (bottom - top) as f32 / zoom);
    let (cx, cy) = (((left + right) / 2) as f32, ((top + bottom) / 2) as f32);
    let half = (w.min(h) * 0.08) as i32;
    let px = (cx - w / 2.0 + x * w) as i32;
    let py = (cy - h / 2.0 + y * h) as i32;
    [
        (px - half).max(left),
        (py - half).max(top),
        (px + half).min(right - 1),
        (py + half).min(bottom - 1),
    ]
}

/// Width over height of the preview on screen for a sensor buffer of `size`.
pub fn preview_aspect((w, h): Size, sensor_orientation: u32, display_degrees: u32) -> f32 {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    // Sensors are mounted a quarter turn off or not; only that difference swaps the sides.
    if (sensor_orientation + 360 - display_degrees % 360).is_multiple_of(180) {
        w / h
    } else {
        h / w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera() -> Camera {
        Camera {
            id: "0".into(),
            facing: Some(FACING_BACK),
            sensor_orientation: 90,
            video: vec![
                ((3840, 2160), Some(33_333_333)),
                ((1920, 1080), Some(16_666_666)),
                ((1280, 720), Some(16_666_666)),
            ],
            preview: vec![(1440, 1080), (1280, 720), (1920, 1080), (3840, 2160)],
            fps_ranges: vec![(15, 30), (30, 30), (15, 60), (60, 60)],
            stabilization: true,
            zoom: (0.5, 8.0),
            ..Default::default()
        }
    }

    fn samsung() -> Camera {
        Camera {
            video: vec![
                ((1920, 1080), Some(33_333_333)),
                ((1280, 720), Some(33_333_333)),
            ],
            fps_ranges: vec![(15, 30), (30, 30)],
            high_speed: vec![((1920, 1080), vec![(30, 120), (240, 240), (120, 120)])],
            ..camera()
        }
    }

    fn any(_: u8, _: u32, _: u32, _: u32) -> bool {
        true
    }

    #[test]
    fn normal_60() {
        let s = resolve(&camera(), &Prefs::default(), None, any).unwrap();
        assert_eq!(
            (s.width, s.height, s.fps, s.capture_fps, s.high_speed),
            (1920, 1080, 60, 60, false)
        );
        assert_eq!(
            (s.fps_range, s.preview, s.bitrate, s.note),
            ((60, 60), (1920, 1080), 20_000_000, None)
        );
    }

    #[test]
    fn size_without_60_steps_down_with_a_note() {
        let prefs = Prefs {
            width: 3840,
            height: 2160,
            ..Default::default()
        };
        let s = resolve(&camera(), &prefs, None, any).unwrap();
        assert_eq!((s.height, s.fps), (1080, 60));
        assert!(s.note.unwrap().contains("1080p60"));
        let s = resolve(&camera(), &Prefs { fps: 30, ..prefs }, None, any).unwrap();
        assert_eq!(
            (s.height, s.fps, s.fps_range, s.bitrate),
            (2160, 30, (30, 30), 40_000_000)
        );
    }

    #[test]
    fn high_speed_mode_keeps_60() {
        let prefs = Prefs {
            stabilization: true,
            ..Default::default()
        };
        let s = resolve(&samsung(), &prefs, None, any).unwrap();
        assert_eq!(
            (s.fps, s.capture_fps, s.high_speed, s.fps_range),
            (60, 120, true, (120, 120))
        );
        assert_eq!((s.preview, s.stabilization), ((1920, 1080), false));
        assert_eq!(fps_choices(&samsung())[0].1, 60);
        assert!(fps_choices(&samsung())[0].0.contains("1080p"));
    }

    #[test]
    fn no_60_at_all() {
        let c = Camera {
            high_speed: Vec::new(),
            ..samsung()
        };
        let s = resolve(&c, &Prefs::default(), None, any).unwrap();
        assert_eq!((s.fps, s.fps_range), (30, (30, 30)));
        assert!(s.note.is_some());
        assert_eq!(fps_choices(&c), [("30 fps".to_string(), 30)]);
    }

    #[test]
    fn codec_and_encoder_fallbacks() {
        let prefs = Prefs {
            codec: CODEC_HEVC,
            ..Default::default()
        };
        let s = resolve(&camera(), &prefs, Some(1), any).unwrap();
        assert_eq!((s.codec, s.note.is_some()), (CODEC_H264, true));
        let s = resolve(&camera(), &prefs, Some(3), any).unwrap();
        assert_eq!((s.codec, s.bitrate), (CODEC_HEVC, 14_000_000));
        let s = resolve(&camera(), &prefs, None, |c, _, _, _| c == CODEC_H264).unwrap();
        assert_eq!((s.codec, s.height, s.fps), (CODEC_H264, 1080, 60));
        let s = resolve(&camera(), &prefs, None, |_, _, _, f| f <= 30).unwrap();
        assert_eq!((s.height, s.fps, s.high_speed), (1080, 30, false));
        assert!(resolve(&Camera::default(), &prefs, None, any).is_err());
    }

    #[test]
    fn bitrates() {
        assert_eq!(bitrate(0, 1280, 720, 30, CODEC_H264), 6_000_000);
        assert_eq!(bitrate(0, 3840, 2160, 60, CODEC_H264), 60_000_000);
        assert_eq!(bitrate(15, 3840, 2160, 60, CODEC_H264), 15_000_000);
        assert_eq!(bitrate(u32::MAX, 1, 1, 1, CODEC_H264), 200_000_000);
    }

    #[test]
    fn preview_sizes() {
        assert_eq!(preview_size(&camera(), 3840, 2160), (1920, 1080));
        assert_eq!(preview_size(&Camera::default(), 3840, 2160), (1920, 1080));
    }

    #[test]
    fn rotations() {
        assert_eq!(rotation(Some(FACING_BACK), 90, 90), 0);
        assert_eq!(rotation(Some(FACING_BACK), 90, 270), 180);
        assert_eq!(rotation(Some(FACING_FRONT), 270, 90), 0);
        assert_eq!(rotation(Some(FACING_FRONT), 270, 270), 180);
        assert_eq!(preview_aspect((1920, 1080), 90, 90), 16.0 / 9.0);
        assert_eq!(preview_aspect((1920, 1080), 90, 0), 9.0 / 16.0);
    }

    #[test]
    fn choosing_the_camera() {
        let front = Camera {
            id: "1".into(),
            facing: Some(FACING_FRONT),
            ..camera()
        };
        let list = [front, camera()];
        assert_eq!(choose_camera(&list, "1").unwrap().id, "1");
        assert_eq!(choose_camera(&list, "9").unwrap().id, "0");
        assert!(choose_camera(&[], "").is_none());
    }

    #[test]
    fn set_from_the_pc() {
        let cameras = [camera()];
        let mut p = Prefs::default();
        let c = apply_set(
            "width=1280\nheight=720\nfps=30\ncodec=1\nbitrate=10\nstab=1\ncamera=0\n",
            &mut p,
            &cameras,
        );
        assert!(c.restart);
        assert_eq!(
            (
                p.width,
                p.height,
                p.fps,
                p.codec,
                p.bitrate,
                p.stabilization
            ),
            (1280, 720, 30, 1, 10, true)
        );
        let saved = p.clone();
        let c = apply_set(
            "width=99999999999\nheight=-1\nfps=0\ncodec=7\nbitrate=999\ncamera=5\nzoom=NaN\nnoise\nwidth=1280",
            &mut p,
            &cameras,
        );
        assert_eq!((c, p), (Change::default(), saved.clone()));
        let c = apply_set("torch=1\nzoom=2.5", &mut saved.clone(), &cameras);
        assert_eq!(
            c,
            Change {
                restart: false,
                torch: Some(true),
                zoom: Some(2.5)
            }
        );
    }

    #[test]
    fn info_for_the_pc() {
        let stream = resolve(&camera(), &Prefs::default(), None, any).unwrap();
        let battery = Battery {
            percent: Some(50),
            charging: true,
        };
        let info = PhoneInfo::parse(&phone_info(
            &[camera()],
            &Prefs::default(),
            Some(&stream),
            &battery,
            true,
            2.0,
        ));
        assert_eq!(
            (
                info.battery,
                info.charging,
                info.torch,
                info.zoom,
                info.zoom_min
            ),
            (Some(50), true, true, 2.0, 0.5)
        );
        assert_eq!(
            (info.width, info.fps, info.cameras[0].fps.clone()),
            (1920, 60, vec![60, 30])
        );
    }

    #[test]
    fn zoom_bar_and_focus() {
        let range = (0.5, 8.0);
        assert_eq!(bar_to_zoom(0.0, range), 0.5);
        assert_eq!(bar_to_zoom(zoom_to_bar(1.0, range), range), 1.0);
        assert!((bar_to_zoom(zoom_to_bar(3.0, range), range) - 3.0).abs() < 1e-3);
        assert_eq!(zoom_to_bar(1.0, (1.0, 1.0)), 0.0);
        assert_eq!(tap_to_sensor((0.25, 0.25), 180, false), (0.75, 0.75));
        assert_eq!(tap_to_sensor((0.25, 0.25), 0, true), (0.75, 0.25));
        assert_eq!(
            focus_rect((0.0, 0.0), [0, 0, 4000, 3000], 1.0),
            [0, 0, 240, 240]
        );
        assert_eq!(
            focus_rect((0.5, 0.5), [0, 0, 4000, 3000], 2.0),
            [1880, 1380, 2120, 1620]
        );
    }
}
