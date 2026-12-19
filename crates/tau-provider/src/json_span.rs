//! Byte spans for exact JSON replay, not a JSON validator. Use spans from
//! semantically decoded events, or treat speculative matches as candidates
//! that still need validation.

/// A backend could not index an unambiguous raw span.
#[derive(Clone, Copy)]
pub enum RawIndexError {
    Duplicate,
    Invalid,
}

/// Return the exclusive end of a value, starting at depth zero.
pub fn value_end(bytes: &[u8], cursor: usize, depth: u8) -> Result<usize, RawIndexError> {
    if depth == 128 {
        return Err(RawIndexError::Invalid);
    }
    match bytes.get(cursor) {
        Some(b'"') => string_end(bytes, cursor),
        Some(b'{') => compound_end(bytes, cursor, b'}', depth),
        Some(b'[') => compound_end(bytes, cursor, b']', depth),
        Some(_) => {
            let mut end = cursor;
            while let Some(byte) = bytes.get(end) {
                if matches!(byte, b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t') {
                    break;
                }
                end += 1;
            }
            (cursor < end).then_some(end).ok_or(RawIndexError::Invalid)
        }
        None => Err(RawIndexError::Invalid),
    }
}

fn compound_end(
    bytes: &[u8],
    mut cursor: usize,
    close: u8,
    depth: u8,
) -> Result<usize, RawIndexError> {
    cursor += 1;
    loop {
        cursor = skip_ws(bytes, cursor);
        if bytes.get(cursor) == Some(&close) {
            return Ok(cursor + 1);
        }
        if close == b'}' {
            cursor = string_end(bytes, cursor)?;
            cursor = skip_ws(bytes, cursor);
            if bytes.get(cursor) != Some(&b':') {
                return Err(RawIndexError::Invalid);
            }
            cursor = skip_ws(bytes, cursor + 1);
        }
        cursor = value_end(bytes, cursor, depth + 1)?;
        cursor = skip_ws(bytes, cursor);
        match bytes.get(cursor) {
            Some(b',') => cursor += 1,
            Some(byte) if *byte == close => return Ok(cursor + 1),
            _ => return Err(RawIndexError::Invalid),
        }
    }
}

/// Return the exclusive end of a string starting at its opening quote.
#[inline]
pub fn string_end(bytes: &[u8], mut cursor: usize) -> Result<usize, RawIndexError> {
    if bytes.get(cursor) != Some(&b'"') {
        return Err(RawIndexError::Invalid);
    }
    cursor += 1;
    while let Some(byte) = bytes.get(cursor) {
        match byte {
            b'"' => return Ok(cursor + 1),
            b'\\' => cursor += 2,
            _ => cursor += 1,
        }
    }
    Err(RawIndexError::Invalid)
}

/// Advance past JSON whitespace.
#[inline]
pub fn skip_ws(bytes: &[u8], mut cursor: usize) -> usize {
    while bytes
        .get(cursor)
        .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
    {
        cursor += 1;
    }
    cursor
}

/// Compare a complete quoted string span with an ASCII identifier.
#[inline]
pub fn json_key_matches(raw_key: &str, target: &str) -> bool {
    let mut raw = raw_key.as_bytes()[1..raw_key.len() - 1].iter().copied();
    let mut expected = target.bytes();
    loop {
        match (raw.next(), expected.next()) {
            (None, None) => return true,
            (None, Some(_)) | (Some(_), None) => return false,
            (Some(b'\\'), Some(expected)) => {
                let Some(escape) = raw.next() else {
                    return false;
                };
                if escape == b'u' {
                    let mut code = 0_u16;
                    for _ in 0..4 {
                        let Some(digit) = raw.next().and_then(hex_digit) else {
                            return false;
                        };
                        code = code * 16 + u16::from(digit);
                    }
                    if code != u16::from(expected) {
                        return false;
                    }
                } else if escape != expected {
                    return false;
                }
            }
            (Some(actual), Some(expected)) if actual == expected => {}
            _ => return false,
        }
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
