pub mod app;
#[cfg(debug_assertions)]
pub mod devtools;
pub mod highlight;
pub mod reorder;
pub mod tabs;
pub mod toast;
pub mod widgets;

pub use app::{StartupOptions, USAGE, WorkbenchApp};

/// egui's bundled fonts, plus Hack (the monospace font) as a last-resort
/// fallback for proportional text: symbols such as `→`, `●` and `▲` exist
/// only in Hack and would otherwise render as empty boxes.
pub fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional)
        && !family.iter().any(|f| f == "Hack")
    {
        family.push("Hack".to_owned());
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod glyph_tests {
    //! Every non-ASCII character used in the UI must exist in egui's bundled
    //! fonts, otherwise it renders as a "tofu" box.

    use egui::{FontFamily, FontId};

    const UI_SOURCES: &[(&str, &str)] = &[
        ("app.rs", include_str!("app.rs")),
        ("reorder.rs", include_str!("reorder.rs")),
        ("highlight.rs", include_str!("highlight.rs")),
        ("toast.rs", include_str!("toast.rs")),
        ("tabs/mod.rs", include_str!("tabs/mod.rs")),
        (
            "tabs/column_reorder.rs",
            include_str!("tabs/column_reorder.rs"),
        ),
        (
            "tabs/query_dashboard.rs",
            include_str!("tabs/query_dashboard.rs"),
        ),
        (
            "tabs/cascade_delete.rs",
            include_str!("tabs/cascade_delete.rs"),
        ),
        ("tabs/key_remap.rs", include_str!("tabs/key_remap.rs")),
        (
            "widgets/data_table.rs",
            include_str!("widgets/data_table.rs"),
        ),
        (
            "widgets/script_view.rs",
            include_str!("widgets/script_view.rs"),
        ),
    ];

    #[test]
    fn all_ui_glyphs_are_in_the_bundled_fonts() {
        let ctx = egui::Context::default();
        super::configure_fonts(&ctx);
        // One pass so the font atlas is initialised.
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
        output.textures_delta.clear();
        let mut missing = Vec::new();
        for (file, src) in UI_SOURCES {
            // Only string literals matter; comments may contain anything.
            let code: String = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            let mut chars: Vec<char> = code.chars().filter(|c| !c.is_ascii()).collect();
            chars.sort_unstable();
            chars.dedup();
            for c in chars {
                for family in [FontFamily::Proportional, FontFamily::Monospace] {
                    let font = FontId::new(14.0, family.clone());
                    if !ctx.fonts_mut(|f| f.has_glyph(&font, c)) {
                        missing.push(format!("{file}: {c:?} (U+{:04X}) in {family:?}", c as u32));
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "glyphs missing from fonts:\n{}",
            missing.join("\n")
        );
    }
}
