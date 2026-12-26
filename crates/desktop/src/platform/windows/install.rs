//! Copies PhoneCam to Program Files, puts it in the Start menu and registers
//! the virtual cameras. All of it needs one administrator prompt.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs, io};

use phonecam_shm::{DEFAULT_CAMERAS, MAX_CAMERAS, camera_name, clsid};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::{
    FILE_SHARE_READ, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    IPersistFile,
};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, Interface, PWSTR, w};
use windows_registry::LOCAL_MACHINE;

const DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/PhoneCamVCam.dll"));
const DLL_NAME: &str = "PhoneCamVCam.dll";
const EXE_NAME: &str = "PhoneCam.exe";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Goes up when the setup steps below change.
const SETUP_VERSION: u32 = 4;
const APP_KEY: &str = r"SOFTWARE\PhoneCam";
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PhoneCam";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What the first steps of the program decided.
pub enum Start {
    /// The installed copy runs instead of this one.
    Exit,
    Run {
        setup_failed: bool,
    },
}

/// Installs or updates PhoneCam if this file is not the installed one.
pub fn start() -> Start {
    let (Ok(here), Some(installed)) = (env::current_exe(), installed_exe()) else {
        return Start::Run { setup_failed: true };
    };
    let is_installed = same_path(&here, &installed);
    // An old download must not replace a newer PhoneCam.
    let newer_installed =
        !is_installed && installed.exists() && installed_version() > version(VERSION);
    if !newer_installed && needed(&here, &installed) {
        if !is_installed {
            close_running();
        }
        if elevated("--install") != Some(0) {
            return Start::Run { setup_failed: true };
        }
    }
    if is_installed {
        return Start::Run {
            setup_failed: false,
        };
    }
    match Command::new(&installed)
        .args(env::args_os().skip(1))
        .spawn()
    {
        Ok(_) => Start::Exit,
        Err(_) => Start::Run { setup_failed: true },
    }
}

fn needed(here: &Path, installed: &Path) -> bool {
    let dll = installed.with_file_name(DLL_NAME);
    let registered = |camera| {
        let server = LOCAL_MACHINE
            .open(server_key(camera))
            .and_then(|key| key.get_string(""));
        server.is_ok_and(|path| same_path(Path::new(&path), &dll))
    };
    !(0..MAX_CAMERAS).all(registered)
        || app_u32("SetupVersion") != Some(SETUP_VERSION)
        || !same_content(&dll, DLL)
        || !(same_path(here, installed)
            || fs::read(here).is_ok_and(|exe| same_content(installed, &exe)))
}

/// `--install`, run as administrator. Returns the exit code.
pub fn install() -> i32 {
    match try_install() {
        Ok(()) => 0,
        Err(e) => {
            // The parent shows that the setup failed; the reason is for support.
            eprintln!("PhoneCam setup: {e}");
            1
        }
    }
}

fn try_install() -> Result<(), Box<dyn std::error::Error>> {
    let exe = installed_exe().ok_or("no Program Files folder")?;
    let dll = exe.with_file_name(DLL_NAME);
    fs::create_dir_all(exe.parent().ok_or("no install folder")?)?;
    let here = env::current_exe()?;
    if !same_path(&here, &exe) {
        replace(&exe, &fs::read(here)?)?;
    }
    if replace(&dll, DLL)? {
        // Windows' camera service still has the old one loaded; it starts again
        // when a camera is used.
        run_system("sc.exe", "stop FrameServer");
    }

    for camera in 0..MAX_CAMERAS {
        LOCAL_MACHINE
            .create(class_key(camera))?
            .set_string("", camera_name(camera))?;
        let server = LOCAL_MACHINE.create(server_key(camera))?;
        server.set_string("", dll.to_string_lossy())?;
        server.set_string("ThreadingModel", "Both")?;
    }
    set_up_cameras(camera_count());

    run_system(
        "netsh.exe",
        r#"advfirewall firewall delete rule name="PhoneCam""#,
    );
    let rule = format!(
        r#"advfirewall firewall add rule name="PhoneCam" dir=in action=allow program="{}" enable=yes profile=any"#,
        exe.display()
    );
    run_system("netsh.exe", &rule);

    create_shortcut(&exe)?;
    let entry = LOCAL_MACHINE.create(UNINSTALL_KEY)?;
    entry.set_string("DisplayName", "PhoneCam")?;
    entry.set_string("DisplayVersion", VERSION)?;
    entry.set_string("DisplayIcon", exe.to_string_lossy())?;
    entry.set_string("InstallLocation", exe.with_file_name("").to_string_lossy())?;
    entry.set_string(
        "UninstallString",
        format!("\"{}\" --uninstall", exe.display()),
    )?;
    entry.set_u32("NoModify", 1)?;
    entry.set_u32("NoRepair", 1)?;

    let app = LOCAL_MACHINE.create(APP_KEY)?;
    app.set_string("AppPath", exe.to_string_lossy())?;
    app.set_string("AppVersion", VERSION)?;
    // Last: it says that everything above is done.
    app.set_u32("SetupVersion", SETUP_VERSION)?;
    Ok(())
}

/// `--uninstall`: removes everything the setup made.
pub fn uninstall() -> i32 {
    // SAFETY: no preconditions.
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        close_running();
        return elevated("--uninstall").map_or(1, |code| code as i32);
    }
    // Everything here may be missing already.
    set_up_cameras(0);
    for camera in 0..MAX_CAMERAS {
        let _ = LOCAL_MACHINE.remove_tree(class_key(camera));
    }
    let _ = LOCAL_MACHINE.remove_tree(APP_KEY);
    let _ = LOCAL_MACHINE.remove_tree(UNINSTALL_KEY);
    run_system(
        "netsh.exe",
        r#"advfirewall firewall delete rule name="PhoneCam""#,
    );
    if let Some(shortcut) = shortcut() {
        let _ = fs::remove_file(shortcut);
    }
    // It may still have the DLL loaded.
    run_system("sc.exe", "stop FrameServer");
    if let Some(exe) = installed_exe() {
        let dir = exe.with_file_name("");
        for file in [exe.with_file_name(DLL_NAME), exe] {
            if file.exists() && fs::remove_file(&file).is_err() {
                let _ = move_aside(&file);
            }
        }
        if fs::remove_dir(&dir).is_err() {
            delete_at_reboot(&dir);
        }
    }
    0
}

/// `--cameras N`, run as administrator.
pub fn set_camera_count(count: usize) -> i32 {
    let count = count.clamp(1, MAX_CAMERAS);
    if LOCAL_MACHINE
        .create(APP_KEY)
        .and_then(|key| key.set_u32("CameraCount", count as u32))
        .is_err()
    {
        return 5;
    }
    set_up_cameras(count);
    0
}

/// How many cameras the user asked for.
pub fn camera_count() -> usize {
    app_u32("CameraCount")
        .filter(|&n| n > 0)
        .map_or(DEFAULT_CAMERAS, |n| (n as usize).min(MAX_CAMERAS))
}

/// Starts this program as administrator and waits for its exit code.
/// `None` if the user said no.
pub fn elevated(args: &str) -> Option<u32> {
    let exe = env::current_exe().ok()?;
    // A download is held until the setup ends: nobody can swap the file between
    // the user's yes and the copy to Program Files. The installed one is safe
    // there, and the uninstall has to be able to move it.
    let _unchanged = if installed_exe().is_some_and(|installed| same_path(&exe, &installed)) {
        None
    } else {
        let mut options = fs::OpenOptions::new();
        options.read(true).share_mode(FILE_SHARE_READ.0);
        Some(options.open(&exe).ok()?)
    };
    let exe = HSTRING::from(exe.as_path());
    let args = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(exe.as_ptr()),
        lpParameters: windows::core::PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive the call; the process handle is ours to close.
    unsafe {
        ShellExecuteExW(&mut info).ok()?;
        if info.hProcess.is_invalid() {
            return None;
        }
        let mut code = 1;
        WaitForSingleObject(info.hProcess, INFINITE);
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Some(code)
    }
}

/// The cameras stay when the program closes and across reboots, so OBS and the
/// like always find them. The first `count` are started, the others removed.
fn set_up_cameras(count: usize) {
    // SAFETY: plain COM calls; the strings outlive them.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
            return;
        }
        for camera in 0..MAX_CAMERAS {
            let created = MFCreateVirtualCamera(
                MFVirtualCameraType_SoftwareCameraSource,
                MFVirtualCameraLifetime_System,
                MFVirtualCameraAccess_AllUsers,
                &HSTRING::from(camera_name(camera)),
                &HSTRING::from(braces(&clsid(camera))),
                None,
            );
            // Start fails for a camera that exists and Remove for one that does
            // not; the window shows what Windows really lists.
            if let Ok(created) = created {
                let _ = if camera < count {
                    created.Start(None)
                } else {
                    created.Remove()
                };
                let _ = created.Shutdown();
            }
        }
        let _ = MFShutdown();
    }
}

/// How many of the virtual cameras Windows lists.
pub fn cameras_found() -> usize {
    // SAFETY: MFEnumDeviceSources returns a list of `count` entries that is ours
    // to free; each entry is taken out once.
    let devices: Vec<IMFActivate> = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        let mut attributes = None;
        let Ok(()) = MFCreateAttributes(&mut attributes, 1) else {
            return 0;
        };
        let Some(attributes) = attributes else {
            return 0;
        };
        let _ = attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        );
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        if MFEnumDeviceSources(&attributes, &mut list, &mut count).is_err() {
            return 0;
        }
        let devices = (0..count as usize)
            .filter_map(|i| list.add(i).read())
            .collect();
        CoTaskMemFree(Some(list.cast()));
        devices
    };
    let names: Vec<String> = devices.iter().filter_map(friendly_name).collect();
    // Windows adds " (Windows Virtual Camera)", in its own language.
    let listed = |name: String| {
        names
            .iter()
            .any(|n| *n == name || n.starts_with(&format!("{name} (")))
    };
    (0..MAX_CAMERAS)
        .filter(|&camera| listed(camera_name(camera)))
        .count()
}

fn friendly_name(device: &IMFActivate) -> Option<String> {
    let mut name = PWSTR::null();
    // SAFETY: the string is ours to free after it was copied.
    unsafe {
        device
            .GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut name, &mut 0)
            .ok()?;
        let text = name.to_string().ok();
        CoTaskMemFree(Some(name.0.cast()));
        text
    }
}

fn create_shortcut(exe: &Path) -> windows::core::Result<()> {
    let Some(path) = shortcut() else {
        return Err(windows::Win32::Foundation::E_FAIL.into());
    };
    // SAFETY: plain COM calls; the strings outlive them.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe))?;
        link.SetWorkingDirectory(&HSTRING::from(exe.with_file_name("").as_path()))?;
        link.SetDescription(w!("PhoneCam"))?;
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(path.as_path()), true)
    }
}

/// Start menu of every user: the search finds it by "pho" or "phone".
fn shortcut() -> Option<PathBuf> {
    Some(known_folder(&FOLDERID_CommonPrograms)?.join("PhoneCam.lnk"))
}

fn installed_exe() -> Option<PathBuf> {
    Some(
        known_folder(&FOLDERID_ProgramFiles)?
            .join("PhoneCam")
            .join(EXE_NAME),
    )
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: the string is ours to free after it was copied.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let text = path.to_string().ok();
        CoTaskMemFree(Some(path.0.cast()));
        text.map(PathBuf::from)
    }
}

/// Writes `content` unless the file already has it; true if it was written.
fn replace(path: &Path, content: &[u8]) -> io::Result<bool> {
    if same_content(path, content) {
        return Ok(false);
    }
    if fs::write(path, content).is_err() {
        move_aside(path)?;
        fs::write(path, content)?;
    }
    Ok(true)
}

/// For a file in use, which Windows still lets be renamed. The next start of the
/// computer deletes it, under a name that a later setup does not use.
fn move_aside(path: &Path) -> io::Result<()> {
    let millis = std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |now| now.as_millis());
    let mut old = path.as_os_str().to_owned();
    old.push(format!(".{millis}.old"));
    fs::rename(path, &old)?;
    delete_at_reboot(Path::new(&old));
    Ok(())
}

fn delete_at_reboot(path: &Path) {
    // SAFETY: the string outlives the call.
    let _ = unsafe { MoveFileExW(&HSTRING::from(path), None, MOVEFILE_DELAY_UNTIL_REBOOT) };
}

fn run_system(program: &str, args: &str) {
    let Some(system) = known_folder(&FOLDERID_System) else {
        return;
    };
    // Neither is needed for the program to start: without the firewall rule
    // Windows asks the user.
    let _ = Command::new(system.join(program))
        .raw_arg(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// Asks a running PhoneCam to close, and waits for it.
fn close_running() {
    for window in windows_of_phonecam() {
        // SAFETY: a window that is gone by now is only an error.
        let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    let end = Instant::now() + Duration::from_secs(5);
    while Instance::running() && Instant::now() < end {
        thread::sleep(Duration::from_millis(50));
    }
}

/// Main windows of PhoneCam. The title alone would also match an Explorer window
/// that shows a folder named PhoneCam.
fn windows_of_phonecam() -> Vec<HWND> {
    let mut found = Vec::new();
    let mut last = None;
    // SAFETY: plain calls with local out pointers; the handle is closed.
    unsafe {
        while let Ok(window) = FindWindowExW(None, last, None, w!("PhoneCam")) {
            last = Some(window);
            let mut id = 0;
            GetWindowThreadProcessId(window, Some(&mut id));
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) else {
                continue;
            };
            let mut path = [0; 1024];
            let mut length = path.len() as u32;
            let named = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut length,
            );
            let _ = CloseHandle(process);
            let path = String::from_utf16_lossy(&path[..length as usize]).to_lowercase();
            // Downloads may be called "PhoneCam (1).exe".
            if named.is_ok()
                && path
                    .rsplit('\\')
                    .next()
                    .is_some_and(|name| name.starts_with("phonecam"))
            {
                found.push(window);
            }
        }
    }
    found
}

const INSTANCE: windows::core::PCWSTR = w!(r"Local\PhoneCamApp");

/// Held while PhoneCam runs, so that it runs only once.
pub struct Instance(windows::Win32::Foundation::HANDLE);

impl Instance {
    /// `None` if PhoneCam runs already; its window comes to the front.
    pub fn claim() -> Option<Self> {
        if Self::running() {
            for window in windows_of_phonecam() {
                // SAFETY: a window that is gone by now is only an error.
                unsafe {
                    let _ = ShowWindow(window, SW_RESTORE);
                    let _ = SetForegroundWindow(window);
                }
            }
            return None;
        }
        // SAFETY: the name is a constant string; the handle is closed in Drop.
        unsafe { CreateMutexW(None, true, INSTANCE) }.ok().map(Self)
    }

    fn running() -> bool {
        // SAFETY: as above; the handle is closed at once.
        unsafe {
            let Ok(mutex) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, INSTANCE) else {
                return false;
            };
            let _ = CloseHandle(mutex);
            true
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: our own handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn app_u32(name: &str) -> Option<u32> {
    LOCAL_MACHINE.open(APP_KEY).ok()?.get_u32(name).ok()
}

fn installed_version() -> [u32; 3] {
    let text = LOCAL_MACHINE
        .open(APP_KEY)
        .and_then(|key| key.get_string("AppVersion"));
    // PhoneCam 1.x did not write one.
    text.map_or([0; 3], |text| version(&text))
}

fn version(text: &str) -> [u32; 3] {
    let mut numbers = text.split('.').map(|part| part.parse().unwrap_or(0));
    std::array::from_fn(|_| numbers.next().unwrap_or(0))
}

fn class_key(camera: usize) -> String {
    format!(r"SOFTWARE\Classes\CLSID\{}", braces(&clsid(camera)))
}

fn server_key(camera: usize) -> String {
    class_key(camera) + r"\InprocServer32"
}

fn braces(id: &GUID) -> String {
    format!("{{{id:?}}}")
}

fn same_content(path: &Path, content: &[u8]) -> bool {
    fs::read(path).is_ok_and(|bytes| bytes == content)
}

fn same_path(a: &Path, b: &Path) -> bool {
    let lower = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .map(|c| {
                if c < 128 {
                    u16::from((c as u8).to_ascii_lowercase())
                } else {
                    c
                }
            })
            .collect::<Vec<_>>()
    };
    lower(a) == lower(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert!(version("2.10.0") > version("2.9.3"));
        assert!(version("2.0.0") > [0; 3]);
        assert_eq!(version("2.1"), [2, 1, 0]);
    }

    #[test]
    fn a_file_in_use_is_moved_aside() {
        let dir = env::temp_dir().join(format!("phonecam-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // A running program cannot be written, only renamed.
        let exe = dir.join("busy.exe");
        fs::copy(
            known_folder(&FOLDERID_System).unwrap().join("ping.exe"),
            &exe,
        )
        .unwrap();
        let mut busy = Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(fs::write(&exe, b"new").is_err());
        assert!(matches!(replace(&exe, b"new"), Ok(true)));
        assert!(matches!(replace(&exe, b"new"), Ok(false)));
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        busy.kill().unwrap();
        busy.wait().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
