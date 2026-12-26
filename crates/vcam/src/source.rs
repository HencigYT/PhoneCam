//! The COM objects: the activator the frame server creates, the media source
//! and its single video stream.

use crate::Live;
use crate::render::{FrameReader, plane_len};
use phonecam_core::nv12;
use phonecam_shm::ticks;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, ERROR_SET_NOT_FOUND, S_OK,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Threading::*;
use windows::core::{
    BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR, Ref, Result,
};
use windows_core::{ComObject, implement};

/// A COM caller thread must not die because another thread panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn not_supported<T>() -> Result<T> {
    Err(ERROR_SET_NOT_FOUND.into())
}

// ---------------------------------------------------------------------------
// Media types

#[derive(Clone, Copy, PartialEq)]
struct Format {
    width: u32,
    height: u32,
    fps: u32,
    yuy2: bool,
}

const fn pair(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

fn video_type(f: Format) -> Result<IMFMediaType> {
    let (w, h) = (f.width, f.height);
    let stride = if f.yuy2 { w * 2 } else { w };
    let size = if f.yuy2 { w * h * 2 } else { w * h * 3 / 2 };
    let subtype = if f.yuy2 {
        MFVideoFormat_YUY2
    } else {
        MFVideoFormat_NV12
    };
    // SAFETY: plain calls on a fresh object with valid keys.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pair(f.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride)?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, size)?;
        let bitrate = (u64::from(size) * 8 * u64::from(f.fps)).min(u64::from(u32::MAX));
        t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        Ok(t)
    }
}

fn format_list(reader: &mut FrameReader) -> Vec<Format> {
    let f = |width, height, fps, yuy2| Format {
        width,
        height,
        fps,
        yuy2,
    };
    let mut list = Vec::new();
    // The phone's current resolution goes first so clients that just take the
    // default get the stream without any scaling.
    if let Some((w, h, fps)) = reader.source_format() {
        list.push(f(
            w as u32,
            h as u32,
            if fps >= 50 { 60 } else { 30 },
            false,
        ));
    }
    let standard = [
        f(1920, 1080, 60, false),
        f(1920, 1080, 30, false),
        f(1280, 720, 60, false),
        f(1280, 720, 30, false),
        f(2560, 1440, 60, false),
        f(3840, 2160, 60, false),
        f(3840, 2160, 30, false),
        f(960, 540, 30, false),
        f(640, 360, 30, false),
        f(1920, 1080, 30, true),
        f(1280, 720, 30, true),
    ];
    for format in standard {
        if !list.contains(&format) {
            list.push(format);
        }
    }
    list
}

// ---------------------------------------------------------------------------
// MediaStream

/// What the delivery thread uses. It holds no reference to the COM object.
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    queue: IMFMediaEventQueue,
    reader: Mutex<FrameReader>,
    /// Here, not in `Stream`: a detached delivery thread still runs our code.
    _live: Live,
}

// SAFETY: Media Foundation event queues are free threaded, the rest is guarded.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

struct State {
    shut_down: bool,
    state: MF_STREAM_STATE,
    tokens: VecDeque<Option<IUnknown>>,
    worker: Option<Worker>,
    /// The source, without a reference; null after shutdown.
    parent: *mut c_void,
    last_deliver: i64,
}

struct Worker {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

#[implement(IMFMediaStream2, IKsControl, Agile = false)]
struct Stream {
    shared: Arc<Shared>,
    descriptor: IMFStreamDescriptor,
}

// SAFETY: the descriptor is free threaded, `Shared` is Send and Sync.
unsafe impl Send for Stream {}
// SAFETY: as above.
unsafe impl Sync for Stream {}

impl Stream {
    fn create(camera: usize) -> Result<ComObject<Self>> {
        let mut reader = FrameReader::new(camera);
        // SAFETY: plain Media Foundation calls with valid arguments.
        unsafe {
            let queue = MFCreateEventQueue()?;
            let types = format_list(&mut reader)
                .into_iter()
                .map(|f| video_type(f).map(Some))
                .collect::<Result<Vec<_>>>()?;
            let descriptor = MFCreateStreamDescriptor(0, &types)?;
            descriptor
                .GetMediaTypeHandler()?
                .SetCurrentMediaType(types.first().and_then(Option::as_ref))?;
            descriptor.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
            descriptor.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            descriptor.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            descriptor.SetUINT32(
                &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
                MFFrameSourceTypes_Color.0 as u32,
            )?;
            let state = State {
                shut_down: false,
                state: MF_STREAM_STATE_STOPPED,
                tokens: VecDeque::new(),
                worker: None,
                parent: std::ptr::null_mut(),
                last_deliver: 0,
            };
            let shared = Arc::new(Shared {
                state: Mutex::new(state),
                wake: Condvar::new(),
                queue,
                reader: Mutex::new(reader),
                _live: Live::new(),
            });
            Ok(ComObject::new(Self { shared, descriptor }))
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.shared.state)
    }

    fn start(&self, requested: Option<&IMFMediaType>) -> Result<()> {
        let handler = {
            let state = self.state();
            if state.shut_down {
                return Err(MF_E_SHUTDOWN.into());
            }
            // SAFETY: the descriptor is alive.
            unsafe { self.descriptor.GetMediaTypeHandler()? }
        };
        // SAFETY: calls on live objects with valid keys.
        let format = unsafe {
            let current = match requested {
                Some(t) => {
                    _ = handler.SetCurrentMediaType(t);
                    t.clone()
                }
                None => handler.GetCurrentMediaType()?,
            };
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let fps = match current.GetUINT64(&MF_MT_FRAME_RATE) {
                Ok(r) if (r >> 32) != 0 && r as u32 != 0 => ((r >> 32) as u32 / r as u32).max(1),
                _ => 30,
            };
            Format {
                width: (size >> 32) as u32 & !1,
                height: size as u32 & !1,
                fps,
                yuy2: current
                    .GetGUID(&MF_MT_SUBTYPE)
                    .is_ok_and(|s| s == MFVideoFormat_YUY2),
            }
        };

        // Two Start calls can arrive at once (the C++ version then terminated the process).
        let mut state = loop {
            self.stop_worker();
            let state = self.state();
            if state.worker.is_none() {
                break state;
            }
        };
        if state.shut_down {
            return Err(MF_E_SHUTDOWN.into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, flag) = (self.shared.clone(), stop.clone());
        let thread = thread::Builder::new()
            .spawn(move || work(&shared, &flag, format))
            .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
        state.worker = Some(Worker { stop, thread });
        state.state = MF_STREAM_STATE_RUNNING;
        drop(state);

        // SAFETY: the value outlives the call.
        unsafe {
            let time = PROPVARIANT::from(MFGetSystemTime());
            self.shared.queue.QueueEventParamVar(
                MEStreamStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &time,
            )
        }
    }

    fn stop(&self) -> Result<()> {
        if self.state().shut_down {
            return Err(MF_E_SHUTDOWN.into());
        }
        self.stop_worker();
        self.state().state = MF_STREAM_STATE_STOPPED;
        // SAFETY: an event without a value.
        unsafe {
            self.shared.queue.QueueEventParamVar(
                MEStreamStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                std::ptr::null(),
            )
        }
    }

    fn shutdown(&self) {
        self.stop_worker();
        {
            let mut state = self.state();
            if state.shut_down {
                return;
            }
            state.shut_down = true;
            state.state = MF_STREAM_STATE_STOPPED;
            state.parent = std::ptr::null_mut();
        }
        // Outside the lock: releasing the queued samples can call back into us.
        // SAFETY: the queue is alive.
        _ = unsafe { self.shared.queue.Shutdown() };
    }

    fn stop_worker(&self) {
        let (worker, tokens) = {
            let mut state = self.state();
            let worker = state.worker.take();
            if let Some(worker) = &worker {
                worker.stop.store(true, SeqCst);
            }
            (worker, std::mem::take(&mut state.tokens))
        };
        self.shared.wake.notify_all();
        drop(tokens);
        if let Some(worker) = worker {
            // Releasing a token may bring the delivery thread here itself: it cannot join itself.
            if worker.thread.thread().id() != thread::current().id() {
                _ = worker.thread.join();
            }
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

fn work(shared: &Shared, stop: &AtomicBool, format: Format) {
    let stopped = || stop.load(SeqCst);
    loop {
        let token = {
            let mut state = lock(&shared.state);
            while !stopped() && state.tokens.is_empty() {
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if stopped() {
                return;
            }
            state.tokens.pop_front().flatten()
        };

        // Hand out each phone frame as soon as it lands. Without a phone, repeat
        // the last image (or the placeholder) ~10x per second so clients stay alive.
        let mut reader = lock(&shared.reader);
        let wait_start = ticks();
        let pace = format.fps.saturating_add(5) < reader.source_fps();
        let min_interval = 10_000_000 / i64::from(format.fps) * 3 / 4;
        while !stopped() {
            let elapsed = ticks() - wait_start;
            if elapsed >= 100 || !reader.wait_for_new_frame((100 - elapsed) as u32) {
                break;
            }
            // SAFETY: no preconditions.
            let now = unsafe { MFGetSystemTime() };
            if !pace || now - lock(&shared.state).last_deliver >= min_interval {
                break;
            }
            reader.skip_current(); // client wants fewer fps than the phone sends
        }
        if stopped() {
            return;
        }
        // A failed delivery loses this request, the next one tries again.
        _ = deliver(shared, stop, format, &mut reader, token);
    }
}

fn deliver(
    shared: &Shared,
    stop: &AtomicBool,
    format: Format,
    reader: &mut FrameReader,
    token: Option<IUnknown>,
) -> Result<()> {
    let Format {
        width,
        height,
        fps,
        yuy2,
    } = format;
    // The client chooses the media type. Nothing we offer is near this, and a
    // huge one would abort the service when an allocation fails.
    if width > 8192 || height > 8192 {
        return Err(E_INVALIDARG.into());
    }
    let (w, h) = (width as usize, height as usize);
    let (row, rows) = if yuy2 {
        (w * 2, h)
    } else {
        (w, nv12::size(1, h))
    };
    let subtype = if yuy2 {
        MFVideoFormat_YUY2
    } else {
        MFVideoFormat_NV12
    };

    // SAFETY: the buffer is written only between Lock2DSize and Unlock2D, and
    // only within the length that `plane_len` checked against what it returned.
    unsafe {
        // Pacing counts from here. The original counted from after drawing, so a
        // picture slower than 8 ms turned a 30 fps client of a 60 fps phone into 20.
        let picked = MFGetSystemTime();
        let buffer = MFCreate2DMediaBuffer(width, height, subtype.data1, false)?;
        let buffer_2d: IMF2DBuffer2 = buffer.cast()?;
        let (mut scan0, mut start) = (std::ptr::null_mut::<u8>(), std::ptr::null_mut::<u8>());
        let (mut pitch, mut length) = (0i32, 0u32);
        buffer_2d.Lock2DSize(
            MF2DBuffer_LockFlags_Write,
            &mut scan0,
            &mut pitch,
            &mut start,
            &mut length,
        )?;
        let offset = (scan0 as isize).wrapping_sub(start as isize);
        let needed =
            plane_len(offset, length as usize, pitch, row, rows).filter(|_| !scan0.is_null());
        if let Some(needed) = needed {
            let dst = std::slice::from_raw_parts_mut(scan0, needed);
            reader.render(dst, pitch as usize, w, h, yuy2);
        }
        buffer_2d.Unlock2D()?;
        if needed.is_none() {
            return Err(E_INVALIDARG.into());
        }
        buffer.SetCurrentLength(buffer_2d.GetContiguousLength()?)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        let now = MFGetSystemTime();
        sample.SetSampleTime(now)?;
        sample.SetSampleDuration(10_000_000 / i64::from(fps))?;
        if let Some(token) = &token {
            sample.SetUnknown(&MFSampleExtension_Token, token)?;
        }

        let mut state = lock(&shared.state);
        if !stop.load(SeqCst) && !state.shut_down && state.state == MF_STREAM_STATE_RUNNING {
            state.last_deliver = picked;
            shared.queue.QueueEventParamUnk(
                MEMediaSample.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &sample,
            )?;
        }
    }
    Ok(())
}

/// The event generator methods of both objects forward to their event queue.
macro_rules! event_generator {
    ($object:ty, $($queue:ident).+) => {
        impl IMFMediaEventGenerator_Impl for $object {
            fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
                // SAFETY: forwarding the caller's arguments.
                unsafe { self.$($queue).+.GetEvent(flags.0) }
            }

            fn BeginGetEvent(&self, callback: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
                // SAFETY: as above.
                unsafe { self.$($queue).+.BeginGetEvent(callback.as_ref(), state.as_ref()) }
            }

            fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
                // SAFETY: as above.
                unsafe { self.$($queue).+.EndGetEvent(result.as_ref()) }
            }

            fn QueueEvent(&self, event: u32, extended: *const GUID, status: HRESULT, value: *const PROPVARIANT) -> Result<()> {
                // SAFETY: as above, the queue checks the pointers.
                unsafe { self.$($queue).+.QueueEventParamVar(event, extended, status, value) }
            }
        }
    };
}

event_generator!(Stream_Impl, shared.queue);
event_generator!(Source_Impl, queue);

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        let mut state = self.state();
        let parent = state.parent;
        if state.shut_down || parent.is_null() {
            return Err(MF_E_SHUTDOWN.into());
        }
        // SAFETY: `parent` is cleared under this lock before the source is
        // freed, so its memory is there while we hold it.
        unsafe {
            let vtable = *parent.cast::<*const IUnknown_Vtbl>();
            // A count of 1 means it was 0: the last reference is gone and the
            // source is waiting for this lock in its Drop (the C++ version
            // handed it out anyway and freed it twice).
            if ((*vtable).AddRef)(parent) == 1 {
                // The next call would count to 2.
                state.parent = std::ptr::null_mut();
                return Err(MF_E_SHUTDOWN.into());
            }
            Ok(IMFMediaSource::from_raw(parent))
        }
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        if self.state().shut_down {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(self.descriptor.clone())
    }

    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        {
            let mut state = self.state();
            if state.shut_down {
                return Err(MF_E_SHUTDOWN.into());
            }
            if state.state != MF_STREAM_STATE_RUNNING {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            state.tokens.push_back(token.as_ref().cloned());
        }
        self.shared.wake.notify_one();
        Ok(())
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, requested: MF_STREAM_STATE) -> Result<()> {
        {
            let mut state = self.state();
            if state.shut_down {
                return Err(MF_E_SHUTDOWN.into());
            }
            if requested == state.state {
                return Ok(());
            }
            if requested == MF_STREAM_STATE_PAUSED {
                if state.state != MF_STREAM_STATE_RUNNING {
                    return Err(MF_E_INVALID_STATE_TRANSITION.into());
                }
                state.state = requested;
                return Ok(());
            }
        }
        match requested {
            MF_STREAM_STATE_RUNNING => self.start(None),
            MF_STREAM_STATE_STOPPED => self.stop(),
            _ => Err(E_INVALIDARG.into()),
        }
    }

    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(self.state().state)
    }
}

/// Neither object has kernel streaming properties.
macro_rules! no_ks_control {
    ($object:ty) => {
        impl IKsControl_Impl for $object {
            fn KsProperty(
                &self,
                _: *const KSIDENTIFIER,
                _: u32,
                _: *mut c_void,
                _: u32,
                _: *mut u32,
            ) -> Result<()> {
                not_supported()
            }

            fn KsMethod(
                &self,
                _: *const KSIDENTIFIER,
                _: u32,
                _: *mut c_void,
                _: u32,
                _: *mut u32,
            ) -> Result<()> {
                not_supported()
            }

            fn KsEvent(
                &self,
                _: *const KSIDENTIFIER,
                _: u32,
                _: *mut c_void,
                _: u32,
                _: *mut u32,
            ) -> Result<()> {
                not_supported()
            }
        }
    };
}

no_ks_control!(Stream_Impl);
no_ks_control!(Source_Impl);

// ---------------------------------------------------------------------------
// MediaSource

/// The source's lock is recursive, like the C++ version's.
struct RecursiveLock(Box<UnsafeCell<CRITICAL_SECTION>>);

struct RecursiveGuard<'a>(&'a RecursiveLock);

impl RecursiveLock {
    fn new() -> Self {
        let section = Box::new(UnsafeCell::new(CRITICAL_SECTION::default()));
        // SAFETY: the box keeps the section at one address until Drop.
        unsafe { InitializeCriticalSection(section.get()) };
        Self(section)
    }

    fn lock(&self) -> RecursiveGuard<'_> {
        // SAFETY: initialized in `new`.
        unsafe { EnterCriticalSection(self.0.get()) };
        RecursiveGuard(self)
    }
}

impl Drop for RecursiveLock {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`, and no guard borrows it any more.
        unsafe { DeleteCriticalSection(self.0.get()) };
    }
}

impl Drop for RecursiveGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: this thread entered the section when the guard was made.
        unsafe { LeaveCriticalSection(self.0.0.get()) };
    }
}

/// Media Foundation stays started while this exists.
struct Platform;

impl Platform {
    fn start() -> Result<Self> {
        // SAFETY: paired with MFShutdown in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE)? };
        Ok(Self)
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        // SAFETY: MFStartup succeeded.
        _ = unsafe { MFShutdown() };
    }
}

#[implement(
    IMFMediaSourceEx,
    IMFGetService,
    IKsControl,
    IMFSampleAllocatorControl,
    Agile = false
)]
struct Source {
    lock: RecursiveLock,
    shut_down: AtomicBool,
    stream_announced: AtomicBool,
    attributes: IMFAttributes,
    queue: IMFMediaEventQueue,
    presentation: IMFPresentationDescriptor,
    stream: Mutex<Option<ComObject<Stream>>>,
    // Dropped after the objects above.
    _platform: Platform,
    _live: Live,
}

// SAFETY: the Media Foundation objects are free threaded, the rest is guarded.
unsafe impl Send for Source {}
// SAFETY: as above.
unsafe impl Sync for Source {}

impl Source {
    fn create(activation: &IMFAttributes, camera: usize) -> Result<IMFMediaSourceEx> {
        let platform = Platform::start()?;
        let mut attributes = None;
        // SAFETY: plain Media Foundation calls with valid arguments.
        let (attributes, queue, stream, presentation) = unsafe {
            MFCreateAttributes(&mut attributes, 4)?;
            let attributes: IMFAttributes =
                attributes.ok_or(windows::core::Error::from(E_POINTER))?;
            _ = activation.CopyAllItems(&attributes);
            let queue = MFCreateEventQueue()?;
            let stream = Stream::create(camera)?;
            let presentation =
                MFCreatePresentationDescriptor(Some(&[Some(stream.descriptor.clone())]))?;
            presentation.SelectStream(0)?;
            (attributes, queue, stream, presentation)
        };
        let source: IMFMediaSourceEx = ComObject::new(Self {
            lock: RecursiveLock::new(),
            shut_down: AtomicBool::new(false),
            stream_announced: AtomicBool::new(false),
            attributes,
            queue,
            presentation,
            stream: Mutex::new(Some(stream.clone())),
            _platform: platform,
            _live: Live::new(),
        })
        .into_interface();
        // Not a reference: the stream must not keep its source alive.
        stream.state().parent = source.cast::<IMFMediaSource>()?.as_raw();
        Ok(source)
    }

    /// The stream, unless the source is shut down.
    fn stream(&self) -> Result<ComObject<Stream>> {
        lock(&self.stream)
            .clone()
            .ok_or_else(|| MF_E_SHUTDOWN.into())
    }

    fn check_shutdown(&self) -> Result<()> {
        if self.shut_down.load(SeqCst) {
            Err(MF_E_SHUTDOWN.into())
        } else {
            Ok(())
        }
    }

    fn shut_down(&self) {
        let _guard = self.lock.lock();
        if self.shut_down.swap(true, SeqCst) {
            return;
        }
        let stream = lock(&self.stream).take();
        if let Some(stream) = &stream {
            stream.shutdown();
        }
        // SAFETY: the queue is alive.
        _ = unsafe { self.queue.Shutdown() };
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.shut_down();
    }
}

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        let _guard = self.lock.lock();
        self.check_shutdown()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        let _guard = self.lock.lock();
        self.check_shutdown()?;
        // SAFETY: the descriptor is alive.
        unsafe { self.presentation.Clone() }
    }

    fn Start(
        &self,
        descriptor: Ref<IMFPresentationDescriptor>,
        time_format: *const GUID,
        position: *const PROPVARIANT,
    ) -> Result<()> {
        let Some(descriptor) = descriptor.as_ref() else {
            return Err(E_INVALIDARG.into());
        };
        if position.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: null or a GUID of the caller.
        if unsafe { time_format.as_ref() }.is_some_and(|f| *f != GUID::zeroed()) {
            return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
        }

        let _guard = self.lock.lock();
        self.check_shutdown()?;
        let stream = self.stream()?;
        let mut result = Ok(());
        // SAFETY: calls on live objects; `position` is a non-null PROPVARIANT of the caller.
        unsafe {
            for i in 0..descriptor.GetStreamDescriptorCount()? {
                let (mut selected, mut sd) = (BOOL(0), None);
                descriptor.GetStreamDescriptorByIndex(i, &mut selected, &mut sd)?;
                let sd: IMFStreamDescriptor = sd.ok_or(windows::core::Error::from(E_POINTER))?;
                if sd.GetStreamIdentifier().unwrap_or(0) != 0 {
                    continue;
                }
                if selected.as_bool() {
                    let current = sd
                        .GetMediaTypeHandler()
                        .and_then(|h| h.GetCurrentMediaType())
                        .ok();
                    let event = if self.stream_announced.swap(true, SeqCst) {
                        MEUpdatedStream
                    } else {
                        MENewStream
                    };
                    let object: IMFMediaStream = stream.to_interface::<IMFMediaStream2>().into();
                    _ = self.queue.QueueEventParamUnk(
                        event.0 as u32,
                        &GUID::zeroed(),
                        S_OK,
                        &object,
                    );
                    result = stream.start(current.as_ref());
                } else {
                    _ = stream.stop();
                }
            }
            let status = result.as_ref().map_or_else(|e| e.code(), |()| S_OK);
            _ = self.queue.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                status,
                position,
            );
        }
        result
    }

    fn Stop(&self) -> Result<()> {
        let _guard = self.lock.lock();
        self.check_shutdown()?;
        _ = self.stream()?.stop();
        // SAFETY: an event without a value.
        unsafe {
            self.queue.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                std::ptr::null(),
            )
        }
    }

    fn Pause(&self) -> Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> Result<()> {
        self.shut_down();
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        let _guard = self.lock.lock();
        self.check_shutdown()?;
        Ok(self.attributes.clone())
    }

    fn GetStreamAttributes(&self, stream_id: u32) -> Result<IMFAttributes> {
        let _guard = self.lock.lock();
        self.check_shutdown()?;
        if stream_id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        self.stream()?.descriptor.cast()
    }

    fn SetD3DManager(&self, _: Ref<IUnknown>) -> Result<()> {
        Ok(()) // samples are produced in system memory
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

impl IMFSampleAllocatorControl_Impl for Source_Impl {
    fn SetDefaultAllocator(&self, _: u32, _: Ref<IUnknown>) -> Result<()> {
        Ok(())
    }

    fn GetAllocatorUsage(
        &self,
        output: u32,
        input: *mut u32,
        usage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        if input.is_null() || usage.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: not null, and COM callers pass writable pointers.
        unsafe {
            input.write(output);
            usage.write(MFSampleAllocatorUsage_UsesCustomAllocator);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Activator

/// The class registered for a camera. The frame server creates one and calls
/// ActivateObject to get the media source.
#[implement(IMFActivate, Agile = false)]
struct Activator {
    camera: usize,
    attributes: IMFAttributes,
    source: Mutex<Option<IMFMediaSourceEx>>,
    _live: Live,
}

// SAFETY: the attribute store and the source are free threaded.
unsafe impl Send for Activator {}
// SAFETY: as above.
unsafe impl Sync for Activator {}

pub fn activator(camera: usize) -> Result<IMFActivate> {
    let mut attributes = None;
    // SAFETY: the out pointer is valid.
    unsafe { MFCreateAttributes(&mut attributes, 4)? };
    let attributes = attributes.ok_or(windows::core::Error::from(E_POINTER))?;
    Ok(Activator {
        camera,
        attributes,
        source: Mutex::new(None),
        _live: Live::new(),
    }
    .into())
}

impl IMFActivate_Impl for Activator_Impl {
    fn ActivateObject(&self, iid: *const GUID, object: *mut *mut c_void) -> Result<()> {
        if object.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: not null, and COM callers pass a writable pointer.
        unsafe { object.write(std::ptr::null_mut()) };
        let mut slot = lock(&self.source);
        let source = match &*slot {
            Some(source) => source.clone(),
            None => slot
                .insert(Source::create(&self.attributes, self.camera)?)
                .clone(),
        };
        drop(slot);
        // SAFETY: `object` was checked above, QueryInterface checks `iid`.
        unsafe { source.query(iid, object).ok() }
    }

    fn ShutdownObject(&self) -> Result<()> {
        let source = lock(&self.source).take();
        if let Some(source) = source {
            // SAFETY: the source is alive.
            _ = unsafe { source.Shutdown() };
        }
        Ok(())
    }

    fn DetachObject(&self) -> Result<()> {
        let source = lock(&self.source).take();
        drop(source);
        Ok(())
    }
}

// IMFAttributes, forwarded to the attribute store with the caller's pointers
// untouched, so that every HRESULT is the store's own.
macro_rules! forward {
    ($self:ident.$method:ident($($argument:expr),*)) => {
        // SAFETY: the method of a live object, with the arguments of our caller.
        unsafe {
            (Interface::vtable(&$self.attributes).$method)(Interface::as_raw(&$self.attributes), $($argument),*).ok()
        }
    };
}

macro_rules! fetch {
    ($self:ident.$method:ident($($argument:expr),*)) => {{
        let mut value = Default::default();
        forward!($self.$method($($argument,)* &mut value))?;
        Ok(value)
    }};
}

fn raw<T: Interface>(object: Option<&T>) -> *mut c_void {
    object.map_or(std::ptr::null_mut(), Interface::as_raw)
}

impl IMFAttributes_Impl for Activator_Impl {
    fn GetItem(&self, key: *const GUID, value: *mut PROPVARIANT) -> Result<()> {
        forward!(self.GetItem(key, value))
    }
    fn GetItemType(&self, key: *const GUID) -> Result<MF_ATTRIBUTE_TYPE> {
        fetch!(self.GetItemType(key))
    }
    fn CompareItem(&self, key: *const GUID, value: *const PROPVARIANT) -> Result<BOOL> {
        fetch!(self.CompareItem(key, value))
    }
    fn Compare(&self, theirs: Ref<IMFAttributes>, how: MF_ATTRIBUTES_MATCH_TYPE) -> Result<BOOL> {
        fetch!(self.Compare(raw(theirs.as_ref()), how))
    }
    fn GetUINT32(&self, key: *const GUID) -> Result<u32> {
        fetch!(self.GetUINT32(key))
    }
    fn GetUINT64(&self, key: *const GUID) -> Result<u64> {
        fetch!(self.GetUINT64(key))
    }
    fn GetDouble(&self, key: *const GUID) -> Result<f64> {
        fetch!(self.GetDouble(key))
    }
    fn GetGUID(&self, key: *const GUID) -> Result<GUID> {
        fetch!(self.GetGUID(key))
    }
    fn GetStringLength(&self, key: *const GUID) -> Result<u32> {
        fetch!(self.GetStringLength(key))
    }
    fn GetString(&self, key: *const GUID, value: PWSTR, size: u32, length: *mut u32) -> Result<()> {
        forward!(self.GetString(key, value, size, length))
    }
    fn GetAllocatedString(
        &self,
        key: *const GUID,
        value: *mut PWSTR,
        length: *mut u32,
    ) -> Result<()> {
        forward!(self.GetAllocatedString(key, value, length))
    }
    fn GetBlobSize(&self, key: *const GUID) -> Result<u32> {
        fetch!(self.GetBlobSize(key))
    }
    fn GetBlob(&self, key: *const GUID, buffer: *mut u8, size: u32, blob: *mut u32) -> Result<()> {
        forward!(self.GetBlob(key, buffer, size, blob))
    }
    fn GetAllocatedBlob(
        &self,
        key: *const GUID,
        buffer: *mut *mut u8,
        size: *mut u32,
    ) -> Result<()> {
        forward!(self.GetAllocatedBlob(key, buffer, size))
    }
    fn GetUnknown(
        &self,
        key: *const GUID,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        forward!(self.GetUnknown(key, iid, object))
    }
    fn SetItem(&self, key: *const GUID, value: *const PROPVARIANT) -> Result<()> {
        forward!(self.SetItem(key, value))
    }
    fn DeleteItem(&self, key: *const GUID) -> Result<()> {
        forward!(self.DeleteItem(key))
    }
    fn DeleteAllItems(&self) -> Result<()> {
        forward!(self.DeleteAllItems())
    }
    fn SetUINT32(&self, key: *const GUID, value: u32) -> Result<()> {
        forward!(self.SetUINT32(key, value))
    }
    fn SetUINT64(&self, key: *const GUID, value: u64) -> Result<()> {
        forward!(self.SetUINT64(key, value))
    }
    fn SetDouble(&self, key: *const GUID, value: f64) -> Result<()> {
        forward!(self.SetDouble(key, value))
    }
    fn SetGUID(&self, key: *const GUID, value: *const GUID) -> Result<()> {
        forward!(self.SetGUID(key, value))
    }
    fn SetString(&self, key: *const GUID, value: &PCWSTR) -> Result<()> {
        forward!(self.SetString(key, *value))
    }
    fn SetBlob(&self, key: *const GUID, buffer: *const u8, size: u32) -> Result<()> {
        forward!(self.SetBlob(key, buffer, size))
    }
    fn SetUnknown(&self, key: *const GUID, value: Ref<IUnknown>) -> Result<()> {
        forward!(self.SetUnknown(key, raw(value.as_ref())))
    }
    fn LockStore(&self) -> Result<()> {
        forward!(self.LockStore())
    }
    fn UnlockStore(&self) -> Result<()> {
        forward!(self.UnlockStore())
    }
    fn GetCount(&self) -> Result<u32> {
        fetch!(self.GetCount())
    }
    fn GetItemByIndex(&self, index: u32, key: *mut GUID, value: *mut PROPVARIANT) -> Result<()> {
        forward!(self.GetItemByIndex(index, key, value))
    }
    fn CopyAllItems(&self, destination: Ref<IMFAttributes>) -> Result<()> {
        forward!(self.CopyAllItems(raw(destination.as_ref())))
    }
}
