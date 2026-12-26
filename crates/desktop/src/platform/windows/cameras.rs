//! The part of the window that shows the virtual cameras.

use eframe::egui::{Align2, Rect, vec2};

use super::{CAMERAS, install, load_text, save_text};
use crate::lang::t;
use crate::server::{Phone, Shared};
use crate::widgets::{Canvas, FAINT, GREEN, MUTED, RED, TEXT};

const LEFT: Align2 = Align2::LEFT_CENTER;

pub struct CameraCard {
    count: usize,
    /// What Windows lists; 0 when the setup did not run.
    found: usize,
    /// The phone of each camera; `None` is the first connected phone.
    phones: [Option<String>; CAMERAS],
    /// A change of `count` that waits for the administrator prompt.
    changing: Option<std::thread::JoinHandle<()>>,
}

impl CameraCard {
    pub fn new() -> Self {
        Self {
            count: install::camera_count(),
            found: install::cameras_found(),
            phones: std::array::from_fn(|i| {
                load_text(&format!("CameraPhone{i}")).filter(|name| !name.is_empty())
            }),
            changing: None,
        }
    }

    pub fn connected(&self, shared: &Shared) {
        for (camera, phone) in self.phones.iter().enumerate() {
            shared.set_camera_phone(camera, phone.clone());
        }
    }

    pub fn show(
        &mut self,
        c: &mut Canvas,
        card: Rect,
        shared: Option<&Shared>,
        phones: &[Phone],
        error: Option<&str>,
    ) {
        if self
            .changing
            .take_if(|thread| thread.is_finished())
            .is_some()
        {
            self.count = install::camera_count();
            self.found = install::cameras_found();
        }
        c.card(
            card,
            &format!(
                "{} ({})",
                t("Virtuális kamerák", "Virtual cameras"),
                self.count
            ),
        );
        let hint = t(
            "Egy kamerát egyszerre egy program használhat",
            "A camera can be used by one program at a time",
        );
        c.text(
            Rect::from_min_size(card.min + vec2(200.0, 10.0), vec2(390.0, 24.0)),
            LEFT,
            hint,
            12.0,
            MUTED,
        );
        let ready = self.changing.is_none();
        for (text, right, count, allowed) in [
            ("−", 50.0, self.count.saturating_sub(1), self.count > 1),
            ("+", 16.0, self.count + 1, self.count < CAMERAS),
        ] {
            let place = Rect::from_min_size(
                card.right_top() + vec2(-right - 28.0, 8.0),
                vec2(28.0, 28.0),
            );
            if c.button(place, text, allowed && ready) {
                // The prompt waits for the user, the window must not.
                self.changing = Some(std::thread::spawn(move || {
                    install::elevated(&format!("--cameras {count}"));
                }));
            }
        }

        for camera in 0..self.count.min(CAMERAS) {
            let cell = card.min
                + vec2(
                    16.0 + (camera / 4) as f32 * 332.0,
                    44.0 + (camera % 4) as f32 * 32.0,
                );
            let used = shared.is_some_and(|s| s.outputs.client(camera).is_some());
            c.dot(cell + vec2(6.0, 15.0), if used { GREEN } else { FAINT });
            let name = Rect::from_min_size(cell + vec2(18.0, 0.0), vec2(96.0, 30.0));
            c.bold(name, LEFT, &phonecam_shm::camera_name(camera), 13.0, TEXT);

            let chosen = &self.phones[camera];
            let mut choices = vec![(None, t("Első telefon", "First phone").to_owned())];
            choices.extend(
                phones
                    .iter()
                    .map(|p| (Some(p.name.clone()), p.name.clone())),
            );
            if let Some(name) = chosen
                && !phones.iter().any(|p| p.name == *name)
            {
                choices.push((
                    chosen.clone(),
                    format!("{name} {}", t("(nincs bent)", "(offline)")),
                ));
            }
            let place = Rect::from_min_size(cell + vec2(116.0, 1.0), vec2(300.0, 28.0));
            if let Some(phone) = c.choose(&format!("source{camera}"), place, choices, chosen, true)
            {
                save_text(
                    &format!("CameraPhone{camera}"),
                    phone.as_deref().unwrap_or_default(),
                );
                if let Some(shared) = shared {
                    shared.set_camera_phone(camera, phone.clone());
                }
                self.phones[camera] = phone;
            }
        }

        let missing = t(
            "A virtuális kamerák nincsenek telepítve. Indítsd újra a PhoneCam-et, és engedélyezd a telepítést.",
            "The virtual cameras are not installed. Restart PhoneCam and allow the setup.",
        );
        let (text, color) = match error {
            _ if self.found == 0 && ready => (missing, RED),
            Some(error) => (error, RED),
            None => (
                t(
                    "Zöld pötty: épp használja egy program",
                    "Green dot: a program is using it",
                ),
                MUTED,
            ),
        };
        let line = Rect::from_min_size(
            card.left_bottom() + vec2(16.0, -26.0),
            vec2(card.width() - 32.0, 20.0),
        );
        c.text(line, LEFT, text, 12.0, color);
    }
}
