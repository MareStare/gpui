//! Finds fonts by a family name, a weight and a style.

use anyhow::{Context as _, Result};
use gpui::{FontStyle, FontWeight};
use gpui_util::ResultExt as _;
use smallvec::{SmallVec, smallvec};
use windows::{
    Win32::Graphics::DirectWrite::*,
    core::{HSTRING, Interface as _, PCWSTR, w},
};

use super::get_name;

pub(super) type FontAxisValues = SmallVec<[DWRITE_FONT_AXIS_VALUE; 4]>;

/// The lowest weight that counts as bold.
const BOLD_WEIGHT: f32 = DWRITE_FONT_WEIGHT_SEMI_BOLD.0 as f32;

/// The axes that each simulation changes.
const SIMULATED_AXES: [(DWRITE_FONT_SIMULATIONS, DWRITE_FONT_AXIS_TAG); 3] = [
    (DWRITE_FONT_SIMULATIONS_BOLD, DWRITE_FONT_AXIS_TAG_WEIGHT),
    (DWRITE_FONT_SIMULATIONS_OBLIQUE, DWRITE_FONT_AXIS_TAG_ITALIC),
    (DWRITE_FONT_SIMULATIONS_OBLIQUE, DWRITE_FONT_AXIS_TAG_SLANT),
];

/// Reads an array that DirectWrite fills, of a length that it gave before.
pub(super) fn read_array<T: Copy + Default>(
    len: u32,
    read: impl FnOnce(&mut [T]) -> windows::core::Result<()>,
) -> Result<SmallVec<[T; 4]>> {
    let mut values = smallvec![T::default(); len as usize];
    read(&mut values)?;
    Ok(values)
}

/// A font face and what a layout needs to draw it.
#[derive(Debug)]
pub(super) struct FontMatch {
    pub(super) face: IDWriteFontFace3,
    /// The axis values of the face itself. They do not show its simulations.
    face_values: FontAxisValues,
    /// The axis values that a layout draws the face with. DirectWrite makes
    /// the simulations from the values of the simulated axes.
    pub(super) axis_values: FontAxisValues,
    /// The axes that the font can change.
    variable_axes: SmallVec<[DWRITE_FONT_AXIS_TAG; 4]>,
    pub(super) family: HSTRING,
    file: IDWriteFontFile,
    face_index: u32,
}

impl FontMatch {
    /// The match of a face that a lookup or a layout with the requested axis
    /// values found.
    pub(super) fn new(
        face: IDWriteFontFace3,
        requested: &FontAxisValues,
        locale: &HSTRING,
    ) -> Result<Self> {
        let face_values = face_axis_values(&face)?;
        Self::with_values(face, face_values, requested, locale)
    }

    fn with_values(
        face: IDWriteFontFace3,
        face_values: FontAxisValues,
        requested: &FontAxisValues,
        locale: &HSTRING,
    ) -> Result<Self> {
        // SAFETY: `face` is a live COM interface, and the call takes no pointers.
        let simulations = unsafe { face.GetSimulations() };
        let mut axis_values = face_values.clone();
        for (_, tag) in SIMULATED_AXES
            .into_iter()
            .filter(|&(simulation, _)| simulations.contains(simulation))
        {
            let Some(requested) = requested.iter().find(|value| value.axisTag == tag) else {
                continue;
            };
            match axis_values.iter_mut().find(|value| value.axisTag == tag) {
                Some(value) => value.value = requested.value,
                None => axis_values.push(*requested),
            }
        }
        // SAFETY: `face` is a live COM interface, and the calls take no pointers.
        let (names, resource) = unsafe {
            (
                face.GetFamilyNames()?,
                face.cast::<IDWriteFontFace5>()?.GetFontResource()?,
            )
        };
        let family = HSTRING::from(get_name(names, locale)?);
        let ranges = read_array::<DWRITE_FONT_AXIS_RANGE>(
            // SAFETY: `resource` is a live COM interface, and the call takes no pointers.
            unsafe { resource.GetFontAxisCount() },
            // SAFETY: The call writes as many ranges as the font has axes, the length of
            // the slice.
            |ranges| unsafe { resource.GetFontAxisRanges(ranges) },
        )?;
        let variable_axes = ranges
            .iter()
            .filter(|range| range.minValue < range.maxValue)
            .map(|range| range.axisTag)
            .collect();
        // SAFETY: `resource` is a live COM interface, and the calls take no pointers.
        let (file, face_index) = unsafe { (resource.GetFontFile()?, resource.GetFontFaceIndex()) };
        Ok(Self {
            face,
            face_values,
            axis_values,
            variable_axes,
            family,
            file,
            face_index,
        })
    }

    /// A collection with the face of this match and no other, in the family
    /// `family`. A layout with that family draws the face at any axis values.
    pub(super) fn collection(
        &self,
        factory: &IDWriteFactory6,
        family: &HSTRING,
    ) -> Result<IDWriteFontCollection2> {
        one_face_collection(
            factory,
            &self.file,
            self.face_index,
            family,
            &self.face_values,
        )
    }

    /// A collection with the face of this match and no other, in the family
    /// of the match, for a fallback of a run with the axis values
    /// `run_values`. DirectWrite makes the simulations of a run from the axis
    /// values of the run and the axis values that the collection gives for
    /// the face. Thus the face gets the value of the run on each axis that a
    /// simulation changes, if the font has one value on that axis and the
    /// match has no such simulation. The run then gets only the simulations
    /// of this match.
    pub(super) fn fallback_collection(
        &self,
        factory: &IDWriteFactory6,
        run_values: &FontAxisValues,
    ) -> Result<IDWriteFontCollection2> {
        // SAFETY: `self.face` is a live COM interface, and the call takes no pointers.
        let simulations = unsafe { self.face.GetSimulations() };
        let takes_run_value = |tag| {
            !self.variable_axes.contains(&tag)
                && SIMULATED_AXES
                    .iter()
                    .any(|&(simulation, axis)| axis == tag && !simulations.contains(simulation))
        };
        let mut values = self.face_values.clone();
        for value in &mut values {
            if takes_run_value(value.axisTag)
                && let Some(run_value) = run_values
                    .iter()
                    .find(|run_value| run_value.axisTag == value.axisTag)
            {
                value.value = run_value.value;
            }
        }
        one_face_collection(factory, &self.file, self.face_index, &self.family, &values)
    }
}

/// A collection with one face of a font file, in the family `family` and at
/// the axis values `values`.
fn one_face_collection(
    factory: &IDWriteFactory6,
    file: &IDWriteFontFile,
    face_index: u32,
    family: &HSTRING,
    values: &FontAxisValues,
) -> Result<IDWriteFontCollection2> {
    // An axis range with one value keeps a variable font at that value.
    let ranges: SmallVec<[DWRITE_FONT_AXIS_RANGE; 4]> = values
        .iter()
        .map(|value| DWRITE_FONT_AXIS_RANGE {
            axisTag: value.axisTag,
            minValue: value.value,
            maxValue: value.value,
        })
        .collect();
    // The font set takes only these properties, and no property of the font
    // file.
    let properties = [
        DWRITE_FONT_PROPERTY_ID_TYPOGRAPHIC_FAMILY_NAME,
        DWRITE_FONT_PROPERTY_ID_WEIGHT_STRETCH_STYLE_FAMILY_NAME,
    ]
    .map(|id| DWRITE_FONT_PROPERTY {
        propertyId: id,
        propertyValue: PCWSTR(family.as_ptr()),
        localeName: w!(""),
    });
    // SAFETY: `factory` and `file` are live COM interfaces. `AddFont` reads the slices and
    // the property strings, which live past the call, and keeps no pointer into them.
    let font_set = unsafe {
        let builder = factory.CreateFontSetBuilder()?;
        builder.AddFont(
            file,
            face_index,
            DWRITE_FONT_SIMULATIONS_NONE,
            values,
            &ranges,
            &properties,
        )?;
        builder.CreateFontSet()?
    };
    font_collection(factory, &font_set)
}

fn face_axis_values(face: &IDWriteFontFace3) -> Result<FontAxisValues> {
    let face: IDWriteFontFace5 = face.cast()?;
    read_array(
        // SAFETY: `face` is a live COM interface, and the call takes no pointers.
        unsafe { face.GetFontAxisValueCount() },
        // SAFETY: The call writes as many values as the face has axes, the length of the
        // slice.
        |values| unsafe { face.GetFontAxisValues(values) },
    )
}

/// Groups the fonts into families by the typographic family name. A variable
/// font with an axis other than weight, width, italic and slant has one
/// typographic family, and a weight-stretch-style family for each value of
/// that axis. A lookup in this collection finds a family by either name, or
/// by the family name that GDI uses:
/// https://learn.microsoft.com/en-us/windows/win32/api/dwrite_3/ne-dwrite_3-dwrite_font_family_model
pub(super) fn font_collection(
    factory: &IDWriteFactory6,
    font_set: &IDWriteFontSet,
) -> Result<IDWriteFontCollection2> {
    // SAFETY: `factory` and `font_set` are live COM interfaces.
    Ok(unsafe {
        factory.CreateFontCollectionFromFontSet(font_set, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC)?
    })
}

/// The system fonts as of the last check for updates. DirectWrite keeps this
/// collection.
pub(super) fn system_font_collection(factory: &IDWriteFactory6) -> Result<IDWriteFontCollection2> {
    // SAFETY: `factory` is a live COM interface, and the call takes no pointers.
    Ok(unsafe { factory.GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC)? })
}

/// The system fonts after a check for updates. The check finds the fonts that
/// were installed after the last check, but it takes tens of milliseconds:
/// https://learn.microsoft.com/en-us/windows/win32/api/dwrite_3/nf-dwrite_3-idwritefactory3-getsystemfontcollection
pub(super) fn updated_system_font_collection(
    factory: &IDWriteFactory6,
) -> Result<IDWriteFontCollection2> {
    // SAFETY: `factory` is a live COM interface. The call writes the collection to a local
    // `Option` of an interface, which has the layout of a nullable interface pointer.
    let font_set = unsafe {
        let mut collection = None;
        IDWriteFactory3::GetSystemFontCollection(factory, false, &mut collection, true)?;
        collection
            .context("Failed to get system font collection")?
            .GetFontSet()?
    };
    font_collection(factory, &font_set)
}

/// The axis values of a weight and a style. The other axes keep the values of
/// the family, such as the width of a condensed family. Maps a style to the
/// italic and slant axes as WinUI does:
/// https://github.com/microsoft/microsoft-ui-xaml/blob/8463f45162149de0ec3ad7df752596893fe3e13e/dxaml/xcp/pal/win/inc/DWriteFontAndScriptServices.h#L55-L71
fn font_axis_values(weight: FontWeight, style: FontStyle) -> FontAxisValues {
    let (italic, slant) = match style {
        FontStyle::Normal => (0.0, 0.0),
        FontStyle::Italic => (1.0, -12.0),
        FontStyle::Oblique => (0.0, -20.0),
    };
    [
        (DWRITE_FONT_AXIS_TAG_WEIGHT, weight.0),
        (DWRITE_FONT_AXIS_TAG_ITALIC, italic),
        (DWRITE_FONT_AXIS_TAG_SLANT, slant),
    ]
    .into_iter()
    .map(|(tag, value)| DWRITE_FONT_AXIS_VALUE {
        axisTag: tag,
        value,
    })
    .collect()
}

/// Finds the font of a family nearest to a weight and a style, in the first
/// collection that has the family. A variable font takes the weight within its
/// range, also between its named instances:
/// https://learn.microsoft.com/en-us/windows/win32/api/dwrite_3/nf-dwrite_3-idwritefontcollection2-getmatchingfonts
pub(super) fn find_font(
    collections: &[&IDWriteFontCollection2],
    family: &HSTRING,
    weight: FontWeight,
    style: FontStyle,
    locale: &HSTRING,
) -> Option<FontMatch> {
    let axis_values = font_axis_values(weight, style);
    collections.iter().find_map(|&collection| {
        // A collection without the family gives an empty list.
        // SAFETY: `collection` is a live COM interface. The call reads the name and the axis
        // values, which live past the call.
        let fonts = unsafe { collection.GetMatchingFonts(family, &axis_values) }.log_err()?;
        ranked_candidates(&fonts, weight.0, style)
            .into_iter()
            .find_map(|candidate| candidate.into_match(&axis_values, locale).log_err())
    })
}

/// The fonts of the list from the best to the worst: the width nearest to the
/// width of the first font, then the style in the order of CSS, then a bold
/// face for a bold request, then the fewest simulations, then the weight in
/// the order of CSS. The order of DirectWrite breaks a tie. DirectWrite can put
/// a simulation first, such as a regular face made bold before the semibold
/// face, a bold face made bolder, or a regular face made oblique before the
/// italic face. The orders of CSS:
/// https://www.w3.org/TR/css-fonts-4/#font-style-matching
fn ranked_candidates(fonts: &IDWriteFontList2, weight: f32, style: FontStyle) -> Vec<Candidate> {
    // SAFETY: `fonts` is a live COM interface, and the call takes no pointers.
    let count = unsafe { fonts.GetFontCount() };
    let mut candidates: Vec<_> = (0..count)
        .filter_map(|index| {
            // SAFETY: `fonts` is a live COM interface, and the index is below its count.
            let font = unsafe { fonts.GetFont(index) }.log_err()?;
            Candidate::new(&font).log_err()
        })
        .collect();
    // A family name can imply a width, such as the name of a condensed family.
    let Some(width) = candidates.first().map(|candidate| candidate.width) else {
        return candidates;
    };
    let rank = |candidate: &Candidate| {
        (
            (candidate.width - width).abs(),
            candidate.style_rank(style),
            weight >= BOLD_WEIGHT && !candidate.is_bold(),
            candidate.simulations.0.count_ones(),
            weight_rank(candidate.weight, weight),
        )
    };
    // The sort is stable, so the order of DirectWrite breaks a tie.
    candidates.sort_by(|a, b| {
        rank(a)
            .partial_cmp(&rank(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    candidates
}

/// The rank of a weight for a requested weight in the order of CSS. A request
/// from 400 to 500 takes the weights up to 500 first, then the lighter
/// weights, then the heavier ones. A lighter request takes the lighter
/// weights first, a heavier request the heavier weights:
/// https://www.w3.org/TR/css-fonts-4/#font-matching-algorithm
fn weight_rank(weight: f32, requested: f32) -> (u8, f32) {
    let distance = (weight - requested).abs();
    let group = if (400.0..=500.0).contains(&requested) {
        if (requested..=500.0).contains(&weight) {
            0
        } else if weight < requested {
            1
        } else {
            2
        }
    } else if requested < 400.0 {
        u8::from(weight > requested)
    } else {
        u8::from(weight < requested)
    };
    (group, distance)
}

/// A font of a list with only the simulations that it needs.
struct Candidate {
    reference: IDWriteFontFaceReference1,
    face_values: FontAxisValues,
    simulations: DWRITE_FONT_SIMULATIONS,
    /// The weight, the width and the style of the face without simulations.
    weight: f32,
    width: f32,
    style: FontStyle,
}

impl Candidate {
    /// A bold face needs no bold simulation. An italic or oblique face needs no
    /// oblique simulation.
    fn new(font: &IDWriteFont3) -> Result<Self> {
        // SAFETY: `font` is a live COM interface, and the call takes no pointers.
        let reference: IDWriteFontFaceReference1 =
            unsafe { font.GetFontFaceReference()? }.cast()?;
        let face_values = read_array(
            // SAFETY: `reference` is a live COM interface, and the call takes no pointers.
            unsafe { reference.GetFontAxisValueCount() },
            // SAFETY: The call writes as many values as the face has axes, the length of the
            // slice.
            |values| unsafe { reference.GetFontAxisValues(values) },
        )?;
        let axis_value = |tag, default| {
            face_values
                .iter()
                .find(|value: &&DWRITE_FONT_AXIS_VALUE| value.axisTag == tag)
                .map_or(default, |value| value.value)
        };
        let weight = axis_value(DWRITE_FONT_AXIS_TAG_WEIGHT, FontWeight::NORMAL.0);
        let width = axis_value(DWRITE_FONT_AXIS_TAG_WIDTH, 100.0);
        let style = if axis_value(DWRITE_FONT_AXIS_TAG_ITALIC, 0.0) > 0.0 {
            FontStyle::Italic
        } else if axis_value(DWRITE_FONT_AXIS_TAG_SLANT, 0.0) < 0.0 {
            FontStyle::Oblique
        } else {
            FontStyle::Normal
        };
        // SAFETY: `reference` is a live COM interface, and the call takes no pointers.
        let mut simulations = unsafe { reference.GetSimulations() };
        if weight >= BOLD_WEIGHT {
            simulations &= !DWRITE_FONT_SIMULATIONS_BOLD;
        }
        if style != FontStyle::Normal {
            simulations &= !DWRITE_FONT_SIMULATIONS_OBLIQUE;
        }
        Ok(Self {
            reference,
            face_values,
            simulations,
            weight,
            width,
            style,
        })
    }

    fn into_match(self, requested: &FontAxisValues, locale: &HSTRING) -> Result<FontMatch> {
        // SAFETY: `self.reference` is a live COM interface, and the call takes no pointers.
        let face = unsafe {
            self.reference
                .CreateFontFaceWithSimulations(self.simulations)?
        };
        FontMatch::with_values(face, self.face_values, requested, locale)
    }

    fn is_bold(&self) -> bool {
        self.weight >= BOLD_WEIGHT || self.simulations.contains(DWRITE_FONT_SIMULATIONS_BOLD)
    }

    /// The rank of the style of the face for a requested style, in the order
    /// of CSS. A simulated oblique comes after the slanted faces.
    fn style_rank(&self, requested: FontStyle) -> (u8, bool) {
        if self.simulations.contains(DWRITE_FONT_SIMULATIONS_OBLIQUE) {
            let last_slanted = style_order(requested, FontStyle::Oblique)
                .max(style_order(requested, FontStyle::Italic));
            (last_slanted, true)
        } else {
            (style_order(requested, self.style), false)
        }
    }
}

/// The place of a style in the order of CSS for a requested style.
fn style_order(requested: FontStyle, style: FontStyle) -> u8 {
    use FontStyle::*;
    match (requested, style) {
        (Normal, Normal) | (Italic, Italic) | (Oblique, Oblique) => 0,
        (Normal, Oblique) | (Italic, Oblique) | (Oblique, Italic) => 1,
        (Normal, Italic) | (Italic, Normal) | (Oblique, Normal) => 2,
    }
}

/// Whether two faces have the same font file, face index, simulations and
/// axis values.
pub(super) fn same_face(a: &IDWriteFontFace3, b: &IDWriteFontFace3) -> bool {
    a == b
        || a.cast::<IDWriteFontFace5>()
            // SAFETY: `a` and `b` are live COM interfaces.
            .is_ok_and(|a| unsafe { a.Equals(b) }.as_bool())
}

#[cfg(test)]
mod tests;
