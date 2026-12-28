//! Parse the whole feed before evaluating any form. No reader extensions.
use crate::value::Node;
use crate::{Eval, Value};

pub(super) fn read(mut source: &str) -> Eval<Vec<Value>> {
    if source.len() > 32768 {
        return Err("source exceeds 32 KiB".into());
    }
    let mut forms = vec![];
    while !skip(&mut source).is_empty() {
        forms.push(form(&mut source, 0)?);
    }
    Ok(forms)
}
fn skip<'a>(source: &mut &'a str) -> &'a str {
    loop {
        *source = source.trim_start();
        if !source.starts_with(';') {
            return source;
        }
        *source = source.split_once('\n').map_or("", |(_, s)| s);
    }
}
fn form(source: &mut &str, nesting: usize) -> Eval<Value> {
    if 128 < nesting {
        return Err("source too deeply nested".into());
    }
    let s = skip(source);
    match s.as_bytes().first() {
        None => Err("expected expression".into()),
        Some(b')') => Err("unexpected )".into()),
        Some(b'(') => {
            *source = &s[1..];
            let mut items = Vec::new();
            while !skip(source).starts_with(')') {
                if source.is_empty() {
                    return Err("missing )".into());
                }
                items.push(form(source, nesting + 1)?);
            }
            *source = &source[1..];
            Value::list(items)
        }
        Some(b'\'') => {
            *source = &s[1..];
            Value::list(vec![
                Value::new(Node::Symbol("quote".into())),
                form(source, nesting + 1)?,
            ])
        }
        Some(b'"') => {
            let mut reader = serde_json::Deserializer::from_str(s).into_iter::<String>();
            let string = reader
                .next()
                .ok_or("missing string")?
                .map_err(|e| e.to_string())?;
            *source = &s[reader.byte_offset()..];
            Ok(Value::string(string))
        }
        _ => {
            let end = s
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || b"_+*/<>=?!.:#$%&~-".contains(b))
                .count();
            if end == 0 {
                return Err("unexpected character in atom".into());
            }
            *source = &s[end..];
            atom(&s[..end])
        }
    }
}

fn atom(s: &str) -> Eval<Value> {
    let node = match s {
        "#t" => Node::Bool(true),
        "#f" => Node::Bool(false),
        "null" => Node::Null,
        _ if s
            .trim_start_matches(['+', '-'])
            .starts_with(|c: char| c.is_ascii_digit()) =>
        {
            if s.contains(['.', 'e', 'E']) {
                let s = s
                    .strip_prefix('+')
                    .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
                    .unwrap_or(s);
                Node::Number(s.parse().map_err(|_| "invalid finite JSON number")?)
            } else {
                let n = s.parse::<i128>().map_err(|_| "invalid integer")?;
                return crate::primitives::integer(n);
            }
        }
        _ => Node::Symbol(s.into()),
    };
    Ok(Value::new(node))
}
