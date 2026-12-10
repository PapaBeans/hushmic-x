use eframe::egui;

use super::{widgets::Button, Icon};

/// Top, side, and bottom padding of the Live page.
pub const PAD: (f32, f32, f32) = (28.0, 32.0, 32.0);
pub const PAD_COMPACT: (f32, f32, f32) = (20.0, 24.0, 24.0);
pub const CARD_PAD: f32 = 16.0;

/// Keep the control the same width through a mute toggle.
pub fn mute<'a>(
    ctx: &egui::Context,
    muted: bool,
    label: &'a str,
    muted_label: &'a str,
) -> Button<'a> {
    let width = Button::secondary(label)
        .sm()
        .icon(Icon::Mic)
        .width(ctx)
        .max(
            Button::secondary(muted_label)
                .sm()
                .icon(Icon::MicOff)
                .width(ctx),
        );
    Button::secondary(if muted { muted_label } else { label })
        .sm()
        .icon(if muted { Icon::MicOff } else { Icon::Mic })
        .alarm(muted)
        .min_width(width)
}
