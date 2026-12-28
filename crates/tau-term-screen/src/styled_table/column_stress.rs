use std::cmp::Reverse;
use std::collections::BinaryHeap;

use unicode_segmentation::UnicodeSegmentation as _;

use super::{StyledText, screen_grapheme_width, wrap_ranges};

/// Measured text for one cell, without styles or links.
struct MeasuredCell {
    /// Display width when unwrapped.
    width: usize,
    /// Display width of the widest indivisible grapheme.
    minimum: usize,
    /// The same width and whitespace metadata used for rendering.
    graphemes: Vec<((), usize, bool)>,
}

impl MeasuredCell {
    fn new(cell: &StyledText, scratch: &mut String) -> Self {
        scratch.clear();
        for span in cell.spans() {
            scratch.push_str(&span.text);
        }
        let graphemes: Vec<_> = scratch
            .graphemes(true)
            .map(|text| {
                (
                    (),
                    screen_grapheme_width(text),
                    text.chars().all(char::is_whitespace),
                )
            })
            .collect();
        let (width, minimum) = graphemes
            .iter()
            .fold((0, 0), |(total, widest), &(_, width, _)| {
                (total + width, widest.max(width))
            });
        Self {
            width,
            minimum,
            graphemes,
        }
    }

    fn stress(&self, width: usize, work: &mut usize) -> Option<usize> {
        let graphemes = &self.graphemes;
        *work = work.checked_sub(1)?;
        if self.width <= width {
            return Some(1);
        }
        *work = work.checked_sub(graphemes.len())?;
        let mut lines = 0;
        let mut splits = 0;
        wrap_ranges(graphemes, width, |range| {
            lines += 1;
            // A range ending at a full-width word before whitespace is
            // a word wrap, not a split. Skipped whitespace also ends a word.
            if range.end < graphemes.len() && !graphemes[range.end - 1].2 && !graphemes[range.end].2
            {
                splits += 1;
            }
        })?;
        Some(lines.max(1) + splits)
    }
}

/// Gives each spare display column to the most stressed column that can grow.
pub(super) fn allocate(
    rows: &[Vec<StyledText>],
    intrinsic: &[usize],
    minima: &[usize],
    budget: usize,
    max_output_bytes: usize,
) -> Option<Vec<usize>> {
    let mut widths = minima.to_vec();
    if intrinsic.iter().sum::<usize>() <= budget {
        return Some(intrinsic.to_vec());
    }
    if budget == widths.iter().sum::<usize>() {
        return Some(widths);
    }

    let mut scratch = String::new();
    let columns: Vec<Vec<_>> = widths
        .iter_mut()
        .zip(intrinsic)
        .enumerate()
        .map(|(index, (minimum, maximum))| {
            if *minimum == *maximum {
                return Vec::new();
            }
            rows.iter()
                .map(|row| {
                    let cell = MeasuredCell::new(&row[index], &mut scratch);
                    *minimum = (*minimum).max(cell.minimum);
                    cell
                })
                .collect()
        })
        .collect();
    // Alignment minima may be narrower than a single grapheme. Reserve the
    // mandatory columns before scoring so wrapping is valid at every step.
    let mut spare = budget.checked_sub(widths.iter().sum::<usize>())?;
    if spare == 0 {
        return Some(widths);
    }

    // A sole contender gets all the space it can use without a stress score.
    let mut growable = widths
        .iter()
        .zip(intrinsic)
        .enumerate()
        .filter(|&(_, (width, maximum))| width < maximum);
    if let (Some((index, (&width, &maximum))), None) = (growable.next(), growable.next()) {
        widths[index] += spare.min(maximum - width);
        return Some(widths);
    }

    // On unusually expensive grids, fall back to the common cap rather than
    // rewrapping a large source once per available terminal column. Charge
    // each cell visit plus the size of any text that needs rewrapping.
    let mut work = max_output_bytes.saturating_mul(16);
    let mut queue = BinaryHeap::new();
    for (index, cells) in columns.iter().enumerate() {
        if widths[index] < intrinsic[index] {
            let width = widths[index];
            queue.push(priority(cells, width, index, &mut work)?);
        }
    }
    while let Some((_, _, Reverse(index))) = queue.pop() {
        let width = &mut widths[index];
        if queue.is_empty() {
            *width += spare.min(intrinsic[index] - *width);
            break;
        }
        *width += 1;
        spare -= 1;
        if spare == 0 {
            break;
        }
        if *width < intrinsic[index] {
            queue.push(priority(&columns[index], *width, index, &mut work)?);
        }
    }
    Some(widths)
}

/// All columns have the same cell count, so the sum ranks their average stress
/// without division. Equal stress favors narrower columns, then left to right.
fn priority(
    cells: &[MeasuredCell],
    width: usize,
    index: usize,
    work: &mut usize,
) -> Option<(usize, Reverse<usize>, Reverse<usize>)> {
    let stress = cells
        .iter()
        .try_fold(0, |sum, cell| Some(sum + cell.stress(width, work)?))?;
    Some((stress, Reverse(width), Reverse(index)))
}
