//! Width-independent styled table cells, projected only at line-layout time.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;

use crate::style::{screen_grapheme_width, visit_styled_graphemes};
use crate::{Span, Style, StyledText, display_width};

/// Delimiter markers and horizontal placement of one table column.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableColumnAlignment {
    /// Left alignment without a leading colon.
    Left,
    /// Left alignment with a leading colon.
    LeftMarked,
    /// Right alignment with a trailing colon.
    Right,
    /// Center alignment with both colons.
    Center,
}

impl TableColumnAlignment {
    fn markers(self) -> (&'static str, &'static str) {
        match self {
            Self::Left => ("", ""),
            Self::LeftMarked => (":", ""),
            Self::Right => ("", ":"),
            Self::Center => (":", ":"),
        }
    }

    fn minimum(self) -> usize {
        let (left, right) = self.markers();
        3 + left.len() + right.len()
    }

    fn padding(self, spare: usize) -> (usize, usize) {
        match self {
            Self::Left | Self::LeftMarked => (0, spare),
            Self::Right => (spare, 0),
            Self::Center => (spare / 2, spare - spare / 2),
        }
    }
}

/// A display-only grid whose styled cells survive pane changes and snapshots.
///
/// Callers bound source size and supply an output budget. Projection preserves
/// visible cell text, replacing wrapping whitespace with a line break where
/// possible and otherwise breaking at grapheme
/// boundaries; it never truncates. Impossible widths or excessive generated
/// output select the caller's ordinary styled fallback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StyledTable {
    /// Header followed by body rows; the delimiter is generated after the
    /// header.
    pub rows: Vec<Vec<StyledText>>,
    /// Source indentation for the header, delimiter, and each body row.
    pub indents: Vec<String>,
    /// Placement and delimiter markers in column order.
    pub alignments: Vec<TableColumnAlignment>,
    /// Intrinsic delimiter widths, without cell margins.
    pub delimiter_widths: Vec<usize>,
    /// Unpadded source projection used when a grid cannot be rendered.
    pub fallback: StyledText,
    /// Base style for pipes, margins, and generated delimiter markers.
    pub style: Style,
    /// Whether the last source row ended in a newline.
    pub trailing_newline: bool,
    /// Caller-owned ceiling on generated UTF-8 bytes, including
    /// borders/padding.
    pub max_output_bytes: usize,
}

impl StyledTable {
    /// Projects this grid to actual content columns, reserving a preceding
    /// marker.
    ///
    /// Continuation rows receive marker-width spaces so their pipes align with
    /// the first row. Returns `None` instead of clipping or allocating
    /// excessive display padding. The caller then uses `fallback`.
    pub fn project(&self, width: usize, preceding_width: usize) -> Option<StyledText> {
        let columns = self.alignments.len();
        if columns < 2
            || self.rows.is_empty()
            || self.indents.len() != self.rows.len() + 1
            || self.delimiter_widths.len() != columns
            || self.rows.iter().any(|row| row.len() != columns)
        {
            return None;
        }
        let indent = self.indents.iter().map(|s| display_width(s)).max()?;
        let overhead = columns.checked_mul(3)?.checked_add(1)?;
        let reserved = preceding_width.checked_add(indent)?.checked_add(overhead)?;
        let budget = width.checked_sub(reserved)?;
        let minima = self
            .alignments
            .iter()
            .map(|a| a.minimum())
            .collect::<Vec<_>>();
        if budget
            < minima
                .iter()
                .try_fold(0usize, |total, width| total.checked_add(*width))?
        {
            return None;
        }
        let (baseline, candidate) =
            table_widths(&self.rows, &self.delimiter_widths, &minima, budget)?;
        candidate
            .and_then(|widths| self.project_widths(&widths, preceding_width, reserved))
            .or_else(|| self.project_widths(&baseline, preceding_width, reserved))
    }

    /// Renders a fixed grid without exceeding the caller's output limit.
    fn project_widths(
        &self,
        widths: &[usize],
        preceding_width: usize,
        reserved: usize,
    ) -> Option<StyledText> {
        let physical_width = widths
            .iter()
            .try_fold(reserved, |total, width| total.checked_add(*width))?;
        if self.max_output_bytes < physical_width {
            return None;
        }

        let mut output = StyledText::new();
        let mut bytes = 0usize;
        let mut first = true;
        for logical in 0..=self.rows.len() {
            let separator = logical == 1;
            let row_index = if logical == 0 { 0 } else { logical - 1 };
            let cells = if separator {
                widths
                    .iter()
                    .zip(&self.alignments)
                    .map(|(width, alignment)| {
                        let (left, right) = alignment.markers();
                        vec![StyledText::from(Span::new(
                            format!(
                                "{left}{}{right}",
                                "-".repeat(width - left.len() - right.len())
                            ),
                            self.style,
                        ))]
                    })
                    .collect::<Vec<_>>()
            } else {
                self.rows[row_index]
                    .iter()
                    .zip(widths)
                    .map(|(cell, width)| wrap_cell(cell, *width))
                    .collect::<Option<Vec<_>>>()?
            };
            let height = cells.iter().map(Vec::len).max()?;
            for physical in 0..height {
                if !first {
                    append_text(
                        &mut output,
                        "\n",
                        self.style,
                        &mut bytes,
                        self.max_output_bytes,
                    )?;
                    append_text(
                        &mut output,
                        &" ".repeat(preceding_width),
                        self.style,
                        &mut bytes,
                        self.max_output_bytes,
                    )?;
                }
                first = false;
                append_text(
                    &mut output,
                    &self.indents[logical],
                    self.style,
                    &mut bytes,
                    self.max_output_bytes,
                )?;
                append_text(
                    &mut output,
                    "|",
                    self.style,
                    &mut bytes,
                    self.max_output_bytes,
                )?;
                for index in 0..widths.len() {
                    let fragment = cells[index].get(physical);
                    let visible = fragment.map_or(0, StyledText::char_count);
                    let (left, right) = self.alignments[index].padding(widths[index] - visible);
                    append_text(
                        &mut output,
                        &" ".repeat(left + 1),
                        self.style,
                        &mut bytes,
                        self.max_output_bytes,
                    )?;
                    if let Some(fragment) = fragment {
                        for span in fragment.spans() {
                            bytes = bytes.checked_add(span.text.len())?;
                            if self.max_output_bytes < bytes {
                                return None;
                            }
                            output.push(span.clone());
                        }
                    }
                    append_text(
                        &mut output,
                        &format!("{}|", " ".repeat(right + 1)),
                        self.style,
                        &mut bytes,
                        self.max_output_bytes,
                    )?;
                }
            }
        }
        if self.trailing_newline {
            append_text(
                &mut output,
                "\n",
                self.style,
                &mut bytes,
                self.max_output_bytes,
            )?;
        }
        Some(output)
    }
}

/// Keeps intrinsic widths on fitting tables, otherwise tries one content-aware
/// redistribution of the common-cap allocation.
fn table_widths(
    rows: &[Vec<StyledText>],
    delimiter_widths: &[usize],
    minima: &[usize],
    budget: usize,
) -> Option<(Vec<usize>, Option<Vec<usize>>)> {
    let mut content_widths = minima.to_vec();
    let measures = rows
        .iter()
        .map(|row| {
            row.iter()
                .zip(&mut content_widths)
                .map(|(cell, maximum)| {
                    let width = cell.char_count();
                    *maximum = (*maximum).max(width);
                    width
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut baseline = content_widths
        .iter()
        .zip(delimiter_widths)
        .map(|(&content, &delimiter)| content.max(delimiter))
        .collect::<Vec<_>>();
    let intrinsic = baseline
        .iter()
        .try_fold(0usize, |total, width| total.checked_add(*width))?;
    if intrinsic <= budget {
        return Some((baseline, None));
    }
    shrink_widths(&mut baseline, minima, budget)?;

    let (mut candidate, floors) =
        content_width_candidate(&measures, content_widths, minima, &baseline);
    shrink_widths(&mut candidate, &floors, budget)?;
    let candidate = (candidate != baseline
        && improves_height(rows, &measures, &baseline, &candidate))
    .then_some(candidate);
    Some((baseline, candidate))
}

/// Reclaim space from cells that are not expected to set any row's height.
/// Reserve one line of slack for word breaks when sizing those cells, and
/// only redistribute spare width to columns with height-driving content.
fn content_width_candidate(
    measures: &[Vec<usize>],
    mut content_widths: Vec<usize>,
    minima: &[usize],
    baseline: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let mut floors = minima.to_vec();
    let mut drives_height = vec![false; baseline.len()];
    for row in measures {
        let height = row
            .iter()
            .zip(baseline)
            .map(|(width, available)| width.div_ceil(*available))
            .max()
            .unwrap_or(0);
        let target = height.saturating_sub(1).max(1);
        for (index, width) in row.iter().enumerate() {
            let baseline_width = baseline[index];
            drives_height[index] |= 1 < height && width.div_ceil(baseline_width) == height;
            floors[index] = floors[index].max(width.div_ceil(target).min(baseline_width));
        }
    }
    for (index, drives_height) in drives_height.into_iter().enumerate() {
        if drives_height {
            floors[index] = baseline[index];
        } else {
            content_widths[index] = floors[index];
        }
    }
    (content_widths, floors)
}

/// Check the estimate against real wrapping, without constructing styled rows.
/// A shorter table wins; a narrower one may tie (e.g. excess delimiter
/// padding).
fn improves_height(
    rows: &[Vec<StyledText>],
    measures: &[Vec<usize>],
    baseline: &[usize],
    candidate: &[usize],
) -> bool {
    let mut scratch = String::new();
    let mut graphemes = Vec::new();
    let mut heights = [0, 0];
    for (row, row_measures) in rows.iter().zip(measures) {
        let mut row_heights = [1, 1];
        for (index, (cell, &measure)) in row.iter().zip(row_measures).enumerate() {
            let widths = [baseline[index], candidate[index]];
            if measure <= widths[0].min(widths[1]) {
                continue;
            }
            scratch.clear();
            for span in cell.spans() {
                scratch.push_str(&span.text);
            }
            graphemes.clear();
            graphemes.extend(scratch.graphemes(true).map(|text| {
                (
                    (),
                    screen_grapheme_width(text),
                    text.chars().all(char::is_whitespace),
                )
            }));
            for (height, width) in row_heights.iter_mut().zip(widths) {
                let mut lines = 0;
                if wrap_ranges(&graphemes, width, |_| lines += 1).is_none() {
                    return false;
                }
                *height = (*height).max(lines);
            }
        }
        for (total, height) in heights.iter_mut().zip(row_heights) {
            *total += height;
        }
    }
    heights[1] < heights[0]
        || (heights[1] == heights[0]
            && candidate.iter().sum::<usize>() < baseline.iter().sum::<usize>())
}

/// Shrinks widest columns to a common ceiling; ties shrink earlier columns
/// first.
///
/// Binary search is equivalent to repeated widest-first shrinking, but keeps
/// allocator work independent of intrinsic prose/delimiter lengths.
fn shrink_widths(widths: &mut [usize], minima: &[usize], budget: usize) -> Option<()> {
    let total = widths
        .iter()
        .try_fold(0usize, |total, width| total.checked_add(*width))?;
    if total <= budget {
        return Some(());
    }
    let originals = widths.to_vec();
    let mut low = 0;
    let mut high = *widths.iter().max()?;
    while low < high {
        let distance = high - low;
        let middle = low + distance / 2 + distance % 2;
        let capped = widths
            .iter()
            .zip(minima)
            .try_fold(0usize, |total, (width, minimum)| {
                total.checked_add((*width).min(middle).max(*minimum))
            })?;
        if capped <= budget {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    for (width, minimum) in widths.iter_mut().zip(minima) {
        *width = (*width).min(low).max(*minimum);
    }
    let mut spare = budget.checked_sub(widths.iter().sum::<usize>())?;
    for (width, original) in widths.iter_mut().zip(originals).rev() {
        if 0 < spare && *width == low && *width < original {
            *width += 1;
            spare -= 1;
        }
    }
    debug_assert_eq!(spare, 0);
    Some(())
}

/// Breaks cells at words or graphemes, preserving styles and link targets.
///
/// Whitespace selected as a wrap boundary becomes the physical line break;
/// interior whitespace and all non-whitespace graphemes remain intact.
fn wrap_cell(cell: &StyledText, width: usize) -> Option<Vec<StyledText>> {
    let mut graphemes = Vec::new();
    let mut has_newline = false;
    visit_styled_graphemes(cell.spans(), |text, style, hyperlink| {
        has_newline |= crate::style::is_line_break_grapheme(text);
        let mut span = Span::new(text, style);
        span.hyperlink = hyperlink.cloned();
        graphemes.push((
            span,
            screen_grapheme_width(text),
            text.chars().all(char::is_whitespace),
        ));
    });
    if has_newline {
        return None;
    }
    let mut lines = Vec::new();
    wrap_ranges(&graphemes, width, |range| {
        lines.push(StyledText::from(
            graphemes[range]
                .iter()
                .map(|(span, _, _)| span.clone())
                .collect::<Vec<_>>(),
        ));
    })?;
    if lines.is_empty() {
        lines.push(StyledText::new());
    }
    Some(lines)
}

/// Visits the nonempty grapheme ranges in each physical line. The optional
/// payload is meaningful to the renderer but ignored during measurement.
fn wrap_ranges<T>(
    graphemes: &[(T, usize, bool)],
    width: usize,
    mut emit: impl FnMut(Range<usize>),
) -> Option<()> {
    let mut start = 0;
    while start < graphemes.len() {
        let mut end = start;
        let mut columns = 0;
        let mut word_break = None;
        while end < graphemes.len() && columns + graphemes[end].1 <= width {
            columns += graphemes[end].1;
            if graphemes[end].2 {
                word_break = Some(end + 1);
            }
            end += 1;
        }
        if end == start {
            return None;
        }
        let mut next = end;
        if end < graphemes.len() {
            end = word_break.unwrap_or(end);
            next = end;
            while start < end && graphemes[end - 1].2 {
                end -= 1;
            }
            while next < graphemes.len() && graphemes[next].2 {
                next += 1;
            }
        }
        if start < end {
            emit(start..end);
        }
        start = next;
    }
    Some(())
}

/// Adds generated text only while the caller's output ceiling permits it.
fn append_text(
    output: &mut StyledText,
    text: &str,
    style: Style,
    bytes: &mut usize,
    limit: usize,
) -> Option<()> {
    *bytes = bytes.checked_add(text.len())?;
    if limit < *bytes {
        return None;
    }
    if !text.is_empty() {
        output.push(Span::new(text, style));
    }
    Some(())
}

/// Expands table spans before ordinary layout, preserving other span
/// boundaries.
pub(crate) fn project_tables(content: &StyledText, width: usize) -> StyledText {
    let mut output = StyledText::new();
    let mut current_line = String::new();
    for span in content.spans() {
        let projection = span.table.as_ref().map(|table| {
            table
                .project(width, display_width(&current_line))
                .unwrap_or_else(|| table.fallback.clone())
        });
        let spans = projection
            .as_ref()
            .map_or_else(|| std::slice::from_ref(span), StyledText::spans);
        for span in spans {
            if let Some((_, tail)) = span.text.rsplit_once('\n') {
                current_line.clear();
                current_line.push_str(tail);
            } else {
                current_line.push_str(&span.text);
            }
            output.push(span.clone());
        }
    }
    output
}

#[cfg(test)]
mod tests;
