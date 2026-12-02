//! Embedded fonts with full coverage for
//! German, Turkish, Spanish and French.
//!
//! Noto Sans and Noto Sans Mono contain all Turkish special characters
//! (for example İ, ı, ğ, Ğ, ş, Ş, ç) as well as the o- and u-umlaut and
//! the Spanish and French accents. Embedding makes rendering independent
//! of the fonts installed on the system.

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use std::sync::Arc;

const PROPORTIONAL_NAME: &str = "NotoSans";
const MONOSPACE_NAME: &str = "NotoSansMono";

pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        PROPORTIONAL_NAME.to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/NotoSans-Regular.ttf"
        ))),
    );
    fonts.font_data.insert(
        MONOSPACE_NAME.to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/NotoSansMono-Regular.ttf"
        ))),
    );

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, PROPORTIONAL_NAME.to_owned());
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, MONOSPACE_NAME.to_owned());

    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    #[test]
    fn fonts_are_embedded() {
        assert!(include_bytes!("../../assets/NotoSans-Regular.ttf").len() > 100_000);
        assert!(include_bytes!("../../assets/NotoSansMono-Regular.ttf").len() > 100_000);
    }
}
