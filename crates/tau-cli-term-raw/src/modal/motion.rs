//! Prompt destinations use grapheme edges. Only the caller decides whether
//! reaching an edge selects text or relocates the beam.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::{is_prompt_line_break, previous_grapheme_boundary};

pub(super) fn line_start(text: &str, head: usize) -> usize {
    text[..head].rfind(['\r', '\n']).map_or(0, |i| i + 1)
}

pub(super) fn line_end(text: &str, head: usize) -> usize {
    text[head..]
        .find(['\r', '\n'])
        .map_or(text.len(), |i| head + i)
}

pub(super) fn first_text(text: &str, head: usize) -> Option<usize> {
    let start = line_start(text, head);
    let end = line_end(text, head);
    text[start..end]
        .grapheme_indices(true)
        .find(|(_, g)| !g.starts_with(char::is_whitespace))
        .map(|(i, _)| start + i)
}

fn starts(text: &str) -> impl DoubleEndedIterator<Item = usize> + '_ {
    text.grapheme_indices(true)
        .filter(|(_, g)| is_prompt_line_break(g))
        .map(|(i, g)| i + g.len())
}

pub(super) fn goto(text: &str, head: usize, key: char, count: usize) -> Option<(usize, bool)> {
    Some(match key {
        'h' => (line_start(text, head), false),
        'l' => (line_end(text, head), false),
        's' => (first_text(text, head)?, false),
        'g' if count == 0 => (0, false),
        'g' => (
            std::iter::once(0)
                .chain(starts(text).filter(|i| *i < text.len()))
                .take(count)
                .last()
                .unwrap_or(0),
            true,
        ),
        'e' => (starts(text).rfind(|i| *i < text.len()).unwrap_or(0), true),
        _ => return None,
    })
}

pub(super) fn full_lines(text: &str, range: Range<usize>, count: usize) -> Range<usize> {
    let start = line_start(text, range.start);
    let last = if range.is_empty() {
        range.end
    } else {
        previous_grapheme_boundary(text, range.end)
    };
    let end = starts(&text[last..])
        .next()
        .map_or(text.len(), |i| last + i);
    let extra = count - usize::from(range != (start..end));
    let new_end = std::iter::once(end)
        .chain(starts(&text[end..]).map(|i| end + i))
        .nth(extra)
        .unwrap_or(text.len());
    start..new_end
}

pub(super) fn horizontal(text: &str, head: usize, key: char, count: usize) -> usize {
    match key {
        'h' => text[..head]
            .grapheme_indices(true)
            .rev()
            .nth(count - 1)
            .map_or(0, |(i, _)| i),
        'l' => text[head..]
            .grapheme_indices(true)
            .nth(count)
            .map_or(text.len(), |(i, _)| head + i),
        'b' | 'B' => head - word_distance(text[..head].graphemes(true).rev(), key, count),
        _ => head + word_distance(text[head..].graphemes(true), key, count),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Break,
    Space,
    Word,
    Punctuation,
    Unknown,
}

fn classify(g: &str, long: bool) -> Class {
    if is_prompt_line_break(g) {
        Class::Break
    } else if g.starts_with(char::is_whitespace) {
        Class::Space
    } else {
        use unicode_general_category::{GeneralCategory as Category, get_general_category};

        // Apply the fork's categories to the first scalar without splitting
        // the grapheme. Long motions merge punctuation, not emoji, into words.
        let ch = g.chars().next().expect("nonempty grapheme");
        if ch.is_alphanumeric() || ch == '_' {
            Class::Word
        } else if matches!(
            get_general_category(ch),
            Category::OtherPunctuation
                | Category::OpenPunctuation
                | Category::ClosePunctuation
                | Category::InitialPunctuation
                | Category::FinalPunctuation
                | Category::ConnectorPunctuation
                | Category::DashPunctuation
                | Category::MathSymbol
                | Category::CurrencySymbol
                | Category::ModifierSymbol
        ) {
            if long {
                Class::Word
            } else {
                Class::Punctuation
            }
        } else {
            Class::Unknown
        }
    }
}

// `b` is `e` scanning backwards. A repetition consumes any leading
// line breaks before looking for its first boundary, just like the fork.
fn word_distance<'a>(gs: impl Iterator<Item = &'a str>, key: char, mut count: usize) -> usize {
    let mut distance = 0;
    let mut prev = None;
    for g in gs {
        let next = classify(g, key.is_ascii_uppercase());
        if let Some(last) = prev
            && last != next
            && (next == Class::Break
                || if matches!(key, 'w' | 'W') {
                    next != Class::Space
                } else {
                    last != Class::Space
                })
        {
            count -= 1;
            if count == 0 {
                break;
            }
        }
        prev = (next != Class::Break).then_some(next);
        distance += g.len();
    }
    distance
}

pub(super) fn find(text: &str, head: usize, key: char, ch: char, count: usize) -> Option<usize> {
    let till = matches!(key, 't' | 'T');
    let matches = |(_, g): &(usize, &str)| g.contains(ch);
    if key.is_ascii_uppercase() {
        let (i, g) = text[..head]
            .grapheme_indices(true)
            .rev()
            .skip(usize::from(till))
            .filter(matches)
            .nth(count - 1)?;
        Some(if till { i + g.len() } else { i })
    } else {
        let (i, g) = text[head..]
            .grapheme_indices(true)
            .skip(usize::from(till))
            .filter(matches)
            .nth(count - 1)?;
        Some(head + if till { i } else { i + g.len() })
    }
}
