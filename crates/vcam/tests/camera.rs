//! Loads the built DLL the way the self test does and drives it in this process,
//! with session-local shared memory. Nothing is registered and the installed
//! camera is never opened. With `PHONECAM_OLD_DLL` set, the C++ DLL is compared
//! with ours. Run `cargo build` first: tests do not rebuild a cdylib.
#![cfg(windows)]

use phonecam_core::nv12::Picture;
use phonecam_shm::{Channel, clsid};
use std::ffi::c_void;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Media::KernelStreaming::IKsControl;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, s};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnload = unsafe extern "system" fn() -> HRESULT;

#[derive(Clone, Copy)]
struct Dll {
    module: *mut c_void,
    get_class_object: GetClassObject,
    can_unload: CanUnload,
}

fn load(path: &Path) -> Dll {
    // SAFETY: a DLL built from this project; the exports have these signatures.
    unsafe {
        let module = LoadLibraryW(&HSTRING::from(path))
            .unwrap_or_else(|e| panic!("cannot load {path:?}: {e}"));
        let get = GetProcAddress(module, s!("DllGetClassObject")).expect("DllGetClassObject");
        let can = GetProcAddress(module, s!("DllCanUnloadNow")).expect("DllCanUnloadNow");
        Dll {
            module: module.0,
            get_class_object: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetClassObject,
            >(get),
            can_unload: std::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnload>(can),
        }
    }
}

impl Dll {
    fn class_object(&self, class: &GUID) -> (HRESULT, Option<IClassFactory>) {
        let mut factory = std::ptr::null_mut();
        // SAFETY: valid pointers; on success the result is an IClassFactory.
        unsafe {
            let hr = (self.get_class_object)(class, &IClassFactory::IID, &mut factory);
            (
                hr,
                (!factory.is_null()).then(|| IClassFactory::from_raw(factory)),
            )
        }
    }

    fn activator(&self, camera: usize) -> IMFActivate {
        let factory = self.class_object(&clsid(camera)).1.expect("class factory");
        // SAFETY: no aggregation.
        unsafe { factory.CreateInstance(None).expect("activator") }
    }

    fn source(&self, camera: usize) -> (IMFActivate, IMFMediaSource) {
        let activator = self.activator(camera);
        // SAFETY: the object is alive.
        let source = unsafe { activator.ActivateObject().expect("media source") };
        (activator, source)
    }

    fn camera(&self, camera: usize) -> Camera {
        let (activator, source) = self.source(camera);
        // SAFETY: the source is alive.
        let reader =
            unsafe { MFCreateSourceReaderFromMediaSource(&source, None).expect("source reader") };
        Camera {
            reader,
            source,
            activator,
        }
    }

    /// True once every object of the DLL is gone.
    fn unloads(&self) -> bool {
        let start = Instant::now();
        loop {
            // SAFETY: no arguments.
            if unsafe { (self.can_unload)() }.0 == 0 {
                return true;
            }
            if start.elapsed() > Duration::from_secs(5) {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

struct Camera {
    reader: IMFSourceReader,
    source: IMFMediaSource,
    activator: IMFActivate,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Kind {
    width: usize,
    height: usize,
    fps: u32,
    yuy2: bool,
}

fn kind(t: &IMFMediaType) -> Kind {
    // SAFETY: the type is alive.
    unsafe {
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap();
        Kind {
            width: (size >> 32) as usize,
            height: size as u32 as usize,
            fps: (t.GetUINT64(&MF_MT_FRAME_RATE).unwrap() >> 32) as u32,
            yuy2: t.GetGUID(&MF_MT_SUBTYPE).unwrap() == MFVideoFormat_YUY2,
        }
    }
}

impl Camera {
    fn types(&self) -> Vec<IMFMediaType> {
        let mut types = Vec::new();
        loop {
            // SAFETY: the reader is alive.
            match unsafe { self.reader.GetNativeMediaType(VIDEO, types.len() as u32) } {
                Ok(t) => types.push(t),
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => return types,
                Err(e) => panic!("GetNativeMediaType: {e}"),
            }
        }
    }

    fn select(&self, wanted: Kind) {
        let t = self
            .types()
            .into_iter()
            .find(|t| kind(t) == wanted)
            .unwrap_or_else(|| panic!("no {wanted:?}"));
        // SAFETY: the reader and the type are alive.
        unsafe {
            self.reader
                .SetCurrentMediaType(VIDEO, None, &t)
                .expect("set type")
        };
    }

    /// The next picture, packed.
    fn read(&self) -> (i64, Vec<u8>) {
        loop {
            let (mut flags, mut time, mut sample) = (0, 0, None);
            // SAFETY: valid out pointers; the buffer is read while locked.
            unsafe {
                self.reader
                    .ReadSample(
                        VIDEO,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut time),
                        Some(&mut sample),
                    )
                    .expect("ReadSample");
                assert_eq!(
                    flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32,
                    0
                );
                let Some(sample) = sample else { continue };
                let buffer = sample.ConvertToContiguousBuffer().unwrap();
                let (mut data, mut length) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
                let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
                buffer.Unlock().unwrap();
                return (time, bytes);
            }
        }
    }

    fn close(self) {
        // SAFETY: all objects are alive.
        unsafe {
            self.source.Shutdown().expect("Shutdown");
            drop(self.reader);
            self.activator.ShutdownObject().expect("ShutdownObject");
        }
    }
}

/// A source picture with detail in every direction, so that scaling and cropping show.
struct Image {
    y: Vec<u8>,
    uv: Vec<u8>,
    width: usize,
    height: usize,
}

impl Image {
    fn pattern(width: usize, height: usize) -> Self {
        let noise =
            |x: usize, y: usize| (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) >> 7;
        let value = |x: usize, y: usize| (16 + (x * 3 + y * 5 + noise(x, y) % 64) % 219) as u8;
        Self {
            y: (0..width * height)
                .map(|i| value(i % width, i / width))
                .collect(),
            uv: (0..width * height / 2)
                .map(|i| value(i / width, i % width))
                .collect(),
            width,
            height,
        }
    }

    fn flat(width: usize, height: usize, y: u8) -> Self {
        let uv = (0..width * height / 2)
            .map(|i| if i % 2 == 0 { 90 } else { 200 })
            .collect();
        Self {
            y: vec![y; width * height],
            uv,
            width,
            height,
        }
    }

    fn publish(&self, channel: &Channel, fps: u32) {
        channel.publish(
            &Picture {
                y: &self.y,
                y_pitch: self.width,
                uv: &self.uv,
                uv_pitch: self.width,
                width: self.width,
                height: self.height,
                full_range: false,
            },
            fps,
            false,
            false,
        );
    }
}

/// Runs `action` with its call number until dropped.
struct Ticker {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(period: Duration, mut action: impl FnMut(u64) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        action(0);
        let thread = thread::spawn(move || {
            let start = Instant::now();
            for n in 1.. {
                thread::sleep((period * n as u32).saturating_sub(start.elapsed()));
                if flag.load(SeqCst) {
                    break;
                }
                action(n);
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}

/// Publishes the same picture again and again, which keeps it fresh.
fn still(camera: usize, image: Image) -> Ticker {
    let channel = Channel::open(camera).unwrap();
    Ticker::start(Duration::from_millis(16), move |_| {
        image.publish(&channel, 60)
    })
}

/// Luma values that change with every frame.
fn moving(camera: usize, fps: u32) -> Ticker {
    let channel = Channel::open(camera).unwrap();
    Ticker::start(Duration::from_secs(1) / fps, move |n| {
        Image::flat(320, 180, 30 + (n % 190) as u8).publish(&channel, fps)
    })
}

/// Reads for two seconds: the pictures seen (by their first byte) and their rate.
fn watch(camera: &Camera) -> (usize, f64) {
    camera.read();
    let (first, mut last) = camera.read();
    let (mut time, mut frames, mut changes) = (first, 0, 0);
    while time - first < 20_000_000 {
        let (t, picture) = camera.read();
        assert!(t > time, "sample times must grow");
        changes += usize::from(picture[0] != last[0]);
        (time, last) = (t, picture);
        frames += 1;
    }
    (changes, f64::from(frames) * 1e7 / (time - first) as f64)
}

fn drive(dll: Dll) {
    const HD: Kind = Kind {
        width: 1920,
        height: 1080,
        fps: 60,
        yuy2: false,
    };
    const SMALL: Kind = Kind {
        width: 640,
        height: 360,
        fps: 30,
        yuy2: false,
    };
    const YUY2: Kind = Kind {
        width: 1280,
        height: 720,
        fps: 30,
        yuy2: true,
    };

    assert!(dll.unloads());
    assert_eq!(
        dll.class_object(&GUID::from_u128(1)).0,
        windows::Win32::Foundation::CLASS_E_CLASSNOTAVAILABLE
    );

    // Nothing published: a still placeholder in the standard formats.
    let camera = dll.camera(0);
    let types = camera.types();
    assert_eq!(types.len(), 11);
    assert_eq!(kind(&types[0]), HD);
    assert_eq!(types.iter().filter(|t| kind(t).yuy2).count(), 2);
    let (_, placeholder) = camera.read();
    assert_eq!(placeholder.len(), 1920 * 1080 * 3 / 2);
    assert_eq!(placeholder[0], 32, "background");
    assert!(
        placeholder[..1920 * 1080].iter().any(|&b| b > 180),
        "no text"
    );
    assert!(placeholder[1920 * 1080..].iter().all(|&b| b == 128));
    assert_eq!(camera.read().1, placeholder);
    camera.close();

    // Moving pictures arrive at about the published rate.
    let publisher = moving(0, 30);
    let camera = dll.camera(0);
    let types = camera.types();
    assert_eq!(
        (types.len(), kind(&types[0])),
        (
            12,
            Kind {
                width: 320,
                height: 180,
                fps: 30,
                yuy2: false
            }
        )
    );
    camera.select(SMALL);
    let (changes, rate) = watch(&camera);
    assert_eq!(camera.read().1.len(), 640 * 360 * 3 / 2);
    assert!(
        (40..=75).contains(&changes) && (22.0..=38.0).contains(&rate),
        "{changes} changes, {rate} fps"
    );

    // A second camera has its own channel.
    let other = dll.camera(1);
    other.select(SMALL);
    let (changes, _) = watch(&other);
    assert_eq!(changes, 0);
    assert_eq!(other.types().len(), 11);
    other.close();
    camera.close();
    drop(publisher);

    // A 30 fps client of a 60 fps phone gets every other picture.
    let publisher = moving(0, 60);
    let camera = dll.camera(0);
    camera.select(SMALL);
    let (changes, rate) = watch(&camera);
    assert!(
        (40..=75).contains(&changes) && (22.0..=38.0).contains(&rate),
        "{changes} changes, {rate} fps"
    );
    camera.close();
    drop(publisher);

    let publisher = still(0, Image::flat(1280, 720, 77));
    let camera = dll.camera(0);
    camera.select(YUY2);
    let (_, picture) = camera.read();
    assert_eq!(picture.len(), 1280 * 720 * 2);
    assert!(
        picture
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [77, 90, 77, 200])
    );
    drop(publisher);
    // The last picture goes stale after 1.5 s.
    thread::sleep(Duration::from_millis(1700));
    camera.read();
    assert_ne!(camera.read().1[0], 77);

    // Shutdown, then the same activator and a new one work again.
    // SAFETY: all objects are alive.
    unsafe {
        camera.source.Shutdown().unwrap();
        assert_eq!(
            camera.source.GetCharacteristics().unwrap_err().code(),
            MF_E_SHUTDOWN
        );
        camera.activator.ShutdownObject().unwrap();
        let source: IMFMediaSource = camera.activator.ActivateObject().unwrap();
        assert_eq!(
            source.GetCharacteristics().unwrap(),
            MFMEDIASOURCE_IS_LIVE.0 as u32
        );
        camera.activator.DetachObject().unwrap();
        // Released without Shutdown.
    }
    drop(camera);
    let camera = dll.camera(0);
    camera.read();
    camera.close();
    assert!(dll.unloads(), "objects left after release");

    // Release in the middle of streaming, with no Shutdown at all.
    for _ in 0..3 {
        let (source, stream, presentation) = start(dll, 0);
        // SAFETY: all objects are alive.
        unsafe { stream.RequestSample(None).unwrap() };
        drop((presentation, source));
        let stream: IMFMediaStream = stream.cast().unwrap();
        // SAFETY: the stream outlives its source here.
        let source = unsafe { stream.GetMediaSource() };
        assert_eq!(source.unwrap_err().code(), MF_E_SHUTDOWN);
    }
    assert!(dll.unloads(), "objects left after release without Shutdown");
}

/// The next event: type, status and value.
fn event(generator: &impl Interface) -> (u32, HRESULT, PROPVARIANT, IMFMediaEvent) {
    let generator: IMFMediaEventGenerator = generator.cast().unwrap();
    let start = Instant::now();
    loop {
        // SAFETY: the generator is alive.
        unsafe {
            match generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(e) => {
                    return (
                        e.GetType().unwrap(),
                        e.GetStatus().unwrap(),
                        e.GetValue().unwrap(),
                        e,
                    );
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {}
                Err(e) => panic!("GetEvent: {e}"),
            }
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no event");
        thread::sleep(Duration::from_millis(2));
    }
}

fn unknown(value: &PROPVARIANT) -> IUnknown {
    // SAFETY: the vt is checked before the union field is read.
    unsafe {
        assert_eq!(value.vt(), windows::Win32::System::Variant::VT_UNKNOWN);
        value
            .Anonymous
            .Anonymous
            .Anonymous
            .punkVal
            .as_ref()
            .expect("no object")
            .clone()
    }
}

fn start(dll: Dll, camera: usize) -> (IMFMediaSource, IMFMediaStream2, IMFPresentationDescriptor) {
    let (_, source) = dll.source(camera);
    // SAFETY: all objects are alive.
    unsafe {
        let presentation = source.CreatePresentationDescriptor().unwrap();
        source
            .Start(&presentation, &GUID::zeroed(), &PROPVARIANT::default())
            .unwrap();
        let (kind, _, value, _) = event(&source);
        assert_eq!(kind, MENewStream.0 as u32);
        let stream: IMFMediaStream2 = unknown(&value).cast().unwrap();
        assert_eq!(event(&source).0, MESourceStarted.0 as u32);
        assert_eq!(event(&stream).0, MEStreamStarted.0 as u32);
        (source, stream, presentation)
    }
}

/// HRESULTs of calls in every state and the events of a whole session.
fn protocol(dll: Dll) -> Vec<String> {
    let mut log: Vec<String> = Vec::new();
    macro_rules! hr {
        ($call:expr) => {
            log.push(format!(
                "{}: {:?}",
                stringify!($call),
                $call.map(|_| ()).map_err(|e| e.code())
            ))
        };
    }
    macro_rules! next {
        ($from:expr) => {{
            let (kind, status, value, e) = event($from);
            log.push(format!(
                "{}: event {kind} {status:?} vt {}",
                stringify!($from),
                value.vt().0
            ));
            (value, e)
        }};
    }

    let factory = dll.class_object(&clsid(2)).1.unwrap();
    let activator = dll.activator(2);
    // SAFETY: all objects are alive, all pointers valid.
    unsafe {
        hr!(factory.CreateInstance::<_, IUnknown>(&activator));
        hr!(factory.CreateInstance::<_, IMFMediaSource>(None));
        hr!(activator.cast::<IAgileObject>());
        hr!(activator.cast::<IMFAttributes>());
        hr!(activator.GetUINT32(&MF_MT_SUBTYPE));
        hr!(activator.SetUINT32(&MF_MT_SUBTYPE, 5));
        log.push(format!("count {}", activator.GetCount().unwrap()));
        hr!(activator.ActivateObject::<IMFByteStream>());

        let source: IMFMediaSourceEx = activator.ActivateObject().unwrap();
        hr!(source.cast::<IAgileObject>());
        hr!(source.cast::<IMFMediaSource>());
        hr!(source.cast::<IMFMediaEventGenerator>());
        let attributes = source.GetSourceAttributes().unwrap();
        log.push(format!(
            "source attributes {}",
            attributes.GetCount().unwrap()
        ));
        hr!(source.GetStreamAttributes(0));
        hr!(source.GetStreamAttributes(1));
        hr!(source.SetD3DManager(None));
        hr!(source.GetCharacteristics());
        hr!(source.Pause());
        hr!(source
            .cast::<IMFGetService>()
            .unwrap()
            .GetService::<IUnknown>(&GUID::zeroed()));
        let ks: IKsControl = source.cast().unwrap();
        let mut returned = 0;
        hr!(ks.KsProperty(std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned));
        let allocator: IMFSampleAllocatorControl = source.cast().unwrap();
        let (mut input, mut usage) = (9, MFSampleAllocatorUsage::default());
        hr!(allocator.GetAllocatorUsage(3, &mut input, &mut usage));
        log.push(format!("allocator {input} {}", usage.0));
        hr!(allocator.SetDefaultAllocator(0, None));

        let presentation = source.CreatePresentationDescriptor().unwrap();
        let other_format = GUID::from_u128(7);
        hr!(source.Start(&presentation, &other_format, &PROPVARIANT::default()));
        hr!(source.Start(&presentation, std::ptr::null(), &PROPVARIANT::from(0i64)));
        let stream: IMFMediaStream2 = unknown(&next!(&source).0).cast().unwrap();
        next!(&source);
        next!(&stream);
        hr!(stream.cast::<IAgileObject>());
        hr!(stream.GetMediaSource());
        hr!(stream.GetStreamDescriptor());
        hr!(stream.cast::<IKsControl>().unwrap().KsProperty(
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned
        ));
        log.push(format!("state {}", stream.GetStreamState().unwrap().0));

        let token: IUnknown = MFCreateMediaType().unwrap().cast().unwrap();
        hr!(stream.RequestSample(&token));
        let (value, _) = next!(&stream);
        let sample: IMFSample = unknown(&value).cast().unwrap();
        let back: IUnknown = sample.GetUnknown(&MFSampleExtension_Token).unwrap();
        log.push(format!(
            "token {} duration {} attributes {} bytes {}",
            back == token,
            sample.GetSampleDuration().unwrap(),
            sample.GetCount().unwrap(),
            sample.GetTotalLength().unwrap()
        ));
        hr!(stream.RequestSample(None));
        next!(&stream);

        hr!(stream.SetStreamState(MF_STREAM_STATE_RUNNING));
        hr!(stream.SetStreamState(MF_STREAM_STATE_PAUSED));
        hr!(stream.RequestSample(None));
        hr!(stream.SetStreamState(MF_STREAM_STATE(9)));
        hr!(stream.SetStreamState(MF_STREAM_STATE_STOPPED));
        next!(&stream);
        hr!(stream.SetStreamState(MF_STREAM_STATE_PAUSED));
        hr!(stream.RequestSample(None));
        hr!(stream.SetStreamState(MF_STREAM_STATE_RUNNING));
        next!(&stream);

        hr!(source.Start(&presentation, &GUID::zeroed(), &PROPVARIANT::default()));
        next!(&source);
        next!(&source);
        next!(&stream);
        hr!(source.Stop());
        next!(&stream);
        next!(&source);
        hr!(stream.RequestSample(None));

        presentation.DeselectStream(0).unwrap();
        hr!(source.Start(&presentation, &GUID::zeroed(), &PROPVARIANT::default()));
        next!(&stream);
        next!(&source);

        hr!(source.Shutdown());
        hr!(source.Shutdown());
        hr!(source.GetCharacteristics());
        hr!(source.CreatePresentationDescriptor());
        hr!(source.Start(&presentation, &GUID::zeroed(), &PROPVARIANT::default()));
        hr!(source.Stop());
        hr!(source.Pause());
        hr!(source.GetSourceAttributes());
        hr!(source.GetStreamAttributes(0));
        hr!(source.GetEvent(MF_EVENT_FLAG_NO_WAIT));
        hr!(stream.GetMediaSource());
        hr!(stream.GetStreamDescriptor());
        hr!(stream.RequestSample(None));
        hr!(stream.SetStreamState(MF_STREAM_STATE_RUNNING));
        log.push(format!("state {}", stream.GetStreamState().unwrap().0));
        hr!(stream.GetEvent(MF_EVENT_FLAG_NO_WAIT));
        activator.ShutdownObject().unwrap();
    }
    log
}

fn same(old: &IMFAttributes, new: &IMFAttributes, what: &str) {
    // SAFETY: both stores are alive.
    unsafe {
        assert_eq!(old.GetCount().unwrap(), new.GetCount().unwrap(), "{what}");
        let equal: BOOL = old.Compare(new, MF_ATTRIBUTES_MATCH_ALL_ITEMS).unwrap();
        assert!(equal.as_bool(), "{what} differs");
    }
}

/// Native types and descriptors of both DLLs; returns the number of types.
fn same_types(old: Dll, new: Dll) -> usize {
    let (a, b) = (old.camera(2), new.camera(2));
    let (types_a, types_b) = (a.types(), b.types());
    assert_eq!(types_a.len(), types_b.len());
    for (i, (x, y)) in types_a.iter().zip(&types_b).enumerate() {
        same(x, y, &format!("type {i} {:?}", kind(x)));
    }
    // SAFETY: all objects are alive.
    unsafe {
        let (x, y) = (
            a.source.CreatePresentationDescriptor().unwrap(),
            b.source.CreatePresentationDescriptor().unwrap(),
        );
        same(&x, &y, "presentation descriptor");
        let (mut selected, mut s, mut t) = (BOOL(0), None, None);
        x.GetStreamDescriptorByIndex(0, &mut selected, &mut s)
            .unwrap();
        y.GetStreamDescriptorByIndex(0, &mut selected, &mut t)
            .unwrap();
        same(&s.unwrap(), &t.unwrap(), "stream descriptor");
    }
    a.close();
    b.close();
    types_a.len()
}

/// Every size and format of both DLLs for what is in camera `n`; returns the number of pictures.
fn same_pictures(old: Dll, new: Dll, n: usize, what: &str, placeholder: bool) -> usize {
    let probe = new.camera(n);
    let mut kinds: Vec<Kind> = probe.types().iter().map(kind).collect();
    probe.close();
    kinds.dedup_by_key(|k| (k.width, k.height, k.yuy2));
    for &k in &kinds {
        let [a, b] = [old, new].map(|dll| {
            let camera = dll.camera(n);
            camera.select(k);
            camera.read();
            let picture = camera.read().1;
            camera.close();
            picture
        });
        assert_eq!(a.len(), b.len(), "{what} {k:?}");
        // Equal pictures prove nothing if both DLLs missed what was published.
        let background = a.iter().filter(|&&b| b == 32).count();
        assert_eq!(
            background > a.len() / 8,
            placeholder,
            "{what} {k:?}: wrong kind of picture"
        );
        let differing = a.iter().zip(&b).filter(|(x, y)| x != y).count();
        assert_eq!(differing, 0, "{what} {k:?}: bytes differ");
    }
    kinds.len()
}

fn compare(old: Dll, new: Dll) {
    let (mut types, mut pictures) = (0, 0);

    // Placeholders: no program, then waiting in both languages.
    types += same_types(old, new);
    pictures += same_pictures(old, new, 2, "not running", true);
    for english in [false, true] {
        let channel = Channel::open(2).unwrap();
        let beat = Ticker::start(Duration::from_millis(200), move |_| {
            channel.heartbeat(false, english)
        });
        pictures += same_pictures(
            old,
            new,
            2,
            if english {
                "waiting, en"
            } else {
                "waiting, hu"
            },
            true,
        );
        drop(beat);
    }

    // Published pictures: every crop direction, up, down and same size.
    for (w, h) in [
        (322, 242),
        (360, 640),
        (1920, 1080),
        (1280, 720),
        (642, 360),
        (4, 2),
        (64, 64),
    ] {
        let publisher = still(2, Image::pattern(w, h));
        if w > 4 {
            types += same_types(old, new);
        }
        pictures += same_pictures(old, new, 2, &format!("source {w}x{h}"), false);
        drop(publisher);
    }

    // A stale picture: the placeholder, and its size stays first in the list.
    thread::sleep(Duration::from_millis(3200));
    types += same_types(old, new);
    pictures += same_pictures(old, new, 2, "stale", true);

    let (a, b) = (protocol(old), protocol(new));
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(x, y);
    }
    assert_eq!(a.len(), b.len());

    // Not println: the harness would swallow it.
    _ = writeln!(
        std::io::stderr(),
        "compared with the C++ DLL: {types} media types, {pictures} pictures, {} calls and events",
        a.len()
    );
}

#[test]
fn camera() {
    // SAFETY: set before anything in this process reads the environment.
    unsafe { std::env::set_var("PHONECAM_TEST_LOCAL", "1") };
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(400));
        _ = writeln!(std::io::stderr(), "camera test hangs");
        std::process::exit(1);
    });
    // SAFETY: plain initialization for this thread, never undone in a test.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
    }

    // `cargo test` does not build the DLL itself.
    let built = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "phonecam-vcam"])
        .status();
    assert!(built.unwrap().success(), "the DLL does not build");
    let test = std::env::current_exe().unwrap();
    let new = load(&test.ancestors().nth(2).unwrap().join("PhoneCamVCam.dll"));
    drive(new);
    protocol(new);
    assert!(new.unloads(), "objects left after the protocol run");

    if let Some(path) = std::env::var_os("PHONECAM_OLD_DLL") {
        let old = load(Path::new(&path));
        assert_ne!(old.module, new.module, "the same DLL was loaded twice");
        compare(old, new);
        assert!(new.unloads(), "objects left after the comparison");
    } else {
        _ = writeln!(
            std::io::stderr(),
            "PHONECAM_OLD_DLL not set: no comparison with the C++ DLL"
        );
    }
}
