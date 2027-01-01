//! Prefer literal matches in the line-ending-normalized snapshot. Only
//! normalize typography on a miss; never write the fuzzy search buffer back.

use std::ops::Range;

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::display::ToolFailure;

/// A single immutable batch snapshot and its lazy fallback representation.
pub(super) struct Matcher<'a> {
    /// BOM-free text with LF line endings.
    source: &'a str,
    /// Search-only rendering, shared across the whole batch.
    fuzzy: Option<SearchText>,
}

impl<'a> Matcher<'a> {
    /// Prepare for exact matches without any Unicode processing.
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            source,
            fuzzy: None,
        }
    }

    /// Return byte offsets into the original LF snapshot, never the fallback.
    pub(super) fn locate(&mut self, old: &str, index: usize) -> Result<Range<usize>, ToolFailure> {
        if old.is_empty() {
            return Err(ToolFailure::new("oldText must not be empty"));
        }
        if let Some(range) = unique(self.source, old, index)? {
            return Ok(range);
        }
        let missing = || {
            ToolFailure::new(format!(
                "Edit {index}: oldText not found in the original file"
            ))
        };
        let needle = normalize(old, None);
        if needle.is_empty() {
            return Err(missing());
        }
        let fuzzy = self
            .fuzzy
            .get_or_insert_with(|| SearchText::new(self.source));
        fuzzy.locate(&needle, index)?.ok_or_else(missing)
    }
}

fn ambiguous(index: usize) -> ToolFailure {
    ToolFailure::new(format!(
        "Edit {index}: oldText is ambiguous; include more context"
    ))
}

fn unique(text: &str, needle: &str, index: usize) -> Result<Option<Range<usize>>, ToolFailure> {
    let Some(start) = text.find(needle) else {
        return Ok(None);
    };
    if text.rfind(needle) != Some(start) {
        return Err(ambiguous(index));
    }
    Ok(Some(start..start + needle.len()))
}

/// Map only complete graphemes. One input ligature may expand to several
/// letters, none of which can be independently replaced in the source.
struct SearchText {
    /// Normalized search buffer; never used to build the new file.
    text: String,
    /// Sorted (search, source) byte boundaries. The 10 MiB file cap
    /// leaves ample space for Unicode compatibility expansions in u32.
    boundaries: Vec<(u32, u32)>,
}

impl SearchText {
    fn new(source: &str) -> Self {
        let mut boundaries = vec![(0, 0)];
        let text = normalize(source, Some(&mut boundaries));
        Self { text, boundaries }
    }

    fn source_offset(&self, pos: usize) -> Option<usize> {
        let idx = self
            .boundaries
            .binary_search_by_key(&(pos as u32), |&(norm, _)| norm)
            .ok()?;
        Some(self.boundaries[idx].1 as usize)
    }

    fn locate(&self, needle: &str, index: usize) -> Result<Option<Range<usize>>, ToolFailure> {
        let mut found = None;
        let mut cursor = 0;
        let step = needle.chars().next().expect("nonempty target").len_utf8();
        while let Some(offset) = self.text[cursor..].find(needle) {
            let start = cursor + offset;
            cursor = start + step; // Include overlapping matches.
            let Some(end) = self.source_offset(start + needle.len()) else {
                continue;
            };
            // Spaces trimmed before LF are outside a match starting at
            // that LF. Its *end* has an unambiguous source position.
            let begin = if needle.starts_with('\n') {
                self.source_offset(start + 1).map(|after| after - 1)
            } else {
                self.source_offset(start)
            };
            if let Some(begin) = begin
                && found.replace(begin..end).is_some()
            {
                return Err(ambiguous(index));
            }
        }
        Ok(found)
    }
}

fn punctuation(ch: char) -> char {
    match ch {
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        _ => ch,
    }
}

fn normalize(text: &str, mut boundaries: Option<&mut Vec<(u32, u32)>>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut source = 0;
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let start = out.len();
        for cluster in body.graphemes(true) {
            if cluster.is_ascii() {
                out.push_str(cluster);
            } else {
                out.extend(cluster.nfkc().map(punctuation));
            }
            source += cluster.len();
            if let Some(map) = &mut boundaries {
                map.push((out.len() as u32, source as u32));
            }
        }
        let trimmed = out[start..]
            .trim_end_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
            .len();
        out.truncate(start + trimmed);
        if let Some(map) = &mut boundaries {
            while map.last().is_some_and(|&(pos, _)| pos as usize > out.len()) {
                map.pop();
            }
        }
        if line.ends_with('\n') {
            out.push('\n');
            source += 1;
            if let Some(map) = &mut boundaries {
                map.push((out.len() as u32, source as u32));
            }
        }
    }
    out
}
