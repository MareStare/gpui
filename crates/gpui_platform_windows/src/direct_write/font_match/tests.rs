use super::super::{DirectWriteTextSystem, get_name};
use super::{face_axis_values, font_collection};
use anyhow::{Context as _, Result};
use gpui::{
    Font, FontFallbacks, FontFeatures, FontId, FontRun, FontStyle, FontWeight, PlatformTextSystem,
    px,
};
use std::{borrow::Cow, sync::Arc};
use windows::{
    Win32::Graphics::DirectWrite::*,
    core::{BOOL, HSTRING, Interface as _, PCWSTR, w},
};

const INTER_VARIABLE: &[u8] =
    include_bytes!("../../../../../assets/fonts/inter/InterVariable-subset.ttf");
const IBM_PLEX_SANS: &[u8] =
    include_bytes!("../../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");

fn axis_value(
    text_system: &DirectWriteTextSystem,
    font_id: FontId,
    tag: DWRITE_FONT_AXIS_TAG,
) -> Result<f32> {
    face_axis_values(text_system.state.read().fonts[font_id.0].face())?
        .iter()
        .find(|value| value.axisTag == tag)
        .map(|value| value.value)
        .with_context(|| format!("The font face has no axis {:?}", tag.0.to_le_bytes()))
}

fn simulations(text_system: &DirectWriteTextSystem, font_id: FontId) -> DWRITE_FONT_SIMULATIONS {
    // SAFETY: The face is a live COM interface, and the call takes no pointers.
    unsafe {
        text_system.state.read().fonts[font_id.0]
            .face()
            .GetSimulations()
    }
}

fn full_name(text_system: &DirectWriteTextSystem, font_id: FontId) -> Result<String> {
    let state = text_system.state.read();
    let mut names = None;
    let mut exists = BOOL::default();
    // SAFETY: The face is a live COM interface. The call writes to two locals.
    unsafe {
        state.fonts[font_id.0].face().GetInformationalStrings(
            DWRITE_INFORMATIONAL_STRING_FULL_NAME,
            &mut names,
            &mut exists,
        )?
    };
    get_name(
        names.context("The font face has no full name")?,
        &HSTRING::from("en-us"),
    )
}

/// Lays out one character of the text with each font.
fn layout_font_ids(
    text_system: &DirectWriteTextSystem,
    text: &str,
    font_ids: &[FontId],
) -> Vec<FontId> {
    let runs: Vec<_> = text
        .chars()
        .zip(font_ids)
        .map(|(character, &font_id)| FontRun {
            len: character.len_utf8(),
            font_id,
        })
        .collect();
    let layout = text_system.layout_line(text, px(16.0), &runs);
    layout.runs.iter().map(|run| run.font_id).collect()
}

// The optical size axis of Inter 4 Variable has a "Text" value that is not
// elidable. Its weight-stretch-style family is "Inter Variable Text".
#[test]
fn variable_font_matches_typographic_family_and_weight_axis() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    let weights = [400.0, 500.0, 550.0, 600.0, 700.0];
    for family in ["Inter Variable", "Inter Variable Text"] {
        let mut font_ids = Vec::new();
        for weight in weights {
            let font = Font {
                family: family.into(),
                weight: FontWeight(weight),
                ..Default::default()
            };
            let font_id = text_system.font_id(&font)?;
            assert_eq!(
                axis_value(&text_system, font_id, DWRITE_FONT_AXIS_TAG_WEIGHT)?,
                weight,
                "{family}, {weight}"
            );
            font_ids.push(font_id);
        }
        assert_eq!(
            layout_font_ids(&text_system, "Hambu", &font_ids),
            font_ids,
            "{family}"
        );
    }
    let names = text_system.all_font_names();
    assert!(names.iter().any(|name| name == "Inter Variable"));
    assert!(!names.iter().any(|name| name == "Inter Variable Text"));
    Ok(())
}

// Bahnschrift is a system font with a width axis. Its weight-stretch-style
// family "Bahnschrift Condensed" has the width 75.
#[test]
fn family_name_keeps_the_axes_it_implies() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    let mut font_ids = Vec::new();
    for weight in [400.0, 700.0] {
        let font_id = text_system.font_id(&Font {
            family: "Bahnschrift Condensed".into(),
            weight: FontWeight(weight),
            ..Default::default()
        })?;
        assert_eq!(
            axis_value(&text_system, font_id, DWRITE_FONT_AXIS_TAG_WIDTH)?,
            75.0
        );
        font_ids.push(font_id);
    }
    assert_eq!(layout_font_ids(&text_system, "ab", &font_ids), font_ids);
    // "Segoe UI Semibold" names the faces of the weight 600.
    let semibold = text_system.font_id(&Font {
        family: "Segoe UI Semibold".into(),
        ..Default::default()
    })?;
    assert_eq!(full_name(&text_system, semibold)?, "Segoe UI Semibold");
    assert_eq!(layout_font_ids(&text_system, "a", &[semibold]), [semibold]);
    Ok(())
}

#[test]
fn fallback_matches_typographic_family_of_added_font() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![
        Cow::Borrowed(IBM_PLEX_SANS),
        Cow::Borrowed(INTER_VARIABLE),
    ])?;
    let inter = text_system.font_id(&Font {
        family: "Inter Variable".into(),
        ..Default::default()
    })?;
    let plex = text_system.font_id(&Font {
        family: "IBM Plex Sans".into(),
        fallbacks: Some(FontFallbacks::from_fonts(vec!["Inter Variable".into()])),
        ..Default::default()
    })?;
    // IBM Plex Sans has no glyph for U+2318.
    assert_eq!(
        layout_font_ids(&text_system, "a\u{2318}", &[plex, plex]),
        [plex, inter]
    );
    Ok(())
}

#[test]
fn fallback_face_keeps_its_axes() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    let inter = text_system.font_id(&Font {
        family: "Inter Variable".into(),
        weight: FontWeight(650.0),
        fallbacks: Some(FontFallbacks::from_fonts(vec![
            "Bahnschrift Condensed".into(),
        ])),
        ..Default::default()
    })?;
    // The Inter subset has no glyph for U+00E9.
    let font_ids = layout_font_ids(&text_system, "a\u{e9}", &[inter, inter]);
    let fallback = font_ids[1];
    assert_ne!(fallback, inter);
    assert_eq!(
        (
            axis_value(&text_system, fallback, DWRITE_FONT_AXIS_TAG_WIDTH)?,
            axis_value(&text_system, fallback, DWRITE_FONT_AXIS_TAG_WEIGHT)?,
        ),
        (75.0, 650.0)
    );
    assert_eq!(
        layout_font_ids(&text_system, "\u{e9}", &[fallback]),
        [fallback]
    );
    Ok(())
}

/// The font id of the fallback that draws the second character of the
/// text, with the font of the family, the weight and the style.
fn fallback_font_id(
    text_system: &DirectWriteTextSystem,
    text: &str,
    family: &str,
    weight: FontWeight,
    style: FontStyle,
    fallback: &str,
) -> Result<FontId> {
    let font_id = text_system.font_id(&Font {
        family: family.into(),
        weight,
        style,
        fallbacks: Some(FontFallbacks::from_fonts(vec![fallback.into()])),
        ..Default::default()
    })?;
    let font_ids = layout_font_ids(text_system, text, &[font_id, font_id]);
    assert_eq!(font_ids.len(), 2, "{family}, {fallback}");
    assert_ne!(font_ids[1], font_id, "{family}, {fallback}");
    Ok(font_ids[1])
}

// DirectWrite simulates a fallback face from the axis values of the run.
// Inter goes up to the weight 900 and Consolas up to 700, and Segoe UI
// has the weight 700 and MV Boli only 400. MV Boli has a slant of its
// own. The Inter subset has no glyph for U+00E9, and Segoe UI and Arial
// have none for U+0780.
#[test]
fn fallback_face_takes_the_simulations_of_its_match() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    for (text, family, weight, style, fallback, expected) in [
        (
            "a\u{e9}",
            "Inter Variable",
            FontWeight::BLACK,
            FontStyle::Normal,
            "Consolas",
            DWRITE_FONT_SIMULATIONS_NONE,
        ),
        (
            "a\u{780}",
            "Segoe UI",
            FontWeight::BOLD,
            FontStyle::Normal,
            "MV Boli",
            DWRITE_FONT_SIMULATIONS_BOLD,
        ),
        (
            "a\u{780}",
            "Arial",
            FontWeight::NORMAL,
            FontStyle::Italic,
            "MV Boli",
            DWRITE_FONT_SIMULATIONS_NONE,
        ),
    ] {
        let fallback = fallback_font_id(&text_system, text, family, weight, style, fallback)?;
        assert_eq!(
            simulations(&text_system, fallback),
            expected,
            "{family}, {fallback:?}"
        );
        let text = &text[1..];
        assert_eq!(layout_font_ids(&text_system, text, &[fallback]), [fallback]);
    }
    Ok(())
}

// A layout draws a missing character of each run with the fallbacks of
// the font of that run, as a layout of that font alone does. The Inter
// subset has no glyph for U+00E9, and Consolas and IBM Plex Sans have
// none for U+2318.
#[test]
fn each_run_takes_the_fallbacks_of_its_font() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![
        Cow::Borrowed(INTER_VARIABLE),
        Cow::Borrowed(IBM_PLEX_SANS),
    ])?;
    let font = |family: &str, weight, style, fallbacks: &[&str]| {
        text_system.font_id(&Font {
            family: family.into(),
            weight,
            style,
            fallbacks: (!fallbacks.is_empty()).then(|| {
                FontFallbacks::from_fonts(fallbacks.iter().map(|&name| name.into()).collect())
            }),
            ..Default::default()
        })
    };
    let (normal, medium, bold) = (FontWeight::NORMAL, FontWeight::MEDIUM, FontWeight::BOLD);
    let (upright, italic) = (FontStyle::Normal, FontStyle::Italic);
    let inter = |weight, style| font("Inter Variable", weight, style, &["Consolas"]);
    let consolas = |weight| font("Consolas", weight, upright, &["Inter Variable"]);
    for (character, first, second) in [
        ('\u{e9}', inter(normal, upright)?, inter(bold, upright)?),
        ('\u{e9}', inter(bold, upright)?, inter(normal, upright)?),
        ('\u{e9}', inter(normal, italic)?, inter(normal, upright)?),
        ('\u{e9}', inter(normal, upright)?, inter(normal, italic)?),
        ('\u{2318}', consolas(normal)?, consolas(bold)?),
        // Both fonts match Consolas Regular, and each matches its own
        // weight of Inter.
        ('\u{2318}', consolas(normal)?, consolas(medium)?),
        ('\u{2318}', consolas(medium)?, consolas(normal)?),
        (
            '\u{2318}',
            consolas(normal)?,
            font("Consolas", bold, upright, &[])?,
        ),
        (
            '\u{2318}',
            font("IBM Plex Sans", normal, upright, &["Inter Variable"])?,
            font("Consolas", normal, upright, &[])?,
        ),
    ] {
        assert_ne!(first, second);
        let text = format!("a{character}");
        let alone = |font_id| layout_font_ids(&text_system, &text, &[font_id, font_id]);
        assert_eq!(
            layout_font_ids(
                &text_system,
                &text.repeat(2),
                &[first, first, second, second]
            ),
            [alone(first), alone(second)].concat(),
            "{first:?}, {second:?}"
        );
    }
    Ok(())
}

#[test]
fn fallback_matches_the_weight_of_the_font() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    // DirectWrite ranks Calibri Light made bold first for the weight 600.
    let inter = text_system.font_id(&Font {
        family: "Inter Variable".into(),
        weight: FontWeight::SEMIBOLD,
        fallbacks: Some(FontFallbacks::from_fonts(vec!["Calibri".into()])),
        ..Default::default()
    })?;
    // The Inter subset has no glyph for U+00E9.
    let calibri = layout_font_ids(&text_system, "a\u{e9}", &[inter, inter])[1];
    assert_eq!(full_name(&text_system, calibri)?, "Calibri Bold");
    assert_eq!(
        simulations(&text_system, calibri),
        DWRITE_FONT_SIMULATIONS_NONE
    );
    // Consolas has no face of the weight 500, and the font takes the
    // weight 400. The variable fallback takes 500.
    let consolas = text_system.font_id(&Font {
        family: "Consolas".into(),
        weight: FontWeight::MEDIUM,
        fallbacks: Some(FontFallbacks::from_fonts(vec!["Inter Variable".into()])),
        ..Default::default()
    })?;
    // Consolas has no glyph for U+2318.
    let inter = layout_font_ids(&text_system, "a\u{2318}", &[consolas, consolas])[1];
    assert_ne!(inter, consolas);
    assert_eq!(
        axis_value(&text_system, inter, DWRITE_FONT_AXIS_TAG_WEIGHT)?,
        500.0
    );
    for font_id in [calibri, inter] {
        assert_eq!(layout_font_ids(&text_system, "a", &[font_id]), [font_id]);
    }
    Ok(())
}

#[test]
fn match_prefers_a_face_that_needs_no_simulation() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    // DirectWrite ranks Calibri Light made bold first for the weight 600.
    let calibri = text_system.font_id(&Font {
        family: "Calibri".into(),
        weight: FontWeight::SEMIBOLD,
        ..Default::default()
    })?;
    assert_eq!(full_name(&text_system, calibri)?, "Calibri Bold");
    assert_eq!(
        simulations(&text_system, calibri),
        DWRITE_FONT_SIMULATIONS_NONE
    );
    // DirectWrite ranks Consolas Bold made bolder first for the weight 900.
    let consolas = text_system.font_id(&Font {
        family: "Consolas".into(),
        weight: FontWeight::BLACK,
        ..Default::default()
    })?;
    assert_eq!(full_name(&text_system, consolas)?, "Consolas Bold");
    assert_eq!(
        simulations(&text_system, consolas),
        DWRITE_FONT_SIMULATIONS_NONE
    );
    let mut font_ids = vec![calibri, consolas];
    // DirectWrite ranks Franklin Gothic Medium made bold before Franklin
    // Gothic Demi and Heavy for the weight 700. Not every system has
    // these bold faces.
    let franklin_gothic = |weight| {
        text_system.font_id(&Font {
            family: "Franklin Gothic".into(),
            weight,
            ..Default::default()
        })
    };
    let demi = franklin_gothic(FontWeight::SEMIBOLD)?;
    if full_name(&text_system, demi)? == "Franklin Gothic Demi" {
        let bold = franklin_gothic(FontWeight::BOLD)?;
        assert!(axis_value(&text_system, bold, DWRITE_FONT_AXIS_TAG_WEIGHT)? >= 600.0);
        assert_eq!(
            simulations(&text_system, bold),
            DWRITE_FONT_SIMULATIONS_NONE
        );
        font_ids.push(bold);
    }
    for font_id in font_ids {
        assert_eq!(layout_font_ids(&text_system, "a", &[font_id]), [font_id]);
    }
    Ok(())
}

#[test]
fn match_prefers_a_real_slanted_face() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    let font_id = |family: &str, weight, style| {
        text_system.font_id(&Font {
            family: family.into(),
            weight,
            style,
            ..Default::default()
        })
    };
    // DirectWrite ranks Arial made oblique before Arial Italic.
    let oblique = font_id("Arial", FontWeight::NORMAL, FontStyle::Oblique)?;
    assert_eq!(full_name(&text_system, oblique)?, "Arial Italic");
    // Arial Black has no italic face.
    let black = font_id("Arial", FontWeight::BLACK, FontStyle::Italic)?;
    assert_eq!(full_name(&text_system, black)?, "Arial Bold Italic");
    // MV Boli has a slant of its own.
    let mv_boli = font_id("MV Boli", FontWeight::NORMAL, FontStyle::Italic)?;
    for font_id in [oblique, black, mv_boli] {
        assert_eq!(
            simulations(&text_system, font_id),
            DWRITE_FONT_SIMULATIONS_NONE
        );
        assert_eq!(layout_font_ids(&text_system, "a", &[font_id]), [font_id]);
    }
    Ok(())
}

// Segoe UI has the weights 300, 350, 400, 600, 700 and 900.
#[test]
fn match_takes_the_weight_in_the_order_of_css() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    for (weight, name) in [
        (100.0, "Segoe UI Light"),
        (350.0, "Segoe UI Semilight"),
        (380.0, "Segoe UI Semilight"),
        (450.0, "Segoe UI"),
        (500.0, "Segoe UI"),
        (550.0, "Segoe UI Semibold"),
        (800.0, "Segoe UI Black"),
    ] {
        let font_id = text_system.font_id(&Font {
            family: "Segoe UI".into(),
            weight: FontWeight(weight),
            ..Default::default()
        })?;
        assert_eq!(full_name(&text_system, font_id)?, name, "{weight}");
    }
    Ok(())
}

#[test]
fn full_name_finds_its_face() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    let font_id = text_system.font_id(&Font {
        family: "Arial Bold".into(),
        ..Default::default()
    })?;
    assert_eq!(full_name(&text_system, font_id)?, "Arial Bold");
    assert_eq!(
        simulations(&text_system, font_id),
        DWRITE_FONT_SIMULATIONS_NONE
    );
    assert_eq!(layout_font_ids(&text_system, "a", &[font_id]), [font_id]);
    Ok(())
}

#[test]
fn fonts_that_share_a_face_keep_their_font_ids() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    let inter = Font {
        family: "Inter Variable".into(),
        ..Default::default()
    };
    let plain = text_system.font_id(&inter)?;
    let no_contextual_alternates = text_system.font_id(&Font {
        features: FontFeatures(Arc::new(vec![("calt".into(), 0)])),
        ..inter
    })?;
    assert_ne!(plain, no_contextual_alternates);
    for font_ids in [
        [plain, no_contextual_alternates],
        [no_contextual_alternates, plain],
    ] {
        assert_eq!(layout_font_ids(&text_system, "ab", &font_ids), font_ids);
    }
    // Fonts that match one face with the same features share a font id.
    // Consolas has the weights 400 and 700, and MV Boli only 400, which
    // gets a bold simulation for each weight from 600.
    let font_id = |family: &str, weight| {
        text_system.font_id(&Font {
            family: family.into(),
            weight: FontWeight(weight),
            ..Default::default()
        })
    };
    assert_eq!(font_id("Consolas", 600.0)?, font_id("Consolas", 700.0)?);
    assert_eq!(font_id("MV Boli", 700.0)?, font_id("MV Boli", 900.0)?);
    Ok(())
}

#[test]
fn name_falls_back_to_the_first_one() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    let components = &text_system.components;
    let family = HSTRING::from("Inter Test");
    // SAFETY: The interfaces are live. The font data is static, so it outlives the file
    // reference that reads it with no owner. `AddFont` reads the slices and the strings,
    // which live past the call.
    let collection = unsafe {
        let file = components
            .in_memory_loader
            .CreateInMemoryFontFileReference(
                &components.factory,
                INTER_VARIABLE.as_ptr().cast(),
                INTER_VARIABLE.len() as _,
                None,
            )?;
        let builder = components.factory.CreateFontSetBuilder()?;
        builder.AddFont(
            &file,
            0,
            DWRITE_FONT_SIMULATIONS_NONE,
            &[],
            &[],
            &[DWRITE_FONT_PROPERTY {
                propertyId: DWRITE_FONT_PROPERTY_ID_TYPOGRAPHIC_FAMILY_NAME,
                propertyValue: PCWSTR(family.as_ptr()),
                localeName: w!("ja-jp"),
            }],
        )?;
        font_collection(&components.factory, &builder.CreateFontSet()?)?
    };
    // The names can read the memory of the collection. Keep the
    // collection alive while the test reads them.
    // SAFETY: `collection` is a live COM interface and has one family.
    let names = unsafe { collection.GetFontFamily(0)?.GetFamilyNames()? };
    assert_eq!(get_name(names, &HSTRING::from("en-us"))?, "Inter Test");
    Ok(())
}

#[test]
fn face_in_no_collection_gets_a_font_id() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    let components = &text_system.components;
    // SAFETY: The interfaces are live. The font data is static, so it outlives the file
    // reference that reads it with no owner.
    let face: IDWriteFontFace3 = unsafe {
        let file = components
            .in_memory_loader
            .CreateInMemoryFontFileReference(
                &components.factory,
                INTER_VARIABLE.as_ptr().cast(),
                INTER_VARIABLE.len() as _,
                None,
            )?;
        components
            .factory
            .CreateFontFace(
                DWRITE_FONT_FACE_TYPE_TRUETYPE,
                &[Some(file)],
                0,
                DWRITE_FONT_SIMULATIONS_NONE,
            )?
            .cast()?
    };
    let font_id = text_system
        .state
        .write()
        .drawn_font_id(components, None, &face, || Ok(Default::default()))
        .context("The face got no font id")?;
    assert!(*text_system.state.read().fonts[font_id.0].face() == face);
    assert_eq!(layout_font_ids(&text_system, "a", &[font_id]), [font_id]);
    Ok(())
}

#[test]
fn added_font_becomes_fallback_of_resolved_font() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    text_system.add_fonts(vec![Cow::Borrowed(IBM_PLEX_SANS)])?;
    let plex_font = Font {
        family: "IBM Plex Sans".into(),
        fallbacks: Some(FontFallbacks::from_fonts(vec!["Inter Variable".into()])),
        ..Default::default()
    };
    text_system.font_id(&plex_font)?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    let plex = text_system.font_id(&plex_font)?;
    let inter = text_system.font_id(&Font {
        family: "Inter Variable".into(),
        ..Default::default()
    })?;
    // IBM Plex Sans has no glyph for U+2318.
    assert_eq!(
        layout_font_ids(&text_system, "a\u{2318}", &[plex, plex]),
        [plex, inter]
    );
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn a_variable_face_draws_each_requested_weight() -> Result<()> {
    gpui::variable_font_conformance::draws_each_requested_weight(&DirectWriteTextSystem::new()?)
}

#[cfg(feature = "test-support")]
#[test]
fn a_variable_face_draws_the_nearest_weight_of_its_axis() -> Result<()> {
    gpui::variable_font_conformance::draws_the_nearest_weight_of_the_axis(
        &DirectWriteTextSystem::new()?,
    )
}

#[cfg(feature = "test-support")]
#[test]
fn a_face_draws_the_nearest_whole_weight() -> Result<()> {
    gpui::variable_font_conformance::draws_the_nearest_whole_weight(Arc::new(
        DirectWriteTextSystem::new()?,
    ))
}

#[cfg(feature = "test-support")]
#[test]
fn a_fallback_face_draws_at_the_weight_of_its_run() -> Result<()> {
    gpui::variable_font_conformance::fallback_draws_at_the_weight_of_its_run(
        &DirectWriteTextSystem::new()?,
    )
}

#[cfg(feature = "test-support")]
#[test]
fn a_variable_face_draws_the_default_optical_size_at_each_size() -> Result<()> {
    gpui::variable_font_conformance::draws_the_default_optical_size(&DirectWriteTextSystem::new()?)
}

#[cfg(feature = "test-support")]
#[test]
fn many_weights_in_many_sizes_load_one_font_per_drawn_weight() -> Result<()> {
    gpui::variable_font_conformance::loads_one_font_per_drawn_weight(&DirectWriteTextSystem::new()?)
}

#[test]
fn adding_fonts_keeps_the_ids_of_unchanged_fonts() -> Result<()> {
    let text_system = DirectWriteTextSystem::new()?;
    let font = Font {
        family: "Segoe UI".into(),
        ..Default::default()
    };
    let font_id = text_system.font_id(&font)?;
    text_system.add_fonts(vec![Cow::Borrowed(INTER_VARIABLE)])?;
    assert_eq!(text_system.font_id(&font)?, font_id);
    assert_eq!(text_system.state.read().fonts.len(), 1);
    Ok(())
}
