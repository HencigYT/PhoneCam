//! The phone app: camera2 to a hardware encoder to TCP, with an egui screen over the preview.
//! Everything that does not need Android builds (and is tested) on the computer too.

pub mod config;
pub mod lang;
pub mod net;

#[cfg(target_os = "android")]
mod app;
#[cfg(target_os = "android")]
mod camera;
#[cfg(target_os = "android")]
mod encoder;
#[cfg(target_os = "android")]
mod java;
#[cfg(target_os = "android")]
mod preview;

#[cfg(target_os = "android")]
// SAFETY: the one `android_main` of this library; android-activity calls it with this signature.
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    use android_activity::WindowManagerFlags;
    let logging = android_logger::Config::default()
        .with_tag("PhoneCam")
        .with_max_level(log::LevelFilter::Info);
    android_logger::init_once(logging);
    app.set_window_flags(
        WindowManagerFlags::KEEP_SCREEN_ON,
        WindowManagerFlags::empty(),
    );
    if let Err(e) = app::run(app) {
        log::error!("{e}");
    }
}
