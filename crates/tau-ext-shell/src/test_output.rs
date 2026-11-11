//! Functional-test access to explicit presentation and historical fixture maps.

use tau_proto::CborValue;

/// Select an explicitly declared body/header, or an old fixture's map field.
pub(crate) fn field<'a>(value: &'a CborValue, name: &str) -> Option<&'a CborValue> {
    let root = |key| tau_proto::cbor_field(value, key);
    if root("kind") != Some(&CborValue::Text("tool_output".to_owned())) {
        return root(name);
    }
    if matches!(name, "output" | "line-numbered content") {
        return root("body");
    }
    let CborValue::Array(headers) = root("headers")? else {
        return None;
    };
    headers.iter().find_map(|header| {
        (tau_proto::cbor_field(header, "key") == Some(&CborValue::Text(name.to_owned())))
            .then(|| tau_proto::cbor_field(header, "value"))
            .flatten()
    })
}

/// Read raw body text or an explicit presentation header.
pub(crate) fn text<'a>(value: &'a CborValue, name: &str) -> Option<&'a str> {
    match field(value, name)? {
        CborValue::Text(text) => Some(text),
        _ => None,
    }
}

/// Read an integer-valued header, retaining support for historical fixtures.
pub(crate) fn int(value: &CborValue, name: &str) -> Option<i128> {
    match field(value, name)? {
        CborValue::Integer(value) => Some((*value).into()),
        CborValue::Text(value) => value.parse().ok(),
        _ => None,
    }
}

/// Read a boolean-valued header, retaining support for historical fixtures.
pub(crate) fn boolean(value: &CborValue, name: &str) -> Option<bool> {
    match field(value, name)? {
        CborValue::Bool(value) => Some(*value),
        CborValue::Text(value) => value.parse().ok(),
        _ => None,
    }
}
