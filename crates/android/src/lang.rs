//! UI language: Hungarian or English, chosen in the settings (default: the phone's).

use std::sync::atomic::{AtomicBool, Ordering};

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn set_english(english: bool) {
    ENGLISH.store(english, Ordering::Relaxed);
}

pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

pub fn t<'a>(hu: &'a str, en: &'a str) -> &'a str {
    if english() { en } else { hu }
}

/// The saved choice ("hu", "en", or "" to follow the phone) applied to the phone's language.
pub fn apply(saved: &str, phone_language: &str) {
    set_english(match saved {
        "hu" => false,
        "en" => true,
        _ => phone_language != "hu",
    });
}
