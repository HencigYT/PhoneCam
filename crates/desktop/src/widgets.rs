//! The look of the window: colors, cards, switches, lists.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, ComboBox, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Pos2, Rect, Response, Role, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, WidgetInfo, pos2,
    text::LayoutJob, vec2,
};

pub const BACKGROUND: Color32 = Color32::from_rgb(0x11, 0x13, 0x18);
pub const CARD: Color32 = Color32::from_rgb(0x1A, 0x1D, 0x24);
pub const TILE: Color32 = Color32::from_rgb(0x21, 0x25, 0x2E);
pub const HOVER: Color32 = Color32::from_rgb(0x2A, 0x2F, 0x3A);
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2F, 0x39);
pub const TEXT: Color32 = Color32::from_rgb(0xE8, 0xEA, 0xED);
pub const MUTED: Color32 = Color32::from_rgb(0x9A, 0xA0, 0xA6);
/// Only for things that are off; too dark for text one has to read.
pub const FAINT: Color32 = Color32::from_rgb(0x5F, 0x66, 0x70);
pub const ACCENT: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
pub const GREEN: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
pub const YELLOW: Color32 = Color32::from_rgb(0xEA, 0xB3, 0x08);
pub const RED: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);
const TRACK: Color32 = Color32::from_rgb(0x3A, 0x3F, 0x4B);
pub const PICTURE: Color32 = Color32::from_rgb(0x0C, 0x0E, 0x12);

const BOLD: &str = "bold";
const FOCUS: Stroke = Stroke {
    width: 2.0,
    color: Color32::from_rgb(0x93, 0xC5, 0xFD),
};

pub fn setup(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    // Windows' own fonts; other systems use the ones that come with egui.
    for (family, file) in [
        (FontFamily::Proportional, "segoeui.ttf"),
        (FontFamily::Name(BOLD.into()), "seguisb.ttf"),
    ] {
        let mut names = fallback.clone();
        if let Some(font) = std::env::var_os("SystemRoot").and_then(|root| {
            std::fs::read(std::path::Path::new(&root).join("Fonts").join(file)).ok()
        }) {
            fonts
                .font_data
                .insert(file.to_owned(), Arc::new(FontData::from_owned(font)));
            names.insert(0, file.to_owned());
        }
        fonts.families.insert(family, names);
    }
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.spacing.interact_size.y = 28.0;
        style.spacing.button_padding = vec2(10.0, 4.0);
        style.spacing.item_spacing = vec2(8.0, 4.0);
        style.spacing.slider_rail_height = 4.0;
        style
            .text_styles
            .insert(egui::TextStyle::Button, FontId::proportional(13.0));
        style
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(13.0));
        // The whole window is a control panel, there is nothing to select in it.
        style.interaction.selectable_labels = false;
        let visuals = &mut style.visuals;
        visuals.panel_fill = BACKGROUND;
        visuals.window_fill = TILE;
        visuals.window_stroke = Stroke::new(1.0, BORDER);
        visuals.extreme_bg_color = TRACK;
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        visuals.slider_trailing_fill = true;
        let widgets = &mut visuals.widgets;
        for (widget, fill, border) in [
            (&mut widgets.noninteractive, CARD, BORDER),
            (&mut widgets.inactive, TILE, BORDER),
            (&mut widgets.hovered, HOVER, FAINT),
            (&mut widgets.active, HOVER, FOCUS.color),
            (&mut widgets.open, HOVER, FAINT),
        ] {
            widget.bg_fill = fill;
            widget.weak_bg_fill = fill;
            widget.bg_stroke = Stroke::new(1.0, border);
            widget.fg_stroke = Stroke::new(1.0, TEXT);
            widget.corner_radius = CornerRadius::same(8);
            widget.expansion = 0.0;
        }
    });
}

/// Draws at fixed places; `ui::Window` scales the whole picture to the window.
pub struct Canvas<'a> {
    pub ui: &'a mut Ui,
    pub origin: Pos2,
}

impl Canvas<'_> {
    pub fn rect(&self, x: f32, y: f32, width: f32, height: f32) -> Rect {
        Rect::from_min_size(self.origin + vec2(x, y), vec2(width, height))
    }

    /// One line, in the middle of the height; cut off with "…" when too long.
    pub fn text(&self, rect: Rect, align: Align2, text: &str, size: f32, color: Color32) {
        self.line(rect, align, text, FontId::proportional(size), color);
    }

    pub fn bold(&self, rect: Rect, align: Align2, text: &str, size: f32, color: Color32) {
        self.line(
            rect,
            align,
            text,
            FontId::new(size, FontFamily::Name(BOLD.into())),
            color,
        );
    }

    fn line(&self, rect: Rect, align: Align2, text: &str, font: FontId, color: Color32) {
        let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width());
        let painter = self.ui.painter();
        let galley = painter.layout_job(job);
        let place = align.align_size_within_rect(galley.size(), rect);
        painter.galley(place.min, galley, color);
    }

    pub fn round(&self, rect: Rect, radius: u8, fill: Color32, border: Color32) {
        self.ui.painter().rect(
            rect,
            radius,
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
    }

    pub fn card(&self, rect: Rect, title: &str) {
        self.round(rect, 14, CARD, BORDER);
        let line =
            Rect::from_min_size(rect.min + vec2(16.0, 10.0), vec2(rect.width() - 32.0, 24.0));
        self.bold(line, Align2::LEFT_CENTER, title, 15.0, TEXT);
    }

    pub fn dot(&self, center: Pos2, color: Color32) {
        self.ui.painter().circle_filled(center, 4.0, color);
    }

    pub fn button(&mut self, rect: Rect, text: &str, enabled: bool) -> bool {
        let button = egui::Button::new(text).min_size(rect.size());
        let mut child = self
            .ui
            .new_child(UiBuilder::new().max_rect(rect).id_salt(("button", text)));
        let response = child.add_enabled(enabled, button);
        focus_ring(&child, &response, response.rect, 8);
        response.clicked()
    }

    /// A list of choices; returns the new one when the user picks it.
    pub fn choose<T: PartialEq>(
        &mut self,
        id: &str,
        rect: Rect,
        choices: Vec<(T, String)>,
        current: &T,
        enabled: bool,
    ) -> Option<T> {
        let shown = choices
            .iter()
            .find(|(value, _)| value == current)
            .map_or("", |(_, text)| text)
            .to_owned();
        let mut picked = None;
        let mut child = self
            .ui
            .new_child(UiBuilder::new().max_rect(rect).id_salt(id));
        child.add_enabled_ui(enabled, |ui| {
            let combo = ComboBox::from_id_salt(id)
                .width(rect.width())
                .height(320.0)
                .truncate()
                .selected_text(shown)
                .icon(|ui, rect, visuals, _open| {
                    chevron(ui, rect.center(), visuals.fg_stroke.color)
                })
                .show_ui(ui, |ui| {
                    for (value, text) in choices {
                        let selected = value == *current;
                        if ui.selectable_label(selected, text).clicked() && !selected {
                            picked = Some(value);
                        }
                    }
                });
            focus_ring(ui, &combo.response, combo.response.rect, 8);
        });
        picked
    }

    /// A row with a text on the left and a switch on the right; true when the
    /// user flips it.
    pub fn toggle(&mut self, rect: Rect, text: &str, on: bool, enabled: bool) -> bool {
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let id = self.ui.scope_id().with(("toggle", text));
        let response = self.ui.interact(rect, id, sense);
        response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, on, text));
        let clicked = response.clicked();
        // Slides to the new side instead of jumping.
        let side = self.ui.ctx().animate_bool_responsive(id, on);
        self.text(
            rect,
            Align2::LEFT_CENTER,
            text,
            14.0,
            if enabled { TEXT } else { FAINT },
        );
        let track = Align2::RIGHT_CENTER.align_size_within_rect(vec2(38.0, 20.0), rect);
        let off = if response.hovered() && enabled {
            FAINT
        } else {
            TRACK
        };
        let (fill, knob) = if enabled {
            (off.lerp_to_gamma(ACCENT, side), Color32::WHITE)
        } else {
            (if on { ACCENT.gamma_multiply(0.4) } else { TILE }, FAINT)
        };
        self.ui.painter().rect_filled(track, 10, fill);
        let x = egui::lerp(track.left() + 10.0..=track.right() - 10.0, side);
        self.ui
            .painter()
            .circle_filled(pos2(x, track.center().y), 7.0, knob);
        focus_ring(self.ui, &response, track.expand(2.0), 12);
        clicked
    }

    pub fn slider(
        &mut self,
        rect: Rect,
        value: &mut f32,
        range: std::ops::RangeInclusive<f32>,
        enabled: bool,
    ) -> Response {
        let mut child = self
            .ui
            .new_child(UiBuilder::new().max_rect(rect).id_salt("slider"));
        child.spacing_mut().slider_width = rect.width();
        let widgets = &mut child.visuals_mut().widgets;
        widgets.inactive.bg_fill = TRACK;
        widgets.hovered.bg_fill = TRACK;
        widgets.active.bg_fill = TRACK;
        for widget in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
        ] {
            widget.fg_stroke.color = Color32::WHITE;
        }
        // Zooming feels even when equal steps multiply the zoom equally.
        let slider = egui::Slider::new(value, range)
            .logarithmic(true)
            .show_value(false);
        child.add_enabled(enabled, slider)
    }

    pub fn battery(&self, at: Pos2, percent: Option<u8>, charging: Option<&str>) {
        let painter = self.ui.painter();
        let body = Rect::from_min_size(at, vec2(34.0, 17.0));
        painter.rect_stroke(body, 4, Stroke::new(1.5, MUTED), StrokeKind::Inside);
        painter.rect_filled(
            Rect::from_min_size(at + vec2(35.0, 5.0), vec2(3.0, 7.0)),
            1,
            MUTED,
        );
        if let Some(percent) = percent {
            let color = match percent {
                0..=15 => RED,
                16..=35 => YELLOW,
                _ => GREEN,
            };
            let width = 28.0 * f32::from(percent.min(100)) / 100.0;
            painter.rect_filled(
                Rect::from_min_size(at + vec2(3.0, 3.0), vec2(width, 11.0)),
                2,
                color,
            );
        }
        let text = percent.map_or("?".to_owned(), |p| format!("{p}%"));
        let line = Rect::from_min_size(at + vec2(46.0, -6.0), vec2(64.0, 30.0));
        self.bold(line, Align2::LEFT_CENTER, &text, 20.0, TEXT);
        if let Some(charging) = charging {
            let line = Rect::from_min_size(at + vec2(46.0, 22.0), vec2(64.0, 18.0));
            self.text(line, Align2::LEFT_CENTER, charging, 12.0, YELLOW);
        }
    }
}

fn chevron(ui: &Ui, center: Pos2, color: Color32) {
    let points = [vec2(-4.0, -2.0), vec2(0.0, 2.0), vec2(4.0, -2.0)].map(|v: Vec2| center + v);
    ui.painter().line(points.to_vec(), Stroke::new(1.5, color));
}

/// Shows where the keyboard is.
fn focus_ring(ui: &Ui, response: &Response, rect: Rect, radius: u8) {
    if response.has_focus() {
        ui.painter()
            .rect_stroke(rect, radius, FOCUS, StrokeKind::Outside);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, Event, Modifiers, PointerButton, RawInput};

    #[test]
    fn slider_follows_the_mouse() {
        let ctx = Context::default();
        let place = Rect::from_min_size(pos2(100.0, 100.0), vec2(200.0, 22.0));
        let mut zoom = 1.0;
        let mut frame = |events: Vec<Event>| {
            let mut stopped = false;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let mut canvas = Canvas {
                    ui,
                    origin: Pos2::ZERO,
                };
                stopped = canvas
                    .slider(place, &mut zoom, 0.6..=10.0, true)
                    .drag_stopped();
            });
            output.textures_delta.clear(); // nothing draws it
            (zoom, stopped)
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(vec![]);
        frame(vec![Event::PointerMoved(pos2(150.0, 110.0))]);
        let (pressed, _) = frame(vec![button(pos2(150.0, 110.0), true)]);
        let (dragged, _) = frame(vec![Event::PointerMoved(pos2(250.0, 110.0))]);
        let (released, stopped) = frame(vec![button(pos2(250.0, 110.0), false)]);
        assert!(1.0 < pressed && pressed < dragged, "{pressed} {dragged}");
        assert!(dragged < 10.0 && dragged == released && stopped);
    }
}
