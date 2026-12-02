//! Spectral theme, derived from settings each frame.

use crate::gfx::{Color, blend};
use crate::settings;

#[derive(Clone, Copy)]
pub struct Theme {
    pub bg: Color,
    pub surface: Color,
    pub surface2: Color,
    pub hover: Color,
    pub border: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub warn: Color,
    pub bad: Color,
    pub ok: Color,
    pub radius: i32,
    /// Opacity of translucent panels (0-255).
    pub alpha: u32,
    pub glow: bool,
    pub shadows: bool,
    #[allow(dead_code)]
    pub high_contrast: bool,
}

impl Theme {
    pub fn current() -> Theme {
        let accent = settings::ACCENTS[settings::get("accent") as usize % settings::ACCENTS.len()].1;
        let hc = settings::on("high_contrast");
        let alpha = if settings::on("transparency") && !hc {
            (settings::get("panel_opacity") as u32 * 255 / 100).min(255)
        } else {
            255
        };
        let radius = [0, 4, 8, 14][settings::get("corners") as usize % 4];
        if hc {
            return Theme {
                bg: 0x000000,
                surface: 0x000000,
                surface2: 0x101010,
                hover: 0x262626,
                border: 0xFFFFFF,
                text: 0xFFFFFF,
                dim: 0xE0E0E0,
                faint: 0xA0A0A0,
                accent: 0xFFFF00,
                on_accent: 0x000000,
                warn: 0xFFB547,
                bad: 0xFF4D6D,
                ok: 0x3DFFB0,
                radius,
                alpha: 255,
                glow: false,
                shadows: false,
                high_contrast: true,
            };
        }
        Theme {
            bg: 0x07090D,
            surface: 0x0C1118,
            surface2: 0x121A24,
            hover: blend(0x121A24, accent, 28),
            border: blend(0x1A2632, accent, 18),
            text: 0xCFEFFF,
            dim: 0x86A3B4,
            faint: 0x4F6676,
            accent,
            on_accent: 0x041016,
            warn: 0xFFB547,
            bad: 0xFF4D6D,
            ok: 0x3DFFB0,
            radius,
            alpha,
            glow: settings::on("glow"),
            shadows: settings::on("shadows"),
            high_contrast: false,
        }
    }

    pub fn accent_soft(&self) -> Color {
        blend(self.surface2, self.accent, 60)
    }
}
