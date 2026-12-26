//! Windows: Media Foundation decodes, the virtual camera DLL shows the picture.

mod cameras;
mod decoder;
#[cfg(test)]
mod end_to_end;
mod install;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ::windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use phonecam_core::nv12::Picture;
use phonecam_core::protocol::Config;
use phonecam_shm::Channel;

pub use self::cameras::CameraCard;
use self::decoder::Decoder;
pub use self::decoder::codecs;
use crate::adb::Adb;
use crate::lang;
use crate::server::{Shared, lock};

pub const CAMERAS: usize = phonecam_shm::MAX_CAMERAS;
/// Every phone has its own decoder here.
pub const ONE_PHONE: bool = false;

/// What has to happen before the window: the setup, and only one PhoneCam at a
/// time. Gives the running mark and a problem to show, or the exit code.
pub fn prepare(args: &[String]) -> Result<(install::Instance, Option<String>), ExitCode> {
    let exit = |code: i32| Err(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    if let Some("--install" | "--uninstall" | "--cameras") = args.first().map(String::as_str) {
        // These run as administrator: no DLL from the folder of the download.
        // SAFETY: no preconditions.
        if unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_err() {
            return exit(1);
        }
    }
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--install"] => return exit(install::install()),
        ["--uninstall"] => return exit(install::uninstall()),
        ["--cameras", count] => return exit(count.parse().map_or(1, install::set_camera_count)),
        _ => {}
    }
    let mut setup_failed = false;
    if !args.iter().any(|a| a == "--no-setup") {
        match install::start() {
            install::Start::Exit => return Err(ExitCode::SUCCESS),
            install::Start::Run {
                setup_failed: failed,
            } => setup_failed = failed,
        }
    }
    let Some(instance) = install::Instance::claim() else {
        return Err(ExitCode::SUCCESS);
    };
    let notice = lang::t(
        "A telepítéshez egyszer rendszergazdai jóváhagyás kell. Indítsd újra a PhoneCam-et, és kattints az Igen-re.",
        "The setup needs administrator approval once. Restart PhoneCam and click Yes.",
    );
    Ok((instance, setup_failed.then(|| notice.to_owned())))
}

pub fn show_error(text: &str) {
    let text = ::windows::core::HSTRING::from(text);
    // SAFETY: both strings live through the call.
    unsafe {
        use ::windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
        MessageBoxW(None, &text, ::windows::core::w!("PhoneCam"), MB_ICONERROR);
    }
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".to_owned())
}

#[derive(Default)]
struct Slot {
    channel: Option<Channel>,
    tried: Option<Instant>,
}

impl Slot {
    fn open(&mut self, camera: usize) -> Option<&Channel> {
        if self.channel.is_none()
            && self
                .tried
                .is_none_or(|at| at.elapsed() > Duration::from_millis(250))
        {
            self.tried = Some(Instant::now());
            // Without the memory the camera shows "PhoneCam is not running".
            self.channel = Channel::open(camera).ok();
        }
        self.channel.as_ref()
    }
}

/// The virtual cameras.
#[derive(Default)]
pub struct Outputs {
    slots: [Mutex<Slot>; CAMERAS],
}

impl Outputs {
    pub fn new(_args: &[String]) -> Self {
        Self::default()
    }

    /// Tells the cameras that the program runs and whether they have a phone.
    pub fn tick(&self, connected: impl Fn(usize) -> bool) {
        for (camera, slot) in self.slots.iter().enumerate() {
            let connected = connected(camera);
            if let Some(channel) = lock(slot).open(camera) {
                channel.heartbeat(connected, lang::english());
            }
        }
    }

    /// The picture size a program reads from the camera right now, if any does.
    pub fn client(&self, camera: usize) -> Option<(u32, u32)> {
        lock(&self.slots[camera]).open(camera)?.client()
    }

    pub fn publish(&self, camera: usize, picture: &Picture, fps: u32, flip_h: bool, flip_v: bool) {
        if let Some(channel) = lock(&self.slots[camera]).open(camera) {
            channel.publish(picture, fps, flip_h, flip_v);
        }
    }

    pub fn stop(&self) {}
}

/// The decoder of one connected phone.
pub struct Video {
    decoder: Option<Decoder>,
}

impl Video {
    pub fn new(_shared: &Shared) -> Self {
        Self { decoder: None }
    }

    pub fn configure(&mut self, config: &Config) -> Result<(), String> {
        self.decoder = None;
        self.decoder = Some(Decoder::new(config)?);
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.decoder.is_some()
    }

    pub fn hardware(&self) -> bool {
        self.decoder.as_ref().is_some_and(Decoder::hardware)
    }

    /// Mirroring and rotation happen when a picture is copied, so the decoder
    /// never has to start again for them.
    pub fn outdated(&self, _config: &Config) -> bool {
        false
    }

    pub fn push(
        &mut self,
        key: bool,
        pts_us: i64,
        data: &[u8],
        show: &mut dyn FnMut(&Picture, i64),
    ) -> Result<(), String> {
        let Some(decoder) = &mut self.decoder else {
            return Ok(());
        };
        decoder.decode(key, pts_us, data, show).map_err(|e| {
            let text = lang::t("utolsó dekódolási hiba", "last decoding error");
            format!("{text}: 0x{:08X}", e.code().0)
        })
    }
}

/// `%LOCALAPPDATA%\PhoneCam`
fn data_dir() -> Option<PathBuf> {
    Some(Path::new(&std::env::var_os("LOCALAPPDATA")?).join("PhoneCam"))
}

/// Unpacks the adb that comes with the program.
pub fn adb() -> Option<Adb> {
    let dir = data_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    for (name, bytes) in [
        (
            "adb.exe",
            include_bytes!(concat!(env!("OUT_DIR"), "/adb.exe")).as_slice(),
        ),
        (
            "AdbWinApi.dll",
            include_bytes!(concat!(env!("OUT_DIR"), "/AdbWinApi.dll")),
        ),
        (
            "AdbWinUsbApi.dll",
            include_bytes!(concat!(env!("OUT_DIR"), "/AdbWinUsbApi.dll")),
        ),
    ] {
        let path = dir.join(name);
        // A running adb of an older PhoneCam blocks the write; it works as well.
        if std::fs::read(&path).ok().as_deref() != Some(bytes)
            && std::fs::write(&path, bytes).is_err()
            && !path.exists()
        {
            return None;
        }
    }
    Some(Adb(dir.join("adb.exe")))
}

/// PhoneCam 1.x let its adb background process inherit the listening socket, so
/// the port stayed taken after the program was closed. Stopping that adb frees
/// it; adb starts again by itself.
pub fn free_port() {
    if let Some(adb) = adb() {
        let _ = adb.run(&["kill-server"]);
    }
}

/// Where the settings of this user are; the same place as in PhoneCam 1.x.
const SETTINGS: &str = r"SOFTWARE\PhoneCam";

pub fn load_flag(name: &str) -> Option<bool> {
    Some(
        windows_registry::CURRENT_USER
            .open(SETTINGS)
            .ok()?
            .get_u32(name)
            .ok()?
            != 0,
    )
}

pub fn save_flag(name: &str, value: bool) {
    // A setting that cannot be saved is back at its old value next time.
    let _ = windows_registry::CURRENT_USER
        .create(SETTINGS)
        .and_then(|key| key.set_u32(name, value.into()));
}

pub fn load_text(name: &str) -> Option<String> {
    windows_registry::CURRENT_USER
        .open(SETTINGS)
        .ok()?
        .get_string(name)
        .ok()
}

pub fn save_text(name: &str, value: &str) {
    let _ = windows_registry::CURRENT_USER
        .create(SETTINGS)
        .and_then(|key| key.set_string(name, value));
}

pub fn hungarian_system() -> bool {
    const LANG_HUNGARIAN: u16 = 0x0E;
    // SAFETY: no preconditions. The low 10 bits are the language.
    let language = unsafe { ::windows::Win32::Globalization::GetUserDefaultUILanguage() };
    language & 0x3FF == LANG_HUNGARIAN
}
