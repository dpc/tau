use std::collections::BTreeMap;

use crate::{Eval, Node, Value};

pub(super) const NAMES: &[&str] = &[
    "list",
    "object",
    "map",
    "filter",
    "get",
    "length",
    "slice",
    "string-append",
    "tool-error?",
    "not",
    "=",
    "<",
    ">",
    "+",
    "-",
    "*",
];

pub(super) fn integer(n: i128) -> Eval<Value> {
    let number = serde_json::Number::from_i128(n).ok_or("integer outside JSON range")?;
    Ok(Value::new(Node::Number(number)))
}

impl Value {
    fn integer(&self) -> Eval<i128> {
        if let Node::Number(n) = self.0.as_ref()
            && let Some(i) = n.as_i128()
        {
            return Ok(i);
        }
        Err("expected an integer".into())
    }
    fn index(&self) -> Eval<usize> {
        self.integer()?
            .try_into()
            .map_err(|_| "expected a nonnegative index".into())
    }

    /// Validate alternating string or symbol keys and values before dispatch.
    pub fn fields(args: &[Self]) -> Eval<BTreeMap<&str, &Self>> {
        let mut fields = BTreeMap::new();
        let mut budget = 200 * 1024usize;
        for pair in args.chunks(2) {
            let [key, value] = pair else {
                return Err("expected key/value pairs".into());
            };
            let key = key.key()?;
            budget = budget.checked_sub(key.len()).ok_or("keys exceed 200 KiB")?;
            if fields.insert(key, value).is_some() {
                return Err("duplicate key".into());
            }
        }
        Ok(fields)
    }
}

fn equal(a: &Value, b: &Value) -> Eval<bool> {
    Ok(match (a.0.as_ref(), b.0.as_ref()) {
        (Node::String(a), Node::String(b)) | (Node::Symbol(a), Node::Symbol(b)) => a == b,
        (Node::Number(a), Node::Number(b)) => a == b,
        (Node::Handle(a, _), Node::Handle(b, _)) => a == b,
        (Node::Handle(id, _), Node::Number(n)) | (Node::Number(n), Node::Handle(id, _)) => {
            Some(*id) == n.as_u64()
        }
        (Node::Bool(a), Node::Bool(b)) => a == b,
        (Node::Null, Node::Null) => true,
        (Node::List(..) | Node::Object(..), _) | (_, Node::List(..) | Node::Object(..)) => {
            return Err("= compares scalar values".into());
        }
        _ => false,
    })
}

pub(super) fn run(name: &str, args: &[Value], host: &mut dyn crate::Host) -> Eval<Value> {
    let boolean = |b| Ok(Value::new(Node::Bool(b)));
    match (name, args) {
        ("list", _) => Value::list(args.into()),
        ("object", _) => Value::object(
            Value::fields(args)?
                .into_iter()
                .map(|(k, v)| (k.into(), v.clone()))
                .collect(),
            false,
        ),
        ("get", [v, key] | [v, key, _]) => {
            let v = host.read_result(v)?;
            let result = match v.0.as_ref() {
                Node::List(_, items) => items.get(key.index()?),
                Node::Object(_, fields, _) => fields.get(key.key()?),
                _ => return Err("expected an object or list".into()),
            };
            result
                .or_else(|| args.get(2))
                .cloned()
                .ok_or("missing key or index".into())
        }
        ("length", [v]) => integer(match v.0.as_ref() {
            Node::List(_, items) => items.len(),
            Node::Object(_, fields, _) => fields.len(),
            Node::String(s) => s.chars().count(),
            _ => return Err("expected a list, object or string".into()),
        } as i128),
        ("slice", [v, start] | [v, start, _]) => {
            let start = start.index()?;
            let end = args.get(2).map(Value::index).transpose()?;
            if let Ok(s) = v.text() {
                let offset = |i| s.char_indices().nth(i).map_or(s.len(), |(n, _)| n);
                let a = offset(start);
                let b = end.map_or(s.len(), offset);
                let slice = &s[a..b.max(a)];
                if slice.len() > 1024 * 1024 {
                    return Err("slice exceeds 1 MiB".into());
                }
                Ok(Value::string(slice.into()))
            } else {
                let list = v.items()?;
                let a = start.min(list.len());
                let b = end.unwrap_or(list.len()).clamp(a, list.len());
                Value::list(list[a..b].into())
            }
        }
        ("string-append", _) => {
            let mut output = String::new();
            for arg in args {
                let s = arg.text()?;
                if output.len() + s.len() > 1024 * 1024 {
                    return Err("string exceeds 1 MiB".into());
                }
                output.push_str(s)
            }
            Ok(Value::string(output))
        }
        ("tool-error?", [v]) => boolean(matches!(
            host.read_result(v)?.0.as_ref(),
            Node::Object(_, _, true)
        )),
        ("not", [v]) => boolean(!v.truth()),
        ("=", [a, b]) => boolean(equal(a, b)?),
        ("<", [a, b]) => boolean(a.integer()? < b.integer()?),
        (">", [a, b]) => boolean(a.integer()? > b.integer()?),
        ("-", [a]) => integer(-a.integer()?),
        ("+" | "-" | "*", [first, rest @ ..]) => {
            let mut value = first.integer()?;
            for n in rest {
                let n = n.integer()?;
                value = match name {
                    "+" => value.checked_add(n),
                    "-" => value.checked_sub(n),
                    _ => value.checked_mul(n),
                }
                .ok_or("integer overflow")?;
            }
            integer(value)
        }
        _ => Err(format!("wrong arguments for {name}")),
    }
}
