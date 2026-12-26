//! Linux: ffmpeg decodes and feeds a v4l2loopback camera.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui::{Align2, Rect, vec2};
use phonecam_core::nv12::Picture;
use phonecam_core::protocol::{CODEC_HEVC, Config};

use crate::adb::Adb;
use crate::lang::t;
use crate::server::{Phone, Preview, Shared, lock};
use crate::widgets::{Canvas, FAINT, GREEN, MUTED, RED, TEXT, YELLOW};

pub const CAMERAS: usize = 1;
/// There is one camera and one ffmpeg: a new phone takes the place of the old one.
pub const ONE_PHONE: bool = true;

/// Fixed picture sizes of the camera; programs do not like one that changes.
const SIZES: [(u32, u32); 4] = [(1920, 1080), (1280, 720), (3840, 2160), (2560, 1440)];
const PREVIEW: [usize; 2] = [480, 270];
/// How long to wait before starting an ffmpeg again that ended by itself.
const RETRY: Duration = Duration::from_secs(3);

/// Loads v4l2loopback as a camera called "PhoneCam", now and at every boot.
const SETUP: &str = "modprobe -r v4l2loopback 2>/dev/null; \
    modprobe v4l2loopback devices=1 video_nr=42 card_label=PhoneCam exclusive_caps=1 \
    && echo 'options v4l2loopback devices=1 video_nr=42 card_label=PhoneCam exclusive_caps=1' > /etc/modprobe.d/phonecam.conf \
    && echo v4l2loopback > /etc/modules-load.d/phonecam.conf \
    && { udevadm settle --timeout=10 || true; }"; // the camera gets its access rights

pub fn prepare(args: &[String]) -> Result<((), Option<String>), ExitCode> {
    if !args.iter().any(|a| a == "--setup") {
        return Ok(((), None));
    }
    if Command::new("sudo")
        .args(["sh", "-c", SETUP])
        .status()
        .is_ok_and(|s| s.success())
    {
        println!(
            "{}",
            t(
                "Kész a PhoneCam virtuális kamera: /dev/video42",
                "The PhoneCam virtual camera is ready: /dev/video42"
            )
        );
        return Err(ExitCode::SUCCESS);
    }
    eprintln!(
        "{}",
        t(
            "Nem sikerült. Előbb telepítsd ezeket, például:",
            "Failed. Install these first, for example:"
        )
    );
    eprintln!("  sudo apt install v4l2loopback-dkms ffmpeg");
    eprintln!("  sudo dnf install v4l2loopback ffmpeg");
    eprintln!("  sudo pacman -S v4l2loopback-dkms ffmpeg");
    Err(ExitCode::FAILURE)
}

pub fn show_error(text: &str) {
    eprintln!("PhoneCam: {text}");
}

pub fn computer_name() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    if name.trim().is_empty() {
        "Linux PC".to_owned()
    } else {
        name.trim().to_owned()
    }
}

/// ffmpeg decodes both H.264 and H.265.
pub fn codecs() -> u8 {
    3
}

pub fn adb() -> Option<Adb> {
    Some(Adb("adb".into()))
}

/// Nothing else holds the port here.
pub fn free_port() {}

/// What an ffmpeg process does; a change means a new process.
#[derive(Clone, PartialEq)]
struct Job {
    output: String,
    size: (u32, u32),
    /// `None` shows a dark picture, so that programs keep seeing the camera.
    stream: Option<Stream>,
}

#[derive(Clone, PartialEq)]
struct Stream {
    codec: u8,
    flips: (bool, bool),
    preview: bool,
}

impl Job {
    fn arguments(&self, passthrough: &str) -> Vec<String> {
        let (width, height) = self.size;
        let mut args: Vec<String> =
            "-hide_banner -loglevel error -y -probesize 32 -analyzeduration 0"
                .split(' ')
                .map(str::to_owned)
                .collect();
        let mut add = |text: &str| args.extend(text.split(' ').map(str::to_owned));
        if let Some(stream) = &self.stream {
            let format = if stream.codec == CODEC_HEVC {
                "hevc"
            } else {
                "h264"
            };
            add(&format!(
                "-fflags nobuffer -flags low_delay -f {format} -i pipe:0 -filter_complex"
            ));
            let mut filter = format!(
                "[0:v]scale={width}:{height}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
                 pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
            );
            filter += if stream.flips.0 { ",hflip" } else { "" };
            filter += if stream.flips.1 { ",vflip" } else { "" };
            filter += ",format=yuv420p";
            if stream.preview {
                let [w, h] = PREVIEW;
                filter += &format!(",split=2[o][p0];[p0]fps=10,scale={w}:{h},format=rgba[p]");
            } else {
                filter += "[o]";
            }
            add(&filter);
            add(&format!("-map [o] {passthrough} passthrough"));
        } else {
            add("-f rawvideo -pix_fmt yuv420p -video_size 16x16 -framerate 5 -i pipe:0 -vf");
            add(&format!("scale={width}:{height},format=yuv420p"));
        }
        add(if self.output.starts_with("/dev/") {
            "-f v4l2"
        } else {
            "-f rawvideo"
        });
        args.push(self.output.clone());
        if self.stream.as_ref().is_some_and(|s| s.preview) {
            args.extend("-map [p] -f rawvideo pipe:1".split(' ').map(str::to_owned));
        }
        args
    }
}

struct Running {
    job: Job,
    child: Child,
    /// `None` when a thread feeds the dark picture.
    stdin: Option<ChildStdin>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Fails only when it has ended already.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Sink {
    running: Option<Running>,
    started: Option<Instant>,
}

/// The virtual camera.
pub struct Outputs {
    ffmpeg: String,
    /// `--output`: a device or, for tests, a file.
    fixed: Option<String>,
    device: Mutex<Option<String>>,
    size: AtomicUsize,
    /// The connected phone keeps this locked.
    sink: Mutex<Sink>,
    /// The option before "passthrough": `-fps_mode`, or `-vsync` before ffmpeg 5.1.
    passthrough: OnceLock<&'static str>,
    /// The last thing that went wrong with ffmpeg.
    error: Arc<Mutex<String>>,
}

impl Outputs {
    pub fn new(args: &[String]) -> Self {
        let value = |name| args.iter().skip_while(|a| *a != name).nth(1).cloned();
        let fixed = value("--output");
        Self {
            ffmpeg: value("--ffmpeg")
                .or_else(|| std::env::var("PHONECAM_FFMPEG").ok())
                .unwrap_or_else(|| "ffmpeg".to_owned()),
            device: Mutex::new(fixed.clone().or_else(find_device)),
            fixed,
            size: AtomicUsize::new(0),
            sink: Mutex::default(),
            passthrough: OnceLock::new(),
            error: Arc::default(),
        }
    }

    /// Looks for the camera, and shows the dark picture while there is no phone.
    pub fn tick(&self, _connected: impl Fn(usize) -> bool) {
        if self.fixed.is_none() {
            *lock(&self.device) = find_device();
        }
        let mut sink = match self.sink.try_lock() {
            Ok(sink) => sink,
            Err(TryLockError::Poisoned(sink)) => sink.into_inner(),
            Err(TryLockError::WouldBlock) => return, // a phone uses it
        };
        let job = self.job(None);
        let same = sink.running.as_ref().map(|r| &r.job) == job.as_ref();
        let alive = sink
            .running
            .as_mut()
            .is_some_and(|r| matches!(r.child.try_wait(), Ok(None)));
        if same && (alive || job.is_none())
            || !alive && sink.started.is_some_and(|at| at.elapsed() < RETRY)
        {
            return;
        }
        // Its error text is kept for the window.
        let _ = self.start(&mut sink, job, None);
    }

    /// Programs read the camera from ffmpeg, not from here.
    pub fn client(&self, _camera: usize) -> Option<(u32, u32)> {
        None
    }

    pub fn publish(
        &self,
        _camera: usize,
        _picture: &Picture,
        _fps: u32,
        _flip_h: bool,
        _flip_v: bool,
    ) {
    }

    pub fn stop(&self) {
        // A phone that was just disconnected lets go of it soon. If not, ffmpeg
        // ends by itself when its input closes with this program.
        for _ in 0..20 {
            if let Ok(mut sink) = self.sink.try_lock() {
                sink.running = None;
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn job(&self, stream: Option<Stream>) -> Option<Job> {
        let output = lock(&self.device).clone()?;
        Some(Job {
            output,
            size: SIZES[self.size.load(Relaxed)],
            stream,
        })
    }

    /// Replaces the running ffmpeg.
    fn start(
        &self,
        sink: &mut Sink,
        job: Option<Job>,
        preview: Option<Arc<Preview>>,
    ) -> Result<(), String> {
        sink.running = None; // first, as the device takes one writer
        sink.started = Some(Instant::now());
        lock(&self.error).clear();
        let Some(job) = job else { return Ok(()) };
        self.launch(job, preview)
            .map(|running| sink.running = Some(running))
            .map_err(|e| {
                let error = if e.kind() == io::ErrorKind::NotFound {
                    t(
                        "Nincs ffmpeg, telepítsd: sudo apt install ffmpeg",
                        "ffmpeg is missing, install it: sudo apt install ffmpeg",
                    )
                    .to_owned()
                } else {
                    format!("{}: {e}", t("Az ffmpeg nem indul", "ffmpeg does not start"))
                };
                lock(&self.error).clone_from(&error);
                error
            })
    }

    fn launch(&self, job: Job, preview: Option<Arc<Preview>>) -> io::Result<Running> {
        let passthrough = match self.passthrough.get() {
            Some(option) => option,
            None => {
                let version = Command::new(&self.ffmpeg)
                    .arg("-version")
                    .stdin(Stdio::null())
                    .output()?;
                self.passthrough
                    .get_or_init(|| passthrough_option(&String::from_utf8_lossy(&version.stdout)))
            }
        };
        let mut child = Command::new(&self.ffmpeg)
            .args(job.arguments(passthrough))
            .stdin(Stdio::piped())
            .stdout(if preview.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(messages) = child.stderr.take() {
            let error = self.error.clone();
            thread::spawn(move || {
                for line in BufReader::new(messages).split(b'\n').map_while(Result::ok) {
                    let line = String::from_utf8_lossy(&line);
                    if !line.trim().is_empty() {
                        *lock(&error) = format!("ffmpeg: {}", line.trim());
                    }
                }
            });
        }
        if let (Some(mut images), Some(preview)) = (child.stdout.take(), preview) {
            thread::spawn(move || {
                let mut image = vec![0; PREVIEW[0] * PREVIEW[1] * 4];
                while images.read_exact(&mut image).is_ok() {
                    preview.set(image.clone(), PREVIEW);
                }
            });
        }
        let mut stdin = child.stdin.take();
        if job.stream.is_none()
            && let Some(mut input) = stdin.take()
        {
            // The window's dark grey, in the smallest picture ffmpeg is happy to scale.
            let picture = [[32; 256].as_slice(), &[130; 64], &[127; 64]].concat();
            thread::spawn(move || {
                while input.write_all(&picture).is_ok() {
                    thread::sleep(Duration::from_millis(200));
                }
            });
        }
        Ok(Running { job, child, stdin })
    }
}

fn passthrough_option(version: &str) -> &'static str {
    let number = version
        .split_once("version ")
        .map_or("", |(_, rest)| rest.trim_start_matches('n'));
    let mut parts = number
        .split(|c: char| !c.is_ascii_digit())
        .map_while(|part| part.parse::<u32>().ok());
    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) if (major, minor) < (5, 1) => "-vsync",
        _ => "-fps_mode", // also the unnumbered builds, which are new
    }
}

/// The v4l2loopback device called "PhoneCam", or any other loopback device.
fn find_device() -> Option<String> {
    let mut other = None;
    for entry in fs::read_dir("/sys/class/video4linux").ok()?.flatten() {
        let name = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
        let device = format!("/dev/{}", entry.file_name().display());
        if name.contains("PhoneCam") {
            return Some(device);
        }
        let name = name.to_lowercase();
        if name.contains("dummy") || name.contains("loopback") {
            other = Some(device);
        }
    }
    other
}

/// The stream of the connected phone.
pub struct Video<'a> {
    shared: &'a Shared,
    sink: MutexGuard<'a, Sink>,
    /// What was asked for last, whether or not it started.
    wanted: Option<Job>,
}

impl<'a> Video<'a> {
    /// Waits until the connection before this one has ended.
    pub fn new(shared: &'a Shared) -> Self {
        Self {
            shared,
            sink: lock(&shared.outputs.sink),
            wanted: None,
        }
    }

    fn job(&self, config: &Config) -> Option<Job> {
        self.shared.outputs.job(Some(Stream {
            codec: config.codec,
            flips: self.shared.options.flips(config.rotation),
            preview: self.shared.options.preview.load(Relaxed),
        }))
    }

    pub fn configure(&mut self, config: &Config) -> Result<(), String> {
        self.wanted = self.job(config);
        let preview = self
            .shared
            .options
            .preview
            .load(Relaxed)
            .then(|| self.shared.preview.clone());
        self.shared
            .outputs
            .start(&mut self.sink, self.wanted.clone(), preview)
    }

    /// ffmpeg turns the picture and knows its size, so a change needs a new one.
    pub fn outdated(&self, config: &Config) -> bool {
        self.wanted != self.job(config)
    }

    pub fn ready(&self) -> bool {
        self.sink.running.is_some()
    }

    pub fn hardware(&self) -> bool {
        false
    }

    pub fn push(
        &mut self,
        _key: bool,
        _pts_us: i64,
        data: &[u8],
        _show: &mut dyn FnMut(&Picture, i64),
    ) -> Result<(), String> {
        let Some(input) = self.sink.running.as_mut().and_then(|r| r.stdin.as_mut()) else {
            return Ok(());
        };
        input.write_all(data).map_err(|e| {
            let said = lock(&self.shared.outputs.error).clone();
            if said.is_empty() {
                format!("ffmpeg: {e}")
            } else {
                said
            }
        })
    }
}

/// `~/.config/phonecam`, one `name=value` per line.
fn settings_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    Some(
        config
            .or_else(|| Some(std::env::home_dir()?.join(".config")))?
            .join("phonecam"),
    )
}

pub fn load_text(name: &str) -> Option<String> {
    let text = fs::read_to_string(settings_file()?).ok()?;
    text.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_owned())
}

pub fn save_text(name: &str, value: &str) {
    let Some(file) = settings_file() else { return };
    let old = fs::read_to_string(&file).unwrap_or_default();
    let others = old
        .lines()
        .filter(|line| line.split_once('=').is_some_and(|(key, _)| key != name));
    let text: String = others
        .map(|line| format!("{line}\n"))
        .chain([format!("{name}={value}\n")])
        .collect();
    // A setting that cannot be saved is back at its old value next time.
    let _ = file.parent().map(fs::create_dir_all);
    let _ = fs::write(&file, text);
}

pub fn load_flag(name: &str) -> Option<bool> {
    load_text(name).map(|value| value == "1")
}

pub fn save_flag(name: &str, value: bool) {
    save_text(name, if value { "1" } else { "0" });
}

pub fn hungarian_system() -> bool {
    let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(set)
        .is_some_and(|value| value.starts_with("hu"))
}

/// The part of the window about the virtual camera.
pub struct CameraCard {
    size: usize,
    /// The setup that waits for the password; true if it worked.
    setup: Option<JoinHandle<bool>>,
    setup_failed: bool,
}

impl CameraCard {
    pub fn new() -> Self {
        let size = load_text("Output")
            .and_then(|text| text.parse().ok())
            .filter(|&i| i < SIZES.len())
            .unwrap_or(0);
        Self {
            size,
            setup: None,
            setup_failed: false,
        }
    }

    pub fn connected(&self, shared: &Shared) {
        shared.outputs.size.store(self.size, Relaxed);
    }

    pub fn show(
        &mut self,
        c: &mut Canvas,
        card: Rect,
        shared: Option<&Shared>,
        _phones: &[Phone],
        error: Option<&str>,
    ) {
        const LEFT: Align2 = Align2::LEFT_CENTER;
        if let Some(setup) = self.setup.take_if(|thread| thread.is_finished()) {
            self.setup_failed = !setup.join().unwrap_or(false);
        }
        c.card(card, t("Virtuális kamera", "Virtual camera"));
        let line =
            |y: f32| Rect::from_min_size(card.min + vec2(16.0, y), vec2(card.width() - 32.0, 28.0));

        c.text(line(48.0), LEFT, t("Kimenet", "Output"), 13.0, TEXT);
        let choices = SIZES
            .iter()
            .enumerate()
            .map(|(i, (w, h))| (i, format!("{w}×{h}")))
            .collect();
        let place = Rect::from_min_size(card.min + vec2(132.0, 48.0), vec2(200.0, 28.0));
        if let Some(size) = c.choose("output", place, choices, &self.size, true) {
            self.size = size;
            save_text("Output", &size.to_string());
            if let Some(shared) = shared {
                self.connected(shared);
            }
        }

        // Without a server only the window's own error matters.
        let Some(outputs) = shared.map(|s| &s.outputs) else {
            return;
        };
        let device = lock(&outputs.device).clone();
        c.dot(
            card.min + vec2(22.0, 102.0),
            if device.is_some() { GREEN } else { FAINT },
        );
        let text = Rect::from_min_max(line(88.0).min + vec2(18.0, 0.0), line(88.0).max);
        if let Some(device) = &device {
            let hint = t(
                "válaszd a „PhoneCam” kamerát a programokban",
                "pick the “PhoneCam” camera in your programs",
            );
            c.text(text, LEFT, &format!("{device}: {hint}"), 13.0, MUTED);
        } else {
            let missing = t(
                "Nincs virtuális kamera (v4l2loopback kell hozzá)",
                "There is no virtual camera (it needs v4l2loopback)",
            );
            c.text(text, LEFT, missing, 13.0, YELLOW);
            let place = Rect::from_min_size(card.min + vec2(16.0, 124.0), vec2(330.0, 32.0));
            let label = t(
                "Virtuális kamera beállítása (rendszergazda)",
                "Set up the virtual camera (admin)",
            );
            if c.button(place, label, self.setup.is_none()) {
                self.setup_failed = false;
                // The password prompt waits for the user, the window must not.
                self.setup = Some(thread::spawn(|| {
                    Command::new("pkexec")
                        .args(["sh", "-c", SETUP])
                        .status()
                        .is_ok_and(|s| s.success())
                }));
            }
        }

        let said = lock(&outputs.error).clone();
        let failed = t(
            "Nem sikerült. Előbb telepítsd: sudo apt install v4l2loopback-dkms ffmpeg",
            "It failed. Install these first: sudo apt install v4l2loopback-dkms ffmpeg",
        );
        let error = match error {
            _ if self.setup_failed && device.is_none() => failed,
            Some(error) => error,
            None => &said,
        };
        c.text(line(card.height() - 34.0), LEFT, error, 12.0, RED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_ffmpeg_gets_the_old_option() {
        assert_eq!(
            passthrough_option("ffmpeg version 4.4.2-0ubuntu0.22.04.1 Copyright"),
            "-vsync"
        );
        assert_eq!(passthrough_option("ffmpeg version 5.0 Copyright"), "-vsync");
        assert_eq!(
            passthrough_option("ffmpeg version n5.1.2 Copyright"),
            "-fps_mode"
        );
        assert_eq!(
            passthrough_option("ffmpeg version 7.1 Copyright"),
            "-fps_mode"
        );
        assert_eq!(
            passthrough_option("ffmpeg version N-109542-g3ab Copyright"),
            "-fps_mode"
        );
    }
}
