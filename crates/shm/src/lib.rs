//! The shared memory between PhoneCam.exe (writer) and PhoneCamVCam.dll
//! (reader, loaded by the Windows Camera Frame Server service).
//!
//! Anyone on the PC may write to it, so nothing read from it is trusted.
#![cfg(windows)]

use phonecam_core::nv12::{self, Picture};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering::*, fence};
use windows::Win32::Foundation::{HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::*;
use windows::core::{GUID, HSTRING, Owned, Result, w};

/// Windows lets only one app control a camera at a time, and every camera can
/// show another phone, so up to this many can be installed.
pub const MAX_CAMERAS: usize = 8;
pub const DEFAULT_CAMERAS: usize = 3;

pub const MAX_WIDTH: usize = 3840;
pub const MAX_HEIGHT: usize = 2160;

const MAGIC: i32 = 0x4D41_4350; // "PCAM"
const VERSION: i32 = 3;
const SLOTS: usize = 3;
const SLOT_BYTES: usize = nv12::size(MAX_WIDTH, MAX_HEIGHT);
const HEADER_BYTES: usize = 4096;
const TOTAL_BYTES: usize = HEADER_BYTES + SLOT_BYTES * SLOTS;

/// A frame or a camera client older than this counts as gone.
const STALE_MS: i64 = 1500;

/// COM class of a camera, counted from 0.
pub const fn clsid(camera: usize) -> GUID {
    assert!(camera < MAX_CAMERAS);
    GUID::from_u128(0x7b1e3c52_9a4d_4f6b_8e21_5c3d9f0a6b17 + camera as u128)
}

/// The name apps see.
pub fn camera_name(camera: usize) -> String {
    match camera {
        0 => "PhoneCam".into(),
        n => format!("PhoneCam {}", n + 1),
    }
}

/// Milliseconds since Windows started, the same in every process.
pub fn ticks() -> i64 {
    // SAFETY: no preconditions.
    unsafe { GetTickCount64() as i64 }
}

#[repr(C)]
struct Slot {
    /// Odd while the writer is filling the slot.
    seq: AtomicI64,
    width: AtomicI32,
    height: AtomicI32,
}

#[repr(C)]
struct Header {
    magic: AtomicI32,
    version: AtomicI32,
    frame_count: AtomicI64,
    latest_slot: AtomicI32,
    fps: AtomicI32,
    writer_tick: AtomicI64,
    app_tick: AtomicI64,
    phone_connected: AtomicI32,
    slots: [Slot; SLOTS],
    reader_tick: AtomicI64,
    reader_width: AtomicI32,
    reader_height: AtomicI32,
    english: AtomicI32,
}
const _: () = assert!(size_of::<Header>() <= HEADER_BYTES);

/// What the camera shows while there is no picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    NotRunning,
    /// Running, but no phone sends a picture.
    Waiting {
        english: bool,
    },
}

/// One camera's frame buffer and its "new frame" event.
pub struct Channel {
    view: NonNull<u8>,
    event: Owned<HANDLE>,
    _map: Owned<HANDLE>,
}

// SAFETY: the view is process-wide memory, used through atomics or while the
// slot's `seq` guards it; the handles may be used from any thread.
unsafe impl Send for Channel {}
// SAFETY: as above.
unsafe impl Sync for Channel {}

impl Drop for Channel {
    fn drop(&mut self) {
        // SAFETY: mapped in `open`, and nothing borrowed from `self` is left.
        _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view.as_ptr().cast(),
            })
        };
    }
}

impl Channel {
    /// Opens or creates the buffer of a camera.
    ///
    /// The frame server runs in session 0 as LOCAL SERVICE, so the objects are
    /// global, and a program without admin rights may not create those: this
    /// fails until the first app has opened the camera.
    /// `PHONECAM_TEST_LOCAL` switches to names of this session for the self test.
    pub fn open(camera: usize) -> Result<Self> {
        let scope = if std::env::var_os("PHONECAM_TEST_LOCAL").is_some() {
            "Local"
        } else {
            "Global"
        };
        let map_name = HSTRING::from(format!("{scope}\\PhoneCam_Frames_v{VERSION}_{camera}"));
        let event_name = HSTRING::from(format!("{scope}\\PhoneCam_NewFrame_v{VERSION}_{camera}"));

        // SAFETY: plain Win32 calls with valid arguments; the handles are owned right away.
        unsafe {
            let map = match OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &map_name) {
                Ok(h) => Owned::new(h),
                Err(_) => with_open_security(|sa| {
                    let size = TOTAL_BYTES as u64;
                    CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        Some(sa),
                        PAGE_READWRITE,
                        (size >> 32) as u32,
                        size as u32,
                        &map_name,
                    )
                })?,
            };
            let access = EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE;
            let event = match OpenEventW(access, false, &event_name) {
                Ok(h) => Owned::new(h),
                Err(_) => {
                    with_open_security(|sa| CreateEventW(Some(sa), false, false, &event_name))?
                }
            };
            let view = MapViewOfFile(*map, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES).Value;
            let view = NonNull::new(view.cast()).ok_or_else(windows::core::Error::from_thread)?;
            let channel = Self {
                view,
                event,
                _map: map,
            };
            let h = channel.header();
            if h.magic.compare_exchange(0, MAGIC, SeqCst, SeqCst).is_ok() {
                h.version.store(VERSION, Relaxed);
            }
            Ok(channel)
        }
    }

    fn header(&self) -> &Header {
        // SAFETY: the view is page aligned, larger than the header and lives as
        // long as `self`; every field is an atomic, valid for any bit pattern.
        unsafe { self.view.cast().as_ref() }
    }

    fn slot_data(&self, slot: usize) -> *mut u8 {
        assert!(slot < SLOTS);
        // SAFETY: in bounds because of the assert.
        unsafe { self.view.as_ptr().add(HEADER_BYTES + SLOT_BYTES * slot) }
    }

    // ---- writer: PhoneCam.exe ----

    /// Size an app is reading the camera in right now, if any.
    pub fn client(&self) -> Option<(u32, u32)> {
        let h = self.header();
        let active = ticks() - h.reader_tick.load(Acquire) < STALE_MS;
        active.then(|| {
            (
                h.reader_width.load(Relaxed) as u32,
                h.reader_height.load(Relaxed) as u32,
            )
        })
    }

    /// Tells the camera that the program runs, also without a phone.
    pub fn heartbeat(&self, phone_connected: bool, english: bool) {
        let h = self.header();
        h.phone_connected.store(phone_connected.into(), Relaxed);
        h.english.store(english.into(), Relaxed);
        h.app_tick.store(ticks(), Release);
    }

    /// Hands a picture to the camera. Only one thread per camera may call it.
    /// Pictures that do not fit are ignored.
    pub fn publish(&self, picture: &Picture, fps: u32, flip_h: bool, flip_v: bool) {
        if !picture.is_complete() || picture.width > MAX_WIDTH || picture.height > MAX_HEIGHT {
            return;
        }
        let h = self.header();
        let slot = match h.frame_count.load(Relaxed) {
            0 => 0,
            // Another process may have written anything here.
            _ => (h.latest_slot.load(Relaxed).rem_euclid(SLOTS as i32) as usize + 1) % SLOTS,
        };
        let info = &h.slots[slot];
        // Even to odd; also gets back in step if a writer died half way.
        let writing = info.seq.load(Relaxed) | 1;
        info.seq.store(writing, Relaxed);
        fence(SeqCst);
        let bytes = nv12::size(picture.width, picture.height);
        // SAFETY: checked above that the picture fits a slot. This is the only
        // writer; readers copy the bytes out and check `seq` afterwards.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.slot_data(slot), bytes) };
        picture.copy_to(dst, flip_h, flip_v);
        info.width.store(picture.width as i32, Relaxed);
        info.height.store(picture.height as i32, Relaxed);
        info.seq.store(writing.wrapping_add(1), Release);

        h.latest_slot.store(slot as i32, Relaxed);
        h.fps.store(fps as i32, Relaxed);
        h.writer_tick.store(ticks(), Relaxed);
        h.frame_count.fetch_add(1, Release);
        // SAFETY: the event handle is valid as long as `self`.
        _ = unsafe { SetEvent(*self.event) };
    }

    // ---- reader: the camera DLL ----

    /// Number of pictures so far. It changes when there is a new one.
    pub fn frame_count(&self) -> i64 {
        self.header().frame_count.load(Acquire)
    }

    /// Whether the phone's picture is still coming.
    pub fn is_live(&self) -> bool {
        self.frame_count() != 0 && ticks() - self.header().writer_tick.load(Acquire) < STALE_MS
    }

    /// Sleeps until a new picture may be there, at most `ms`.
    pub fn wait(&self, ms: u32) {
        // SAFETY: the event handle is valid as long as `self`.
        unsafe { WaitForSingleObject(*self.event, ms) };
    }

    /// Reports the size an app is reading.
    pub fn set_client(&self, width: u32, height: u32) {
        let h = self.header();
        h.reader_width.store(width as i32, Relaxed);
        h.reader_height.store(height as i32, Relaxed);
        h.reader_tick.store(ticks(), Release);
    }

    fn latest(&self) -> Option<(usize, usize, usize)> {
        let slot = usize::try_from(self.header().latest_slot.load(Acquire))
            .ok()
            .filter(|s| *s < SLOTS)?;
        let info = &self.header().slots[slot];
        let even = |v: &AtomicI32, max| {
            usize::try_from(v.load(Relaxed))
                .ok()
                .filter(|v| (2..=max).contains(v) && v % 2 == 0)
        };
        Some((
            slot,
            even(&info.width, MAX_WIDTH)?,
            even(&info.height, MAX_HEIGHT)?,
        ))
    }

    /// Size and frame rate of the phone's picture, if there has been one.
    pub fn source_format(&self) -> Option<(usize, usize, u32)> {
        if self.frame_count() == 0 {
            return None;
        }
        let (_, width, height) = self.latest()?;
        Some((width, height, self.source_fps()))
    }

    pub fn source_fps(&self) -> u32 {
        self.header().fps.load(Relaxed).clamp(0, 960) as u32
    }

    /// Copies the newest picture (packed NV12) to `buf` and returns its size.
    pub fn read(&self, buf: &mut Vec<u8>) -> Option<(usize, usize)> {
        let mut size = None;
        for _ in 0..2 {
            let (slot, width, height) = self.latest()?;
            let seq = &self.header().slots[slot].seq;
            let before = seq.load(Acquire);
            if before & 1 == 1 {
                continue;
            }
            let bytes = nv12::size(width, height);
            buf.resize(bytes, 0);
            // SAFETY: `latest` limits the size to a slot, `buf` was just resized,
            // and bytes changed by the writer meanwhile are noticed below.
            unsafe { std::ptr::copy_nonoverlapping(self.slot_data(slot), buf.as_mut_ptr(), bytes) };
            size = Some((width, height));
            fence(SeqCst);
            if seq.load(Relaxed) == before {
                break; // not overwritten while copying
            }
        }
        size
    }

    pub fn app_state(&self) -> AppState {
        let h = self.header();
        if ticks() - h.app_tick.load(Acquire) < 3000 {
            AppState::Waiting {
                english: h.english.load(Relaxed) != 0,
            }
        } else {
            AppState::NotRunning
        }
    }
}

/// Everyone (LOCAL SERVICE, app containers and low integrity too) may read and write.
fn with_open_security(
    create: impl FnOnce(*const SECURITY_ATTRIBUTES) -> Result<HANDLE>,
) -> Result<Owned<HANDLE>> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sd` receives memory that is freed below, after its last use;
    // `create` returns a handle nobody else owns.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!(
                "D:(A;;GA;;;WD)(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;AC)(A;;GA;;;WR)(A;;GA;;;RC)S:(ML;;NW;;;LW)"
            ),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let handle = create(&sa).map(|h| Owned::new(h));
        LocalFree(Some(HLOCAL(sd.0)));
        handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_version_3() {
        // Offsets of the C++ `Header`; the installed DLL and exe may differ in age.
        assert_eq!(std::mem::offset_of!(Header, latest_slot), 16);
        assert_eq!(std::mem::offset_of!(Header, writer_tick), 24);
        assert_eq!(std::mem::offset_of!(Header, slots), 48);
        assert_eq!(std::mem::offset_of!(Header, reader_tick), 96);
        assert_eq!(std::mem::offset_of!(Header, english), 112);
        assert_eq!(
            clsid(7),
            GUID::from_u128(0x7b1e3c52_9a4d_4f6b_8e21_5c3d9f0a6b1e)
        );
    }

    #[test]
    fn pictures_travel_and_garbage_is_survived() {
        // SAFETY: the only test that touches the environment.
        unsafe { std::env::set_var("PHONECAM_TEST_LOCAL", "1") };
        let (writer, reader) = (Channel::open(7).unwrap(), Channel::open(7).unwrap());
        assert_eq!(
            (reader.source_format(), reader.is_live(), writer.client()),
            (None, false, None)
        );
        assert_eq!(reader.app_state(), AppState::NotRunning);
        writer.heartbeat(true, true);
        assert_eq!(reader.app_state(), AppState::Waiting { english: true });

        let mut buf = Vec::new();
        for i in 0..5u8 {
            let picture = Picture {
                y: &[i; 8],
                y_pitch: 4,
                uv: &[9; 4],
                uv_pitch: 4,
                width: 4,
                height: 2,
                full_range: false,
            };
            writer.publish(&picture, 60, false, false);
            assert_eq!(reader.read(&mut buf), Some((4, 2)));
            assert_eq!(buf, [i, i, i, i, i, i, i, i, 9, 9, 9, 9]);
        }
        assert!(reader.is_live());
        assert_eq!(reader.source_format(), Some((4, 2, 60)));
        reader.set_client(1280, 720);
        assert_eq!(writer.client(), Some((1280, 720)));

        let h = reader.header();
        for bad in [-1, 3, i32::MIN, i32::MAX] {
            h.latest_slot.store(bad, Relaxed);
            assert_eq!(reader.read(&mut buf), None);
            let picture = Picture {
                y: &[1; 4],
                y_pitch: 2,
                uv: &[1; 2],
                uv_pitch: 2,
                width: 2,
                height: 2,
                full_range: false,
            };
            writer.publish(&picture, 60, false, false);
            assert_eq!(reader.read(&mut buf), Some((2, 2)));
        }
        h.slots[h.latest_slot.load(Relaxed) as usize]
            .width
            .store(1 << 20, Relaxed);
        assert_eq!(reader.read(&mut buf), None);
    }
}
