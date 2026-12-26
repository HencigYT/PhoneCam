//! PhoneCam on the computer: receives the phone's video and shows it as a webcam.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod lang;
mod platform;
mod server;
mod ui;
mod widgets;

use std::process::ExitCode;
use std::sync::Arc;

use eframe::egui::{ViewportBuilder, pos2};
use phonecam_core::protocol::{STREAM_PORT, TEST_STREAM_PORT};

use crate::server::Server;
use crate::ui::{SIZE, Window};

fn main() -> ExitCode {
    lang::set_english(
        platform::load_flag("English").unwrap_or_else(|| !platform::hungarian_system()),
    );
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `_running` marks that PhoneCam runs until the window is closed.
    let (_running, notice) = match platform::prepare(&args) {
        Ok(prepared) => prepared,
        Err(code) => return code,
    };

    // The tests use another port, and do not look for phones.
    let local = std::env::var_os("PHONECAM_TEST_LOCAL").is_some();
    let (port, announce) = if local {
        (TEST_STREAM_PORT, false)
    } else {
        (STREAM_PORT, true)
    };
    let announce = announce && !args.iter().any(|a| a == "--no-beacon");
    let offscreen = args.iter().any(|a| a == "--offscreen");
    let start = move |options, preview| {
        Server::start(
            port,
            announce,
            options,
            platform::Outputs::new(&args),
            preview,
        )
    };

    let mut viewport = ViewportBuilder::default()
        .with_app_id("phonecam")
        .with_inner_size(SIZE)
        .with_min_inner_size(SIZE * 0.6);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../icon.png")) {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    if offscreen {
        viewport = viewport
            .with_position(pos2(-5000.0, 0.0))
            .with_active(false)
            .with_taskbar(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: !offscreen,
        ..Default::default()
    };
    let window = eframe::run_native(
        "PhoneCam",
        options,
        Box::new(|cc| Ok(Box::new(Window::new(cc, Box::new(start), notice)))),
    );
    if let Err(error) = window {
        let text = lang::t(
            "A PhoneCam ablaka nem nyílik meg",
            "The PhoneCam window cannot open",
        );
        platform::show_error(&format!("{text}: {error}"));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
