//! Shared prefix/suffix selection for middle truncation.

use unicode_segmentation::UnicodeSegmentation;

use crate::display_width;
use crate::style::screen_grapheme_width;

/// Fits a single-line label in display columns, keeping both ends around `…`.
pub fn truncate_middle_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_owned();
    }

    let graphemes: Vec<_> = text.grapheme_indices(true).collect();
    let (prefix, suffix) = retained_ends(graphemes.len(), width - 1, |i| {
        screen_grapheme_width(graphemes[i].1)
    });
    let offset = |i: usize| graphemes.get(i).map_or(text.len(), |(offset, _)| *offset);
    format!("{}…{}", &text[..offset(prefix)], &text[offset(suffix)..])
}

/// Splits a budget across both ends of an ordered sequence of indivisible
/// units. Returns the exclusive prefix end and inclusive suffix start.
pub(crate) fn retained_ends(
    len: usize,
    budget: usize,
    unit_width: impl Fn(usize) -> usize,
) -> (usize, usize) {
    let mut prefix_end = 0;
    let mut prefix_width = 0;
    while prefix_end < len {
        let width = unit_width(prefix_end);
        if budget.div_ceil(2) < prefix_width + width {
            break;
        }
        prefix_width += width;
        prefix_end += 1;
    }

    let mut suffix_start = len;
    let mut suffix_width = 0;
    while prefix_end < suffix_start {
        let width = unit_width(suffix_start - 1);
        if budget / 2 < suffix_width + width {
            break;
        }
        suffix_width += width;
        suffix_start -= 1;
    }

    let mut spare = budget - prefix_width - suffix_width;
    while prefix_end < suffix_start {
        let next_prefix = unit_width(prefix_end);
        let next_suffix = unit_width(suffix_start - 1);
        if next_prefix <= spare {
            spare -= next_prefix;
            prefix_end += 1;
        } else if next_suffix <= spare {
            spare -= next_suffix;
            suffix_start -= 1;
        } else {
            break;
        }
    }
    (prefix_end, suffix_start)
}
