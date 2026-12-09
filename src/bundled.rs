use egui::{FontData, FontDefinitions, FontFamily};

/// Load some resource that is bundled with the application.
///
/// Supported paths:
/// - `.env.example`: Loads the bundled `.env.example` file.
pub(crate) enum BundledResource {
    DotEnvExample,
    CoreConfigMainnet,
    CoreConfigTestnet,
    CoreConfigDevnet,
}

impl BundledResource {
    /// Loads the resource as a byte slice.
    pub(crate) fn load(&self) -> &'static [u8] {
        match self {
            Self::DotEnvExample => include_bytes!("../.env.example"),
            Self::CoreConfigMainnet => include_bytes!("../dash_core_configs/mainnet.conf"),
            Self::CoreConfigTestnet => include_bytes!("../dash_core_configs/testnet.conf"),
            Self::CoreConfigDevnet => include_bytes!("../dash_core_configs/devnet.conf"),
        }
    }

    /// Writes the resource to a file. Creates directories if they do not exist.
    /// When overwriting, it will replace the file if it exists.
    ///
    /// Returns `Ok(true)` if the file was written, `Ok(false)` if it already existed and was not overwritten,
    /// or an `io::Error` if there was an issue writing the file.
    pub(crate) fn write_to_file(
        &self,
        path: &std::path::Path,
        overwrite: bool,
    ) -> std::io::Result<bool> {
        let exists = path.exists();
        if !exists || overwrite {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, self.load())?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// Load bundled fonts into an `egui::FontDefinitions`.
///
/// This function takes a vector of tuples where each tuple contains the font name and the path to the font file.
/// Path should be relative to the `assets/Fonts` directory.
pub fn fonts() -> Result<egui::FontDefinitions, Box<dyn std::error::Error>> {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        "noto_sans".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans/static/NotoSans-Regular.ttf"
        ))
        .into(),
    );

    // Symbol-block glyphs (e.g. ▾ U+25BE, ▸ U+25B8, ✓ U+2713) used as bare icon
    // glyphs are absent from the text and emoji fonts; this covers them.
    fonts.font_data.insert(
        "noto_sans_symbols2".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_Symbols2/static/NotoSansSymbols2-Regular.ttf"
        ))
        .into(),
    );

    // Insert each regional font
    fonts.font_data.insert(
        "noto_sans_sc".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_SC/static/NotoSansSC-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_tc".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_TC/static/NotoSansTC-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_jp".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_JP/static/NotoSansJP-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_kr".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_KR/static/NotoSansKR-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_thai".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_Thai/static/NotoSansThai-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_khmer".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_Khmer/static/NotoSansKhmer-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_arabic".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_Arabic/static/NotoSansArabic-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_hebrew".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_Hebrew/static/NotoSansHebrew-Light.ttf"
        ))
        .into(),
    );
    fonts.font_data.insert(
        "noto_sans_devanagari".to_owned(),
        FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans_Devanagari/static/NotoSansDevanagari-Light.ttf"
        ))
        .into(),
    );

    // Define fallback chain for proportional text
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .splice(
            ..,
            vec![
                "noto_sans".to_owned(),
                "Ubuntu-Light".into(),
                "emoji-icon-font".into(),
                "NotoEmoji-Regular".into(),
                "noto_sans_symbols2".to_owned(), // Unicode symbol-block icon glyphs
                "noto_sans_sc".to_owned(),       // Simplified Chinese
                "noto_sans_tc".to_owned(),       // Traditional Chinese
                "noto_sans_jp".to_owned(),       // Japanese
                "noto_sans_kr".to_owned(),       // Korean
                "noto_sans_thai".to_owned(),
                "noto_sans_khmer".to_owned(),
                "noto_sans_arabic".to_owned(),
                "noto_sans_hebrew".to_owned(),
                "noto_sans_devanagari".to_owned(),
            ],
        );

    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .splice(
            ..,
            vec![
                "Hack".into(),
                "Ubuntu-Light".into(),
                "emoji-icon-font".into(),
                "NotoEmoji-Regular".into(),
                "noto_sans_symbols2".to_owned(), // Unicode symbol-block icon glyphs
                "noto_sans".to_owned(),
                "noto_sans_sc".to_owned(), // Simplified Chinese
                "noto_sans_tc".to_owned(), // Traditional Chinese
                "noto_sans_jp".to_owned(), // Japanese
                "noto_sans_kr".to_owned(), // Korean
                "noto_sans_thai".to_owned(),
                "noto_sans_khmer".to_owned(),
                "noto_sans_arabic".to_owned(),
                "noto_sans_hebrew".to_owned(),
                "noto_sans_devanagari".to_owned(),
            ],
        );

    let strong = strong_font();
    fonts
        .font_data
        .insert(strong.name.clone(), strong.data.into());
    let mut fallbacks = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    fallbacks.insert(0, strong.name);
    fonts
        .families
        .insert(FontFamily::Name(STRONG_FONT_FAMILY.into()), fallbacks);
    Ok(fonts)
}

/// Semibold text family; includes the proportional fallback chain in the app.
pub const STRONG_FONT_FAMILY: &str = "noto_sans_semibold";

fn strong_font() -> egui::epaint::text::FontInsert {
    egui::epaint::text::FontInsert {
        name: STRONG_FONT_FAMILY.into(),
        data: FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans/static/NotoSans-SemiBold.ttf"
        )),
        families: vec![egui::epaint::text::InsertFontFamily {
            family: FontFamily::Name(STRONG_FONT_FAMILY.into()),
            priority: egui::epaint::text::FontPriority::Highest,
        }],
    }
}

/// Installs the design-system faces in contexts that do not load the app assets.
///
/// As in [`fonts`], the semibold family falls back to the proportional faces.
/// Faces the context already holds are left as they are.
pub fn install_ui_fonts(ctx: &egui::Context) {
    use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
    let strong = FontFamily::Name(STRONG_FONT_FAMILY.into());
    ctx.add_font(FontInsert {
        name: "noto_sans".into(),
        data: FontData::from_static(include_bytes!(
            "../assets/Fonts/Noto_Sans/static/NotoSans-Regular.ttf"
        )),
        families: vec![
            InsertFontFamily {
                family: FontFamily::Proportional,
                priority: FontPriority::Highest,
            },
            InsertFontFamily {
                family: strong.clone(),
                priority: FontPriority::Lowest,
            },
        ],
    });
    ctx.add_font(strong_font());
    let mut defaults = FontDefinitions::default();
    for name in defaults
        .families
        .remove(&FontFamily::Proportional)
        .unwrap_or_default()
    {
        if let Some(data) = defaults.font_data.remove(&name) {
            ctx.add_font(FontInsert {
                name,
                data: std::sync::Arc::unwrap_or_clone(data),
                families: vec![InsertFontFamily {
                    family: strong.clone(),
                    priority: FontPriority::Lowest,
                }],
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{STRONG_FONT_FAMILY, fonts};
    use egui::FontFamily;

    /// A context themed without the app's font set keeps the proportional
    /// faces behind the semibold one, for glyphs the semibold face lacks.
    #[test]
    fn themed_context_keeps_proportional_fallbacks_for_the_strong_family() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply_theme(&ctx, crate::ui::theme::ThemeMode::Light);
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        let chain = ctx.fonts(|fonts| {
            fonts
                .definitions()
                .families
                .get(&FontFamily::Name(STRONG_FONT_FAMILY.into()))
                .cloned()
                .unwrap_or_default()
        });
        assert_eq!(chain.first().map(String::as_str), Some(STRONG_FONT_FAMILY));
        for name in &egui::FontDefinitions::default().families[&FontFamily::Proportional] {
            assert!(chain.contains(name), "{name} is missing from {chain:?}");
        }
    }

    #[test]
    fn every_font_in_a_family_has_its_data_bundled() {
        let fonts = fonts().expect("bundled fonts load");
        for (family, names) in &fonts.families {
            for name in names {
                assert!(
                    fonts.font_data.contains_key(name),
                    "font family {family:?} names {name:?}, which has no bundled font data"
                );
            }
        }
    }
}
