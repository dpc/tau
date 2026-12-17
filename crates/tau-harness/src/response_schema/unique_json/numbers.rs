//! Avoid validating one number and printing another. `serde_json` rounds
//! decimals to binary64 and the validator also uses binary64 for some integer
//! comparisons. Check both schema and answer before handing either to it.

/// Visit number tokens in an already parsed JSON document.
pub(super) fn check(source: &str) -> Result<(), String> {
    let mut bytes = source.bytes().enumerate().peekable();
    while let Some((start, byte)) = bytes.next() {
        match byte {
            b'"' => {
                while let Some((_, ch)) = bytes.next() {
                    match ch {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                while bytes
                    .next_if(|(_, ch)| matches!(ch, b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E'))
                    .is_some()
                {}
                let end = bytes.peek().map_or(source.len(), |(index, _)| *index);
                if !round_trips(&source[start..end]) {
                    return Err(format!(
                        "number outside supported JSON precision at byte {start}"
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn round_trips(token: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Number>(token) else {
        return false;
    };
    // Keep decimal multipleOf on the exact i128 path: even scaling the
    // largest operand by 10^18 leaves room for a decimal suffix.
    value
        .as_f64()
        .is_some_and(|n| n.abs() < 9_007_199_254_740_992.)
        && decimal(token).is_some_and(|original| {
            original.1 >= -18 && Some(original) == decimal(&value.to_string())
        })
}

// Normalize exponent, decimal point and insignificant zeros without floating
// point arithmetic. The conversion above preserves the sign except for zero.
fn decimal(token: &str) -> Option<(String, i64)> {
    let token = token.trim_start_matches('-');
    let (mantissa, exponent) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_matches('0');
    if significant.is_empty() {
        return Some((String::new(), 0));
    }
    let trailing = digits.len() - digits.trim_end_matches('0').len();
    let scale = exponent
        .parse::<i64>()
        .ok()?
        .checked_sub(fraction.len() as i64)?
        .checked_add(trailing as i64)?;
    Some((significant.to_owned(), scale))
}
