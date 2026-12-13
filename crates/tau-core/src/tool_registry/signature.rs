//! Display only. Argument validation remains authoritative in tau-proto.

use serde_json::Value;
use tau_proto::{ToolSpec, ToolType};

use super::ToolProvider;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Signature {
    Explicit,
    Generated { suffix: String, allows_kwargs: bool },
    Unsupported,
}

impl Signature {
    pub(super) fn resolve(tool: &ToolSpec) -> Self {
        if tool.exec_signature.as_deref().is_some_and(|hint| {
            hint.starts_with('(')
                && hint.contains(')')
                && !hint.contains(char::is_control)
                && !hint.contains(['\u{2028}', '\u{2029}'])
        }) {
            Self::Explicit
        } else if tool.tool_type == ToolType::Function {
            Self::Generated {
                suffix: render(tool.parameters.as_ref())
                    .unwrap_or_else(|| "(**kwargs) -> object".into()),
                allows_kwargs: tool.allows_object_arguments(),
            }
        } else {
            Self::Unsupported
        }
    }
}

impl ToolProvider {
    /// Every function has a suffix. Its presence does not grant permission.
    pub fn exec_signature(&self) -> Option<&str> {
        match &self.signature {
            Signature::Explicit => self.tool.exec_signature.as_deref(),
            Signature::Generated { suffix, .. } => Some(suffix),
            Signature::Unsupported => None,
        }
    }

    /// Whether using this suffix requires support for automatic exposure.
    pub fn has_generated_exec_signature(&self) -> bool {
        matches!(self.signature, Signature::Generated { .. })
    }

    /// Whether a function can use the automatic keyword-map adapter.
    pub fn supports_automatic_exec(&self) -> bool {
        matches!(
            self.signature,
            Signature::Generated {
                allows_kwargs: true,
                ..
            }
        )
    }
}

/// Keep generation shallow, bounded and independent of schema insertion order.
fn render(schema: Option<&Value>) -> Option<String> {
    let schema = schema?.as_object()?;
    if schema.get("type").is_some_and(|ty| ty != "object") {
        return None;
    }
    let mut fields = match schema.get("properties") {
        Some(Value::Object(properties)) if properties.len() <= 32 => {
            properties.iter().collect::<Vec<_>>()
        }
        Some(_) => return None,
        None => Vec::new(),
    };
    let required = match schema.get("required") {
        Some(value) => value.as_array()?.as_slice(),
        None => &[],
    };
    if fields.iter().any(|(name, _)| name.len() > 128)
        || required.len() > fields.len()
        || required
            .iter()
            .any(|key| !fields.iter().any(|(name, _)| key == *name))
    {
        return None;
    }
    fields.sort_unstable_by_key(|(name, _)| *name);
    let mut args = Vec::new();
    let mut extra = Vec::new();
    for (name, field) in fields {
        let ty = python_type(field);
        let default = if required.iter().any(|key| key == name) {
            ""
        } else {
            " = ..."
        };
        if keyword_argument(name) {
            args.push(format!("{name}: {ty}{default}"));
        } else {
            let quoted = quoted_key(name)?;
            extra.push(format!("{quoted}: {ty}{default}"));
        }
    }
    if !args.is_empty() {
        args.insert(0, "*".into());
    }
    if !extra.is_empty() || schema.get("additionalProperties") != Some(&Value::Bool(false)) {
        args.push("**kwargs".into());
    }
    let mut suffix = format!("({}) -> object", args.join(", "));
    if !extra.is_empty() {
        suffix.push_str("; kwargs: ");
        suffix.push_str(&extra.join(", "));
    }
    (suffix.len() <= 1024).then_some(suffix)
}

/// JSON leaves C1 controls and Unicode line separators unescaped.
fn quoted_key(name: &str) -> Option<String> {
    use std::fmt::Write;

    let mut quoted = String::new();
    for c in serde_json::to_string(name).ok()?.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            write!(quoted, "\\u{:04x}", u32::from(c)).ok()?;
        } else {
            quoted.push(c);
        }
    }
    Some(quoted)
}

fn python_type(field: &Value) -> &'static str {
    match field.get("type").and_then(Value::as_str) {
        Some("string") => "str",
        Some("boolean") => "bool",
        Some("integer") => "int",
        Some("number") => "float",
        Some("object") => "dict",
        Some("array") => "list",
        Some("null") => "None",
        _ => "object",
    }
}

fn keyword_argument(name: &str) -> bool {
    const RESERVED: &str = "False None True and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield __debug__ kwargs";
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.split_ascii_whitespace().any(|word| word == name)
}
