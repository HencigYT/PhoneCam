//! camera2 through JNI: the constrained high-speed mode (60 fps on many phones) only exists there.

use crate::config::{self, FACING_FRONT, Range, Size, Stream};
use crate::encoder::{Encoder, Output};
use crate::java::{self, Object, call, java};
use crate::lang::t;
use jni::objects::{JClass, JFloatArray, JIntArray, JObject, JObjectArray};
use jni::strings::JNIStr;
use jni::sys::{jint, jlong};
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const HIGH_SPEED_CAPABILITY: i32 = 9;
const MULTI_CAMERA_CAPABILITY: i32 = 11;

/// The thread the camera callbacks run on, for the whole life of the app.
struct Thread {
    handler: Object,
    executor: Object,
    /// The class of `Callbacks`, only reachable through the app's own class loader.
    callbacks: jni::refs::Global<JClass<'static>>,
}

struct Session {
    generation: u64,
    stream: Stream,
    preview: Object,
    encoder: Encoder,
    device: Option<Object>,
    capture: Option<Object>,
    request: Option<Object>,
    torch: bool,
    zoom: f32,
    focus_reset: Option<Instant>,
}

static THREAD: OnceLock<Thread> = OnceLock::new();
static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static ERROR: Mutex<Option<String>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Wakes the UI: a preview frame arrived or something failed.
static WAKE: OnceLock<eframe::egui::Context> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn set_waker(ctx: eframe::egui::Context) {
    _ = WAKE.set(ctx);
}

fn wake() {
    if let Some(ctx) = WAKE.get() {
        ctx.request_repaint();
    }
}

pub fn report(message: String) {
    log::error!("{message}");
    *lock(&ERROR) = Some(message);
    wake();
}

pub fn take_error() -> Option<String> {
    lock(&ERROR).take()
}

fn thread() -> Result<&'static Thread, String> {
    if let Some(thread) = THREAD.get() {
        return Ok(thread);
    }
    let thread = java(|env, activity| {
        let name = env.new_string("camera")?;
        let thread = env.new_object(
            jni_str!("android/os/HandlerThread"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::from(&name)],
        )?;
        call!(env, &thread, "start", "()V")?;
        let looper = call!(env, &thread, "getLooper", "()Landroid/os/Looper;")?.l()?;
        let handler = env.new_object(
            jni_str!("android/os/Handler"),
            jni_sig!("(Landroid/os/Looper;)V"),
            &[JValue::from(&looper)],
        )?;
        let callbacks = env.get_object_class(activity)?;
        let executor = env
            .call_static_method(
                &callbacks,
                jni_str!("executor"),
                jni_sig!("(Landroid/os/Handler;)Ljava/util/concurrent/Executor;"),
                &[JValue::from(&handler)],
            )?
            .l()?;
        Ok(Thread {
            handler: env.new_global_ref(&handler)?,
            executor: env.new_global_ref(&executor)?,
            callbacks: env.new_global_ref(&callbacks)?,
        })
    })?;
    Ok(THREAD.get_or_init(|| thread))
}

/// The camera thread's handler and a listener that wakes the UI for each preview frame.
pub fn frame_listener() -> Result<(Object, &'static Object), String> {
    let thread = thread()?;
    let listener = java(|env, _| {
        let listener = env
            .call_static_method(
                &thread.callbacks,
                jni_str!("frames"),
                jni_sig!("()Landroid/graphics/SurfaceTexture$OnFrameAvailableListener;"),
                &[],
            )?
            .l()?;
        env.new_global_ref(&listener)
    })?;
    Ok((listener, &thread.handler))
}

/// # Safety note
/// Only Java calls this, with the signature declared in `Callbacks.java`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_hu_phonecam_Callbacks_event<'a>(
    mut env: EnvUnowned<'a>,
    _class: JClass<'a>,
    generation: jlong,
    what: jint,
    object: JObject<'a>,
    code: jint,
) {
    // `with_env` also stops panics from unwinding into Java.
    env.with_env(|env| -> jni::errors::Result<()> {
        match what {
            6 => {
                wake();
                return Ok(());
            }
            7 | 8 => {
                crate::app::lifecycle(what == 8);
                return Ok(());
            }
            _ => {}
        }
        let object = env.new_global_ref(&object)?;
        on_event(generation as u64, what, object, code);
        Ok(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>()
}

fn close(object: &Object) {
    java::best_effort("close", |env, _| {
        call!(env, object.as_obj(), "close", "()V")?.v()
    });
}

fn on_event(generation: u64, what: i32, object: Object, code: i32) {
    let mut session = lock(&SESSION);
    let current = session.as_mut().filter(|s| s.generation == generation);
    match (what, current) {
        // onOpened
        (1, Some(s)) => {
            s.device = Some(object);
            if let Err(e) = create_session(s) {
                report(format!(
                    "{}{e}",
                    t("Kamera indítási hiba: ", "Camera start error: ")
                ));
            }
        }
        // onDisconnected and onError
        (2 | 3, current) => {
            close(&object);
            if current.is_some() {
                report(if what == 2 {
                    t(
                        "A kamerát egy másik alkalmazás elvette",
                        "Another app took the camera",
                    )
                    .to_string()
                } else {
                    format!("{}{code})", t("Kamera hiba (", "Camera error ("))
                });
            }
        }
        // onConfigured
        (4, Some(s)) => {
            s.capture = Some(object);
            if let Err(e) = start_requests(s) {
                report(format!(
                    "{}{e}",
                    t("Kamera session hiba: ", "Camera session error: ")
                ));
            }
        }
        // onConfigureFailed
        (5, Some(_)) => report(
            t(
                "Ezt a felbontás/fps párost a kamera nem támogatja",
                "The camera does not support this resolution/fps",
            )
            .to_string(),
        ),
        // Too late, a newer camera has taken over.
        _ => close(&object),
    }
}

/// Opens the camera and streams into the encoder and `preview` until `stop`.
pub fn start(stream: Stream, preview: &Object, torch: bool, zoom: f32, output: Output) {
    stop();
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let thread = match thread() {
        Ok(thread) => thread,
        Err(e) => return report(format!("{}{e}", t("Kamera hiba: ", "Camera error: "))),
    };
    let encoder = match Encoder::start(&stream, output) {
        Ok(encoder) => encoder,
        Err(e) => return report(format!("{}{e}", t("Kódoló hiba: ", "Encoder error: "))),
    };
    let preview = match java(|env, _| env.new_global_ref(preview.as_obj())) {
        Ok(preview) => preview,
        Err(e) => return report(e),
    };
    let id = stream.camera.id.clone();
    let (min, max) = stream.camera.zoom;
    let torch = torch && stream.camera.flash;
    // Stored before opening: the callback may come at once.
    *lock(&SESSION) = Some(Session {
        generation,
        stream,
        preview,
        encoder,
        device: None,
        capture: None,
        request: None,
        torch,
        zoom: zoom.clamp(min, max.max(min)),
        focus_reset: None,
    });
    let opened = java(|env, activity| {
        let manager = java::service(env, activity, "camera")?;
        let callback = env
            .call_static_method(
                &thread.callbacks,
                jni_str!("camera"),
                jni_sig!("(J)Landroid/hardware/camera2/CameraDevice$StateCallback;"),
                &[JValue::from(generation as i64)],
            )?
            .l()?;
        let id = env.new_string(&id)?;
        call!(
            env,
            &manager,
            "openCamera",
            "(Ljava/lang/String;Landroid/hardware/camera2/CameraDevice$StateCallback;Landroid/os/Handler;)V",
            &id,
            &callback,
            thread.handler.as_obj()
        )?
        .v()
    });
    if let Err(e) = opened {
        report(format!("{}{e}", t("Kamera hiba: ", "Camera error: ")));
    }
}

pub fn stop() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    // Taken out first: closing joins the encoder thread, which may be asking for a key frame.
    let session = lock(&SESSION).take();
    let Some(session) = session else { return };
    if let Some(capture) = &session.capture {
        close(capture);
    }
    if let Some(device) = &session.device {
        close(device);
    }
    drop(session.encoder);
}

pub fn request_key_frame() {
    if let Some(s) = &*lock(&SESSION) {
        s.encoder.request_key_frame();
    }
}

/// Frames encoded since the last call.
pub fn take_encoded_frames() -> u32 {
    lock(&SESSION)
        .as_ref()
        .map_or(0, |s| s.encoder.take_frames())
}

fn create_session(s: &mut Session) -> Result<(), String> {
    let thread = thread()?;
    let device = s.device.as_ref().ok_or("no camera")?;
    java(|env, _| {
        let list = env.new_object(jni_str!("java/util/ArrayList"), jni_sig!("()V"), &[])?;
        for surface in [s.preview.as_obj(), s.encoder.surface().as_obj()] {
            let output = env.new_object(
                jni_str!("android/hardware/camera2/params/OutputConfiguration"),
                jni_sig!("(Landroid/view/Surface;)V"),
                &[JValue::from(surface)],
            )?;
            call!(env, &list, "add", "(Ljava/lang/Object;)Z", &output)?;
        }
        let callback = env
            .call_static_method(
                &thread.callbacks,
                jni_str!("session"),
                jni_sig!("(J)Landroid/hardware/camera2/CameraCaptureSession$StateCallback;"),
                &[JValue::from(s.generation as i64)],
            )?
            .l()?;
        // SESSION_REGULAR = 0, SESSION_HIGH_SPEED = 1
        let config = env.new_object(
            jni_str!("android/hardware/camera2/params/SessionConfiguration"),
            jni_sig!("(ILjava/util/List;Ljava/util/concurrent/Executor;Landroid/hardware/camera2/CameraCaptureSession$StateCallback;)V"),
            &[
                JValue::from(i32::from(s.stream.high_speed)),
                JValue::from(&list),
                JValue::from(thread.executor.as_obj()),
                JValue::from(&callback),
            ],
        )?;
        call!(
            env,
            device.as_obj(),
            "createCaptureSession",
            "(Landroid/hardware/camera2/params/SessionConfiguration;)V",
            &config
        )?
        .v()
    })
}

/// Sets `CaptureRequest.<key>`.
fn set(env: &mut Env, request: &JObject, key: &JNIStr, value: &JObject) -> jni::errors::Result<()> {
    let key = env
        .get_static_field(
            jni_str!("android/hardware/camera2/CaptureRequest"),
            key,
            jni_sig!("Landroid/hardware/camera2/CaptureRequest$Key;"),
        )?
        .l()?;
    call!(
        env,
        request,
        "set",
        "(Landroid/hardware/camera2/CaptureRequest$Key;Ljava/lang/Object;)V",
        &key,
        value
    )?
    .v()
}

fn integer<'a>(env: &mut Env<'a>, value: i32) -> jni::errors::Result<JObject<'a>> {
    env.call_static_method(
        jni_str!("java/lang/Integer"),
        jni_str!("valueOf"),
        jni_sig!("(I)Ljava/lang/Integer;"),
        &[JValue::from(value)],
    )?
    .l()
}

fn set_int(env: &mut Env, request: &JObject, key: &JNIStr, value: i32) -> jni::errors::Result<()> {
    let value = integer(env, value)?;
    set(env, request, key, &value)
}

/// Autofocus that follows the picture.
fn set_auto_focus(env: &mut Env, request: &JObject, stream: &Stream) -> jni::errors::Result<()> {
    if stream.camera.continuous_af {
        // CONTROL_AF_MODE_CONTINUOUS_VIDEO
        set_int(env, request, jni_str!("CONTROL_AF_MODE"), 3)?;
    }
    Ok(())
}

/// Zoom and torch.
fn set_live(
    env: &mut Env,
    request: &JObject,
    stream: &Stream,
    torch: bool,
    zoom: f32,
) -> jni::errors::Result<()> {
    if stream.camera.zoom.1 > stream.camera.zoom.0 {
        let value = env
            .call_static_method(
                jni_str!("java/lang/Float"),
                jni_str!("valueOf"),
                jni_sig!("(F)Ljava/lang/Float;"),
                &[JValue::from(zoom)],
            )?
            .l()?;
        set(env, request, jni_str!("CONTROL_ZOOM_RATIO"), &value)?;
    }
    if stream.camera.flash {
        // FLASH_MODE_TORCH = 2, FLASH_MODE_OFF = 0
        set_int(
            env,
            request,
            jni_str!("FLASH_MODE"),
            if torch { 2 } else { 0 },
        )?;
    }
    Ok(())
}

fn start_requests(s: &mut Session) -> Result<(), String> {
    let device = s.device.as_ref().ok_or("no camera")?;
    let request = java(|env, _| {
        // TEMPLATE_RECORD
        let request = call!(
            env,
            device.as_obj(),
            "createCaptureRequest",
            "(I)Landroid/hardware/camera2/CaptureRequest$Builder;",
            3
        )?
        .l()?;
        for surface in [s.preview.as_obj(), s.encoder.surface().as_obj()] {
            call!(
                env,
                &request,
                "addTarget",
                "(Landroid/view/Surface;)V",
                surface
            )?;
        }
        let (low, high) = s.stream.fps_range;
        let (low, high) = (integer(env, low as i32)?, integer(env, high as i32)?);
        let range = env.new_object(
            jni_str!("android/util/Range"),
            jni_sig!("(Ljava/lang/Comparable;Ljava/lang/Comparable;)V"),
            &[JValue::from(&low), JValue::from(&high)],
        )?;
        set(
            env,
            &request,
            jni_str!("CONTROL_AE_TARGET_FPS_RANGE"),
            &range,
        )?;
        if !s.stream.high_speed {
            set_int(
                env,
                &request,
                jni_str!("CONTROL_VIDEO_STABILIZATION_MODE"),
                i32::from(s.stream.stabilization),
            )?;
            if s.stream.camera.ois {
                set_int(
                    env,
                    &request,
                    jni_str!("LENS_OPTICAL_STABILIZATION_MODE"),
                    1,
                )?;
            }
        }
        set_auto_focus(env, &request, &s.stream)?;
        set_live(env, &request, &s.stream, s.torch, s.zoom)?;
        env.new_global_ref(&request)
    })?;
    s.request = Some(request);
    send(s, true)
}

/// Sends the request as the repeating one, or once.
fn send(s: &Session, repeating: bool) -> Result<(), String> {
    let (Some(capture), Some(request)) = (&s.capture, &s.request) else {
        return Ok(());
    };
    let thread = thread()?;
    let handler = thread.handler.as_obj();
    java(|env, _| {
        let built = call!(
            env,
            request.as_obj(),
            "build",
            "()Landroid/hardware/camera2/CaptureRequest;"
        )?
        .l()?;
        let none = JObject::null();
        if s.stream.high_speed {
            let list = call!(
                env,
                capture.as_obj(),
                "createHighSpeedRequestList",
                "(Landroid/hardware/camera2/CaptureRequest;)Ljava/util/List;",
                &built
            )?
            .l()?;
            let name = if repeating {
                jni_str!("setRepeatingBurst")
            } else {
                jni_str!("captureBurst")
            };
            env.call_method(
                capture.as_obj(),
                name,
                jni_sig!("(Ljava/util/List;Landroid/hardware/camera2/CameraCaptureSession$CaptureCallback;Landroid/os/Handler;)I"),
                &[JValue::from(&list), JValue::from(&none), JValue::from(handler)],
            )?;
        } else {
            let name = if repeating {
                jni_str!("setRepeatingRequest")
            } else {
                jni_str!("capture")
            };
            env.call_method(
                capture.as_obj(),
                name,
                jni_sig!("(Landroid/hardware/camera2/CaptureRequest;Landroid/hardware/camera2/CameraCaptureSession$CaptureCallback;Landroid/os/Handler;)I"),
                &[JValue::from(&built), JValue::from(&none), JValue::from(handler)],
            )?;
        }
        Ok(())
    })
}

/// Changes the running request and sends it.
fn update(s: &Session, change: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<()>) {
    let Some(request) = &s.request else { return };
    let result = java(|env, _| change(env, request.as_obj())).and_then(|()| send(s, true));
    if let Err(e) = result {
        log::warn!("camera update: {e}");
    }
}

/// Zoom (clamped to what the camera can) and torch, live.
pub fn set_torch_and_zoom(torch: bool, zoom: f32) {
    if let Some(s) = &mut *lock(&SESSION) {
        let (min, max) = s.stream.camera.zoom;
        s.torch = torch && s.stream.camera.flash;
        s.zoom = zoom.clamp(min, max.max(min));
        update(s, |env, request| {
            set_live(env, request, &s.stream, s.torch, s.zoom)
        });
    }
}

fn trigger_focus(s: &Session, trigger: i32) {
    let Some(request) = &s.request else { return };
    let result = java(|env, _| {
        set_int(
            env,
            request.as_obj(),
            jni_str!("CONTROL_AF_TRIGGER"),
            trigger,
        )
    })
    .and_then(|()| send(s, false))
    // CONTROL_AF_TRIGGER_IDLE, so the repeating request does not trigger again.
    .and_then(|()| {
        java(|env, _| set_int(env, request.as_obj(), jni_str!("CONTROL_AF_TRIGGER"), 0))
    });
    if let Err(e) = result {
        log::warn!("focus: {e}");
    }
}

fn set_regions(
    env: &mut Env,
    request: &JObject,
    camera: &config::Camera,
    rect: [i32; 4],
    weight: i32,
) -> jni::errors::Result<()> {
    let class = env.find_class(jni_str!(
        "android/hardware/camera2/params/MeteringRectangle"
    ))?;
    let [left, top, right, bottom] = rect;
    let region = env.new_object(
        &class,
        jni_sig!("(IIIII)V"),
        &[
            left,
            top,
            (right - left).max(0),
            (bottom - top).max(0),
            weight,
        ]
        .map(JValue::from),
    )?;
    let regions = env.new_object_array(1, &class, &region)?;
    if camera.max_af > 0 {
        set(env, request, jni_str!("CONTROL_AF_REGIONS"), &regions)?;
    }
    if camera.max_ae > 0 {
        set(env, request, jni_str!("CONTROL_AE_REGIONS"), &regions)?;
    }
    Ok(())
}

/// Focuses and meters around a tap; `point` is 0..=1 in sensor coordinates.
pub fn focus(point: (f32, f32)) {
    let mut session = lock(&SESSION);
    let Some(s) = session.as_mut() else { return };
    let camera = &s.stream.camera;
    let Some(area) = camera.active_array else {
        return;
    };
    if camera.max_af <= 0 && camera.max_ae <= 0 {
        return;
    }
    let rect = config::focus_rect(point, area, s.zoom);
    // One below MeteringRectangle.METERING_WEIGHT_MAX.
    update(s, |env, request| {
        set_regions(env, request, &s.stream.camera, rect, 999)?;
        // CONTROL_AF_MODE_AUTO
        set_int(env, request, jni_str!("CONTROL_AF_MODE"), 1)
    });
    // CONTROL_AF_TRIGGER_START
    trigger_focus(s, 1);
    update(s, |_, _| Ok(()));
    s.focus_reset = Some(Instant::now() + Duration::from_secs(5));
}

/// Back to automatic focus five seconds after a tap.
pub fn tick() {
    let mut session = lock(&SESSION);
    let Some(s) = session
        .as_mut()
        .filter(|s| s.focus_reset.is_some_and(|at| at <= Instant::now()))
    else {
        return;
    };
    s.focus_reset = None;
    update(s, |env, request| {
        set_regions(env, request, &s.stream.camera, [0; 4], 0)
    });
    // CONTROL_AF_TRIGGER_CANCEL
    trigger_focus(s, 2);
    update(s, |env, request| set_auto_focus(env, request, &s.stream));
}

/// `characteristics.get(CameraCharacteristics.<key>)`, null if the camera does not say.
fn characteristic<'a>(
    env: &mut Env<'a>,
    all: &JObject,
    key: &JNIStr,
) -> jni::errors::Result<JObject<'a>> {
    let key = env
        .get_static_field(
            jni_str!("android/hardware/camera2/CameraCharacteristics"),
            key,
            jni_sig!("Landroid/hardware/camera2/CameraCharacteristics$Key;"),
        )?
        .l()?;
    call!(
        env,
        all,
        "get",
        "(Landroid/hardware/camera2/CameraCharacteristics$Key;)Ljava/lang/Object;",
        &key
    )?
    .l()
}

fn int_value(env: &mut Env, boxed: &JObject) -> jni::errors::Result<Option<i32>> {
    if boxed.is_null() {
        return Ok(None);
    }
    Ok(Some(call!(env, boxed, "intValue", "()I")?.i()?))
}

fn number(env: &mut Env, all: &JObject, key: &JNIStr) -> jni::errors::Result<Option<i32>> {
    let value = characteristic(env, all, key)?;
    int_value(env, &value)
}

fn ints(env: &mut Env, array: JObject) -> jni::errors::Result<Vec<i32>> {
    if array.is_null() {
        return Ok(Vec::new());
    }
    let array = env.cast_local::<JIntArray>(array)?;
    let mut out = vec![0; array.len(env)?];
    array.get_region(env, 0, &mut out)?;
    Ok(out)
}

fn int_list(env: &mut Env, all: &JObject, key: &JNIStr) -> jni::errors::Result<Vec<i32>> {
    let array = characteristic(env, all, key)?;
    ints(env, array)
}

fn objects<'a>(env: &mut Env<'a>, array: JObject<'a>) -> jni::errors::Result<Vec<JObject<'a>>> {
    if array.is_null() {
        return Ok(Vec::new());
    }
    let array = env.cast_local::<JObjectArray<JObject>>(array)?;
    (0..array.len(env)?)
        .map(|i| array.get_element(env, i))
        .collect()
}

fn size(env: &mut Env, size: &JObject) -> jni::errors::Result<Size> {
    let width = call!(env, size, "getWidth", "()I")?.i()?;
    let height = call!(env, size, "getHeight", "()I")?.i()?;
    Ok((width.max(0) as u32, height.max(0) as u32))
}

fn bound<'a>(
    env: &mut Env<'a>,
    range: &JObject,
    name: &JNIStr,
) -> jni::errors::Result<JObject<'a>> {
    env.call_method(range, name, jni_sig!("()Ljava/lang/Comparable;"), &[])?
        .l()
}

fn fps_ranges<'a>(env: &mut Env<'a>, array: JObject<'a>) -> jni::errors::Result<Vec<Range>> {
    let mut out = Vec::new();
    for range in objects(env, array)? {
        let low = bound(env, &range, jni_str!("getLower"))?;
        let high = bound(env, &range, jni_str!("getUpper"))?;
        if let (Some(low), Some(high)) = (int_value(env, &low)?, int_value(env, &high)?) {
            out.push((low.max(0) as u32, high.max(0) as u32));
        }
    }
    Ok(out)
}

fn read_camera(env: &mut Env, manager: &JObject, id: &str) -> jni::errors::Result<config::Camera> {
    let java_id = env.new_string(id)?;
    let all = call!(
        env,
        manager,
        "getCameraCharacteristics",
        "(Ljava/lang/String;)Landroid/hardware/camera2/CameraCharacteristics;",
        &java_id
    )?
    .l()?;
    let facing = number(env, &all, jni_str!("LENS_FACING"))?;
    let capabilities = int_list(env, &all, jni_str!("REQUEST_AVAILABLE_CAPABILITIES"))?;
    let mut camera = config::Camera {
        id: id.to_string(),
        facing,
        sensor_orientation: number(env, &all, jni_str!("SENSOR_ORIENTATION"))?
            .unwrap_or(90)
            .rem_euclid(360) as u32,
        realtime: number(env, &all, jni_str!("SENSOR_INFO_TIMESTAMP_SOURCE"))? == Some(1),
        stabilization: int_list(
            env,
            &all,
            jni_str!("CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES"),
        )?
        .contains(&1),
        ois: int_list(
            env,
            &all,
            jni_str!("LENS_INFO_AVAILABLE_OPTICAL_STABILIZATION"),
        )?
        .contains(&1),
        continuous_af: int_list(env, &all, jni_str!("CONTROL_AF_AVAILABLE_MODES"))?.contains(&3),
        max_af: number(env, &all, jni_str!("CONTROL_MAX_REGIONS_AF"))?.unwrap_or(0),
        max_ae: number(env, &all, jni_str!("CONTROL_MAX_REGIONS_AE"))?.unwrap_or(0),
        multi_lens: capabilities.contains(&MULTI_CAMERA_CAPABILITY),
        zoom: (1.0, 1.0),
        ..Default::default()
    };
    if facing == Some(FACING_FRONT) {
        camera.stabilization = camera.stabilization && !camera.ois;
    }

    let flash = characteristic(env, &all, jni_str!("FLASH_INFO_AVAILABLE"))?;
    camera.flash = !flash.is_null() && call!(env, &flash, "booleanValue", "()Z")?.z()?;

    let active = characteristic(env, &all, jni_str!("SENSOR_INFO_ACTIVE_ARRAY_SIZE"))?;
    if !active.is_null() {
        let mut rect = [0; 4];
        for (out, name) in rect.iter_mut().zip([
            jni_str!("left"),
            jni_str!("top"),
            jni_str!("right"),
            jni_str!("bottom"),
        ]) {
            *out = env.get_field(&active, name, jni_sig!("I"))?.i()?;
        }
        camera.active_array = Some(rect);
    }

    let zoom = characteristic(env, &all, jni_str!("CONTROL_ZOOM_RATIO_RANGE"))?;
    if !zoom.is_null() {
        let mut limits = [1.0; 2];
        for (out, name) in limits
            .iter_mut()
            .zip([jni_str!("getLower"), jni_str!("getUpper")])
        {
            let value = bound(env, &zoom, name)?;
            *out = call!(env, &value, "floatValue", "()F")?.f()?;
        }
        if limits[0] > 0.0 && limits[1] >= limits[0] {
            camera.zoom = (limits[0], limits[1].min(30.0).max(limits[0]));
        }
    }

    let focal = characteristic(env, &all, jni_str!("LENS_INFO_AVAILABLE_FOCAL_LENGTHS"))?;
    if !focal.is_null() {
        let focal = env.cast_local::<JFloatArray>(focal)?;
        if focal.len(env)? > 0 {
            let mut first = [0.0];
            focal.get_region(env, 0, &mut first)?;
            camera.focal_length = Some(first[0]);
        }
    }

    let ranges = characteristic(
        env,
        &all,
        jni_str!("CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES"),
    )?;
    camera.fps_ranges = fps_ranges(env, ranges)?;

    let map = characteristic(env, &all, jni_str!("SCALER_STREAM_CONFIGURATION_MAP"))?;
    if map.is_null() {
        return Ok(camera);
    }
    let video_class = env.find_class(jni_str!("android/media/MediaCodec"))?;
    let sizes = call!(
        env,
        &map,
        "getOutputSizes",
        "(Ljava/lang/Class;)[Landroid/util/Size;",
        &video_class
    )?
    .l()?;
    for java_size in objects(env, sizes)? {
        let duration = env.call_method(
            &map,
            jni_str!("getOutputMinFrameDuration"),
            jni_sig!("(Ljava/lang/Class;Landroid/util/Size;)J"),
            &[JValue::from(&video_class), JValue::from(&java_size)],
        );
        let duration = match duration.and_then(|d| d.j()) {
            Ok(ns) => Some(ns.max(0) as u64),
            Err(_) => {
                env.exception_clear();
                None
            }
        };
        camera.video.push((size(env, &java_size)?, duration));
    }
    let preview_class = env.find_class(jni_str!("android/graphics/SurfaceTexture"))?;
    let sizes = call!(
        env,
        &map,
        "getOutputSizes",
        "(Ljava/lang/Class;)[Landroid/util/Size;",
        &preview_class
    )?
    .l()?;
    for java_size in objects(env, sizes)? {
        camera.preview.push(size(env, &java_size)?);
    }
    if capabilities.contains(&HIGH_SPEED_CAPABILITY) {
        let sizes = call!(
            env,
            &map,
            "getHighSpeedVideoSizes",
            "()[Landroid/util/Size;"
        )?
        .l()?;
        for java_size in objects(env, sizes)? {
            let ranges = call!(
                env,
                &map,
                "getHighSpeedVideoFpsRangesFor",
                "(Landroid/util/Size;)[Landroid/util/Range;",
                &java_size
            )?
            .l()?;
            let ranges = fps_ranges(env, ranges)?;
            camera.high_speed.push((size(env, &java_size)?, ranges));
        }
    }
    Ok(camera)
}

/// Every camera of the phone.
pub fn cameras() -> Result<Vec<config::Camera>, String> {
    let ids = java(|env, activity| {
        let manager = java::service(env, activity, "camera")?;
        let ids = call!(env, &manager, "getCameraIdList", "()[Ljava/lang/String;")?.l()?;
        objects(env, ids)?
            .into_iter()
            .map(|id| java::string(env, id))
            .collect::<jni::errors::Result<Vec<_>>>()
    })?;
    let mut cameras = Vec::new();
    let mut failure = None;
    for id in ids {
        // One at a time: a broken auxiliary camera must not hide the others.
        let camera = java(|env, activity| {
            let manager = java::service(env, activity, "camera")?;
            read_camera(env, &manager, &id)
        });
        match camera {
            Ok(camera) => cameras.push(camera),
            Err(e) => {
                log::warn!("camera {id}: {e}");
                failure = Some(e);
            }
        }
    }
    match failure {
        Some(e) if cameras.is_empty() => Err(e),
        _ => Ok(cameras),
    }
}
