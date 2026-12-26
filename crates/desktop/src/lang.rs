//! The two languages of the window.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn set_english(on: bool) {
    ENGLISH.store(on, Relaxed);
}

pub fn english() -> bool {
    ENGLISH.load(Relaxed)
}

/// Picks the text of the chosen language.
pub fn t<T>(hungarian: T, english_text: T) -> T {
    if english() { english_text } else { hungarian }
}
