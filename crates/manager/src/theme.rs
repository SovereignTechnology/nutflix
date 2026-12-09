//! Fonts and spacing. The fonts are compiled in (Go Regular and Go Mono, BSD-3-Clause;
//! `fonts/LICENSE`): nothing is read from the system's font directories. They cover Latin,
//! Greek and Cyrillic; other scripts in a title show as boxes.

use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

const REGULAR: &[u8] = include_bytes!("../fonts/Go-Regular.ttf");
const MONO: &[u8] = include_bytes!("../fonts/Go-Mono.ttf");

/// The fonts as egui takes them: Go Regular for text, Go Mono for addresses and numbers.
pub fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::empty();
    fonts
        .font_data
        .insert("go".into(), Arc::new(FontData::from_static(REGULAR)));
    fonts
        .font_data
        .insert("go-mono".into(), Arc::new(FontData::from_static(MONO)));
    fonts.families.insert(
        FontFamily::Proportional,
        vec!["go".into(), "go-mono".into()],
    );
    fonts
        .families
        .insert(FontFamily::Monospace, vec!["go-mono".into(), "go".into()]);
    fonts
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
    });
}
