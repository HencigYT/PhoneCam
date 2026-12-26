//! The JNI plumbing and the small Android services the app needs.

use crate::config::{Battery, Prefs};
use android_activity::AndroidApp;
use jni::objects::{JObject, JString};
use jni::refs::Global;
use jni::{Env, JValue, JavaVM, jni_sig, jni_str};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

/// `env.call_method` without the ceremony.
macro_rules! call {
    ($env:expr, $obj:expr, $name:tt, $sig:tt $(, $arg:expr)* $(,)?) => {
        $env.call_method($obj, jni::jni_str!($name), jni::jni_sig!($sig), &[$(jni::JValue::from($arg)),*])
    };
}
pub(crate) use call;

static VM: OnceLock<JavaVM> = OnceLock::new();
static ACTIVITY: OnceLock<Global<JObject<'static>>> = OnceLock::new();

pub type Object = Global<JObject<'static>>;

pub fn init(app: &AndroidApp) -> Result<(), String> {
    // SAFETY: android-activity hands out the process's JavaVM, valid as long as the process.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let vm = VM.get_or_init(|| vm);
    let activity = app.activity_as_ptr();
    let global = vm
        .attach_current_thread(|env| -> jni::errors::Result<_> {
            // SAFETY: a global reference to the activity, which android-activity keeps alive.
            let activity = unsafe { JObject::from_raw(env, activity.cast()) };
            env.new_global_ref(&activity)
        })
        .map_err(describe)?;
    _ = ACTIVITY.set(global);
    Ok(())
}

fn describe(e: jni::errors::Error) -> String {
    match e {
        jni::errors::Error::CaughtJavaException { name, msg, .. } => {
            if msg == "<NULL>" {
                name
            } else {
                msg
            }
        }
        other => other.to_string(),
    }
}

/// Runs `f` with the activity on this thread; a Java exception becomes the error text.
pub fn java<T>(
    f: impl FnOnce(&mut Env, &JObject<'static>) -> jni::errors::Result<T>,
) -> Result<T, String> {
    let (Some(vm), Some(activity)) = (VM.get(), ACTIVITY.get()) else {
        return Err("no activity".into());
    };
    vm.attach_current_thread(|env| f(env, activity.as_obj()))
        .map_err(describe)
}

/// For calls whose failure leaves nothing to do but note it.
pub fn best_effort(
    what: &str,
    f: impl FnOnce(&mut Env, &JObject<'static>) -> jni::errors::Result<()>,
) {
    if let Err(e) = java(f) {
        log::warn!("{what}: {e}");
    }
}

pub fn string<'a>(env: &mut Env<'a>, obj: JObject<'a>) -> jni::errors::Result<String> {
    if obj.is_null() {
        return Ok(String::new());
    }
    let s = env.cast_local::<JString>(obj)?;
    s.try_to_string(env)
}

pub fn service<'a>(
    env: &mut Env<'a>,
    activity: &JObject,
    name: &str,
) -> jni::errors::Result<JObject<'a>> {
    let context = call!(
        env,
        activity,
        "getApplicationContext",
        "()Landroid/content/Context;"
    )?
    .l()?;
    let name = env.new_string(name)?;
    call!(
        env,
        &context,
        "getSystemService",
        "(Ljava/lang/String;)Ljava/lang/Object;",
        &name
    )?
    .l()
}

fn shared_prefs<'a>(env: &mut Env<'a>, activity: &JObject) -> jni::errors::Result<JObject<'a>> {
    let name = env.new_string("phonecam")?;
    call!(
        env,
        activity,
        "getSharedPreferences",
        "(Ljava/lang/String;I)Landroid/content/SharedPreferences;",
        &name,
        0
    )?
    .l()
}

pub fn load_prefs() -> Prefs {
    let d = Prefs::default();
    java(|env, activity| {
        let p = shared_prefs(env, activity)?;
        let text = |env: &mut Env, key: &str, default: &str| -> jni::errors::Result<String> {
            let (key, default) = (env.new_string(key)?, env.new_string(default)?);
            let v = call!(
                env,
                &p,
                "getString",
                "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &key,
                &default
            )?
            .l()?;
            string(env, v)
        };
        let number = |env: &mut Env, key: &str, default: u32| -> jni::errors::Result<u32> {
            let key = env.new_string(key)?;
            let v = call!(
                env,
                &p,
                "getInt",
                "(Ljava/lang/String;I)I",
                &key,
                default as i32
            )?
            .i()?;
            Ok(u32::try_from(v).unwrap_or(default))
        };
        let stab = env.new_string("stabilization")?;
        Ok(Prefs {
            camera: text(env, "camera", &d.camera)?,
            width: number(env, "width", d.width)?,
            height: number(env, "height", d.height)?,
            fps: number(env, "fps", d.fps)?,
            codec: number(env, "codec", u32::from(d.codec))?.min(1) as u8,
            bitrate: number(env, "bitrate", d.bitrate)?,
            stabilization: call!(
                env,
                &p,
                "getBoolean",
                "(Ljava/lang/String;Z)Z",
                &stab,
                d.stabilization
            )?
            .z()?,
            manual_ip: text(env, "manualIp", "")?,
            language: text(env, "language", "")?,
        })
    })
    .unwrap_or_else(|e| {
        log::warn!("settings: {e}");
        Prefs::default()
    })
}

pub fn save_prefs(prefs: &Prefs) {
    best_effort("saving settings", |env, activity| {
        let p = shared_prefs(env, activity)?;
        let editor = call!(
            env,
            &p,
            "edit",
            "()Landroid/content/SharedPreferences$Editor;"
        )?
        .l()?;
        for (key, value) in [
            ("camera", &prefs.camera),
            ("manualIp", &prefs.manual_ip),
            ("language", &prefs.language),
        ] {
            let (key, value) = (env.new_string(key)?, env.new_string(value)?);
            call!(
                env,
                &editor,
                "putString",
                "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/SharedPreferences$Editor;",
                &key,
                &value
            )?;
        }
        let numbers = [
            ("width", prefs.width),
            ("height", prefs.height),
            ("fps", prefs.fps),
            ("codec", u32::from(prefs.codec)),
            ("bitrate", prefs.bitrate),
        ];
        for (key, value) in numbers {
            let key = env.new_string(key)?;
            call!(
                env,
                &editor,
                "putInt",
                "(Ljava/lang/String;I)Landroid/content/SharedPreferences$Editor;",
                &key,
                value as i32
            )?;
        }
        let key = env.new_string("stabilization")?;
        call!(
            env,
            &editor,
            "putBoolean",
            "(Ljava/lang/String;Z)Landroid/content/SharedPreferences$Editor;",
            &key,
            prefs.stabilization
        )?;
        call!(env, &editor, "apply", "()V")?.v()
    });
}

pub fn phone_language() -> String {
    java(|env, _| {
        let locale = env
            .call_static_method(
                jni_str!("java/util/Locale"),
                jni_str!("getDefault"),
                jni_sig!("()Ljava/util/Locale;"),
                &[],
            )?
            .l()?;
        let language = call!(env, &locale, "getLanguage", "()Ljava/lang/String;")?.l()?;
        string(env, language)
    })
    .unwrap_or_default()
}

pub fn device_name() -> String {
    java(|env, activity| {
        let resolver = call!(
            env,
            activity,
            "getContentResolver",
            "()Landroid/content/ContentResolver;"
        )?
        .l()?;
        let key = env.new_string("device_name")?;
        let name = env
            .call_static_method(
                jni_str!("android/provider/Settings$Global"),
                jni_str!("getString"),
                jni_sig!("(Landroid/content/ContentResolver;Ljava/lang/String;)Ljava/lang/String;"),
                &[JValue::from(&resolver), JValue::from(&key)],
            )?
            .l()?;
        let name = string(env, name)?;
        if !name.is_empty() {
            return Ok(name);
        }
        let model = env
            .get_static_field(
                jni_str!("android/os/Build"),
                jni_str!("MODEL"),
                jni_sig!("Ljava/lang/String;"),
            )?
            .l()?;
        string(env, model)
    })
    .unwrap_or_else(|_| "Android".into())
}

pub fn has_camera_permission() -> bool {
    java(|env, activity| {
        let name = env.new_string("android.permission.CAMERA")?;
        Ok(call!(
            env,
            activity,
            "checkSelfPermission",
            "(Ljava/lang/String;)I",
            &name
        )?
        .i()?
            == 0)
    })
    .unwrap_or(false)
}

pub fn request_camera_permission() {
    best_effort("permission request", |env, activity| {
        let name = env.new_string("android.permission.CAMERA")?;
        let names = env.new_object_array(1, jni_str!("java/lang/String"), &name)?;
        call!(
            env,
            activity,
            "requestPermissions",
            "([Ljava/lang/String;I)V",
            &names,
            1
        )?
        .v()
    });
}

/// Android shows the permission dialog only until the second refusal; this always works.
pub fn open_app_settings() {
    best_effort("app settings", |env, activity| {
        let scheme = env.new_string("package")?;
        let package = call!(env, activity, "getPackageName", "()Ljava/lang/String;")?.l()?;
        let uri = env
            .call_static_method(
                jni_str!("android/net/Uri"),
                jni_str!("fromParts"),
                jni_sig!(
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Landroid/net/Uri;"
                ),
                &[
                    JValue::from(&scheme),
                    JValue::from(&package),
                    JValue::from(&JObject::null()),
                ],
            )?
            .l()?;
        let action = env.new_string("android.settings.APPLICATION_DETAILS_SETTINGS")?;
        let intent = env.new_object(
            jni_str!("android/content/Intent"),
            jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
            &[JValue::from(&action), JValue::from(&uri)],
        )?;
        call!(
            env,
            activity,
            "startActivity",
            "(Landroid/content/Intent;)V",
            &intent
        )?
        .v()
    });
}

pub fn battery() -> Battery {
    java(|env, activity| {
        let action = env.new_string("android.intent.action.BATTERY_CHANGED")?;
        let filter = env.new_object(
            jni_str!("android/content/IntentFilter"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::from(&action)],
        )?;
        let none = JObject::null();
        // No receiver: this only returns the last broadcast.
        let intent = call!(
            env,
            activity,
            "registerReceiver",
            "(Landroid/content/BroadcastReceiver;Landroid/content/IntentFilter;)Landroid/content/Intent;",
            &none,
            &filter
        )?
        .l()?;
        let mut extra = |key: &str| -> jni::errors::Result<i32> {
            let key = env.new_string(key)?;
            call!(env, &intent, "getIntExtra", "(Ljava/lang/String;I)I", &key, -1)?.i()
        };
        let (level, scale, status) = (extra("level")?, extra("scale")?, extra("status")?);
        let percent = (level >= 0 && scale > 0).then(|| (level * 100 / scale).clamp(0, 100) as u8);
        // BATTERY_STATUS_CHARGING and BATTERY_STATUS_FULL
        Ok(Battery { percent, charging: status == 2 || status == 5 })
    })
    .unwrap_or(Battery { percent: None, charging: false })
}

/// Keep the Wi-Fi radio awake and let the PC's beacons through while streaming.
pub struct WifiLocks(Vec<Object>);

impl WifiLocks {
    pub fn acquire() -> Self {
        let mut locks = Vec::new();
        best_effort("wifi locks", |env, activity| {
            let wifi = service(env, activity, "wifi")?;
            let tag = env.new_string("phonecam")?;
            let multicast = call!(
                env,
                &wifi,
                "createMulticastLock",
                "(Ljava/lang/String;)Landroid/net/wifi/WifiManager$MulticastLock;",
                &tag
            )?
            .l()?;
            // WIFI_MODE_FULL_LOW_LATENCY
            let low_latency = call!(
                env,
                &wifi,
                "createWifiLock",
                "(ILjava/lang/String;)Landroid/net/wifi/WifiManager$WifiLock;",
                4,
                &tag
            )?
            .l()?;
            for lock in [multicast, low_latency] {
                call!(env, &lock, "setReferenceCounted", "(Z)V", false)?;
                call!(env, &lock, "acquire", "()V")?;
                locks.push(env.new_global_ref(&lock)?);
            }
            Ok(())
        });
        Self(locks)
    }
}

impl Drop for WifiLocks {
    fn drop(&mut self) {
        for lock in &self.0 {
            best_effort("wifi unlock", |env, _| {
                call!(env, lock.as_obj(), "release", "()V")?.v()
            });
        }
    }
}

/// How far the display is turned from the phone's natural orientation.
pub fn display_degrees() -> u32 {
    java(|env, activity| {
        let display = call!(env, activity, "getDisplay", "()Landroid/view/Display;")?.l()?;
        Ok(call!(env, &display, "getRotation", "()I")?.i()? as u32 * 90 % 360)
    })
    .unwrap_or(90)
}

pub fn move_to_back() {
    best_effort("back", |env, activity| {
        call!(env, activity, "moveTaskToBack", "(Z)Z", true)?
            .z()
            .map(drop)
    });
}

fn window<'a>(env: &mut Env<'a>, activity: &JObject) -> jni::errors::Result<JObject<'a>> {
    call!(env, activity, "getWindow", "()Landroid/view/Window;")?.l()
}

/// Screen cutout widths in pixels: left, top, right, bottom.
pub static CUTOUT: [AtomicI32; 4] = [const { AtomicI32::new(0) }; 4];

/// Views may only be touched on the Java main thread.
fn on_ui_thread(
    app: &AndroidApp,
    what: &'static str,
    f: impl FnOnce(&mut Env, &JObject<'static>) -> jni::errors::Result<()> + Send + 'static,
) {
    app.run_on_java_main_thread(Box::new(move || best_effort(what, f)));
}

/// Hides the system bars and notes where the display cutout is.
pub fn immersive(app: &AndroidApp) {
    on_ui_thread(app, "fullscreen", |env, activity| {
        let window = window(env, activity)?;
        let insets = call!(
            env,
            &window,
            "getInsetsController",
            "()Landroid/view/WindowInsetsController;"
        )?
        .l()?;
        if !insets.is_null() {
            // BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            call!(env, &insets, "setSystemBarsBehavior", "(I)V", 2)?;
            let bars = env
                .call_static_method(
                    jni_str!("android/view/WindowInsets$Type"),
                    jni_str!("systemBars"),
                    jni_sig!("()I"),
                    &[],
                )?
                .i()?;
            call!(env, &insets, "hide", "(I)V", bars)?;
        }
        let decor = call!(env, &window, "getDecorView", "()Landroid/view/View;")?.l()?;
        let root = call!(
            env,
            &decor,
            "getRootWindowInsets",
            "()Landroid/view/WindowInsets;"
        )?
        .l()?;
        if root.is_null() {
            return Ok(());
        }
        let cutout = call!(
            env,
            &root,
            "getDisplayCutout",
            "()Landroid/view/DisplayCutout;"
        )?
        .l()?;
        let sides = [
            jni_str!("getSafeInsetLeft"),
            jni_str!("getSafeInsetTop"),
            jni_str!("getSafeInsetRight"),
            jni_str!("getSafeInsetBottom"),
        ];
        for (side, slot) in sides.into_iter().zip(&CUTOUT) {
            let px = if cutout.is_null() {
                0
            } else {
                env.call_method(&cutout, side, jni_sig!("()I"), &[])?.i()?
            };
            slot.store(px, Ordering::Relaxed);
        }
        Ok(())
    });
}

/// Turns the backlight down to almost nothing, or back to the system's choice.
pub fn dim_screen(app: &AndroidApp, dim: bool) {
    on_ui_thread(app, "brightness", move |env, activity| {
        let window = window(env, activity)?;
        let attributes = call!(
            env,
            &window,
            "getAttributes",
            "()Landroid/view/WindowManager$LayoutParams;"
        )?
        .l()?;
        let value: f32 = if dim { 0.01 } else { -1.0 };
        env.set_field(
            &attributes,
            jni_str!("screenBrightness"),
            jni_sig!("F"),
            JValue::from(value),
        )?;
        call!(
            env,
            &window,
            "setAttributes",
            "(Landroid/view/WindowManager$LayoutParams;)V",
            &attributes
        )?
        .v()
    });
}
