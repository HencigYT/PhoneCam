//! The hardware encoder: codec picked through Java, run through the NDK, drained on its own thread.

use crate::camera;
use crate::config::Stream;
use crate::java::{Object, call, java};
use crate::lang::t;
use crate::net::Client;
use jni::objects::{JObject, JObjectArray, JString};
use jni::{Env, JValue, jni_sig, jni_str};
use ndk::media::media_codec::{DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Where encoded frames go.
pub struct Output {
    pub client: Arc<Client>,
    pub epoch: u64,
}

/// Which clock the camera stamps its frames with, learnt from the first frame.
static MONOTONIC: AtomicBool = AtomicBool::new(false);

fn read_clock(id: libc::clockid_t) -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime only writes into the struct above.
    unsafe { libc::clock_gettime(id, &mut ts) };
    #[allow(clippy::unnecessary_cast)] // 32 bits on armv7
    let (seconds, nanos) = (ts.tv_sec as i64, ts.tv_nsec as i64);
    seconds * 1_000_000 + nanos / 1000
}

/// The clock of the frame timestamps, for the PC to measure the delay with.
pub fn clock_us() -> i64 {
    read_clock(if MONOTONIC.load(Ordering::Relaxed) {
        libc::CLOCK_MONOTONIC
    } else {
        libc::CLOCK_BOOTTIME
    })
}

struct Codec(MediaCodec);
// SAFETY: AMediaCodec is internally locked; like the Java class it is meant to be drained on one
// thread while another one sets parameters.
unsafe impl Send for Codec {}
// SAFETY: see above.
unsafe impl Sync for Codec {}

struct Found {
    name: String,
    hardware: bool,
    cbr: bool,
    main_profile: bool,
}

fn mime(codec: u8) -> &'static str {
    if codec == 1 {
        "video/hevc"
    } else {
        "video/avc"
    }
}

/// AVCProfileHigh or HEVCProfileMain.
fn profile(codec: u8) -> i32 {
    if codec == 1 { 1 } else { 8 }
}

fn inspect(
    env: &mut Env,
    info: &JObject,
    codec: u8,
    width: u32,
    height: u32,
    fps: u32,
) -> jni::errors::Result<Option<Found>> {
    if !call!(env, info, "isEncoder", "()Z")?.z()? {
        return Ok(None);
    }
    let types = call!(env, info, "getSupportedTypes", "()[Ljava/lang/String;")?.l()?;
    let types = env.cast_local::<JObjectArray<JString>>(types)?;
    let mut matches = false;
    for i in 0..types.len(env)? {
        matches |= types
            .get_element(env, i)?
            .try_to_string(env)?
            .eq_ignore_ascii_case(mime(codec));
    }
    if !matches {
        return Ok(None);
    }
    let kind = env.new_string(mime(codec))?;
    let caps = call!(
        env,
        info,
        "getCapabilitiesForType",
        "(Ljava/lang/String;)Landroid/media/MediaCodecInfo$CodecCapabilities;",
        &kind
    )?
    .l()?;
    let video = call!(
        env,
        &caps,
        "getVideoCapabilities",
        "()Landroid/media/MediaCodecInfo$VideoCapabilities;"
    )?
    .l()?;
    if video.is_null()
        || !call!(
            env,
            &video,
            "areSizeAndRateSupported",
            "(IID)Z",
            width as i32,
            height as i32,
            f64::from(fps)
        )?
        .z()?
    {
        return Ok(None);
    }
    let encoder = call!(
        env,
        &caps,
        "getEncoderCapabilities",
        "()Landroid/media/MediaCodecInfo$EncoderCapabilities;"
    )?
    .l()?;
    // BITRATE_MODE_CBR
    let cbr =
        !encoder.is_null() && call!(env, &encoder, "isBitrateModeSupported", "(I)Z", 2)?.z()?;
    let levels = env
        .get_field(
            &caps,
            jni_str!("profileLevels"),
            jni_sig!("[Landroid/media/MediaCodecInfo$CodecProfileLevel;"),
        )?
        .l()?;
    let levels = env.cast_local::<JObjectArray<JObject>>(levels)?;
    let mut main_profile = false;
    for i in 0..levels.len(env)? {
        let level = levels.get_element(env, i)?;
        main_profile |= env
            .get_field(&level, jni_str!("profile"), jni_sig!("I"))?
            .i()?
            == profile(codec);
    }
    let name = call!(env, info, "getName", "()Ljava/lang/String;")?.l()?;
    Ok(Some(Found {
        name: crate::java::string(env, name)?,
        hardware: call!(env, info, "isHardwareAccelerated", "()Z")?.z()?,
        cbr,
        main_profile,
    }))
}

/// The best encoder for the mode: a hardware one if there is any.
fn find(codec: u8, width: u32, height: u32, fps: u32) -> Option<Found> {
    java(|env, _| {
        // REGULAR_CODECS
        let list = env.new_object(
            jni_str!("android/media/MediaCodecList"),
            jni_sig!("(I)V"),
            &[JValue::from(0)],
        )?;
        let infos = call!(
            env,
            &list,
            "getCodecInfos",
            "()[Landroid/media/MediaCodecInfo;"
        )?
        .l()?;
        let infos = env.cast_local::<JObjectArray<JObject>>(infos)?;
        let mut found: Option<Found> = None;
        for i in 0..infos.len(env)? {
            let info = infos.get_element(env, i)?;
            match env.with_local_frame(16, |env| inspect(env, &info, codec, width, height, fps)) {
                Ok(Some(next)) if next.hardware => return Ok(Some(next)),
                Ok(next) => found = found.or(next),
                Err(_) => env.exception_clear(),
            }
        }
        Ok(found)
    })
    .ok()
    .flatten()
}

pub fn supported(codec: u8, width: u32, height: u32, fps: u32) -> bool {
    find(codec, width, height, fps).is_some()
}

fn format(stream: &Stream, found: &Found, tuned: bool) -> MediaFormat {
    let mut f = MediaFormat::new();
    f.set_str("mime", mime(stream.codec));
    f.set_i32("width", stream.width as i32);
    f.set_i32("height", stream.height as i32);
    // COLOR_FormatSurface
    f.set_i32("color-format", 0x7F00_0789);
    f.set_i32("bitrate", stream.bitrate as i32);
    f.set_i32("frame-rate", stream.capture_fps as i32);
    f.set_i32("i-frame-interval", 2);
    if stream.capture_fps > stream.fps {
        f.set_f32("max-fps-to-encoder", stream.fps as f32);
    }
    if found.cbr {
        f.set_i32("bitrate-mode", 2);
    }
    if found.main_profile {
        f.set_i32("profile", profile(stream.codec));
    }
    // BT.709, limited range, SDR
    f.set_i32("color-standard", 1);
    f.set_i32("color-range", 2);
    f.set_i32("color-transfer", 3);
    if tuned {
        f.set_i32("priority", 0);
        f.set_i32("max-bframes", 0);
        f.set_i32("operating-rate", stream.fps.max(stream.capture_fps) as i32);
        f.set_i32("latency", 1);
        f.set_i32("vendor.qti-ext-enc-low-latency.enable", 1);
    }
    f
}

pub struct Encoder {
    codec: Arc<Codec>,
    _window: NativeWindow,
    surface: Object,
    stop: Arc<AtomicBool>,
    frames: Arc<AtomicU32>,
    drain: Option<JoinHandle<()>>,
}

impl Encoder {
    pub fn start(stream: &Stream, output: Output) -> Result<Self, String> {
        let name = crate::config::codec_name(stream.codec);
        let found =
            find(stream.codec, stream.width, stream.height, stream.fps).ok_or_else(|| {
                t(
                    "nincs {} kódoló ehhez a módhoz",
                    "no {} encoder for this mode",
                )
                .replace("{}", name)
            })?;
        let configure = |tuned| {
            let codec = MediaCodec::from_codec_name(&found.name)
                .ok_or_else(|| format!("cannot open {}", found.name))?;
            codec
                .configure(
                    &format(stream, &found, tuned),
                    None,
                    MediaCodecDirection::Encoder,
                )
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(codec)
        };
        // Some encoders reject the low latency extras.
        let codec = configure(true).or_else(|e| {
            log::warn!("low latency format refused: {e}");
            configure(false)
        })?;
        let window = codec.create_input_surface().map_err(|e| e.to_string())?;
        let surface = java(|env, _| {
            // SAFETY: the window is alive and the pointer is this thread's JNIEnv; the result is a
            // new local reference, owned by this frame.
            let surface = unsafe {
                let raw = window.to_surface(env.get_raw().cast());
                JObject::from_raw(env, raw.cast())
            };
            env.new_global_ref(&surface)
        })?;
        codec.start().map_err(|e| e.to_string())?;

        let codec = Arc::new(Codec(codec));
        let stop = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU32::new(0));
        let drain = {
            let (codec, stop, frames) = (codec.clone(), stop.clone(), frames.clone());
            std::thread::Builder::new()
                .name("encoder".into())
                .spawn(move || drain(&codec.0, &stop, &frames, &output))
                .map_err(|e| e.to_string())?
        };
        Ok(Self {
            codec,
            _window: window,
            surface,
            stop,
            frames,
            drain: Some(drain),
        })
    }

    /// The `android.view.Surface` the camera draws into.
    pub fn surface(&self) -> &Object {
        &self.surface
    }

    pub fn request_key_frame(&self) {
        let mut params = MediaFormat::new();
        params.set_i32("request-sync", 0);
        if let Err(e) = self.codec.0.set_parameters(params) {
            log::warn!("key frame request: {e}");
        }
    }

    pub fn take_frames(&self) -> u32 {
        self.frames.swap(0, Ordering::Relaxed)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(drain) = self.drain.take() {
            _ = drain.join();
        }
        _ = self.codec.0.stop();
        crate::java::best_effort("surface release", |env, _| {
            call!(env, self.surface.as_obj(), "release", "()V")?.v()
        });
    }
}

fn drain(codec: &MediaCodec, stop: &AtomicBool, frames: &AtomicU32, output: &Output) {
    // What Java's Thread.MAX_PRIORITY means: a late frame is a visible delay.
    // SAFETY: changes the priority of this thread only.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -8) };
    let mut codec_config = Vec::new();
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        let buffer = match codec.dequeue_output_buffer(Duration::from_millis(20)) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => buffer,
            Ok(_) => continue,
            Err(e) => {
                return camera::report(format!("{}{e}", t("Kódoló hiba: ", "Encoder error: ")));
            }
        };
        let info = buffer.info();
        let (flags, pts) = (info.flags(), info.presentation_time_us());
        let start = info.offset().max(0) as usize;
        let data = buffer
            .buffer()
            .get(start..start + info.size().max(0) as usize)
            .unwrap_or_default();
        // BUFFER_FLAG_CODEC_CONFIG = 2, BUFFER_FLAG_KEY_FRAME = 1
        let key = flags & 1 != 0;
        let frame = if flags & 2 != 0 {
            codec_config = data.to_vec();
            None
        } else if key {
            Some([codec_config.as_slice(), data].concat())
        } else {
            Some(data.to_vec())
        };
        if let Err(e) = codec.release_output_buffer(buffer, false) {
            log::warn!("release: {e}");
        }
        let Some(frame) = frame.filter(|f| !f.is_empty()) else {
            continue;
        };
        if first {
            first = false;
            let distance = |id| (read_clock(id) - pts).abs();
            MONOTONIC.store(
                distance(libc::CLOCK_MONOTONIC) < distance(libc::CLOCK_BOOTTIME),
                Ordering::Relaxed,
            );
        }
        frames.fetch_add(1, Ordering::Relaxed);
        output.client.send_frame(output.epoch, pts, key, frame);
    }
}
