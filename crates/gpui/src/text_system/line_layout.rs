use crate::{
    Em, FontId, GlyphId, Pixels, PlatformTextSystem, Point, SharedString, Size, point, px,
};
use gpui_util::collections::{FxHashMap, FxHashSet};
use itertools::Itertools;
use smallvec::SmallVec;
use std::{
    borrow::Borrow,
    cell::RefCell,
    cmp,
    hash::{Hash, Hasher},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::{LetterGaps, LineWrapper, apply_letter_spacing};

/// A laid out and styled line of text
#[derive(Clone, Default, Debug)]
pub struct LineLayout {
    /// The font size for this line
    pub font_size: Pixels,
    /// The width of the line
    pub width: Pixels,
    /// The ascent of the line
    pub ascent: Pixels,
    /// The descent of the line
    pub descent: Pixels,
    /// The shaped runs that make up this line
    pub runs: Vec<ShapedRun>,
    /// The length of the line in utf-8 bytes
    pub len: usize,
}

/// A run of text that has been shaped .
#[derive(Debug, Clone)]
pub struct ShapedRun {
    /// The font id for this run
    pub font_id: FontId,
    /// The glyphs that make up this run
    pub glyphs: ShapedGlyphs,
}

/// Glyphs in paint order, with the order of their source byte indices recorded.
#[derive(Clone, Debug, Default)]
pub struct ShapedGlyphs {
    glyphs: Vec<ShapedGlyph>,
    order: GlyphIndexOrder,
}

/// Order of source byte indices when visiting glyphs in paint order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum GlyphIndexOrder {
    /// The sequence is empty or all indices are equal.
    #[default]
    Constant,
    /// Indices never decrease, and at least one pair increases.
    Ascending,
    /// Indices never increase, and at least one pair decreases.
    Descending,
    /// Indices both increase and decrease.
    Unordered,
}

impl GlyphIndexOrder {
    fn between(first: usize, second: usize) -> Self {
        match first.cmp(&second) {
            cmp::Ordering::Less => Self::Ascending,
            cmp::Ordering::Equal => Self::Constant,
            cmp::Ordering::Greater => Self::Descending,
        }
    }

    fn combine(self, other: Self) -> Self {
        use GlyphIndexOrder::{Ascending, Constant, Descending, Unordered};
        match (self, other) {
            (Constant, order) | (order, Constant) => order,
            (Ascending, Ascending) => Ascending,
            (Descending, Descending) => Descending,
            (Ascending, Descending | Unordered)
            | (Descending, Ascending | Unordered)
            | (Unordered, Ascending | Descending | Unordered) => Unordered,
        }
    }
}

impl ShapedGlyphs {
    /// Reuse a glyph buffer, scanning its indices in paint order to classify their order.
    pub fn from_vec(glyphs: Vec<ShapedGlyph>) -> Self {
        let mut order = GlyphIndexOrder::Constant;
        for pair in glyphs.windows(2) {
            order = order.combine(GlyphIndexOrder::between(pair[0].index, pair[1].index));
            if order == GlyphIndexOrder::Unordered {
                break;
            }
        }
        Self { glyphs, order }
    }

    /// Create an empty sequence with room for at least `capacity` glyphs.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            glyphs: Vec::with_capacity(capacity),
            order: GlyphIndexOrder::Constant,
        }
    }

    /// Recover the glyph buffer for edits that may change its order.
    pub fn into_vec(self) -> Vec<ShapedGlyph> {
        self.glyphs
    }

    pub(crate) fn positions_mut(&mut self) -> impl Iterator<Item = &mut Point<Pixels>> {
        self.glyphs.iter_mut().map(|glyph| &mut glyph.position)
    }

    /// Append a glyph in paint order.
    pub fn push(&mut self, glyph: ShapedGlyph) {
        if let Some(last) = self.last() {
            self.order = self
                .order
                .combine(GlyphIndexOrder::between(last.index, glyph.index));
        }
        self.glyphs.push(glyph);
    }

    /// Move another sequence of glyphs onto the end of this one.
    pub fn append(&mut self, other: &mut Self) {
        if let (Some(last), Some(first)) = (self.last(), other.first()) {
            self.order = self
                .order
                .combine(GlyphIndexOrder::between(last.index, first.index));
        }
        self.order = self.order.combine(std::mem::take(&mut other.order));
        self.glyphs.append(&mut other.glyphs);
    }

    /// Move a segment's glyphs into the coordinate space of its containing line.
    pub fn translate(&mut self, text_offset: usize, x_offset: Pixels) {
        for glyph in &mut self.glyphs {
            glyph.index += text_offset;
            glyph.position.x += x_offset;
        }
    }

    fn split_at_index(&self, byte_index: usize, x_offset: Pixels) -> (Self, Self) {
        let rebase = |glyph: &ShapedGlyph| ShapedGlyph {
            index: glyph.index - byte_index,
            position: point(glyph.position.x - x_offset, glyph.position.y),
            ..*glyph
        };
        let (left, right) = match self.order {
            GlyphIndexOrder::Constant | GlyphIndexOrder::Ascending => {
                self.split_at(self.partition_point(|glyph| glyph.index < byte_index))
            }
            GlyphIndexOrder::Descending => {
                let (right, left) =
                    self.split_at(self.partition_point(|glyph| glyph.index >= byte_index));
                (left, right)
            }
            GlyphIndexOrder::Unordered => {
                let mut left = Self::default();
                let mut right = Self::default();
                for glyph in self.iter() {
                    if glyph.index < byte_index {
                        left.push(glyph.clone());
                    } else {
                        right.push(rebase(glyph));
                    }
                }
                return (left, right);
            }
        };
        let order = |slice: &[ShapedGlyph]| {
            if slice.first().map(|g| g.index) == slice.last().map(|g| g.index) {
                GlyphIndexOrder::Constant
            } else {
                self.order
            }
        };
        (
            Self {
                glyphs: left.to_vec(),
                order: order(left),
            },
            Self {
                glyphs: right.iter().map(rebase).collect(),
                order: order(right),
            },
        )
    }
}

impl std::ops::Deref for ShapedGlyphs {
    type Target = [ShapedGlyph];

    fn deref(&self) -> &Self::Target {
        &self.glyphs
    }
}

impl FromIterator<ShapedGlyph> for ShapedGlyphs {
    fn from_iter<T: IntoIterator<Item = ShapedGlyph>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let mut result = Self::with_capacity(iter.size_hint().0);
        for glyph in iter {
            result.push(glyph);
        }
        result
    }
}

impl<'a> IntoIterator for &'a ShapedGlyphs {
    type Item = &'a ShapedGlyph;
    type IntoIter = std::slice::Iter<'a, ShapedGlyph>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl IntoIterator for ShapedGlyphs {
    type Item = ShapedGlyph;
    type IntoIter = std::vec::IntoIter<ShapedGlyph>;

    fn into_iter(self) -> Self::IntoIter {
        self.glyphs.into_iter()
    }
}

/// A single glyph, ready to paint.
#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    /// The ID for this glyph, as determined by the text system.
    pub id: GlyphId,

    /// The position of this glyph in its containing line.
    pub position: Point<Pixels>,

    /// The index of this glyph in the original text.
    pub index: usize,

    /// Whether this glyph is an emoji
    pub is_emoji: bool,
}

impl LineLayout {
    /// The index for the character at the given x coordinate
    pub fn index_for_x(&self, x: Pixels) -> Option<usize> {
        if x >= self.width {
            None
        } else {
            for run in self.runs.iter().rev() {
                for glyph in run.glyphs.iter().rev() {
                    if glyph.position.x <= x {
                        return Some(glyph.index);
                    }
                }
            }
            Some(0)
        }
    }

    /// closest_index_for_x returns the character boundary closest to the given x coordinate
    /// (e.g. to handle aligning up/down arrow keys)
    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        let mut prev_index = 0;
        let mut prev_x = px(0.);

        for run in self.runs.iter() {
            for glyph in run.glyphs.iter() {
                if glyph.position.x >= x {
                    if glyph.position.x - x < x - prev_x {
                        return glyph.index;
                    } else {
                        return prev_index;
                    }
                }
                prev_index = glyph.index;
                prev_x = glyph.position.x;
            }
        }

        if self.len == 1 {
            if x > self.width / 2. {
                return 1;
            } else {
                return 0;
            }
        }

        self.len
    }

    /// The x position of the character at the given index
    pub fn x_for_index(&self, index: usize) -> Pixels {
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return glyph.position.x;
                }
            }
        }
        self.width
    }

    /// The corresponding Font at the given index
    pub fn font_id_for_index(&self, index: usize) -> Option<FontId> {
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return Some(run.font_id);
                }
            }
        }
        None
    }

    /// Split this layout at a byte index, returning `(prefix, suffix)`.
    ///
    /// - `prefix` contains glyphs for bytes `[0, byte_index)` with original positions.
    ///   Its width equals the x-advance up to the split point.
    /// - `suffix` contains glyphs for bytes `[byte_index, len)` with positions
    ///   shifted left so the first glyph starts at x=0, and byte indices rebased to 0.
    /// - `font_size`, `ascent`, and `descent` are copied to both halves.
    pub fn split_at(&self, byte_index: usize) -> (LineLayout, LineLayout) {
        let x_offset = self.x_for_index(byte_index);

        // Partition glyph runs. A single run may contribute glyphs to both halves.
        let mut left_runs = Vec::new();
        let mut right_runs = Vec::new();

        for run in &self.runs {
            let (left_glyphs, right_glyphs) = run.glyphs.split_at_index(byte_index, x_offset);

            if !left_glyphs.is_empty() {
                left_runs.push(ShapedRun {
                    font_id: run.font_id,
                    glyphs: left_glyphs,
                });
            }

            if !right_glyphs.is_empty() {
                right_runs.push(ShapedRun {
                    font_id: run.font_id,
                    glyphs: right_glyphs,
                });
            }
        }

        let left = LineLayout {
            font_size: self.font_size,
            width: x_offset,
            ascent: self.ascent,
            descent: self.descent,
            runs: left_runs,
            len: byte_index,
        };

        let right = LineLayout {
            font_size: self.font_size,
            width: self.width - x_offset,
            ascent: self.ascent,
            descent: self.descent,
            runs: right_runs,
            len: self.len - byte_index,
        };

        (left, right)
    }

    /// Wraps the line at the wrap width of `options`, or not at all with none. It wraps at
    /// the break points of `options`, or at the Unicode line break opportunities, all of
    /// rank 0, with none. A row wraps at the last point that fits of the lowest rank that it
    /// has. A row with no point that is wider than the line wraps at any glyph.
    fn compute_wrap_boundaries(
        &self,
        text: &str,
        letter_gaps: &LetterGaps,
        options: ShapeOptions<'_>,
        scratch: &mut WrapScratch,
    ) -> SmallVec<[WrapBoundary; 1]> {
        let mut boundaries = SmallVec::new();
        let Some(wrap_width) = options.wrap_width else {
            return boundaries;
        };
        // The number of the segment of the last glyph, and its byte range.
        let mut current_segment: Option<(usize, Range<usize>)> = None;
        let mut last_boundary_position = (0, 0);
        let mut last_boundary_x = px(0.);
        // The x where the content of the current row ends, so far.
        let mut content_end = px(0.);
        // Shaping can combine characters across a line break opportunity, so we ignore those
        // break opportunities that would separate them.
        let WrapScratch {
            glyph_indices,
            break_points,
            candidates,
        } = scratch;
        candidates.clear();
        glyph_indices.clear();
        glyph_indices.extend(
            self.runs
                .iter()
                .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index)),
        );
        break_points.clear();
        match options.break_points {
            Some(points) => break_points.extend(
                points
                    .iter()
                    .copied()
                    .filter(|point| glyph_indices.contains(&point.index)),
            ),
            None => break_points.extend(
                LineWrapper::break_indices(text)
                    .filter(|index| glyph_indices.contains(index))
                    .map(|index| BreakPoint { index, rank: 0 }),
            ),
        }
        let mut glyphs = self
            .runs
            .iter()
            .enumerate()
            .flat_map(move |(run_ix, run)| {
                run.glyphs.iter().enumerate().map(move |(glyph_ix, glyph)| {
                    ((run_ix, glyph_ix), glyph.index, glyph.position.x)
                })
            })
            .enumerate()
            .dedup_by(|(_, (_, previous_index, _)), (_, (_, index, _))| previous_index == index)
            .peekable();

        'glyphs: while let Some((_, (position, index, x))) = glyphs.next() {
            let (run_ix, glyph_ix) = position;
            let ch = text[index..].chars().next().unwrap_or_default();
            if ch == '\n' {
                continue;
            }

            if !hangs_at_row_end(ch)
                && current_segment
                    .as_ref()
                    .is_none_or(|(_, range)| !range.contains(&index))
            {
                // Detect transitions between line-break segments rather than matching glyph
                // indices directly, to accommodate RTL text. Workaround for the lack of complete
                // UAX #9 support.
                let segment = break_points.partition_point(|point| point.index <= index);
                let start = segment
                    .checked_sub(1)
                    .and_then(|previous| break_points.get(previous));
                if let Some((previous, _)) = current_segment {
                    // The points between the two segments, in either direction for RTL text.
                    // Spaces start no segment, so a step can cross several points.
                    let crossed = &break_points[previous.min(segment)..previous.max(segment)];
                    let candidate = WrapCandidate {
                        rank: crossed.iter().map(|point| point.rank).min().unwrap_or(0),
                        boundary: WrapBoundary {
                            run_ix,
                            glyph_ix,
                            content_end,
                        },
                        x,
                    };
                    // A later candidate of a rank replaces the earlier one.
                    match candidates.iter_mut().find(|c| c.rank == candidate.rank) {
                        Some(earlier) => *earlier = candidate,
                        None => candidates.push(candidate),
                    }
                }
                let end = break_points
                    .get(segment)
                    .map_or(text.len(), |point| point.index);
                current_segment = Some((segment, start.map_or(0, |point| point.index)..end));
            }

            // The gap of the letter spacing before the next glyph is not content.
            let next_end = glyphs.peek().map_or(self.width, |&(ix, (_, _, x))| {
                letter_gaps.content_end_before(ix, x)
            });
            // The spaces at the end of a row hang past the edge, as in CSS.
            // They take no part in the width or the alignment of the row.
            let hangs = hangs_at_row_end(ch);

            // A row that is still too wide after a break at the candidate
            // breaks again before this glyph.
            loop {
                let width = next_end - last_boundary_x;
                let overflows = !hangs && width > wrap_width && position > last_boundary_position;
                if !overflows {
                    break;
                }

                // When used line_clamp, we should limit the number of lines.
                if let Some(max_lines) = options.max_lines
                    && boundaries.len() >= max_lines.saturating_sub(1)
                {
                    break 'glyphs;
                }

                let best = candidates.iter().min_by_key(|candidate| candidate.rank);
                let (boundary, boundary_x) = best.map_or(
                    (
                        WrapBoundary {
                            run_ix,
                            glyph_ix,
                            content_end,
                        },
                        x,
                    ),
                    |candidate| (candidate.boundary, candidate.x),
                );
                last_boundary_position = boundary.position();
                last_boundary_x = boundary_x;
                candidates
                    .retain(|candidate| candidate.boundary.position() > last_boundary_position);
                boundaries.push(boundary);
            }

            if !hangs {
                content_end = next_end;
            }
        }

        boundaries
    }

    /// The x where the content of the line ends. The spaces at its end hang past it.
    fn content_end(&self, text: &str, letter_gaps: &LetterGaps) -> Pixels {
        let glyph_count = self.runs.iter().map(|run| run.glyphs.len()).sum::<usize>();
        let glyphs = self
            .runs
            .iter()
            .rev()
            .flat_map(|run| run.glyphs.iter().rev())
            .zip((0..glyph_count).rev());
        let mut content_end = self.width;
        for (glyph, ix) in glyphs {
            let ch = text[glyph.index..].chars().next().unwrap_or_default();
            if ch != '\n' && !hangs_at_row_end(ch) {
                break;
            }
            // The gap of the letter spacing before a hanging space is not content.
            content_end = letter_gaps.content_end_before(ix, glyph.position.x);
        }
        content_end
    }
}

/// Whether `ch` hangs past the edge at the end of a row, as in CSS: a space separator
/// other than the no-break space U+00A0.
/// <https://www.w3.org/TR/css-text-3/#white-space-phase-2>
fn hangs_at_row_end(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// A byte offset at which a line may wrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BreakPoint {
    /// The byte offset in the text. The line wraps before the character at it.
    pub index: usize,

    /// The preference of the point, with 0 as the most preferred. A row wraps at a point
    /// of a rank only when no point of a lower rank fits on it.
    pub rank: u8,
}

/// How a text is shaped into lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ShapeOptions<'a> {
    /// The width that the lines wrap at. With none, they do not wrap.
    pub wrap_width: Option<Pixels>,
    /// The number of lines that the wrap stops at.
    pub max_lines: Option<usize>,
    /// The only points that the lines wrap at, in place of the Unicode line break
    /// opportunities.
    pub break_points: Option<&'a [BreakPoint]>,
    /// The extra space between adjacent characters.
    pub letter_spacing: Em,
}

/// A line of text that has been wrapped to fit a given width
#[derive(Default, Debug)]
pub struct WrappedLineLayout {
    /// The line layout, pre-wrapping.
    pub unwrapped_layout: Arc<LineLayout>,

    /// The boundaries at which the line was wrapped
    pub wrap_boundaries: SmallVec<[WrapBoundary; 1]>,

    /// The x where the content of the last row ends. The spaces at the end of the row hang
    /// past it, as in CSS, and take no part in the alignment of the row.
    pub content_end: Pixels,

    /// The width of the line, if it was wrapped
    pub wrap_width: Option<Pixels>,
}

/// A boundary at which a line was wrapped
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WrapBoundary {
    /// The index in the run just before the line was wrapped
    pub run_ix: usize,
    /// The index of the glyph just before the line was wrapped
    pub glyph_ix: usize,
    /// The x where the content of the row before the boundary ends. The spaces at the end
    /// of the row hang past it, as in CSS, and take no part in the alignment of the row.
    pub content_end: Pixels,
}

impl WrapBoundary {
    fn position(&self) -> (usize, usize) {
        (self.run_ix, self.glyph_ix)
    }
}

impl WrappedLineLayout {
    /// The length of the underlying text, in utf8 bytes.
    pub fn len(&self) -> usize {
        self.unwrapped_layout.len
    }

    /// The width of this line, in pixels, whether or not it was wrapped.
    pub fn width(&self) -> Pixels {
        self.wrap_width
            .unwrap_or(Pixels::MAX)
            .min(self.unwrapped_layout.width)
    }

    /// The size of the whole wrapped text, for the given line_height.
    /// can span multiple lines if there are multiple wrap boundaries.
    pub fn size(&self, line_height: Pixels) -> Size<Pixels> {
        Size {
            width: self.width(),
            height: line_height * (self.wrap_boundaries.len() + 1),
        }
    }

    /// The ascent of a line in this layout
    pub fn ascent(&self) -> Pixels {
        self.unwrapped_layout.ascent
    }

    /// The descent of a line in this layout
    pub fn descent(&self) -> Pixels {
        self.unwrapped_layout.descent
    }

    /// The wrap boundaries in this layout
    pub fn wrap_boundaries(&self) -> &[WrapBoundary] {
        &self.wrap_boundaries
    }

    /// The font size of this layout
    pub fn font_size(&self) -> Pixels {
        self.unwrapped_layout.font_size
    }

    /// The runs in this layout, sans wrapping
    pub fn runs(&self) -> &[ShapedRun] {
        &self.unwrapped_layout.runs
    }

    /// The index corresponding to a given position in this layout for the given line height.
    ///
    /// See also [`Self::closest_index_for_position`].
    pub fn index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, false)
    }

    /// The closest index to a given position in this layout for the given line height.
    ///
    /// Closest means the character boundary closest to the given position.
    ///
    /// See also [`LineLayout::closest_index_for_x`].
    pub fn closest_index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, true)
    }

    fn _index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
        closest: bool,
    ) -> Result<usize, usize> {
        let wrapped_line_ix = (position.y / line_height) as usize;

        let wrapped_line_start_index;
        let wrapped_line_start_x;
        if wrapped_line_ix > 0 {
            let Some(line_start_boundary) = self.wrap_boundaries.get(wrapped_line_ix - 1) else {
                return Err(0);
            };
            let run = &self.unwrapped_layout.runs[line_start_boundary.run_ix];
            let glyph = &run.glyphs[line_start_boundary.glyph_ix];
            wrapped_line_start_index = glyph.index;
            wrapped_line_start_x = glyph.position.x;
        } else {
            wrapped_line_start_index = 0;
            wrapped_line_start_x = Pixels::ZERO;
        };

        let wrapped_line_end_index;
        let wrapped_line_end_x;
        if wrapped_line_ix < self.wrap_boundaries.len() {
            let next_wrap_boundary_ix = wrapped_line_ix;
            let next_wrap_boundary = self.wrap_boundaries[next_wrap_boundary_ix];
            let run = &self.unwrapped_layout.runs[next_wrap_boundary.run_ix];
            let glyph = &run.glyphs[next_wrap_boundary.glyph_ix];
            wrapped_line_end_index = glyph.index;
            wrapped_line_end_x = glyph.position.x;
        } else {
            wrapped_line_end_index = self.unwrapped_layout.len;
            wrapped_line_end_x = self.unwrapped_layout.width;
        };

        let mut position_in_unwrapped_line = position;
        position_in_unwrapped_line.x += wrapped_line_start_x;
        if position_in_unwrapped_line.x < wrapped_line_start_x {
            Err(wrapped_line_start_index)
        } else if position_in_unwrapped_line.x >= wrapped_line_end_x {
            Err(wrapped_line_end_index)
        } else {
            if closest {
                Ok(self
                    .unwrapped_layout
                    .closest_index_for_x(position_in_unwrapped_line.x))
            } else {
                // The shaper can place a trailing zero-width wrap boundary glyph slightly past
                // the line's width, so the row can extend past where `index_for_x` has glyphs.
                self.unwrapped_layout
                    .index_for_x(position_in_unwrapped_line.x)
                    .ok_or(wrapped_line_end_index)
            }
        }
    }

    /// Returns the pixel position for the given byte index.
    pub fn position_for_index(&self, index: usize, line_height: Pixels) -> Option<Point<Pixels>> {
        let mut line_start_ix = 0;
        let line_end_indices = self
            .wrap_boundaries
            .iter()
            .map(|wrap_boundary| {
                let run = &self.unwrapped_layout.runs[wrap_boundary.run_ix];
                let glyph = &run.glyphs[wrap_boundary.glyph_ix];
                glyph.index
            })
            .chain([self.len()])
            .enumerate();
        for (ix, line_end_ix) in line_end_indices {
            let line_y = ix as f32 * line_height;
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_start_ix = line_end_ix;
                continue;
            } else {
                let line_start_x = self.unwrapped_layout.x_for_index(line_start_ix);
                let x = self.unwrapped_layout.x_for_index(index) - line_start_x;
                return Some(point(x, line_y));
            }
        }

        None
    }
}

/// Moves the layouts in `unused` that are held outside the cache into `cache`, and drops
/// the rest. The two never share a key, so only the smaller map's entries are moved.
fn keep_held_layouts<V>(
    cache: &mut FxHashMap<Arc<CacheKey>, Arc<V>>,
    unused: &mut FxHashMap<Arc<CacheKey>, Arc<V>>,
) {
    unused.retain(|_, layout| Arc::strong_count(layout) > 1);
    if unused.len() > cache.len() {
        std::mem::swap(cache, unused);
    }
    cache.extend(unused.drain());
}

pub(crate) struct LineLayoutCache {
    state: RefCell<LineLayoutCacheState>,
    wrap_scratch: RefCell<WrapScratch>,
    platform_text_system: Arc<dyn PlatformTextSystem>,
    /// Advances when [`TextSystem::add_fonts`] successfully changes the font database.
    font_generation: Arc<AtomicUsize>,
    /// Records the generation represented by both frame caches.
    cached_font_generation: AtomicUsize,
}

#[derive(Default)]
struct WrapScratch {
    glyph_indices: FxHashSet<usize>,
    /// The break points of the line that lie at the start of a glyph.
    break_points: Vec<BreakPoint>,

    /// The last place of each rank at which the current row may wrap.
    candidates: Vec<WrapCandidate>,
}

/// A place at which a row may wrap: before the glyph that starts a part.
struct WrapCandidate {
    rank: u8,
    boundary: WrapBoundary,
    x: Pixels,
}

#[derive(Default)]
struct LineLayoutCacheState {
    previous_frame: FrameCache,
    current_frame: FrameCache,
}

#[derive(Default)]
struct FrameCache {
    lines: FxHashMap<Arc<CacheKey>, Arc<LineLayout>>,
    wrapped_lines: FxHashMap<Arc<CacheKey>, Arc<WrappedLineLayout>>,
    used_lines: Vec<Arc<CacheKey>>,
    used_wrapped_lines: Vec<Arc<CacheKey>>,
}

#[derive(Clone, Default)]
pub(crate) struct LineLayoutIndex {
    font_generation: usize,
    lines_index: usize,
    wrapped_lines_index: usize,
}

impl LineLayoutCache {
    pub fn new(
        platform_text_system: Arc<dyn PlatformTextSystem>,
        font_generation: Arc<AtomicUsize>,
    ) -> Self {
        let cached_font_generation = font_generation.load(Ordering::Acquire);
        Self {
            state: RefCell::default(),
            wrap_scratch: RefCell::default(),
            platform_text_system,
            font_generation,
            cached_font_generation: AtomicUsize::new(cached_font_generation),
        }
    }

    pub fn layout_index(&self) -> LineLayoutIndex {
        let font_generation = self.clear_if_font_generation_changed();
        let state = self.state.borrow();
        let frame = &state.current_frame;
        LineLayoutIndex {
            font_generation,
            lines_index: frame.used_lines.len(),
            wrapped_lines_index: frame.used_wrapped_lines.len(),
        }
    }

    pub fn reuse_layouts(&self, range: Range<LineLayoutIndex>) {
        let font_generation = self.clear_if_font_generation_changed();
        if range.start.font_generation != font_generation
            || range.end.font_generation != font_generation
        {
            return;
        }
        let mut state = self.state.borrow_mut();
        let LineLayoutCacheState {
            previous_frame,
            current_frame,
        } = &mut *state;

        for key in &previous_frame.used_lines[range.start.lines_index..range.end.lines_index] {
            if let Some((key, line)) = previous_frame.lines.remove_entry(key) {
                current_frame.lines.insert(key, line);
            }
            current_frame.used_lines.push(key.clone());
        }

        for key in &previous_frame.used_wrapped_lines
            [range.start.wrapped_lines_index..range.end.wrapped_lines_index]
        {
            if let Some((key, line)) = previous_frame.wrapped_lines.remove_entry(key) {
                current_frame.wrapped_lines.insert(key, line);
            }
            current_frame.used_wrapped_lines.push(key.clone());
        }
    }

    pub fn truncate_layouts(&self, index: LineLayoutIndex) {
        let font_generation = self.clear_if_font_generation_changed();
        if index.font_generation != font_generation {
            return;
        }
        let mut state = self.state.borrow_mut();
        let current_frame = &mut state.current_frame;
        current_frame.used_lines.truncate(index.lines_index);
        current_frame
            .used_wrapped_lines
            .truncate(index.wrapped_lines_index);
    }

    pub fn finish_frame(&self) {
        let _font_generation = self.clear_if_font_generation_changed();
        let LineLayoutCacheState {
            previous_frame,
            current_frame,
        } = &mut *self.state.borrow_mut();
        std::mem::swap(previous_frame, current_frame);
        // Text that kept its measurement isn't shaped again, so the layouts it holds must
        // stay cached. Wrapped lines go first, since they hold their unwrapped lines.
        keep_held_layouts(
            &mut previous_frame.wrapped_lines,
            &mut current_frame.wrapped_lines,
        );
        keep_held_layouts(&mut previous_frame.lines, &mut current_frame.lines);
        current_frame.used_lines.clear();
        current_frame.used_wrapped_lines.clear();
    }

    #[cfg(test)]
    pub(crate) fn last_frame_wrapped_line_count(&self) -> usize {
        self.state.borrow().previous_frame.used_wrapped_lines.len()
    }

    pub fn layout_wrapped_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[FontRun],
        options: ShapeOptions<'_>,
    ) -> Arc<WrappedLineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let _font_generation = self.clear_if_font_generation_changed();
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            runs,
            options,
            force_width: None,
        } as &dyn AsCacheKeyRef;

        let state = self.state.borrow();
        if let Some(layout) = state.current_frame.wrapped_lines.get(key) {
            return layout.clone();
        }
        drop(state);

        let mut state = self.state.borrow_mut();
        let previous_frame_entry = state.previous_frame.wrapped_lines.remove_entry(key);
        if let Some((key, layout)) = previous_frame_entry {
            state
                .current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            state.current_frame.used_wrapped_lines.push(key);
            layout
        } else {
            drop(state);
            let text = SharedString::from(text);
            let unspaced_layout =
                self.layout_line::<&SharedString>(&text, font_size, runs, Em::ZERO, None);
            let (unwrapped_layout, letter_gaps) = if options.letter_spacing == Em::ZERO {
                (unspaced_layout, LetterGaps::NONE)
            } else {
                let mut layout = LineLayout::clone(&unspaced_layout);
                let letter_gaps = apply_letter_spacing(&mut layout, &text, options.letter_spacing);
                (Arc::new(layout), letter_gaps)
            };
            let wrap_boundaries = unwrapped_layout.compute_wrap_boundaries(
                text.as_ref(),
                &letter_gaps,
                options,
                &mut self.wrap_scratch.borrow_mut(),
            );
            let layout = Arc::new(WrappedLineLayout {
                content_end: match options.wrap_width {
                    Some(_) => unwrapped_layout.content_end(text.as_ref(), &letter_gaps),
                    None => unwrapped_layout.width,
                },
                unwrapped_layout,
                wrap_boundaries,
                wrap_width: options.wrap_width,
            });
            let key = Arc::new(CacheKey {
                text,
                font_size,
                runs: SmallVec::from(runs),
                letter_spacing: options.letter_spacing,
                wrap_width: options.wrap_width,
                max_lines: options.max_lines,
                force_width: None,
                break_points: options.break_points.map(Box::from),
            });

            let mut state = self.state.borrow_mut();
            state
                .current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            state.current_frame.used_wrapped_lines.push(key);

            layout
        }
    }

    pub fn layout_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[FontRun],
        letter_spacing: Em,
        force_width: Option<Pixels>,
    ) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let _font_generation = self.clear_if_font_generation_changed();
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            runs,
            options: ShapeOptions {
                letter_spacing,
                ..ShapeOptions::default()
            },
            force_width,
        } as &dyn AsCacheKeyRef;

        let state = self.state.borrow();
        if let Some(layout) = state.current_frame.lines.get(key) {
            return layout.clone();
        }
        drop(state);

        let mut state = self.state.borrow_mut();
        let LineLayoutCacheState {
            previous_frame,
            current_frame,
        } = &mut *state;
        if let Some((key, layout)) = previous_frame.lines.remove_entry(key) {
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        } else {
            let text = SharedString::from(text);
            let mut layout = self
                .platform_text_system
                .layout_line(&text, font_size, runs);

            if let Some(force_width) = force_width {
                apply_force_width_to_layout(&mut layout, force_width);
            }
            apply_letter_spacing(&mut layout, &text, letter_spacing);

            let key = Arc::new(CacheKey {
                text,
                font_size,
                runs: SmallVec::from(runs),
                letter_spacing,
                wrap_width: None,
                max_lines: None,
                force_width,
                break_points: None,
            });
            let layout = Arc::new(layout);
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        }
    }

    fn clear_if_font_generation_changed(&self) -> usize {
        let font_generation = self.font_generation.load(Ordering::Acquire);
        if self.cached_font_generation.load(Ordering::Acquire) == font_generation {
            return font_generation;
        }

        let mut state = self.state.borrow_mut();
        if self.cached_font_generation.load(Ordering::Acquire) == font_generation {
            return font_generation;
        }

        *state = LineLayoutCacheState::default();
        self.cached_font_generation
            .store(font_generation, Ordering::Release);
        font_generation
    }
}

// Combining marks (e.g. Thai vowel signs, Arabic diacritics) are shaped by
// HarfBuzz at the same x position as their base character. The force-width
// loop must not advance the cell counter for these zero-advance glyphs,
// otherwise they get displaced into the next cell. We detect them by checking
// whether shaped x has advanced by at least half a cell beyond the last base.
fn apply_force_width_to_layout(layout: &mut LineLayout, force_width: Pixels) {
    let mut glyph_pos: usize = 0;
    // NEG_INFINITY ensures the first glyph is always classified as a base.
    let mut last_base_shaped_x = px(f32::NEG_INFINITY);
    let mut last_base_actual_x = px(0.);

    for run in layout.runs.iter_mut() {
        for position in run.glyphs.positions_mut() {
            let shaped_x = position.x;

            if shaped_x > last_base_shaped_x + force_width * 0.5 {
                let forced_x = glyph_pos * force_width;
                if (shaped_x - forced_x).abs() > px(1.) {
                    position.x = forced_x;
                }
                last_base_shaped_x = shaped_x;
                last_base_actual_x = position.x;
                glyph_pos += 1;
            } else {
                position.x = last_base_actual_x + (shaped_x - last_base_shaped_x);
            }
        }
    }
}

/// A run of text with a single font.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[expect(missing_docs)]
pub struct FontRun {
    pub len: usize,
    pub font_id: FontId,
}

trait AsCacheKeyRef {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_>;
}

#[derive(Clone, Debug, Eq)]
struct CacheKey {
    text: SharedString,
    font_size: Pixels,
    runs: SmallVec<[FontRun; 1]>,
    letter_spacing: Em,
    wrap_width: Option<Pixels>,
    max_lines: Option<usize>,
    force_width: Option<Pixels>,
    break_points: Option<Box<[BreakPoint]>>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct CacheKeyRef<'a> {
    text: &'a str,
    font_size: Pixels,
    runs: &'a [FontRun],
    options: ShapeOptions<'a>,
    force_width: Option<Pixels>,
}

impl PartialEq for dyn AsCacheKeyRef + '_ {
    fn eq(&self, other: &dyn AsCacheKeyRef) -> bool {
        self.as_cache_key_ref() == other.as_cache_key_ref()
    }
}

impl Eq for dyn AsCacheKeyRef + '_ {}

impl Hash for dyn AsCacheKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state)
    }
}

impl AsCacheKeyRef for CacheKey {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        CacheKeyRef {
            text: &self.text,
            font_size: self.font_size,
            runs: self.runs.as_slice(),
            options: ShapeOptions {
                wrap_width: self.wrap_width,
                max_lines: self.max_lines,
                break_points: self.break_points.as_deref(),
                letter_spacing: self.letter_spacing,
            },
            force_width: self.force_width,
        }
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_cache_key_ref().eq(&other.as_cache_key_ref())
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state);
    }
}

impl<'a> Borrow<dyn AsCacheKeyRef + 'a> for Arc<CacheKey> {
    fn borrow(&self) -> &(dyn AsCacheKeyRef + 'a) {
        self.as_ref() as &dyn AsCacheKeyRef
    }
}

impl AsCacheKeyRef for CacheKeyRef<'_> {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        *self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        GlyphId, NoopTextSystem, TextRun, TextSystem, WindowTextSystem, WrappedLine, em, font,
    };

    /// The options that wrap at `wrap_width`.
    fn wrap_at(wrap_width: Pixels) -> ShapeOptions<'static> {
        ShapeOptions {
            wrap_width: Some(wrap_width),
            ..ShapeOptions::default()
        }
    }

    #[test]
    fn shape_line_shares_its_text_with_the_layout_cache() {
        let text_system =
            WindowTextSystem::new(Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new()))));
        // Long enough to be stored on the heap rather than inline.
        let text = SharedString::from("let value = compute_something(argument_one, argument_two);");
        let runs = [TextRun {
            len: text.len(),
            font: font(".ZedMono"),
            ..Default::default()
        }];

        text_system.shape_line(text.clone(), px(14.), &runs, None);
        let state = text_system.line_layout_cache.state.borrow();
        let (key, _) = state.current_frame.lines.iter().next().unwrap();
        assert_eq!(key.text.as_ptr(), text.as_ptr());
    }

    #[test]
    fn layouts_held_outside_the_cache_outlive_frames_that_dont_use_them() {
        let text_system =
            WindowTextSystem::new(Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new()))));
        let shape = |text: &'static str| {
            let runs = [TextRun {
                len: text.len(),
                font: font(".ZedMono"),
                ..Default::default()
            }];
            text_system
                .shape_text(text.into(), px(14.), &runs, Some(px(100.)), None)
                .unwrap()
                .remove(0)
                .layout
        };

        let held = shape("held");
        let dropped = Arc::downgrade(&shape("dropped").unwrapped_layout);
        for _ in 0..3 {
            text_system.finish_frame();
        }

        assert!(Arc::ptr_eq(&shape("held"), &held));
        assert!(dropped.upgrade().is_none());
    }

    /// The glyph indices at which each line of `text` wraps at `break_points`. Each glyph
    /// is 6 px wide, so a row of 24 px holds four glyphs.
    fn wraps(text: &'static str, break_points: &[BreakPoint]) -> Vec<Vec<usize>> {
        let text_system =
            WindowTextSystem::new(Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new()))));
        let runs = [TextRun {
            len: text.len(),
            font: font(".ZedMono"),
            ..Default::default()
        }];
        let lines = text_system
            .shape_text_with_options(
                SharedString::from(text),
                px(10.),
                &runs,
                ShapeOptions {
                    break_points: Some(break_points),
                    ..wrap_at(px(24.))
                },
            )
            .unwrap();
        lines
            .iter()
            .map(|line: &WrappedLine| {
                line.layout
                    .wrap_boundaries()
                    .iter()
                    .map(|boundary| boundary.glyph_ix)
                    .collect()
            })
            .collect()
    }

    fn mono_run(len: usize) -> TextRun {
        TextRun {
            len,
            font: font(".ZedMono"),
            ..Default::default()
        }
    }

    /// The lines of `text` in glyphs of 6 px, at a spacing of `letter_spacing` em of 10 px.
    fn shape_spaced(
        text: &'static str,
        letter_spacing: f32,
        wrap_width: f32,
    ) -> SmallVec<[WrappedLine; 1]> {
        let text_system =
            WindowTextSystem::new(Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new()))));
        text_system
            .shape_text_with_options(
                SharedString::from(text),
                px(10.),
                &[mono_run(text.len())],
                ShapeOptions {
                    letter_spacing: em(letter_spacing),
                    ..wrap_at(px(wrap_width))
                },
            )
            .unwrap()
    }

    #[test]
    fn letter_spacing_wraps_a_line_that_fits_without_it() {
        // Four glyphs of 6 px fit a row of 24 px. A spacing of 0.1 em is 1 px.
        assert!(
            shape_spaced("abcd", 0., 24.)[0]
                .layout
                .wrap_boundaries()
                .is_empty()
        );
        let lines = shape_spaced("abcd", 0.1, 24.);
        assert_eq!(lines[0].layout.wrap_boundaries().len(), 1);
        assert_eq!(lines[0].layout.unwrapped_layout.width, px(27.));
    }

    #[test]
    fn a_spaced_row_ends_after_its_last_glyph() {
        let wraps = |text, letter_spacing, wrap_width| {
            shape_spaced(text, letter_spacing, wrap_width)[0]
                .layout
                .wrap_boundaries()
                .iter()
                .map(|boundary| (boundary.glyph_ix, boundary.content_end))
                .collect::<Vec<_>>()
        };
        // `abc` with its two gaps takes 20 px. The gap before `d` is not part of the row.
        assert_eq!(wraps("abcd", 0.1, 20.), [(3, px(20.))]);
        // `abc` with its two gaps of -1 px takes 16 px.
        assert_eq!(wraps("abcd", -0.1, 15.5), [(2, px(11.))]);
        // `ab` ends at 13 px. The gap after it and the hanging space are not content.
        assert_eq!(wraps("ab cd", 0.1, 15.), [(3, px(13.))]);
        // The last row `cd ` ends at 34 px, before the gap and the hanging space.
        let lines = shape_spaced("ab cd ", 0.1, 15.);
        assert_eq!(lines[0].layout.content_end, px(34.));
    }

    #[test]
    fn each_letter_spacing_of_a_text_has_its_own_layout() {
        let text_system =
            WindowTextSystem::new(Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new()))));
        let shape = |letter_spacing| {
            text_system.shape_spaced_line(
                SharedString::from("abc"),
                px(10.),
                &[mono_run(3)],
                em(letter_spacing),
                None,
            )
        };
        let plain = shape(0.);
        assert_eq!(shape(0.2).width, px(22.));
        assert_eq!(shape(0.).width, plain.width);
        assert_eq!(shape(-0.1).width, px(16.));
        // A line with no spacing shares the layout of an unspaced line.
        text_system.shape_line(SharedString::from("abc"), px(10.), &[mono_run(3)], None);
        assert_eq!(
            text_system
                .line_layout_cache
                .state
                .borrow()
                .current_frame
                .lines
                .len(),
            3
        );
    }

    fn points(rank: u8, indices: &[usize]) -> impl Iterator<Item = BreakPoint> + '_ {
        indices.iter().map(move |index| BreakPoint {
            index: *index,
            rank,
        })
    }

    #[test]
    fn text_wraps_only_at_its_break_points() {
        let break_points = points(0, &[3, 14, 19]).collect::<Vec<_>>();
        assert_eq!(
            wraps("ab/cd efgh\nxy/zw\np/qrst", &break_points),
            [
                // The space is no break point, so `cd efgh` wraps at a glyph.
                vec![3, 7],
                // A break point of the second line counts from the start of the line.
                vec![3],
                // A line after a shorter line counts from its own start too.
                vec![2],
            ]
        );
    }

    #[test]
    fn a_row_wraps_at_the_point_of_the_lowest_rank() {
        let break_points = points(0, &[2]).chain(points(1, &[5])).collect::<Vec<_>>();
        // `p/` takes a row, as its point outranks the later one. `qr stuvw` is too wide, so
        // it wraps at its point of rank 1, and `stuvw` at a glyph.
        assert_eq!(wraps("p/qr stuvw", &break_points), [vec![2, 5, 9]]);
    }

    #[test]
    fn a_row_wraps_at_the_lowest_rank_of_the_points_before_a_glyph() {
        // The point of rank 0 at the space and the point of rank 1 after it both lie before
        // `a`, so the row wraps before `a` at rank 0, past the earlier point after `p/`.
        let break_points = points(0, &[2, 4])
            .chain(points(1, &[5]))
            .collect::<Vec<_>>();
        assert_eq!(wraps("p/q/ abcd", &break_points), [vec![5]]);
    }

    fn glyph_at(x: f32, index: usize) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(0),
            position: point(px(x), px(0.)),
            index,
            is_emoji: false,
        }
    }

    #[test]
    fn split_preserves_glyph_order_across_run_joins() {
        for indices in [
            [1, 1, 1, 1],
            [0, 0, 2, 3],
            [3, 1, 1, 0],
            [1, 3, 0, 2],
            [0, 2, 1, 0],
        ] {
            let source: Vec<_> = indices
                .iter()
                .enumerate()
                .map(|(x, &index)| glyph_at(x as f32, index))
                .collect();
            for join in 0..=source.len() {
                let mut glyphs = ShapedGlyphs::from_vec(source[..join].to_vec());
                let mut suffix = source[join..].iter().cloned().collect();
                glyphs.append(&mut suffix);
                assert_eq!(glyphs.order, ShapedGlyphs::from_vec(source.clone()).order);
                assert_eq!(suffix.order, GlyphIndexOrder::Constant);
                for split in 0..=4 {
                    let (left, right) = glyphs.split_at_index(split, px(10.));
                    for (half, is_right) in [(left, false), (right, true)] {
                        assert_eq!(half.order, ShapedGlyphs::from_vec(half.to_vec()).order);
                        let actual = half.iter().map(|g| (g.index, g.position.x));
                        let expected = source
                            .iter()
                            .filter(|g| (g.index >= split) == is_right)
                            .map(|g| {
                                if is_right {
                                    (g.index - split, g.position.x - px(10.))
                                } else {
                                    (g.index, g.position.x)
                                }
                            });
                        assert!(
                            actual.eq(expected),
                            "indices={indices:?}, join={join}, split={split}"
                        );
                    }
                }
            }
        }
    }

    fn make_layout(glyphs: Vec<ShapedGlyph>) -> LineLayout {
        LineLayout {
            font_size: px(16.),
            width: px(100.),
            ascent: px(12.),
            descent: px(4.),
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs: ShapedGlyphs::from_vec(glyphs),
            }],
            len: 0,
        }
    }

    fn glyph_x_positions(layout: &LineLayout) -> Vec<f32> {
        layout.runs[0]
            .glyphs
            .iter()
            .map(|g| f32::from(g.position.x))
            .collect()
    }

    #[test]
    fn test_wrap_preserves_shaped_clusters() {
        let mut layout = make_layout(vec![
            glyph_at(0., 0),
            glyph_at(5., 0),
            glyph_at(10., 3),
            glyph_at(15., 3),
        ]);
        layout.width = px(20.);
        layout.len = "你好".len();
        assert_eq!(
            layout
                .compute_wrap_boundaries(
                    "你好",
                    &LetterGaps::NONE,
                    wrap_at(px(15.)),
                    &mut WrapScratch::default()
                )
                .as_slice(),
            &[WrapBoundary {
                run_ix: 0,
                glyph_ix: 2,
                content_end: px(10.),
            }],
        );

        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(10., 0)]);
        layout.width = px(20.);
        layout.len = 1;
        assert!(
            layout
                .compute_wrap_boundaries(
                    "a",
                    &LetterGaps::NONE,
                    wrap_at(px(10.)),
                    &mut WrapScratch::default()
                )
                .is_empty()
        );
    }

    #[test]
    fn test_wrap_right_to_left_text() {
        // Each boundary, with the end of the content before it. The space before a
        // boundary hangs past the content.
        for (text, indices, expected_boundaries) in [
            ("אבג דהו", vec![11, 9, 7, 6, 4, 2, 0], vec![(4, 30.)]),
            (
                "a אבג b",
                vec![0, 1, 6, 4, 2, 8, 9],
                vec![(2, 10.), (6, 50.)],
            ),
        ] {
            let mut layout = make_layout(
                indices
                    .iter()
                    .enumerate()
                    .map(|(position, index)| glyph_at(position as f32 * 10., *index))
                    .collect(),
            );
            layout.width = px(indices.len() as f32 * 10.);
            layout.len = text.len();
            assert_eq!(
                layout.compute_wrap_boundaries(
                    text,
                    &LetterGaps::NONE,
                    wrap_at(px(40.)),
                    &mut WrapScratch::default()
                ),
                expected_boundaries
                    .into_iter()
                    .map(|(glyph_ix, content_end)| WrapBoundary {
                        run_ix: 0,
                        glyph_ix,
                        content_end: px(content_end),
                    })
                    .collect::<SmallVec<[WrapBoundary; 1]>>(),
                "{text:?}",
            );
        }
    }

    #[test]
    fn test_wrap_ignores_breaks_inside_shaped_clusters() {
        let text = "x a-bcde";
        let mut layout = make_layout(
            [0, 1, 2, 5, 6, 7]
                .into_iter()
                .map(|index| glyph_at(index as f32 * 10., index))
                .collect(),
        );
        layout.width = px(80.);
        layout.len = text.len();
        assert_eq!(
            layout
                .compute_wrap_boundaries(
                    text,
                    &LetterGaps::NONE,
                    wrap_at(px(60.)),
                    &mut WrapScratch::default()
                )
                .as_slice(),
            &[WrapBoundary {
                run_ix: 0,
                glyph_ix: 2,
                content_end: px(10.),
            }],
        );
    }

    #[test]
    fn test_force_width_latin_unchanged() {
        let cell_width = px(8.);
        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(8., 1), glyph_at(16., 2)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 8., 16.]);
    }

    #[test]
    fn test_force_width_combining_marks_not_advanced() {
        let cell_width = px(8.);
        // Simulates Thai "กี" — base consonant at x=0, combining vowel also at x=0
        let mut layout = make_layout(vec![
            glyph_at(0., 0), // ก (base)
            glyph_at(0., 3), // ี (combining mark, same x)
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0.]);
    }

    #[test]
    fn test_force_width_base_after_combining_mark() {
        let cell_width = px(8.);
        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(0., 3), glyph_at(8., 6)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0., 8.]);
    }

    #[test]
    fn test_force_width_multiple_combining_marks() {
        let cell_width = px(8.);
        // Simulates "ก้" — base + vowel + tone mark (two combining marks stacked)
        let mut layout = make_layout(vec![
            glyph_at(0., 0), // ก (base)
            glyph_at(0., 3), // vowel (combining)
            glyph_at(0., 6), // tone mark (combining)
            glyph_at(8., 9), // next base
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0., 0., 8.]);
    }

    #[test]
    fn test_force_width_corrects_drifted_base_positions() {
        let cell_width = px(8.);
        // Font metrics don't perfectly match cell grid — glyphs drift >1px from cell boundary
        let mut layout = make_layout(vec![
            glyph_at(0.5, 0),  // within 1px tolerance, kept as-is
            glyph_at(10.2, 1), // >1px off from 8.0, corrected
            glyph_at(19.8, 2), // >1px off from 16.0, corrected
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0.5, 8., 16.]);
    }

    #[test]
    fn test_force_width_combining_mark_after_within_tolerance_base() {
        let cell_width = px(8.);
        // Base glyph is within 1px of grid so it keeps its shaped position.
        // The combining mark must align to the base's actual position, not the grid slot.
        let mut layout = make_layout(vec![glyph_at(0.5, 0), glyph_at(0.5, 3)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0.5, 0.5]);
    }

    #[test]
    fn test_wrap_ignores_the_sign_of_a_zero_wrap_width_in_the_cache() {
        let runs = [FontRun {
            len: 2,
            font_id: FontId(1),
        }];

        let cold_cache = LineLayoutCache::new(Arc::new(NoopTextSystem::new()), Arc::default());
        let cold = cold_cache.layout_wrapped_line("ab", px(0.), &runs, wrap_at(px(0.)));

        let warm_cache = LineLayoutCache::new(Arc::new(NoopTextSystem::new()), Arc::default());
        warm_cache.layout_wrapped_line("ab", px(0.), &runs, wrap_at(-px(0.)));
        let warm = warm_cache.layout_wrapped_line("ab", px(0.), &runs, wrap_at(px(0.)));

        assert_eq!(warm.wrap_boundaries, cold.wrap_boundaries);
    }

    #[test]
    fn test_wrap_cache_distinguishes_max_lines() {
        let text = "one two three four five six";
        let runs = [FontRun {
            len: text.len(),
            font_id: FontId(1),
        }];
        let cache = LineLayoutCache::new(Arc::new(NoopTextSystem::new()), Arc::default());

        let unclamped = cache.layout_wrapped_line(text, px(14.), &runs, wrap_at(px(50.)));
        assert!(unclamped.wrap_boundaries.len() > 1);

        let clamped = cache.layout_wrapped_line(
            text,
            px(14.),
            &runs,
            ShapeOptions {
                max_lines: Some(1),
                ..wrap_at(px(50.))
            },
        );
        assert!(clamped.wrap_boundaries.is_empty());
    }

    /// Lays out `text` with fixed advances: 4 for a space, 3 for `i`, 12 for
    /// `m` and 8 for other characters.
    fn layout_with_advances(text: &str) -> LineLayout {
        let mut x = 0.;
        let mut glyphs = Vec::new();
        for (index, ch) in text.char_indices() {
            glyphs.push(glyph_at(x, index));
            x += match ch {
                ' ' => 4.,
                '\u{3000}' => 12.,
                'i' => 3.,
                'm' => 12.,
                _ => 8.,
            };
        }
        LineLayout {
            width: px(x),
            len: text.len(),
            ..make_layout(glyphs)
        }
    }

    /// The rows of `text` wrapped at `wrap_width`.
    fn rows(text: &str, wrap_width: Pixels) -> Vec<&str> {
        let layout = layout_with_advances(text);
        let glyphs = &layout.runs[0].glyphs;
        let mut starts = vec![0];
        starts.extend(
            layout
                .compute_wrap_boundaries(
                    text,
                    &LetterGaps::NONE,
                    wrap_at(wrap_width),
                    &mut WrapScratch::default(),
                )
                .iter()
                .map(|boundary| glyphs[boundary.glyph_ix].index),
        );
        let mut ends = starts[1..].to_vec();
        ends.push(text.len());
        starts
            .iter()
            .zip(ends)
            .map(|(&start, end)| &text[start..end])
            .collect()
    }

    #[test]
    fn test_no_row_is_wider_than_a_wrap_width_of_at_least_the_widest_glyph() {
        for text in [
            "aaa bbb cc",
            "the quick brown fox jumps over the lazy dog",
            "mmm iii mmm iii",
            "i mmmm",
            "ii i m mmmm",
            "minimum maximum i i i",
            "  leading spaces",
            "trailing spaces   ",
            "two  spaces",
            "path/to/some/file_name.mart",
            "Hello world你好世界",
            "你好\u{3000}世界\u{3000}\u{3000}",
            "no\u{a0}break\u{202f}spaces",
        ] {
            let widest_glyph = text
                .chars()
                .map(|ch| layout_with_advances(&ch.to_string()).width)
                .fold(px(0.), Pixels::max);
            let layout = layout_with_advances(text);
            for extra in [0., 1., 5., 13., 30.] {
                let wrap_width = widest_glyph + px(extra);
                let wrap = |max_lines| {
                    let mut scratch = WrapScratch::default();
                    layout.compute_wrap_boundaries(
                        text,
                        &LetterGaps::NONE,
                        ShapeOptions {
                            max_lines,
                            ..wrap_at(wrap_width)
                        },
                        &mut scratch,
                    )
                };
                let all = wrap(None);
                for max_lines in 1..=3 {
                    let clamped = wrap(Some(max_lines));
                    assert_eq!(
                        clamped[..],
                        all[..all.len().min(max_lines - 1)],
                        "{text:?} wrapped at {wrap_width:?} in {max_lines} lines"
                    );
                }
                for row in rows(text, wrap_width) {
                    // The spaces at the end of a row hang past the edge.
                    let width = layout_with_advances(row.trim_end_matches(hangs_at_row_end)).width;
                    assert!(
                        width <= wrap_width,
                        "{text:?} wrapped at {wrap_width:?} got a row {row:?} {width:?} wide"
                    );
                }
                // The content of each wrapped row ends before its hanging spaces.
                let mut row_start = px(0.);
                for (row, boundary) in rows(text, wrap_width).iter().zip(&all) {
                    let width = layout_with_advances(row.trim_end_matches(hangs_at_row_end)).width;
                    assert_eq!(
                        boundary.content_end - row_start,
                        width,
                        "{text:?} wrapped at {wrap_width:?} in the row {row:?}"
                    );
                    row_start = layout.runs[0].glyphs[boundary.glyph_ix].position.x;
                }
                let last_row = rows(text, wrap_width).pop().unwrap_or_default();
                let width = layout_with_advances(last_row.trim_end_matches(hangs_at_row_end)).width;
                assert_eq!(
                    layout.content_end(text, &LetterGaps::NONE) - row_start,
                    width,
                    "{text:?} wrapped at {wrap_width:?} in the last row {last_row:?}"
                );
            }
        }
        assert_eq!(rows("aaa bbb", px(24.)), ["aaa ", "bbb"]);
        assert_eq!(rows("aaa  bbb", px(24.)), ["aaa  ", "bbb"]);
        assert_eq!(rows("aaa\u{3000}bbb", px(24.)), ["aaa\u{3000}", "bbb"]);
        // The space separators hang at the end of a row, except the no-break space.
        for (text, content_end) in [
            ("aa \u{3000}", 16.),
            ("aa\u{2007}\u{202f}", 16.),
            ("aa\u{a0}", 24.),
        ] {
            let layout = layout_with_advances(text);
            assert_eq!(
                layout.content_end(text, &LetterGaps::NONE),
                px(content_end),
                "{text:?}"
            );
        }
    }
}
