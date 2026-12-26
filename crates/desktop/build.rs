//! Puts the virtual camera DLL and adb into the Windows program.

use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    println!("cargo:rerun-if-env-changed=PHONECAM_VCAM_DLL");
    let dll = env::var_os("PHONECAM_VCAM_DLL").map_or_else(
        || root.join("target/release/PhoneCamVCam.dll"),
        PathBuf::from,
    );
    embed(
        &dll,
        &out,
        "PhoneCamVCam.dll",
        "run `cargo build --release -p phonecam-vcam` first",
    );

    println!("cargo:rerun-if-env-changed=ANDROID_HOME");
    let sdk = env::var_os("ANDROID_HOME").map_or_else(
        || Path::new(&env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Android/Sdk"),
        PathBuf::from,
    );
    for name in ["adb.exe", "AdbWinApi.dll", "AdbWinUsbApi.dll"] {
        embed(
            &sdk.join("platform-tools").join(name),
            &out,
            name,
            "install the Android SDK platform tools",
        );
    }

    let mut resources = winresource::WindowsResource::new();
    resources
        .set_icon("phonecam.ico")
        .set_manifest_file("app.manifest")
        .set("ProductName", "PhoneCam");
    resources
        .set("FileDescription", "PhoneCam")
        .compile()
        .expect("the icon and the manifest compile");
}

fn embed(from: &Path, out: &Path, name: &str, help: &str) {
    println!("cargo:rerun-if-changed={}", from.display());
    if let Err(e) = fs::copy(from, out.join(name)) {
        panic!("{} is missing ({e}): {help}", from.display());
    }
}
