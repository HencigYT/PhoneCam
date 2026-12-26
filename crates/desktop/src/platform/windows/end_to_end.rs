//! Fake phones -> network -> decoder -> shared memory -> camera DLL, in this
//! process: nothing is installed or registered. Needs the built DLL, the
//! `fake_phone` example and its clip:
//! `PHONECAM_TEST_LOCAL=1 PHONECAM_VCAM_DLL=.. FAKE_PHONE=.. FAKE_CLIP=..
//! cargo test -p phonecam-desktop end_to_end -- --ignored`

use std::ffi::c_void;
use std::process::{Child, Command};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ::windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaSource, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION, MFCreateAttributes,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFSTARTUP_FULL, MFStartup,
};
use ::windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, IClassFactory,
};
use ::windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use ::windows::core::{GUID, HRESULT, HSTRING, Interface, PWSTR, s};

use super::Outputs;
use crate::server::{Options, Server};

type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

struct Camera {
    source: IMFMediaSource,
    reader: IMFSourceReader,
}

// SAFETY: source readers and sources are free-threaded.
unsafe impl Sync for Camera {}

impl Camera {
    fn open(camera: usize) -> Self {
        // SAFETY: the DLL is ours, the export has this signature, and all
        // pointers are valid; on success the factory is ours to release.
        unsafe {
            let dll = LoadLibraryW(&HSTRING::from(var("PHONECAM_VCAM_DLL"))).unwrap();
            let export = GetProcAddress(dll, s!("DllGetClassObject")).unwrap();
            let get =
                std::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObject>(export);
            let mut factory = std::ptr::null_mut();
            get(
                &phonecam_shm::clsid(camera),
                &IClassFactory::IID,
                &mut factory,
            )
            .unwrap();
            let factory = IClassFactory::from_raw(factory);
            Self::activate(&factory.CreateInstance(None).unwrap())
        }
    }

    /// The installed PhoneCam camera, through the Windows camera service, the
    /// way camera programs open it.
    fn installed() -> Self {
        // SAFETY: valid out pointers; the list and its entries are ours to free.
        unsafe {
            let mut wanted = None;
            MFCreateAttributes(&mut wanted, 1).unwrap();
            let wanted = wanted.unwrap();
            wanted
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .unwrap();
            let (mut list, mut count) = (std::ptr::null_mut(), 0);
            MFEnumDeviceSources(&wanted, &mut list, &mut count).unwrap();
            let mut found = None;
            for i in 0..count as usize {
                let device = list.add(i).read().unwrap();
                let (mut name, mut length) = (PWSTR::null(), 0);
                device
                    .GetAllocatedString(
                        &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                        &mut name,
                        &mut length,
                    )
                    .unwrap();
                let text = name.to_string().unwrap();
                CoTaskMemFree(Some(name.0.cast()));
                println!("camera: {text}");
                // Windows adds its own words after the name; "PhoneCam 2" is another one.
                if text == "PhoneCam" || text.starts_with("PhoneCam (") {
                    found = Some(device);
                }
            }
            CoTaskMemFree(Some(list.cast()));
            Self::activate(&found.expect("PhoneCam is among the cameras"))
        }
    }

    fn activate(activator: &IMFActivate) -> Self {
        // SAFETY: plain COM calls.
        unsafe {
            let source: IMFMediaSource = activator.ActivateObject().unwrap();
            let reader = MFCreateSourceReaderFromMediaSource(&source, None).unwrap();
            Self { source, reader }
        }
    }

    /// How many pictures differ from the one before within 0.8 s: a phone's
    /// picture moves, the placeholder does not.
    fn changes(&self) -> usize {
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0.cast_unsigned();
        let (start, mut last, mut changes) = (Instant::now(), None, 0);
        while start.elapsed() < Duration::from_millis(800) {
            let (mut flags, mut sample) = (0, None);
            // SAFETY: valid out pointers; the buffer is only read while locked.
            let picture = unsafe {
                self.reader
                    .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .unwrap();
                let Some(sample) = sample else { continue };
                let buffer = sample.ConvertToContiguousBuffer().unwrap();
                let (mut data, mut length) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
                let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
                buffer.Unlock().unwrap();
                bytes
            };
            changes += usize::from(last.as_ref().is_some_and(|last| *last != picture));
            last = Some(picture);
        }
        changes
    }
}

/// Stopped even if the test fails.
struct Phone(Child);

impl Phone {
    fn start(server: &Server, name: &str, seconds: u32) -> Self {
        let address = format!("127.0.0.1:{}", server.shared.port());
        let clip = var("FAKE_CLIP");
        let phone = Command::new(var("FAKE_PHONE"))
            .args([&address, name, &clip, "60", &seconds.to_string()])
            .spawn()
            .unwrap();
        Self(phone)
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "needs an installed PhoneCam that is not running, the fake phone and a clip"]
fn installed_camera_shows_the_phone() {
    // SAFETY: plain startup calls of this thread and process.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
    }
    let camera = Camera::installed();
    let without = camera.changes();
    let server = Server::start(
        0,
        false,
        Options::default(),
        Outputs::default(),
        Arc::default(),
    )
    .unwrap();
    let phone = Phone::start(&server, "Fake", 60);
    thread::sleep(Duration::from_millis(2500));
    let with = camera.changes();
    drop(phone);
    drop(server);
    thread::sleep(Duration::from_millis(1800));
    let after = camera.changes();
    println!("installed camera: {without}, {with} and {after} changes");
    assert!(without <= 2 && with > 10 && after <= 2);
    // SAFETY: the source is alive.
    unsafe { camera.source.Shutdown().unwrap() };
}

#[test]
#[ignore = "needs the camera DLL, the fake phone and a clip"]
fn two_phones_feed_two_cameras() {
    assert_eq!(
        var("PHONECAM_TEST_LOCAL"),
        "1",
        "never touch the installed cameras"
    );
    // SAFETY: plain startup calls of this thread and process.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
    }
    let server = Server::start(
        0,
        false,
        Options::default(),
        Outputs::default(),
        Arc::default(),
    )
    .unwrap();
    server.shared.set_camera_phone(1, Some("Fake B".to_owned()));
    let _a = Phone::start(&server, "Fake A", 60);
    thread::sleep(Duration::from_millis(500));
    let b = Phone::start(&server, "Fake B", 60);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(server.shared.phones().len(), 2);

    let (first, second) = (Camera::open(0), Camera::open(1));
    let both = || {
        thread::scope(|scope| {
            let second = scope.spawn(|| second.changes());
            (first.changes(), second.join().unwrap())
        })
    };
    let (one, two) = both();
    println!("both phones: {one} and {two} changes");
    assert!(one > 10 && two > 10, "both cameras are live");

    // Camera 2 goes back to its placeholder, camera 1 does not notice.
    drop(b);
    thread::sleep(Duration::from_millis(1800));
    let (one, two) = both();
    println!("without B: {one} and {two} changes");
    assert!(one > 10 && two <= 2, "only camera 1 is live");
    assert_eq!(server.shared.phones().len(), 1);

    for camera in [first, second] {
        // SAFETY: the source is alive.
        unsafe { camera.source.Shutdown().unwrap() };
    }
}
