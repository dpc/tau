//! Semantic fields of a compact external-message heading.

use std::ops::Range;

use tau_term_screen::{
    PriorityLine, PriorityLineAlignment, PriorityLineField, PriorityLinePriority,
    PriorityLineTruncation, Span, Style, StyledText,
};

use super::{context_character_is_unambiguous, escape, escape_quoted};

const ESSENTIAL: PriorityLinePriority = PriorityLinePriority::new(1);
const REFERENCE: PriorityLinePriority = PriorityLinePriority::new(2);
// At the minimum, ordinary ASCII values retain two characters at each end.
const FIELD_BOUNDS: PriorityLineTruncation = PriorityLineTruncation::new(5, usize::MAX);
const LEFT: PriorityLineAlignment = PriorityLineAlignment::Left;

/// An escaped heading whose values fit independently of its syntax.
#[derive(Default)]
pub(crate) struct MessageFactHeading {
    /// Fields and prose in display order.
    parts: Vec<HeadingPart>,
    /// More concise wording when the main heading's essential band cannot fit.
    fallback: Option<Vec<HeadingPart>>,
}

enum HeadingPart {
    /// Fixed text that is never shortened.
    Literal(&'static str),
    /// A single independently fitting field.
    Field(HeadingField, PriorityLinePriority),
    /// Scoped reference; neither namespace nor message ID is useful alone.
    Reference([HeadingField; 2]),
}

struct HeadingField {
    /// Fixed leading preposition and/or opening delimiter.
    prefix: String,
    /// Fully escaped value.
    value: String,
    /// Fixed closing delimiter.
    suffix: &'static str,
    /// Whether to style this field as the authenticated publisher.
    code: bool,
}

impl HeadingField {
    fn context(mut prefix: String, value: &str) -> Self {
        let (value, suffix) = if value.chars().all(context_character_is_unambiguous) {
            (escape(value), "")
        } else {
            prefix.push('"');
            (escape_quoted(value), "\"")
        };
        Self {
            prefix,
            value,
            suffix,
            code: false,
        }
    }

    fn append_to(&self, text: &mut String) {
        text.push_str(&self.prefix);
        text.push_str(&self.value);
        text.push_str(self.suffix);
    }

    fn styled(&self, body: Style, code: Style) -> PriorityLineField {
        let (prefix, style) = if self.code {
            // Style the opening backtick, not its preceding prose.
            let (prose, tick) = self.prefix.split_at(self.prefix.len() - 1);
            (
                vec![Span::new(prose, body), Span::new(tick, code)].into(),
                code,
            )
        } else {
            (Span::new(&self.prefix, body).into(), body)
        };
        PriorityLineField {
            prefix,
            value: Span::new(&self.value, style).into(),
            suffix: Span::new(self.suffix, style).into(),
            unbreakable: escape_ranges(&self.value),
        }
    }
}

impl MessageFactHeading {
    /// Appends fixed essential heading prose.
    pub(super) fn literal(&mut self, text: &'static str) {
        self.parts.push(HeadingPart::Literal(text));
    }

    /// Appends a value with fixed surrounding syntax.
    pub(super) fn field(
        &mut self,
        prefix: impl Into<String>,
        value: String,
        suffix: &'static str,
        code: bool,
        priority: u16,
    ) {
        self.parts.push(HeadingPart::Field(
            HeadingField {
                prefix: prefix.into(),
                value,
                suffix,
                code,
            },
            PriorityLinePriority::new(priority),
        ));
    }

    /// Appends escaped context, quoting ambiguous values as a unit.
    pub(super) fn context(&mut self, prefix: &str, value: &str, priority: u16) {
        self.parts.push(HeadingPart::Field(
            HeadingField::context(prefix.to_owned(), value),
            PriorityLinePriority::new(priority),
        ));
    }

    /// Adds a separately fitting namespace and opaque ID with fixed delimiters.
    pub(super) fn reference(&mut self, publisher: &str, id: &str) {
        self.parts.push(HeadingPart::Reference([
            HeadingField {
                prefix: " for message `".to_owned(),
                value: escape(publisher),
                suffix: "`/",
                code: false,
            },
            HeadingField::context(String::new(), id),
        ]));
    }

    /// Uses concise wording if the main heading cannot fit.
    pub(super) fn set_fallback(&mut self, fallback: Self) {
        self.fallback = Some(fallback.parts);
    }

    /// Returns the full, width-independent heading.
    pub(crate) fn text(&self) -> String {
        let mut text = String::new();
        for part in &self.parts {
            match part {
                HeadingPart::Literal(literal) => text.push_str(literal),
                HeadingPart::Field(field, _) => field.append_to(&mut text),
                HeadingPart::Reference(fields) => {
                    for field in fields {
                        field.append_to(&mut text);
                    }
                }
            }
        }
        text
    }

    /// Builds the adaptive row with the same marker and state in either layout.
    pub(crate) fn layout_line(
        &self,
        marker: Span,
        body: Style,
        code: Style,
        queued: Option<&StyledText>,
    ) -> PriorityLine {
        let build = |parts: &[HeadingPart]| {
            let mut line = PriorityLine::new();
            line.require_through(ESSENTIAL);
            line.push_attached(ESSENTIAL, LEFT, marker.clone());
            for part in parts {
                match part {
                    HeadingPart::Literal(text) => {
                        line.push_attached(ESSENTIAL, LEFT, Span::new(*text, body));
                    }
                    HeadingPart::Field(field, priority) => {
                        line.push_truncated_field(
                            *priority,
                            LEFT,
                            field.styled(body, code),
                            FIELD_BOUNDS,
                        );
                    }
                    HeadingPart::Reference(fields) => {
                        line.push_truncated_field_group(
                            REFERENCE,
                            LEFT,
                            fields.iter().map(|field| field.styled(body, code)),
                            FIELD_BOUNDS,
                        );
                    }
                }
            }
            if let Some(queued) = queued {
                line.push_attached(PriorityLinePriority::new(0), LEFT, queued.clone());
            }
            line
        };
        let mut line = build(&self.parts);
        if let Some(fallback) = &self.fallback {
            line.set_fallback(build(fallback));
        }
        line
    }
}

/// Find the indivisible escapes made by the heading's metadata encoders.
fn escape_ranges(value: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut end = 0;
    while let Some(offset) = value[end..].find('\\') {
        let start = end + offset;
        let rest = &value[start + 1..];
        end = start
            + 1
            + if rest.starts_with("u{") {
                rest.find('}').expect("complete Unicode escape") + 1
            } else {
                rest.chars().next().expect("complete escape").len_utf8()
            };
        ranges.push(start..end);
    }
    ranges
}
